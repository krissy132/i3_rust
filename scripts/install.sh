#!/bin/sh
# Install the i3neu binaries into a bin directory.
#
#   scripts/install.sh                      # release binaries into /usr/local/bin
#   scripts/install.sh --prefix ~/.local    # release binaries into ~/.local/bin
#   scripts/install.sh --profile debug       # use the current debug build
#   scripts/install.sh --dry-run            # only report what would be done
#   scripts/install.sh --force              # overwrite foreign binaries
#
# The three binaries are installed together and belong together:
#
#   i3neu-wm   the window manager (and the `status` / `reload` / `config check` client)
#   i3neu-gui  the configuration editor itself
#   config     the terminal command that starts that very editor (see
#              crates/gui/src/bin/config.rs) — the command the default
#              Mod4+Shift+c keybinding runs, so the shortcut and `config`
#              always open the same program.
#
# Both entry points resolve the editor next to themselves first, so one install
# step for all three is what makes `config` and the shortcut behave identically.
#
# An existing binary of another project is never overwritten silently: `config`
# is a common short name, so a foreign `config` stops the install (unless
# --force, or unless the file is byte-identical to the one being installed).
# The other two binaries are updated in place when a newer i3neu version is
# installed; only `config` gets the explicit opt-in.
set -eu

SCRIPT_DIR=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$SCRIPT_DIR/.." && pwd)

PREFIX="${PREFIX:-/usr/local}"
PROFILE=release
FORCE=0
DRY_RUN=0

usage() {
    # The leading comment block of this script, without the shebang and the '# '.
    awk 'NR > 1 { if ($0 !~ /^#/) exit; sub(/^# ?/, ""); print }' "$0"
}

while [ $# -gt 0 ]; do
    case "$1" in
        --prefix)
            [ $# -ge 2 ] || { echo "install: --prefix needs a directory" >&2; exit 2; }
            PREFIX=$2
            shift 2
            ;;
        --prefix=*)
            PREFIX=${1#--prefix=}
            shift
            ;;
        --profile)
            [ $# -ge 2 ] || { echo "install: --profile needs debug or release" >&2; exit 2; }
            PROFILE=$2
            shift 2
            ;;
        --profile=*)
            PROFILE=${1#--profile=}
            shift
            ;;
        --force|-f)
            FORCE=1
            shift
            ;;
        --dry-run|-n)
            DRY_RUN=1
            shift
            ;;
        --help|-h)
            usage
            exit 0
            ;;
        *)
            echo "install: unknown option '$1' (try --help)" >&2
            exit 2
            ;;
    esac
done

case "$PROFILE" in
    debug|release) ;;
    *) echo "install: --profile must be 'debug' or 'release', not '$PROFILE'" >&2; exit 2 ;;
esac

# A leading `~/` (or a bare `~`) is expanded, so `--prefix ~/bin` works without
# the caller quoting it.
case "$PREFIX" in
    "~") PREFIX="${HOME:-}" ;;
    "~/"*) PREFIX="${HOME:-}${PREFIX#?}" ;;
esac

if [ -z "$PREFIX" ]; then
    echo "install: --prefix must not be empty" >&2
    exit 2
fi
if [ -e "$PREFIX" ] && [ ! -d "$PREFIX" ]; then
    echo "install: --prefix '$PREFIX' exists and is not a directory" >&2
    exit 2
fi

# A --prefix that already ends in /bin names the bin directory itself; otherwise
# the bin directory is <prefix>/bin (the usual layout for a prefix).
case "$PREFIX" in
    */bin) BIN_DIR=$PREFIX ;;
    *) BIN_DIR=${PREFIX%/}/bin ;;
esac

BINARIES="i3neu-wm i3neu-gui config"

echo "installing i3neu binaries from ${ROOT}/target/${PROFILE}"
echo "  into ${BIN_DIR}"
if [ "$DRY_RUN" -eq 1 ]; then
    echo "  dry run: no files or directories will be created, copied or removed"
fi

# 1. The build must be there: installing only copies, it never builds silently.
for binary in $BINARIES; do
    if [ ! -f "${ROOT}/target/${PROFILE}/${binary}" ]; then
        echo "install: ${ROOT}/target/${PROFILE}/${binary} does not exist." >&2
        echo "        run 'cargo build --workspace --release' (or pass --profile debug)" >&2
        exit 1
    fi
