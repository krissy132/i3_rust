#!/bin/sh
# Reproducible local check — the same gates CI runs, in the same order:
#
#   0. required test binaries (Xvfb, xterm) are present
#   1. test quality:          scripts/check_tests.sh
#   2. formatting:            cargo fmt --all -- --check
#   3. compile everything:    cargo test --workspace --no-run
#   4. the full test suite:   cargo test --workspace        (run 1 of 2)
#   5. the full test suite:   cargo test --workspace        (run 2 of 2)
#   6. the release build:     cargo build --workspace --release
#   7. installer tests:       scripts/test_install.sh
#   8. clippy:                cargo clippy --workspace --all-targets --all-features -- -D warnings
#
# Rules enforced here:
#   - Any failing gate aborts the run with a non-zero exit code.
#   - The two full test runs are independent cargo invocations, clearly
#     labelled, and no test run may be silently skipped: if a run's output
#     contains the X11 skip marker (only ever printed on platforms where
#     X11 is unsupported, e.g. Windows) or the permission-test skip marker
#     (only ever printed when running as root, where permission scenarios
#     cannot be exercised), the run fails — a skipped integration test must
#     never look like a passed one.
#   - No warnings are suppressed anywhere; failures are fixed at the cause.
#   - Unique log directory per invocation to avoid collisions in parallel runs.
#   - Logs are preserved on failure for diagnosis; cleaned up only on full success.
#
# Run from anywhere: the script cds to the workspace root itself.
set -eu

cd "$(dirname "$0")/.."

# Unique log directory for this check run: timestamp + PID + random suffix
# Unique log directory per check run: timestamp + PID + a POSIX-portable
# random suffix. `$RANDOM` is a bash extension while this script is `#!/bin/sh`
# (dash on Debian) — using it aborted the whole gate before gate 0 even ran.
RANDOM_SUFFIX=$(od -An -N2 -tu2 /dev/urandom 2>/dev/null | tr -d ' \n')
[ -n "$RANDOM_SUFFIX" ] || RANDOM_SUFFIX="$$"
LOGDIR="${TMPDIR:-/tmp}/i3neu-check-$(date +%s)-$$-${RANDOM_SUFFIX}"
mkdir -p "$LOGDIR"
echo "Log directory: $LOGDIR"

# Cleanup function: remove log dir on success, preserve on failure
cleanup_on_success() {
    rm -rf "$LOGDIR"
}
trap 'echo "Check failed; logs preserved in $LOGDIR" >&2' EXIT

# ---------------------------------------------------------------------------
# 0. Test dependencies the gates below depend on.
# ---------------------------------------------------------------------------
echo "== 0/6 required test binaries"
missing=""
command -v Xvfb >/dev/null 2>&1 || missing="$missing Xvfb (apt-get install xvfb)"
command -v xterm >/dev/null 2>&1 || missing="$missing xterm (apt-get install xterm)"
if [ -n "$missing" ]; then
    echo "error: required test tools are missing:$missing" >&2
    echo "       the X11 integration tests cannot run without them" >&2
    exit 1
fi
echo "Xvfb and xterm found: $(command -v Xvfb), $(command -v xterm)"

# ---------------------------------------------------------------------------
# One full test run, captured, labelled, and checked for silent skips.
# ---------------------------------------------------------------------------
run_test_suite() {
    label="$1"   # e.g. "run 1 of 2"
    log="$2"
    echo "== full workspace test suite ($label)"
    if cargo test --workspace >"$log" 2>&1; then
        cat "$log"
    else
        cat "$log"
        echo "error: the workspace test suite failed ($label)" >&2
        exit 1
    fi
    # A skipped X11 test is not a passed integration test.
    if grep -q "X11-TESTS-SKIPPED" "$log"; then
        echo "error: the test run ($label) skipped X11 tests" >&2
        echo "       (that only happens on platforms without X11 support;" >&2
        echo "        CI and any supported platform must run them for real)" >&2
        exit 1
    fi
    # Permission scenarios cannot be exercised as root; report it instead of
    # half-testing the socket safety guarantees.
    if grep -q "PERMISSION-TEST-SKIPPED" "$log"; then
        echo "error: the test run ($label) skipped the permission tests" >&2
        echo "       (running as root bypasses file permissions; re-run as a" >&2
        echo "        normal user so the socket safety cases are actually tested)" >&2
        exit 1
    fi
}

echo "== 1/7 scripts/check_tests.sh"
./scripts/check_tests.sh

echo "== 2/7 cargo fmt --all -- --check"
cargo fmt --all -- --check

echo "== 3/7 cargo test --workspace --locked --no-run"
cargo test --workspace --locked --no-run

run_test_suite "run 1 of 2 (independent)" "$LOGDIR/test-run-1.log"

run_test_suite "run 2 of 2 (independent)" "$LOGDIR/test-run-2.log"

echo "== 6/8 cargo build --workspace --locked --release"
cargo build --workspace --locked --release

echo "== 7/8 scripts/test_install.sh"
./scripts/test_install.sh

echo "== 8/8 cargo clippy --workspace --locked --all-targets --all-features -- -D warnings"
# --all-features includes the wm crate's test-only hooks: they must compile
# cleanly too (they are what the integration tests are built with).
cargo clippy --workspace --locked --all-targets --all-features -- -D warnings

# All gates passed: clean up logs and exit successfully
cleanup_on_success
trap - EXIT
echo "all checks passed"