//! Own a child process and its descendants with one API on every OS.
//!
//! [`spawn`] starts a child as the root of a [`Tree`] and returns the
//! standard [`Child`] together with the tree. The caller keeps the `Child`:
//! its pipes, `try_wait`, and `wait` work as usual. The tree stops the child
//! and its descendants: [`Tree::kill`] at once, [`Tree::stop`] after a grace
//! period, in steps with [`Tree::request_stop`] and [`Tree::wait_empty`], or
//! after the child alone has exited ([`Tree::wait_timeout`]). [`Tree::detach`]
//! lets them run on, as dropping a std `Child` does. With the `tokio` feature,
//! `child_tree::tokio` offers the same for `tokio::process`.
//!
//! What a tree can guarantee depends on the OS and is reported at run time by
//! [`Tree::containment`]:
//!
//! | | Windows (Job Object) | Linux, delegated cgroup | Linux and macOS (process group) |
//! |---|---|---|---|
//! | Descendant that leaves the group (`setsid`, `setpgid`) | stopped | stopped, except in the spawn race | not stopped |
//! | Owner crashes | descendants stop | descendants remain until `linux::sweep_stale_cgroups` | descendants remain |
//! | Polite stop ([`Tree::request_stop`]) | none by default (ask the child, for example by closing stdin); Ctrl+Break with [`Options::windows_ctrl_break`] | `SIGTERM` to every member and to the group | `SIGTERM` to the group |
//! | [`Containment::escapes`] | `All` | `AllExceptSpawnRace` | `NotStopped` |
//!
//! On every OS the child gets its own process group, so a terminal's Ctrl+C
//! reaches only the owner, which then stops the tree. Because a new process
//! group is always created, the child does not receive the console's Ctrl+C.
//!
//! Every setting is passed in code: [`Options`] (Windows creation flags,
//! [`linux::CgroupPolicy`] and the drain limit), the `grace` of
//! [`Tree::stop`], the limits of the waits, and the `tokio` feature. child-tree
//! reads no environment variables and no configuration files. The
//! [configuration reference](https://github.com/fujimogn/child-tree/blob/HEAD/docs/reference.md#configure-it-in-code-not-the-environment)
//! lists the settings and defaults.

#![forbid(unsafe_code)]

use std::{
    io,
    process::{Child, Command, ExitStatus},
    thread,
    time::{Duration, Instant},
};
use wait::{DRAIN_LIMIT, Deadline, Limit, Poll, pause, remaining};

#[cfg(feature = "tokio")]
pub mod tokio;

#[cfg(target_os = "linux")]
mod linux_sys;
#[cfg(target_os = "macos")]
mod macos_sys;
#[cfg(unix)]
#[path = "unix.rs"]
mod sys;
#[cfg(windows)]
#[path = "windows.rs"]
mod sys;
mod wait;

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn is_errno(error: &io::Error, errno: rustix::io::Errno) -> bool {
    error.raw_os_error() == Some(errno.raw_os_error())
}

/// The mechanism that holds a tree.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[non_exhaustive]
pub enum Backend {
    /// A Windows Job Object that kills its processes when closed.
    JobObject,
    /// A Linux cgroup v2 in a delegated subtree.
    Cgroup,
    /// A Unix process group led by the child.
    ProcessGroup,
}

/// Which descendants that try to leave the tree are still stopped.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[non_exhaustive]
pub enum Escapes {
    /// A descendant that leaves the process group is not stopped.
    NotStopped,
    /// Every descendant is stopped, except one that is in neither the tree's
    /// cgroups nor its process group: one that leaves the group and loses its
    /// parent before the move into the cgroup finishes, or one that leaves
    /// the group and, at any time, moves itself out of the tree's cgroups.
    /// With the subreaper on, a group member that moved to a cgroup other
    /// than the owner's or the tree's is not reaped by the tree either, so
    /// the group does not empty while its zombie lasts.
    AllExceptSpawnRace,
    /// No descendant can leave.
    All,
}

/// What a tree guarantees, as decided when it was spawned.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[non_exhaustive]
pub struct Containment {
    /// The mechanism in use.
    pub backend: Backend,
    /// Which escaping descendants are still stopped.
    pub escapes: Escapes,
    /// Whether descendants stop when the owning process dies abruptly.
    pub stops_on_owner_crash: bool,
    /// On Linux, why the process group is used instead of a cgroup.
    pub fallback: Option<FallbackReason>,
}

