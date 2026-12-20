//! Cross-OS scenarios for `child-tree`.
//!
//! The test binary re-executes itself as fixture processes selected by
//! `CHILD_TREE_ROLE`. A descendant that inherits the reader's stdout keeps the
//! pipe open, so EOF on that pipe means every inheriting process is gone.

use std::{
    io::{self, BufRead, BufReader, Read},
    process::{Child, ChildStdout, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use child_tree::{Backend, Escapes, Options, Tree, TreeState};

const ROLE: &str = "CHILD_TREE_ROLE";
const LIMIT: Duration = Duration::from_secs(20);

fn fixture(role: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "fixture_role", "--nocapture", "--test-threads=1"])
        .env(ROLE, role)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    command
}

fn sleep_forever() -> ! {
    loop {
        thread::sleep(Duration::from_secs(3600));
    }
}

/// Fixture entry point; a no-op unless re-executed with `CHILD_TREE_ROLE`.
#[test]
fn fixture_role() {
    let Ok(role) = std::env::var(ROLE) else {
        return;
    };
    match role.as_str() {
        "sleeper" => sleep_forever(),
        "ready_sleeper" => {
            println!("grandchild-ready {}", std::process::id());
            sleep_forever()
        }
        // Without a console, stop a tree that asks for Ctrl+Break: the
        // request fails, so stop must kill at once instead of waiting.
        #[cfg(windows)]
        "detached_stopper" => {
            let options = Options::new().windows_ctrl_break(true);
            let (mut child, mut tree) =
                child_tree::spawn_with(&mut fixture("sleeper"), &options).unwrap();
            let request_failed = tree.request_stop().is_err();
            let started = Instant::now();
            let stopped = tree.stop(&mut child, Duration::from_secs(60)).unwrap();
            println!(
                "stopped request_failed={request_failed} forced={} ms={}",
                stopped.forced,
                started.elapsed().as_millis()
            );
            std::process::exit(0)
        }
        // Exit once stdin closes: the owner's polite stop request.
        "until_stdin_closes" => {
            let _ = io::stdin().read_to_end(&mut Vec::new());
            std::process::exit(0)
        }
        // Spawn a grandchild that inherits stdout, then report and sleep.
        "spawner" | "spawn_and_exit" | "escaper" | "ctrl_break_spawner" => {
            let sleeper = if role == "ctrl_break_spawner" {
                "ready_sleeper"
            } else {
                "sleeper"
            };
            let mut grandchild = fixture(sleeper);
            grandchild.stdout(Stdio::inherit());
            #[cfg(unix)]
            if role == "escaper" {
                use std::os::unix::process::CommandExt;
                grandchild.process_group(0);
            }
            #[expect(clippy::zombie_processes, reason = "the tree owns the grandchild")]
            let grandchild = grandchild.spawn().unwrap();
            println!("spawned {}", grandchild.id());
            if role == "spawn_and_exit" {
                std::process::exit(0);
            }
            sleep_forever()
        }
        // Hold a tree of a sleeper, then detach or drop it and exit. The
        // sleeper's stdout is not inherited, so the test's pipe closes.
        "detacher" | "dropper" => {
            let mut sleeper = fixture("sleeper");
            sleeper.stdout(Stdio::null());
            let (child, tree) = child_tree::spawn(&mut sleeper).unwrap();
            let pid = child.id();
            if role == "detacher" {
                tree.detach().unwrap();
                println!("detached {pid}");
            } else {
                drop(tree);
                println!("dropped {pid}");
            }
            std::process::exit(0)
        }
        other => panic!("unknown role {other}"),
    }
}

/// Read lines until one starting with `marker`, then hand the rest of the
/// pipe to a reader thread that reports EOF. Returns the marker line.
fn after_marker(stdout: ChildStdout, marker: &str) -> (String, mpsc::Receiver<()>) {
    let (found, seen) = mpsc::channel();
    let (sender, receiver) = mpsc::channel();
    let marker = marker.to_owned();
    thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        loop {
            line.clear();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            // libtest prints `test fixture_role ... ` without a newline first.
            if let Some(at) = line.find(&marker) {
                let _ = found.send(line[at..].trim_end().to_owned());
                break;
            }
        }
        let _ = reader.read_to_end(&mut Vec::new());
        let _ = sender.send(());
    });
    let line = seen
        .recv_timeout(LIMIT)
        .expect("fixture did not report its marker");
    (line, receiver)
}

