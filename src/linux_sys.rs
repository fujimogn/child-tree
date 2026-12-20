//! Linux parts of the Unix backend: the cgroup v2 backend, the ledger that
//! reaps orphaned members when the subreaper is on, and the pending list of
//! cleanup that `Drop` could not finish.

use std::{
    ffi::OsStr,
    fs, io,
    os::fd::AsFd,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    sync::{
        Mutex, OnceLock, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::Duration,
};

use rustix::{
    io::Errno,
    process::{
        Pid, PidfdFlags, Signal, WaitId, WaitIdOptions, geteuid, getpid, pidfd_open,
        pidfd_send_signal, test_kill_process, waitid,
    },
};

use crate::{Deadline, FallbackReason, Poll, linux::CgroupPolicy, pause};

/// Set once by `enable_subreaper`; only then can members become our orphans.
pub(crate) static SUBREAPER: AtomicBool = AtomicBool::new(false);

static PENDING: Mutex<Vec<Pending>> = Mutex::new(Vec::new());
static SEQUENCE: AtomicU64 = AtomicU64::new(0);

const PREFIX: &str = "child-tree-";
/// The prefix used while the crate was published as proctree (0.1.0), so that
/// `sweep_stale_cgroups` still removes cgroups left by an owner on that version.
const LEGACY_PREFIX: &str = "proctree-";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Namespaces {
    pid: u64,
    time: u64,
}

impl Namespaces {
    fn current() -> io::Result<Self> {
        let pid = fs::metadata("/proc/self/ns/pid")?.ino();
        // Linux presents proc start times in the reader's time namespace.
        let time = match fs::metadata("/proc/self/ns/time") {
            Ok(metadata) => metadata.ino(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
            Err(error) => return Err(error),
        };
        Ok(Self { pid, time })
    }
}

/// The fields of `/proc/<pid>/stat` that child-tree reads.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Stat {
    state: u8,
    threads: u32,
    pub(crate) ppid: i32,
    pub(crate) pgrp: i32,
    pub(crate) start: u64,
}

impl Stat {
    pub(crate) fn is_zombie(&self) -> bool {
        self.state == b'Z' && self.threads == 1
    }
}

#[cfg(test)]
thread_local! {
    /// `stat` calls on this thread, for tests that bound a scan.
    pub(crate) static STAT_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(crate) fn stat(pid: i32) -> Option<Stat> {
    StatReader::default().read(pid)
}

/// Reads `/proc/<pid>/stat` for many PIDs with one path and one buffer.
#[derive(Default)]
pub(crate) struct StatReader {
    path: String,
    text: Vec<u8>,
}

impl StatReader {
    pub(crate) fn read(&mut self, pid: i32) -> Option<Stat> {
        self.try_read(pid).ok()
    }

    fn try_read(&mut self, pid: i32) -> io::Result<Stat> {
        use std::fmt::Write as _;
        #[cfg(test)]
        STAT_READS.with(|reads| reads.set(reads.get() + 1));
        self.path.clear();
        let _ = write!(self.path, "/proc/{pid}/stat");
        read_small(&self.path, &mut self.text)?;
        parse_stat(&self.text)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid proc stat"))
    }
}

/// Read a small file of procfs or cgroupfs whole into `buffer`. These files
/// report no useful size, so none is asked for: the file is read into
/// spare capacity until a read returns nothing, which for these files takes
/// one read for the data and one for the end.
pub(crate) fn read_small(path: impl rustix::path::Arg, buffer: &mut Vec<u8>) -> io::Result<()> {
    use rustix::fs::{Mode, OFlags, open};
    buffer.clear();
    let file = open(path, OFlags::RDONLY | OFlags::CLOEXEC, Mode::empty())?;
    loop {
        if buffer.capacity() - buffer.len() < 256 {
            buffer.reserve(4096);
        }
        if rustix::io::read(&file, rustix::buffer::spare_capacity(buffer))? == 0 {
            return Ok(());
        }
    }
}

fn parse_stat(text: &[u8]) -> Option<Stat> {
    // The command name may hold spaces and parentheses; it ends at the last
    // ") ".
    let at = text.windows(2).rposition(|pair| pair == b") ")?;
    let mut fields = text[at + 2..].split(|&byte| byte == b' ');
    let state = *fields.next()?.first()?;
    let number = |field: &[u8]| std::str::from_utf8(field).ok()?.parse().ok();
    let ppid = number(fields.next()?)?;
    let pgrp = number(fields.next()?)?;
    // num_threads is field 20, followed by itrealvalue and starttime.
    let threads = std::str::from_utf8(fields.nth(20 - 6)?)
        .ok()?
        .parse()
        .ok()?;
    let start = std::str::from_utf8(fields.nth(1)?).ok()?.parse().ok()?;
    Some(Stat {
        state,
        threads,
        ppid,
        pgrp,
        start,
    })
}

/// Every process whose process group is `pgrp`, zombies included, with what
/// its `stat` showed.
pub(crate) fn group_members(pgrp: i32) -> Vec<(i32, Stat)> {
    scan_group(pgrp).0
}

pub(crate) fn group_zombies(pgrp: i32) -> Option<bool> {
    let (members, complete) = scan_group(pgrp);
    complete.then(|| !members.is_empty() && members.iter().all(|(_, stat)| stat.is_zombie()))
}

/// An unreadable process might belong to this group. Report it separately
/// from the observed members so an incomplete scan cannot settle a tree.
fn scan_group(pgrp: i32) -> (Vec<(i32, Stat)>, bool) {
    let Ok(entries) = fs::read_dir("/proc") else {
        return (Vec::new(), false);
    };
    let mut reader = StatReader::default();
    let mut members = Vec::new();
    let mut complete = true;
    for entry in entries {
        let Ok(entry) = entry else {
            complete = false;
            continue;
        };
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok())
        else {
            continue;
        };
        match reader.try_read(pid) {
            Ok(stat) if stat.pgrp == pgrp => members.push((pid, stat)),
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    && Pid::from_raw(pid).is_some_and(|pid| {
                        matches!(pidfd_open(pid, PidfdFlags::empty()), Err(Errno::SRCH))
                    }) => {}
            Err(_) => complete = false,
            _ => {}
        }
    }
    (members, complete)
}

/// A cgroup this process created for one tree.
#[derive(Debug)]
pub(crate) struct Cgroup {
    /// The directory under the cgroup2 mount.
    path: PathBuf,
    /// The path as `/proc/<pid>/cgroup` shows it.
    name: String,
}

/// Where this process sits in the cgroup2 hierarchy.
struct Own {
    /// The directory of this process's cgroup.
    path: PathBuf,
    /// The cgroup2 mount point.
    mount: PathBuf,
    /// This process's cgroup as `/proc/self/cgroup` shows it.
    name: String,
}

/// The first successful [`read_own`] result. A process that is moved to
/// another cgroup after its first spawn keeps using the first answer.
fn own() -> Result<&'static Own, FallbackReason> {
    static OWN: OnceLock<Own> = OnceLock::new();
    if let Some(own) = OWN.get() {
        return Ok(own);
    }
    let own = read_own()?;
    Ok(OWN.get_or_init(|| own))
}

