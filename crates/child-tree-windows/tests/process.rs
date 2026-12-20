//! Job Object ownership scenarios.
//!
//! The test binary re-executes itself as fixture processes selected by
//! `CHILD_TREE_JOB_ROLE`. A descendant that inherits the reader's stdout keeps the
//! pipe open, so EOF on that pipe means every inheriting process is gone.

#![cfg(windows)]

use std::{
    io::{BufRead, BufReader, Read},
    os::windows::{io::AsHandle, process::CommandExt},
    process::{Child, ChildStdout, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use child_tree_windows::{AdoptError, Job, NEW_PROCESS_GROUP, SPAWN_FLAGS};

const ROLE: &str = "CHILD_TREE_JOB_ROLE";
const LIMIT: Duration = Duration::from_secs(20);
const EXIT_CODE: u32 = 0x7007;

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

fn spawn_owned(job: &Job, role: &str) -> Child {
    let mut child = fixture(role).creation_flags(SPAWN_FLAGS).spawn().unwrap();
    if let Err(error) = job.adopt(&child) {
        let _ = child.kill();
        panic!("adopt failed: {error}");
    }
    child
}

#[test]
fn a_borrowed_process_handle_can_be_adopted_and_held() {
    let job = Job::new_kill_on_close().unwrap();
    let mut child = fixture("sleeper")
        .creation_flags(SPAWN_FLAGS)
        .spawn()
        .unwrap();
    let held = match job.adopt_handle(child.as_handle()) {
        Ok(held) => held,
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            panic!("adopt_handle failed: {error}");
        }
    };
    assert!(job.contains(&held).unwrap());
    job.terminate(EXIT_CODE).unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(EXIT_CODE as i32));
    assert!(child_tree_windows::wait_exit(&held, LIMIT).unwrap());
}

/// Read lines until `marker` within `LIMIT`, then hand the rest of the pipe
/// to a reader thread that reports EOF.
fn after_marker(stdout: ChildStdout, marker: &str) -> mpsc::Receiver<()> {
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
            if line.trim_end().ends_with(&marker) {
                break;
            }
        }
        let _ = found.send(());
        let mut sink = Vec::new();
        let _ = reader.read_to_end(&mut sink);
        let _ = sender.send(());
    });
    seen.recv_timeout(LIMIT)
        .expect("fixture did not report its marker");
    receiver
}

