#![cfg(target_os = "macos")]

use std::{
    io,
    os::unix::process::CommandExt,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use child_tree_macos::{GroupMembers, SigchldDisposition, group_members, pid_info, read_sigchld};

struct GroupChild(Child);

impl GroupChild {
    fn spawn(group: i32) -> Self {
        let child = Command::new("/bin/sh")
            .args(["-c", "read -r line; exit 0"])
            .process_group(group)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        Self(child)
    }

    fn pid(&self) -> i32 {
        self.0.id().try_into().unwrap()
    }

    fn finish(&mut self) {
        drop(self.0.stdin.take());
        assert!(self.0.wait().unwrap().success());
    }
}

impl Drop for GroupChild {
    fn drop(&mut self) {
        drop(self.0.stdin.take());
        let _ = self.0.wait();
    }
}

#[test]
fn group_members_distinguish_truncated_full_complete_and_empty() {
    let mut leader = GroupChild::spawn(0);
    let pgid = leader.pid();
    let mut member = GroupChild::spawn(pgid);
    let mut expected = [pgid, member.pid()];
    expected.sort_unstable();

    let mut small = [0; 2];
    assert_eq!(
        group_members(pgid, &mut small).unwrap(),
        GroupMembers::Truncated
    );
    assert!(expected.contains(&small[0]));

    let mut exact = [0; 3];
    assert_eq!(group_members(pgid, &mut exact).unwrap(), GroupMembers::Full);
    exact[..2].sort_unstable();
    assert_eq!(exact[..2], expected);

    let mut spare = [0; 4];
    assert_eq!(
        group_members(pgid, &mut spare).unwrap(),
        GroupMembers::Complete(2)
    );
    spare[..2].sort_unstable();
    assert_eq!(spare[..2], expected);

    member.finish();
    leader.finish();
    // Seed errno on the same thread before a successful empty query.
    assert_eq!(
        pid_info(i32::MAX).unwrap_err().raw_os_error(),
        Some(libc::ESRCH)
    );
    assert_eq!(
        group_members(pgid, &mut spare).unwrap(),
        GroupMembers::Empty
    );
    assert_eq!(
        group_members(pgid, &mut [0; 1]).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
}

#[test]
fn pid_info_preserves_identity_through_unreaped_exit() {
    let mut child = GroupChild::spawn(0);
    let pid = child.pid();
    let live = pid_info(pid).unwrap();
    assert_eq!((live.pid, live.pgid), (pid, pid));
    assert!(live.start_seconds > 0);
    assert!(live.start_microseconds < 1_000_000);
    assert!(!live.zombie);
    assert!(!live.in_exit);

    drop(child.0.stdin.take());
    let deadline = Instant::now() + Duration::from_secs(5);
    let zombie = loop {
        let info = pid_info(pid).unwrap();
        if info.zombie {
            break info;
        }
        assert!(Instant::now() < deadline, "child did not become a zombie");
        thread::sleep(Duration::from_millis(1));
    };
    assert_eq!(
        (
            zombie.pid,
            zombie.pgid,
            zombie.start_seconds,
            zombie.start_microseconds
        ),
        (
            live.pid,
            live.pgid,
            live.start_seconds,
            live.start_microseconds
        )
    );
    assert!(zombie.zombie && zombie.in_exit);
    child.finish();
    assert_eq!(pid_info(pid).unwrap_err().raw_os_error(), Some(libc::ESRCH));
}

#[test]
fn sigchld_lookup_preserves_the_disposition() {
    const FIXTURE: &str = "CHILD_TREE_MACOS_IGNORED_SIGCHLD";
    if std::env::var_os(FIXTURE).is_some() {
        assert_eq!(read_sigchld().unwrap(), SigchldDisposition::Ignored);
        assert_eq!(read_sigchld().unwrap(), SigchldDisposition::Ignored);
        return;
    }

    let before = read_sigchld().unwrap();
    assert_eq!(read_sigchld().unwrap(), before);
    let output = Command::new("/bin/sh")
        .args(["-c", "trap '' CHLD; exec \"$@\"", "sh"])
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", "sigchld_lookup_preserves_the_disposition"])
        .env(FIXTURE, "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