/// Why a Linux tree uses the process group instead of a cgroup.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[non_exhaustive]
pub enum FallbackReason {
    /// [`linux::CgroupPolicy::Off`] was chosen.
    Disabled,
    /// No cgroup v2 hierarchy is mounted, or this process is not in it.
    NoUnifiedHierarchy,
    /// Neither this process's cgroup nor an ancestor is delegated.
    NotDelegated,
    /// Creating the tree's cgroup failed.
    CreateFailed(io::ErrorKind),
    /// The kernel lacks `cgroup.kill` (before Linux 5.14).
    NoCgroupKill,
    /// Moving the child into the cgroup failed.
    AddFailed(io::ErrorKind),
}

/// Linux-only settings. They are accepted on every OS so that callers need no
/// `cfg`; elsewhere they have no effect or return `Unsupported`.
pub mod linux {
    use std::{io, path::PathBuf};

    /// Whether a tree uses a cgroup v2.
    #[derive(Clone, Debug, Default, Eq, PartialEq)]
    #[non_exhaustive]
    pub enum CgroupPolicy {
        /// Use a cgroup when this process's cgroup or an ancestor is marked
        /// delegated (`user.delegate`), otherwise the process group.
        #[default]
        Auto,
        /// Always use the process group.
        Off,
        /// Use a cgroup below this process's cgroup, which the caller states
        /// is delegated: an ancestor (or itself) at this path. A wrong path is
        /// an error rather than a fallback.
        Delegated(PathBuf),
    }

    /// Make this process the subreaper of its descendants, so that members
    /// orphaned inside a tree are reparented here and reaped by the tree.
    ///
    /// Process-wide and permanent. Needs Linux 5.4 or later; other OSes
    /// return `Unsupported`. Only members of a tree are reaped; other
    /// orphans become this process's children and are left to the caller.
    pub fn enable_subreaper() -> io::Result<()> {
        #[cfg(target_os = "linux")]
        return crate::linux_sys::enable_subreaper();
        #[cfg(not(target_os = "linux"))]
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the subreaper is Linux-only",
        ))
    }

    /// Clean up cgroups left by owners that have died and retry cleanup
    /// this process could not finish. It kills remaining members only for
    /// owners in the same PID and time namespaces. Older groups without
    /// namespace information are removed only when empty. Returns the
    /// number of stale cgroups selected. Call at startup; other OSes return 0.
    pub fn sweep_stale_cgroups() -> io::Result<usize> {
        #[cfg(target_os = "linux")]
        return crate::linux_sys::sweep_stale_cgroups();
        #[cfg(not(target_os = "linux"))]
        Ok(0)
    }
}

/// What is left of a tree, as [`Tree::state`] reports it.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[non_exhaustive]
pub enum TreeState {
    /// The leader or another member is alive, or the leader has exited but
    /// has not been reaped yet.
    Running,
    /// The leader has been reaped and no member is alive, but the process
    /// group still contains zombies. Nothing is left to stop; once this is
    /// reported the tree sends no more signals and keeps reporting
    /// `Unreaped`, since the group's ID may be reused after reaping. Never on
    /// Windows, where a Job Object does not count exited processes. On Unix
    /// it comes from the process group. A Linux cgroup can have no live
    /// members while the associated process group still has zombies.
    Unreaped,
    /// The leader has been reaped and nothing of the tree is left.
    Empty,
}

impl TreeState {
    /// True for `Unreaped` and `Empty`: no member of the tree is alive.
    pub(crate) fn is_settled(self) -> bool {
        !matches!(self, Self::Running)
    }
}

/// The parts of a std or tokio child that a tree reads.
trait Leader {
    /// The PID the child reports; tokio reports `None` once it has reaped it.
    fn pid(&self) -> Option<u32>;
    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>>;
}

impl Leader for Child {
    fn pid(&self) -> Option<u32> {
        Some(self.id())
    }

    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        Child::try_wait(self)
    }
}

#[cfg(feature = "tokio")]
impl Leader for ::tokio::process::Child {
    fn pid(&self) -> Option<u32> {
        self.id()
    }

    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        ::tokio::process::Child::try_wait(self)
    }
}

/// The result of [`Tree::stop`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct Stopped {
    /// True when the grace period ran out and the tree was killed.
    pub forced: bool,
    /// The child's exit status, if it was reaped.
    pub status: Option<ExitStatus>,
    /// Processes in the tree when the stop began, where the backend can
    /// count them. With a cgroup, only the cgroup's members are counted, not
    /// a group member left outside it.
    pub observed: Option<u32>,
    /// Processes killed after the grace period, where the backend can count
    /// them, counted the same way as `observed`.
    pub killed: Option<u32>,
}