/// Whether this process's cgroup or an ancestor is marked delegated, read
/// once per process like [`own`].
fn auto_delegated(own: &Own) -> bool {
    static DELEGATED: OnceLock<bool> = OnceLock::new();
    *DELEGATED.get_or_init(|| {
        own.path
            .ancestors()
            .take_while(|directory| directory.starts_with(&own.mount))
            .any(delegated)
    })
}

fn read_own() -> Result<Own, FallbackReason> {
    let cgroup =
        fs::read_to_string("/proc/self/cgroup").map_err(|_| FallbackReason::NoUnifiedHierarchy)?;
    let name = cgroup
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .ok_or(FallbackReason::NoUnifiedHierarchy)?
        .to_owned();
    let mountinfo = fs::read_to_string("/proc/self/mountinfo")
        .map_err(|_| FallbackReason::NoUnifiedHierarchy)?;
    let mount = mountinfo
        .lines()
        .find_map(|line| {
            let (before, after) = line.split_once(" - ")?;
            if after.split(' ').next()? != "cgroup2" {
                return None;
            }
            let mut fields = before.split(' ');
            let root = fields.nth(3)?;
            let point = fields.next()?;
            (root == "/").then(|| PathBuf::from(point))
        })
        .ok_or(FallbackReason::NoUnifiedHierarchy)?;
    let path = mount.join(name.trim_start_matches('/'));
    Ok(Own { path, mount, name })
}

fn delegated(directory: &Path) -> bool {
    let mut value = [0_u8; 8];
    matches!(
        rustix::fs::getxattr(directory, "user.delegate", &mut value[..]),
        Ok(1) if value[0] == b'1'
    )
}

/// This process's start time, part of every cgroup name it creates.
fn self_start(namespaces: Namespaces) -> Option<u64> {
    static START: StartCache = StartCache::new();
    start_for(
        &START,
        getpid().as_raw_nonzero().get(),
        namespaces.pid,
        || {
            let mut text = Vec::new();
            read_small("/proc/self/stat", &mut text).ok()?;
            Some(parse_stat(&text)?.start)
        },
    )
}

/// A remembered start time and the PID it belongs to, without a lock: a
/// child forked without exec while another thread held a lock would inherit
/// it held and stop for good.
struct StartCache {
    /// The PID, 0 while nothing is remembered. Written after `start`.
    pid: AtomicU64,
    namespace: AtomicU64,
    start: AtomicU64,
}

impl StartCache {
    const fn new() -> Self {
        Self {
            pid: AtomicU64::new(0),
            namespace: AtomicU64::new(0),
            start: AtomicU64::new(0),
        }
    }
}

