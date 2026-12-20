//! Linux scenarios: pidfd on zombies, the cgroup v2 backend, stale cleanup,
//! and member counts.
//!
//! The cgroup scenarios need a delegated cgroup. Run them inside one, for
//! example `systemd-run --user --scope -p Delegate=yes cargo test ...`, and
//! set `CHILD_TREE_TEST_CGROUP=1` and pass `--include-ignored`. Without them
//! the cgroup-only scenarios are reported as ignored and the others expect
//! the process-group fallback.

#![cfg(target_os = "linux")]

use std::{
    io::{BufRead, BufReader, Read},
    os::fd::AsFd,
    path::PathBuf,
    process::{Child, ChildStdout, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use child_tree::{Backend, Escapes, FallbackReason, Options, Tree, TreeState, linux};
use rustix::process::{Pid, PidfdFlags, WaitId, WaitIdOptions, pidfd_open, waitid};

const ROLE: &str = "CHILD_TREE_ROLE";
const LIMIT: Duration = Duration::from_secs(20);

/// Held by the tests that call `sweep_stale_cgroups`, so that one test's
/// sweep does not remove the stale cgroup another test is setting up.
static SWEEP: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn sweep_lock() -> std::sync::MutexGuard<'static, ()> {
    SWEEP
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn expect_cgroup() -> bool {
    std::env::var_os("CHILD_TREE_TEST_CGROUP").is_some()
}

/// The cgroup-only scenarios are `#[ignore]`d so that a run without a
/// delegated cgroup reports them as ignored; run them with
/// `--include-ignored` inside one.
fn require_cgroup() {
    assert!(
        expect_cgroup(),
        "set CHILD_TREE_TEST_CGROUP=1 and run inside a delegated cgroup"
    );
}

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
        // A grandchild that leaves the process group, then sleeps.
        "escaper" => {
            use std::os::unix::process::CommandExt;
            let mut grandchild = fixture("sleeper");
            grandchild.stdout(Stdio::inherit()).process_group(0);
            #[expect(clippy::zombie_processes, reason = "the tree owns the grandchild")]
            let grandchild = grandchild.spawn().unwrap();
            println!("spawned {}", grandchild.id());
            sleep_forever()
        }
        other => panic!("unknown role {other}"),
    }
}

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
            if let Some(at) = line.find(&marker) {
                let _ = found.send(line[at..].trim_end().to_owned());
                break;
            }
        }
        let _ = reader.read_to_end(&mut Vec::new());
        let _ = sender.send(());
    });
    let line = seen.recv_timeout(LIMIT).expect("no marker");
    (line, receiver)
}

fn wait_empty(tree: &mut Tree, child: &mut Child) {
    let until = Instant::now() + LIMIT;
    while tree.state(child).unwrap() == TreeState::Running {
        assert!(Instant::now() < until, "tree did not empty");
        thread::sleep(Duration::from_millis(5));
    }
}

fn state(pid: u32) -> Option<char> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat.rsplit_once(") ")?.1.chars().next()
}

/// Kills an escaped grandchild when the test ends, even by a panic, so a
/// failing test leaves no process holding the test's output pipe.
struct Escapee(std::os::fd::OwnedFd);

impl Escapee {
    fn new(pid: i32) -> Self {
        let pid = rustix::process::Pid::from_raw(pid).unwrap();
        Self(rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty()).unwrap())
    }
}

impl Drop for Escapee {
    fn drop(&mut self) {
        let _ = rustix::process::pidfd_send_signal(&self.0, rustix::process::Signal::KILL);
    }
}

