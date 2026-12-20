use super::{
    cgroup::{Cgroup, KILL_FILE, PROCS_FILE},
    proc::{Namespaces, cgroup_path, self_start},
    stale::CgroupOwner,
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
    let name = cgroup_path(&cgroup)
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

pub(crate) enum Placement {
    Cgroup(Cgroup),
    Fallback(FallbackReason),
}

impl CgroupPolicy {
    pub(crate) fn is_strict(&self) -> bool {
        matches!(self, Self::Delegated(_))
    }
}

/// Pick the Linux backend before spawning the child.
pub(crate) fn decide(policy: &CgroupPolicy) -> io::Result<Placement> {
    if matches!(policy, CgroupPolicy::Off) {
        return Ok(Placement::Fallback(FallbackReason::Disabled));
    }
    let own = match own() {
        Ok(own) => own,
        Err(reason) => {
            return fail(policy, reason, || {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "no cgroup v2 hierarchy for the declared delegation",
                )
            });
        }
    };
    if let CgroupPolicy::Delegated(declared) = policy {
        check_delegation(own, declared)?;
    } else if !auto_delegated(own) {
        return Ok(Placement::Fallback(FallbackReason::NotDelegated));
    }
    match create_cgroup(own) {
        Ok(placement) => Ok(placement),
        Err(error) => fail(policy, FallbackReason::CreateFailed(error.kind()), || error),
    }
}

fn fail(
    policy: &CgroupPolicy,
    fallback: FallbackReason,
    error: impl FnOnce() -> io::Error,
) -> io::Result<Placement> {
    if policy.is_strict() {
        Err(error())
    } else {
        Ok(Placement::Fallback(fallback))
    }
}

fn check_delegation(own: &Own, declared: &Path) -> io::Result<()> {
    if !declared.is_absolute()
        || !declared.starts_with(&own.mount)
        || !own.path.starts_with(declared)
        || !declared.join(KILL_FILE).exists()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the declared cgroup is not this process's cgroup or an ancestor with cgroup.kill",
        ));
    }
    for path in [declared, &declared.join(PROCS_FILE)] {
        rustix::fs::access(path, rustix::fs::Access::WRITE_OK).map_err(|_| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the declared cgroup is not writable",
            )
        })?;
    }
    Ok(())
}

fn create_cgroup(own: &Own) -> io::Result<Placement> {
    let namespaces = Namespaces::current()?;
    let start = self_start()?;
    let leaf = CgroupOwner::name(
        getpid(),
        start,
        SEQUENCE.fetch_add(1, Ordering::Relaxed),
        namespaces,
    );
    let path = own.path.join(&leaf);
    fs::create_dir(&path)?;
    if !path.join(KILL_FILE).exists() {
        let _ = fs::remove_dir(&path);
        // Preserve fallback here even for an explicit delegation.
        return Ok(Placement::Fallback(FallbackReason::NoCgroupKill));
    }
    let name = format!("{}/{leaf}", own.name.trim_end_matches('/'));
    Ok(Placement::Cgroup(Cgroup { path, name }))
}
