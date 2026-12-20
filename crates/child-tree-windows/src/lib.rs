//! Windows Job Object ownership of a child process tree.
//!
//! A [`Job`] is created with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`: when its
//! handle closes, including when the owning process dies, every process in
//! the job is terminated. Spawn the child with [`SPAWN_FLAGS`], then call
//! [`Job::adopt`], which resumes it, so that the child cannot create a
//! descendant before it belongs to the job.

#![cfg(windows)]

use std::{
    io, mem,
    os::windows::io::{AsHandle, AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle, RawHandle},
    ptr,
    time::Duration,
};

use windows_sys::Win32::{
    Foundation::{
        DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE, NTSTATUS, STATUS_NO_MORE_ENTRIES,
        WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    System::{
        Console::{CTRL_BREAK_EVENT, GenerateConsoleCtrlEvent},
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicAccountingInformation,
            JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
            TerminateJobObject,
        },
        Threading::{
            CREATE_NEW_PROCESS_GROUP, CREATE_SUSPENDED, GetCurrentProcess, INFINITE, ResumeThread,
            THREAD_SUSPEND_RESUME, WaitForSingleObject,
        },
    },
};

// `NtGetNextThread` walks the threads of one process. windows-sys 0.101
// declares it neither under Win32 nor under Wdk, so it is declared here, next
// to its only caller `adopt_raw` (ADR-0019). `raw-dylib` links ntdll without an
// import library. Verified on MSVC; the GNU targets need `dlltool` for
// `raw-dylib` and are not verified. On 32-bit x86 the name is imported
// undecorated, as ntdll exports it; that target is not verified either.
#[allow(unsafe_code)]
#[cfg_attr(
    target_arch = "x86",
    link(name = "ntdll", kind = "raw-dylib", import_name_type = "undecorated")
)]
#[cfg_attr(not(target_arch = "x86"), link(name = "ntdll", kind = "raw-dylib"))]
unsafe extern "system" {
    fn NtGetNextThread(
        process: HANDLE,
        thread: HANDLE,
        desired_access: u32,
        handle_attributes: u32,
        flags: u32,
        new_thread: *mut HANDLE,
    ) -> NTSTATUS;
}

/// Creation flags for a child that [`Job::adopt`] will own: start
/// suspended, so that the child cannot create a descendant before it belongs
/// to the job.
///
/// The contract is this order: spawn with these flags, adopt the child into
/// the job, which resumes it, then complete any handshake with the child.
pub const SPAWN_FLAGS: u32 = CREATE_SUSPENDED;

/// `CREATE_NEW_PROCESS_GROUP`, for a caller that adds it to [`SPAWN_FLAGS`].
///
/// This does not select a group to send Ctrl+C to. A new process group only
/// disables Ctrl+C for the child; the console still delivers Ctrl+Break to
/// the group. A caller that adds it stops the child itself, for example by
/// a protocol message, then [`Job::terminate`].
pub const NEW_PROCESS_GROUP: u32 = CREATE_NEW_PROCESS_GROUP;

/// An unnamed, non-inheritable job that terminates its processes on close.
#[derive(Debug)]
pub struct Job {
    handle: OwnedHandle,
}

/// Process counts reported by the job at the time of the query.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct JobCounts {
    /// Processes currently associated with the job.
    pub active: u32,
    /// Processes ever associated with the job, including terminated ones.
    pub total: u32,
}

/// Why [`Job::adopt`] could not take ownership of a child.
#[derive(Debug)]
#[non_exhaustive]
pub enum AdoptError {
    /// The child no longer has a handle (it was already reaped).
    HandleUnavailable,
    /// `AssignProcessToJobObject` refused the child, for example because an
    /// enclosing job does not permit a nested job.
    Assign(io::Error),
    /// The child does not have exactly one thread to resume.
    ThreadCount(usize),
    /// The child's thread was not suspended exactly once.
    NotSuspended(u32),
    /// Another OS call needed to find or resume the thread failed.
    Resume(io::Error),
    /// The child's handle could not be duplicated for the caller.
    Hold(io::Error),
}

