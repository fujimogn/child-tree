//! The subreaper opt-in, in its own test binary because it changes the whole
//! process.

#![cfg(target_os = "linux")]

use std::{
    io::{self, BufRead, BufReader, Read},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use child_tree::{TreeState, linux};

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

/// Fixture entry point; a no-op unless re-executed with `CHILD_TREE_ROLE`.
#[test]
fn fixture_role() {
    let Ok(role) = std::env::var(ROLE) else {
        return;
    };
    match role.as_str() {
        "exit" => std::process::exit(0),
        "sleeper" => loop {
            thread::sleep(Duration::from_secs(3600));
        },
        // Leave a grandchild in the group, report, and exit: the grandchild
        // becomes an orphan of the subreaper.
        "orphaner" => {
            let mut grandchild = fixture("sleeper");
            grandchild.stdout(Stdio::null());
            let grandchild = grandchild.spawn().unwrap();
            println!("orphan {}", grandchild.id());
            std::process::exit(0)
        }
        "orphaner_with_exited_child" => {
            use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};
            io::stdin().read_to_end(&mut Vec::new()).unwrap();
            #[expect(
                clippy::zombie_processes,
                reason = "the parent test adopts and reaps this zombie"
            )]
            let grandchild = fixture("exit").stdout(Stdio::null()).spawn().unwrap();
            let pid = Pid::from_raw(i32::try_from(grandchild.id()).unwrap()).unwrap();
            waitid(
                WaitId::Pid(pid),
                WaitIdOptions::EXITED | WaitIdOptions::NOWAIT,
            )
            .unwrap();
            println!("orphan {}", grandchild.id());
            std::process::exit(0)
        }
        other => panic!("unknown role {other}"),
    }
}

fn ppid(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat.rsplit_once(") ")?.1.split(' ').nth(1)?.parse().ok()
}

/// With the subreaper on, an orphaned member becomes this process's child.
/// The tree kills and reaps it, so the tree empties without force, and an
/// unrelated child of the caller keeps its exit status.
#[test]
fn subreaper_reaps_orphans_of_the_tree_only() {
    linux::enable_subreaper().unwrap();
    let mut unrelated = fixture("sleeper").stdout(Stdio::null()).spawn().unwrap();
    let mut command = fixture("orphaner");
    let (mut child, mut tree) = child_tree::spawn(&mut command).unwrap();
    let orphan: u32 = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .find_map(|line| line.ok()?.split_once("orphan ")?.1.trim().parse().ok())
        .expect("no orphan PID");
    child.wait().unwrap();
    let until = Instant::now() + LIMIT;
    while ppid(orphan) != Some(std::process::id()) {
        assert!(Instant::now() < until, "orphan was not adopted");
        thread::sleep(Duration::from_millis(5));
    }
    tree.kill().unwrap();
    let until = Instant::now() + LIMIT;
    while tree.state(&mut child).unwrap() == TreeState::Running {
        assert!(
            Instant::now() < until,
            "the orphan zombie kept the tree alive"
        );
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(ppid(orphan), None, "the orphan was not reaped");
    // The caller's own child is untouched: its status is still there.
    unrelated.kill().unwrap();
    assert!(!unrelated.wait().unwrap().success());
}

/// With a cgroup and the subreaper, a group member left outside the cgroup
/// that is orphaned to this process is reaped, so `close` does not wait for
/// its zombie.
#[test]
#[ignore = "needs a delegated cgroup: CHILD_TREE_TEST_CGROUP=1 cargo test -- --include-ignored"]
fn subreaper_reaps_an_orphan_left_outside_the_cgroup() {
    assert!(
        std::env::var_os("CHILD_TREE_TEST_CGROUP").is_some(),
        "set CHILD_TREE_TEST_CGROUP=1 and run inside a delegated cgroup"
    );
    linux::enable_subreaper().unwrap();
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", "sleep 600 & echo stray $!; read line"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    let (mut child, tree) = child_tree::spawn(&mut command).unwrap();
    assert!(tree.cgroup_path().is_some(), "no cgroup backend");
    let stray: u32 = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .find_map(|line| line.ok()?.split_once("stray ")?.1.trim().parse().ok())
        .expect("no stray PID");
    let own = tree.cgroup_path().unwrap().parent().unwrap().to_owned();
    std::fs::write(own.join("cgroup.procs"), stray.to_string()).unwrap();
    // The shell exits; its child is orphaned to this process.
    drop(child.stdin.take());
    child.wait().unwrap();
    let until = Instant::now() + LIMIT;
    while ppid(stray) != Some(std::process::id()) {
        assert!(Instant::now() < until, "the stray was not adopted");
        thread::sleep(Duration::from_millis(5));
    }
    let start = Instant::now();
    tree.close(&mut child).unwrap();
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "close waited for the zombie"
    );
    assert_eq!(ppid(stray), None, "the stray was not reaped");
}

#[test]
#[ignore = "needs a delegated cgroup: CHILD_TREE_TEST_CGROUP=1 cargo test -- --include-ignored"]
fn subreaper_reaps_zombies_that_were_never_listed_in_cgroup_procs() {
    assert!(std::env::var_os("CHILD_TREE_TEST_CGROUP").is_some());
    linux::enable_subreaper().unwrap();
    let mut command = fixture("orphaner_with_exited_child");
    command.stdin(Stdio::piped());
    let (mut child, tree) = child_tree::spawn(&mut command).unwrap();
    let cgroup = tree.cgroup_path().expect("no cgroup backend");
    drop(child.stdin.take());
    let orphan: u32 = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .find_map(|line| line.ok()?.split_once("orphan ")?.1.trim().parse().ok())
        .expect("no orphan PID");
    child.wait().unwrap();
    assert_eq!(ppid(orphan), Some(std::process::id()));
    let member_path = std::fs::read_to_string(format!("/proc/{orphan}/cgroup")).unwrap();
    let member_name = member_path
        .trim()
        .strip_prefix("0::")
        .unwrap()
        .trim_start_matches('/');
    assert!(cgroup.ends_with(member_name), "{cgroup:?}: {member_path:?}");
    let pids = std::fs::read_to_string(cgroup.join("cgroup.procs")).unwrap();
    assert!(!pids.lines().any(|pid| pid.parse() == Ok(orphan)));
    tree.close(&mut child).unwrap();
    let was_reaped = ppid(orphan).is_none();
    if !was_reaped {
        use rustix::process::{Pid, WaitOptions, waitpid};
        let orphan = Pid::from_raw(i32::try_from(orphan).unwrap()).unwrap();
        waitpid(Some(orphan), WaitOptions::NOHANG).unwrap();
    }
    assert!(
        was_reaped,
        "the previously unobserved orphan was not reaped"
    );
}