fn wait_empty(tree: &mut Tree, child: &mut Child) {
    let until = Instant::now() + LIMIT;
    while tree.state(child).unwrap() == TreeState::Running {
        assert!(Instant::now() < until, "tree did not empty");
        thread::sleep(Duration::from_millis(5));
    }
}

/// Killing the tree reaches a grandchild, and the tree reports empty once
/// the leader is reaped through the caller's `Child`.
#[test]
fn kill_reaches_grandchild() {
    let (mut child, mut tree) = child_tree::spawn(&mut fixture("spawner")).unwrap();
    let (_, eof) = after_marker(child.stdout.take().unwrap(), "spawned");
    assert_eq!(tree.state(&mut child).unwrap(), TreeState::Running);
    tree.kill().unwrap();
    eof.recv_timeout(LIMIT)
        .expect("grandchild kept the pipe open");
    wait_empty(&mut tree, &mut child);
}

#[test]
fn ready_marker_identifies_the_running_grandchild() {
    let (mut child, tree) = child_tree::spawn(&mut fixture("ctrl_break_spawner")).unwrap();
    let (line, eof) = after_marker(child.stdout.take().unwrap(), "grandchild-ready ");
    let grandchild: u32 = line
        .trim_start_matches("grandchild-ready ")
        .parse()
        .unwrap();
    assert_ne!(grandchild, child.id());
    assert!(process_alive(grandchild));
    tree.close(&mut child).unwrap();
    eof.recv_timeout(LIMIT)
        .expect("grandchild kept the pipe open");
}

/// The leader exiting does not empty the tree while a grandchild lives.
#[test]
fn leader_exit_leaves_tree_nonempty_until_kill() {
    let (mut child, mut tree) = child_tree::spawn(&mut fixture("spawn_and_exit")).unwrap();
    let (_, eof) = after_marker(child.stdout.take().unwrap(), "spawned");
    child.wait().unwrap();
    assert_eq!(tree.state(&mut child).unwrap(), TreeState::Running);
    tree.kill().unwrap();
    eof.recv_timeout(LIMIT)
        .expect("grandchild kept the pipe open");
    wait_empty(&mut tree, &mut child);
}

/// A child that stops on the owner's request ends `stop` without force.
#[test]
fn stop_without_force_when_the_tree_exits() {
    let mut command = fixture("until_stdin_closes");
    command.stdin(Stdio::piped());
    let (mut child, mut tree) = child_tree::spawn(&mut command).unwrap();
    drop(child.stdin.take());
    let stopped = tree.stop(&mut child, LIMIT).unwrap();
    assert!(!stopped.forced);
    // On Unix the polite request is SIGTERM, which may end the child first.
    assert!(stopped.status.is_some());
    assert_eq!(tree.state(&mut child).unwrap(), TreeState::Empty);
}

/// A grace of `Duration::MAX` waits without a limit instead of panicking.
#[test]
fn stop_with_an_unbounded_grace_waits_for_the_tree() {
    let mut command = fixture("until_stdin_closes");
    command.stdin(Stdio::piped());
    let (mut child, mut tree) = child_tree::spawn(&mut command).unwrap();
    drop(child.stdin.take());
    let stopped = tree.stop(&mut child, Duration::MAX).unwrap();
    assert!(!stopped.forced);
    assert_eq!(tree.state(&mut child).unwrap(), TreeState::Empty);
}

/// The tokio entry also takes `Duration::MAX` as an unbounded grace.
#[cfg(feature = "tokio")]
#[tokio::test(flavor = "current_thread")]
async fn tokio_stop_with_an_unbounded_grace_waits_for_the_tree() {
    let mut command = tokio::process::Command::from(fixture("until_stdin_closes"));
    command.stdin(Stdio::piped());
    let (mut child, mut tree) = child_tree::tokio::spawn(&mut command).unwrap();
    drop(child.stdin.take());
    let stopped = tree.stop(&mut child, Duration::MAX).await.unwrap();
    assert!(!stopped.forced);
    assert_eq!(tree.state(&mut child).unwrap(), TreeState::Empty);
}

