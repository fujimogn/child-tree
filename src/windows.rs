//! The Job Object backend for Windows.
//!
//! The child starts suspended and in its own console process group, joins a
//! kill-on-close job, and only then runs. Every descendant belongs to the
//! job, and closing the job, including when the owner dies, kills them all.

use std::{
    io,
    os::windows::{
        io::{AsHandle, OwnedHandle},
        process::CommandExt,
    },
    process::{Child, Command},
    time::Duration,
};

use child_tree_windows::{Job, NEW_PROCESS_GROUP, SPAWN_FLAGS};

use crate::{Backend, Containment, Escapes, Options, TreeState};

/// child-tree's own flags plus the caller's extra flags.
fn creation_flags(options: &Options) -> u32 {
    SPAWN_FLAGS | NEW_PROCESS_GROUP | options.windows_creation_flags
}

/// Exit code of every process the tree kills.
const KILLED_EXIT_CODE: u32 = 1;

#[derive(Debug)]
pub(crate) struct Tree {
    leader: u32,
    /// Keeps the leader's PID, the console process group's ID, from reuse.
    handle: OwnedHandle,
    job: Job,
    ctrl_break: bool,
}

impl Tree {
    /// Wait up to `limit` for the leader to exit, waking as soon as it does.
    /// The caller has checked that the leader is not reaped yet.
    pub(crate) fn wait_leader(&self, leader: &Child, limit: std::time::Duration) -> bool {
        // Win32 reserves u32::MAX milliseconds for an infinite wait. Keep
        // each finite wait below it and let the caller recheck its deadline.
        const MAX_FINITE: Duration = Duration::from_millis(u32::MAX as u64 - 1);
        let limit = if limit == Duration::MAX {
            limit
        } else {
            limit.min(MAX_FINITE)
        };
        child_tree_windows::wait_exit(leader, limit).is_ok()
    }
}

pub(crate) fn spawn(command: &mut Command, options: &Options) -> io::Result<(Child, Tree)> {
    let job = Job::new_kill_on_close()?;
    let child = command.creation_flags(creation_flags(options)).spawn();
    command.creation_flags(0);
    let mut child = child?;
    if let Err(error) = job.adopt(&child) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error.into());
    }
    let leader = child.id();
    let handle = match child.as_handle().try_clone_to_owned() {
        Ok(handle) => handle,
        Err(error) => {
            let _ = job.terminate(KILLED_EXIT_CODE);
            let _ = child.wait();
            return Err(error);
        }
    };
    Ok((
        child,
        Tree {
            leader,
            handle,
            job,
            ctrl_break: options.windows_ctrl_break,
        },
    ))
}

#[cfg(feature = "tokio")]
pub(crate) fn spawn_tokio(
    command: &mut tokio::process::Command,
    options: &Options,
) -> io::Result<(tokio::process::Child, Tree)> {
    let job = Job::new_kill_on_close()?;
    let child = command.creation_flags(creation_flags(options)).spawn();
    command.creation_flags(0);
    let mut child = child?;
    let handle = match job.adopt_tokio_child(&child) {
        Ok(handle) => handle,
        Err(error) => {
            let _ = child.start_kill();
            return Err(error.into());
        }
    };
    let leader = child
        .id()
        .ok_or_else(|| io::Error::other("the child exited before it could be held"))?;
    Ok((
        child,
        Tree {
            leader,
            handle,
            job,
            ctrl_break: options.windows_ctrl_break,
        },
    ))
}

impl Tree {
    pub(crate) fn cgroup_path(&self) -> Option<&std::path::Path> {
        None
    }

    pub(crate) fn finish(&mut self) {}

    pub(crate) fn leader(&self) -> u32 {
        self.leader
    }

    pub(crate) fn containment(&self) -> Containment {
        Containment {
            backend: Backend::JobObject,
            escapes: Escapes::All,
            stops_on_owner_crash: true,
            fallback: None,
        }
    }

    /// Clear kill-on-close, so that closing the job when the tree drops
    /// leaves its processes running. They stay in the job.
    pub(crate) fn detach(&mut self, _: Duration) -> io::Result<()> {
        self.job.set_kill_on_close(false)
    }

    pub(crate) fn kill(&mut self) -> io::Result<()> {
        self.job.terminate(KILLED_EXIT_CODE)
    }

    /// Windows has no polite stop signal: Ctrl+Break to the leader's console
    /// process group when the caller opted in, else nothing. It is sent only
    /// after checking the leader is alive. The retained handle keeps the
    /// group's PID from being reused if the leader exits during the call.
    pub(crate) fn request_stop(&mut self) -> io::Result<()> {
        if !self.ctrl_break || child_tree_windows::wait_exit(&self.handle, Duration::ZERO)? {
            return Ok(());
        }
        // A live leader belongs to the job. If the last process exits
        // before delivery, a failed send no longer needs to stop anything.
        match child_tree_windows::send_ctrl_break(self.leader) {
            Err(_) if self.job.counts().is_ok_and(|counts| counts.active == 0) => Ok(()),
            result => result,
        }
    }

    /// A job does not count a process that has exited, so a tree never
    /// reports `Unreaped`.
    pub(crate) fn state(&mut self) -> io::Result<TreeState> {
        Ok(if self.job.counts()?.active == 0 {
            TreeState::Empty
        } else {
            TreeState::Running
        })
    }

    pub(crate) fn count(&self) -> Option<u32> {
        self.job.counts().ok().map(|counts| counts.active)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extra_flags_are_added_to_child_tree_flags() {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let options = Options::new().windows_creation_flags(CREATE_NO_WINDOW);
        assert_eq!(
            creation_flags(&options),
            SPAWN_FLAGS | NEW_PROCESS_GROUP | CREATE_NO_WINDOW
        );
    }
}
