# child-tree-macos

[![crates.io](https://img.shields.io/crates/v/child-tree-macos)](https://crates.io/crates/child-tree-macos)
[![docs.rs](https://docs.rs/child-tree-macos/badge.svg)](https://docs.rs/child-tree-macos)

Read-only macOS process observations behind safe functions, each one system
call. It ships with [child-tree](https://github.com/fujimogn/child-tree) but
does not depend on it. child-tree uses it on macOS to count the members of a
tree and to tell a group left with only zombies.

- `group_members` lists the members of a process group.
- `pid_info` reads one process's group, start time and zombie state; the start
  time tells a reused PID apart.
- `read_sigchld` reports how this process handles `SIGCHLD`.
- `wait_exit` waits with a limit for a process to exit, without reaping it,
  through a kqueue.

```rust
use std::{process::Command, time::Duration};

let child = Command::new("worker").spawn()?;
let pid = child.id() as i32;
let info = child_tree_macos::pid_info(pid)?; // group, start time, zombie
let exited = child_tree_macos::wait_exit(pid, Duration::from_secs(5))?;
```

The crate builds to nothing on other OSes. `unsafe` is limited to the system
calls behind these functions.

Rust 1.88 or later. Licensed under either of MIT or Apache-2.0, at your option.