/// A tree that outlives the grace period is forced.
#[test]
fn stop_forces_after_grace() {
    #[cfg(unix)]
    let mut command = {
        // Ignore SIGTERM, so only the forced stop ends it.
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "trap '' TERM; echo ignoring; exec sleep 3600"]);
        command.stdout(Stdio::piped());
        command
    };
    #[cfg(windows)]
    let mut command = {
        let mut command = fixture("spawner");
        command.stdout(Stdio::piped());
        command
    };
    let (mut child, mut tree) = child_tree::spawn(&mut command).unwrap();
    // Wait until the fixture ignores SIGTERM (Unix) or holds a grandchild.
    #[cfg(unix)]
    let _ready = after_marker(child.stdout.take().unwrap(), "ignoring");
    #[cfg(windows)]
    let _ready = after_marker(child.stdout.take().unwrap(), "spawned");
    let started = Instant::now();
    let stopped = tree.stop(&mut child, Duration::from_millis(200)).unwrap();
    assert!(stopped.forced);
    assert!(started.elapsed() >= Duration::from_millis(200));
    assert_eq!(tree.state(&mut child).unwrap(), TreeState::Empty);
}

/// Passing the `Child` of another tree is rejected.
#[test]
fn another_trees_child_is_rejected() {
    let (mut first, mut first_tree) = child_tree::spawn(&mut fixture("sleeper")).unwrap();
    let (mut second, mut second_tree) = child_tree::spawn(&mut fixture("sleeper")).unwrap();
    let error = first_tree.state(&mut second).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    first_tree.kill().unwrap();
    second_tree.kill().unwrap();
    wait_empty(&mut first_tree, &mut first);
    wait_empty(&mut second_tree, &mut second);
}

/// Each OS reports the backend it uses and what that backend guarantees.
#[test]
fn containment_names_the_backend() {
    // Linux's cgroup backend is covered in `tests/linux.rs`.
    let options = Options::new().cgroup(child_tree::linux::CgroupPolicy::Off);
    let (mut child, mut tree) = child_tree::spawn_with(&mut fixture("sleeper"), &options).unwrap();
    let containment = tree.containment();
    #[cfg(windows)]
    {
        assert_eq!(containment.backend, Backend::JobObject);
        assert_eq!(containment.escapes, Escapes::All);
        assert!(containment.stops_on_owner_crash);
    }
    #[cfg(unix)]
    {
        assert_eq!(containment.backend, Backend::ProcessGroup);
        assert_eq!(containment.escapes, Escapes::NotStopped);
        assert!(!containment.stops_on_owner_crash);
    }
    tree.kill().unwrap();
    wait_empty(&mut tree, &mut child);
}

/// The process-group backend cannot stop a descendant that left the group:
/// the documented limit, fixed by a test.
#[cfg(unix)]
#[test]
fn process_group_does_not_stop_an_escaped_grandchild() {
    let options = Options::new().cgroup(child_tree::linux::CgroupPolicy::Off);
    let (mut child, mut tree) = child_tree::spawn_with(&mut fixture("escaper"), &options).unwrap();
    let (line, _eof) = after_marker(child.stdout.take().unwrap(), "spawned");
    let grandchild: i32 = line.trim_start_matches("spawned ").parse().unwrap();
    let pid = rustix::process::Pid::from_raw(grandchild).unwrap();
    // Kill the escapee even when an assertion fails, so that it does not
    // keep the test's output pipe open.
    struct Escapee(rustix::process::Pid);
    impl Drop for Escapee {
        fn drop(&mut self) {
            let _ = rustix::process::kill_process(self.0, rustix::process::Signal::KILL);
        }
    }
    let _escapee = Escapee(pid);
    tree.kill().unwrap();
    wait_empty(&mut tree, &mut child);
    assert!(
        rustix::process::test_kill_process(pid).is_ok(),
        "escapee was stopped"
    );
}

