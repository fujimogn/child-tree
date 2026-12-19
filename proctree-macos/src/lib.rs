//! Read-only macOS process observations: the members of a process group,
//! one process's group, start time and zombie state, and how this process
//! handles `SIGCHLD`. Each call is one system call behind a safe function.

#![cfg(target_os = "macos")]

use std::{io, mem::MaybeUninit, ptr};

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
