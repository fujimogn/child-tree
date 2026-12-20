# child-tree-windows

[![Crates.io](https://img.shields.io/crates/v/child-tree-windows)](https://crates.io/crates/child-tree-windows)
[![docs.rs](https://docs.rs/child-tree-windows/badge.svg)](https://docs.rs/child-tree-windows)

Start with [child-tree](https://crates.io/crates/child-tree) to manage a
process tree. Use this Windows crate when you need the Job Object itself.

Create a Job with `Job::new_kill_on_close`. Start the child with `SPAWN_FLAGS`
and pass it to `Job::adopt`. This puts the child in the Job before it resumes.
Its members stop when the last handle to the Job closes. This includes an
owner crash when no other process holds a handle to the Job.

| API | When to use it |
| --- | --- |
| `Job::adopt_handle` | Adopt through a borrowed process handle and keep an owned duplicate. |
| `Job::adopt_tokio_child` | Adopt a Tokio child with the `tokio` feature enabled. |
| `Job::counts`, `Job::contains` | Inspect the Job. |
| `Job::terminate` | Stop all members immediately. |
| `Job::set_kill_on_close(false)` | Let the members keep running when the Job closes. |

See the [API reference](https://docs.rs/child-tree-windows) for handle and
startup requirements. The crate provides its API on Windows.

Licensed under MIT or Apache-2.0, at your option.