/// The tokio entries hold the same tree and wait without blocking.
#[cfg(feature = "tokio")]
#[tokio::test(flavor = "current_thread")]
async fn tokio_entries_stop_the_tree() {
    let mut command = tokio::process::Command::from(fixture("spawner"));
    let (mut child, mut tree) = child_tree::tokio::spawn(&mut command).unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut lines = tokio::io::BufReader::new(stdout);
    let mut line = String::new();
    while !line.contains("spawned") {
        line.clear();
        assert!(
            tokio::io::AsyncBufReadExt::read_line(&mut lines, &mut line)
                .await
                .unwrap()
                > 0
        );
    }
    assert_eq!(tree.state(&mut child).unwrap(), TreeState::Running);
    let stopped = tree
        .stop(&mut child, Duration::from_millis(200))
        .await
        .unwrap();
    assert!(stopped.status.is_some());
    // Members orphaned by the stop may still be zombies, waiting for init.
    assert_ne!(tree.state(&mut child).unwrap(), TreeState::Running);
    tree.close(&mut child).await.unwrap();
}

/// Extra Windows creation flags are added to child-tree's own flags, not
/// replaced; other OSes ignore them.
#[test]
fn extra_creation_flags_are_kept() {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let options = Options::new().windows_creation_flags(CREATE_NO_WINDOW);
    let (mut child, mut tree) = child_tree::spawn_with(&mut fixture("spawner"), &options).unwrap();
    let (_, eof) = after_marker(child.stdout.take().unwrap(), "spawned");
    tree.kill().unwrap();
    eof.recv_timeout(LIMIT)
        .expect("grandchild kept the pipe open");
    wait_empty(&mut tree, &mut child);
}

#[cfg(windows)]
#[test]
fn a_command_can_be_reused_without_suspending_the_next_child() {
    let mut command = fixture("until_stdin_closes");
    let (mut child, tree) = child_tree::spawn(&mut command).unwrap();
    tree.close(&mut child).unwrap();

    let mut child = command.spawn().unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= until {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("the reused Command started a suspended child");
        }
        thread::sleep(Duration::from_millis(10));
    };
    assert!(status.success());
}

/// A group left with only a zombie, whose parent is not in the tree, is
/// reported as `Unreaped`, and `close` ends instead of timing out.
#[cfg(unix)]
#[test]
fn a_group_of_zombies_is_unreaped_and_closes() {
    use std::os::unix::process::CommandExt;
    let options = Options::new().cgroup(child_tree::linux::CgroupPolicy::Off);
    let (mut child, mut tree) = child_tree::spawn_with(&mut fixture("sleeper"), &options).unwrap();
    // This test process spawns a member of the tree's group and does not
    // reap it until the end, so it stays a zombie whose parent is outside.
    let mut zombie = Command::new("/bin/sh")
        .args(["-c", "exit 0"])
        .process_group(i32::try_from(child.id()).unwrap())
        .spawn()
        .unwrap();
    wait_for_exit_without_reaping(zombie.id());
    tree.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(tree.state(&mut child).unwrap(), TreeState::Unreaped);
    let started = Instant::now();
    tree.close(&mut child).unwrap();
    assert!(started.elapsed() < Duration::from_secs(2));
    zombie.wait().unwrap();
}

/// Waits until `pid`, a child of this process, has exited, leaving it
/// unreaped.
#[cfg(unix)]
fn wait_for_exit_without_reaping(pid: u32) {
    use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};
    let pid = Pid::from_raw(i32::try_from(pid).unwrap()).unwrap();
    waitid(
        WaitId::Pid(pid),
        WaitIdOptions::EXITED | WaitIdOptions::NOWAIT,
    )
    .unwrap();
}

/// `stop` counts the leader and the grandchild on every OS.
#[test]
fn stop_counts_the_members() {
    let (mut child, mut tree) = child_tree::spawn(&mut fixture("spawner")).unwrap();
    let (_, eof) = after_marker(child.stdout.take().unwrap(), "spawned");
    let stopped = tree.stop(&mut child, Duration::ZERO).unwrap();
    assert!(stopped.observed.unwrap() >= 2, "{stopped:?}");
    eof.recv_timeout(LIMIT)
        .expect("grandchild kept the pipe open");
}

