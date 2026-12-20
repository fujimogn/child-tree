//! The places where the workspace uses `unsafe`, read from the sources and
//! compared with the list below. child-tree itself forbids `unsafe`; the OS
//! crates keep it to the system calls behind their safe functions. A new
//! `unsafe` fails this test until the list is changed on purpose.
//!
//! The test reads the OS crates through the workspace, so it is left out of
//! the published package.

use std::{
    fs,
    path::{Path, PathBuf},
};

/// A file of the workspace, with line ends as in the repository whatever
/// the checkout made of them.
fn read(path: &str) -> String {
    fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(path))
        .unwrap_or_else(|error| panic!("{path}: {error}"))
        .replace("\r\n", "\n")
}

/// One use of `unsafe`, including the named calls or declarations it covers.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Site {
    kind: &'static str,
    function: String,
    calls: Vec<String>,
}

fn site(kind: &'static str, function: &str) -> Site {
    Site {
        kind,
        function: function.to_owned(),
        calls: Vec::new(),
    }
}

fn with_calls(kind: &'static str, function: &str, calls: &[&str]) -> Site {
    let mut site = site(kind, function);
    site.calls = calls.iter().map(|call| (*call).to_string()).collect();
    site.calls.sort();
    site
}

/// Every `unsafe` keyword outside comments and strings, with the kind it
/// introduces (`block`, `fn`, `extern`, `impl` or `trait`) and the name of
/// the last `fn` seen before it (`-` before any), sorted.
fn sites(path: &str) -> Vec<Site> {
    sites_in(path, &read(path))
}

fn sites_in(path: &str, source: &str) -> Vec<Site> {
    let tokens = tokens(source);
    let mut function = String::from("-");
    let mut found = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        let next = tokens.get(index + 1).map_or("", String::as_str);
        match token.as_str() {
            "fn" => function = next.to_owned(),
            "unsafe" => {
                let kind = match next {
                    "{" => "block",
                    "fn" => "fn",
                    "extern" => "extern",
                    "impl" => "impl",
                    "trait" => "trait",
                    other => panic!("{path}: unexpected `unsafe {other}`"),
                };
                let mut found_site = site(kind, &function);
                if matches!(kind, "block" | "extern") {
                    let signature_and_body = &tokens[index + 1..];
                    let opening = signature_and_body
                        .iter()
                        .position(|token| token == "{")
                        .unwrap();
                    found_site.calls = block_calls(&signature_and_body[opening + 1..]);
                }
                found.push(found_site);
            }
            _ => {}
        }
    }
    found.sort();
    found
}

/// Named calls in a balanced body. For an extern block, function declarations
/// have the same token shape. Include safe calls too so the list never has to
/// infer which imports refer to FFI.
fn block_calls(tokens: &[String]) -> Vec<String> {
    let mut calls = Vec::new();
    let mut nested = 0;
    for (index, token) in tokens.iter().enumerate() {
        match token.as_str() {
            "{" => nested += 1,
            "}" if nested == 0 => break,
            "}" => nested -= 1,
            "(" if index > 0 => {
                let mut start = index - 1;
                if !matches!(
                    tokens[start].as_str(),
                    "if" | "let" | "match" | "return" | "while"
                ) && tokens[start].starts_with(|c: char| c.is_alphabetic() || c == '_')
                {
                    while start >= 3 && tokens[start - 2..start] == [":", ":"] {
                        start -= 3;
                    }
                    calls.push(tokens[start..index].concat());
                }
            }
            _ => {}
        }
    }
    calls.sort();
    calls
}