/// Why [`Tree::detach`] (or `tokio::Tree::detach`) failed, with the tree,
/// which still holds its processes, as [`std::io::IntoInnerError`] hands
/// back its writer. Dropping the error drops the tree, which kills them;
/// converting it into an [`io::Error`] does too.
#[derive(Debug)]
pub struct DetachError<T = Tree> {
    tree: Box<T>,
    error: io::Error,
}

impl<T> DetachError<T> {
    /// The error from the OS.
    pub fn error(&self) -> &io::Error {
        &self.error
    }

    /// The tree, to close or to detach again.
    pub fn into_inner(self) -> T {
        *self.tree
    }

    /// The error from the OS; the tree is dropped, which kills it.
    pub fn into_error(self) -> io::Error {
        self.error
    }

    /// The error from the OS and the tree.
    pub fn into_parts(self) -> (io::Error, T) {
        (self.error, *self.tree)
    }
}

impl<T> From<DetachError<T>> for io::Error {
    /// The error from the OS; the tree is dropped, which kills it.
    fn from(error: DetachError<T>) -> Self {
        error.error
    }
}

impl<T> std::fmt::Display for DetachError<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "cannot detach the tree: {}", self.error)
    }
}

impl<T: std::fmt::Debug> std::error::Error for DetachError<T> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

/// The child and every descendant the backend can hold.
///
/// Dropping a tree kills what is left of it without waiting. Prefer
/// [`Tree::close`], which waits for the tree to empty, or [`Tree::detach`]
/// to leave it running.
///
/// `Tree` is `Send` and `Sync`.
#[derive(Debug)]
pub struct Tree {
    inner: sys::Tree,
    drain_limit: Limit,
}

/// How to spawn a tree. Each setting applies only on the OS it names and is
/// ignored elsewhere, so one value serves every OS.
#[derive(Clone, Debug)]
pub struct Options {
    windows_creation_flags: u32,
    windows_ctrl_break: bool,
    pub(crate) cgroup: linux::CgroupPolicy,
    drain_limit: Duration,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            windows_creation_flags: 0,
            windows_ctrl_break: false,
            cgroup: linux::CgroupPolicy::default(),
            drain_limit: DRAIN_LIMIT,
        }
    }
}

impl Options {
    /// The defaults: no extra flags, [`linux::CgroupPolicy::Auto`], and a
    /// drain limit of 5 seconds.
    pub fn new() -> Self {
        Self::default()
    }

    /// How long [`Tree::stop`] and [`Tree::close`] wait for a killed tree to
    /// empty before reporting `TimedOut`. On Linux, it also bounds retrying
    /// the move out of a cgroup in `detach`. The default is 5 seconds. A limit
    /// too long to add to the clock, such as `Duration::MAX`, waits without
    /// a limit.
    pub fn drain_limit(mut self, limit: Duration) -> Self {
        self.drain_limit = limit;
        self
    }

    /// Windows creation flags to add to child-tree's own (suspended start and
    /// a new process group). Set them here, not with
    /// `CommandExt::creation_flags`, which [`spawn`] replaces. The command's
    /// flags are cleared afterwards so it can spawn without our flags.
    pub fn windows_creation_flags(mut self, flags: u32) -> Self {
        self.windows_creation_flags = flags;
        self
    }

    /// Whether [`Tree::request_stop`], and so [`Tree::stop`], sends
    /// `CTRL_BREAK_EVENT` to the child's console process group on Windows.
    /// Off by default, where the request does nothing on Windows.
    ///
    /// The event reaches only the members of the group that share this
    /// process's console. A child started with `CREATE_NO_WINDOW`,
    /// `DETACHED_PROCESS` or `CREATE_NEW_CONSOLE` (see
    /// [`Options::windows_creation_flags`]) does not receive it, nor does a
    /// descendant that starts a process group of its own, nor a process
    /// still starting, which is not on the console yet: send again to reach
    /// it. The group is named by the child's PID, so just before sending, the
    /// request checks that the child is still alive and sends nothing once it
    /// has exited, even to members still in the group. The request fails when this
    /// process has no console, as in a service; `stop` then skips it and
    /// kills at once. A process without a handler for the event exits; one
    /// with a handler may ignore it.
    pub fn windows_ctrl_break(mut self, send: bool) -> Self {
        self.windows_ctrl_break = send;
        self
    }

