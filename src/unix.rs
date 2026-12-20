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
    time::{Duration, Instant},
};

use rustix::process::{Pid, Signal, kill_process_group, test_kill_process_group};

#[cfg(target_os = "linux")]
use crate::linux_sys as observation;
#[cfg(target_os = "linux")]
use crate::linux_sys::{self, Cgroup, Ledger, Pending, Placement};
#[cfg(target_os = "macos")]
use crate::macos_sys as observation;
use crate::wait::{Scan, remaining};
use crate::{Backend, Containment, Escapes, Options, TreeState};

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod observation {
    use rustix::process::Pid;
    use std::time::Duration;

    pub(super) fn wait_leader(_: Pid, _: Duration) -> bool {
        false
    }
    pub(super) fn group_zombies(_: i32) -> Option<bool> {
        None
    }
    pub(super) fn count_group(_: i32) -> Option<u32> {
        None
    }
}
#[cfg(target_os = "linux")]
use crate::{FallbackReason, is_errno};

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
    decision: Option<Placement>,
    #[cfg(target_os = "linux")]
    strict: bool,
}

impl Hold {
    #[cfg(target_os = "linux")]
    fn prepare(options: &Options) -> io::Result<Self> {
        linux_sys::drain_pending();
        Ok(Self {
            decision: Some(linux_sys::decide(&options.cgroup)?),
            strict: options.cgroup.is_strict(),
        })
    }

    /// Take the cgroup decision out; the emptied hold then drops without
    /// removing anything.
    #[cfg(target_os = "linux")]
    fn into_decision(mut self) -> (Placement, bool) {
        let decision = self
            .decision
            .take()
            .unwrap_or(Placement::Fallback(FallbackReason::Disabled));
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
                Placement::Cgroup(cgroup) => match cgroup.add(leader) {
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
                Placement::Fallback(reason) => (None, Some(reason)),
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
        if let Some(Placement::Cgroup(cgroup)) = self.decision.take() {
            let _ = cgroup.remove();
        }
    }
}

impl Tree {
    fn group_id(&self) -> i32 {
        self.group.as_raw_nonzero().get()
    }

    /// Wait for a leader the caller has not reaped yet.
    pub(crate) fn wait_leader(&self, limit: std::time::Duration) -> bool {
        observation::wait_leader(self.group, limit)
    }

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
        self.state_until(None)
    }

    pub(crate) fn state_until(&mut self, deadline: Option<Instant>) -> io::Result<TreeState> {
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
        self.group_state(deadline)
    }

    /// The state of the process group, remembered once settled so that a
    /// reused group ID is never mistaken for the tree.
    fn group_state(&mut self, deadline: Option<Instant>) -> io::Result<TreeState> {
        if let Some(state) = self.settled {
            return Ok(state);
        }
        match test_kill_process_group(self.group) {
            // Linux accepts a signal to a zombie; macOS reports EPERM for it.
            #[cfg(target_os = "linux")]
            Ok(()) => self.zombies_only(deadline),
            #[cfg(not(target_os = "linux"))]
            Ok(()) => Ok(TreeState::Running),
            Err(rustix::io::Errno::SRCH) => {
                self.settled = Some(TreeState::Empty);
                Ok(TreeState::Empty)
            }
            // A zombie, or a member owned by another user.
            Err(rustix::io::Errno::PERM) => self.zombies_only(deadline),
            Err(error) => Err(error.into()),
        }
    }

    /// `Unreaped` when every member of the group is a zombie, settled so
    /// that no signal is sent again; otherwise `Running`.
    fn zombies_only(&mut self, deadline: Option<Instant>) -> io::Result<TreeState> {
        let group = self.group_id();
        if confirm_zombies(
            &mut self.scan,
            || remaining(deadline, Duration::MAX).is_zero(),
            || observation::group_zombies(group),
        ) {
            self.settled = Some(TreeState::Unreaped);
            Ok(TreeState::Unreaped)
        } else {
            Ok(TreeState::Running)
        }
    }

