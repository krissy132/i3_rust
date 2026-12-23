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
integration tests. A functional egui/eframe configuration editor is included;
it edits and validates the same TOML file used by the WM and can trigger an
IPC reload.

Crash recovery is real, not a plan: the WM persists the window tree, the window
registry (tiling/floating state, floating geometry, fullscreen flag, titles) and
the workspace policy on every layout change. After a `kill -9` or restart on the
**same X server** it restores the structure, split ratios, focus and the windows
that are still alive. Windows closed while the WM was down are dropped; windows
mapped while it was down are adopted. On a different X server the old state is
ignored (window ids are not portable), and a missing, corrupt or unwritable
state file only means an empty session — startup is never blocked.

## Features

- Tiling window management with the index-based `ContainerTree` engine
  (`wm-core`, no X11 dependencies, property-tested); the legacy binary tree
  remains available as an environment-selectable fallback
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
- A functional egui/eframe configuration editor for the terminal,
  keybindings and action payloads, layout policy, appearance, and bar

## Building

```sh
cargo build --workspace
cargo test --workspace
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo fmt --all
```

This checkout also ships `scripts/check.sh` and `scripts/check_tests.sh`
(local equivalents of the CI gates); the Cargo commands above are the
authoritative gate.

The X11 integration tests (real Xvfb, real WM, real `xterm` clients) require
`Xvfb` and `xterm` to be installed — `apt-get install xvfb xterm`. They are
mandatory: on platforms that support X11, a missing or broken X environment
fails the tests instead of skipping them.

## Requirements

The workspace declares its minimum Rust version in the root `Cargo.toml`
(`rust-version = "1.95"` in `[workspace.package]`, inherited by every crate).
The pinning of the dependencies decides it:

| Source | Minimum |
|---|---|
| `egui` / `eframe` 0.38 (GUI) | 1.95 |
| the project's let-chains | 1.88 |
| edition 2024 | 1.85 |

Debian 13 (trixie) ships Rust 1.85, which is therefore **not** enough for this
workspace as a whole; build it with a current toolchain (rustup stable, or any
Rust >= 1.95). CI uses the latest stable toolchain.

## Installation

`scripts/install.sh` installs the three binaries — `i3neu-wm`, `i3neu-gui`
and `config` — into one bin directory:

```sh
./scripts/install.sh                      # release binaries into /usr/local/bin
./scripts/install.sh --prefix ~/.local    # into ~/.local/bin instead
./scripts/install.sh --prefix /opt/i3neu  # into /opt/i3neu/bin
./scripts/install.sh --profile debug       # use the debug build
./scripts/install.sh --dry-run            # only report what would be done
./scripts/install.sh --force              # overwrite a foreign `config`
```

- The default prefix is `/usr/local` (bin dir `/usr/local/bin`); that needs
  root. The installer detects a missing or non-writable target directory and
  says so, with the invocation to use instead.
- A user prefix such as `~/.local` (or `$HOME/.local`) works without root.
- Missing release binaries are detected: the installer only copies, it never
  builds.
- A foreign binary named `config` is never overwritten without `--force`;
  the other two binaries are updated in place when a newer version is
  installed.
- `config` is only available after that step: the default `Mod4+Shift+C`
  binding runs the command name `config` through the shell, so the install bin
  directory must be in the `PATH` the window manager inherited.

PATH prerequisites: the directory that received the binaries must be in `PATH`
(for `config` and the `Mod4+Shift+C` shortcut to resolve), and a graphical
session (`DISPLAY`) is needed for the editor.

## Running

```sh
# start the window manager (no subcommand also starts it)
cargo run -p i3neu-wm

# open the configuration editor (two ways, one program)
cargo run -p i3neu-gui                                  # the editor itself
cargo run -p i3neu-gui --bin config                     # the terminal command
# or, after scripts/install.sh, from any directory:
config

# talk to the running WM (same binary, client subcommands)
i3neu-wm status
i3neu-wm reload
```

The binary from `crates/wm` is called `i3neu-wm`. `i3neu-wm run` accepts
`--config <path>`, `--socket <path>`, `--state <path>` and `--display
<display>`. The IPC socket defaults to
`$XDG_RUNTIME_DIR/i3neu/ipc.sock`; `$I3NEU_IPC_SOCKET` overrides it.

