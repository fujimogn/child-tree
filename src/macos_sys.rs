use crate::is_errno;
use rustix::process::Pid;
use std::time::Duration;

pub(crate) fn group_zombies(group: i32) -> Option<bool> {
    let members = macos_members(group)?;
    let mut zombies = 0;
    for &pid in &members {
        match child_tree_macos::pid_info(pid) {
            Ok(info) if exited(&info) => zombies += 1,
            // A member that exited and was reaped since the listing.
            Err(error) if is_errno(&error, rustix::io::Errno::SRCH) => {}
            _ => return Some(false),
        }
    }
    Some(zombies > 0)
}

/// A zombie, or a process already exiting, which macOS also refuses to
/// signal and which becomes a zombie next.
fn exited(info: &child_tree_macos::ProcessInfo) -> bool {
    info.zombie || info.in_exit
}

/// The members of a process group, retried with a larger buffer while the
/// result may be cut short.
fn macos_members(group: i32) -> Option<Vec<i32>> {
    use child_tree_macos::GroupMembers;
    const INITIAL_CAPACITY: usize = 64;
    const MAX_CAPACITY: usize = 1 << 20;
    const GROWTH_FACTOR: usize = 4;
    let mut buffer = vec![0; INITIAL_CAPACITY];
    loop {
        match child_tree_macos::group_members(group, &mut buffer).ok()? {
            GroupMembers::Empty => return Some(Vec::new()),
            GroupMembers::Complete(count) => {
                buffer.truncate(count);
                return Some(buffer);
            }
            _ if buffer.len() >= MAX_CAPACITY => return None,
            _ => buffer.resize(buffer.len() * GROWTH_FACTOR, 0),
        }
    }
}

pub(crate) fn count_group(group: i32) -> Option<u32> {
    let live = macos_members(group)?
        .into_iter()
        .filter(|&pid| child_tree_macos::pid_info(pid).is_ok_and(|info| !exited(&info)))
        .count();
    u32::try_from(live).ok()
}

pub(crate) fn wait_leader(group: Pid, limit: Duration) -> bool {
    child_tree_macos::wait_exit(group.as_raw_nonzero().get(), limit).is_ok()
}