/// A child that ignores the polite request: on Unix it traps `SIGTERM`, on
/// Windows, where the request sends nothing, it sleeps with a grandchild.
/// Returns once it is ready.
fn ignoring_the_request() -> (Child, Tree, mpsc::Receiver<()>) {
    #[cfg(unix)]
    let (mut command, marker) = {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "trap '' TERM; echo ignoring; exec sleep 3600"]);
        command.stdout(Stdio::piped());
        (command, "ignoring")
    };
    #[cfg(windows)]
    let (mut command, marker) = (fixture("spawner"), "spawned");
    let (mut child, tree) = child_tree::spawn(&mut command).unwrap();
    let (_, eof) = after_marker(child.stdout.take().unwrap(), marker);
    (child, tree, eof)
}

/// `wait_empty` returns `Running` when its limit runs out and kills nothing.
#[test]
fn wait_empty_returns_at_the_limit_without_killing() {
    let (mut child, mut tree) = child_tree::spawn(&mut fixture("spawner")).unwrap();
    let (_, eof) = after_marker(child.stdout.take().unwrap(), "spawned");
    let started = Instant::now();
    let limit = Duration::from_millis(200);
    assert_eq!(
        tree.wait_empty(&mut child, limit).unwrap(),
        TreeState::Running
    );
    assert!(started.elapsed() >= limit);
    assert!(
        child.try_wait().unwrap().is_none(),
        "the leader was stopped"
    );
    assert!(
        eof.recv_timeout(Duration::from_millis(200)).is_err(),
        "the grandchild was stopped"
    );
    tree.close(&mut child).unwrap();
    eof.recv_timeout(LIMIT)
        .expect("grandchild kept the pipe open");
}

/// `request_stop` only asks: a child that ignores it keeps running until
/// `kill`, and `wait_empty` then sees the tree settle.
#[test]
fn request_stop_does_not_kill() {
    let (mut child, mut tree, eof) = ignoring_the_request();
    tree.request_stop().unwrap();
    assert_eq!(
        tree.wait_empty(&mut child, Duration::from_millis(300))
            .unwrap(),
        TreeState::Running
    );
    assert!(child.try_wait().unwrap().is_none(), "the request killed");
    tree.kill().unwrap();
    // Members orphaned by the kill may still be zombies, waiting for init.
    assert_ne!(
        tree.wait_empty(&mut child, LIMIT).unwrap(),
        TreeState::Running
    );
    eof.recv_timeout(LIMIT)
        .expect("a member kept the pipe open");
}

/// A tree of the child alone, killed, is `Empty`: this process reaps the
/// child, so no zombie is left for another parent.
#[test]
fn a_killed_child_alone_leaves_the_tree_empty() {
    let (mut child, mut tree) = child_tree::spawn(&mut fixture("sleeper")).unwrap();
    tree.kill().unwrap();
    assert_eq!(
        tree.wait_empty(&mut child, LIMIT).unwrap(),
        TreeState::Empty
    );
}

/// `wait_empty` returns as soon as the tree settles, well before its limit.
#[test]
fn wait_empty_returns_once_settled() {
    let (mut child, mut tree) = child_tree::spawn(&mut fixture("spawner")).unwrap();
    let (_, _eof) = after_marker(child.stdout.take().unwrap(), "spawned");
    tree.kill().unwrap();
    let started = Instant::now();
    // Members orphaned by the kill may still be zombies, waiting for init.
    assert_ne!(
        tree.wait_empty(&mut child, Duration::MAX).unwrap(),
        TreeState::Running
    );
    assert!(started.elapsed() < LIMIT);
}

