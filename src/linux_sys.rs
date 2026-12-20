//! Linux process observations and cgroup v2 support.

mod cgroup;
mod placement;
mod proc;
mod reap;
mod stale;

pub(crate) use cgroup::Cgroup;
pub(crate) use placement::{Placement, decide};
pub(crate) use proc::{StatReader, group_members, group_zombies};
pub(crate) use reap::{Ledger, Pending, SUBREAPER, drain_pending, enable_subreaper, push_pending};
pub(crate) use stale::sweep_stale_cgroups;

#[cfg(test)]
use cgroup::{ADOPT_ROUNDS, retry_detach, signal_all};
#[cfg(test)]
use proc::{Namespaces, STAT_READS, parse_stat};
#[cfg(test)]
use rustix::{io::Errno, process::Pid};
#[cfg(test)]
use stale::{CgroupOwner, PREFIX};

#[cfg(test)]
mod tests;