/// The reaping design opens a pidfd on a zombie and reaps it through that
/// pidfd. Fix both kernel behaviours the design relies on.
#[test]
fn pidfd_opens_and_reaps_a_zombie() {
    let child = Command::new("/bin/true").spawn().unwrap();
    let pid = child.id();
    let until = Instant::now() + LIMIT;
    while state(pid) != Some('Z') {
        assert!(Instant::now() < until, "child did not become a zombie");
        thread::sleep(Duration::from_millis(1));
    }
    let raw = Pid::from_raw(i32::try_from(pid).unwrap()).unwrap();
    let pidfd = pidfd_open(raw, PidfdFlags::empty()).unwrap();
    let status = waitid(WaitId::PidFd(pidfd.as_fd()), WaitIdOptions::EXITED)
        .unwrap()
        .expect("the zombie was reaped through its pidfd");
    assert!(status.exited());
    assert_eq!(state(pid), None);
    // std's Child is never waited on again; the zombie is gone.
    std::mem::forget(child);
}

/// The backend follows the environment: cgroup when delegated, otherwise the
/// process group with the reason.
#[test]
fn auto_policy_follows_delegation() {
    let (mut child, mut tree) = child_tree::spawn(&mut fixture("sleeper")).unwrap();
    let containment = tree.containment();
    if expect_cgroup() {
        assert_eq!(containment.backend, Backend::Cgroup);
        assert_eq!(containment.escapes, Escapes::AllExceptSpawnRace);
        assert_eq!(containment.fallback, None);
    } else {
        assert_eq!(containment.backend, Backend::ProcessGroup);
        assert!(containment.fallback.is_some());
    }
    tree.kill().unwrap();
    wait_empty(&mut tree, &mut child);
}

/// Disabling cgroups selects the process group with `Disabled`.
#[test]
fn cgroup_can_be_disabled() {
    let options = Options::new().cgroup(linux::CgroupPolicy::Off);
    let (mut child, mut tree) = child_tree::spawn_with(&mut fixture("sleeper"), &options).unwrap();
    let containment = tree.containment();
    assert_eq!(containment.backend, Backend::ProcessGroup);
    assert_eq!(containment.fallback, Some(FallbackReason::Disabled));
    tree.kill().unwrap();
    wait_empty(&mut tree, &mut child);
}

/// A declared delegation that is not an ancestor of the caller's cgroup is
/// refused, not silently ignored.
#[test]
fn delegated_path_outside_own_cgroup_is_refused() {
    let options = Options::new().cgroup(linux::CgroupPolicy::Delegated(PathBuf::from(
        "/sys/fs/cgroup/child-tree-not-an-ancestor",
    )));
    let error = child_tree::spawn_with(&mut fixture("sleeper"), &options).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
}

/// The cgroup backend stops a grandchild that left the process group, and
/// `close` removes the cgroup.
#[test]
#[ignore = "needs a delegated cgroup: CHILD_TREE_TEST_CGROUP=1 cargo test -- --include-ignored"]
fn cgroup_stops_an_escaped_grandchild() {
    require_cgroup();
    let (mut child, mut tree) = child_tree::spawn(&mut fixture("escaper")).unwrap();
    let path = tree.cgroup_path().unwrap().to_owned();
    let (line, eof) = after_marker(child.stdout.take().unwrap(), "spawned");
    let grandchild: u32 = line.trim_start_matches("spawned ").parse().unwrap();
    let _escapee = Escapee::new(i32::try_from(grandchild).unwrap());
    tree.kill().unwrap();
    eof.recv_timeout(LIMIT)
        .expect("escaped grandchild kept the pipe open");
    assert_ne!(state(grandchild), Some('S'));
    tree.close(&mut child).unwrap();
    assert!(!path.exists(), "close left the cgroup behind");
}

/// The polite stop reaches a grandchild that left the process group: SIGTERM
/// goes to every member of the cgroup through a pidfd.
#[test]
#[ignore = "needs a delegated cgroup: CHILD_TREE_TEST_CGROUP=1 cargo test -- --include-ignored"]
fn cgroup_stop_reaches_an_escaped_grandchild_politely() {
    require_cgroup();
    let (mut child, mut tree) = child_tree::spawn(&mut fixture("escaper")).unwrap();
    let (line, eof) = after_marker(child.stdout.take().unwrap(), "spawned");
    let _escapee = Escapee::new(line.trim_start_matches("spawned ").parse().unwrap());
    let stopped = tree.stop(&mut child, LIMIT).unwrap();
    assert!(!stopped.forced);
    eof.recv_timeout(LIMIT)
        .expect("escaped grandchild kept the pipe open");
}