/// Identifiers and single punctuation characters, with comments, string
/// literals and character literals left out.
fn tokens(source: &str) -> Vec<String> {
    let chars: Vec<char> = source.chars().collect();
    let mut tokens = Vec::new();
    let mut at = 0;
    while at < chars.len() {
        let c = chars[at];
        if c == '/' && chars.get(at + 1) == Some(&'/') {
            while at < chars.len() && chars[at] != '\n' {
                at += 1;
            }
        } else if c == '/' && chars.get(at + 1) == Some(&'*') {
            at += 2;
            while at + 1 < chars.len() && !(chars[at] == '*' && chars[at + 1] == '/') {
                at += 1;
            }
            at += 2;
        } else if let Some(end) = raw_literal_end(&chars, at) {
            at = end;
        } else if c == '"' {
            at += 1;
            while at < chars.len() && chars[at] != '"' {
                at += if chars[at] == '\\' { 2 } else { 1 };
            }
            at += 1;
        } else if c == '\'' && chars.get(at + 2) == Some(&'\'') {
            at += 3;
        } else if c == '\'' && chars.get(at + 1) == Some(&'\\') {
            at += 2;
            while at < chars.len() && chars[at] != '\'' {
                at += 1;
            }
            at += 1;
        } else if c.is_alphanumeric() || c == '_' {
            let start = at;
            while at < chars.len() && (chars[at].is_alphanumeric() || chars[at] == '_') {
                at += 1;
            }
            tokens.push(chars[start..at].iter().collect());
        } else {
            if !c.is_whitespace() {
                tokens.push(c.to_string());
            }
            at += 1;
        }
    }
    tokens
}

fn raw_literal_end(chars: &[char], at: usize) -> Option<usize> {
    let start = at + usize::from(matches!(chars[at], 'b' | 'c'));
    if chars.get(start) != Some(&'r') {
        return None;
    }
    let delimiter = &chars[start + 1..];
    let hashes = delimiter.iter().take_while(|&&c| c == '#').count();
    if delimiter.get(hashes) != Some(&'"') {
        return None;
    }
    let body = start + 2 + hashes;
    let closing_quote = chars[body..]
        .windows(hashes + 1)
        .position(|window| window[0] == '"' && window[1..] == delimiter[..hashes])
        .expect("unterminated raw literal");
    Some(body + closing_quote + 1 + hashes)
}

fn rust_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in fs::read_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join(dir)).unwrap() {
        let entry = entry.unwrap();
        let path = dir.join(entry.file_name());
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            files.extend(rust_files(&path));
        } else if kind.is_file() && path.extension().is_some_and(|ext| ext == "rs") {
            files.push(path);
        }
    }
    files.sort();
    files
}

fn assert_no_unsafe(dir: &str) {
    assert_no_unsafe_except(dir, &[]);
}

fn assert_no_unsafe_except(dir: &str, listed: &[&str]) {
    for path in rust_files(Path::new(dir)) {
        if listed.iter().any(|file| path == Path::new(file)) {
            continue;
        }
        assert_eq!(sites(path.to_str().unwrap()), [], "{}", path.display());
    }
}

#[test]
fn child_tree_has_no_unsafe_and_forbids_it() {
    for dir in ["src", "tests", "examples"] {
        assert_no_unsafe(dir);
    }
    let lib = read("src/lib.rs");
    assert!(lib.contains("#![forbid(unsafe_code)]"));
    let manifest = read("Cargo.toml");
    assert!(manifest.contains("[lints.rust]\nunsafe_code = \"forbid\""));
}

#[test]
fn os_integration_tests_have_no_unsafe() {
    assert_no_unsafe("crates/child-tree-macos/tests");
    assert_no_unsafe("crates/child-tree-windows/tests");
}

