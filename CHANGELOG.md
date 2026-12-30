# Changelog

All notable changes to child-tree, child-tree-windows and child-tree-macos are
documented here. The format is based on
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project
adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html). The
three crates are released together with the same version.

## [Unreleased]

## [0.2.7] - 2026-12-30

### Changed

- Stop Linux process-group zombie scans when a live member is found.
  Confirm an all-zombie group with two complete observations as before.

## [0.2.6] - 2026-12-27

### Fixed

- Include the MIT and Apache-2.0 license texts in both platform crate archives
  and verify them during packaging checks.

### Changed

- Refresh the Tokio, rustix and proc-macro2 lockfile versions. Run CI on the
  installed stable Rust toolchain and keep the Rust 1.88 compatibility check.
- Update the mono-watch code-size reporter to 0.3.1.

### Tests

- Verify that a grandchild can reply after its owner detaches and exits. Check
  that a silent grandchild reaches the test deadline.

## [0.2.5] - 2026-12-20

### Fixed

- On macOS, confirm that an owned process group has disappeared when a
  signal is refused just as its last member exits. This avoids a spurious
  `EPERM` from the std and Tokio shutdown APIs.

## [0.2.4] - 2026-12-20

### Fixed

- With the subreaper enabled, Linux keeps tracking recorded descendants when
  a restricted `/proc` hides their status. A later cleanup can still reap them
  (#30).

### Tests

- Windows regression tests distinguish thread enumeration from resume
  failures and verify that the failed child exits and is reaped (#32).

## [0.2.3] - 2026-12-20

### Fixed

- On Linux and macOS, check the wait deadline before each additional
  process-group scan. The first tree observation and any scan already in
  progress can still finish after the deadline.

## [0.2.2] - 2026-12-20

### Added

- CI covers 64-bit Windows GNU as well as MSVC (#22).
- [A runnable example](examples/tree_api.rs) uses the std and Tokio APIs.
  Linux CI reports the example's binary size and duplicate code with
  [mono-watch](https://github.com/fujimogn/mono-watch).

### Changed

- `child-tree-windows` accepts either the 0.101 or 0.61.2 Windows bindings.
  [Unify the lockfile](docs/reference.md#sharing-windows-sys-with-other-crates)
  when your Windows dependencies share 0.61.2.
- On Windows, `AdoptError::ThreadEnumeration` distinguishes a failure to
  list threads from a failure to resume the primary thread (#24).
- Linux indexes the candidate children of each parent when moving descendants
  into a cgroup. The std and Tokio APIs share the tree stop steps.

### Fixed

- Linux keeps tracking orphaned processes when a temporary error prevents
  it from reading their state. A later cleanup can still reap them.
- The [reference](docs/reference.md#linux-setup) explains when restricted
  `/proc` visibility leaves a stale cgroup in place (#21).

## [0.2.1] - 2026-12-20

### Added

- `Job::adopt_handle` adopts a suspended Windows child through a borrowed
  process handle and returns an owned duplicate. Existing Tokio callers can
  keep using `adopt_tokio_child` (#14).

### Changed

- Windows bindings now use windows-sys 0.101. The Rust minimum remains 1.88.
- std and Tokio waits wake on leader exit. The [Linux measurements](docs/measurements/linux-leader-wait.md)
  show the timing and syscall counts for a child that exits after 35 ms.
- docs.rs builds the Tokio APIs. The published package leaves repository
  documentation and workflow files out of the archive.

### Fixed

- Linux cgroup cleanup reaps orphaned children that became zombies before
  they appeared in an observation of `cgroup.procs`.
- Linux stale cgroup cleanup checks PID and time namespace ownership before
  stopping any remaining members. Groups created by older releases are
  removed only when empty.
- Linux detach retries a busy cgroup up to the drain limit and reports
  members it could not restore after a failed detach. Exhausting retries
  returns `TimedOut` in place of `ResourceBusy`. Tokio detach is synchronous
  and can block the calling runtime thread during retries and rollback.
- Tokio child waits use real deadlines even when the runtime clock is paused,
  and recheck for exit if the notification is missed.
- Reusing a Windows command after spawning a tree clears the flags that
  child-tree applied, so a later spawn does not start suspended.
- Linux waits keep groups running when a process has live threads or a
  member cannot be observed. A transient failed cgroup identity read is
  retried and never produces a cgroup name with a missing start time.
- cgroup stop attempts each signal and reports genuine failures. A successful
  cgroup kill still proceeds to the drain check if its group denies signaling.
- A successful Windows Ctrl+Break request uses one fewer Job query (#17).

### Tests

- Windows Ctrl+Break tests wait for a readiness signal from the grandchild (#18).

## [0.2.0] - 2026-12-19

The first release on crates.io. It breaks the 0.1 API; the
[0.2.0 release notes](docs/release/v0-2-0.md) show how to move code over.

### Added

- `Tree::request_stop` and `Tree::wait_empty`, the steps of `stop`, so a
  caller can ask, wait with its own limit and kill on its own terms (#1).
- `Tree::wait_timeout`, which waits with a limit for the child alone and
  leaves the rest of the tree untouched (#2).
- `Tree::detach`, which stops holding the tree and leaves the rest running,
  as dropping a std `Child` does, and `DetachError`, which hands the tree back
  when a Linux cgroup cannot be released, shaped like `io::IntoInnerError`
  (`into_inner`, `into_parts`, and a conversion into `io::Error`) (#3).
- `Hash` for `TreeState`, `Backend`, `Escapes`, `FallbackReason` and
  `Containment`.
- `Options::drain_limit`, the wait for a killed tree in `stop` and `close`,
  which was fixed at 5 seconds and stays 5 seconds by default (#4).
- `TreeState`, with `Running`, `Unreaped` and `Empty` (#5).
- `child_tree::tokio` with `spawn`, `spawn_with` and a `Tree` that has the
  std `Tree`'s methods under the same names (#6).
- `Options::windows_ctrl_break`, which makes `request_stop` send Ctrl+Break
  to the child's console process group on Windows, after checking that the
  child is still alive; off by default (#7).
- `stop` kills at once, without waiting for the grace period, when the
  polite request fails, on any OS (#7).
- child-tree-windows: `Job::set_kill_on_close`, `wait_exit` and
  `send_ctrl_break`; `adopt_tokio_child` returns a duplicate of the child's
  handle, and `AdoptError::Hold` reports a failure to duplicate it.
- child-tree-macos: `wait_exit`, a wait for a process to exit through a
  kqueue.
- On macOS and Windows, `close` and `wait_timeout` wake when the child exits
  instead of at the next backoff step: `close` of a running child is about
  half as long on macOS and a quarter shorter on Windows (#12, #13).
- CI on Linux x86_64 and arm64, macOS and Windows, with the cgroup scenarios
  in a delegated cgroup and a check of the MSRV (#9).
- A test that fails on any `unsafe` outside the listed places (#10).

### Changed

- `Tree::is_empty` is replaced by `Tree::state` (#5).
- `spawn_tokio`, `spawn_tokio_with`, `Tree::stop_async`, `Tree::close_async`
  and `Tree::is_empty_tokio` are replaced by `child_tree::tokio` (#6).
- On macOS `Stopped::observed` and `killed` are counted instead of `None`
  (#5).
- `Options` is no longer `#[non_exhaustive]`; its fields stay private.
- child-tree-windows and child-tree-macos take any compatible release of
  windows-sys 0.61 and libc 0.2 instead of one pinned release (#8).
- On Linux, small procfs and cgroupfs files are read with fewer system
  calls, and a cgroup's children are listed only when it has some: about a
  third fewer user-mode instructions for `close` and `stop` with a cgroup
  (#11).

### Removed

- child-tree-windows: `file_identity` and `FileIdentity`, which have nothing
  to do with process trees (#8).

### Fixed

- A process group left with only zombies, whose parent is not the owner, no
  longer keeps `close` and `stop` waiting until they time out (#5).
- On macOS, `stop` and `kill` no longer fail with `EPERM` when the group
  holds only zombies or exiting processes (#5).

## [0.1.1] - 2026-12-19

### Changed

- Renamed from proctree to child-tree; `sweep_stale_cgroups` also removes
  cgroups named by 0.1.0.
- On Linux with a cgroup, `spawn` looks for early forks only in the owner's
  and the tree's cgroups, so its cost no longer grows with the number of
  processes on the machine.

## [0.1.0] - 2026-12-19

First public version, published on GitHub as proctree.

[Unreleased]: https://github.com/fujimogn/child-tree/compare/v0.2.7...HEAD
[0.2.7]: https://github.com/fujimogn/child-tree/compare/v0.2.6...v0.2.7
[0.2.6]: https://github.com/fujimogn/child-tree/compare/v0.2.5...v0.2.6
[0.2.5]: https://github.com/fujimogn/child-tree/compare/v0.2.4...v0.2.5
[0.2.4]: https://github.com/fujimogn/child-tree/compare/v0.2.3...v0.2.4
[0.2.3]: https://github.com/fujimogn/child-tree/compare/v0.2.2...v0.2.3
[0.2.2]: https://github.com/fujimogn/child-tree/compare/v0.2.1...v0.2.2
[0.2.1]: https://github.com/fujimogn/child-tree/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/fujimogn/child-tree/compare/v0.1.1...v0.2.0
[0.1.1]: https://github.com/fujimogn/child-tree/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/fujimogn/child-tree/releases/tag/v0.1.0
