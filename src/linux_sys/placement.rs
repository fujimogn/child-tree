use super::{
    cgroup::Cgroup,
    proc::{Namespaces, self_start},
    stale::PREFIX,
};
use crate::{FallbackReason, linux::CgroupPolicy};
use rustix::process::getpid;
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::{
        OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};

static SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Where this process sits in the cgroup2 hierarchy.
pub(super) struct Own {
    /// The directory of this process's cgroup.
    pub(super) path: PathBuf,
    /// The cgroup2 mount point.
    mount: PathBuf,
    /// This process's cgroup as `/proc/self/cgroup` shows it.
    pub(super) name: String,
}

/// The first successful [`read_own`] result. A process that is moved to
/// another cgroup after its first spawn keeps using the first answer.
pub(super) fn own() -> Result<&'static Own, FallbackReason> {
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
        let start = self_start()?;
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