`config` and the `Mod4+Shift+C` shortcut are available after the
[Installation](#installation) step; see there for the `PATH` prerequisites.

### The configuration editor: two entry points, one program

`Super + Shift + C` opens the configuration editor, and so does `config` in any
terminal. Both run the **same** `i3neu-gui` binary:

- the shortcut is an ordinary keybinding in the config file
  (`keys = "Mod4+Shift+c"`, `action = { type = "spawn", command = "config" }`),
  so it is changed exactly like every other binding — rebind it, or use another
  command, and the shortcut changes with it;
- `config` is a small launcher: it resolves `i3neu-gui` (explicit
  `I3NEU_GUI_BINARY` → the binary installed next to it → `PATH`), starts it as
  its own process in its own process group, and returns immediately — it never
  waits for the editor window to close, and the WM's event loop is never blocked
  by it;
- the editor edits the same `config.toml` the WM uses (`I3NEU_CONFIG_PATH` →
  XDG default, resolved by both), and it reloads the WM over the same IPC socket
  as before.

If the WM was started with explicit `--config` / `--socket` paths, the editor it
starts (through the shortcut or `config`) receives the running WM's actual
config file and IPC socket through `I3NEU_CONFIG_PATH` and `I3NEU_IPC_SOCKET`.
Without them, the editor resolves the standard paths itself.

Prerequisites: a graphical session (`DISPLAY`), the installed editor binary, and
— only for the automatic reload after a save — a running WM. A missing or
unreachable WM socket never prevents the editor from starting; it only means a
save cannot reload anything, and the editor says so in its status line. Only one
editor runs at a time: a second `config` (or shortcut press) reports that the
editor is already open instead of opening a second window over the same config
file.

## Configuration

The config file lives at `~/.config/i3neu/config.toml` (XDG):

```toml
[terminal]
command = "alacritty"

[layout]
split = "side_by_side"   # default; or "stacked"
movement_axes = "normal" # default; or "swapped"

[appearance]
focus_border_color = "#78a9ff"
unfocused_border_color = "#333333"
background_color = "#1e1e2e"
# cursor_image = "/path/to/cursor.png"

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
how directional actions are interpreted. `ContainerTree` is the default
layout engine; `I3NEU_LAYOUT_ENGINE=legacy` selects the legacy binary-tree
fallback for compatibility.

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

### Appearance

The optional `[appearance]` section controls focused and unfocused border
colors, the root-window background color, and a PNG cursor. Its defaults are
`#78a9ff` for the focused border, `#333333` for unfocused borders and
`#1e1e2e` for the background. Cursor and background-image paths are optional.

Root background images are not implemented by the WM. The optional
`[[monitor]]` placement/scaling/primary settings are parsed and preserved but
not applied; monitor discovery and workspace assignment currently come from
RandR.

The optional `[power]` section configures DPMS through the X server:

```toml
[power]
dpms = true
standby_after = 300   # seconds; 0 disables this stage
suspend_after = 600
off_after = 900       # maximum 65535
```

The WM applies these settings on startup and on every valid reload (including
edits in either `config.toml` or `config.gor`). A missing `[power]` section
leaves the server untouched; removing a previously applied section or exiting
the WM restores the state that was active before the first change. Servers
without the DPMS extension log a warning and continue normally.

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
| `spawn` / `exec` | the default `Mod4+Shift+c` binding starts the installed `config` command, which launches the configuration editor without blocking the event loop |

The built-in default config binds `Mod4+Return` (spawn), `Mod4+d` (rofi), `Mod4+q`
(kill), `Mod4+r` (reload), `Mod4+{Left,Right,Up,Down}` (focus),
`Mod4+Shift+{Left,Right,Up,Down}` (move), `Mod4+Shift+c` (open the
configuration editor, by running the `config` command), `Mod4+1..9` (workspace)
and `Mod4+Shift+1..9` (move to workspace).

An existing config file does not have to contain the new default bindings.
When a config is loaded, the built-in default keybindings that the config may
predate are added to the in-memory config; the file is never rewritten. A
binding for the same combination is never replaced: if the config already
binds `Mod4+Shift+c`, that binding (with its own action) wins.

An unknown key name, a key another client already holds, or a command that
cannot be started is logged and skipped: the rest of the bindings keep working,
and the WM never stops.

## Configuration GUI

Run `cargo run -p i3neu-gui` (or `config` after installing, see “Running”) to
open the editor. It reads and writes the same `config.toml` as the WM and
provides controls for the terminal command, keybindings and action payloads,
layout policy, appearance colors/cursor, bar fields, and bar-module enablement.

Saving validates the edited configuration, verifies an exact TOML round trip,
writes the file atomically, and asks a running WM to reload it over IPC.
Invalid edits are reported in the editor and are not written.

The editor is one application with two entry points: the `i3neu-gui` binary
itself and the `config` terminal command, which starts that very binary (the
WM's default `Mod4+Shift+c` binding runs that same command). Both therefore
share the config file and the IPC socket.

Monitor placement/scaling/primary selection, DPMS, and root background images
are not implemented by the WM, so they are not offered as functional GUI
controls. Existing values for those sections are preserved, and the
background-image field remains read-only.

## Crash recovery

The session state lives at `~/.local/state/i3neu/state.json` (XDG state
directory). `i3neu-wm run --state <path>` or `$I3NEU_STATE_PATH` overrides it.
The file is written atomically with user-only permissions and is scoped to one
X server by a random root-window token; a state file from another server is
ignored. If it is missing or corrupted, the WM starts with an empty session
instead of failing.

The format is versioned (currently version 4: a `ContainerTreeSnapshot` plus the
unified window registry per workspace). Files from versions 1, 2 and 3 are
migrated through the v1 → v2 → v3 → v4 chain on load. If the main file is
unusable, the WM tries the rolling `state.json.bak` and then the immutable
`state.json.pre-v4` backup before starting with an empty session. Writes
happen on a dedicated thread, so the event loop never blocks on disk. There
is no controlled restart/shutdown IPC command yet: the pending state is
flushed on a normal process exit, and after `kill -9` the restored state is
the last complete state that reached disk.

## Architecture

```
crates/
├── config/     # TOML config model, parser, validation, fallback logic
├── wm-core/    # container/legacy trees + layout engine (display-server independent)
├── protocol/   # IPC message types (JSON) + line framing + Unix socket layer
├── wm/         # binary: x11rb event loop, EWMH, keybindings, bar startup, CLI
├── bar/        # status bar: EWMH dock, struts, modules, rendering
└── gui/        # functional egui/eframe configuration editor
```

## License

The original Rust code is licensed under the MIT License — see
[LICENSE](LICENSE). Parts adapted from i3 remain subject to the BSD 3-Clause
License; the upstream attribution and license text are provided in
[NOTICE](NOTICE). This is an independent Rust implementation, not a direct
Rust translation of i3.