/// A tree dropped without `close` leaves its cgroup on the pending list;
/// the next spawn removes it.
#[test]
#[ignore = "needs a delegated cgroup: CHILD_TREE_TEST_CGROUP=1 cargo test -- --include-ignored"]
fn dropped_cgroup_is_removed_by_the_next_spawn() {
    require_cgroup();
    let (mut child, tree) = child_tree::spawn(&mut fixture("sleeper")).unwrap();
    let path = tree.cgroup_path().unwrap().to_owned();
    drop(tree);
    child.wait().unwrap();
    let until = Instant::now() + LIMIT;
    while path.exists() {
        assert!(Instant::now() < until, "pending cgroup was never removed");
        let (mut other, other_tree) = child_tree::spawn(&mut fixture("sleeper")).unwrap();
        other_tree.close(&mut other).unwrap();
        thread::sleep(Duration::from_millis(10));
    }
}

/// A cgroup left by a dead owner is killed and removed by the sweep.
#[test]
#[ignore = "needs a delegated cgroup: CHILD_TREE_TEST_CGROUP=1 cargo test -- --include-ignored"]
fn sweep_removes_a_dead_owners_cgroup() {
    require_cgroup();
    let _sweep = sweep_lock();
    let (mut child, tree) = child_tree::spawn(&mut fixture("sleeper")).unwrap();
    let parent = tree.cgroup_path().unwrap().parent().unwrap().to_owned();
    let mut owner = fixture("sleeper").spawn().unwrap();
    let owner_id = owner.id();
    let owner_stat = std::fs::read_to_string(format!("/proc/{owner_id}/stat")).unwrap();
    let start = owner_stat
        .rsplit_once(") ")
        .unwrap()
        .1
        .split_whitespace()
        .nth(19)
        .unwrap();
    owner.kill().unwrap();
    owner.wait().unwrap();
    let leaf = tree
        .cgroup_path()
        .unwrap()
        .file_name()
        .unwrap()
        .to_str()
        .unwrap();
    let namespace_suffix = leaf.split('-').skip(5).collect::<Vec<_>>().join("-");
    let stale = parent.join(format!(
        "child-tree-{owner_id}-{start}-0-{namespace_suffix}"
    ));
    std::fs::create_dir(&stale).unwrap();
    let mut victim = fixture("sleeper").spawn().unwrap();
    std::fs::write(stale.join("cgroup.procs"), victim.id().to_string()).unwrap();
    assert!(linux::sweep_stale_cgroups().unwrap() >= 1);
    victim.wait().unwrap();
    let until = Instant::now() + LIMIT;
    while stale.exists() {
        assert!(Instant::now() < until, "sweep left the cgroup");
        linux::sweep_stale_cgroups().unwrap();
        thread::sleep(Duration::from_millis(10));
    }
    tree.close(&mut child).unwrap();
}

#[test]
#[ignore = "needs a delegated cgroup: CHILD_TREE_TEST_CGROUP=1 cargo test -- --include-ignored"]
fn sweep_does_not_kill_members_of_legacy_or_foreign_cgroups() {
    require_cgroup();
    let _sweep = sweep_lock();
    let (mut child, tree) = child_tree::spawn(&mut fixture("sleeper")).unwrap();
    let parent = tree.cgroup_path().unwrap().parent().unwrap();
    for leaf in ["child-tree-1-0-234", "child-tree-1-0-234-0-0"] {
        let path = parent.join(leaf);
        std::fs::create_dir(&path).unwrap();
        let mut member = fixture("sleeper").spawn().unwrap();
        std::fs::write(path.join("cgroup.procs"), member.id().to_string()).unwrap();
        let sweep = linux::sweep_stale_cgroups();
        let status = member.try_wait().unwrap();
        if status.is_none() {
            member.kill().unwrap();
            member.wait().unwrap();
        }
        std::fs::remove_dir(&path).unwrap();
        sweep.unwrap();
        assert!(status.is_none(), "{leaf}: sweep terminated a member");
    }
    tree.close(&mut child).unwrap();
}

