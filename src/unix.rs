//! The Unix backends: a cgroup v2 on Linux when delegated, otherwise a
//! process group.
//!
//! The child always leads a new process group. In the process-group backend
//! signals go to the whole group, so a descendant is held while it stays in
//! the group. The group's ID stays reserved while any member, the unreaped
//! leader included, is alive; once the group is seen empty the ID may be
//! reused, so no signal is sent again.
//!
//! On Linux the child is also moved into a cgroup of its own when the caller
//! sits in a delegated cgroup, which holds descendants that leave the group.

use std::{
    io,
    os::unix::process::CommandExt,
    process::{Child, Command},
};

use rustix::process::{Pid, Signal, kill_process_group, test_kill_process_group};

#[cfg(target_os = "linux")]
use crate::FallbackReason;
#[cfg(target_os = "linux")]
use crate::linux_sys::{self, Cgroup, Ledger, Pending};
use crate::{Backend, Containment, Escapes, Options};

#[derive(Debug)]
pub(crate) struct Tree {
    leader: u32,
    group: Pid,
    /// The group was seen empty; its ID may since have been reused.
    empty: bool,
    #[cfg(target_os = "linux")]
    cgroup: Option<Cgroup>,
    #[cfg(target_os = "linux")]
    fallback: Option<FallbackReason>,
    /// Members seen while the subreaper is on, to reap when orphaned.
    #[cfg(target_os = "linux")]
    ledger: Ledger,
}

pub(crate) fn spawn(command: &mut Command, options: &Options) -> io::Result<(Child, Tree)> {
    let hold = Hold::prepare(options)?;
    let mut child = command.process_group(0).spawn()?;
    match hold.finish(child.id()) {
        Ok(tree) => Ok((child, tree)),
        Err(error) => {
            let _ = child.wait();
            Err(error)
        }
    }
}

#[cfg(feature = "tokio")]
pub(crate) fn spawn_tokio(
    command: &mut tokio::process::Command,
    options: &Options,
) -> io::Result<(tokio::process::Child, Tree)> {
    let hold = Hold::prepare(options)?;
    let mut child = command.process_group(0).spawn()?;
    let Some(pid) = child.id() else {
        // tokio reaped a child that exited at once; nothing is left to hold.
        let _ = child.start_kill();
        return Err(io::Error::other("the child exited before it could be held"));
    };
    // On failure the dropped child is reaped by tokio.
    let tree = hold.finish(pid)?;
    Ok((child, tree))
}

/// What was decided before the spawn: on Linux, the cgroup to move into.
/// A cgroup that no tree takes over, because the spawn failed or returned
/// early, is removed when the `Hold` drops.
struct Hold {
    #[cfg(target_os = "linux")]
    decision: Option<Result<Cgroup, FallbackReason>>,
    #[cfg(target_os = "linux")]
    strict: bool,
}

impl Hold {
    #[cfg(target_os = "linux")]
    fn prepare(options: &Options) -> io::Result<Self> {
        linux_sys::drain_pending();
        Ok(Self {
            decision: Some(linux_sys::decide(&options.cgroup)?),
            strict: matches!(options.cgroup, crate::linux::CgroupPolicy::Delegated(_)),
        })
    }

    /// Take the cgroup decision out; the emptied hold then drops without
    /// removing anything.
    #[cfg(target_os = "linux")]
    fn into_decision(mut self) -> (Result<Cgroup, FallbackReason>, bool) {
        let decision = self
            .decision
            .take()
            .unwrap_or(Err(FallbackReason::Disabled));
        (decision, self.strict)
    }

    #[cfg(not(target_os = "linux"))]
    fn prepare(_: &Options) -> io::Result<Self> {
        Ok(Self {})
    }

    /// Hold the spawned leader. On failure the group has been killed and the
    /// caller reaps the leader.
    fn finish(self, leader: u32) -> io::Result<Tree> {
        let group = i32::try_from(leader)
            .ok()
            .and_then(Pid::from_raw)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid child PID"))?;
        #[cfg(target_os = "linux")]
        {
            let (decision, strict) = self.into_decision();
            let (cgroup, fallback) = match decision {
                Ok(cgroup) => match cgroup.add(leader) {
                    Ok(()) => (Some(cgroup), None),
                    Err(error) => {
                        let _ = cgroup.remove();
                        // A declared delegation that cannot hold the child is
                        // an error; with `Auto` the child keeps running and
                        // falls back to its process group.
                        if strict {
                            let _ = kill_process_group(group, Signal::KILL);
                            return Err(error);
                        }
                        (None, Some(FallbackReason::AddFailed(error.kind())))
                    }
                },
                Err(reason) => (None, Some(reason)),
            };
            Ok(Tree {
                leader,
                group,
                empty: false,
                cgroup,
                fallback,
                ledger: Ledger::default(),
            })
        }
        #[cfg(not(target_os = "linux"))]
        Ok(Tree {
            leader,
            group,
            empty: false,
        })
    }
}

