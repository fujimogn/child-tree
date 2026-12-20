use std::{fs, io, path::Path};

#[test]
fn readmes_follow_cargo_versions() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let dependency = concat!(
        env!("CARGO_PKG_VERSION_MAJOR"),
        ".",
        env!("CARGO_PKG_VERSION_MINOR")
    );
    let msrv = format!("Rust {} or later.", env!("CARGO_PKG_RUST_VERSION"));
    for file in [
        "README.md",
        "crates/child-tree-macos/README.md",
        "crates/child-tree-windows/README.md",
    ] {
        let text = match fs::read_to_string(root.join(file)) {
            Ok(text) => text,
            // The published root package omits the two subcrate directories.
            Err(error) if file != "README.md" && error.kind() == io::ErrorKind::NotFound => {
                continue;
            }
            Err(error) => panic!("{file}: cannot read README: {error}"),
        };
        let mut checked_dependency = false;
        let mut checked_msrv = false;
        for (index, line) in text.lines().enumerate() {
            let number = index + 1;
            if file == "README.md" {
                if let Some(version) = line.strip_prefix("cargo add child-tree@") {
                    assert_eq!(
                        version.split_whitespace().next(),
                        Some(dependency),
                        "{file}:{number}: use child-tree@{dependency} to match Cargo.toml",
                    );
                    checked_dependency = true;
                }
                if line.strip_prefix("Rust ").is_some_and(|text| {
                    text.starts_with(|character: char| character.is_ascii_digit())
                }) {
                    assert_eq!(
                        line, msrv,
                        "{file}:{number}: use {msrv:?} to match Cargo.toml"
                    );
                    checked_msrv = true;
                    continue;
                }
            }
            for token in line.split(|c: char| !c.is_ascii_digit() && c != '.') {
                let version = token.trim_matches('.');
                let fixed = version.bytes().filter(|&byte| byte == b'.').count() == 2
                    && version.split('.').all(|part| !part.is_empty());
                assert!(
                    !fixed,
                    "{file}:{number}: fixed version {version} in {line:?}; use HEAD in the link or move release-specific text to the release notes",
                );
            }
        }
        if file == "README.md" {
            assert!(
                checked_dependency,
                "{file}: add 'cargo add child-tree@{dependency}' to Quick start"
            );
            assert!(checked_msrv, "{file}: add {msrv:?} to Quick start");
        }
    }
}