#[test]
fn child_tree_windows_keeps_unsafe_to_its_system_calls() {
    let mut expected = vec![
        with_calls(
            "block",
            "assign_process",
            &["AssignProcessToJobObject", "as_raw_handle", "as_raw_handle"],
        ),
        with_calls(
            "block",
            "next_thread",
            &["NtGetNextThread", "as_raw_handle"],
        ),
        with_calls("block", "next_thread", &["OwnedHandle::from_raw_handle"]),
        with_calls("block", "resume_thread", &["ResumeThread", "as_raw_handle"]),
        with_calls(
            "block",
            "tokio_process_handle",
            &["BorrowedHandle::borrow_raw"],
        ),
        with_calls(
            "block",
            "contains_handle",
            &["IsProcessInJob", "as_raw_handle", "as_raw_handle"],
        ),
        with_calls(
            "block",
            "counts",
            &["QueryInformationJobObject", "as_raw_handle", "cast"],
        ),
        with_calls(
            "block",
            "new_kill_on_close",
            &[
                "CreateJobObjectW",
                "Err",
                "OwnedHandle::from_raw_handle",
                "io::Error::last_os_error",
                "is_null",
                "ptr::null",
                "ptr::null",
            ],
        ),
        with_calls("block", "send_ctrl_break", &["GenerateConsoleCtrlEvent"]),
        with_calls(
            "block",
            "set_kill_on_close",
            &["SetInformationJobObject", "as_raw_handle", "cast"],
        ),
        with_calls(
            "block",
            "terminate",
            &["TerminateJobObject", "as_raw_handle"],
        ),
        with_calls(
            "block",
            "wait_handle",
            &["WaitForSingleObject", "as_raw_handle"],
        ),
        // `NtGetNextThread`, which windows-sys does not declare.
        with_calls("extern", "-", &["NtGetNextThread"]),
    ];
    expected.sort();
    assert_eq!(sites("crates/child-tree-windows/src/lib.rs"), expected);
    let adoption_tests = "crates/child-tree-windows/src/adoption_tests.rs";
    let mut test_sites = vec![
        with_calls(
            "block",
            "duplicate_with_access",
            &["DuplicateHandle", "GetCurrentProcess", "as_raw_handle"],
        ),
        with_calls(
            "block",
            "duplicate_with_access",
            &["OwnedHandle::from_raw_handle"],
        ),
    ];
    test_sites.sort();
    assert_eq!(sites(adoption_tests), test_sites);
    assert_no_unsafe_except(
        "crates/child-tree-windows/src",
        &["crates/child-tree-windows/src/lib.rs", adoption_tests],
    );
}

#[test]
fn child_tree_macos_keeps_unsafe_to_its_system_calls() {
    let mut expected = vec![
        with_calls(
            "block",
            "group_members",
            &[
                "libc::__error",
                "libc::proc_listpgrppids",
                "as_mut_ptr",
                "cast",
            ],
        ),
        with_calls(
            "block",
            "pid_info",
            &[
                "libc::proc_pidinfo",
                "Err",
                "Err",
                "as_mut_ptr",
                "assume_init",
                "cast",
                "into",
                "io::Error::last_os_error",
            ],
        ),
        with_calls(
            "block",
            "read_sigchld",
            &[
                "libc::sigaction",
                "Err",
                "as_mut_ptr",
                "assume_init",
                "io::Error::last_os_error",
                "ptr::null",
            ],
        ),
        with_calls(
            "block",
            "wait_exit",
            &[
                "libc::kevent",
                "libc::kqueue",
                "Err",
                "Err",
                "Ok",
                "Ok",
                "OwnedFd::from_raw_fd",
                "Some",
                "as_mut_ptr",
                "assume_init",
                "io::Error::last_os_error",
                "io::Error::last_os_error",
            ],
        ),
    ];
    expected.sort();
    assert_eq!(sites("crates/child-tree-macos/src/lib.rs"), expected);
    assert_no_unsafe_except(
        "crates/child-tree-macos/src",
        &["crates/child-tree-macos/src/lib.rs"],
    );
}

#[test]
fn the_scanner_finds_each_kind() {
    let source = "fn a() { unsafe { x() } } // unsafe { }\nunsafe extern \"C\" {}\n\
                  fn b() { let s = \"unsafe {\"; } unsafe fn c() {} unsafe impl Send for X {}";
    let path = std::env::temp_dir().join(format!("child-tree-scope-{}.rs", std::process::id()));
    fs::write(&path, source).unwrap();
    let found = sites(path.to_str().unwrap());
    fs::remove_file(&path).unwrap();
    assert_eq!(
        found,
        [
            with_calls("block", "a", &["x"]),
            site("extern", "a"),
            site("fn", "b"),
            site("impl", "c"),
        ]
    );
}

#[test]
fn the_scanner_skips_raw_literals() {
    let source = r###"fn example() {
        let _ = r"unsafe {";
        let _ = r#"embedded " unsafe { }"#;
        let _ = br##"embedded "# unsafe { }"##;
        let _ = cr#"embedded " unsafe { }"#;
        unsafe { call() }
    }"###;
    assert_eq!(
        tokens(source)
            .iter()
            .filter(|token| *token == "unsafe")
            .count(),
        1
    );
}

#[test]
fn the_scanner_distinguishes_calls_inside_a_block() {
    let original = "fn example() { unsafe { native::call(); } }";
    let changed = "fn example() { unsafe { native::call(); { extra(); } } }";
    assert_ne!(sites_in("original", original), sites_in("changed", changed));
}
