#!/bin/sh
# Reproducible local check — the same gates CI runs:
#   1. formatting
#   2. compile everything, including all test targets
#   3. the full test suite
#   4. clippy with warnings as errors
# Run from anywhere: the script cds to the workspace root itself.
set -eu

cd "$(dirname "$0")/.."

echo "== cargo fmt --all -- --check"
cargo fmt --all -- --check

echo "== cargo test --workspace --no-run"
cargo test --workspace --no-run

echo "== cargo test --workspace"
cargo test --workspace

echo "== cargo clippy --workspace --all-targets -- -D warnings"
cargo clippy --workspace --all-targets -- -D warnings

echo "all checks passed"