    /// Whether a Linux tree uses a cgroup v2. The default is
    /// [`linux::CgroupPolicy::Auto`].
    pub fn cgroup(mut self, policy: linux::CgroupPolicy) -> Self {
        self.cgroup = policy;
        self
    }
}

/// Spawn `command` as the root of a new tree with default [`Options`].
///
/// On Windows the child starts suspended, joins a kill-on-close job, and only
/// then runs, so it cannot create a descendant outside the job. On Unix the
/// child leads a new process group. Creation flags set on `command` itself
/// are replaced on Windows; pass extra flags through [`spawn_with`].
pub fn spawn(command: &mut Command) -> io::Result<(Child, Tree)> {
    spawn_with(command, &Options::default())
}

/// [`spawn`] with explicit [`Options`].
pub fn spawn_with(command: &mut Command, options: &Options) -> io::Result<(Child, Tree)> {
    let (child, inner) = sys::spawn(command, options)?;
    Ok((
        child,
        Tree {
            inner,
            drain_limit: Limit::new(options.drain_limit),
        },
    ))
}

impl Tree {
    /// What this tree guarantees.
    pub fn containment(&self) -> Containment {
        self.inner.containment()
    }

    /// The tree's cgroup directory when the cgroup backend is in use.
    pub fn cgroup_path(&self) -> Option<&std::path::Path> {
        self.inner.cgroup_path()
    }

    /// Ask the tree to stop, without waiting. On Unix this sends `SIGTERM`
    /// to the process group, and with a cgroup also to each member through a
    /// pidfd, so a member still in the group may receive it twice. Windows has
    /// no such signal and by default this does nothing: ask the child itself,
    /// for example by closing its stdin or sending a protocol message, or
    /// opt in to Ctrl+Break with [`Options::windows_ctrl_break`].
    ///
    /// Nothing is sent once the tree has been seen settled (see
    /// [`TreeState`]), since the group's ID may have been reused.
    pub fn request_stop(&mut self) -> io::Result<()> {
        self.inner.request_stop()
    }

    /// Kill every process the tree holds, at once, without waiting.
    pub fn kill(&mut self) -> io::Result<()> {
        self.inner.kill()
    }

    /// What is left of the tree. `child` must be the child returned with
    /// this tree; it is reaped here if it has exited, so that an unreaped
    /// leader does not keep the tree alive. Its status stays in `child` for
    /// a later `wait`.
    pub fn state(&mut self, child: &mut Child) -> io::Result<TreeState> {
        self.state_of(child)
    }

    fn state_of(&mut self, child: &mut impl Leader) -> io::Result<TreeState> {
        self.check_leader(child.pid())?;
        // The leader is checked first: a backend may count it as gone a
        // moment before its exit can be reaped.
        if child.try_wait()?.is_none() {
            return Ok(TreeState::Running);
        }
        self.inner.state()
    }

    /// Wait up to `limit` for the leader alone to exit, and reap it. Returns
    /// its status, or `None` when the limit ran out. The rest of the tree is
    /// not touched: when the leader exits, its descendants may still run.
    /// Then choose: [`Tree::close`] stops them, [`Tree::detach`] leaves them
    /// running. A `limit` too long to add to the clock, such as
    /// `Duration::MAX`, waits without a limit.
    ///
    /// The shape follows the unstable `std::process::Child::wait_timeout`.
    pub fn wait_timeout(
        &mut self,
        child: &mut Child,
        limit: Duration,
    ) -> io::Result<Option<ExitStatus>> {
        self.check_leader(Some(child.id()))?;
        let status = self.wait_child(child, &mut Deadline::after(limit), &mut Poll::new())?;
        if status.is_some() {
            // Settle an already-empty group before its ID can be reused.
            self.observe_members()?;
        }
        Ok(status)
    }

    fn wait_child(
        &self,
        child: &mut Child,
        deadline: &mut Deadline,
        poll: &mut Poll,
    ) -> io::Result<Option<ExitStatus>> {
        loop {
            if let Some(status) = child.try_wait()? {
                return Ok(Some(status));
            }
            let Some(wait) = pause(poll, deadline.get()) else {
                return Ok(None);
            };
            self.pause_for_leader(child, deadline.get(), wait)?;
        }
    }

