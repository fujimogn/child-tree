use child_tree::{Tree, TreeState};
use std::{
    io::{BufRead, BufReader, Read},
    process::{Child, ChildStdout, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

pub const ROLE: &str = "CHILD_TREE_ROLE";
pub const LIMIT: Duration = Duration::from_secs(20);

pub fn fixture(role: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "fixture_role", "--nocapture", "--test-threads=1"])
        .env(ROLE, role)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    command
}

pub fn sleep_forever() -> ! {
    loop {
        thread::sleep(Duration::from_secs(3600));
    }
}

/// Read lines until one starting with `marker`, then hand the rest of the
/// pipe to a reader thread that reports EOF. Returns the marker line.
pub fn after_marker(stdout: ChildStdout, marker: &str) -> (String, mpsc::Receiver<()>) {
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

pub fn wait_empty(tree: &mut Tree, child: &mut Child) {
    let until = Instant::now() + LIMIT;
    while tree.state(child).unwrap() == TreeState::Running {
        assert!(Instant::now() < until, "tree did not empty");
        thread::sleep(Duration::from_millis(5));
    }
}