/// The start time of `pid`, remembered in `cache`. A child forked without
/// exec inherits the cache; its PID differs, so it reads its own. Threads
/// that race all read and store the same value for the same PID, so reading
/// again any number of times gives the same result.
fn start_for(
    cache: &StartCache,
    pid: i32,
    namespace: u64,
    read_start: impl FnOnce() -> Option<u64>,
) -> Option<u64> {
    let key = u64::from(pid.unsigned_abs());
    if cache.pid.load(Ordering::Acquire) == key
        && cache.namespace.load(Ordering::Relaxed) == namespace
    {
        return Some(cache.start.load(Ordering::Relaxed));
    }
    let start = read_start()?;
    cache.start.store(start, Ordering::Release);
    cache.namespace.store(namespace, Ordering::Relaxed);
    cache.pid.store(key, Ordering::Release);
    Some(start)
}

/// Decide where a new tree's cgroup goes. `Ok(Err(reason))` falls back to the
/// process group; `Err` refuses an explicit delegation that is wrong.
pub(crate) fn decide(policy: &CgroupPolicy) -> io::Result<Result<Cgroup, FallbackReason>> {
    if matches!(policy, CgroupPolicy::Off) {
        return Ok(Err(FallbackReason::Disabled));
    }
    let own = match own() {
        Ok(own) => own,
        Err(reason) => {
            return match policy {
                CgroupPolicy::Delegated(_) => Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "no cgroup v2 hierarchy for the declared delegation",
                )),
                _ => Ok(Err(reason)),
            };
        }
    };
    match policy {
        CgroupPolicy::Delegated(declared) => {
            if !declared.is_absolute()
                || !declared.starts_with(&own.mount)
                || !own.path.starts_with(declared)
                || !declared.join("cgroup.kill").exists()
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "the declared cgroup is not this process's cgroup or an ancestor with cgroup.kill",
                ));
            }
            for path in [declared.as_path(), &declared.join("cgroup.procs")] {
                rustix::fs::access(path, rustix::fs::Access::WRITE_OK).map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "the declared cgroup is not writable",
                    )
                })?;
            }
        }
        _ => {
            if !auto_delegated(own) {
                return Ok(Err(FallbackReason::NotDelegated));
            }
        }
    }
    let identity = Namespaces::current().and_then(|namespaces| {
        let start = self_start(namespaces)
            .ok_or_else(|| io::Error::other("cannot read this process's start time"))?;
        Ok((namespaces, start))
    });
    let (namespaces, start) = match identity {
        Ok(identity) => identity,
        Err(error) => {
            return match policy {
                CgroupPolicy::Delegated(_) => Err(error),
                _ => Ok(Err(FallbackReason::CreateFailed(error.kind()))),
            };
        }
    };
    let leaf = format!(
        "{PREFIX}{}-{start}-{}-{}-{}",
        getpid().as_raw_nonzero(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed),
        namespaces.pid,
        namespaces.time,
    );
    let path = own.path.join(&leaf);
    if let Err(error) = fs::create_dir(&path) {
        return match policy {
            CgroupPolicy::Delegated(_) => Err(error),
            _ => Ok(Err(FallbackReason::CreateFailed(error.kind()))),
        };
    }
    if !path.join("cgroup.kill").exists() {
        let _ = fs::remove_dir(&path);
        return Ok(Err(FallbackReason::NoCgroupKill));
    }
    let name = format!("{}/{leaf}", own.name.trim_end_matches('/'));
    Ok(Ok(Cgroup { path, name }))
}

