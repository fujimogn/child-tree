use crate::is_errno;
use rustix::{
    io::Errno,
    process::{Pid, PidfdFlags, getpid, pidfd_open},
};
use std::{fs, io, os::unix::fs::MetadataExt};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Namespaces {
    pub(super) pid: u64,
    pub(super) time: u64,
}

impl Namespaces {
    pub(super) fn current() -> io::Result<Self> {
        let pid = fs::metadata("/proc/self/ns/pid")?.ino();
        // Linux presents proc start times in the reader's time namespace.
        const NO_TIME_NAMESPACE: u64 = 0;
        let time = match fs::metadata("/proc/self/ns/time") {
            Ok(metadata) => metadata.ino(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => NO_TIME_NAMESPACE,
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

    pub(super) fn try_read(&mut self, pid: i32) -> io::Result<Stat> {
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
    const MIN_SPARE: usize = 256;
    const BUFFER_RESERVATION: usize = 4096;
    buffer.clear();
    let file = open(path, OFlags::RDONLY | OFlags::CLOEXEC, Mode::empty())?;
    loop {
        if buffer.capacity() - buffer.len() < MIN_SPARE {
            buffer.reserve(BUFFER_RESERVATION);
        }
        if rustix::io::read(&file, rustix::buffer::spare_capacity(buffer))? == 0 {
            return Ok(());
        }
    }
}

pub(super) fn parse_stat(text: &[u8]) -> Option<Stat> {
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
    let mut members = Vec::new();
    if let Ok(pids) = proc_pids() {
        let mut reader = StatReader::default();
        scan_group(
            pgrp,
            pids,
            |pid| reader.try_read(pid),
            |pid, stat| {
                members.push((pid, stat));
                true
            },
        );
    }
    members
}

pub(crate) fn group_zombies(pgrp: i32) -> Option<bool> {
    let pids = proc_pids().ok()?;
    let mut reader = StatReader::default();
    group_zombies_in(pgrp, pids, |pid| reader.try_read(pid))
}

fn group_zombies_in(
    pgrp: i32,
    pids: impl Iterator<Item = io::Result<i32>>,
    read_stat: impl FnMut(i32) -> io::Result<Stat>,
) -> Option<bool> {
    let mut has_zombie = false;
    let mut has_live_member = false;
    let complete = scan_group(pgrp, pids, read_stat, |_, stat| {
        if stat.is_zombie() {
            has_zombie = true;
            true
        } else {
            has_live_member = true;
            false
        }
    });
    if has_live_member {
        Some(false)
    } else {
        complete.then_some(has_zombie)
    }
}

fn proc_pids() -> io::Result<impl Iterator<Item = io::Result<i32>>> {
    Ok(fs::read_dir("/proc")?.filter_map(|entry| match entry {
        Ok(entry) => entry.file_name().to_str()?.parse().ok().map(Ok),
        Err(error) => Some(Err(error)),
    }))
}

/// Visit group members until the callback stops the scan. An unreadable
/// process may belong to this group, so only a complete scan can settle it.
fn scan_group(
    pgrp: i32,
    pids: impl Iterator<Item = io::Result<i32>>,
    mut read_stat: impl FnMut(i32) -> io::Result<Stat>,
    mut visit: impl FnMut(i32, Stat) -> bool,
) -> bool {
    let mut complete = true;
    for pid in pids {
        let Ok(pid) = pid else {
            complete = false;
            continue;
        };
        match read_stat(pid) {
            Ok(stat) if stat.pgrp == pgrp => {
                if !visit(pid, stat) {
                    return false;
                }
            }
            Err(error) if is_errno(&error, Errno::SRCH) => {}
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    && Pid::from_raw(pid).is_some_and(|pid| {
                        matches!(pidfd_open(pid, PidfdFlags::empty()), Err(Errno::SRCH))
                    }) => {}
            Err(_) => complete = false,
            _ => {}
        }
    }
    complete
}

#[cfg(test)]
#[test]
fn group_zombies_stops_reading_after_a_live_member_of_its_group() {
    let group = 101;
    let mut inspected = Vec::new();
    let result = group_zombies_in(group, (1..=4).map(Ok), |pid| {
        inspected.push(pid);
        let (pgrp, state) = match pid {
            1 => (group + 1, b'R'),
            2 => (group, b'Z'),
            3 => (group, b'S'),
            _ => panic!("read another process after finding a live group member"),
        };
        Ok(Stat {
            state,
            threads: 1,
            ppid: 1,
            pgrp,
            start: 10,
        })
    });
    assert_eq!(result, Some(false));
    assert_eq!(inspected, [1, 2, 3]);
}

/// Read the start time each time a cgroup is named. Proc reports it in the
/// reader's time namespace, which can change without a change of PID.
pub(super) fn self_start() -> io::Result<u64> {
    let mut text = Vec::new();
    read_small("/proc/self/stat", &mut text)?;
    parse_stat(&text)
        .map(|stat| stat.start)
        .ok_or_else(|| io::Error::other("cannot read this process's start time"))
}

pub(super) fn proc_in_current_pid_namespace() -> bool {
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

/// The path in the unified cgroup hierarchy, from a procfs cgroup file.
pub(super) fn cgroup_path(text: &str) -> Option<&str> {
    text.lines().find_map(|line| line.strip_prefix("0::"))
}

pub(crate) fn count_group(group: i32) -> Option<u32> {
    let live = group_members(group)
        .into_iter()
        .filter(|(_, stat)| !stat.is_zombie())
        .count();
    u32::try_from(live).ok()
}

pub(crate) fn wait_leader(group: Pid, limit: std::time::Duration) -> bool {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    let Ok(pidfd) = pidfd_open(group, PidfdFlags::empty()) else {
        return false;
    };
    let timeout = Timespec::try_from(limit).unwrap_or(Timespec {
        tv_sec: i64::MAX,
        tv_nsec: 0,
    });
    poll(&mut [PollFd::new(&pidfd, PollFlags::IN)], Some(&timeout)).is_ok()
}