/// `wait_timeout` waits for the leader alone: it returns the leader's
/// status while the grandchild keeps running.
#[test]
fn wait_timeout_returns_when_the_leader_exits() {
    let (mut child, mut tree) = child_tree::spawn(&mut fixture("spawn_and_exit")).unwrap();
    let (_, eof) = after_marker(child.stdout.take().unwrap(), "spawned");
    let status = tree.wait_timeout(&mut child, LIMIT).unwrap();
    assert!(status.is_some_and(|status| status.success()), "{status:?}");
    assert!(
        eof.recv_timeout(Duration::from_millis(200)).is_err(),
        "the grandchild was stopped"
    );
    assert_eq!(tree.state(&mut child).unwrap(), TreeState::Running);
    tree.close(&mut child).unwrap();
    eof.recv_timeout(LIMIT)
        .expect("grandchild kept the pipe open");
}

/// `wait_timeout` returns `None` when its limit runs out and kills nothing.
#[test]
fn wait_timeout_returns_none_at_the_limit() {
    let (mut child, mut tree) = child_tree::spawn(&mut fixture("sleeper")).unwrap();
    let limit = Duration::from_millis(200);
    let started = Instant::now();
    assert_eq!(tree.wait_timeout(&mut child, limit).unwrap(), None);
    assert!(started.elapsed() >= limit);
    assert!(started.elapsed() < LIMIT);
    assert_eq!(tree.state(&mut child).unwrap(), TreeState::Running);
    tree.close(&mut child).unwrap();
}

/// After `detach`, what is left keeps running even when the process that
/// held the tree exits: the fixture holds a tree, detaches it, and exits.
#[test]
fn detach_leaves_the_rest_running_after_the_owner_exits() {
    let (mut owner, mut owner_tree) = child_tree::spawn(&mut fixture("detacher")).unwrap();
    let (line, _eof) = after_marker(owner.stdout.take().unwrap(), "detached");
    let grandchild: u32 = line.trim_start_matches("detached ").parse().unwrap();
    assert!(owner.wait().unwrap().success());
    // A killed grandchild would be a zombie until init reaps it; give that a
    // moment, so that only a running grandchild counts as alive.
    thread::sleep(Duration::from_millis(500));
    // The grandchild left the owner's tree with its own: stop it by PID.
    let alive = process_alive(grandchild);
    kill_pid(grandchild);
    owner_tree.kill().unwrap();
    assert!(alive, "the detached tree was stopped when its owner exited");
}

/// Dropping a tree, unlike detaching it, kills what is left.
#[test]
fn dropping_without_detach_kills_the_rest() {
    let (mut owner, mut owner_tree) = child_tree::spawn(&mut fixture("dropper")).unwrap();
    let (line, _eof) = after_marker(owner.stdout.take().unwrap(), "dropped");
    let grandchild: u32 = line.trim_start_matches("dropped ").parse().unwrap();
    assert!(owner.wait().unwrap().success());
    let until = Instant::now() + LIMIT;
    while process_alive(grandchild) {
        assert!(Instant::now() < until, "the dropped tree kept running");
        thread::sleep(Duration::from_millis(10));
    }
    owner_tree.kill().unwrap();
}

/// `Tree` can move to and be shared with another thread.
#[test]
fn tree_is_send_and_sync() {
    fn check<T: Send + Sync>() {}
    check::<Tree>();
    check::<child_tree::DetachError>();
    #[cfg(feature = "tokio")]
    check::<child_tree::tokio::Tree>();
}

#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    let pid = rustix::process::Pid::from_raw(i32::try_from(pid).unwrap()).unwrap();
    // A zombie still answers; the grandchild's parent has exited, so init
    // reaps it at once.
    rustix::process::test_kill_process(pid).is_ok()
}

#[cfg(unix)]
fn kill_pid(pid: u32) {
    let pid = rustix::process::Pid::from_raw(i32::try_from(pid).unwrap()).unwrap();
    let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
}

