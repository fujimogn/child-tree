# child-tree-windows

[![crates.io](https://img.shields.io/crates/v/child-tree-windows)](https://crates.io/crates/child-tree-windows)
[![docs.rs](https://docs.rs/child-tree-windows/badge.svg)](https://docs.rs/child-tree-windows)

A safe wrapper over a Windows Job Object that holds a child process and its
descendants. It is the Windows backend of
[child-tree](https://github.com/fujimogn/child-tree) and can be used on its
own.

- `Job::new_kill_on_close` creates a job that terminates every process in it
  when its handle closes, including when the owner dies.
- Spawn the child with `SPAWN_FLAGS` (suspended), then `Job::adopt` puts it in
  the job and resumes it, so no descendant can start outside the job.
- `Job::adopt_handle` accepts a borrowed process handle and returns a
  duplicate that keeps the process ID from being reused.
- `Job::set_kill_on_close(false)` lets the processes outlive the job's
  handle, so that dropping the job leaves them running.
- `Job::terminate`, `Job::counts` and `Job::contains` stop and inspect the
  job; with the `tokio` feature, `adopt_tokio_child` and
  `contains_tokio_child` take a `tokio::process::Child`.
- `wait_exit` waits with a limit for a process to exit, without reaping it.
- `send_ctrl_break` sends Ctrl+Break to a console process group.

```rust
use std::{os::windows::process::CommandExt, process::Command};
use child_tree_windows::{Job, SPAWN_FLAGS};

let job = Job::new_kill_on_close()?;
let mut child = Command::new("worker").creation_flags(SPAWN_FLAGS).spawn()?;
job.adopt(&child)?; // in the job, then resumed
job.terminate(1)?; // the child and every descendant
child.wait()?;
```

The crate builds to nothing on other OSes. `unsafe` is limited to the system
calls behind these functions.

Rust 1.88 or later. Licensed under either of MIT or Apache-2.0, at your option.
