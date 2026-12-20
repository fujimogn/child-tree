use super::{
    cgroup::{kill, populated, remove},
    placement::own,
    proc::{Namespaces, proc_in_current_pid_namespace, stat},
    reap::drain_pending,
};
use rustix::{
    io::Errno,
    process::{Pid, geteuid, test_kill_process},
};
use std::{
    ffi::OsStr,
    fs, io,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
};

pub(super) const PREFIX: &str = "child-tree-";
/// The prefix used while the crate was published as proctree (0.1.0), so that
/// `sweep_stale_cgroups` still removes cgroups left by an owner on that version.
const LEGACY_PREFIX: &str = "proctree-";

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
        let Some(owner) = CgroupOwner::parse(&entry.file_name()) else {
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
            let _ = kill(&path);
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

#[derive(Debug, PartialEq, Eq)]
pub(super) struct CgroupOwner {
    pub(super) pid: Pid,
    pub(super) start: u64,
    pub(super) namespaces: Option<Namespaces>,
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

    pub(super) fn name(pid: Pid, start: u64, sequence: u64, namespaces: Namespaces) -> String {
        format!(
            "{PREFIX}{}-{start}-{sequence}-{}-{}",
            pid.as_raw_nonzero(),
            namespaces.pid,
            namespaces.time
        )
    }

    /// `child-tree-<pid>-<start>-<sequence>-<pidns>-<timens>`, or the older
    /// three-number form. Older versions reject names with the namespace suffix.
    pub(super) fn parse(name: &OsStr) -> Option<Self> {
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
        parts.next().is_none().then_some(Self {
            pid,
            start,
            namespaces,
        })
    }
}