#[cfg(target_os = "linux")]
impl Drop for Hold {
    fn drop(&mut self) {
        if let Some(Ok(cgroup)) = self.decision.take() {
            let _ = cgroup.remove();
        }
    }
}

impl Tree {
    pub(crate) fn leader(&self) -> u32 {
        self.leader
    }

    pub(crate) fn containment(&self) -> Containment {
        #[cfg(target_os = "linux")]
        if self.cgroup.is_some() {
            return Containment {
                backend: Backend::Cgroup,
                escapes: Escapes::AllExceptSpawnRace,
                stops_on_owner_crash: false,
                fallback: None,
            };
        }
        Containment {
            backend: Backend::ProcessGroup,
            escapes: Escapes::NotStopped,
            stops_on_owner_crash: false,
            #[cfg(target_os = "linux")]
            fallback: self.fallback,
            #[cfg(not(target_os = "linux"))]
            fallback: None,
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn cgroup_path(&self) -> Option<&std::path::Path> {
        self.cgroup.as_ref().map(Cgroup::path)
    }

    #[cfg(not(target_os = "linux"))]
    pub(crate) fn cgroup_path(&self) -> Option<&std::path::Path> {
        None
    }

    pub(crate) fn kill(&mut self) -> io::Result<()> {
        self.refresh_ledger();
        // The group is signalled with a cgroup too: a member whose move into
        // the cgroup failed or ran out of rounds is still in the group.
        #[cfg(target_os = "linux")]
        if let Some(cgroup) = &self.cgroup {
            let killed = cgroup.kill();
            self.signal(Signal::KILL)?;
            return killed;
        }
        self.signal(Signal::KILL)
    }

    pub(crate) fn request_stop(&mut self) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        if let Some(cgroup) = &self.cgroup {
            cgroup.signal_members(Signal::TERM);
        }
        self.signal(Signal::TERM)
    }

    pub(crate) fn is_empty(&mut self) -> io::Result<bool> {
        self.refresh_ledger();
        #[cfg(target_os = "linux")]
        {
            self.ledger.reap();
            if let Some(cgroup) = &self.cgroup
                && (cgroup.populated()? || !self.ledger.is_empty())
            {
                return Ok(false);
            }
        }
        self.group_is_empty()
    }

    /// Whether no process is left in the group, remembered once seen so
    /// that a reused group ID is never mistaken for the tree.
    fn group_is_empty(&mut self) -> io::Result<bool> {
        if self.empty {
            return Ok(true);
        }
        match test_kill_process_group(self.group) {
            Ok(()) => Ok(false),
            Err(rustix::io::Errno::SRCH) => {
                self.empty = true;
                Ok(true)
            }
            // A member owned by another user still exists.
            Err(rustix::io::Errno::PERM) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    /// Live members, counted on Linux from the cgroup or `/proc`.
    #[cfg(target_os = "linux")]
    pub(crate) fn count(&self) -> Option<u32> {
        let live = match &self.cgroup {
            Some(cgroup) => {
                let mut reader = linux_sys::StatReader::default();
                cgroup
                    .members()
                    .into_iter()
                    .filter(|&pid| reader.read(pid).is_some_and(|stat| stat.state != b'Z'))
                    .count()
            }
            None if self.empty => return Some(0),
            // The scan already read each member's state.
            None => linux_sys::group_members(self.group.as_raw_nonzero().get())
                .into_iter()
                .filter(|(_, stat)| stat.state != b'Z')
                .count(),
        };
        u32::try_from(live).ok()
    }

    /// macOS has no safe way to count members here.
    #[cfg(not(target_os = "linux"))]
    pub(crate) fn count(&self) -> Option<u32> {
        None
    }

    /// After the tree emptied in `close`: remove the cgroup, or leave it on
    /// the pending list if the kernel has not released it yet.
    #[cfg(target_os = "linux")]
    pub(crate) fn finish(&mut self) {
        if let Some(cgroup) = self.cgroup.take()
            && !cgroup.remove().unwrap_or(false)
        {
            linux_sys::push_pending(Pending {
                cgroup: Some(cgroup.into_path()),
                ledger: Ledger::default(),
            });
        }
        linux_sys::drain_pending();
    }

    #[cfg(not(target_os = "linux"))]
    pub(crate) fn finish(&mut self) {}

    /// Record current members while the subreaper is on, so that those
    /// orphaned to this process can be reaped.
    fn refresh_ledger(&mut self) {
        #[cfg(target_os = "linux")]
        if linux_sys::SUBREAPER.load(std::sync::atomic::Ordering::Acquire) {
            // With a cgroup, a group member left outside it is still part of
            // the tree and may be orphaned here, so both are recorded.
            let mut members = self
                .cgroup
                .as_ref()
                .map(Cgroup::members)
                .unwrap_or_default();
            if !self.empty {
                let group = self.group.as_raw_nonzero().get();
                // Only the processes that can belong to the tree are looked
                // at when there is a cgroup; otherwise every process.
                match &self.cgroup {
                    Some(cgroup) => members.extend(cgroup.group_members_outside(group)),
                    None => {
                        members.extend(
                            linux_sys::group_members(group)
                                .into_iter()
                                .map(|(pid, _)| pid),
                        );
                    }
                }
            }
            let leader = self.group.as_raw_nonzero().get();
            self.ledger.record(members, leader);
        }
    }

    fn signal(&mut self, signal: Signal) -> io::Result<()> {
        if self.empty {
            return Ok(());
        }
        match kill_process_group(self.group, signal) {
            Ok(()) => Ok(()),
            Err(rustix::io::Errno::SRCH) => {
                self.empty = true;
                Ok(())
            }
            Err(error) => Err(error.into()),
        }
    }
}

impl Drop for Tree {
    /// Kill and hand what is left to the pending list; never rescan here.
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        {
            if let Some(cgroup) = &self.cgroup {
                let _ = cgroup.kill();
            }
            let _ = self.signal(Signal::KILL);
            let cgroup = self.cgroup.take().map(Cgroup::into_path);
            let ledger = std::mem::take(&mut self.ledger);
            if cgroup.is_some() || !ledger.is_empty() {
                linux_sys::push_pending(Pending { cgroup, ledger });
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = self.signal(Signal::KILL);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    fn hold_with_missing_cgroup(strict: bool) -> Hold {
        Hold {
            decision: Some(Ok(Cgroup::at("/nonexistent/child-tree-test".into()))),
            strict,
        }
    }

    fn sleeper() -> Child {
        Command::new("sleep")
            .arg("600")
            .process_group(0)
            .spawn()
            .unwrap()
    }

    /// With `Auto`, a cgroup that cannot take the child leaves the child
    /// running in its process group.
    #[test]
    fn failed_move_falls_back_without_killing_the_child() {
        use std::os::unix::process::ExitStatusExt;
        let mut child = sleeper();
        let tree = hold_with_missing_cgroup(false).finish(child.id()).unwrap();
        assert!(matches!(
            tree.containment().fallback,
            Some(FallbackReason::AddFailed(_))
        ));
        // Only a child still running dies of this test's own SIGTERM.
        let pid = Pid::from_raw(i32::try_from(child.id()).unwrap()).unwrap();
        rustix::process::kill_process(pid, Signal::TERM).unwrap();
        let status = child.wait().unwrap();
        assert_eq!(status.signal(), Some(Signal::TERM.as_raw()), "{status:?}");
        std::mem::forget(tree);
    }

    /// A declared delegation that cannot take the child fails the spawn and
    /// kills the child.
    #[test]
    fn failed_move_with_a_declared_delegation_kills_the_child() {
        let mut child = sleeper();
        assert!(hold_with_missing_cgroup(true).finish(child.id()).is_err());
        assert!(!child.wait().unwrap().success());
    }
}

impl Tree {
    /// Wait up to `limit` for the leader to exit, waking as soon as it does.
    /// The caller has checked that the leader is not reaped yet. Returns at
    /// once where the leader cannot be watched.
    pub(crate) fn wait_leader(&self, limit: std::time::Duration) {
        #[cfg(target_os = "linux")]
        {
            use rustix::{
                event::{PollFd, PollFlags, Timespec, poll},
                process::{PidfdFlags, pidfd_open},
            };
            let Ok(pidfd) = pidfd_open(self.group, PidfdFlags::empty()) else {
                return;
            };
            let timeout = Timespec::try_from(limit).unwrap_or(Timespec {
                tv_sec: i64::MAX,
                tv_nsec: 0,
            });
            let _ = poll(&mut [PollFd::new(&pidfd, PollFlags::IN)], Some(&timeout));
        }
        #[cfg(not(target_os = "linux"))]
        let _ = limit;
    }
}
