#!/usr/bin/env bash
set -euo pipefail

scratch=${RUNNER_TEMP:-"$PWD/target"}
mkdir -p "$scratch"
work=$(mktemp -d "$scratch/child-tree-mono-watch.XXXXXX")
export CARGO_TARGET_DIR="$work/target"
export CARGO_PROFILE_RELEASE_DEBUG=1 CARGO_PROFILE_RELEASE_STRIP=none
own=tree_api,child-tree,child-tree-windows,child-tree-macos
cargo install --locked --debug --version "$MONO_WATCH_VERSION" --root "$work/tools" mono-watch >&2
mono_watch="$work/tools/bin/mono-watch"

build() {
    cargo build --manifest-path "$1" --locked --release -p child-tree --features tokio --example tree_api >&2
}

build Cargo.toml
cp "$CARGO_TARGET_DIR/release/examples/tree_api" "$work/current"
printf 'Current binary\n\n```text\n'
"$mono_watch" show "$work/current" --own-crates "$own" --scope own
printf '```\n\n'

base=refs/heads/main
if [[ ${GITHUB_REF:-} == refs/heads/main && ${PREVIOUS_SHA:-} =~ ^[0-9a-f]{40}$ &&
    $PREVIOUS_SHA != 0000000000000000000000000000000000000000 ]]; then
    base=$PREVIOUS_SHA
fi
git fetch --depth=1 --no-tags origin "$base" >&2
mkdir "$work/base"
# Keep fresh mtimes so Cargo cannot reuse the current build for this source.
git archive FETCH_HEAD | tar -xm -C "$work/base"
cp examples/tree_api.rs "$work/base/examples/tree_api.rs"
build "$work/base/Cargo.toml"
printf 'Change from `%s`\n\n```text\n' "$(git rev-parse --short FETCH_HEAD)"
"$mono_watch" diff "$CARGO_TARGET_DIR/release/examples/tree_api" "$work/current" --own-crates "$own" --scope own
printf '```\n'
