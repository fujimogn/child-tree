//! The Unix backends: a cgroup v2 on Linux when delegated, otherwise a
//! process group.
//!
//! The child always leads a new process group. In the process-group backend
//! signals go to the whole group, so a descendant is held while it stays in
//! the group. The group's ID stays reserved while any member, the unreaped
//! leader included, is alive; once the group is seen empty the ID may be
//! reused, so no signal is sent again. The same holds once only zombies are
//! left: the tree stops signalling and reports [`TreeState::Unreaped`].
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
use crate::{Backend, Containment, Escapes, Options, TreeState};

#[derive(Debug)]
pub(crate) struct Tree {
    leader: u32,
    group: Pid,
    /// The group was seen empty or holding only zombies. Once settled, no
    /// signal is sent again, since the ID may be reused once the zombies are
    /// reaped.
    settled: Option<TreeState>,
    /// How often the members are scanned for zombies: a scan reads every
    /// process, so it is spaced out while live members remain.
    scan: Scan,
    /// The tree was handed back to the system; dropping it does nothing.
    detached: bool,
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
                settled: None,
                scan: Scan::new(),
                detached: false,
                cgroup,
                fallback,
                ledger: Ledger::default(),
            })
        }
        #[cfg(not(target_os = "linux"))]
        Ok(Tree {
            leader,
            group,
            settled: None,
            scan: Scan::new(),
            detached: false,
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
            return cgroup_kill_result(killed, self.signal(Signal::KILL));
        }
        self.signal(Signal::KILL)
    }

    pub(crate) fn request_stop(&mut self) -> io::Result<()> {
        self.refresh_ledger();
        #[cfg(target_os = "linux")]
        if let Some(cgroup) = &self.cgroup {
            let members = cgroup.signal_members(Signal::TERM);
            return members.and(self.signal(Signal::TERM));
        }
        self.signal(Signal::TERM)
    }

    /// What the group was settled as, for tests.
    #[cfg(test)]
    pub(crate) fn settled(&self) -> Option<TreeState> {
        self.settled
    }

    /// The state of the tree once its leader has been reaped.
    pub(crate) fn state(&mut self) -> io::Result<TreeState> {
        self.refresh_ledger();
        #[cfg(target_os = "linux")]
        {
            self.ledger.reap();
            // A cgroup does not count zombies as members.
            if let Some(cgroup) = &self.cgroup
                && (cgroup.populated()? || !self.ledger.is_empty())
            {
                // Remember a vanished process group even while a member
                // outside that group keeps the cgroup alive.
                if self.settled.is_none()
                    && test_kill_process_group(self.group) == Err(rustix::io::Errno::SRCH)
                {
                    self.settled = Some(TreeState::Empty);
                }
                return Ok(TreeState::Running);
            }
        }
        self.group_state()
    }

    /// The state of the process group, remembered once settled so that a
    /// reused group ID is never mistaken for the tree.
    fn group_state(&mut self) -> io::Result<TreeState> {
        if let Some(state) = self.settled {
            return Ok(state);
        }
        match test_kill_process_group(self.group) {
            // Linux accepts a signal to a zombie; macOS reports EPERM for it.
            #[cfg(target_os = "linux")]
            Ok(()) => self.zombies_only(),
            #[cfg(not(target_os = "linux"))]
            Ok(()) => Ok(TreeState::Running),
            Err(rustix::io::Errno::SRCH) => {
                self.settled = Some(TreeState::Empty);
                Ok(TreeState::Empty)
            }
            // A zombie, or a member owned by another user.
            Err(rustix::io::Errno::PERM) => self.zombies_only(),
            Err(error) => Err(error.into()),
        }
    }

    /// `Unreaped` when every member of the group is a zombie, settled so
    /// that no signal is sent again; otherwise `Running`.
    fn zombies_only(&mut self) -> io::Result<TreeState> {
        if !self.scan.due() {
            return Ok(TreeState::Running);
        }
        let group = self.group.as_raw_nonzero().get();
        // A scan reads each member at a different moment, so it is not a
        // snapshot: a member that forks while the scan passes may be missed.
        // Settling is final, so a second scan must agree.
        match group_zombies(group)
            .filter(|&zombies| zombies)
            .and_then(|_| group_zombies(group))
        {
            Some(true) => {
                self.settled = Some(TreeState::Unreaped);
                Ok(TreeState::Unreaped)
            }
            _ => Ok(TreeState::Running),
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
                    .filter(|&pid| reader.read(pid).is_some_and(|stat| !stat.is_zombie()))
                    .count()
            }
            None if self.settled.is_some() => return Some(0),
            // The scan already read each member's state.
            None => linux_sys::group_members(self.group.as_raw_nonzero().get())
                .into_iter()
                .filter(|(_, stat)| !stat.is_zombie())
                .count(),
        };
        u32::try_from(live).ok()
    }

    /// Live members, counted on macOS with `proc_listpgrppids`.
    #[cfg(target_os = "macos")]
    pub(crate) fn count(&self) -> Option<u32> {
        if self.settled.is_some() {
            return Some(0);
        }
        let members = macos_members(self.group.as_raw_nonzero().get())?;
        let live = members
            .into_iter()
            .filter(|&pid| child_tree_macos::pid_info(pid).is_ok_and(|info| !exited(&info)))
            .count();
        u32::try_from(live).ok()
    }

    /// Other Unix systems have no way to count members here.
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    pub(crate) fn count(&self) -> Option<u32> {
        None
    }

    /// After the tree emptied in `close`: remove the cgroup, or leave it on
    /// the pending list if the kernel has not released it yet.
    #[cfg(target_os = "linux")]
    pub(crate) fn finish(&mut self) {
        if let Some(cgroup) = self.cgroup.take() {
            let leader = self.group.as_raw_nonzero().get();
            cgroup.reap_orphans(&mut self.ledger, leader);
            let cgroup = (!cgroup.remove().unwrap_or(false)).then_some(cgroup);
            if cgroup.is_some() || !self.ledger.is_empty() {
                linux_sys::push_pending(Pending {
                    cgroup,
                    leader,
                    ledger: std::mem::take(&mut self.ledger),
                });
            }
        }
        linux_sys::drain_pending();
    }

    #[cfg(not(target_os = "linux"))]
    pub(crate) fn finish(&mut self) {}

    /// Stop holding the tree and leave what is left running. With a cgroup,
    /// its members go back to this process's cgroup and the cgroup is
    /// removed; if that fails, nothing changes and the error is returned.
    pub(crate) fn detach(&mut self, _limit: std::time::Duration) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        {
            if let Some(cgroup) = &self.cgroup {
                cgroup.release(_limit)?;
            }
            self.cgroup = None;
            // Members already orphaned to this process stay its children.
            self.ledger = Ledger::default();
        }
        self.detached = true;
        Ok(())
    }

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
            if self.settled.is_none() {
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
        if self.settled.is_some() {
            return Ok(());
        }
        match kill_process_group(self.group, signal) {
            Ok(()) => Ok(()),
            Err(rustix::io::Errno::SRCH) => {
                self.settled = Some(TreeState::Empty);
                Ok(())
            }
            // macOS refuses a signal to a group of zombies: nothing is left
            // to stop. The group is not settled, since the leader may be one
            // of them and still unreaped.
            Err(rustix::io::Errno::PERM)
                if group_zombies(self.group.as_raw_nonzero().get()) == Some(true) =>
            {
                Ok(())
            }
            Err(error) => Err(error.into()),
        }
    }
}

