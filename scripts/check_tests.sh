#!/bin/sh
# Test-quality guard. Fails (exit 1) when any Rust source under crates/ contains:
#   1. an ignored test            (#[ignore], #[ignore = "..."], also indented)
#   2. a placeholder marker in a tests/ file (TODO, FIXME, "Disabled:")
#   3. a #[test] function without any real check: no assert*/panic!/unreachable!,
#      no .unwrap()/.expect(), no `?;`, no call to a helper named check*/verify*/
#      ensure*. A test that deliberately only checks
#      "does not panic" must say so with a line `// no-assert-ok: <reason>`.
#
# Usage:
#   scripts/check_tests.sh              scan the repository
#   scripts/check_tests.sh --self-test  prove that the scanner finds each pattern
#
# Exit codes: 0 = clean, 1 = findings, 2 = usage error or failed self-test.
set -eu

SCRIPT_DIR=$(cd "$(dirname "$0")" && pwd)

# scan ROOT: prints one "KIND file:line: text" line per finding.
scan() {
    root=$1
    [ -d "$root/crates" ] || { echo "no crates/ directory under $root" >&2; return 2; }

    # 1. ignored tests (any .rs file, any indentation, any argument form)
    find "$root/crates" -name '*.rs' -not -path '*/target/*' | sort | while IFS= read -r f; do
        grep -nE '^[[:space:]]*#\[[^]]*ignore' "$f" 2>/dev/null \
            | sed "s|^\([0-9]*\):|IGNORE $f:\1: |"
    done

    # 2. placeholder markers in tests/ directories
    find "$root/crates" -path '*/tests/*' -name '*.rs' -not -path '*/target/*' | sort | while IFS= read -r f; do
        grep -nE 'TODO|FIXME|Disabled:' "$f" 2>/dev/null \
            | sed "s|^\([0-9]*\):|MARKER $f:\1: |"
    done

    # 3. #[test] functions without a real check
    find "$root/crates" -name '*.rs' -not -path '*/target/*' | sort | while IFS= read -r f; do
        awk -v FILE="$f" '
        function strip(s) { sub(/\/\/.*$/, "", s); gsub(/^[ \t]+|[ \t]+$/, "", s); return s }
        function finish() {
            if (name != "" && !has_check) {
                printf "NOCHECK %s:%d: test %s has no real check\n", FILE, start, name
            }
            name = ""
        }
        {
            line = $0
            if (state == 0 && line ~ /^[ \t]*#\[test\]/) { pending = 1; next }
            if (state == 0 && pending && line ~ /fn [A-Za-z0-9_]+/) {
                match(line, /fn [A-Za-z0-9_]+/)
                name = substr(line, RSTART + 3, RLENGTH - 3)
                start = NR; state = 1; depth = 0; has_check = 0; code_lines = 0; seen_open = 0; pending = 0
            } else if (state == 0 && line !~ /^[ \t]*#\[/ && line !~ /^[ \t]*(\/\/|$)/) {
                pending = 0
            }
            if (state == 1) {
                body = line
                n = length(body)
                for (i = 1; i <= n; i++) {
                    c = substr(body, i, 1)
                    if (c == "{") { depth++; seen_open = 1 }
                    else if (c == "}") { depth-- }
                }
                s = strip(line)
                if (seen_open && s != "" && s != "{" && s != "}" && NR > start) code_lines++
                if (line ~ /assert|panic!|unreachable!|\.unwrap\(\)|\.expect\(|[A-Za-z0-9_)\]]\?;|(check|verify|ensure)[A-Za-z0-9_]*\(|no-assert-ok:/) has_check = 1
                if (seen_open && depth <= 0) { finish(); state = 0 }
            }
        }' "$f"
    done
}

self_test() {
    tmp=$(mktemp -d "${TMPDIR:-/tmp}/check_tests.XXXXXX")
    trap 'rm -rf "$tmp"' EXIT
    mkdir -p "$tmp/crates/demo/tests"

    cat > "$tmp/crates/demo/tests/bad.rs" <<'RS'
#[test]
#[ignore]
fn plain_ignore() { assert!(true); }

#[test]
    #[ignore = "indented with reason"]
fn indented_ignore() { assert!(true); }

#[test]
fn empty_body() {}

#[test]
fn comment_only_body() {
    // nothing here
}

#[test]
fn skip_only_stub() {
    let Some(_env) = setup() else {
        println!("skipped");
        return;
    };
}

#[test]
fn marker_body() {
    // TODO: write me
    let _x = 1;
    assert!(true);
}
RS

    cat > "$tmp/crates/demo/tests/good.rs" <<'RS'
#[test]
fn real_test() {
    let a = 1 + 1;
    assert_eq!(a, 2);
}

#[test]
fn unwrap_is_a_check() {
    let v: Result<u8, ()> = Ok(1);
    v.unwrap();
}

#[test]
fn explicit_smoke_test() {
    // no-assert-ok: only proves that the call does not panic
    let _ = 1 + 1;
}

#[test]
fn real_test_with_helper() {
    let v = vec![1, 2, 3];
    assert!(v.contains(&2));
}
RS

    out=$(scan "$tmp")
    fail=0
    for want in "IGNORE .*bad.rs:2" "IGNORE .*bad.rs:6" "MARKER .*bad.rs:" "NOCHECK .*empty_body" "NOCHECK .*comment_only_body" "NOCHECK .*skip_only_stub"; do
        if ! printf '%s\n' "$out" | grep -qE "$want"; then
            echo "SELF-TEST FAILED: scanner missed pattern: $want" >&2
            fail=1
        fi
    done
    if printf '%s\n' "$out" | grep -q 'good.rs'; then
        echo "SELF-TEST FAILED: scanner flagged a clean test (false positive)" >&2
        printf '%s\n' "$out" | grep 'good.rs' >&2
        fail=1
    fi
    if [ "$fail" -ne 0 ]; then
        exit 2
    fi
    echo "self-test passed: all forbidden patterns found, no false positives"
}

case "${1:-}" in
    --self-test) self_test; exit 0 ;;
    "") ROOT=$(cd "$SCRIPT_DIR/.." && pwd) ;;
    *) echo "usage: $0 [--self-test]" >&2; exit 2 ;;
esac

findings=$(scan "$ROOT")
if [ -n "$findings" ]; then
    printf '%s\n' "$findings"
    echo
    echo "test quality check FAILED: fix the findings above (do not ignore or stub tests)" >&2
    exit 1
fi
echo "test quality check passed"
