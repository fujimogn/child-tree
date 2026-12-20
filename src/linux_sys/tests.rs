use std::{ffi::OsStr, fs, process::Command};

use super::{CgroupOwner, STAT_READS, decide};
use crate::linux::CgroupPolicy;

#[test]
fn ledger_keeps_a_member_when_proc_read_temporarily_fails() {
    for error in [super::Errno::MFILE, super::Errno::NOENT, super::Errno::SRCH] {
        let mut child = Command::new("cat")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = i32::try_from(child.id()).unwrap();
        let mut ledger = super::Ledger::default();
        ledger.record([pid], 0);
        ledger.reap_with(|pid_read| {
            assert_eq!(pid_read, pid);
            Err(error.into())
        });
        let kept = !ledger.is_empty();
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(kept, "{error:?} from proc dropped the live member");
        ledger.reap();
        assert!(ledger.is_empty(), "the reaped member was not removed");
    }
}

#[test]
fn ledger_drops_a_member_reaped_during_proc_read() {
    let mut child = Command::new("cat")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let pid = i32::try_from(child.id()).unwrap();
    let mut ledger = super::Ledger::default();
    ledger.record([pid], 0);
    assert!(!ledger.is_empty());

    ledger.reap_with(|pid_read| {
        assert_eq!(pid_read, pid);
        child.kill().unwrap();
        child.wait().unwrap();
        Err(super::Errno::NOENT.into())
    });
    assert!(ledger.is_empty(), "a reaped member stayed in the ledger");
}

#[test]
fn later_cleanup_reaps_an_orphan_after_a_temporary_read_error() {
    use std::{
        os::fd::{AsFd, OwnedFd},
        thread,
        time::{Duration, Instant},
    };

    use rustix::process::{
        Pid, PidfdFlags, Signal, WaitId, WaitIdOptions, getpid, pidfd_open, pidfd_send_signal,
        waitid,
    };

    const FIXTURE: &str = "CHILD_TREE_ORPHAN_REAP_FIXTURE";
    if std::env::var_os(FIXTURE).is_none() {
        // Becoming a subreaper changes the process, so isolate it from other tests.
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "linux_sys::tests::later_cleanup_reaps_an_orphan_after_a_temporary_read_error",
            ])
            .env(FIXTURE, "1")
            .status()
            .unwrap();
        assert!(status.success(), "subreaper fixture failed: {status}");
        return;
    }

    struct Orphan(OwnedFd);
    impl Drop for Orphan {
        fn drop(&mut self) {
            let _ = pidfd_send_signal(&self.0, Signal::KILL);
            let _ = waitid(WaitId::PidFd(self.0.as_fd()), WaitIdOptions::EXITED);
        }
    }

    super::enable_subreaper().unwrap();
    let parent = Command::new("/bin/sh")
        .args(["-c", "sleep 10 </dev/null >/dev/null 2>&1 & echo $!"])
        .output()
        .unwrap();
    assert!(parent.status.success());
    let raw: i32 = String::from_utf8(parent.stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let orphan = Orphan(pidfd_open(Pid::from_raw(raw).unwrap(), PidfdFlags::empty()).unwrap());
    let me = getpid().as_raw_nonzero().get();
    assert_eq!(super::StatReader::default().read(raw).unwrap().ppid, me);

    let mut ledger = super::Ledger::default();
    ledger.record([raw], 0);
    ledger.reap_with(|_| Err(super::Errno::MFILE.into()));
    assert!(
        !ledger.is_empty(),
        "a failed read discarded the running orphan"
    );

    pidfd_send_signal(&orphan.0, Signal::KILL).unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    while waitid(
        WaitId::PidFd(orphan.0.as_fd()),
        WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
    )
    .unwrap()
    .is_none()
    {
        assert!(Instant::now() < until, "the fixture did not exit");
        thread::sleep(Duration::from_millis(1));
    }
    for error in [super::Errno::MFILE, super::Errno::NOENT] {
        ledger.reap_with(|_| Err(error.into()));
        assert!(
            !ledger.is_empty(),
            "{error:?} from proc discarded the zombie"
        );
    }

    ledger.reap();
    assert!(
        ledger.is_empty(),
        "the restored read did not clear the ledger"
    );
    assert!(matches!(
        waitid(
            WaitId::PidFd(orphan.0.as_fd()),
            WaitIdOptions::EXITED | WaitIdOptions::NOHANG
        ),
        Err(super::Errno::CHILD)
    ));
}

#[test]
fn a_zombie_leader_with_a_running_worker_is_not_a_zombie_process() {
    let with_worker = b"1 (worker) Z 2 3 3 0 -1 0 0 0 0 0 0 0 0 0 21 1 2 0 319992";
    let alone = b"1 (worker) Z 2 3 3 0 -1 0 0 0 0 0 0 0 0 0 21 1 1 0 319992";
    assert!(!super::parse_stat(with_worker).unwrap().is_zombie());
    assert!(super::parse_stat(alone).unwrap().is_zombie());
}