impl Cgroup {
    /// A cgroup at `path` that this process did not create, for tests.
    #[cfg(test)]
    pub(crate) fn at(path: PathBuf) -> Self {
        Self {
            path,
            name: String::new(),
        }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Move the leader, then the descendants it forked before the move took
    /// effect. Migration waits for an RCU grace period, long enough for a
    /// child that forks at once to do so in the old cgroup; those processes
    /// are found by process group or parent PID and moved too. A descendant
    /// that both left the group and lost its parent in that window is the
    /// remaining spawn race.
    pub(crate) fn add(&self, leader: u32) -> io::Result<()> {
        let procs = self.path.join("cgroup.procs");
        fs::write(&procs, leader.to_string())?;
        let Ok(leader) = i32::try_from(leader) else {
            return Ok(());
        };
        for _ in 0..ADOPT_ROUNDS {
            let strays: Vec<(i32, u64)> = descendants(leader, &self.candidates())
                .into_iter()
                .filter(|&(pid, _)| Pid::from_raw(pid).is_some_and(|pid| !self.holds(pid)))
                .collect();
            if strays.is_empty() {
                break;
            }
            for (pid, start) in strays {
                // Recheck the discovered process immediately before the
                // numeric write. A pidfd does not reserve the PID after exit.
                let Some(raw) = Pid::from_raw(pid) else {
                    continue;
                };
                let Ok(pin) = pidfd_open(raw, PidfdFlags::empty()) else {
                    continue;
                };
                if stat(pid).is_some_and(|stat| stat.start == start)
                    && own().is_ok_and(|own| process_in_cgroup(raw, |name| name == own.name))
                    && alive(&pin).unwrap_or(false)
                {
                    // A stray that exited meanwhile needs no move.
                    let _ = fs::write(&procs, pid.to_string());
                }
            }
        }
        Ok(())
    }

    pub(crate) fn kill(&self) -> io::Result<()> {
        match fs::write(self.path.join("cgroup.kill"), "1") {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }

    pub(crate) fn populated(&self) -> io::Result<bool> {
        populated(&self.path)
    }

    /// The processes that can belong to the tree: those in this process's
    /// cgroup, where a child forked before the move stays, and those in the
    /// tree's cgroups. A process that moved itself to another cgroup is not
    /// among them; that is part of the spawn race `AllExceptSpawnRace` names.
    fn candidates(&self) -> Vec<i32> {
        let mut pids = Vec::new();
        if let Ok(own) = own() {
            read_procs(&own.path, &mut pids);
        }
        collect_members(&self.path, &mut pids);
        pids
    }

    /// Members of process group `pgrp` still in this process's cgroup, which
    /// the tree's cgroup does not hold.
    pub(crate) fn group_members_outside(&self, pgrp: i32) -> Vec<i32> {
        let mut pids = Vec::new();
        if let Ok(own) = own() {
            read_procs(&own.path, &mut pids);
        }
        let mut reader = StatReader::default();
        pids.retain(|&pid| reader.read(pid).is_some_and(|stat| stat.pgrp == pgrp));
        pids
    }

    pub(crate) fn members(&self) -> Vec<i32> {
        let mut members = Vec::new();
        collect_members(&self.path, &mut members);
        members
    }

    /// Send `signal` to every member through a pidfd, after checking that the
    /// pidfd's process is still in this cgroup or below it.
    pub(crate) fn signal_members(&self, signal: Signal) -> io::Result<()> {
        signal_all(self.members(), |pid| {
            let pidfd = pidfd_open(pid, PidfdFlags::empty())?;
            if self.holds(pid) {
                pidfd_send_signal(&pidfd, signal)?;
            }
            Ok(())
        })
    }

    fn holds(&self, pid: Pid) -> bool {
        process_in_cgroup(pid, |name| {
            name == self.name
                || name
                    .strip_prefix(&self.name)
                    .is_some_and(|rest| rest.starts_with('/'))
        })
    }

    /// Remove the cgroup once empty. `Ok(false)` leaves a busy cgroup.
    pub(crate) fn remove(&self) -> io::Result<bool> {
        remove(&self.path)
    }

    /// Exited members disappear from cgroup.procs before being reaped.
    /// Their proc entries still give their parent and cgroup while the
    /// directory exists. Select only children of this subreaper.
    pub(crate) fn reap_orphans(&self, ledger: &mut Ledger, leader: i32) {
        if !SUBREAPER.load(Ordering::Acquire) {
            return;
        }
        let Ok(entries) = fs::read_dir("/proc") else {
            return;
        };
        let me = getpid().as_raw_nonzero().get();
        let mut reader = StatReader::default();
        let orphans = entries
            .flatten()
            .filter_map(|entry| entry.file_name().to_str()?.parse::<i32>().ok())
            .filter(|&pid| pid != leader)
            .filter_map(|pid| {
                let stat = reader.read(pid)?;
                (stat.ppid == me && stat.is_zombie()).then_some((pid, stat.start))
            })
            .filter(|&(pid, _)| Pid::from_raw(pid).is_some_and(|pid| self.holds(pid)));
        for identity in orphans {
            if !ledger.entries.contains(&identity) {
                ledger.entries.push(identity);
            }
        }
        ledger.reap();
    }

    /// Move every member back to this process's cgroup, where the tree's
    /// cgroup was created, and remove the tree's cgroup, so that no later
    /// sweep finds it and kills what was handed back. On failure the cgroup
    /// stays, the error is returned, and the members moved so far are put
    /// back as far as the kernel allows: a member that exited, or that
    /// cannot be written back, stays where it is.
    pub(crate) fn release(&self, limit: Duration) -> io::Result<()> {
        let own = own().map_err(|reason| {
            io::Error::other(format!("cannot read this process's cgroup: {reason:?}"))
        })?;
        let target = own.path.join("cgroup.procs");
        let mut moved = Vec::new();
        let Err(error) = self.move_all(&target, &mut moved, limit) else {
            return Ok(());
        };
        let procs = self.path.join("cgroup.procs");
        let mut failures = Vec::new();
        for (pid, pidfd) in moved {
            if let Err(error) = restore_member(pid, &pidfd, &own.name, &procs) {
                failures.push(format!("PID {}: {error}", pid.as_raw_nonzero()));
            }
        }
        if failures.is_empty() {
            Err(error)
        } else {
            Err(io::Error::new(
                error.kind(),
                format!("{error}; could not restore {}", failures.join(", ")),
            ))
        }
    }

    fn move_all(
        &self,
        target: &Path,
        moved: &mut Vec<(Pid, rustix::fd::OwnedFd)>,
        limit: Duration,
    ) -> io::Result<()> {
        // A member that forks while it is moved may leave its child behind;
        // each round moves what the previous one left.
        retry_detach(limit, || {
            for pid in self.members() {
                let Some(raw) = Pid::from_raw(pid) else {
                    continue;
                };
                // Keep the identity and recheck membership and liveness
                // just before the kernel resolves the numeric PID.
                let Ok(pin) = pidfd_open(raw, PidfdFlags::empty()) else {
                    continue;
                };
                if !self.holds(raw) || !alive(&pin)? {
                    continue;
                }
                match fs::write(target, pid.to_string()) {
                    Ok(()) => moved.push((raw, pin)),
                    // It exited meanwhile.
                    Err(error) if error.raw_os_error() == Some(Errno::SRCH.raw_os_error()) => {}
                    Err(error) => return Err(error),
                }
            }
            Ok(!populated(&self.path)? && remove(&self.path)?)
        })
    }
}

fn process_in_cgroup(pid: Pid, matches: impl FnOnce(&str) -> bool) -> bool {
    let mut text = Vec::new();
    if read_small(format!("/proc/{}/cgroup", pid.as_raw_nonzero()), &mut text).is_err() {
        return false;
    }
    let Ok(text) = std::str::from_utf8(&text) else {
        return false;
    };
    text.lines()
        .find_map(|line| line.strip_prefix("0::"))
        .is_some_and(matches)
}

fn restore_member(
    pid: Pid,
    pidfd: &rustix::fd::OwnedFd,
    current: &str,
    target: &Path,
) -> io::Result<()> {
    let still_in_destination = process_in_cgroup(pid, |name| name == current);
    if !alive(pidfd)? {
        return Ok(());
    }
    if !still_in_destination {
        return Err(io::Error::other(
            "process is no longer known to be in the destination cgroup",
        ));
    }
    match fs::write(target, pid.as_raw_nonzero().to_string()) {
        Err(error) if error.raw_os_error() == Some(Errno::SRCH.raw_os_error()) => Ok(()),
        result => result,
    }
}

fn retry_detach(
    limit: Duration,
    mut move_round: impl FnMut() -> io::Result<bool>,
) -> io::Result<()> {
    let mut deadline = Deadline::after(limit);
    let deadline = deadline.get();
    let mut poll = Poll::new();
    loop {
        if move_round()? {
            return Ok(());
        }
        let Some(wait) = pause(&mut poll, deadline) else {
            break;
        };
        thread::sleep(wait);
        if deadline.is_some_and(|at| std::time::Instant::now() >= at) {
            break;
        }
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "the tree's cgroup did not empty while its members were moved out",
    ))
}

fn signal_all(
    members: impl IntoIterator<Item = i32>,
    mut signal: impl FnMut(Pid) -> io::Result<()>,
) -> io::Result<()> {
    let mut result = Ok(());
    for pid in members.into_iter().filter_map(Pid::from_raw) {
        if let Err(error) = signal(pid)
            && error.raw_os_error() != Some(Errno::SRCH.raw_os_error())
            && result.is_ok()
        {
            result = Err(error);
        }
    }
    result
}

/// Whether the process behind `pidfd` has not exited: a pidfd becomes
/// readable when its process exits.
fn alive(pidfd: &rustix::fd::OwnedFd) -> io::Result<bool> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    let zero = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let mut fds = [PollFd::new(pidfd, PollFlags::IN)];
    Ok(poll(&mut fds, Some(&zero))? == 0)
}