/// With `windows_ctrl_break`, `request_stop` sends Ctrl+Break to the
/// child's group, which ends a child without a handler; without it the
/// request does nothing. A test process without a console cannot send it.
#[cfg(windows)]
#[test]
fn ctrl_break_is_sent_only_when_chosen() {
    let (mut child, mut tree) = child_tree::spawn(&mut fixture("sleeper")).unwrap();
    tree.request_stop().unwrap();
    assert_eq!(
        tree.wait_empty(&mut child, Duration::from_millis(300))
            .unwrap(),
        TreeState::Running
    );
    tree.close(&mut child).unwrap();

    // The grandchild reports from its own test body once it has started
    // with the console inherited from the spawner.
    let options = Options::new().windows_ctrl_break(true);
    let (mut child, mut tree) =
        child_tree::spawn_with(&mut fixture("ctrl_break_spawner"), &options).unwrap();
    let (_, eof) = after_marker(child.stdout.take().unwrap(), "grandchild-ready ");
    if let Err(error) = tree.request_stop() {
        // ERROR_INVALID_HANDLE: this process has no console to send on.
        assert_eq!(error.raw_os_error(), Some(6), "{error}");
        eprintln!("skipped: no console ({error})");
        tree.close(&mut child).unwrap();
        return;
    }
    assert_eq!(
        tree.wait_empty(&mut child, LIMIT).unwrap(),
        TreeState::Empty,
        "Ctrl+Break did not stop the tree"
    );
    eof.recv_timeout(LIMIT)
        .expect("the grandchild kept the pipe open");
    // STATUS_CONTROL_C_EXIT, the exit of a process without a handler.
    assert_eq!(child.wait().unwrap().code(), Some(0xC000_013A_u32 as i32));
}

/// Once the child has exited, `request_stop` sends no Ctrl+Break: the
/// group's ID is the child's PID. The grandchild, left in the group, would
/// receive it and exit.
#[cfg(windows)]
#[test]
fn ctrl_break_is_not_sent_after_the_child_exits() {
    let options = Options::new().windows_ctrl_break(true);
    let (mut child, mut tree) =
        child_tree::spawn_with(&mut fixture("ctrl_break_spawner"), &options).unwrap();
    let (line, _eof) = after_marker(child.stdout.take().unwrap(), "grandchild-ready ");
    let grandchild: u32 = line
        .trim_start_matches("grandchild-ready ")
        .parse()
        .unwrap();
    kill_pid(child.id());
    child.wait().unwrap();
    if let Err(error) = tree.request_stop() {
        assert_eq!(error.raw_os_error(), Some(6), "{error}");
    }
    drop(child);
    let _ = tree.request_stop();
    thread::sleep(Duration::from_millis(500));
    assert!(
        process_alive(grandchild),
        "Ctrl+Break reached the group after the child exited"
    );
    tree.kill().unwrap();
}

/// Without a console, `stop` skips the Ctrl+Break it cannot send and kills
/// at once instead of waiting for the grace period.
#[cfg(windows)]
#[test]
fn stop_kills_at_once_when_ctrl_break_cannot_be_sent() {
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    let mut stopper = fixture("detached_stopper");
    stopper.creation_flags(DETACHED_PROCESS);
    let output = stopper.output().unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    let line = text
        .lines()
        .find_map(|line| line.find("stopped ").map(|at| &line[at..]))
        .unwrap_or_else(|| panic!("no report: {text}"));
    assert!(line.contains("request_failed=true"), "{line}");
    assert!(line.contains("forced=true"), "{line}");
    let ms: u64 = line.rsplit("ms=").next().unwrap().trim().parse().unwrap();
    assert!(ms < 10_000, "{line}");
}

#[cfg(windows)]
fn process_alive(pid: u32) -> bool {
    let output = Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout).contains(&format!("\"{pid}\""))
}

#[cfg(windows)]
fn kill_pid(pid: u32) {
    let _ = Command::new("taskkill")
        .args(["/F", "/PID", &pid.to_string()])
        .output();
}

