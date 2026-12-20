use super::{
    cgroup::Cgroup,
    proc::{Stat, StatReader},
};
use crate::is_errno;
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    io::Errno,
    process::{Pid, PidfdFlags, WaitId, WaitIdOptions, getpid, pidfd_open, waitid},
};
use std::{
    fs, io,
    os::fd::AsFd,
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
};

/// Set once by `enable_subreaper`; only then can members become our orphans.
static SUBREAPER: AtomicBool = AtomicBool::new(false);

static PENDING: Mutex<Vec<Pending>> = Mutex::new(Vec::new());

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
        let mut reader = StatReader::default();
        self.reap_with(|pid| reader.try_read(pid));
    }

    pub(super) fn reap_with(&mut self, mut read: impl FnMut(i32) -> io::Result<Stat>) {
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
            let stat = match read(pid) {
                Ok(stat) => stat,
                Err(error)
                    if error.kind() == io::ErrorKind::NotFound || is_errno(&error, Errno::SRCH) =>
                {
                    // A hidden proc entry does not identify the process or prove
                    // it was reaped. Readability alone can mean an unreaped zombie.
                    let mut fds = [PollFd::new(&pidfd, PollFlags::IN)];
                    let immediate = Timespec {
                        tv_sec: 0,
                        tv_nsec: 0,
                    };
                    let reaped = poll(&mut fds, Some(&immediate)).is_ok()
                        && fds[0].revents().contains(PollFlags::HUP);
                    return !reaped;
                }
                Err(_) => return true,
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

impl Cgroup {
    /// Exited members disappear from cgroup.procs before being reaped.
    /// Their proc entries still give their parent and cgroup while the
    /// directory exists. Select only children of this subreaper.
    pub(crate) fn reap_orphans(&self, ledger: &mut Ledger, leader: i32) {
        if !subreaper_enabled() {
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
}

pub(crate) fn subreaper_enabled() -> bool {
    SUBREAPER.load(Ordering::Acquire)
}
