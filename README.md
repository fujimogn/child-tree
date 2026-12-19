# proctree

Own a child process and everything it starts, with one API on Windows, Linux
and macOS.

Killing a child process does not kill its children. A shell, a build tool or
an engine that starts helpers leaves them running when you stop it, and they
keep files, ports and pipes open. proctree starts the child as the root of a
tree, holds every descendant with the strongest mechanism the OS offers, and
stops the whole tree when you ask, when you close it, or when the tree is
dropped.

![On Windows the child starts suspended, joins a Job and then runs. On Linux with a delegated cgroup it moves into its own cgroup and early forks are moved after it. Elsewhere it leads a new process group. Stopping closes the Job, kills the cgroup or signals the group](docs/assets/flow-light.svg#gh-light-mode-only)
![On Windows the child starts suspended, joins a Job and then runs. On Linux with a delegated cgroup it moves into its own cgroup and early forks are moved after it. Elsewhere it leads a new process group. Stopping closes the Job, kills the cgroup or signals the group](docs/assets/flow-dark.svg#gh-dark-mode-only)

## Example

```rust
use std::{process::Command, time::Duration};

let mut command = Command::new("sh");
command.args(["-c", "sleep 60 & sleep 60"]);
let (mut child, mut tree) = proctree::spawn(&mut command)?;

// `child` is the usual std::process::Child: pipes, try_wait and wait work.
// Ask the tree to stop (SIGTERM on Unix), wait up to 2 s, then kill the rest.
let stopped = tree.stop(&mut child, Duration::from_secs(2))?;
println!("forced: {}, status: {:?}", stopped.forced, stopped.status);
# Ok::<(), std::io::Error>(())
```

With the `tokio` feature, `spawn_tokio`, `stop_async` and `close_async` do the
same for `tokio::process` without blocking the runtime.

## What each OS guarantees

The backend is chosen at run time and reported by `Tree::containment()`, so
code that needs a guarantee can check it instead of assuming it.

| | Windows | Linux, delegated cgroup | Linux / macOS, process group |
| --- | --- | --- | --- |
| Backend | Job Object (kill on close) | cgroup v2 of its own | process group led by the child |
| Descendant that calls `setsid` / `setpgid` | stopped | stopped, except one that left the group **and** lost its parent before the move ([spawn race](#the-spawn-race)) | **not** stopped |
| Owner process crashes | descendants stop | descendants remain until `linux::sweep_stale_cgroups` | descendants remain |
| Polite stop in `stop` | none: ask the child first (close stdin, send a message) | `SIGTERM` to every member and to the group | `SIGTERM` to the group |
| `Containment::escapes` | `All` | `AllExceptSpawnRace` | `NotStopped` |

On every OS the child is put in a **new process group**, so a terminal's
Ctrl+C reaches only your program, which then stops the tree. The child itself
does not receive the console's Ctrl+C. With a cgroup, `kill` also signals the
process group, so a member that could not be moved into the cgroup is still
stopped.

- **Process groups and reused PIDs.** Both Unix backends signal the process
  group (the cgroup backend does so in addition to the cgroup). proctree
  stops signalling a group once it has seen it empty, but if every member
  exits and the group ID is reused between two checks, a signal could reach
  unrelated processes. Not signalling another program's processes is outside
  the guarantee of either Unix backend.
- **Windows and an enclosing Job.** proctree's Job nests inside a Job the
  parent is already in (as under SSH or a CI runner). If that Job forbids
  nested Jobs, `spawn` fails with the reason instead of running the child
  unheld.

### Linux setup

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
owner that crashed. `linux::enable_subreaper()` (Linux 5.4+) makes orphaned
members of a tree your children so the tree can reap them; it is process-wide
and permanent.

### The spawn race

A process can only be moved into a cgroup after it exists. proctree moves the
child, then moves the members of its process group and their descendants that
were started before the move finished. A descendant that both left the group
and lost its parent in that window, typically within the first milliseconds,
stays outside. On Windows the child starts suspended and has no such window.

## Cost

Release build, 200 spawns of a trivial program; p50 (p90).

| | `spawn` | `close` | std `spawn` | std `kill` + `wait` |
| --- | ---: | ---: | ---: | ---: |
| Linux, process group | 146 µs (183) | 133 µs (147) | 137 µs (171) | 105 µs (132) |
| Linux, cgroup | 2.6 ms (3.8) | 71 µs (103) | 147 µs (179) | 112 µs (144) |
| macOS, process group | 1.56 ms (1.83) | 83 µs (89) | 1.54 ms (1.70) | 25 µs (30) |
| Windows, Job | 23 ms (26) | 1.1 ms (1.2) | 1.4 ms (1.8) | 0.44 ms (0.58) |

- On Linux with a cgroup, most of `spawn` is one scan of `/proc` to find early
  forks, so it grows with the number of processes on the machine:

  | Processes on the machine | Scan p50 (p90) |
  | ---: | ---: |
  | 516 | 1.6 ms (2.0) |
  | 1,520 | 5.5 ms (7.3) |
  | 4,530 | 24 ms (33) |

  The move itself takes about 40 µs. In 400 measured spawns, one round of
  moving settled the tree in all but one, which needed two.
- On Windows, `spawn` is about 16 times slower than std's. The likely cause is
  the system-wide thread snapshot used to resume the suspended child; this has
  not been measured phase by phase yet.

Conditions: Linux 7.3 x86_64 VM, Apple M5 Pro on macOS, and a Windows x86_64
PC; Rust 1.100.1; machines under ordinary load, no A/A run, so the numbers are
indicative. The program is [`examples/latency.rs`](examples/latency.rs).

## Use

proctree is not on crates.io. Depend on the repository:

```toml
[dependencies]
proctree = { git = "https://github.com/fujimogn/proctree", tag = "v0.1.0" }
# optional: features = ["tokio"]
```

Rust 1.88 or later.

## Crates

| Crate | Use |
| --- | --- |
| `proctree` | the cross-platform tree; start here |
| `proctree-windows` | the Windows Job Object underneath, for callers that need the Job itself |
| `proctree-macos` | read-only macOS process observations (group members, start time, zombie state); a separate building block that `proctree` itself does not use |

`proctree` itself has no `unsafe` code. The two OS crates keep `unsafe` in a
few small functions, each a single block around one system call.

## License

Licensed under either of MIT or Apache-2.0, at your option.