/// Rounds of moving descendants after the leader. Each round only finds
/// processes forked while the previous round's moves were in flight, so a
/// normal child settles in one or two; the bound stops a child that forks
/// without end from holding `spawn`. Running out is not an error: what is
/// still outside is the spawn race that `AllExceptSpawnRace` names.
const ADOPT_ROUNDS: usize = 8;

/// The members of `root`'s process group and their descendants by parent
/// PID among `candidates`, `root` excluded. `root` leads the group.
/// Each PID comes with its start time, to recognise it later.
fn descendants(root: i32, candidates: &[i32]) -> Vec<(i32, u64)> {
    let mut reader = StatReader::default();
    let table: Vec<(i32, i32, u64)> = candidates
        .iter()
        .copied()
        .filter_map(|pid| {
            let stat = reader.read(pid)?;
            // A group member is treated as a child of the root.
            let parent = if stat.pgrp == root && pid != root {
                root
            } else {
                stat.ppid
            };
            Some((pid, parent, stat.start))
        })
        .collect();
    let mut found = vec![(root, 0)];
    let mut next = 0;
    while next < found.len() {
        let parent = found[next].0;
        found.extend(
            table
                .iter()
                .filter(|&&(pid, ppid, _)| ppid == parent && pid != root)
                .map(|&(pid, _, start)| (pid, start)),
        );
        next += 1;
    }
    found.remove(0);
    found
}

fn populated(path: &Path) -> io::Result<bool> {
    let mut events = Vec::new();
    match read_small(path.join("cgroup.events"), &mut events) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        result => result?,
    }
    Ok(events
        .split(|&byte| byte == b'\n')
        .any(|line| line == b"populated 1"))
}

/// Remove the cgroup at `path`. `Ok(false)` leaves a busy cgroup.
fn remove(path: &Path) -> io::Result<bool> {
    // Most trees have no cgroups of their own below them: try the cgroup
    // alone first, and remove its children only when it is busy.
    if let Some(removed) = try_remove(path)? {
        return Ok(removed);
    }
    // A member may have created its own cgroups: children first.
    if let Ok(entries) = fs::read_dir(path) {
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                remove(&entry.path())?;
            }
        }
    }
    Ok(try_remove(path)?.unwrap_or(false))
}