/// The tokio `wait_timeout` waits for the leader alone, and `detach` leaves
/// the rest running; `wait_empty` returns at its limit without killing.
#[cfg(feature = "tokio")]
#[tokio::test(flavor = "current_thread")]
async fn tokio_tree_has_the_same_steps() {
    let mut command = tokio::process::Command::from(fixture("spawn_and_exit"));
    let (mut child, mut tree) = child_tree::tokio::spawn(&mut command).unwrap();
    let mut stdout = tokio::io::BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    while !line.contains("spawned") {
        line.clear();
        assert!(
            tokio::io::AsyncBufReadExt::read_line(&mut stdout, &mut line)
                .await
                .unwrap()
                > 0
        );
    }
    let status = tree.wait_timeout(&mut child, LIMIT).await.unwrap();
    assert!(status.is_some_and(|status| status.success()));
    assert_eq!(
        tree.wait_empty(&mut child, Duration::from_millis(100))
            .await
            .unwrap(),
        TreeState::Running
    );
    tree.request_stop().unwrap();
    tree.kill().unwrap();
    // The killed member's parent is outside the tree, so it may still be a
    // zombie when the tree settles.
    assert_ne!(
        tree.wait_empty(&mut child, LIMIT).await.unwrap(),
        TreeState::Running
    );
    let (mut sleeper, sleeper_tree) =
        child_tree::tokio::spawn(&mut tokio::process::Command::from(fixture("sleeper"))).unwrap();
    sleeper_tree.detach().unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(200), sleeper.wait())
            .await
            .is_err(),
        "the detached sleeper was stopped"
    );
    sleeper.kill().await.unwrap();
}

/// The tokio `wait_timeout` returns `None` at its limit and kills nothing.
#[cfg(feature = "tokio")]
#[tokio::test(flavor = "current_thread")]
async fn tokio_wait_timeout_returns_none_at_the_limit() {
    let mut command = tokio::process::Command::from(fixture("sleeper"));
    let (mut child, mut tree) = child_tree::tokio::spawn(&mut command).unwrap();
    let limit = Duration::from_millis(200);
    let started = Instant::now();
    assert_eq!(tree.wait_timeout(&mut child, limit).await.unwrap(), None);
    assert!(started.elapsed() >= limit);
    assert_eq!(tree.state(&mut child).unwrap(), TreeState::Running);
    tree.close(&mut child).await.unwrap();
}

#[cfg(feature = "tokio")]
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn tokio_wait_timeout_respects_the_real_deadline_with_time_paused() {
    let mut command = tokio::process::Command::from(fixture("sleeper"));
    let (mut child, mut tree) = child_tree::tokio::spawn(&mut command).unwrap();
    let limit = Duration::from_millis(30);
    let started = Instant::now();
    assert_eq!(tree.wait_timeout(&mut child, limit).await.unwrap(), None);
    assert!(started.elapsed() >= limit);
    tree.close(&mut child).await.unwrap();
}

/// The tokio `wait_timeout`, like the std one, leaves the child's stdin
/// open: the child that exits once stdin closes is still running after it.
#[cfg(feature = "tokio")]
#[tokio::test(flavor = "current_thread")]
async fn tokio_wait_timeout_leaves_stdin_open() {
    let mut command = tokio::process::Command::from(fixture("until_stdin_closes"));
    command.stdin(Stdio::piped());
    let (mut child, mut tree) = child_tree::tokio::spawn(&mut command).unwrap();
    assert_eq!(
        tree.wait_timeout(&mut child, Duration::from_millis(300))
            .await
            .unwrap(),
        None
    );
    assert!(child.stdin.is_some(), "stdin was taken");
    drop(child.stdin.take());
    let status = tree.wait_timeout(&mut child, LIMIT).await.unwrap();
    assert!(status.is_some_and(|status| status.success()));
    tree.close(&mut child).await.unwrap();
}

#[cfg(feature = "tokio")]
#[tokio::test(flavor = "current_thread")]
async fn cancelling_a_tokio_wait_restores_stdin() {
    let mut command = tokio::process::Command::from(fixture("until_stdin_closes"));
    command.stdin(Stdio::piped());
    let (mut child, mut tree) = child_tree::tokio::spawn(&mut command).unwrap();
    let result = tokio::time::timeout(
        Duration::from_millis(50),
        tree.wait_empty(&mut child, Duration::MAX),
    )
    .await;
    assert!(result.is_err(), "the child should still be reading stdin");
    drop(
        child
            .stdin
            .take()
            .expect("stdin was not restored on cancellation"),
    );
    assert!(
        tree.wait_timeout(&mut child, LIMIT)
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    tree.close(&mut child).await.unwrap();
}