    /// Wait up to `limit` for the tree to settle: for the leader to be
    /// reaped and no member to be alive. Returns the last state seen, which
    /// is [`TreeState::Running`] when the limit ran out; nothing is killed,
    /// so the caller decides what to do next. Once the leader has exited,
    /// the first member observation runs to completion even at a zero limit.
    /// Observations already in progress can finish after the deadline.
    /// A `limit` too long to add to the clock, such as `Duration::MAX`, waits
    /// without a limit.
    pub fn wait_empty(&mut self, child: &mut Child, limit: Duration) -> io::Result<TreeState> {
        self.check_leader(Some(child.id()))?;
        self.settle(child, Deadline::after(limit))
    }

    fn settle(&mut self, child: &mut Child, mut deadline: Deadline) -> io::Result<TreeState> {
        let mut poll = Poll::new();
        // Watch the leader first. Once reaped, only the other group members
        // can still keep the tree alive, so poll the group's state.
        if self.wait_child(child, &mut deadline, &mut poll)?.is_none() {
            return Ok(TreeState::Running);
        }
        let until = deadline.get();
        let mut state = self.observe_members()?;
        while !state.is_settled() {
            let Some(wait) = pause(&mut poll, until) else {
                break;
            };
            thread::sleep(wait);
            state = self.observe_members_until(until)?;
        }
        Ok(state)
    }

    fn observe_members(&mut self) -> io::Result<TreeState> {
        self.inner.state()
    }

    fn observe_members_until(&mut self, deadline: Option<Instant>) -> io::Result<TreeState> {
        #[cfg(unix)]
        {
            self.inner.state_until(deadline)
        }
        #[cfg(not(unix))]
        {
            let _ = deadline;
            self.observe_members()
        }
    }

    fn pause_for_leader(
        &self,
        child: &mut Child,
        deadline: Option<Instant>,
        fallback: Duration,
    ) -> io::Result<()> {
        // The caller has checked that the child is still unreaped. Its PID
        // therefore identifies it throughout the OS wait.
        let left = remaining(deadline, Duration::MAX);
        if self.inner.wait_leader(left) && child.try_wait()?.is_some() {
            return Ok(());
        }
        // A wait can finish before the child can be reaped. Back off if it
        // did, or if there was no OS wait implementation.
        let wait = remaining(deadline, fallback).min(fallback);
        if !wait.is_zero() {
            thread::sleep(wait);
        }
        Ok(())
    }

    /// Stop the tree in steps: [`Tree::request_stop`], [`Tree::wait_empty`]
    /// up to `grace`, then, if the tree is still running, [`Tree::kill`] and
    /// a wait up to [`Options::drain_limit`]. Fails with `TimedOut` if the
    /// killed tree does not settle within the drain limit. A `grace` too long
    /// to add to the clock, such as `Duration::MAX`, waits without a limit.
    /// If the request fails on any OS, for example a signal refused with
    /// `EPERM` or Ctrl+Break without a console, `stop` does not wait for
    /// `grace` and kills at once; calling [`Tree::request_stop`] directly
    /// reports that error instead.
    ///
    /// Call the steps directly to choose another order, for example to wait
    /// for a protocol message without sending `SIGTERM`.
    pub fn stop(&mut self, child: &mut Child, grace: Duration) -> io::Result<Stopped> {
        self.check_leader(Some(child.id()))?;
        let (mut stopped, grace) = self.begin_stop(grace);
        if self.wait_empty(child, grace)? == TreeState::Running {
            self.force_stop(&mut stopped)?;
            if self.wait_empty(child, self.drain_limit.get())? == TreeState::Running {
                return Err(drain_timeout());
            }
        }
        stopped.status = child.try_wait()?;
        Ok(stopped)
    }

    fn begin_stop(&mut self, grace: Duration) -> (Stopped, Duration) {
        let stopped = Stopped {
            forced: false,
            status: None,
            observed: self.inner.count(),
            killed: None,
        };
        // A request that cannot be sent, such as Ctrl+Break without a
        // console, is skipped: nothing is waited for, and the tree is killed.
        let grace = if self.request_stop().is_ok() {
            grace
        } else {
            Duration::ZERO
        };
        (stopped, grace)
    }

    fn force_stop(&mut self, stopped: &mut Stopped) -> io::Result<()> {
        stopped.forced = true;
        stopped.killed = self.inner.count();
        self.kill()
    }