    /// Live members of the cgroup or process group, where the OS can count them.
    pub(crate) fn count(&self) -> Option<u32> {
        #[cfg(target_os = "linux")]
        if let Some(cgroup) = &self.cgroup {
            let mut reader = linux_sys::StatReader::default();
            let live = cgroup
                .members()
                .into_iter()
                .filter(|&pid| reader.read(pid).is_some_and(|stat| !stat.is_zombie()))
                .count();
            return u32::try_from(live).ok();
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if self.settled.is_some() {
            return Some(0);
        }
        observation::count_group(self.group_id())
    }

    /// After the tree emptied in `close`: remove the cgroup, or leave it on
    /// the pending list if the kernel has not released it yet.
    #[cfg(target_os = "linux")]
    pub(crate) fn finish(&mut self) {
        if let Some(cgroup) = self.cgroup.take() {
            let leader = self.group_id();
            cgroup.reap_orphans(&mut self.ledger, leader);
            let cgroup = (!cgroup.remove().unwrap_or(false)).then_some(cgroup);
            self.leave_pending(cgroup);
        }
        linux_sys::drain_pending();
    }

    #[cfg(target_os = "linux")]
    fn leave_pending(&mut self, cgroup: Option<Cgroup>) {
        if cgroup.is_some() || !self.ledger.is_empty() {
            linux_sys::push_pending(Pending {
                cgroup,
                leader: self.group_id(),
                ledger: std::mem::take(&mut self.ledger),
            });
        }
    }

    #[cfg(not(target_os = "linux"))]
    pub(crate) fn finish(&mut self) {}

    /// Stop holding the tree and leave what is left running. With a cgroup,
    /// its members go back to this process's cgroup and the cgroup is
    /// removed. On failure, the tree is returned and moved members are
    /// restored where possible.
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
        if linux_sys::subreaper_enabled() {
            // With a cgroup, a group member left outside it is still part of
            // the tree and may be orphaned here, so both are recorded.
            let mut members = self
                .cgroup
                .as_ref()
                .map(Cgroup::members)
                .unwrap_or_default();
            if self.settled.is_none() {
                let group = self.group_id();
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
            let leader = self.group_id();
            self.ledger.record(members, leader);
        }
    }

    fn signal(&mut self, signal: Signal) -> io::Result<()> {
        if self.settled.is_some() {
            return Ok(());
        }
        self.settled = signal_state(
            kill_process_group(self.group, signal),
            || observation::group_zombies(self.group_id()),
            || test_kill_process_group(self.group),
        )?;
        Ok(())
    }
}

fn signal_state(
    result: rustix::io::Result<()>,
    group_zombies: impl FnOnce() -> Option<bool>,
    test_group: impl FnOnce() -> rustix::io::Result<()>,
) -> io::Result<Option<TreeState>> {
    use rustix::io::Errno;

    match result {
        Ok(()) => Ok(None),
        Err(Errno::SRCH) => Ok(Some(TreeState::Empty)),
        // macOS refuses a signal to a group of zombies: nothing is left
        // to stop, but the leader may still need to be reaped.
        Err(Errno::PERM) if group_zombies() == Some(true) => Ok(None),
        // The last member may have been reaped before the listing.
        Err(Errno::PERM) if cfg!(target_os = "macos") && test_group() == Err(Errno::SRCH) => {
            Ok(Some(TreeState::Empty))
        }
        Err(error) => Err(error.into()),
    }
}

#[cfg(target_os = "macos")]
#[test]
fn permission_denied_confirms_the_group_disappeared_before_listing() {
    use rustix::io::Errno;

    // The last orphan was reaped between the signal and the listing.
    let settled = signal_state(Err(Errno::PERM), || Some(false), || Err(Errno::SRCH));
    assert_eq!(settled.unwrap(), Some(TreeState::Empty));

    for still_unconfirmed in [Ok(()), Err(Errno::PERM), Err(Errno::INTR)] {
        let result = signal_state(Err(Errno::PERM), || Some(false), || still_unconfirmed);
        assert_eq!(
            result.unwrap_err().raw_os_error(),
            Some(Errno::PERM.raw_os_error())
        );
    }
}

// A scan is not a snapshot. Settling is final, so a second scan must agree.
fn confirm_zombies(
    scan: &mut Scan,
    mut expired: impl FnMut() -> bool,
    mut observe: impl FnMut() -> Option<bool>,
) -> bool {
    !expired() && scan.due() && observe() == Some(true) && !expired() && observe() == Some(true)
}

#[cfg(test)]
#[test]
fn zombie_confirmation_starts_only_scans_with_time_left() {
    use std::cell::Cell;

    let expired = Cell::new(true);
    let observations = Cell::new(0);
    let mut scan = Scan::new();
    assert!(scan.due());
    let mut observe = || {
        observations.set(observations.get() + 1);
        expired.set(true);
        Some(true)
    };

    assert!(!confirm_zombies(&mut scan, || expired.get(), &mut observe));
    assert_eq!(observations.get(), 0);
    // The attempt above must not consume the first scheduled scan.
    expired.set(false);
    assert!(!confirm_zombies(&mut scan, || expired.get(), &mut observe));
    assert_eq!(observations.get(), 1);
}

#[cfg(target_os = "linux")]
fn cgroup_kill_result(cgroup: io::Result<()>, group: io::Result<()>) -> io::Result<()> {
    match group {
        Err(error) if cgroup.is_ok() && is_errno(&error, rustix::io::Errno::PERM) => {
            // The cgroup kill succeeded. The subsequent settle check still
            // reports a live process left outside the cgroup.
            Ok(())
        }
        result => result.and(cgroup),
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
            self.leave_pending(cgroup);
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
            decision: Some(Placement::Cgroup(Cgroup::at(
                "/nonexistent/child-tree-test".into(),
            ))),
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
