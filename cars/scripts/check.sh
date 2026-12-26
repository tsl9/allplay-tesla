#!/usr/bin/env bash
set -euo pipefail

usage() {
    echo "usage: scripts/check.sh [-p <crate>]" >&2
    exit 2
}

scope=(--workspace)
while getopts "p:h" option; do
    case "$option" in
        p) scope=(-p "$OPTARG") ;;
        *) usage ;;
    esac
done
shift $((OPTIND - 1))
[ "$#" -eq 0 ] || usage

cd "$(dirname "$0")/.."

if [ "${scope[0]}" = "--workspace" ]; then
    cargo fmt --all --check
else
    cargo fmt "${scope[@]}" --check
fi
cargo clippy "${scope[@]}" --all-targets -- -D warnings
cargo test "${scope[@]}"