impl std::fmt::Display for AdoptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::HandleUnavailable => {
                f.write_str("child process handle is unavailable (already reaped)")
            }
            Self::Assign(error) => write!(f, "cannot assign the child to the job: {error}"),
            Self::ThreadCount(threads) => write!(
                f,
                "cannot identify the suspended child's primary thread ({threads} threads)"
            ),
            Self::NotSuspended(count) => write!(
                f,
                "child was not suspended exactly once (suspend count {count})"
            ),
            Self::Resume(error) => write!(f, "cannot resume the child: {error}"),
            Self::Hold(error) => write!(f, "cannot duplicate the child's handle: {error}"),
        }
    }
}

impl std::error::Error for AdoptError {}

impl From<AdoptError> for io::Error {
    fn from(error: AdoptError) -> Self {
        let kind = match &error {
            AdoptError::HandleUnavailable => io::ErrorKind::InvalidInput,
            AdoptError::Assign(error) | AdoptError::Resume(error) | AdoptError::Hold(error) => {
                error.kind()
            }
            AdoptError::ThreadCount(_) | AdoptError::NotSuspended(_) => io::ErrorKind::InvalidData,
        };
        io::Error::new(kind, error)
    }
}

impl Job {
    /// Create a job with only `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` set.
    #[allow(unsafe_code)]
    pub fn new_kill_on_close() -> io::Result<Self> {
        // SAFETY: null attributes give a non-inheritable handle and null name an
        // unnamed job. A non-null result is a new handle that we own exactly
        // once.
        let job = unsafe {
            let raw = CreateJobObjectW(ptr::null(), ptr::null());
            if raw.is_null() {
                return Err(io::Error::last_os_error());
            }
            Self {
                handle: OwnedHandle::from_raw_handle(raw),
            }
        };
        job.set_kill_on_close(true)?;
        Ok(job)
    }