/// `Some(true)` once removed or gone, `None` while busy.
fn try_remove(path: &Path) -> io::Result<Option<bool>> {
    match fs::remove_dir(path) {
        Ok(()) => Ok(Some(true)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Some(true)),
        Err(error) if error.raw_os_error() == Some(Errno::BUSY.raw_os_error()) => Ok(None),
        Err(error) => Err(error),
    }
}

/// The processes directly in the cgroup at `path`.
fn read_procs(path: &Path, members: &mut Vec<i32>) {
    let mut procs = Vec::new();
    if read_small(path.join("cgroup.procs"), &mut procs).is_ok() {
        members.extend(
            procs
                .split(|&byte| byte == b'\n')
                .filter_map(|line| std::str::from_utf8(line).ok()?.parse::<i32>().ok()),
        );
    }
}

/// Whether the cgroup at `path` has cgroups below it, from `cgroup.stat`;
/// true when that cannot be read.
fn has_descendants(path: &Path) -> bool {
    let mut stat = Vec::new();
    if read_small(path.join("cgroup.stat"), &mut stat).is_err() {
        return true;
    }
    !stat
        .split(|&byte| byte == b'\n')
        .any(|line| line == b"nr_descendants 0")
}

fn collect_members(path: &Path, members: &mut Vec<i32>) {
    read_procs(path, members);
    if !has_descendants(path) {
        return;
    }
    if let Ok(entries) = fs::read_dir(path) {
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                collect_members(&entry.path(), members);
            }
        }
    }
}

/// Members seen so far, kept with their start time so that a reused PID is
/// never mistaken for one of them.
#[derive(Debug, Default)]
pub(crate) struct Ledger {
    entries: Vec<(i32, u64)>,
}

impl Ledger {
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Add members not yet recorded. `leader` is reaped by the caller.
    pub(crate) fn record(&mut self, members: impl IntoIterator<Item = i32>, leader: i32) {
        let mut reader = StatReader::default();
        for pid in members {
            if pid == leader || self.entries.iter().any(|&(known, _)| known == pid) {
                continue;
            }
            if let Some(stat) = reader.read(pid) {
                self.entries.push((pid, stat.start));
            }
        }
    }

    /// Reap recorded members that became this process's zombies. An entry is
    /// dropped only when its process is certainly gone or is another
    /// process; on other errors it stays for the next attempt.
    pub(crate) fn reap(&mut self) {
        let me = getpid().as_raw_nonzero().get();
        self.entries.retain(|&(pid, start)| {
            let Some(raw) = Pid::from_raw(pid) else {
                return false;
            };
            let pidfd = match pidfd_open(raw, PidfdFlags::empty()) {
                Ok(pidfd) => pidfd,
                Err(Errno::SRCH) => return false,
                Err(_) => return true,
            };
            // The pidfd now pins the process the checks below look at.
            let Some(stat) = stat(pid) else {
                return false;
            };
            if stat.start != start {
                return false;
            }
            if !stat.is_zombie() || stat.ppid != me {
                return true;
            }
            !matches!(
                waitid(
                    WaitId::PidFd(pidfd.as_fd()),
                    WaitIdOptions::EXITED | WaitIdOptions::NOHANG,
                ),
                Ok(Some(_)) | Err(Errno::CHILD)
            )
        });
    }
}

/// Cleanup that `Drop` left: a cgroup to remove and members to reap.
#[derive(Debug)]
pub(crate) struct Pending {
    pub(crate) cgroup: Option<Cgroup>,
    pub(crate) leader: i32,
    pub(crate) ledger: Ledger,
}

impl Pending {
    /// True once nothing is left to do.
    fn retry(&mut self) -> bool {
        self.ledger.reap();
        if let Some(cgroup) = &self.cgroup
            && !cgroup.populated().unwrap_or(true)
        {
            cgroup.reap_orphans(&mut self.ledger, self.leader);
            if cgroup.remove().unwrap_or(false) {
                self.cgroup = None;
            }
        }
        self.cgroup.is_none() && self.ledger.is_empty()
    }
}

pub(crate) fn push_pending(pending: Pending) {
    PENDING
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(pending);
}

/// Retry the pending cleanup. The list is taken out and the lock released
/// before any work, so a `Drop` during the retry cannot deadlock.
pub(crate) fn drain_pending() {
    let taken = std::mem::take(&mut *PENDING.lock().unwrap_or_else(PoisonError::into_inner));
    if taken.is_empty() {
        return;
    }
    let left: Vec<_> = taken
        .into_iter()
        .filter_map(|mut pending| (!pending.retry()).then_some(pending))
        .collect();
    if !left.is_empty() {
        PENDING
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend(left);
    }
}

