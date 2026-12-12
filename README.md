# i3-rust

An i3-like tiling window manager written in Rust, built around two principles:

1. **Unbreakable** — a broken config can never break your session. After a crash
   or restart everything is restored, memory safety eliminates whole classes of
   bugs, and the event loop survives individual faulty X11 requests.
2. **Easy to configure** — a small GUI app lets you edit the configuration by
   declaring what should happen when a key combination is pressed.

> **Watermark / license attribution:** This project is inspired by
> [i3](https://github.com/i3/i3), an excellent tiling window manager. The
> behavioral reference material used during development comes from i3, which is
> Copyright © 2009 Michael Stapelberg and contributors, distributed under the
> BSD 3-Clause License. This project's own code is licensed under the MIT
> License (see [LICENSE](LICENSE)). No code is copied verbatim from i3.

## Status

Workspaces (multi-workspace tiling with crash recovery across workspaces) are
implemented. The layout engine, config model, IPC protocol, X11 backend,
keybindings and crash recovery are tested; the GUI is still work in progress.

Crash recovery is real, not a plan: the WM persists the window tree on every
layout change and, after a `kill -9` or restart on the **same X server**,
restores the tiling structure, split ratios, focus and the windows that are
still alive. Windows closed while the WM was down are dropped; windows mapped
while it was down are adopted. On a different X server the old state is ignored
(window ids are not portable), and a missing, corrupt or unwritable state file
only means an empty session — startup is never blocked.

Current limitation: there is no controlled restart/shutdown IPC command yet.
The background writer coalesces changes and flushes a pending state on a normal
process exit, so after `kill -9` the restored state is the last complete state
that reached disk.

## Features

- Tiling window management with a fully index-based, testable layout engine
  (`wm-core`, no X11 dependencies)
- TOML configuration with atomic reload, validation, and a fallback chain
  (user config → last-known-good backup → built-in default) — *it always starts*
- Crash recovery: versioned window-tree snapshots persisted atomically after
  every change and restored on the same X server
- BadWindow-tolerant, panic-proof event loop with a per-event supervisor
- Modern IPC protocol (JSON over Unix socket): `status`, `reload`,
  `config --check`
- A simple egui-based GUI for editing keybindings (planned)
- X11 via `x11rb` (pure Rust protocol implementation, no libX11/XCB at runtime)

## Building

```sh
cargo build --workspace
cargo test --workspace
cargo clippy --workspace -- -D warnings
```

For the full, reproducible quality gate (the same one CI runs: formatting,
compilation of all test targets, two independent full test runs, release
build, clippy with all features), run:

```sh
scripts/check.sh
```

The X11 integration tests (real Xvfb, real WM, real `xterm` clients) require
`Xvfb` and `xterm` to be installed — `apt-get install xvfb xterm`. They are
mandatory: on platforms that support X11, a missing or broken X environment
fails the tests instead of skipping them.

## Configuration

The config file lives at `~/.config/i3neu/config.toml` (XDG):

```toml
[terminal]
command = "alacritty"

[[keybinding]]
keys = "Mod4+Return"
action = { type = "spawn", command = "alacritty" }

[[keybinding]]
keys = "Mod4+q"
action = { type = "kill" }
```

Check it before applying:

```sh
# the default config (~/.config/i3neu/config.toml)
i3neu config check

# or any other file, without touching the real config
i3neu config check --config /path/to/candidate.toml
```

The check reports ordinary errors **and** key names that no keyboard can
produce (a typo such as `Mod4+Retrun`), because the CLI and the grab path share
one key-name → keysym table. A name that passes the check can always be grabbed
— the WM reads the key codes from the X server's keyboard mapping at runtime, so
nothing is hard-coded for one layout.

### Keybindings

Every binding from the active config is grabbed on the root window, in `ASYNC`
mode, for every combination of the lock modifiers (Caps Lock, and wherever the
server reports Num Lock). Pressing a bound combination runs its action:

| Action | Status |
|---|---|
| `spawn` / `exec` | implemented — starts a command via `sh -c`, detached from the WM in its own process group, and reaps the child so no zombie is left |
| `focus` / `move` / `resize` | implemented — uses the same layout engine as the rest of the WM, then re-tiles and sets the input focus |
| `kill` | implemented — asks the client politely with `WM_DELETE_WINDOW` when it offers the protocol, otherwise closes its connection |
| `reload` | implemented — atomically re-reads the config and re-grabs, from a keybinding *and* from an IPC `reload` request |
| `workspace`, `toggle_float` | **not implemented yet** — logged as "not implemented yet" per key press, never silently faked (single workspace, no floating support) |

An unknown key name, a key another client already holds, or a command that
cannot be started is logged and skipped: the rest of the bindings keep working,
and the WM never stops.

## Crash recovery

The session state lives at `~/.local/state/i3neu/state.json` (XDG state
directory). `i3neu run --state <path>` or `$I3NEU_STATE_PATH` overrides it.
The file is written atomically with user-only permissions and is scoped to one
X server by a random root-window token; a state file from another server is
ignored. If it is missing or corrupted, the WM starts with an empty session
instead of failing.

## Architecture

See [AGENTS.md](AGENTS.md) for crate boundaries, error-handling rules, and
dependency versions. In short:

```
crates/
├── config/     # TOML config model, parser, validation, fallback logic
├── wm-core/    # window tree + split layout engine (display-server independent)
├── protocol/   # IPC message types (JSON)
├── wm/         # binary: x11rb event loop, EWMH, keybindings, CLI
└── gui/        # config editor (egui)
```

## License

MIT — see [LICENSE](LICENSE). Includes attribution for the i3 behavioral
reference (BSD-3-Clause, © 2009 Michael Stapelberg and contributors).