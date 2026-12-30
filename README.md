# child-tree

[![crates.io](https://img.shields.io/crates/v/child-tree)](https://crates.io/crates/child-tree)
[![docs.rs](https://docs.rs/child-tree/badge.svg)](https://docs.rs/child-tree)
[![Windows, Linux and macOS](https://img.shields.io/badge/platform-Windows%20%7C%20Linux%20%7C%20macOS-blue)](#what-each-os-guarantees)
[![License](https://img.shields.io/crates/l/child-tree)](#license)

**Stop a command and the processes it started.**

You stop a dev server, a build or a test run, and a helper keeps going.
The port is still taken. The file is still locked. Killing a process can leave
its children running.

child-tree starts a command and keeps its processes together so you can stop
them with one call. Use the `Command` you already have, from std or Tokio.

<a id="stop-a-whole-process-tree-with-one-call"></a>
<a id="a-minimal-example"></a>

## Stop a dev server

Run this in a project with an npm `dev` script. Press Enter when you are
done with the server. The server runs in a background process group on Unix,
so give it null stdin to keep terminal reads from suspending it.

```rust,no_run
use std::{io, process::{Command, Stdio}, time::Duration};

fn main() -> io::Result<()> {
    let npm = if cfg!(windows) { "npm.cmd" } else { "npm" };
    let (mut child, mut tree) =
        child_tree::spawn(Command::new(npm).args(["run", "dev"]).stdin(Stdio::null()))?;

    println!("Press Enter to stop the dev server.");
    io::stdin().read_line(&mut String::new())?;
    tree.stop(&mut child, Duration::from_secs(2))?;
    println!("Server stopped.");
    Ok(())
}
```

The returned `Child` still gives you pipes and an exit status. If your function
returns early, the `Tree` starts stopping the remaining processes when it is dropped.
In this example, pressing Enter prints `Server stopped.` and frees the port.

<a id="quick-start"></a>

## Quick start

```sh
cargo add child-tree@0.2                  # std
cargo add child-tree@0.2 --features tokio  # with tokio::process
```

Rust 1.88 or later.

Use `child_tree::spawn` for std commands, or `child_tree::tokio::spawn` for Tokio.
Keep both values it returns.

## How it works

On Windows, child-tree uses a Job Object. On Linux it uses a cgroup when
delegation is available. Otherwise, Linux and macOS use a process group.
See which backend was chosen with `tree.containment()`.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/fujimogn/child-tree/HEAD/docs/assets/flow-dark.svg">
  <img alt="Windows uses a Job, delegated Linux uses a cgroup, and other Unix setups use a process group." src="https://raw.githubusercontent.com/fujimogn/child-tree/HEAD/docs/assets/flow-light.svg">
</picture>

<a id="stop-in-steps-or-let-the-rest-run"></a>
<a id="common-operations"></a>

## Stop it, let it go, or just wait

An installer may finish and leave a service running on purpose. Choose what
happens to the remaining processes.

| Call | What happens |
| --- | --- |
| `tree.stop(&mut child, grace)` | Makes a polite request where supported, waits up to `grace`, then kills what is left. |
| `tree.close(&mut child)` | Kills the tree and waits for it to settle, up to the drain limit. |
| `tree.wait_empty(&mut child, limit)` | Waits for the leader to be reaped and the tree to settle. On timeout, returns `TreeState::Running` and leaves the tree running. |
| `tree.wait_timeout(&mut child, limit)` | Waits for the child alone. A timeout leaves the tree running. |
| `tree.detach()` | On success, releases the tree and leaves the remaining processes running. |
| `drop(tree)` | Starts stopping the tree without waiting. |

On Linux and macOS, the first tree observation after the leader exits can run
past the wait deadline. A process scan already in progress can also finish
after the deadline.

## What each OS guarantees

Check `tree.containment()` to see which backend and guarantees you have.

| | Windows (x86-64 MSVC or GNU) | Linux with delegation | Linux or macOS with a process group |
| --- | --- | --- | --- |
| Mechanism | Job Object | cgroup v2 | New process group |
| A descendant leaves the group | Still held | Usually held. A descendant can escape during spawn or leave a cgroup it can write to. | No longer held |
| Your program crashes | The Job stops its members. | Members may remain. Call `linux::sweep_stale_cgroups()` on restart. | Members may remain. |
| Polite stop | Opt-in Ctrl+Break for the child's console group. | SIGTERM to members and the group. | SIGTERM to the group. |

On Linux, checking whether a process group is all zombies stops on the
first live member. Before reporting `Unreaped`, two complete observations
must agree that only zombies remain.

The Unix backends signal the process group. A group ID reused between checks
can refer to a different group.

### Linux setup

To get a delegated cgroup v2 scope, start your program with
`systemd-run --user --scope -p Delegate=yes your-program`. Check
`tree.containment()` afterwards. Without delegation the default can fall
back to a process group.

<a id="configure-it-in-code-not-the-environment"></a>
<a id="the-spawn-race"></a>
<a id="spawn-stays-fast-on-a-busy-machine"></a>
<a id="what-it-costs"></a>
<a id="crates-in-this-repository"></a>
<a id="not-included"></a>

The [reference](https://github.com/fujimogn/child-tree/blob/HEAD/docs/reference.md)
has the settings, backend limits, supporting crates and measurements.

## Contributing

[Open an issue](https://github.com/fujimogn/child-tree/issues) with your OS,
Rust version, the value from `tree.containment()`, and a small example.

## Security

Use the [private reporting instructions](https://github.com/fujimogn/child-tree/blob/HEAD/SECURITY.md).

## License

Choose [MIT](https://github.com/fujimogn/child-tree/blob/HEAD/LICENSE-MIT)
or [Apache-2.0](https://github.com/fujimogn/child-tree/blob/HEAD/LICENSE-APACHE).
