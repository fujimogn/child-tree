use super::{
    placement::own,
    proc::{StatReader, cgroup_path, read_small, stat},
};
use crate::is_errno;
use crate::{Deadline, Poll, pause};
use rustix::{
    io::Errno,
    process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal},
};
use std::{
    fs, io,
    path::{Path, PathBuf},
    thread,
    time::Duration,
};

pub(super) const PROCS_FILE: &str = "cgroup.procs";
pub(super) const KILL_FILE: &str = "cgroup.kill";

pub(super) fn kill(path: &Path) -> io::Result<()> {
    match fs::write(path.join(KILL_FILE), "1") {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// A cgroup this process created for one tree.
#[derive(Debug)]
pub(crate) struct Cgroup {
    /// The directory under the cgroup2 mount.
    pub(super) path: PathBuf,
    /// The path as `/proc/<pid>/cgroup` shows it.
    pub(super) name: String,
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
        let procs = self.path.join(PROCS_FILE);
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
        kill(&self.path)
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

    pub(super) fn holds(&self, pid: Pid) -> bool {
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
        let target = own.path.join(PROCS_FILE);
        let mut moved = Vec::new();
        let Err(error) = self.move_all(&target, &mut moved, limit) else {
            return Ok(());
        };
        let procs = self.path.join(PROCS_FILE);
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
                    Err(error) if is_errno(&error, Errno::SRCH) => {}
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
    cgroup_path(text).is_some_and(matches)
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
        Err(error) if is_errno(&error, Errno::SRCH) => Ok(()),
        result => result,
    }
}

pub(super) fn retry_detach(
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

pub(super) fn signal_all(
    members: impl IntoIterator<Item = i32>,
    mut signal: impl FnMut(Pid) -> io::Result<()>,
) -> io::Result<()> {
    let mut result = Ok(());
    for pid in members.into_iter().filter_map(Pid::from_raw) {
        if let Err(error) = signal(pid)
            && !is_errno(&error, Errno::SRCH)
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
pub(super) const ADOPT_ROUNDS: usize = 8;

/// The members of `root`'s process group and their descendants by parent
/// PID among `candidates`, `root` excluded. `root` leads the group.
/// Each PID comes with its start time, to recognise it later.
fn descendants(root: i32, candidates: &[i32]) -> Vec<(i32, u64)> {
    let mut reader = StatReader::default();
    let mut table: Vec<(i32, i32, u64)> = candidates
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
    traverse_descendants(root, &mut table)
}

fn traverse_descendants(root: i32, table: &mut [(i32, i32, u64)]) -> Vec<(i32, u64)> {
    // Keep the original order among children of the same parent.
    table.sort_by_key(|&(_, parent, _)| parent);
    let mut found = vec![(root, 0)];
    let mut next = 0;
    while next < found.len() {
        let parent = found[next].0;
        let first_child = table.partition_point(|&(_, ppid, _)| ppid < parent);
        found.extend(
            table[first_child..]
                .iter()
                .take_while(|&&(_, ppid, _)| ppid == parent)
                .filter(|&&(pid, _, _)| pid != root)
                .map(|&(pid, _, start)| (pid, start)),
        );
        next += 1;
    }
    found.remove(0);
    found
}

pub(super) fn populated(path: &Path) -> io::Result<bool> {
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
pub(super) fn remove(path: &Path) -> io::Result<bool> {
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
        Err(error) if is_errno(&error, Errno::BUSY) => Ok(None),
        Err(error) => Err(error),
    }
}

/// The processes directly in the cgroup at `path`.
fn read_procs(path: &Path, members: &mut Vec<i32>) {
    let mut procs = Vec::new();
    if read_small(path.join(PROCS_FILE), &mut procs).is_ok() {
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

#[cfg(test)]
mod tests {
    use super::traverse_descendants;

    #[test]
    fn descendant_index_preserves_breadth_first_and_sibling_order() {
        let mut processes = [
            (101, 10, 102),
            (200, 100, 201),
            (100, 10, 101),
            (400, 200, 401),
            (10, 10, 11),
            (500, 7, 501),
            (300, 101, 301),
        ];
        assert_eq!(
            traverse_descendants(10, &mut processes),
            [(101, 102), (100, 101), (300, 301), (200, 201), (400, 401)]
        );
    }
}
