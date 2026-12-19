//! Read-only macOS process observations: the members of a process group,
//! one process's group, start time and zombie state, how this process
//! handles `SIGCHLD`, and a wait for a process to exit. Each call is one or
//! a few system calls behind a safe function.

#![cfg(target_os = "macos")]

use std::{
    io,
    mem::MaybeUninit,
    os::fd::{FromRawFd, OwnedFd},
    ptr,
    time::Duration,
};

// sys/proc_info.h defines this bit in proc_bsdinfo.pbi_flags.
const PROC_FLAG_INEXIT: u32 = 0x4;

/// Members observed in one process group query.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum GroupMembers {
    /// The group has no members.
    Empty,
    /// All members fit; the first `count` slots hold their PIDs.
    Complete(usize),
    /// The members filled the buffer exactly up to the reserved last slot;
    /// more may exist. Retry with a larger buffer.
    Full,
    /// More members exist than the buffer holds. Retry with a larger buffer.
    Truncated,
}

/// A process snapshot, including the start time used to distinguish reused PIDs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct ProcessInfo {
    /// The process ID.
    pub pid: i32,
    /// The process group ID.
    pub pgid: i32,
    /// Start time, seconds part.
    pub start_seconds: u64,
    /// Start time, microseconds part.
    pub start_microseconds: u64,
    /// The process has exited and waits to be reaped.
    pub zombie: bool,
    /// The process is exiting.
    pub in_exit: bool,
}

/// The current process's disposition for SIGCHLD.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum SigchldDisposition {
    /// Children stay as zombies until waited for.
    Waitable,
    /// `SIGCHLD` is ignored, so children are reaped automatically.
    Ignored,
    /// `SA_NOCLDWAIT` is set, so children are reaped automatically.
    AutoReap,
}

/// Lists group members in the caller's buffer. Supply at least two slots.
/// The last slot is reserved to tell a full result from a truncated result.
/// For either result the preceding slots hold reported PIDs. For
/// `Complete(count)` only the first `count` slots hold reported PIDs.
#[allow(unsafe_code)]
pub fn group_members(pgid: i32, output: &mut [i32]) -> io::Result<GroupMembers> {
    if pgid <= 0 || output.len() < 2 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let bytes = i32::try_from(size_of_val(output)).map_err(|_| io::ErrorKind::InvalidInput)?;
    // SAFETY: errno points to writable, thread-local storage. The buffer covers
    // exactly bytes writable bytes, has pid_t's alignment, and cannot escape.
    let (written, errno) = unsafe {
        let errno = libc::__error();
        *errno = 0;
        let written = libc::proc_listpgrppids(pgid, output.as_mut_ptr().cast(), bytes);
        (written, *errno)
    };
    if written <= 0 && errno != 0 {
        return Err(io::Error::from_raw_os_error(errno));
    }
    let count = usize::try_from(written).map_err(|_| io::ErrorKind::InvalidData)?;
    let capacity = output.len() - 1;
    Ok(match count {
        0 => GroupMembers::Empty,
        count if count < capacity => GroupMembers::Complete(count),
        count if count == capacity => GroupMembers::Full,
        count if count == output.len() => GroupMembers::Truncated,
        _ => return Err(io::ErrorKind::InvalidData.into()),
    })
}

/// Observes a PID, including an exited child that has yet to be reaped.
#[allow(unsafe_code)]
pub fn pid_info(pid: i32) -> io::Result<ProcessInfo> {
    if pid <= 0 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut output = MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let capacity = i32::try_from(size_of::<libc::proc_bsdinfo>()).unwrap();
    // SAFETY: libc supplies the ABI size and alignment. The buffer stays alive
    // for the call and is read only if the full structure was written.
    let info = unsafe {
        // For this flavor a nonzero argument includes unreaped zombies.
        let written = libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            1,
            output.as_mut_ptr().cast(),
            capacity,
        );
        if written == 0 {
            return Err(io::Error::last_os_error());
        }
        if written != capacity {
            return Err(io::ErrorKind::InvalidData.into());
        }
        output.assume_init()
    };
    let observed_pid = i32::try_from(info.pbi_pid).map_err(|_| io::ErrorKind::InvalidData)?;
    let pgid = i32::try_from(info.pbi_pgid).map_err(|_| io::ErrorKind::InvalidData)?;
    if observed_pid != pid || pgid <= 0 || info.pbi_start_tvusec >= 1_000_000 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(ProcessInfo {
        pid: observed_pid,
        pgid,
        start_seconds: info.pbi_start_tvsec,
        start_microseconds: info.pbi_start_tvusec,
        zombie: info.pbi_status == libc::SZOMB,
        in_exit: info.pbi_flags & PROC_FLAG_INEXIT != 0,
    })
}

