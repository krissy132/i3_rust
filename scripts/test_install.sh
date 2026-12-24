#!/bin/sh
# Automated tests for scripts/install.sh.
#
# All tests run in isolated temporary directories and never touch real
# system files. The real release binary is never moved, modified or deleted.
# Run with: sh scripts/test_install.sh

set -eu

SCRIPT_DIR=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$SCRIPT_DIR/.." && pwd)

PASS=0
FAIL=0

# ---------------------------------------------------------------------------
# Central cleanup: every temp dir created by mkdtemp is registered here and
# removed on EXIT, no matter how the script ends (success, failure, signal).
# ---------------------------------------------------------------------------
CLEANUP_DIRS=""

cleanup() {
    for d in $CLEANUP_DIRS; do
        [ -n "$d" ] && rm -rf "$d" 2>/dev/null || true
    done
}
trap cleanup EXIT INT TERM HUP

mkdtemp() {
    d=$(mktemp -d "${TMPDIR:-/tmp}/install-test.XXXXXX")
    CLEANUP_DIRS="$CLEANUP_DIRS $d"
    echo "$d"
}

assert_eq() {
    if [ "$1" = "$2" ]; then
        PASS=$((PASS + 1))
    else
        FAIL=$((FAIL + 1))
        echo "FAIL: expected '$2', got '$1'"
    fi
}

assert_exists() {
    if [ -e "$1" ]; then
        PASS=$((PASS + 1))
    else
        FAIL=$((FAIL + 1))
        echo "FAIL: expected '$1' to exist"
    fi
}

assert_not_exists() {
    if [ ! -e "$1" ]; then
        PASS=$((PASS + 1))
    else
        FAIL=$((FAIL + 1))
        echo "FAIL: expected '$1' to not exist"
    fi
}

# Build the WM binary first so the installer has something to install.
echo "== Building release binary =="
(cd "$ROOT" && cargo build --workspace --release --quiet 2>&1) || {
    echo "FAIL: could not build release binary"
    exit 1
}

REAL_BINARY="$ROOT/target/release/i3neu-wm"
if [ ! -x "$REAL_BINARY" ]; then
    echo "FAIL: release binary not found at $REAL_BINARY"
    exit 1
fi

# Create an isolated source directory with an artificial test binary.
# Tests use I3NEU_INSTALL_SOURCE_DIR to point the installer at this dir
# instead of the real build output, so real artifacts are never touched.
SRC_DIR=$(mkdtemp)
cp "$REAL_BINARY" "$SRC_DIR/i3neu-wm"
chmod 755 "$SRC_DIR/i3neu-wm"

install_with() {
    # $1 = prefix, rest = installer args
    prefix=$1
    shift
    I3NEU_INSTALL_SOURCE_DIR="$SRC_DIR" sh "$SCRIPT_DIR/install.sh" --prefix "$prefix" "$@" >/dev/null 2>&1
}

# ---------------------------------------------------------------------------
# Test A: Successful installation
# ---------------------------------------------------------------------------
echo "== Test A: Successful installation =="
PREFIX_A=$(mkdtemp)

install_with "$PREFIX_A"
RC=$?
assert_eq "$RC" 0

install_with "$PREFIX_A" --dry-run
RC=$?
assert_eq "$RC" 0

assert_exists "$PREFIX_A/bin/i3neu-wm"
assert_eq "$(stat -c '%a' "$PREFIX_A/bin/i3neu-wm")" "755"

# ---------------------------------------------------------------------------
# Test B: Missing binary (isolated, never touches the real binary)
# ---------------------------------------------------------------------------
echo "== Test B: Missing binary =="
# Source directory without any binary: the installer must fail.
EMPTY_SRC=$(mkdtemp)

set +e
I3NEU_INSTALL_SOURCE_DIR="$EMPTY_SRC" sh "$SCRIPT_DIR/install.sh" --prefix "$PREFIX_A" >/dev/null 2>&1
RC=$?
set -e

assert_eq "$RC" 1

# ---------------------------------------------------------------------------
# Test C: Missing source files (source directory does not exist)
# ---------------------------------------------------------------------------
echo "== Test C: Missing source files =="
set +e
I3NEU_INSTALL_SOURCE_DIR="/nonexistent/install/source" sh "$SCRIPT_DIR/install.sh" --prefix "$PREFIX_A" >/dev/null 2>&1
RC=$?
set -e

assert_eq "$RC" 1

# ---------------------------------------------------------------------------
# Test D: Existing foreign binary preserved (no overwrite without --force)
# ---------------------------------------------------------------------------
echo "== Test D: Existing foreign binary preserved =="
PREFIX_D=$(mkdtemp)
mkdir -p "$PREFIX_D/bin"
echo "foreign binary content" > "$PREFIX_D/bin/i3neu-wm"

set +e
install_with "$PREFIX_D"
RC=$?
set -e

assert_eq "$RC" 1
assert_eq "$(cat "$PREFIX_D/bin/i3neu-wm")" "foreign binary content"

# ---------------------------------------------------------------------------
# Test E: Repeated installation (idempotent)
# ---------------------------------------------------------------------------
echo "== Test E: Repeated installation =="
PREFIX_E=$(mkdtemp)

install_with "$PREFIX_E"
assert_eq "$?" 0
assert_exists "$PREFIX_E/bin/i3neu-wm"

install_with "$PREFIX_E"
assert_eq "$?" 0
assert_exists "$PREFIX_E/bin/i3neu-wm"

# ---------------------------------------------------------------------------
# Test F: Error paths
# ---------------------------------------------------------------------------
echo "== Test F: Error paths =="
PREFIX_F=$(mkdtemp)

# Invalid --profile
set +e
sh "$SCRIPT_DIR/install.sh" --profile invalid >/dev/null 2>&1
RC=$?
set -e
assert_eq "$RC" 2

# Unknown option
set +e
sh "$SCRIPT_DIR/install.sh" --bogus >/dev/null 2>&1
RC=$?
set -e
assert_eq "$RC" 2

# Read-only prefix directory
RO_DIR="$PREFIX_F/readonly"
mkdir -p "$RO_DIR"
chmod 0 "$RO_DIR"
set +e
sh "$SCRIPT_DIR/install.sh" --prefix "$RO_DIR" >/dev/null 2>&1
RC=$?
set -e
assert_eq "$RC" 1
chmod 755 "$RO_DIR"

# ---------------------------------------------------------------------------
# Summary
# ---------------------------------------------------------------------------
echo ""
echo "========================================"
echo " Installer test results"
echo "========================================"
echo "PASS: $PASS"
echo "FAIL: $FAIL"
echo "========================================"

if [ "$FAIL" -gt 0 ]; then
    exit 1
fi

echo "All installer tests passed."
exit 0