done

# 2. The target directory must be creatable (or already there and writable).
#    Without write permission the install would fail halfway, so a real
#    install checks it up front with an actionable message.
#
#    A dry run creates nothing and writes nothing, so it never turns a
#    permission problem into an error: a target directory that does not
#    exist yet has no permissions to check at all, and failing there made
#    every dry run with a fresh prefix fail. An existing but read-only
#    target is reported as a warning — the real install would fail on it,
#    and the dry run says so without stopping.
if [ ! -d "$BIN_DIR" ]; then
    if [ "$DRY_RUN" -eq 1 ]; then
        echo "  (dry run: would create ${BIN_DIR})"
    elif ! mkdir -p "$BIN_DIR" 2>/dev/null; then
        echo "install: cannot create ${BIN_DIR}: permission denied?" >&2
        echo "        Choose a writable prefix, for example --prefix ~/.local" >&2
        exit 1
    fi
fi
if [ -d "$BIN_DIR" ] && [ ! -w "$BIN_DIR" ]; then
    if [ "$DRY_RUN" -eq 1 ]; then
        echo "  warning: ${BIN_DIR} is not writable; the real install would fail here." >&2
    else
        echo "install: ${BIN_DIR} is not writable; the install would fail." >&2
        echo "        Choose a writable prefix, for example --prefix ~/.local" >&2
        exit 1
    fi
fi

# 3. A foreign binary already at the target path is never overwritten
#    silently. `config` is the risky one (a common short name); the other
#    i3neu binaries are updated in place.
conflict=""
for binary in $BINARIES; do
    target="${BIN_DIR}/${binary}"
    if [ -e "$target" ] && [ ! -f "$target" ]; then
        echo "install: ${target} is not a regular file; refusing to touch it" >&2
        exit 1
    fi
    if [ -f "$target" ] && ! cmp -s "${ROOT}/target/${PROFILE}/${binary}" "$target"; then
        if [ "$binary" = "config" ] && [ "$FORCE" -eq 0 ]; then
            conflict="$target"
            break
        fi
        if [ "$binary" != "config" ]; then
            if [ "$DRY_RUN" -eq 1 ]; then
                echo "  would update ${target} (already installed)"
            else
                echo "  updating ${target} (already installed)"
            fi
        fi
    fi
done
if [ -n "$conflict" ]; then
    echo "install: ${conflict} already exists and is not the i3neu binary." >&2
    echo "        It would be overwritten without your say-so. Choose one:" >&2
    echo "          scripts/install.sh --force            # overwrite it"
    echo "          scripts/install.sh --prefix ~/.local  # install into your own bin dir"
    echo "          (or remove/rename the foreign file first)" >&2
    exit 1
fi

# 4. Install: copy, then set the mode explicitly (no reliance on the caller's umask).
install_one() {
    source=$1
    target=$2
    if [ "$DRY_RUN" -eq 1 ]; then
        echo "  would install ${source} -> ${target}"
        return 0
    fi
    tmp="${target}.i3neu-install.$$"
    rm -f "$tmp"
    cp "$source" "$tmp"
    chmod 755 "$tmp"
    mv "$tmp" "$target"
    echo "  installed ${target}"
}

for binary in $BINARIES; do
    install_one "${ROOT}/target/${PROFILE}/${binary}" "${BIN_DIR}/${binary}"
done

if [ "$DRY_RUN" -eq 1 ]; then
    echo
    echo "dry run complete: no files or directories were changed."
    exit 0
fi

# 5. A binary nobody can find is not installed: check PATH once and say so.
case ":${PATH:-}:" in
    *":${BIN_DIR}:"*) ;;
    *)
        echo
        echo "install: ${BIN_DIR} is not in PATH."
        echo "        Add it (for example 'export PATH=\"${BIN_DIR}:\$PATH\"') before"
        echo "        running 'config' or the Mod4+Shift+c shortcut, which runs that"
        echo "        command through the PATH the window manager inherited."
        ;;
esac

echo
echo "done. You can now run:"
echo "  config            # open the configuration editor"
echo "  i3neu-wm          # start the window manager (Super+Shift+C also opens the editor)"
