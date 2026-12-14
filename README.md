# i3-rust

An i3-like tiling window manager written in Rust, built around two principles:

1. **Unbreakable** — a broken config can never break your session. After a crash
   or restart everything is restored, memory safety eliminates whole classes of
   bugs, and the event loop survives individual faulty X11 requests.
2. **Easy to configure** — a small GUI app lets you edit the configuration by
   declaring what should happen when a key combination is pressed.

> **i3 attribution:** This project was inspired by
> [i3](https://github.com/i3/i3), an excellent tiling window manager. Parts of
> the i3 source code were used as an implementation and behavioral reference
> and were adapted during development. i3 is Copyright © 2009 Michael
> Stapelberg and contributors and is distributed under the BSD 3-Clause License.
> This project is an independent Rust implementation, not a direct or
> mechanical Rust translation of i3. Original Rust code is licensed under the
> MIT License (see [LICENSE](LICENSE)); adapted i3 material remains subject to
> the BSD 3-Clause License (see [NOTICE](NOTICE)).

## Status

The window manager is usable: tiling, workspaces, floating windows, fullscreen,
multi-monitor support, click-to-focus, keybindings, a built-in status bar and
crash recovery all run against a real X server and are covered by real X11
integration tests. The configuration GUI is still a placeholder.

Crash recovery is real, not a plan: the WM persists the window tree, the window
registry (tiling/floating state, floating geometry, fullscreen flag, titles) and
the workspace policy on every layout change. After a `kill -9` or restart on the
**same X server** it restores the structure, split ratios, focus and the windows
that are still alive. Windows closed while the WM was down are dropped; windows
mapped while it was down are adopted. On a different X server the old state is
ignored (window ids are not portable), and a missing, corrupt or unwritable
state file only means an empty session — startup is never blocked.

## Features

- Tiling window management with a fully index-based, testable layout engine
  (`wm-core`, no X11 dependencies, property-tested)
- Workspaces 1–99: switch workspaces and move windows between them
- Floating windows: toggle any window out of the tiling tree; floating geometry
  survives a restart
- Fullscreen via EWMH (`_NET_WM_STATE_FULLSCREEN`), as an overlay on top of the
  window's tiling/floating base state
- Click-to-focus through passive pointer grabs; clicks are replayed to the
  application instead of being swallowed
- Multi-monitor support via RandR (hotplug aware): workspaces are assigned to
  monitors, workspace 1 lives on the primary monitor
- A configurable status bar that runs in its own thread inside the WM process:
  EWMH dock window with `_NET_WM_STRUT_PARTIAL`, modules for workspaces, clock
  and battery, UTF-8 text rendering with a pure-Rust font rasterizer
- EWMH struts from all mapped docks (including override-redirect panels) are
  collected, clipped per monitor and applied to every workspace
- TOML configuration with atomic reload, validation, and a fallback chain
  (user config → last-known-good backup → built-in default) — *it always starts*
- BadWindow-tolerant, panic-proof event loop with a per-event supervisor
- IPC protocol (JSON lines over a Unix socket): `status`, `reload`, config
  queries
- X11 via `x11rb` (pure Rust protocol implementation, no libX11/XCB at runtime)
- A simple egui-based GUI for editing keybindings (planned)

## Building

```sh
cargo build --workspace
cargo test --workspace
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo fmt --all
```

The X11 integration tests (real Xvfb, real WM, real `xterm` clients) require
`Xvfb` and `xterm` to be installed — `apt-get install xvfb xterm`. They are
mandatory: on platforms that support X11, a missing or broken X environment
fails the tests instead of skipping them.

## Running

```sh
# start the window manager (no subcommand also starts it)
cargo run -p i3neu-wm

# talk to the running WM (same binary, client subcommands)
i3neu-wm status
i3neu-wm reload
```

The binary from `crates/wm` is called `i3neu-wm`. `i3neu-wm run` accepts
`--config <path>`, `--socket <path>`, `--state <path>` and `--display
<display>`. The IPC socket defaults to
`$XDG_RUNTIME_DIR/i3neu/ipc.sock`; `$I3NEU_IPC_SOCKET` overrides it.

## Configuration

The config file lives at `~/.config/i3neu/config.toml` (XDG):

```toml
[terminal]
command = "alacritty"

[layout]
split = "side_by_side"   # default; or "stacked"
movement_axes = "normal" # default; or "swapped"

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
i3neu-wm config check

# or any other file, without touching the real config
i3neu-wm config check --config /path/to/candidate.toml
```

The check reports ordinary errors **and** key names that no keyboard can
produce (a typo such as `Mod4+Retrun`), because the CLI and the grab path share
one key-name → keysym table. A name that passes the check can always be grabbed
— the WM reads the key codes from the X server's keyboard mapping at runtime, so
nothing is hard-coded for one layout.

### Layout and movement

The optional `[layout]` section controls how newly tiled windows are split and
how directional actions are interpreted:

```toml
[layout]
split = "side_by_side"   # default; "stacked" is the alternative
movement_axes = "normal" # default; "swapped" mirrors the two axes
```

`side_by_side` places new tiled windows next to each other; `stacked` places
them above each other. The policy affects future tiled insertions, including a
floating window that becomes tiled again and a tiled window transferred to
another workspace. Reloading the config never rearranges or re-tiles existing
windows.

`movement_axes = "swapped"` maps Up → Left, Down → Right, Left → Up and Right
→ Down. The mapped direction is used consistently by `focus`, `move` and
`resize` actions.

### Status bar

The bar is part of the WM and enabled by default. It is configured in the same
file; every key has a default, so a partial section is fine:

```toml
[bar]
enabled = true
position = "top"          # or "bottom"
height = 28
background = "#1e1e2e"
foreground = "#cdd6f4"
accent = "#78a9ff"
font_size = 11
font_family = "monospace" # any TTF family found under the system font dirs
update_interval_ms = 1000

[[bar.modules]]
name = "workspaces"
enabled = true
config = { show_empty = false, format_active = "[{num}]", format_inactive = " {num} " }

[[bar.modules]]
name = "clock"
enabled = true
config = { format = "%H:%M | %d.%m.%Y", show_seconds = false }

[[bar.modules]]
name = "battery"
enabled = true
config = { show_percentage = true, show_icon = true, low_threshold = 20, critical_threshold = 10 }
```

The bar reserves screen space with EWMH struts, so tiled windows never end up
under it, and the reservation follows multi-monitor layouts. A workspace-number
change is picked up immediately from the root window's `_NET_CURRENT_DESKTOP`
property event. Battery level and charging state use a dedicated 200 ms
refresh cadence, keeping detection within the 250 ms bound independently of the
bar's global `update_interval_ms`.

### Keybindings

Every binding from the active config is grabbed on the root window, for every
combination of the lock modifiers (Caps Lock, and wherever the server reports
Num Lock). Pressing a bound combination runs its action:

| Action | Behavior |
|---|---|
| `spawn` / `exec` | starts a command via `sh -c`, detached from the WM in its own process group, and reaps the child so no zombie is left |
| `focus` / `move` / `resize` | uses the same layout engine as the rest of the WM, then re-tiles and sets the input focus |
| `workspace` | switches to the numbered workspace (1–99); EWMH `_NET_CURRENT_DESKTOP` is kept in sync |
| `move_to_workspace` | moves the focused window to the numbered workspace and re-tiles both |
| `toggle_float` | moves the focused window between the tiling tree and floating state |
| `toggle_fullscreen` | toggles the EWMH fullscreen state; the tiling/floating base state is preserved |
| `kill` | asks the client politely with `WM_DELETE_WINDOW` when it offers the protocol, otherwise closes its connection |
| `reload` | atomically re-reads the config and re-grabs, from a keybinding *and* from an IPC `reload` request |

The built-in default config binds `Mod4+Return` (spawn), `Mod4+d` (rofi), `Mod4+q`
(kill), `Mod4+r` (reload), `Mod4+{Left,Right,Up,Down}` (focus),
`Mod4+Shift+{Left,Right,Up,Down}` (move), `Mod4+1..9` (workspace) and
`Mod4+Shift+1..9` (move to workspace).

An unknown key name, a key another client already holds, or a command that
cannot be started is logged and skipped: the rest of the bindings keep working,
and the WM never stops.

## Crash recovery

The session state lives at `~/.local/state/i3neu/state.json` (XDG state
directory). `i3neu-wm run --state <path>` or `$I3NEU_STATE_PATH` overrides it.
The file is written atomically with user-only permissions and is scoped to one
X server by a random root-window token; a state file from another server is
ignored. If it is missing or corrupted, the WM starts with an empty session
instead of failing.

The format is versioned (currently version 3, a unified window registry per
workspace); older files are migrated on load. Writes happen on a dedicated
thread, so the event loop never blocks on disk. There is no controlled
restart/shutdown IPC command yet: the pending state is flushed on a normal
process exit, and after `kill -9` the restored state is the last complete state
that reached disk.

## Architecture

```
crates/
├── config/     # TOML config model, parser, validation, fallback logic
├── wm-core/    # window tree + split layout engine (display-server independent)
├── protocol/   # IPC message types (JSON) + line framing + Unix socket layer
├── wm/         # binary: x11rb event loop, EWMH, keybindings, bar startup, CLI
├── bar/        # status bar: EWMH dock, struts, modules, rendering
└── gui/        # config editor (placeholder)
```

## License

The original Rust code is licensed under the MIT License — see
[LICENSE](LICENSE). Parts adapted from i3 remain subject to the BSD 3-Clause
License; the upstream attribution and license text are provided in
[NOTICE](NOTICE). This is an independent Rust implementation, not a direct
Rust translation of i3.