/// Job accounting may trail a process exit briefly; wait for the count.
fn wait_active(job: &Job, active: u32) {
    let until = Instant::now() + LIMIT;
    loop {
        let now = job.counts().unwrap().active;
        if now == active {
            return;
        }
        assert!(
            Instant::now() < until,
            "job has {now} live processes, expected {active}"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

fn wait_empty(job: &Job) {
    wait_active(job, 0);
}

fn sleep_forever() -> ! {
    loop {
        thread::sleep(Duration::from_secs(3600));
    }
}

/// Fixture entry point; a no-op unless re-executed with `CHILD_TREE_JOB_ROLE`.
#[test]
fn fixture_role() {
    let Ok(role) = std::env::var(ROLE) else {
        return;
    };
    match role.as_str() {
        "sleeper" => sleep_forever(),
        "exit" => std::process::exit(0),
        // Run a second thread of our own, report, and sleep.
        "two_threads" => {
            thread::spawn(|| sleep_forever());
            println!("threads");
            sleep_forever()
        }
        // Spawn a grandchild that inherits stdout, then report and sleep.
        "spawner" | "spawn_and_exit" | "closer" => {
            let mut grandchild = fixture("sleeper");
            if role == "closer" {
                grandchild.stdout(Stdio::null());
            } else {
                grandchild.stdout(Stdio::inherit());
            }
            // The grandchild is never waited on: outliving this process is
            // exactly what the job must clean up.
            #[expect(clippy::zombie_processes, reason = "the job owns the grandchild")]
            let _grandchild = grandchild.spawn().unwrap();
            println!("spawned");
            if role == "spawn_and_exit" {
                std::process::exit(0);
            }
            sleep_forever()
        }
        // Own a spawner in a job, report, and wait to be killed.
        "intermediate" => {
            let job = Job::new_kill_on_close().unwrap();
            let mut child = fixture("spawner");
            child.stdout(Stdio::inherit());
            // The job owns the child and stops it when this process is killed.
            #[expect(clippy::zombie_processes, reason = "the job owns the child")]
            let child = child.creation_flags(SPAWN_FLAGS).spawn().unwrap();
            job.adopt(&child).unwrap();
            let until = Instant::now() + LIMIT;
            while job.counts().unwrap().active < 2 {
                assert!(Instant::now() < until);
                thread::sleep(Duration::from_millis(5));
            }
            println!("owned");
            sleep_forever()
        }
        // Run scenario 1 while this process is inside an outer job.
        "nested" => {
            kill_reaches_grandchild();
            child_exit_leaves_grandchild_until_terminate();
            println!("nested-ok");
            std::process::exit(0)
        }
        other => panic!("unknown role {other}"),
    }
}

/// Scenario 1: terminating the job stops the grandchild.
#[test]
fn kill_reaches_grandchild() {
    let job = Job::new_kill_on_close().unwrap();
    let mut child = spawn_owned(&job, "spawner");
    let eof = after_marker(child.stdout.take().unwrap(), "spawned");
    assert!(job.contains(&child).unwrap());
    assert_eq!(job.counts().unwrap().active, 2);
    job.terminate(EXIT_CODE).unwrap();
    eof.recv_timeout(LIMIT)
        .expect("grandchild kept the pipe open");
    wait_empty(&job);
    assert_eq!(child.wait().unwrap().code(), Some(EXIT_CODE as i32));
}

/// Scenario 2: killing the owner closes its job and stops the whole tree.
#[test]
fn owner_death_reaches_grandchild() {
    let mut owner = fixture("intermediate").spawn().unwrap();
    let eof = after_marker(owner.stdout.take().unwrap(), "owned");
    owner.kill().unwrap();
    owner.wait().unwrap();
    eof.recv_timeout(LIMIT)
        .expect("descendants survived their owner's death");
}

/// Scenario 3: a grandchild created at the child's first opportunity is
/// already in the job, because the child entered it while suspended.
#[test]
fn no_gap_before_adoption() {
    let job = Job::new_kill_on_close().unwrap();
    let mut child = fixture("spawner")
        .creation_flags(SPAWN_FLAGS)
        .spawn()
        .unwrap();
    assert!(!job.contains(&child).unwrap());
    assert_eq!(job.counts().unwrap().total, 0);
    job.adopt(&child).unwrap();
    let eof = after_marker(child.stdout.take().unwrap(), "spawned");
    let counts = job.counts().unwrap();
    assert_eq!((counts.active, counts.total), (2, 2));
    job.terminate(EXIT_CODE).unwrap();
    eof.recv_timeout(LIMIT).unwrap();
    child.wait().unwrap();
}

/// Scenario 4: the child exiting normally does not clean its grandchild;
/// the job is not empty until terminated.
#[test]
fn child_exit_leaves_grandchild_until_terminate() {
    let job = Job::new_kill_on_close().unwrap();
    let mut child = spawn_owned(&job, "spawn_and_exit");
    let eof = after_marker(child.stdout.take().unwrap(), "spawned");
    assert_eq!(child.wait().unwrap().code(), Some(0));
    wait_active(&job, 1);
    assert!(eof.recv_timeout(Duration::from_millis(200)).is_err());
    job.terminate(EXIT_CODE).unwrap();
    eof.recv_timeout(LIMIT).unwrap();
    wait_empty(&job);
}

/// Scenario 5: dropping the job without terminate stops the tree.
#[test]
fn drop_alone_reaches_grandchild() {
    let job = Job::new_kill_on_close().unwrap();
    let mut child = spawn_owned(&job, "spawner");
    let eof = after_marker(child.stdout.take().unwrap(), "spawned");
    drop(job);
    eof.recv_timeout(LIMIT).unwrap();
    child.wait().unwrap();
}

/// Scenario 6: a grandchild that does not hold the pipe is still observed
/// by the job count, which is the primary condition.
#[test]
fn count_detects_grandchild_without_pipe() {
    let job = Job::new_kill_on_close().unwrap();
    let mut child = spawn_owned(&job, "closer");
    let _eof = after_marker(child.stdout.take().unwrap(), "spawned");
    assert_eq!(job.counts().unwrap().active, 2);
    child.kill().unwrap();
    child.wait().unwrap();
    // The pipe may report EOF now, but the grandchild is alive.
    wait_active(&job, 1);
    job.terminate(EXIT_CODE).unwrap();
    wait_empty(&job);
}

/// Scenario 7: the same results hold inside an enclosing job.
#[test]
fn nested_job() {
    let outer = Job::new_kill_on_close().unwrap();
    let mut runner = fixture("nested")
        .stderr(Stdio::inherit())
        .creation_flags(SPAWN_FLAGS)
        .spawn()
        .unwrap();
    outer.adopt(&runner).unwrap();
    let mut stdout = runner.stdout.take().unwrap();
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut out = String::new();
        let _ = stdout.read_to_string(&mut out);
        let _ = sender.send(out);
    });
    let out = receiver
        .recv_timeout(LIMIT)
        .expect("nested runner did not finish");
    assert!(runner.wait().unwrap().success(), "{out}");
    assert!(out.lines().any(|line| line.ends_with("nested-ok")), "{out}");
}

/// Scenario 8: adoption fails closed with a typed reason.
#[test]
fn adoption_failures_are_typed() {
    let job = Job::new_kill_on_close().unwrap();
    let mut running = fixture("sleeper").spawn().unwrap();
    // Give the primary thread time to start; it was never suspended.
    match job.adopt(&running) {
        Err(AdoptError::NotSuspended(0)) => {}
        // A runtime may have started worker threads already.
        Err(AdoptError::ThreadCount(n)) if n > 1 => {}
        other => panic!("unexpected {other:?}"),
    }
    running.kill().unwrap();
    running.wait().unwrap();
}

/// A child with more than one thread is refused before anything is resumed,
/// and the count covers every thread of the child.
#[test]
fn adoption_refuses_more_than_one_thread() {
    let job = Job::new_kill_on_close().unwrap();
    let mut child = fixture("two_threads").spawn().unwrap();
    let _eof = after_marker(child.stdout.take().unwrap(), "threads");
    match job.adopt(&child) {
        // The fixture's own thread plus its main thread, and any thread the
        // runtime or the loader started.
        Err(AdoptError::ThreadCount(n)) => assert!(n >= 2, "{n}"),
        other => panic!("unexpected {other:?}"),
    }
    child.kill().unwrap();
    child.wait().unwrap();
}

/// A suspended child has exactly its primary thread: adoption resumes it.
#[test]
fn adoption_resumes_the_only_thread() {
    let job = Job::new_kill_on_close().unwrap();
    let mut child = fixture("two_threads")
        .creation_flags(SPAWN_FLAGS)
        .spawn()
        .unwrap();
    job.adopt(&child).unwrap();
    // The marker appears only if the primary thread runs.
    let _eof = after_marker(child.stdout.take().unwrap(), "threads");
    assert!(job.contains(&child).unwrap());
    job.terminate(EXIT_CODE).unwrap();
    child.wait().unwrap();
}

/// A reaped tokio child has no handle: both entries report it without
/// touching a stale handle.
#[cfg(feature = "tokio")]
#[test]
fn tokio_child_after_reaping_is_unavailable() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let job = Job::new_kill_on_close().unwrap();
        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "fixture_role", "--test-threads=1"])
            .env(ROLE, "exit")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        child.wait().await.unwrap();
        assert!(matches!(
            job.adopt_tokio_child(&child),
            Err(AdoptError::HandleUnavailable)
        ));
        let error = job.contains_tokio_child(&child).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    });
}

