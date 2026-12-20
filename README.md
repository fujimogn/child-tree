# child-tree

[![Crates.io](https://img.shields.io/crates/v/child-tree)](https://crates.io/crates/child-tree)
[![docs.rs](https://docs.rs/child-tree/badge.svg)](https://docs.rs/child-tree)
[![Latest release](https://img.shields.io/github/v/release/fujimogn/child-tree)](https://github.com/fujimogn/child-tree/releases/latest)

Start and stop a child process with its descendants on Windows, Linux and macOS.

Stopping a child can leave its helpers running and holding files, ports or pipes.
child-tree keeps those helpers together with the child so you can stop them as a tree.

<a id="stop-a-whole-process-tree-with-one-call"></a>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/fujimogn/child-tree/v0.2.1/docs/assets/flow-dark.svg">
  <img alt="Windows holds the child in a Job, delegated Linux uses a cgroup, and other Unix setups use a process group." src="https://raw.githubusercontent.com/fujimogn/child-tree/v0.2.1/docs/assets/flow-light.svg">
</picture>

On Windows, dropping the tree closes the Job. An explicit stop can terminate its members.

## A minimal example

Pass a program and its arguments on the command line. This example starts it,
asks the tree to stop, and gives it one second before forcing it to stop.

```rust
use std::{env, io, process::Command, time::Duration};

fn main() -> io::Result<()> {
    let mut args = env::args_os().skip(1);
    let program = args
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "pass a command to run"))?;
    let (mut child, mut tree) = child_tree::spawn(Command::new(program).args(args))?;
    tree.stop(&mut child, Duration::from_secs(1))?;
    println!("The tree stopped.");
    Ok(())
}
```

For example, on Linux or macOS:

```console
$ cargo run -- sleep 60
The tree stopped.
```

<a id="quick-start"></a>

## Quick start

```toml
[dependencies]
child-tree = "0.2"
```

Call `child_tree::spawn` where you would call `Command::spawn`. Keep the
returned `Child` for pipes and exit status, and the `Tree` to manage the descendants.
Enable the `tokio` feature to use `child_tree::tokio::spawn` with a Tokio command.

<a id="stop-in-steps-or-let-the-rest-run"></a>

## Common operations

| Call | What it does |
| --- | --- |
| `tree.stop(&mut child, grace)` | Asks the tree to stop if the backend supports it, then kills what remains after the grace period. |
| `tree.close(&mut child)` | Kills the tree and waits for it to settle. |
| `tree.detach()` | Releases the tree and leaves its members running. |
| `tree.wait_timeout(&mut child, limit)` | Waits for the child alone. A timeout leaves the tree running. |
| `drop(tree)` | Starts cleanup without waiting for it to finish. |

## What each OS guarantees

Check `tree.containment()` to see which backend and guarantees you have.

| | Windows | Linux with delegation | Linux or macOS with a process group |
| --- | --- | --- | --- |
| Mechanism | Job Object | cgroup v2 | New process group |
| Descendant leaves the process group | Still held | Usually held. A descendant can escape during spawn or leave a cgroup it can write to. | No longer held |
| Owner crashes | The Job stops its members. | Members may remain. Call `linux::sweep_stale_cgroups()` on restart. | Members may remain. |
| Polite stop | Opt-in Ctrl+Break for the child's console group. | SIGTERM to the cgroup members and the group. | SIGTERM to the group. |

The Unix backends also signal the process group. A group ID reused between
checks can refer to a different group.

### Linux setup

To hold descendants that leave the process group, start your program in a
delegated cgroup v2 scope, such as `systemd-run --user --scope -p Delegate=yes your-program`.
Check `tree.containment()` afterwards. Without delegation the default can fall
back to a process group.

<a id="configure-it-in-code-not-the-environment"></a>
<a id="the-spawn-race"></a>
<a id="spawn-stays-fast-on-a-busy-machine"></a>
<a id="what-it-costs"></a>
<a id="crates-in-this-repository"></a>
<a id="not-included"></a>

See the [reference](https://github.com/fujimogn/child-tree/blob/main/docs/reference.md)
for settings, backend limits, supporting crates and measurements.

## Contributing

[Open an issue](https://github.com/fujimogn/child-tree/issues) with your OS,
Rust version, the value from `tree.containment()`, and a small example.

## Security

Use the [private reporting instructions](https://github.com/fujimogn/child-tree/blob/main/SECURITY.md).

## License

Choose [MIT](https://github.com/fujimogn/child-tree/blob/main/LICENSE-MIT)
or [Apache-2.0](https://github.com/fujimogn/child-tree/blob/main/LICENSE-APACHE).
