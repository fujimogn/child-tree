# Release checks

Set the same version in all three Cargo manifests and in the root crate's
path dependencies on the OS crates. Update `Cargo.lock` and run
`cargo test --workspace --all-features`. The README test checks version
references against Cargo's package metadata.

- Read each README as a first-time user and run its examples against the candidate.
- Keep release history and old measurements in release notes or the reference. Check that the figures and links still describe the candidate.
- Check the author and committer of each public commit with `git log --format="%h %ae %ce"`.

Push the candidate to `main` and wait for CI to pass. Check the published
README's figures and links on GitHub, then run `cargo publish --workspace`.