    /// Kill what is left of the tree and wait up to [`Options::drain_limit`]
    /// for it to settle, then release what holds it. Fails with `TimedOut`
    /// if the tree does not settle in time.
    pub fn close(mut self, child: &mut Child) -> io::Result<()> {
        self.check_leader(Some(child.id()))?;
        self.kill()?;
        let deadline = Deadline::after(self.drain_limit.get());
        if self.settle(child, deadline)? == TreeState::Running {
            return Err(drain_timeout());
        }
        self.finish();
        Ok(())
    }

    fn finish(&mut self) {
        self.inner.finish();
    }

    /// Stop holding the tree and leave what is left of it running, as
    /// dropping a std `Child` does. Afterwards the tree no longer stops its
    /// processes, not even when this process exits or crashes.
    ///
    /// On Windows the job's kill-on-close limit is cleared and the job is
    /// closed; the processes stay in the job. With a Linux cgroup, the
    /// members are moved back to this process's cgroup and the tree's cgroup
    /// is removed, so that [`linux::sweep_stale_cgroups`] never finds them.
    /// If that fails, the error hands the tree back, still holding its
    /// processes; the members already moved are put back as far as the
    /// kernel allows, and one that cannot be is left in this process's
    /// cgroup. The move on Linux uses [`Options::drain_limit`] as its retry
    /// deadline. Exhausting the retry time returns `TimedOut`; the error
    /// reports any member that could not be moved back. With a process group
    /// nothing is sent. The caller still owns `Child`: wait for it, or drop
    /// it, as usual.
    pub fn detach(mut self) -> Result<(), DetachError> {
        match self.inner.detach(self.drain_limit.get()) {
            Ok(()) => Ok(()),
            Err(error) => Err(DetachError {
                tree: Box::new(self),
                error,
            }),
        }
    }

    /// `pid` is the PID the caller's child reports, `None` once reaped.
    fn check_leader(&self, pid: Option<u32>) -> io::Result<()> {
        match pid {
            Some(pid) if pid != self.inner.leader() => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the child does not lead this tree",
            )),
            _ => Ok(()),
        }
    }
}

fn drain_timeout() -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        "the killed tree did not empty in time",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Once `wait_timeout` has reaped a leader that was alone, the group is
    /// settled, so a later `kill` cannot reach a reused group ID.
    #[cfg(unix)]
    #[test]
    fn wait_timeout_settles_an_emptied_group() {
        let options = Options::new().cgroup(linux::CgroupPolicy::Off);
        let (mut child, mut tree) =
            spawn_with(Command::new("/bin/sh").args(["-c", "exit 0"]), &options).unwrap();
        let status = tree
            .wait_timeout(&mut child, Duration::from_secs(20))
            .unwrap();
        assert!(status.is_some());
        assert_eq!(tree.inner.settled(), Some(TreeState::Empty));
    }

    #[cfg(unix)]
    fn exited_tree() -> (Child, Tree) {
        let options = Options::new().cgroup(linux::CgroupPolicy::Off);
        let (mut child, tree) = spawn_with(&mut Command::new("/usr/bin/true"), &options).unwrap();
        child.wait().unwrap();
        (child, tree)
    }

    #[cfg(unix)]
    #[test]
    fn zero_limit_reports_an_exited_tree_as_empty() {
        let (mut child, mut tree) = exited_tree();
        assert_eq!(
            tree.wait_empty(&mut child, Duration::ZERO).unwrap(),
            TreeState::Empty
        );
    }

    #[cfg(unix)]
    #[test]
    fn zero_limit_does_not_force_an_exited_tree() {
        let (mut child, mut tree) = exited_tree();
        assert!(!tree.stop(&mut child, Duration::ZERO).unwrap().forced);
    }

    #[cfg(unix)]
    #[test]
    fn zero_limit_remembers_an_empty_process_group() {
        let (mut child, mut tree) = exited_tree();
        let _ = tree.wait_empty(&mut child, Duration::ZERO).unwrap();
        assert_eq!(tree.inner.settled(), Some(TreeState::Empty));
    }

    /// The drain limit defaults to 5 seconds and reaches the tree that
    /// `spawn_with` returns, where `stop` and `close` read it.
    #[test]
    fn drain_limit_reaches_the_tree() {
        assert_eq!(Options::new().drain_limit, Duration::from_secs(5));
        let limit = Duration::from_millis(1234);
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.arg("--list").stdout(std::process::Stdio::null());
        let (mut child, tree) =
            spawn_with(&mut command, &Options::new().drain_limit(limit)).unwrap();
        assert_eq!(tree.drain_limit.get(), limit);
        tree.close(&mut child).unwrap();
    }
}