/// Linux counts the members of a stopped tree.
#[test]
fn stop_counts_members() {
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", "trap '' TERM; sleep 3600 & echo ready; wait"])
        .stdout(Stdio::piped());
    let (mut child, mut tree) = child_tree::spawn(&mut command).unwrap();
    let _ready = after_marker(child.stdout.take().unwrap(), "ready");
    let stopped = tree.stop(&mut child, Duration::from_millis(200)).unwrap();
    assert_eq!(stopped.observed, Some(2));
    assert!(stopped.killed.is_some());
}

/// This process's cgroup directory.
fn own_cgroup() -> PathBuf {
    let text = std::fs::read_to_string("/proc/self/cgroup").unwrap();
    let name = text
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .unwrap();
    PathBuf::from("/sys/fs/cgroup").join(name.trim_start_matches('/'))
}

/// A group member that is not in the tree's cgroup, as when moving it failed
/// or ran out of rounds, is still stopped through the process group, and the
/// tree is not reported empty while it lives.
#[test]
#[ignore = "needs a delegated cgroup: CHILD_TREE_TEST_CGROUP=1 cargo test -- --include-ignored"]
fn cgroup_tree_stops_a_member_left_outside_the_cgroup() {
    require_cgroup();
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", "sleep 600 & echo stray $!; wait"])
        .stdout(Stdio::piped());
    let (mut child, mut tree) = child_tree::spawn(&mut command).unwrap();
    let (line, _eof) = after_marker(child.stdout.take().unwrap(), "stray");
    let stray: i32 = line.trim_start_matches("stray ").parse().unwrap();
    let _escapee = Escapee::new(stray);
    // Put the member back where it came from, outside the tree's cgroup.
    std::fs::write(own_cgroup().join("cgroup.procs"), stray.to_string()).unwrap();
    tree.kill().unwrap();
    wait_empty(&mut tree, &mut child);
    assert_ne!(
        state(u32::try_from(stray).unwrap()),
        Some('S'),
        "the member outside the cgroup survived"
    );
    tree.close(&mut child).unwrap();
}

/// A spawn that fails leaves no cgroup behind.
#[test]
#[ignore = "needs a delegated cgroup: CHILD_TREE_TEST_CGROUP=1 cargo test -- --include-ignored"]
fn failed_spawn_removes_its_cgroup() {
    require_cgroup();
    let _sweep = sweep_lock();
    // Other tests in this process create and remove their own cgroups at the
    // same time, so wait for every cgroup that appeared to go away: theirs
    // are removed when they close or on the pending retry, a leaked one never
    // is.
    let prefix = format!("child-tree-{}-", std::process::id());
    let ours = || -> std::collections::BTreeSet<std::ffi::OsString> {
        std::fs::read_dir(own_cgroup())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().starts_with(&prefix))
            .collect()
    };
    let before = ours();
    let error = child_tree::spawn(&mut Command::new("/nonexistent/child-tree-test")).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    let until = Instant::now() + LIMIT;
    loop {
        let left: Vec<_> = ours().difference(&before).cloned().collect();
        if left.is_empty() {
            break;
        }
        assert!(Instant::now() < until, "the failed spawn left {left:?}");
        // Retries the removal of cgroups that other tests dropped.
        linux::sweep_stale_cgroups().unwrap();
        thread::sleep(Duration::from_millis(10));
    }
}