#[cfg(target_os = "linux")]
fn cgroup_kill_result(cgroup: io::Result<()>, group: io::Result<()>) -> io::Result<()> {
    match group {
        Err(error)
            if cgroup.is_ok()
                && error.raw_os_error() == Some(rustix::io::Errno::PERM.raw_os_error()) =>
        {
            // The cgroup kill succeeded. The subsequent settle check still
            // reports a live process left outside the cgroup.
            Ok(())
        }
        result => result.and(cgroup),
    }
}

/// Spaces out the scans for zombies, which read every process on Linux:
/// counting the calls that would scan, it scans on the 1st, 2nd, 4th and
/// 8th, then on every 16th. A count, not a clock, keeps the tree small and
/// reads no time; with the waits' backoff the 16th call comes after about
/// 160 ms at most.
#[derive(Debug)]
struct Scan(u32);

impl Scan {
    fn new() -> Self {
        Self(0)
    }

    fn due(&mut self) -> bool {
        self.0 = self.0.saturating_add(1);
        self.0.is_power_of_two() && self.0 <= 8 || self.0.is_multiple_of(16)
    }
}

/// Whether the group has members and all of them are zombies (on macOS, or
/// exiting); `None` when the members cannot be read.
#[cfg(target_os = "linux")]
fn group_zombies(group: i32) -> Option<bool> {
    linux_sys::group_zombies(group)
}

