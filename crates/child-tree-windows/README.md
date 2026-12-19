# child-tree-windows

A safe wrapper over a Windows Job Object that holds a child process and its
descendants. It is the Windows backend of
[child-tree](https://github.com/fujimogn/child-tree) and can be used on its
own.

- `Job::new_kill_on_close` creates a job that terminates every process in it
  when its handle closes, including when the owner dies.
- Spawn the child with `SPAWN_FLAGS` (suspended), then `Job::adopt` puts it in
  the job and resumes it, so no descendant can start outside the job.
- `Job::terminate`, `Job::counts` and `Job::contains` stop and inspect the
  job; with the `tokio` feature, `adopt_tokio_child` and
  `contains_tokio_child` take a `tokio::process::Child`.
- `file_identity` reads an open file's volume serial number, file index and
  link count, which the standard library does not expose on Windows yet.

The crate builds to nothing on other OSes. `unsafe` is limited to the system
calls behind these functions.

Rust 1.88 or later. Licensed under either of MIT or Apache-2.0, at your option.
