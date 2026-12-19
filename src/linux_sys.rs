//! Linux parts of the Unix backend: the cgroup v2 backend, the ledger that
//! reaps orphaned members when the subreaper is on, and the pending list of
//! cleanup that `Drop` could not finish.

use std::{
    ffi::OsStr,
    fs, io,
    os::fd::AsFd,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::{
        Mutex, OnceLock, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use rustix::{
    io::Errno,
    process::{
        Pid, PidfdFlags, Signal, WaitId, WaitIdOptions, getpid, pidfd_open, pidfd_send_signal,
        waitid,
    },
};

use crate::{FallbackReason, linux::CgroupPolicy};

/// Set once by `enable_subreaper`; only then can members become our orphans.
pub(crate) static SUBREAPER: AtomicBool = AtomicBool::new(false);

static PENDING: Mutex<Vec<Pending>> = Mutex::new(Vec::new());
static SEQUENCE: AtomicU64 = AtomicU64::new(0);

const PREFIX: &str = "proctree-";

/// The fields of `/proc/<pid>/stat` that proctree reads.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Stat {
    pub(crate) state: u8,
    pub(crate) ppid: i32,
    pub(crate) pgrp: i32,
    pub(crate) start: u64,
}

pub(crate) fn stat(pid: i32) -> Option<Stat> {
    let text = fs::read(format!("/proc/{pid}/stat")).ok()?;
    // The command name may hold spaces and parentheses; it ends at the last
    // ") ".
    let at = text.windows(2).rposition(|pair| pair == b") ")?;
    let mut fields = text[at + 2..].split(|&byte| byte == b' ');
    let state = *fields.next()?.first()?;
    let number = |field: &[u8]| std::str::from_utf8(field).ok()?.parse().ok();
    let ppid = number(fields.next()?)?;
    let pgrp = number(fields.next()?)?;
    // starttime is field 22; state is field 3.
    let start = std::str::from_utf8(fields.nth(22 - 6)?)
        .ok()?
        .parse()
        .ok()?;
    Some(Stat {
        state,
        ppid,
        pgrp,
        start,
    })
}

/// Every PID whose process group is `pgrp`, zombies included.
pub(crate) fn group_members(pgrp: i32) -> Vec<i32> {
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<i32>().ok())
        .filter(|&pid| stat(pid).is_some_and(|stat| stat.pgrp == pgrp))
        .collect()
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

/// [`read_own`], read once per process. A process that is moved to another
/// cgroup after its first spawn keeps using the first answer.
fn own() -> Result<&'static Own, FallbackReason> {
    static OWN: OnceLock<Result<Own, FallbackReason>> = OnceLock::new();
    OWN.get_or_init(read_own).as_ref().map_err(|&reason| reason)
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
fn self_start() -> u64 {
    stat(getpid().as_raw_nonzero().get()).map_or(0, |stat| stat.start)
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
    let leaf = format!(
        "{PREFIX}{}-{}-{}",
        getpid().as_raw_nonzero(),
        self_start(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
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
            let strays: Vec<(i32, u64)> = descendants(leader)
                .into_iter()
                .filter(|&(pid, _)| Pid::from_raw(pid).is_some_and(|pid| !self.holds(pid)))
                .collect();
            if strays.is_empty() {
                break;
            }
            for (pid, start) in strays {
                // Pin the PID, then check it is still the process that was
                // found, so a reused PID never moves another process.
                let Some(raw) = Pid::from_raw(pid) else {
                    continue;
                };
                let Ok(_pin) = pidfd_open(raw, PidfdFlags::empty()) else {
                    continue;
                };
                if stat(pid).is_some_and(|stat| stat.start == start) {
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

    pub(crate) fn members(&self) -> Vec<i32> {
        let mut members = Vec::new();
        collect_members(&self.path, &mut members);
        members
    }

    /// Send `signal` to every member through a pidfd, after checking that the
    /// pidfd's process is still in this cgroup or below it.
    pub(crate) fn signal_members(&self, signal: Signal) {
        for pid in self.members() {
            let Some(pid) = Pid::from_raw(pid) else {
                continue;
            };
            let Ok(pidfd) = pidfd_open(pid, PidfdFlags::empty()) else {
                continue;
            };
            if self.holds(pid) {
                let _ = pidfd_send_signal(&pidfd, signal);
            }
        }
    }

    fn holds(&self, pid: Pid) -> bool {
        let Ok(text) = fs::read_to_string(format!("/proc/{}/cgroup", pid.as_raw_nonzero())) else {
            return false;
        };
        text.lines()
            .find_map(|line| line.strip_prefix("0::"))
            .is_some_and(|name| {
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

    pub(crate) fn into_path(self) -> PathBuf {
        self.path
    }
}

/// Rounds of moving descendants after the leader. Each round only finds
/// processes forked while the previous round's moves were in flight, so a
/// normal child settles in one or two; the bound stops a child that forks
/// without end from holding `spawn`. Running out is not an error: what is
/// still outside is the spawn race that `AllExceptSpawnRace` names.
const ADOPT_ROUNDS: usize = 8;

/// The members of `root`'s process group and their descendants by parent
/// PID, `root` excluded. `root` leads the group.
/// Each PID comes with its start time, to recognise it later.
fn descendants(root: i32) -> Vec<(i32, u64)> {
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    let table: Vec<(i32, i32, u64)> = entries
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<i32>().ok())
        .filter_map(|pid| {
            let stat = stat(pid)?;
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
    let events = match fs::read_to_string(path.join("cgroup.events")) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        result => result?,
    };
    Ok(events.lines().any(|line| line == "populated 1"))
}

fn remove(path: &Path) -> io::Result<bool> {
    // Children first: a member may have created its own cgroups.
    if let Ok(entries) = fs::read_dir(path) {
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                remove(&entry.path())?;
            }
        }
    }
    match fs::remove_dir(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) if error.raw_os_error() == Some(Errno::BUSY.raw_os_error()) => Ok(false),
        Err(error) => Err(error),
    }
}

fn collect_members(path: &Path, members: &mut Vec<i32>) {
    if let Ok(procs) = fs::read_to_string(path.join("cgroup.procs")) {
        members.extend(procs.lines().filter_map(|line| line.parse::<i32>().ok()));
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
        for pid in members {
            if pid == leader || self.entries.iter().any(|&(known, _)| known == pid) {
                continue;
            }
            if let Some(stat) = stat(pid) {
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
            if stat.state != b'Z' || stat.ppid != me {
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
    pub(crate) cgroup: Option<PathBuf>,
    pub(crate) ledger: Ledger,
}

impl Pending {
    /// True once nothing is left to do.
    fn retry(&mut self) -> bool {
        self.ledger.reap();
        if let Some(path) = &self.cgroup
            && !populated(path).unwrap_or(true)
            && remove(path).unwrap_or(false)
        {
            self.cgroup = None;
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
    let me = (getpid().as_raw_nonzero().get(), self_start());
    let mut stale = 0;
    for entry in fs::read_dir(&own.path)?.flatten() {
        let Some((pid, start)) = parse_name(&entry.file_name()) else {
            continue;
        };
        if (pid, start) == me {
            continue;
        }
        if stat(pid).is_some_and(|stat| stat.start == start) {
            continue;
        }
        stale += 1;
        let path = entry.path();
        let _ = fs::write(path.join("cgroup.kill"), "1");
        if !populated(&path).unwrap_or(true) {
            let _ = remove(&path);
        }
    }
    Ok(stale)
}

/// `proctree-<pid>-<start>-<sequence>`.
fn parse_name(name: &OsStr) -> Option<(i32, u64)> {
    let name = std::str::from_utf8(name.as_bytes()).ok()?;
    let mut parts = name.strip_prefix(PREFIX)?.split('-');
    let pid = parts.next()?.parse().ok()?;
    let start = parts.next()?.parse().ok()?;
    parts.next()?.parse::<u64>().ok()?;
    parts.next().is_none().then_some((pid, start))
}