#[cfg(target_os = "macos")]
fn group_zombies(group: i32) -> Option<bool> {
    let members = macos_members(group)?;
    let mut zombies = 0;
    for &pid in &members {
        match child_tree_macos::pid_info(pid) {
            Ok(info) if exited(&info) => zombies += 1,
            // A member that exited and was reaped since the listing.
            Err(error) if error.raw_os_error() == Some(rustix::io::Errno::SRCH.raw_os_error()) => {}
            _ => return Some(false),
        }
    }
    Some(zombies > 0)
}

/// A zombie, or a process already exiting, which macOS also refuses to
/// signal and which becomes a zombie next.
#[cfg(target_os = "macos")]
fn exited(info: &child_tree_macos::ProcessInfo) -> bool {
    info.zombie || info.in_exit
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn group_zombies(_: i32) -> Option<bool> {
    None
}

/// The members of a process group, retried with a larger buffer while the
/// result may be cut short.
#[cfg(target_os = "macos")]
fn macos_members(group: i32) -> Option<Vec<i32>> {
    use child_tree_macos::GroupMembers;
    let mut buffer = vec![0; 64];
    loop {
        match child_tree_macos::group_members(group, &mut buffer).ok()? {
            GroupMembers::Empty => return Some(Vec::new()),
            GroupMembers::Complete(count) => {
                buffer.truncate(count);
                return Some(buffer);
            }
            _ if buffer.len() >= 1 << 20 => return None,
            _ => buffer.resize(buffer.len() * 4, 0),
        }
    }
}

impl Drop for Tree {
    /// Kill and hand what is left to the pending list; never rescan here.
    fn drop(&mut self) {
        if self.detached {
            return;
        }
        #[cfg(target_os = "linux")]
        {
            if let Some(cgroup) = &self.cgroup {
                let _ = cgroup.kill();
            }
            let _ = self.signal(Signal::KILL);
            let cgroup = self.cgroup.take();
            let ledger = std::mem::take(&mut self.ledger);
            if cgroup.is_some() || !ledger.is_empty() {
                linux_sys::push_pending(Pending {
                    cgroup,
                    leader: self.group.as_raw_nonzero().get(),
                    ledger,
                });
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

    #[test]
    fn a_cgroup_can_be_running_after_its_process_group_is_settled() {
        let mut child = sleeper();
        let mut tree = hold_with_missing_cgroup(false).finish(child.id()).unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        tree.cgroup = Some(Cgroup::at("/nonexistent/child-tree-test".into()));
        let unrelated_member = i32::try_from(std::process::id()).unwrap();
        tree.ledger
            .record([unrelated_member], tree.group.as_raw_nonzero().get());

        assert_eq!(tree.state().unwrap(), TreeState::Running);
        assert_eq!(tree.settled(), Some(TreeState::Empty));
    }

    #[test]
    fn a_successful_cgroup_kill_does_not_fail_on_group_permission() {
        let denied = || {
            Err(io::Error::from_raw_os_error(
                rustix::io::Errno::PERM.raw_os_error(),
            ))
        };
        assert!(cgroup_kill_result(Ok(()), denied()).is_ok());
        assert!(cgroup_kill_result(denied(), denied()).is_err());
        assert!(cgroup_kill_result(Ok(()), Err(io::Error::other("other failure"))).is_err());
    }
}

impl Tree {
    /// Wait up to `limit` for the leader to exit, waking as soon as it does.
    /// The caller has checked that the leader is not reaped yet. Returns
    /// false at once where the leader cannot be watched.
    pub(crate) fn wait_leader(
        &self,
        _leader: &std::process::Child,
        limit: std::time::Duration,
    ) -> bool {
        #[cfg(target_os = "linux")]
        {
            use rustix::{
                event::{PollFd, PollFlags, Timespec, poll},
                process::{PidfdFlags, pidfd_open},
            };
            let Ok(pidfd) = pidfd_open(self.group, PidfdFlags::empty()) else {
                return false;
            };
            let timeout = Timespec::try_from(limit).unwrap_or(Timespec {
                tv_sec: i64::MAX,
                tv_nsec: 0,
            });
            poll(&mut [PollFd::new(&pidfd, PollFlags::IN)], Some(&timeout)).is_ok()
        }
        #[cfg(target_os = "macos")]
        {
            child_tree_macos::wait_exit(self.group.as_raw_nonzero().get(), limit).is_ok()
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = limit;
            false
        }
    }
}
