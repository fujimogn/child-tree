# child-tree reference

Start with the [README](https://github.com/fujimogn/child-tree/blob/HEAD/README.md)
for an example and the minimum Rust version.

## What each OS guarantees

The backend is chosen at run time and reported by `Tree::containment()`, so
code that needs a guarantee can check it instead of assuming it.

| | Windows | Linux, delegated cgroup | Linux / macOS, process group |
| --- | --- | --- | --- |
| Backend | Job Object (kill on close) | cgroup v2 of its own | process group led by the child |
| Descendant that calls `setsid` / `setpgid` | stopped | stopped, except one that left the group and either lost its parent before the move or moved itself out of the tree's cgroups ([spawn race](#the-spawn-race)) | **not** stopped |
| Owner process crashes | descendants stop | descendants remain until `linux::sweep_stale_cgroups` | descendants remain |
| Polite stop (`request_stop`, first step of `stop`) | none by default: ask the child first (close stdin, send a message); Ctrl+Break to the child's console group with `Options::windows_ctrl_break(true)` | `SIGTERM` to every member and to the group | `SIGTERM` to the group |
| After `detach` | the processes stay in the Job, which no longer kills them on close | the members move back to your cgroup and the tree's cgroup is removed; if that fails, `detach` returns the tree, and the members already moved are put back as far as the kernel allows | nothing is sent |
| `TreeState::Unreaped` (only zombies remain in the process group) | never: a Job does not count exited processes | possible after the cgroup has no live members, if the process group still has zombies | yes |
| `Stopped::observed` and `killed` | counted | counted (cgroup members) | counted |
| `Containment::escapes` | `All` | `AllExceptSpawnRace` | `NotStopped` |

On every OS the child is put in a **new process group**, so a terminal's
Ctrl+C reaches only your program, which then stops the tree. The child itself
does not receive the console's Ctrl+C. With a cgroup, `kill` also signals the
process group, so a member that could not be moved into the cgroup is still
stopped.

### Process groups and reused PIDs

Both Unix backends signal the process group. The cgroup backend also signals
the cgroup. child-tree stops signalling a group once it has seen it empty or
holding only zombies (`TreeState::Unreaped`). If every member exits and the
group ID is reused between checks, a later signal may reach a different group.

### Windows and an enclosing Job

If the parent already belongs to a Job, as in some SSH or CI sessions,
child-tree creates a nested Job when the enclosing Job allows it.
`spawn` returns an error if the enclosing Job refuses assignment, for example
when it has UI restrictions.

### Sharing windows-sys with other crates

If your Windows lockfile has both `windows-sys` 0.101.0 and 0.61.2 (for
example, when using Tokio), you can use the older release for child-tree
too. If every dependency allows it, this command unifies the two entries:

```sh
cargo update -p windows-sys@0.101.0 --precise 0.61.2
```

## Linux setup

The cgroup backend needs a cgroup v2 subtree delegated to your process. Under
systemd that is a unit or scope with `Delegate=yes`, for example:

```sh
systemd-run --user --scope -p Delegate=yes your-program
```

`CgroupPolicy::Auto` (the default) uses a cgroup when your cgroup or an
ancestor carries the `user.delegate` mark and falls back to the process group
otherwise; `Containment::fallback` says why. `CgroupPolicy::Delegated(path)`
declares a delegation that has no mark and fails instead of falling back when
the path is wrong. `CgroupPolicy::Off` always uses the process group.

Call `linux::sweep_stale_cgroups()` at startup to remove cgroups left by an
owner that crashed. With cgroups created by 0.2.1 or later, the sweep can
stop remaining members when the owner has exited and its PID and time
namespaces match the caller's. Older cgroups are removed only when they
are empty. If `/proc` visibility restrictions such as `hidepid=2` prevent
the sweep from establishing an owner's identity in the caller's namespaces,
the sweep leaves that cgroup alone.

`linux::enable_subreaper()` (Linux 5.4+) makes orphaned members of
a tree your children so the tree can reap them; it is process-wide and
permanent.
With a cgroup and restricted `/proc` visibility (for example, `hidepid=2`),
`close` can return `TimedOut` if a tracked descendant becomes hidden after
it is recorded and later becomes a zombie adopted by the subreaper.

## The spawn race

A process can only be moved into a cgroup after it exists. child-tree moves the
child, then moves the members of its process group and their descendants that
were started before the move finished. A descendant that both left the group
and lost its parent in that window, typically within the first milliseconds,
stays outside. child-tree looks for early forks only in your own cgroup and the
tree's, not in every process on the machine, so one that moves itself to
another cgroup in that window stays outside too. On Windows the child starts
suspended and has no such window.

Outside that window, the cgroup holds every member, but a member may move
itself out of the tree's cgroups later, into any cgroup it is allowed to write
to. If it also left the process group, `kill` does not reach it. If it stayed
in the group, `kill` reaches it, but with the subreaper on its zombie is not
reaped by the tree, because child-tree looks for members only in your cgroup
and the tree's; then the group does not empty and `close` times out.
`Escapes::AllExceptSpawnRace` covers both cases.

child-tree reads your own cgroup when it first spawns a tree. If your process
is moved to another cgroup afterwards, start a new process instead of
spawning more trees from the moved one.

## Configure it in code, not the environment

Everything a caller can change is passed in code. This is the full list.

| Setting | Where | Default | OS | Effect |
| --- | --- | --- | --- | --- |
| `Options::windows_creation_flags(flags)` | `spawn_with`, `tokio::spawn_with` | none | Windows (ignored elsewhere) | Creation flags added to child-tree's own (suspended start, new process group). Flags set on the `Command` itself are replaced. |
| `Options::windows_ctrl_break(true)` | same | off | Windows (ignored elsewhere) | `request_stop`, and so `stop`, sends Ctrl+Break to the child's console process group. It reaches only processes on your console that have finished starting, and fails if your process has no console, as in a service. Started with `CREATE_NO_WINDOW`, `DETACHED_PROCESS` or `CREATE_NEW_CONSOLE`, the child does not receive it. |
| `Options::cgroup(linux::CgroupPolicy::Auto)` | same | yes | Linux (ignored elsewhere) | Use a cgroup when your cgroup or an ancestor is marked delegated, else the process group. |
| `linux::CgroupPolicy::Off` | same | | Linux | Always use the process group. |
| `linux::CgroupPolicy::Delegated(path)` | same | | Linux | Use a cgroup below your own cgroup; `path` is the delegated cgroup (your own or an ancestor) that carries no mark. A wrong path makes `spawn` fail instead of falling back. |
| `Options::drain_limit(limit)` | same | 5 s | all | How long `stop` and `close` wait for a killed tree to settle, and how long Linux cgroup `detach` retries a busy group. `Duration::MAX` waits without a limit. |
| `grace` of `Tree::stop` | each call | none | all | How long to wait after the polite request before killing. A value too long to add to the clock, such as `Duration::MAX`, waits without a limit. |
| `limit` of `Tree::wait_empty`, `Tree::wait_timeout` | each call | none | all | How long to wait; nothing is killed when it runs out. `Duration::MAX` waits without a limit. |
| feature `tokio` | `Cargo.toml` | off | all | Adds the `child_tree::tokio` module: `spawn`, `spawn_with` and a `Tree` with the same methods for `tokio::process`. |
| `linux::enable_subreaper()` | once per process | off | Linux 5.4+ | Orphaned members become your children so the tree can reap them. Process-wide and permanent. |
| `linux::sweep_stale_cgroups()` | at startup | not run | Linux | Removes cgroups left by an owner that crashed. |

Tokio's `Tree::detach` is synchronous. On Linux with a cgroup, it can block
the calling runtime thread while retrying and while rolling back a failed
detach. Reaching the retry limit returns `TimedOut`.

How to choose the cgroup policy: keep `Auto` unless you need a guarantee.
Use `Delegated(path)` when your program must not run unheld by a cgroup, and
`Off` when you want the same behaviour as macOS. See [Linux setup](#linux-setup).

Stopping: `request_stop` sends the polite request and returns. `kill` kills
every process at once and returns without waiting. `wait_empty` waits up to a
limit for the tree to settle and reports a `TreeState`. Once the leader has
exited, the first observation runs to completion even at a zero limit. An
observation already in progress may finish after the deadline. On Linux and
macOS, later process-group scans for zombies check the deadline before
starting, including the second scan that confirms a group holds only zombies.
`wait_timeout` waits up to a limit for the child alone. Neither kills anything
when its limit runs out. `stop` is `request_stop`, `wait_empty` up to `grace`, then `kill` and
`wait_empty` up to the drain limit. It reports what happened in `Stopped`.
`close` kills and waits for the tree to settle, then releases it. `detach`
releases the tree and leaves what is left running, as dropping a std `Child`
does. Dropping a `Tree` kills it without waiting. `Tree` is `Send` and `Sync`.

What you got: `Tree::containment()` reports the `backend` in use, which
`escapes` are still stopped, whether descendants stop when the owner crashes,
and on Linux the `fallback` reason when the process group is used instead of a
cgroup. Check it at run time rather than assuming the setting took effect.

child-tree reads no environment variables and no configuration files. The
caller passes every value, so the behaviour is visible at the call site and a
library deep in a program cannot be reconfigured by its environment. If your
program keeps settings in a file or the environment, read them there and pass
them in.

Fixed values, which cannot be changed:

- Polling while waiting starts at 50 µs and doubles up to 10 ms.
- Tokio rechecks the child's exit status at least every 100 ms while waiting.
- While only live members are left in a process group, the check for a group
  of zombies, which on Linux reads every process, runs on the 1st, 2nd, 4th
  and 8th look at the tree and then on every 16th.
- After moving the child into a cgroup, stray group members are moved in up
  to 8 rounds.
- Tree cgroups are named `child-tree-<pid>-<start>-<n>-<pidns>-<timens>`.

## Stop in steps, or let the rest run

Use `request_stop` to ask the tree to stop, and `wait_empty` to wait for it
with your own time limit. If it is still running, `kill` requests immediate
termination. `wait_timeout` waits for the child alone. If the child succeeded,
you can `detach` its remaining descendants or `close` the tree.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/fujimogn/child-tree/HEAD/docs/assets/steps-dark.svg">
  <img alt="Deciding when to stop, detach or close a process tree." src="https://raw.githubusercontent.com/fujimogn/child-tree/HEAD/docs/assets/steps-light.svg">
</picture>

## What it costs

This table describes the 0.2.0 release. It does not measure the current
wait implementation. See the [leader-exit measurements](https://github.com/fujimogn/child-tree/blob/HEAD/docs/measurements/linux-leader-wait.md)
for 0.2.1 results.

Wall time with [`examples/latency.rs`](https://github.com/fujimogn/child-tree/blob/HEAD/examples/latency.rs) on 0.2.0: a
release build, 200 spawns of `true` per run, p50 (p90), two runs each; where
the runs differ, both are shown.

| | `spawn` | `close` | std `spawn` | std `kill` + `wait` |
| --- | ---: | ---: | ---: | ---: |
| Linux, process group | 99 µs (121–126) | 77–78 µs (92–96) | 105–106 µs (130–134) | 78 µs (97–105) |
| Linux, cgroup | 218 µs (252–256) | 150–153 µs (181–184) | 105–106 µs (130–134) | 78 µs (97–105) |
| macOS, process group | 445–458 µs (526–537) | 45–47 µs (87–92) | 443–482 µs (538–595) | 38–43 µs (54–62) |
| Windows, Job | 4.3–5.0 ms (5.0–6.0) | 0.47–0.56 ms (0.57–0.75) | 4.4–5.4 ms (5.2–6.7) | 0.47–0.61 ms (0.56–0.76) |

- On Windows, `spawn` costs about what std's does. Up to 0.1.0 it took a
  snapshot of every thread in the system to resume the suspended child, about
  16 times std's; 0.1.1 walks only the child's threads, and the p50 of
  `spawn` fell from 21.6 ms to 1.64 ms, measured phase by phase in
[the Windows spawn measurements](https://github.com/fujimogn/child-tree/blob/HEAD/docs/measurements/windows-spawn.md).
- On Linux with a cgroup, `spawn` looks for early forks only among the
  processes in your cgroup and the tree's. Subreaper cleanup can still scan
  all of `/proc`. Up to 0.1.0 the early-fork scan read all of
  `/proc`, which took 24 ms at 4,530 processes. With 4,555 processes, one
  spawn and close in 0.1.1 ran 99.6% fewer instructions than in 0.1.0
  (instruction counts with `perf stat`, not the wall times above):

  <picture>

    <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/fujimogn/child-tree/HEAD/docs/assets/release/v0-1-1-spawn-4555-dark.svg">

    <img alt="Instructions for 200 spawns and closes with 4,555 processes: 27,659,138,594 in 0.1.0, 110,529,917 in 0.1.1" src="https://raw.githubusercontent.com/fujimogn/child-tree/HEAD/docs/assets/release/v0-1-1-spawn-4555-light.svg">

  </picture>

  The record is in
[the Linux cgroup spawn measurements](https://github.com/fujimogn/child-tree/blob/HEAD/docs/measurements/linux-cgroup-spawn.md).
- `close` includes waiting for the child to exit. On macOS and Windows it
  wakes when the child exits, as with a pidfd on Linux; the
[0.2.0 release notes](https://github.com/fujimogn/child-tree/blob/HEAD/docs/release/v0-2-0.md#performance) compare it with
  0.1.1.

Conditions for the table: Linux 7.3 x86_64 VM with 32 vCPU, Apple M5 Pro on
macOS 27.3, and a Windows 11 x86_64 VM run at below-normal priority, one run
at a time; Rust 1.100.1; ordinary load, so the numbers are indicative, and
Windows varies most between runs.

## Crates in this repository

| Crate | Use |
| --- | --- |
| `child-tree` | the cross-platform tree; start here |
| [`child-tree-windows`](https://github.com/fujimogn/child-tree/blob/HEAD/crates/child-tree-windows) | the Windows Job Object underneath, for callers that need the Job itself |
| [`child-tree-macos`](https://github.com/fujimogn/child-tree/blob/HEAD/crates/child-tree-macos) | read-only macOS process observations (group members, start time, zombie state, a wait for exit); `child-tree` uses it on macOS to count members, to tell a group of zombies and to wake when the child exits |

`child-tree` itself has no `unsafe` code. The two OS crates keep `unsafe` in a
few small functions around system calls and the handle conversions they need.
child-tree-windows also declares `NtGetNextThread`. [`tests/unsafe_scope.rs`](https://github.com/fujimogn/child-tree/blob/HEAD/tests/unsafe_scope.rs)
reads the sources and fails on any other `unsafe`.

## Not included

Some features differ too much between the OSes to offer under one name, or
belong to the program rather than a library:

- **Resource usage.** A Job counts the whole tree, Unix `wait4` counts the
  child and the children it reaped, and a cgroup counts its members.
- **Signal handlers.** Installing one is a process-wide choice; call `stop`
  from your own handler, for example `tokio::signal::ctrl_c`.
- **The terminal's foreground.** The child leads a new process group, so on
  Unix it is not in the terminal's foreground; an interactive child that
  reads the terminal stops with `SIGTTIN`.
- **Entering the cgroup before `exec`.** std offers no safe way; the
  [spawn race](#the-spawn-race) is reported instead.