/// A child that forks at once leaves the early fork in this process's cgroup
/// while the move is in flight; child-tree finds it there and moves it after
/// the child, even when it left the process group.
#[test]
#[ignore = "needs a delegated cgroup: CHILD_TREE_TEST_CGROUP=1 cargo test -- --include-ignored"]
fn cgroup_moves_an_early_fork_that_left_the_group() {
    require_cgroup();
    // One spawn escapes the move only some of the time without the
    // re-adoption, so several spawns make a missing one show.
    for _ in 0..5 {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "setsid sleep 600 & echo early $!; exec sleep 600"])
            .stdout(Stdio::piped());
        let (mut child, mut tree) = child_tree::spawn(&mut command).unwrap();
        let path = tree.cgroup_path().unwrap().to_owned();
        let (line, _eof) = after_marker(child.stdout.take().unwrap(), "early");
        let early: i32 = line.trim_start_matches("early ").parse().unwrap();
        let _escapee = Escapee::new(early);
        let procs = std::fs::read_to_string(path.join("cgroup.procs")).unwrap();
        let held = procs.lines().any(|line| line == early.to_string());
        tree.kill().unwrap();
        tree.close(&mut child).unwrap();
        assert!(
            held,
            "the early fork {early} stayed outside the tree's cgroup"
        );
    }
}

/// Members in a cgroup below the tree's, as when a member makes its own, are
/// still counted and stopped: the tree's cgroups are read recursively.
#[test]
#[ignore = "needs a delegated cgroup: CHILD_TREE_TEST_CGROUP=1 cargo test -- --include-ignored"]
fn cgroup_tree_reads_nested_cgroups() {
    require_cgroup();
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", "trap '' TERM; sleep 3600 & echo nested $!; wait"])
        .stdout(Stdio::piped());
    let (mut child, mut tree) = child_tree::spawn(&mut command).unwrap();
    let path = tree.cgroup_path().unwrap().to_owned();
    let (line, _eof) = after_marker(child.stdout.take().unwrap(), "nested");
    let member: i32 = line.trim_start_matches("nested ").parse().unwrap();
    let _escapee = Escapee::new(member);
    // Assumes no controller is enabled in the tree's cgroup.subtree_control:
    // with one, a process cannot sit in an inner cgroup.
    let nested = path.join("nested");
    std::fs::create_dir(&nested).unwrap();
    std::fs::write(nested.join("cgroup.procs"), member.to_string()).unwrap();
    let stopped = tree.stop(&mut child, Duration::from_millis(200)).unwrap();
    assert_eq!(
        stopped.observed,
        Some(2),
        "the nested member was not counted"
    );
    assert_ne!(state(u32::try_from(member).unwrap()), Some('S'));
}

/// `detach` moves the members back to this process's cgroup and removes
/// the tree's, so a sweep finds nothing and kills nothing.
#[test]
#[ignore = "needs a delegated cgroup: CHILD_TREE_TEST_CGROUP=1 cargo test -- --include-ignored"]
fn detach_hands_the_members_back_to_the_owners_cgroup() {
    require_cgroup();
    let _sweep = sweep_lock();
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", "sleep 3600 & echo ready; wait"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let (mut child, tree) = child_tree::spawn(&mut command).unwrap();
    // The detached group is no longer the tree's: stop it here even when an
    // assertion fails.
    struct Group(rustix::process::Pid);
    impl Drop for Group {
        fn drop(&mut self) {
            let _ = rustix::process::kill_process_group(self.0, rustix::process::Signal::KILL);
        }
    }
    let group = rustix::process::Pid::from_raw(i32::try_from(child.id()).unwrap()).unwrap();
    let _group = Group(group);
    let _ready = after_marker(child.stdout.take().unwrap(), "ready");
    let path = tree.cgroup_path().unwrap().to_owned();
    let members: Vec<i32> = std::fs::read_to_string(path.join("cgroup.procs"))
        .unwrap()
        .lines()
        .map(|line| line.parse().unwrap())
        .collect();
    assert_eq!(members.len(), 2, "{members:?}");
    tree.detach().unwrap();
    assert!(!path.exists(), "the tree's cgroup was left");
    let own = std::fs::read_to_string(own_cgroup().join("cgroup.procs")).unwrap();
    for pid in &members {
        assert!(own.lines().any(|line| line == pid.to_string()), "{pid}");
    }
    linux::sweep_stale_cgroups().unwrap();
    thread::sleep(Duration::from_millis(100));
    assert_eq!(child.try_wait().unwrap(), None, "the leader was stopped");
    rustix::process::kill_process_group(group, rustix::process::Signal::KILL).unwrap();
    child.wait().unwrap();
}