pub(crate) fn enable_subreaper() -> io::Result<()> {
    let uname = rustix::system::uname();
    let release = uname.release().to_bytes();
    let mut parts = release
        .split(|&byte| !byte.is_ascii_digit())
        .filter(|part| !part.is_empty())
        .map(|part| std::str::from_utf8(part).ok()?.parse::<u32>().ok());
    let version = (parts.next().flatten(), parts.next().flatten());
    let (Some(major), Some(minor)) = version else {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "cannot read the kernel version",
        ));
    };
    if (major, minor) < (5, 4) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the subreaper needs Linux 5.4 or later for pidfd waits",
        ));
    }
    rustix::process::set_child_subreaper(Some(getpid()))?;
    SUBREAPER.store(true, Ordering::Release);
    Ok(())
}

pub(crate) fn sweep_stale_cgroups() -> io::Result<usize> {
    drain_pending();
    let Ok(own) = own() else {
        return Ok(0);
    };
    let Ok(namespaces) = Namespaces::current() else {
        return Ok(0);
    };
    if !proc_in_current_pid_namespace() {
        return Ok(0);
    }
    let mut stale = 0;
    for entry in fs::read_dir(&own.path)?.flatten() {
        let Some(owner) = parse_name(&entry.file_name()) else {
            continue;
        };
        if !entry
            .metadata()
            .is_ok_and(|info| info.is_dir() && info.uid() == geteuid().as_raw())
        {
            continue;
        }
        if owner.namespaces.is_some_and(|ids| ids != namespaces) || !owner.has_exited() {
            continue;
        }
        let path = entry.path();
        if owner.namespaces.is_some() {
            stale += 1;
            let _ = fs::write(path.join("cgroup.kill"), "1");
        } else if populated(&path).unwrap_or(true) {
            // Old names cannot prove which namespace owns their PIDs.
            // rmdir below can reclaim only empty groups.
            continue;
        } else {
            stale += 1;
        }
        if !populated(&path).unwrap_or(true) {
            let _ = remove(&path);
        }
    }
    Ok(stale)
}

fn proc_in_current_pid_namespace() -> bool {
    let me = getpid().as_raw_nonzero().get();
    if !fs::read_link("/proc/self")
        .is_ok_and(|path| path.to_str().and_then(|pid| pid.parse().ok()) == Some(me))
    {
        return false;
    }
    // When procfs is mounted in an ancestor namespace, NSpid contains
    // multiple IDs even if the two numeric PIDs happen to be equal.
    fs::read_to_string("/proc/self/status").is_ok_and(|status| {
        status
            .lines()
            .find_map(|line| line.strip_prefix("NSpid:"))
            .is_some_and(|ids| {
                let mut ids = ids.split_whitespace();
                ids.next().and_then(|pid| pid.parse().ok()) == Some(me) && ids.next().is_none()
            })
    })
}

#[derive(Debug, PartialEq, Eq)]
struct CgroupOwner {
    pid: Pid,
    start: u64,
    namespaces: Option<Namespaces>,
}

impl CgroupOwner {
    fn has_exited(&self) -> bool {
        match test_kill_process(self.pid) {
            Err(Errno::SRCH) => true,
            Ok(()) | Err(Errno::PERM) => {
                stat(self.pid.as_raw_nonzero().get()).is_some_and(|stat| stat.start != self.start)
            }
            Err(_) => false,
        }
    }
}

/// `child-tree-<pid>-<start>-<sequence>-<pidns>-<timens>`, or the older
/// three-number form. Older versions reject names with the namespace suffix.
fn parse_name(name: &OsStr) -> Option<CgroupOwner> {
    let name = std::str::from_utf8(name.as_bytes()).ok()?;
    let rest = name
        .strip_prefix(PREFIX)
        .or_else(|| name.strip_prefix(LEGACY_PREFIX))?;
    let mut parts = rest.split('-');
    let pid = parts
        .next()?
        .parse()
        .ok()
        .filter(|&pid| pid > 0)
        .and_then(Pid::from_raw)?;
    let start = parts.next()?.parse().ok()?;
    parts.next()?.parse::<u64>().ok()?;
    let namespaces = match parts.next() {
        None => None,
        Some(pid) if name.starts_with(PREFIX) => Some(Namespaces {
            pid: pid.parse().ok()?,
            time: parts.next()?.parse().ok()?,
        }),
        Some(_) => return None,
    };
    parts.next().is_none().then_some(CgroupOwner {
        pid,
        start,
        namespaces,
    })
}

#[cfg(test)]
mod tests {
    use std::{ffi::OsStr, fs, process::Command};

    use super::{STAT_READS, decide, parse_name, start_for, stat};
    use crate::linux::CgroupPolicy;

    #[test]
    fn a_zombie_leader_with_a_running_worker_is_not_a_zombie_process() {
        let with_worker = b"1 (worker) Z 2 3 3 0 -1 0 0 0 0 0 0 0 0 0 21 1 2 0 319992";
        let alone = b"1 (worker) Z 2 3 3 0 -1 0 0 0 0 0 0 0 0 0 21 1 1 0 319992";
        assert!(!super::parse_stat(with_worker).unwrap().is_zombie());
        assert!(super::parse_stat(alone).unwrap().is_zombie());
    }

    #[test]
    fn a_failed_start_read_is_not_cached() {
        let cache = super::StartCache::new();
        assert_eq!(start_for(&cache, i32::MAX, 1, || None), None);
        assert_eq!(cache.pid.load(std::sync::atomic::Ordering::Relaxed), 0);
    }

