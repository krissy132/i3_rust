# AGENTS.md — context for AI-assisted development

This file is the source of truth for architecture, crate boundaries, error-handling
rules, and dependency versions. Read it before writing code. Keep it up to date.

## Project

An i3-like tiling window manager written in Rust, built around two principles:

1. **Unbreakable** — a broken config can never break the session; after a crash or
   restart everything is restored; memory safety eliminates whole classes of bugs;
   the event loop survives individual faulty X11 requests.
2. **Easy to configure** — a small GUI app for editing the configuration where you
   declare what happens when a key combination is pressed.

The reference project `i3_alt/i3-next` (i3 4.25, BSD-3-Clause) is used as a
**targeted behavioral reference** (e.g. `tree_split.c`, EWMH edge cases), never as
a blueprint for structure.

## Workspace layout

```
i3_neu/
├── Cargo.toml          # workspace root, pinned dependency versions
├── AGENTS.md           # this file
├── crates/
│   ├── config/         # config model (TOML), parser, validation, fallback logic
│   ├── wm-core/        # display-server independent: window tree, split layout engine, snapshots
│   ├── protocol/       # IPC message types + (de)serialization
│   ├── wm/             # binary: x11rb event loop, EWMH, XKB grabs, crash recovery, CLI
│   └── gui/            # config editor app (egui/eframe)
```

## Crate boundaries (hard rules)

- **`wm-core` knows nothing about X11.** No `x11rb` types, no I/O. The window tree
  is an arena: `Vec<Node>` with `u32` indices as node references. No
  `Rc`/`RefCell`/lifetimes in the tree — index-based references only. `serde`
  derives are allowed on snapshot types because serialization is pure data
  transformation (no I/O); the snapshot format and its validation live here so
  they are testable without a display.
- **`config` is pure data + parsing + validation.** No I/O beyond reading/writing
  the config file through a caller-provided path. No display dependencies.
- **`protocol` defines message types** (JSON over a Unix socket is the
  transport). It also contains the small platform-independent line framing
  (`framing`) and a `cfg(unix)`-gated socket layer (`socket`: `Server`,
  `connect`, `Conn`, `default_socket_path`) so both `wm` and `gui`/CLI can
  reuse it. Types are `Serialize`/`Deserialize` and fully unit-testable on
  any platform; the socket layer compiles on Windows but is inert there.
- **`wm`** is the only crate that talks to the display server and owns the event
  loop and the crash-recovery state file (format, atomic writes, background
  writer, X-session token). **`gui`** only talks to a running WM through IPC
  and edits the config file.
- Dependencies flow one way: `gui`/`wm` → `config`/`protocol` → (nothing).
  `wm-core` and `config` must stay dependency-light.

## Error-handling rules

- **No `unwrap()` / `expect()` outside of tests.** Production code uses `?`,
  `Result`/`Option`, and typed errors via `thiserror`.
- **The event loop must never panic.** Each event is handled inside
  `std::panic::catch_unwind` (supervisor pattern). Individual X11 requests are
  checked; `BadWindow` and friends are tolerated, not fatal.
- **Atomic reload:** a config is fully parsed and validated *before* it is applied.
  On error, the previous state keeps running untouched.
- **Always starts:** fallback chain user config → last-known-good backup →
  built-in default.
- `unsafe`: ideally zero occurrences. Every occurrence must be commented and
  justified.

## Config format

TOML (not i3-like syntax) — good error positions out of the box, minimal custom
parser code, `serde` integration. Example:

```toml
[terminal]
command = "alacritty"

[[keybinding]]
keys = "Mod4+Return"
action = { type = "spawn", command = "alacritty" }
```

Source of truth is the text file (`~/.config/i3neu/config.toml` via the
`directories` crate). The GUI and a text editor edit the same file.

## State file (crash recovery)

The window tree (structure, split ratios, focus) and the session policy state
(`next_orientation`) are persisted on every layout change:

- Path: `~/.local/state/i3neu/state.json` (`ProjectDirs::state_dir()`, falling
  back to `data_local_dir()`), overridable with `--state` or
  `$I3NEU_STATE_PATH`. Tests always pass `--state` so they never touch a real
  home directory.
