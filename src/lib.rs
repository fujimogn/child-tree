//! Own a child process and its descendants with one API on every OS.
//!
//! [`spawn`] starts a child as the root of a [`Tree`] and returns the
//! standard [`Child`] together with the tree. The caller keeps the `Child`:
//! its pipes, `try_wait`, and `wait` work as usual. The tree stops the child
//! and its descendants: [`Tree::kill`] at once, [`Tree::stop`] after a grace
//! period.
//!
//! What a tree can guarantee depends on the OS and is reported at run time by
//! [`Tree::containment`]:
//!
//! | | Windows (Job Object) | Linux and macOS (process group) |
//! |---|---|---|
//! | Descendant that leaves the group (`setsid`, `setpgid`) | stopped | not stopped |
//! | Owner crashes | descendants stop | descendants remain |
//! | Polite stop signal | none (ask the child, for example by closing stdin) | `SIGTERM` |
//!
//! On every OS the child gets its own process group, so a terminal's Ctrl+C
//! reaches only the owner, which then stops the tree. Because a new process
//! group is always created, the child does not receive the console's Ctrl+C.
//!
//! Every setting is passed in code: [`Options`] (Windows creation flags and
//! [`linux::CgroupPolicy`]), the `grace` of [`Tree::stop`], and the `tokio`
//! feature. child-tree reads no environment variables and no configuration
//! files. The README's section "Configure it in code, not the environment" lists every setting, its
//! default, and the values that are fixed.

#![forbid(unsafe_code)]

use std::{
    io,
    process::{Child, Command, ExitStatus},
    thread,
    time::{Duration, Instant},
};

#[cfg(target_os = "linux")]
mod linux_sys;
#[cfg(unix)]
#[path = "unix.rs"]
mod sys;
#[cfg(windows)]
#[path = "windows.rs"]
mod sys;

/// The default of [`Options::drain_limit`].
const DRAIN_LIMIT: Duration = Duration::from_secs(5);

/// A limit kept in a tree as nanoseconds, in 8 bytes instead of a
/// `Duration`'s 16: a tree and a `Child` together then stay within 128
/// bytes, which the compiler moves without a call to `memcpy`. A limit
/// beyond `u64::MAX` nanoseconds, about 584 years, means no limit.
#[derive(Clone, Copy, Debug)]
struct Limit(u64);

impl Limit {
    fn new(limit: Duration) -> Self {
        Self(u64::try_from(limit.as_nanos()).unwrap_or(u64::MAX))
    }

    fn get(self) -> Duration {
        if self.0 == u64::MAX {
            Duration::MAX
        } else {
            Duration::from_nanos(self.0)
        }
    }
}

/// Waits between emptiness checks: short at first, since a killed tree
/// usually empties within a millisecond, then doubling up to 10 ms.
struct Poll(Duration);

impl Poll {
    const FIRST: Duration = Duration::from_micros(50);
    const MAX: Duration = Duration::from_millis(10);

    fn new() -> Self {
        Self(Self::FIRST)
    }

    fn next(&mut self) -> Duration {
        let wait = self.0;
        self.0 = (self.0 * 2).min(Self::MAX);
        wait
    }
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

    /// Kill and remove cgroups left by owners that have died, and retry
    /// cleanup this process could not finish. Returns the stale cgroups
    /// found. Call it at startup; other OSes return 0.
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
    /// The leader has been reaped and no member is alive, but a member has
    /// exited and waits to be reaped by its parent, which is not this
    /// process. Nothing is left to stop; once this is reported the tree
    /// sends no more signals and keeps reporting `Unreaped`, since the
    /// group's ID may be reused after the zombies are reaped. Never on
    /// Windows, where a Job Object does not count exited processes. On Unix
    /// it comes from the process group: with a cgroup, which does not count
    /// zombies either, a member of the group left outside the cgroup can
    /// still be one.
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

/// Why [`Tree::detach`] failed, with the tree, which still holds its
/// processes, as [`std::io::IntoInnerError`] hands back its writer.
/// Dropping the error drops the tree, which kills them; converting it into
/// an [`io::Error`] does too.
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
    pub(crate) cgroup: linux::CgroupPolicy,
    drain_limit: Duration,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            windows_creation_flags: 0,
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
    /// empty before reporting `TimedOut`. The default is 5 seconds. A limit
    /// too long to add to the clock, such as `Duration::MAX`, waits without
    /// a limit.
    pub fn drain_limit(mut self, limit: Duration) -> Self {
        self.drain_limit = limit;
        self
    }

