#!/bin/sh
set -eu

for crate in child-tree-macos child-tree-windows; do
    files=$(cargo package --locked --list -p "$crate" "$@")
    for license in LICENSE-MIT LICENSE-APACHE; do
        if ! printf '%s\n' "$files" | grep -Fxq "$license"; then
            printf '%s: %s is missing from the package\n' "$crate" "$license" >&2
            exit 1
        fi
        cmp "$license" "crates/$crate/$license"
    done
done
