use super::{AdoptError, Job, SPAWN_FLAGS, only_thread, resume_thread, wait_exit};
use std::{
    io,
    os::windows::{
        io::{AsHandle, AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle},
        process::CommandExt,
    },
    process::{Child, Command, Stdio},
    ptr,
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::{DuplicateHandle, ERROR_ACCESS_DENIED},
    System::Threading::{GetCurrentProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE},
};

struct SuspendedChild(Child);

impl SuspendedChild {
    fn spawn() -> Self {
        Self(
            Command::new(std::env::current_exe().unwrap())
                .arg("--list")
                .creation_flags(SPAWN_FLAGS)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        )
    }

    fn assert_cleaned_up(mut self, job: Job) {
        assert!(job.contains(&self.0).unwrap());
        assert!(self.0.try_wait().unwrap().is_none());
        drop(job);
        assert!(wait_exit(&self.0, Duration::from_secs(10)).unwrap());
        assert!(!self.0.wait().unwrap().success());
    }
}

impl Drop for SuspendedChild {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) && self.0.kill().is_ok() {
            let _ = self.0.wait();
        }
    }
}

#[allow(unsafe_code)]
fn duplicate_with_access(handle: BorrowedHandle<'_>, access: u32) -> io::Result<OwnedHandle> {
    let mut duplicate = ptr::null_mut();
    // SAFETY: the original handle lives through the call. Both process
    // pseudo-handles name this process, and duplicate is writable.
    let ok = unsafe {
        let process = GetCurrentProcess();
        DuplicateHandle(
            process,
            handle.as_raw_handle(),
            process,
            &raw mut duplicate,
            access,
            0,
            0,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the successful call returned a new handle owned by this process.
    Ok(unsafe { OwnedHandle::from_raw_handle(duplicate) })
}

#[test]
fn adoption_reports_thread_enumeration_failure_after_assignment() {
    let child = SuspendedChild::spawn();
    let job = Job::new_kill_on_close().unwrap();
    // Assignment needs these two rights. Enumeration separately needs
    // PROCESS_QUERY_INFORMATION, which this duplicate does not have.
    let restricted =
        duplicate_with_access(child.0.as_handle(), PROCESS_SET_QUOTA | PROCESS_TERMINATE).unwrap();
    let error = job.adopt_handle(restricted.as_handle()).unwrap_err();
    assert!(
        matches!(error, AdoptError::ThreadEnumeration(_)),
        "{error:?}"
    );
    let error = io::Error::from(error);
    assert!(matches!(
        error
            .get_ref()
            .and_then(|source| source.downcast_ref::<AdoptError>()),
        Some(AdoptError::ThreadEnumeration(_))
    ));
    child.assert_cleaned_up(job);
}

#[test]
fn a_thread_without_resume_access_reports_resume_failure() {
    let child = SuspendedChild::spawn();
    let job = Job::new_kill_on_close().unwrap();
    job.assign_process(child.0.as_handle()).unwrap();
    let thread = only_thread(child.0.as_handle()).unwrap();
    let restricted = duplicate_with_access(thread.as_handle(), 0).unwrap();
    let error = resume_thread(restricted.as_handle()).unwrap_err();
    match error {
        AdoptError::Resume(error) => {
            assert_eq!(error.raw_os_error(), Some(ERROR_ACCESS_DENIED as i32));
        }
        other => panic!("expected a resume failure, got {other:?}"),
    }
    child.assert_cleaned_up(job);
}