/// Reads the current SIGCHLD disposition without changing it.
#[allow(unsafe_code)]
pub fn read_sigchld() -> io::Result<SigchldDisposition> {
    let mut previous = MaybeUninit::<libc::sigaction>::zeroed();
    // SAFETY: the null input requests a read. The stack buffer has the ABI size
    // and alignment supplied by libc and is read only after success.
    let action = unsafe {
        if libc::sigaction(libc::SIGCHLD, ptr::null(), previous.as_mut_ptr()) != 0 {
            return Err(io::Error::last_os_error());
        }
        previous.assume_init()
    };
    if action.sa_sigaction == libc::SIG_IGN {
        Ok(SigchldDisposition::Ignored)
    } else if action.sa_flags & libc::SA_NOCLDWAIT != 0 {
        Ok(SigchldDisposition::AutoReap)
    } else {
        Ok(SigchldDisposition::Waitable)
    }
}

/// The longest wait `wait_exit` asks the kernel for at once; the kernel
/// rejects longer timeouts, so a longer `limit` returns early.
const LONGEST_WAIT: Duration = Duration::from_secs(100_000_000);

/// Waits up to `limit` for the process `pid` to exit, without reaping it.
/// Returns `true` once it has exited, or if it already has, and `false`
/// when `limit` runs out first. A `limit` beyond about three years waits
/// that long.
///
/// The PID must name a process that cannot be reaped and reused during the
/// call, such as a child of this process that is not waited for meanwhile.
#[allow(unsafe_code)]
pub fn wait_exit(pid: i32, limit: Duration) -> io::Result<bool> {
    let ident = usize::try_from(pid)
        .ok()
        .filter(|&ident| ident > 0)
        .ok_or(io::ErrorKind::InvalidInput)?;
    let limit = limit.min(LONGEST_WAIT);
    let timeout = libc::timespec {
        tv_sec: limit.as_secs() as libc::time_t,
        tv_nsec: libc::c_long::from(limit.subsec_nanos()),
    };
    let change = libc::kevent {
        ident,
        filter: libc::EVFILT_PROC,
        flags: libc::EV_ADD | libc::EV_ONESHOT,
        fflags: libc::NOTE_EXIT,
        data: 0,
        udata: ptr::null_mut(),
    };
    let mut event = MaybeUninit::<libc::kevent>::zeroed();
    // SAFETY: a descriptor returned by kqueue is owned here alone and closed
    // by the OwnedFd. kevent reads one change and writes at most one event
    // into a buffer of the ABI size and alignment from libc, which is read
    // only when kevent reports it written; the timeout outlives the call.
    // The error of a failed kevent is read before the queue is closed, which
    // could overwrite errno.
    let result = unsafe {
        let queue = libc::kqueue();
        if queue < 0 {
            return Err(io::Error::last_os_error());
        }
        let _queue = OwnedFd::from_raw_fd(queue);
        match libc::kevent(queue, &change, 1, event.as_mut_ptr(), 1, &timeout) {
            0 => Ok(None),
            1 => Ok(Some(event.assume_init())),
            _ => Err(io::Error::last_os_error()),
        }
    };
    match result? {
        None => Ok(false),
        Some(event) if event.flags & libc::EV_ERROR == 0 => Ok(true),
        // The process exited and is a zombie, which accepts no new filter.
        Some(event) if event.data == libc::ESRCH as isize => Ok(true),
        Some(event) => Err(io::Error::from_raw_os_error(event.data as i32)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::time::Instant;

    fn pid(child: &std::process::Child) -> i32 {
        i32::try_from(child.id()).unwrap()
    }

    #[test]
    fn wait_exit_wakes_when_the_process_exits() {
        let mut child = Command::new("/bin/sleep").arg("0.2").spawn().unwrap();
        let started = Instant::now();
        assert!(wait_exit(pid(&child), Duration::from_secs(20)).unwrap());
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(child.wait().unwrap().success());
    }

    #[test]
    fn wait_exit_returns_false_at_the_limit() {
        let mut child = Command::new("/bin/sleep").arg("20").spawn().unwrap();
        assert!(!wait_exit(pid(&child), Duration::from_millis(100)).unwrap());
        assert!(child.try_wait().unwrap().is_none());
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn wait_exit_sees_a_zombie_as_exited() {
        let mut child = Command::new("/usr/bin/true").spawn().unwrap();
        let pid = pid(&child);
        while !pid_info(pid).unwrap().zombie {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(wait_exit(pid, Duration::from_secs(20)).unwrap());
        child.wait().unwrap();
    }

    #[test]
    fn wait_exit_rejects_a_pid_that_is_not_one() {
        assert_eq!(
            wait_exit(0, Duration::ZERO).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }
}