#[test]
fn signaling_attempts_all_members_and_reports_the_first_unexpected_error() {
    let mut signaled = Vec::new();
    let result = super::signal_all([1, 2, 3, 4], |pid| {
        let pid = pid.as_raw_nonzero().get();
        signaled.push(pid);
        match pid {
            1 => Err(super::Errno::SRCH.into()),
            2 => Err(super::Errno::PERM.into()),
            3 => Err(super::Errno::IO.into()),
            _ => Ok(()),
        }
    });
    assert_eq!(signaled, [1, 2, 3, 4]);
    assert_eq!(
        result.unwrap_err().raw_os_error(),
        Some(super::Errno::PERM.raw_os_error())
    );
}

/// Moving a child into its cgroup looks only at the processes that can
/// belong to the tree, not at every process on the machine.
#[test]
#[ignore = "needs a delegated cgroup: CHILD_TREE_TEST_CGROUP=1 cargo test -- --include-ignored"]
fn adopting_reads_only_the_cgroups_processes() {
    assert!(
        std::env::var_os("CHILD_TREE_TEST_CGROUP").is_some(),
        "set CHILD_TREE_TEST_CGROUP=1 and run inside a delegated cgroup"
    );
    let Ok(super::Placement::Cgroup(cgroup)) = decide(&CgroupPolicy::Auto) else {
        panic!("no delegated cgroup");
    };
    let mut child = Command::new("sleep").arg("5").spawn().unwrap();
    let machine = fs::read_dir("/proc")
        .unwrap()
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<i32>().ok())
        .count();
    STAT_READS.with(|reads| reads.set(0));
    cgroup.add(child.id()).unwrap();
    let reads = STAT_READS.with(std::cell::Cell::get);
    cgroup.kill().unwrap();
    child.wait().unwrap();
    let _ = cgroup.remove();
    assert!(
        reads * 4 < machine,
        "{reads} stat reads with {machine} processes on the machine"
    );
}

#[test]
fn stale_cgroup_names_of_both_prefixes_are_recognised() {
    let expected = Some(super::CgroupOwner {
        pid: super::Pid::from_raw(12).unwrap(),
        start: 345,
        namespaces: None,
    });
    assert_eq!(
        CgroupOwner::parse(OsStr::new("child-tree-12-345-0")),
        expected
    );
    // Left by an owner on 0.1.0, published as proctree.
    assert_eq!(
        CgroupOwner::parse(OsStr::new("proctree-12-345-7")),
        expected
    );
    assert_eq!(CgroupOwner::parse(OsStr::new("other-12-345-0")), None);
    assert_eq!(CgroupOwner::parse(OsStr::new("child-tree-12-345")), None);
    assert_eq!(CgroupOwner::parse(OsStr::new("proctree-12-345-0-1")), None);
}

#[test]
fn namespace_scoped_cgroup_names_are_recognised() {
    let name = "child-tree-12-345-0-91-92";
    let owner = CgroupOwner::parse(OsStr::new(name)).unwrap();
    assert_eq!(
        owner.namespaces,
        Some(super::Namespaces { pid: 91, time: 92 })
    );
    // The 0.2.0 parser requires exactly three fields after the prefix.
    assert_ne!(
        name.strip_prefix(super::PREFIX).unwrap().split('-').count(),
        3
    );
    assert!(CgroupOwner::parse(OsStr::new("child-tree-12-345-0-91")).is_none());
}

#[test]
fn detach_retries_a_member_that_takes_more_than_the_old_round_limit_to_exit() {
    let mut rounds = 0;
    let result = super::retry_detach(std::time::Duration::from_secs(1), || {
        rounds += 1;
        Ok(rounds > super::ADOPT_ROUNDS)
    });
    assert!(result.is_ok());
}

#[test]
fn detach_without_time_to_retry_attempts_one_move_round() {
    let mut rounds = 0;
    let error = super::retry_detach(std::time::Duration::ZERO, || {
        rounds += 1;
        Ok(false)
    })
    .unwrap_err();
    assert_eq!(rounds, 1);
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
}

#[test]
fn cgroup_name_round_trips_the_owner_and_namespaces() {
    let pid = super::Pid::from_raw(12).unwrap();
    let namespaces = super::Namespaces { pid: 91, time: 92 };
    let name = CgroupOwner::name(pid, 345, 7, namespaces);
    assert_eq!(name, "child-tree-12-345-7-91-92");
    assert_eq!(
        CgroupOwner::parse(OsStr::new(&name)),
        Some(CgroupOwner {
            pid,
            start: 345,
            namespaces: Some(namespaces)
        })
    );
}
