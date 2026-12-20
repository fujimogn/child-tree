# child-tree-macos

[![Crates.io](https://img.shields.io/crates/v/child-tree-macos)](https://crates.io/crates/child-tree-macos)
[![docs.rs](https://docs.rs/child-tree-macos/badge.svg)](https://docs.rs/child-tree-macos)

Inspect macOS processes without changing them. This is the process
observation backend used by [child-tree](https://crates.io/crates/child-tree).

| Function | What it reports |
| --- | --- |
| `group_members` | Process IDs in a group. |
| `pid_info` | The process group, start time and exit state of a PID. Use the start time to tell when a PID has been reused. |
| `read_sigchld` | Whether this process must reap its children itself. |
| `wait_exit` | Whether a process exits within a time limit. The caller can still reap the child. |

See the [API reference](https://docs.rs/child-tree-macos) for output buffer
requirements and errors. The crate provides its API on macOS.

Licensed under MIT or Apache-2.0, at your option.