- Format: versioned JSON. Two versions exist:
  - **Version 1** (pre-workspaces): `{ version: 1, session_token, next_orientation, tree }`.
  - **Version 2** (workspaces): `{ version: 2, session_token, current_workspace, workspaces: HashMap<u32, TreeSnapshot>, workspace_policies: HashMap<u32, WorkspacePolicyState> }`.
    The tree snapshot is a flat arena with tagged nodes (`leaf`/`split`) and its
    own `SNAPSHOT_VERSION`. Rects and the screen area are **not** persisted;
    they are derived from the current screen on restore.
- **Migration**: On startup, `load_state` reads version 1 files and migrates them
  to version 2: the single tree becomes workspace 1, `current_workspace = 1`,
  and `next_orientation` becomes the policy for workspace 1. The migrated state
  is then validated like any version 2 file. Unknown/newer versions are rejected
  (the WM starts with an empty session, warning logged, file quarantined).
- Restore only happens on the **same X server**: a random `_I3NEU_SESSION_TOKEN`
  property on the root window scopes window ids to one server lifetime. A state
  file with a different token belongs to another server and is ignored (fresh
  tiling).
- Restoring keeps only windows that still exist (viewable, non-override-redirect
  top-levels found by `QueryTree` after `SubstructureRedirect` is installed),
  collapses now-empty splits and falls back to the first surviving window if the
  focused one disappeared. Unknown windows are inserted as normal new windows.
- Writes are asynchronous and coalesced (latest wins) on a dedicated thread:
  the event loop never blocks on disk. The temp file is `fsync`ed and
  `rename`d into place with mode `0600`; the target is always either the old or
  the new complete file.
- Persistence is never fatal: a missing/corrupt/oversized/foreign file starts an
  empty session with a warning, and corrupt files are moved to
  `state.json.corrupt`. A failed write is logged (once per failure streak) and
  the WM keeps running.

Known limitation: there is no controlled restart/shutdown IPC command yet, so
the last state is flushed on a normal process exit (drop) or written by the
asynchronous writer shortly after a change. After `kill -9`, restoration uses
whatever complete state had been written before the kill.

### Key names and keybindings

There is exactly **one** key-name → keysym table: `crates/config/src/keysym.rs`
(a keysym is a plain protocol constant, so the table is X11-free). The window
manager resolves names through it (`i3neu_wm::keysym::keysym_from_name`) and
adds one rule of its own: a *modifier* key is not accepted as the key of a
combination. Because `config --check` and the grab path share that one table,
a name that validates can always be grabbed. `config --check` accepts
`--config <path>` so a candidate file can be checked without touching the
user's real config.

Keycodes are never hard-coded — they are read from the server's keyboard
mapping at runtime (and re-read on `MappingNotify`), and each binding is
grabbed for every lock-key combination. Grabs live on the root window with
`GrabMode::ASYNC` for pointer and keyboard; each `GrabKey` is checked, so a
`BadAccess` (another client holds the key) is logged and disables exactly one
binding instead of failing the WM. Re-grabbing computes the delta between the
previous and the new grab plan: new combinations are grabbed first, then stale
combinations are released. Combinations that stay bound are never ungrabbed,
so no key press is lost during a reload.

A reload has two entry points — a `reload` keybinding and an IPC `reload`
request — and both funnel through `state::reload_from_disk`, which parses &&
validates and only then publishes the new config on a shared `ReloadSignal`
(generation counter). The IPC thread wakes the blocking event loop through a
Unix socket pair so the grabs are rebuilt immediately (a polling fallback
covers non-Unix platforms). An invalid config publishes nothing, so the old
grabs stay active.

`workspace` and `toggle_float` are **not implemented** (single workspace, no
floating): each key press logs "not implemented yet". Nothing about them is
faked. Everything else — `spawn`, `exec`, `focus`, `move`, `resize`, `kill`,
`reload` — runs on the real session, re-tiles and sets the input focus.

## Dependency versions

Pinned in the workspace `Cargo.toml`; verified against crates.io on 2026-12-09.
**No unpinned `*` dependencies. Re-verify before starting a new phase.**

