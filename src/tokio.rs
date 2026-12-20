//! The same API for `tokio::process`, waiting without blocking the runtime.
//!
//! [`spawn`] returns a tokio [`Child`] with a [`Tree`] of this module, whose
//! methods have the names and meaning of [`crate::Tree`]'s; those that wait
//! are `async`. The two `Tree` types are distinct, so a tokio child cannot be
//! passed to the std tree by mistake:
//!
//! ```compile_fail
//! # fn wrong() -> std::io::Result<()> {
//! let (mut child, _) = child_tree::tokio::spawn(&mut tokio::process::Command::new("true"))?;
//! let (_, mut tree) = child_tree::spawn(&mut std::process::Command::new("true"))?;
//! tree.state(&mut child)?;
//! # Ok(())
//! # }
//! ```
//!
//! Waiting needs a tokio runtime with its time driver enabled. A wait on
//! `&mut self` that is cancelled, by dropping its future, leaves
//! the tree held and usable: nothing is killed, and the tree can be waited
//! on again. [`Tree::close`] takes the tree, so cancelling it drops the tree,
//! which kills what is left without waiting.

use std::{io, path::Path, process::ExitStatus, time::Duration};

use ::tokio::process::{Child, ChildStdin, Command};

use crate::{
    Containment, Deadline, DetachError, Options, Poll, Stopped, TreeState, drain_timeout, pause,
};

/// [`crate::spawn`] for a tokio command.
pub fn spawn(command: &mut Command) -> io::Result<(Child, Tree)> {
    spawn_with(command, &Options::default())
}

/// [`crate::spawn_with`] for a tokio command.
pub fn spawn_with(command: &mut Command, options: &Options) -> io::Result<(Child, Tree)> {
    let (child, inner) = crate::sys::spawn_tokio(command, options)?;
    Ok((
        child,
        Tree {
            inner: crate::Tree {
                inner,
                drain_limit: crate::Limit::new(options.drain_limit),
            },
        },
    ))
}

/// [`crate::Tree`] for a tokio child. A child that tokio has already reaped
/// no longer reports its PID and is accepted as the leader without a check,
/// so passing the wrong reaped child goes undetected.
#[derive(Debug)]
pub struct Tree {
    inner: crate::Tree,
}

impl Tree {
    /// See [`crate::Tree::containment`].
    pub fn containment(&self) -> Containment {
        self.inner.containment()
    }

    /// See [`crate::Tree::cgroup_path`].
    pub fn cgroup_path(&self) -> Option<&Path> {
        self.inner.cgroup_path()
    }

    /// See [`crate::Tree::state`]. It does not wait.
    pub fn state(&mut self, child: &mut Child) -> io::Result<TreeState> {
        self.inner.state_of(child)
    }

    /// See [`crate::Tree::request_stop`].
    pub fn request_stop(&mut self) -> io::Result<()> {
        self.inner.request_stop()
    }

    /// See [`crate::Tree::kill`].
    pub fn kill(&mut self) -> io::Result<()> {
        self.inner.kill()
    }

    /// See [`crate::Tree::wait_timeout`].
    pub async fn wait_timeout(
        &mut self,
        child: &mut Child,
        limit: Duration,
    ) -> io::Result<Option<ExitStatus>> {
        self.inner.check_leader(child.id())?;
        let status = wait_child(child, &mut Deadline::after(limit)).await?;
        if status.is_some() {
            // Settle an emptied group while the leader's exit is fresh.
            self.inner.inner.state()?;
        }
        Ok(status)
    }

    /// See [`crate::Tree::wait_empty`].
    pub async fn wait_empty(
        &mut self,
        child: &mut Child,
        limit: Duration,
    ) -> io::Result<TreeState> {
        self.inner.check_leader(child.id())?;
        self.settle(child, Deadline::after(limit)).await
    }

    async fn settle(&mut self, child: &mut Child, mut deadline: Deadline) -> io::Result<TreeState> {
        if wait_child(child, &mut deadline).await?.is_none() {
            return Ok(TreeState::Running);
        }
        let mut poll = Poll::new();
        loop {
            let state = self.inner.inner.state()?;
            if state.is_settled() {
                return Ok(state);
            }
            match pause(&mut poll, deadline.get()) {
                Some(wait) => ::tokio::time::sleep(wait).await,
                None => return Ok(state),
            }
        }
    }

    /// See [`crate::Tree::stop`].
    pub async fn stop(&mut self, child: &mut Child, grace: Duration) -> io::Result<Stopped> {
        self.inner.check_leader(child.id())?;
        let mut stopped = Stopped {
            forced: false,
            status: None,
            observed: self.inner.inner.count(),
            killed: None,
        };
        // As in the std `stop`: a request that fails, on any OS, is skipped.
        let grace = if self.request_stop().is_ok() {
            grace
        } else {
            Duration::ZERO
        };
        if self.wait_empty(child, grace).await? == TreeState::Running {
            stopped.forced = true;
            stopped.killed = self.inner.inner.count();
            self.kill()?;
            let drain_limit = self.inner.drain_limit.get();
            if self.wait_empty(child, drain_limit).await? == TreeState::Running {
                return Err(drain_timeout());
            }
        }
        stopped.status = child.try_wait()?;
        Ok(stopped)
    }

    /// See [`crate::Tree::close`].
    pub async fn close(mut self, child: &mut Child) -> io::Result<()> {
        self.inner.check_leader(child.id())?;
        self.kill()?;
        let deadline = Deadline::after(self.inner.drain_limit.get());
        if self.settle(child, deadline).await? == TreeState::Running {
            return Err(drain_timeout());
        }
        self.inner.inner.finish();
        Ok(())
    }

    /// See [`crate::Tree::detach`].
    ///
    /// This is synchronous. On Linux with a cgroup, retries can block the
    /// calling thread up to the drain limit. Rollback after a failure takes
    /// additional time. Reaching the retry limit returns `TimedOut`.
    pub fn detach(self) -> Result<(), DetachError<Self>> {
        self.inner
            .detach()
            .map_err(|DetachError { tree, error }| DetachError {
                tree: Box::new(Self { inner: *tree }),
                error,
            })
    }
}

// Tokio closes the stdin in Child::wait. Keep ownership here so a timed out
// or dropped wait restores it to the caller's Child.
struct WaitingChild<'a> {
    child: &'a mut Child,
    stdin: Option<ChildStdin>,
}

impl Drop for WaitingChild<'_> {
    fn drop(&mut self) {
        self.child.stdin = self.stdin.take();
    }
}

async fn wait_child(child: &mut Child, deadline: &mut Deadline) -> io::Result<Option<ExitStatus>> {
    const RECHECK: Duration = Duration::from_millis(100);
    let deadline = deadline.get();
    let stdin = child.stdin.take();
    let waiting = WaitingChild { child, stdin };
    loop {
        if let Some(status) = waiting.child.try_wait()? {
            return Ok(Some(status));
        }
        // Tokio's clock may be paused, and some platforms rely on a child
        // exit notification. Recheck the child and the real deadline between
        // bounded waits.
        let wait = deadline.map_or(RECHECK, |at| {
            at.saturating_duration_since(std::time::Instant::now())
                .min(RECHECK)
        });
        if wait.is_zero() {
            return Ok(None);
        }
        if let Ok(status) = ::tokio::time::timeout(wait, waiting.child.wait()).await {
            return status.map(Some);
        }
    }
}
