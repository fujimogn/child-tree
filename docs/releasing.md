# Release checks

Run `cargo test --workspace --all-features` before tagging. The README test
checks version references against Cargo's package metadata.

- Read each README as a first-time user and run its examples against the candidate.
- Keep release history and old measurements in release notes or the reference. Check that the figures and links still describe the candidate.
- Check the author and committer of each public commit with `git log --format="%h %ae %ce"`.
