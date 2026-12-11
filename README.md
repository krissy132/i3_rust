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

Early development. The layout engine, config model, and IPC protocol are
implemented and tested; the X11 backend and GUI are work in progress.

## Features (target)

- Tiling window management with a fully index-based, testable layout engine
  (`wm-core`, no X11 dependencies)
- TOML configuration with atomic reload, validation, and a fallback chain
  (user config → last-known-good backup → built-in default) — *it always starts*
- Crash recovery: the window tree is persisted on every change and restored
  after a restart
- BadWindow-tolerant, panic-proof event loop with a per-event supervisor
- Modern IPC protocol (JSON over Unix socket): `status`, `reload`,
  `config --check`
- A simple egui-based GUI for editing keybindings
- X11 via `x11rb` (pure Rust protocol implementation, no libX11/XCB at runtime)

## Building

```sh
cargo build --workspace
cargo test --workspace
cargo clippy --workspace -- -- -D warnings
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
wm config --check
```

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