    /// Set or clear `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, the only limit a
    /// job from [`Job::new_kill_on_close`] has. Once cleared, dropping the
    /// job closes its handle and leaves its processes running, in the job.
    #[allow(unsafe_code)]
    pub fn set_kill_on_close(&self, kill: bool) -> io::Result<()> {
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        if kill {
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        }
        let size = u32::try_from(mem::size_of_val(&limits)).map_err(io::Error::other)?;
        // SAFETY: the job handle is owned by `self` and live for the call;
        // `limits` is a live, correctly sized value of the class's type.
        let ok = unsafe {
            SetInformationJobObject(
                self.handle.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Assign a child spawned with [`SPAWN_FLAGS`] to this job and resume its
    /// only thread.
    ///
    /// The contract is this order: spawn suspended, adopt, which resumes the
    /// child, then complete any handshake with the child. Fails unless the
    /// process has exactly one thread whose suspend count was exactly one.
    ///
    /// On failure the caller must kill the child and drop the job. The child
    /// is not promised to be still suspended: for example, a resume that
    /// finds a suspend count of zero reports [`AdoptError::NotSuspended`]
    /// while the child already runs. A child that cannot be assigned, for
    /// example because an enclosing job forbids nesting, is reported as
    /// [`AdoptError::Assign`]; adoption never continues outside the job.
    ///
    /// The threads are walked within the child process only, so the cost
    /// does not depend on how many threads the rest of the system runs.
    /// Walking them needs `PROCESS_QUERY_INFORMATION` on the process handle,
    /// which the handles of std and tokio children have.
    pub fn adopt(&self, child: &impl AsHandle) -> Result<(), AdoptError> {
        self.adopt_raw(child.as_handle().as_raw_handle(), false)
            .map(|_| ())
    }

    /// Adopt a suspended child process by its borrowed handle and return
    /// a duplicate with the same access rights. See [`Job::adopt`] for the
    /// spawn and cleanup contract. This entry point needs no runtime feature.
    ///
    /// The duplicate keeps the process ID from being reused and can be
    /// passed to [`wait_exit`].
    pub fn adopt_handle(&self, process: BorrowedHandle<'_>) -> Result<OwnedHandle, AdoptError> {
        self.adopt_raw(process.as_raw_handle(), true)?
            .ok_or(AdoptError::HandleUnavailable)
    }

    /// [`Job::adopt`] for a tokio child. A child that tokio has already
    /// reaped has no handle and is reported as [`AdoptError::HandleUnavailable`].
    ///
    /// tokio's `Child` does not lend its handle, so this also returns a
    /// duplicate of it, with the same access: while it is open, the child's
    /// PID cannot be reused, and [`wait_exit`] can wait on it.
    #[cfg(feature = "tokio")]
    pub fn adopt_tokio_child(
        &self,
        child: &tokio::process::Child,
    ) -> Result<OwnedHandle, AdoptError> {
        // While `child` is borrowed it cannot be reaped, so the handle stays
        // open for the whole call.
        let process = child.raw_handle().ok_or(AdoptError::HandleUnavailable)?;
        self.adopt_raw(process, true)?
            .ok_or(AdoptError::HandleUnavailable)
    }

    /// `process` must be a process handle that stays open for the whole call:
    /// the public entries pass a handle borrowed from a live child. With
    /// `hold`, a duplicate of it is returned.
    #[allow(unsafe_code)]
    fn adopt_raw(&self, process: RawHandle, hold: bool) -> Result<Option<OwnedHandle>, AdoptError> {
        // SAFETY: the callers borrow `process` from a child that cannot be
        // reaped during the call, so it is a live process handle throughout.
        // The duplicate and each thread handle `NtGetNextThread` returns on
        // success are new and owned exactly once, and are closed on drop; the
        // handle passed as the cursor stays open until the next call returns.
        unsafe {
            let held = if hold {
                let mut duplicate: HANDLE = ptr::null_mut();
                let current = GetCurrentProcess();
                if DuplicateHandle(
                    current,
                    process,
                    current,
                    &raw mut duplicate,
                    0,
                    0,
                    DUPLICATE_SAME_ACCESS,
                ) == 0
                {
                    return Err(AdoptError::Hold(io::Error::last_os_error()));
                }
                Some(OwnedHandle::from_raw_handle(duplicate))
            } else {
                None
            };
            if AssignProcessToJobObject(self.handle.as_raw_handle(), process) == 0 {
                return Err(AdoptError::Assign(io::Error::last_os_error()));
            }
            // Walk every thread of the child: keep the first, count the rest.
            let mut first: Option<OwnedHandle> = None;
            let mut cursor: Option<OwnedHandle> = None;
            let mut threads = 0_usize;
            loop {
                let from = cursor
                    .as_ref()
                    .or(first.as_ref())
                    .map_or(ptr::null_mut(), AsRawHandle::as_raw_handle);
                let mut next: HANDLE = ptr::null_mut();
                let status =
                    NtGetNextThread(process, from, THREAD_SUSPEND_RESUME, 0, 0, &raw mut next);
                if status == STATUS_NO_MORE_ENTRIES {
                    break;
                }
                if status < 0 {
                    return Err(AdoptError::Resume(io::Error::other(format!(
                        "NtGetNextThread failed with NTSTATUS {status:#010x}"
                    ))));
                }
                let next = OwnedHandle::from_raw_handle(next);
                threads += 1;
                if first.is_none() {
                    first = Some(next);
                } else {
                    cursor = Some(next);
                }
            }
            let (1, Some(thread)) = (threads, first) else {
                return Err(AdoptError::ThreadCount(threads));
            };
            let previous = ResumeThread(thread.as_raw_handle());
            if previous == u32::MAX {
                return Err(AdoptError::Resume(io::Error::last_os_error()));
            }
            if previous != 1 {
                return Err(AdoptError::NotSuspended(previous));
            }
            Ok(held)
        }
    }

    /// Terminate every process in the job with `exit_code`.
    #[allow(unsafe_code)]
    pub fn terminate(&self, exit_code: u32) -> io::Result<()> {
        // SAFETY: the job handle is owned by `self` and live for the call.
        if unsafe { TerminateJobObject(self.handle.as_raw_handle(), exit_code) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Read the job's current and cumulative process counts.
    ///
    /// The counts are those at the time of the query. Right after a process
    /// exits, the active count may still include it for a short time.
    #[allow(unsafe_code)]
    pub fn counts(&self) -> io::Result<JobCounts> {
        let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        let size = u32::try_from(mem::size_of_val(&info)).map_err(io::Error::other)?;
        let mut written = 0_u32;
        // SAFETY: the job handle is live; `info` is writable for `size` bytes
        // of the class's type and `written` is a writable u32.
        let ok = unsafe {
            QueryInformationJobObject(
                self.handle.as_raw_handle(),
                JobObjectBasicAccountingInformation,
                (&raw mut info).cast(),
                size,
                &raw mut written,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        if written != size {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(JobCounts {
            active: info.ActiveProcesses,
            total: info.TotalProcesses,
        })
    }

    /// Report whether `child` belongs to this job (or to a job nested in it).
    pub fn contains(&self, child: &impl AsHandle) -> io::Result<bool> {
        self.contains_raw(child.as_handle().as_raw_handle())
    }

    /// [`Job::contains`] for a tokio child. A reaped child is `InvalidInput`.
    #[cfg(feature = "tokio")]
    pub fn contains_tokio_child(&self, child: &tokio::process::Child) -> io::Result<bool> {
        let process = child.raw_handle().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "child process handle is unavailable (already reaped)",
            )
        })?;
        self.contains_raw(process)
    }

    /// `process` must stay open for the whole call, as for `adopt_raw`.
    #[allow(unsafe_code)]
    fn contains_raw(&self, process: RawHandle) -> io::Result<bool> {
        let mut result = 0;
        // SAFETY: `process` is borrowed from a live child, the job handle is owned by
        // `self`, and `result` is a writable BOOL.
        if unsafe { IsProcessInJob(process, self.handle.as_raw_handle(), &raw mut result) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(result != 0)
    }
}

/// Wait up to `limit` for the process behind `process` to exit, without
/// reaping it. Returns `true` once it has exited, or if it already has, and
/// `false` when `limit` runs out first. The limit is rounded up to whole
/// milliseconds; a limit of about 49 days or more waits without one.
pub fn wait_exit(process: &impl AsHandle, limit: Duration) -> io::Result<bool> {
    wait_raw(process.as_handle().as_raw_handle(), limit)
}

/// `process` must stay open for the whole call, as for `adopt_raw`.
#[allow(unsafe_code)]
fn wait_raw(process: RawHandle, limit: Duration) -> io::Result<bool> {
    let millis = limit
        .as_nanos()
        .div_ceil(1_000_000)
        .try_into()
        .unwrap_or(INFINITE);
    // SAFETY: `process` is borrowed from a live handle for the whole call and
    // is only waited on.
    match unsafe { WaitForSingleObject(process, millis) } {
        WAIT_OBJECT_0 => Ok(true),
        WAIT_TIMEOUT => Ok(false),
        WAIT_FAILED => Err(io::Error::last_os_error()),
        other => Err(io::Error::other(format!(
            "WaitForSingleObject returned {other:#x}"
        ))),
    }
}

/// Send `CTRL_BREAK_EVENT` to the console process group `process_group`, the
/// process ID of a live process started with [`NEW_PROCESS_GROUP`]. Pass
/// only such a PID, and hold a handle to that process so that the PID cannot
/// have been reused: the console treats a group ID that no live process
/// leads in ways that are not documented. The event
/// reaches only the members of that group attached to this process's
/// console: a process started with `CREATE_NO_WINDOW`, `DETACHED_PROCESS` or
/// `CREATE_NEW_CONSOLE`, one that has started a group of its own, or one
/// still starting and not yet on the console does not receive it. Fails
/// when this process has no console. A process that
/// has no handler for the event exits, as with Ctrl+Break in a console;
/// a handler may ignore it.
#[allow(unsafe_code)]
pub fn send_ctrl_break(process_group: u32) -> io::Result<()> {
    if process_group == 0 {
        // 0 names every process on this console, this one included.
        return Err(io::ErrorKind::InvalidInput.into());
    }
    // SAFETY: the call takes two integers and touches no memory of ours.
    if unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, process_group) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