    /// Windows creation flags to add to child-tree's own (suspended start and
    /// a new process group). Set them here, not with
    /// `CommandExt::creation_flags`, which [`spawn`] replaces.
    pub fn windows_creation_flags(mut self, flags: u32) -> Self {
        self.windows_creation_flags = flags;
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

/// [`spawn`] for a tokio command.
#[cfg(feature = "tokio")]
pub fn spawn_tokio(
    command: &mut tokio::process::Command,
) -> io::Result<(tokio::process::Child, Tree)> {
    spawn_tokio_with(command, &Options::default())
}

/// [`spawn_with`] for a tokio command.
#[cfg(feature = "tokio")]
pub fn spawn_tokio_with(
    command: &mut tokio::process::Command,
    options: &Options,
) -> io::Result<(tokio::process::Child, Tree)> {
    let (child, inner) = sys::spawn_tokio(command, options)?;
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
    /// no such signal and this does nothing: ask the child itself, for
    /// example by closing its stdin or sending a protocol message.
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

    /// [`Tree::state`] for a tokio child. A child that tokio has already
    /// reaped no longer reports its PID and is accepted as the leader without
    /// a check, so passing the wrong reaped child goes undetected.
    #[cfg(feature = "tokio")]
    pub fn state_tokio(&mut self, child: &mut ::tokio::process::Child) -> io::Result<TreeState> {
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
        let deadline = Instant::now().checked_add(limit);
        let mut poll = Poll::new();
        loop {
            if let Some(status) = child.try_wait()? {
                // The leader is reaped now, and its PID, the group's ID, may
                // be reused once the group empties. Look at the group while
                // the leader's exit is fresh, so that a group already empty
                // is settled and never signalled again.
                self.inner.state()?;
                return Ok(Some(status));
            }
            let Some(wait) = pause(&mut poll, deadline) else {
                return Ok(None);
            };
            // Where the leader can be watched, wake when it exits; the
            // backoff is the fallback. The leader is not reaped yet, so its
            // PID cannot be another process's.
            let left = deadline.map_or(Duration::MAX, |deadline| {
                deadline.saturating_duration_since(Instant::now())
            });
            if !self.inner.wait_leader(left) {
                thread::sleep(wait);
            }
        }
    }

    /// Wait up to `limit` for the tree to settle: for the leader to be
    /// reaped and no member to be alive. Returns the last state seen, which
    /// is [`TreeState::Running`] when the limit ran out; nothing is killed,
    /// so the caller decides what to do next. A `limit` too long to add to
    /// the clock, such as `Duration::MAX`, waits without a limit.
    pub fn wait_empty(&mut self, child: &mut Child, limit: Duration) -> io::Result<TreeState> {
        self.check_leader(Some(child.id()))?;
        self.settle(child, Deadline::after(limit))
    }

    fn settle(&mut self, child: &mut Child, mut deadline: Deadline) -> io::Result<TreeState> {
        let mut poll = Poll::new();
        loop {
            let state = self.state_of(child)?;
            if state.is_settled() {
                return Ok(state);
            }
            match pause(&mut poll, deadline.get()) {
                Some(wait) => thread::sleep(wait),
                None => return Ok(state),
            }
        }
    }

    /// Stop the tree in steps: [`Tree::request_stop`], [`Tree::wait_empty`]
    /// up to `grace`, then, if the tree is still running, [`Tree::kill`] and
    /// a wait up to [`Options::drain_limit`]. Fails with `TimedOut` if the
    /// killed tree does not settle within the drain limit. A `grace` too long
    /// to add to the clock, such as `Duration::MAX`, waits without a limit.
    ///
    /// Call the steps directly to choose another order, for example to wait
    /// for a protocol message without sending `SIGTERM`.
    pub fn stop(&mut self, child: &mut Child, grace: Duration) -> io::Result<Stopped> {
        self.check_leader(Some(child.id()))?;
        let mut stopped = Stopped {
            forced: false,
            status: None,
            observed: self.inner.count(),
            killed: None,
        };
        self.request_stop()?;
        if self.wait_empty(child, grace)? == TreeState::Running {
            stopped.forced = true;
            stopped.killed = self.inner.count();
            self.kill()?;
            if self.wait_empty(child, self.drain_limit.get())? == TreeState::Running {
                return Err(drain_timeout());
            }
        }
        stopped.status = child.try_wait()?;
        Ok(stopped)
    }

    /// [`Tree::stop`] for a tokio child, waiting without blocking the runtime.
    #[cfg(feature = "tokio")]
    pub async fn stop_async(
        &mut self,
        child: &mut ::tokio::process::Child,
        grace: Duration,
    ) -> io::Result<Stopped> {
        self.check_leader(child.id())?;
        let mut stopped = Stopped {
            forced: false,
            status: None,
            observed: self.inner.count(),
            killed: None,
        };
        self.request_stop()?;
        if self.settle_tokio(child, Deadline::after(grace)).await? == TreeState::Running {
            stopped.forced = true;
            stopped.killed = self.inner.count();
            self.kill()?;
            let deadline = Deadline::after(self.drain_limit.get());
            if self.settle_tokio(child, deadline).await? == TreeState::Running {
                return Err(drain_timeout());
            }
        }
        stopped.status = child.try_wait()?;
        Ok(stopped)
    }

    #[cfg(feature = "tokio")]
    async fn settle_tokio(
        &mut self,
        child: &mut ::tokio::process::Child,
        mut deadline: Deadline,
    ) -> io::Result<TreeState> {
        let mut poll = Poll::new();
        loop {
            let state = self.state_of(child)?;
            if state.is_settled() {
                return Ok(state);
            }
            match pause(&mut poll, deadline.get()) {
                Some(wait) => ::tokio::time::sleep(wait).await,
                None => return Ok(state),
            }
        }
    }

    /// Kill what is left of the tree and wait up to [`Options::drain_limit`]
    /// for it to settle, then release what holds it. Fails with `TimedOut`
    /// if the tree does not settle in time.
    pub fn close(mut self, child: &mut Child) -> io::Result<()> {
        self.check_leader(Some(child.id()))?;
        self.kill()?;
        let mut deadline = Deadline::after(self.drain_limit.get());
        // The leader usually goes last of the killed tree's first steps;
        // wake when it exits instead of at the next backoff step.
        // Only an unreaped leader is watched, so its PID cannot be another
        // process's by now.
        if child.try_wait()?.is_none() {
            // Start the clock before waiting, so the wait counts toward it.
            deadline.get();
            self.inner.wait_leader(self.drain_limit.get());
        }
        if self.settle(child, deadline)? == TreeState::Running {
            return Err(drain_timeout());
        }
        self.inner.finish();
        Ok(())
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
    /// cgroup. With a process group nothing is sent. The caller still owns
    /// `Child`: wait for it, or drop it, as usual.
    pub fn detach(mut self) -> Result<(), DetachError> {
        match self.inner.detach() {
            Ok(()) => Ok(()),
            Err(error) => Err(DetachError {
                tree: Box::new(self),
                error,
            }),
        }
    }

    /// [`Tree::close`] for a tokio child.
    #[cfg(feature = "tokio")]
    pub async fn close_async(mut self, child: &mut ::tokio::process::Child) -> io::Result<()> {
        self.check_leader(child.id())?;
        self.kill()?;
        let deadline = Deadline::after(self.drain_limit.get());
        if self.settle_tokio(child, deadline).await? == TreeState::Running {
            return Err(drain_timeout());
        }
        self.inner.finish();
        Ok(())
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

/// A deadline `limit` from the first time it is asked for, so that a wait
/// that ends at once never reads the clock. A limit too long to add to the
/// clock is no deadline.
struct Deadline {
    limit: Duration,
    at: Option<Option<Instant>>,
}

impl Deadline {
    fn after(limit: Duration) -> Self {
        Self { limit, at: None }
    }

    fn get(&mut self) -> Option<Instant> {
        *self
            .at
            .get_or_insert_with(|| Instant::now().checked_add(self.limit))
    }
}

/// The next wait of `poll`, cut to what is left before `deadline`; `None`
/// once the deadline has passed. No deadline means no limit.
fn pause(poll: &mut Poll, deadline: Option<Instant>) -> Option<Duration> {
    let wait = poll.next();
    match deadline {
        None => Some(wait),
        Some(deadline) => {
            let left = deadline.checked_duration_since(Instant::now())?;
            (!left.is_zero()).then(|| wait.min(left))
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
