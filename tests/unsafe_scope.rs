//! The places where the workspace uses `unsafe`, read from the sources and
//! compared with the list below. child-tree itself forbids `unsafe`; the OS
//! crates keep it to the system calls behind their safe functions. A new
//! `unsafe` fails this test until the list is changed on purpose.
//!
//! The test reads the OS crates through the workspace, so it is left out of
//! the published package.

use std::{fs, path::Path};

/// A file of the workspace, with line ends as in the repository whatever
/// the checkout made of them.
fn read(path: &str) -> String {
    fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(path))
        .unwrap_or_else(|error| panic!("{path}: {error}"))
        .replace("\r\n", "\n")
}

/// One use of `unsafe`: the kind and the function it sits in.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Site {
    kind: &'static str,
    function: String,
}

fn site(kind: &'static str, function: &str) -> Site {
    Site {
        kind,
        function: function.to_owned(),
    }
}

/// Every `unsafe` keyword outside comments and strings, with the kind it
/// introduces (`block`, `fn`, `extern`, `impl` or `trait`) and the name of
/// the last `fn` seen before it (`-` before any), sorted.
fn sites(path: &str) -> Vec<Site> {
    let source = read(path);
    let tokens = tokens(&source);
    let mut function = String::from("-");
    let mut found = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        let next = tokens.get(index + 1).map_or("", String::as_str);
        match token.as_str() {
            "fn" => function = next.to_owned(),
            "unsafe" => found.push(Site {
                kind: match next {
                    "{" => "block",
                    "fn" => "fn",
                    "extern" => "extern",
                    "impl" => "impl",
                    "trait" => "trait",
                    other => panic!("{path}: unexpected `unsafe {other}`"),
                },
                function: function.clone(),
            }),
            _ => {}
        }
    }
    found.sort();
    found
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

#[test]
fn child_tree_has_no_unsafe_and_forbids_it() {
    for path in [
        "src/lib.rs",
        "src/unix.rs",
        "src/windows.rs",
        "src/linux_sys.rs",
        "src/tokio.rs",
    ] {
        assert_eq!(sites(path), [], "{path}");
    }
    let lib = read("src/lib.rs");
    assert!(lib.contains("#![forbid(unsafe_code)]"));
    let manifest = read("Cargo.toml");
    assert!(manifest.contains("[lints.rust]\nunsafe_code = \"forbid\""));
}

#[test]
fn every_source_file_of_child_tree_is_checked() {
    let mut files: Vec<String> = fs::read_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("src"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    files.sort();
    assert_eq!(
        files,
        [
            "lib.rs",
            "linux_sys.rs",
            "tokio.rs",
            "unix.rs",
            "windows.rs"
        ]
    );
}

#[test]
fn child_tree_windows_keeps_unsafe_to_its_system_calls() {
    let mut expected = vec![
        site("block", "adopt_raw"),
        site("block", "contains_raw"),
        site("block", "counts"),
        site("block", "new_kill_on_close"),
        site("block", "send_ctrl_break"),
        site("block", "set_kill_on_close"),
        site("block", "terminate"),
        site("block", "wait_raw"),
        // `NtGetNextThread`, which windows-sys does not declare.
        site("extern", "-"),
    ];
    expected.sort();
    assert_eq!(sites("crates/child-tree-windows/src/lib.rs"), expected);
}

#[test]
fn child_tree_macos_keeps_unsafe_to_its_system_calls() {
    let mut expected = vec![
        site("block", "group_members"),
        site("block", "pid_info"),
        site("block", "read_sigchld"),
        site("block", "wait_exit"),
    ];
    expected.sort();
    assert_eq!(sites("crates/child-tree-macos/src/lib.rs"), expected);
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
            site("block", "a"),
            site("extern", "a"),
            site("fn", "b"),
            site("impl", "c"),
        ]
    );
}