    #[test]
    fn signaling_attempts_all_members_and_reports_the_first_unexpected_error() {
        let mut signaled = Vec::new();
        let result = super::signal_all([1, 2, 3, 4], |pid| {
            let pid = pid.as_raw_nonzero().get();
            signaled.push(pid);
            match pid {
                1 => Err(super::Errno::SRCH.into()),
                2 => Err(super::Errno::PERM.into()),
                3 => Err(super::Errno::IO.into()),
                _ => Ok(()),
            }
        });
        assert_eq!(signaled, [1, 2, 3, 4]);
        assert_eq!(
            result.unwrap_err().raw_os_error(),
            Some(super::Errno::PERM.raw_os_error())
        );
    }

    /// A process forked without exec after its parent spawned a tree reads
    /// its own start time, so the cgroups it names are not taken for a dead
    /// owner's.
    #[test]
    fn a_forked_process_reads_its_own_start_time() {
        // Start times are in clock ticks, so the parent's real one may equal
        // the other process's; a start no process has stands in for it.
        let parent = i32::try_from(std::process::id()).unwrap();
        let cache = super::StartCache::new();
        cache
            .start
            .store(u64::MAX, std::sync::atomic::Ordering::Relaxed);
        cache.pid.store(
            u64::from(parent.unsigned_abs()),
            std::sync::atomic::Ordering::Relaxed,
        );
        let mut other = Command::new("sleep").arg("5").spawn().unwrap();
        let pid = i32::try_from(other.id()).unwrap();
        let expected = stat(pid).unwrap().start;
        let read = start_for(&cache, pid, 0, || stat(pid).map(|stat| stat.start));
        other.kill().unwrap();
        other.wait().unwrap();
        assert_eq!(read, Some(expected));
    }

    /// Moving a child into its cgroup looks only at the processes that can
    /// belong to the tree, not at every process on the machine.
    #[test]
    #[ignore = "needs a delegated cgroup: CHILD_TREE_TEST_CGROUP=1 cargo test -- --include-ignored"]
    fn adopting_reads_only_the_cgroups_processes() {
        assert!(
            std::env::var_os("CHILD_TREE_TEST_CGROUP").is_some(),
            "set CHILD_TREE_TEST_CGROUP=1 and run inside a delegated cgroup"
        );
        let Ok(Ok(cgroup)) = decide(&CgroupPolicy::Auto) else {
            panic!("no delegated cgroup");
        };
        let mut child = Command::new("sleep").arg("5").spawn().unwrap();
        let machine = fs::read_dir("/proc")
            .unwrap()
            .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<i32>().ok())
            .count();
        STAT_READS.with(|reads| reads.set(0));
        cgroup.add(child.id()).unwrap();
        let reads = STAT_READS.with(std::cell::Cell::get);
        cgroup.kill().unwrap();
        child.wait().unwrap();
        let _ = cgroup.remove();
        assert!(
            reads * 4 < machine,
            "{reads} stat reads with {machine} processes on the machine"
        );
    }

    #[test]
    fn stale_cgroup_names_of_both_prefixes_are_recognised() {
        let expected = Some(super::CgroupOwner {
            pid: super::Pid::from_raw(12).unwrap(),
            start: 345,
            namespaces: None,
        });
        assert_eq!(parse_name(OsStr::new("child-tree-12-345-0")), expected);
        // Left by an owner on 0.1.0, published as proctree.
        assert_eq!(parse_name(OsStr::new("proctree-12-345-7")), expected);
        assert_eq!(parse_name(OsStr::new("other-12-345-0")), None);
        assert_eq!(parse_name(OsStr::new("child-tree-12-345")), None);
        assert_eq!(parse_name(OsStr::new("proctree-12-345-0-1")), None);
    }

    #[test]
    fn namespace_scoped_cgroup_names_are_recognised() {
        let name = "child-tree-12-345-0-91-92";
        let owner = parse_name(OsStr::new(name)).unwrap();
        assert_eq!(
            owner.namespaces,
            Some(super::Namespaces { pid: 91, time: 92 })
        );
        // The 0.2.0 parser requires exactly three fields after the prefix.
        assert_ne!(
            name.strip_prefix(super::PREFIX).unwrap().split('-').count(),
            3
        );
        assert!(parse_name(OsStr::new("child-tree-12-345-0-91")).is_none());
    }

    #[test]
    fn detach_retries_a_member_that_takes_more_than_the_old_round_limit_to_exit() {
        let mut rounds = 0;
        let result = super::retry_detach(std::time::Duration::from_secs(1), || {
            rounds += 1;
            Ok(rounds > super::ADOPT_ROUNDS)
        });
        assert!(result.is_ok());
    }

    #[test]
    fn detach_without_time_to_retry_attempts_one_move_round() {
        let mut rounds = 0;
        let error = super::retry_detach(std::time::Duration::ZERO, || {
            rounds += 1;
            Ok(false)
        })
        .unwrap_err();
        assert_eq!(rounds, 1);
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    }
}