/// A suspended tokio child is adopted and resumed through the tokio entry.
#[cfg(feature = "tokio")]
#[test]
fn tokio_child_is_adopted() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let job = Job::new_kill_on_close().unwrap();
        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "fixture_role", "--test-threads=1"])
            .env(ROLE, "exit")
            .creation_flags(SPAWN_FLAGS)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        job.adopt_tokio_child(&child).unwrap();
        assert!(job.contains_tokio_child(&child).unwrap());
        assert!(child.wait().await.unwrap().success());
    });
}

/// The spawn flags only suspend the child. Whether the child gets its own
/// console process group (and so stops receiving Ctrl+C) is the caller's
/// choice, made by adding `NEW_PROCESS_GROUP`.
#[test]
fn spawn_flags_leave_the_process_group_to_the_caller() {
    const CREATE_SUSPENDED: u32 = 0x0000_0004;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    assert_eq!(SPAWN_FLAGS, CREATE_SUSPENDED);
    assert_eq!(NEW_PROCESS_GROUP, CREATE_NEW_PROCESS_GROUP);
}

/// `wait_exit` returns `false` at its limit and `true` once the process
/// exits, without reaping it.
#[test]
fn wait_exit_waits_with_a_limit() {
    let job = Job::new_kill_on_close().unwrap();
    let mut child = spawn_owned(&job, "sleeper");
    assert!(!child_tree_windows::wait_exit(&child, Duration::from_millis(100)).unwrap());
    assert!(child.try_wait().unwrap().is_none());
    job.terminate(EXIT_CODE).unwrap();
    let started = Instant::now();
    assert!(child_tree_windows::wait_exit(&child, LIMIT).unwrap());
    assert!(started.elapsed() < LIMIT);
    assert!(child_tree_windows::wait_exit(&child, Duration::ZERO).unwrap());
    assert_eq!(child.wait().unwrap().code(), Some(EXIT_CODE as i32));
}