| Crate | Version | Purpose |
|---|---|---|
| `x11rb` | 0.14.0 | X11 protocol (pure Rust, no libX11/XCB at runtime) |
| `xkeysym` | 0.2.1 | raw X11 keysym values (a `keysymdef.h` mirror): the `config` key-name table prints names, `wm` classifies modifier/lock keys |
| `libc` | 0.2.191 | `poll(2)` in the event loop (X11 fd + IPC wakeup socket) |
| `serde` | 1.0.230 | serialization (snapshots, state file, IPC) |
| `serde_json` | 1.0.157 | IPC messages + state file |
| `toml` | 1.2.3 | config parsing |
| `thiserror` | 2.0.21 | error types |
| `clap` | 4.6.10 | CLI |
| `egui` / `eframe` | 0.38.0 | GUI |
| `tracing` / `tracing-subscriber` | 0.1.44 / 0.3.23 | logging |
| `directories` | 6.0.0 | XDG config and state paths |
| `proptest` | 1.12.0 | property tests |

Note: features on top of these versions are scoped to where they are needed:
`x11rb`'s `xtest` (used by the keybinding integration tests to inject real key
presses) is enabled as a **dev-dependency only**, so a `cargo build --release`
never compiles it; `xkb` (lock-state queries in the tests) is a normal
dependency.

Note: `egui`/`eframe` are the planned GUI stack (phase 3). They are **not**
declared as workspace dependencies while `crates/gui` is still a placeholder:
an unused dependency makes every `cargo build`/`clippy` run warn, and warnings
must be fixed at the cause, never suppressed. Add them back (pinned, see the
table above) when the GUI crate actually uses them.

## Standard commands

```sh
cargo test --workspace
cargo clippy --workspace -- -D warnings   # must stay clean
cargo fmt --all
```

The full quality gate — identical locally and in CI — is `scripts/check.sh`:

```sh
cargo fmt --all -- --check
cargo test --workspace --no-run
cargo test --workspace        # two independent full runs
cargo test --workspace
cargo build --workspace --release
cargo clippy --workspace --all-targets --all-features -- -D warnings
```

Every gate must pass; none may be skipped. The X11 integration tests (real
Xvfb, real WM, real `xterm` clients) are **mandatory** on platforms that
support X11 — a missing or broken X environment fails them with the exact
cause. Only the Windows dev box (no X11 support at all) skips them, and that
skip prints a loud, grep-able marker that `scripts/check.sh` and CI treat as
an incomplete run.

## Testing strategy

- Unit tests in every crate; write them first (red), then implement (green).
- Property tests (proptest) for config validation and layout invariants
  (e.g. no window loses its geometry, no cycles in the tree). Snapshot
  roundtrips and missing-window recovery are property-tested in `wm-core`.
- Fuzzing (`cargo-fuzz`) on the TOML parser and config validation (nightly tool).
- Integration tests under Xvfb (not available on the Windows dev box; the `wm`
  crate must still `cargo check`/`clippy` cleanly there — and the X11 tests
  must only ever *skip* there, never on a supported platform).
- Crash recovery is tested end-to-end against a real Xvfb: real windows are
  tiled, the WM is `kill -9`ed, and a new WM must restore structure, ratios
  and focus on the same server (`crates/wm/tests/persistence.rs`). Corrupt,
  foreign-token and unwritable state files are covered there and in
  `robustness.rs`; state-file atomicity, size limits and quarantine are unit-
  tested in `crates/wm/src/persist.rs`.
- Keybindings are tested end-to-end with **real key presses**: the XTEST
  extension injects them into a real Xvfb, the real WM binary is grabbed on
  the root window, and the test verifies the effect over X11 or on the
  filesystem (`crates/wm/tests/keybindings.rs`). A keybinding that only
  unit-tests its matching logic is not covered.

## Working agreement

1. Context file first: this file, then code.
2. Types and traits before implementations: write public signatures, review, then
   implement.
3. Tests as guardrails.
4. One task at a time, one crate per session; long contexts degrade quality.
5. Keep phases small: every step ends with green tests.