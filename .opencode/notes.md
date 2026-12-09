# Knowledge cache (lazy-coder)

## Environment
- Windows dev box, Rust 1.100.1, no X server / Xvfb here.
- No `gh` CLI; GitHub creds available via git credential manager (user `krissy132`).
- crates.io versions verified 2026-12-09, match plan.md pins exactly:
  x11rb 0.14.0, serde 1.0.230, serde_json 1.0.157, toml 1.2.3, thiserror 2.0.21,
  clap 4.6.10, eframe/egui 0.38.0, tracing 0.1.44, tracing-subscriber 0.3.23,
  directories 6.0.0, proptest 1.12.0.

## Decisions
- New code: MIT license; attribution watermark for i3 (BSD-3-Clause, © 2009
  Michael Stapelberg and contributors) in README + LICENSE.
- All docs/comments/commits in English (user request), plan.md stays German (user's file).
- Config: TOML via `toml` crate, action enum internally tagged (`#[serde(tag = "type")]`).
- wm-core: index/arena-based tree (Vec<Node> + u32 ids), no Rc/RefCell, no x11rb types.
- X11 runtime work (integration tests, real display) is not possible on this Windows
  box; wm crate code must still `cargo check` cleanly here. x11rb compiles on Windows
  (connection setup gated to unix cfg at runtime, compile is fine).
- IPC: JSON over Unix socket (cfg(unix) for the socket transport; message types are
  platform-independent and fully testable).

## i3 reference notes (from i3_alt/i3-next, BSD-3)
- tree_split.c: splitting a container into two creates a new split container,
  orientation alternates/half-splits; focus moves into the new container.
- Geometry: children get rect computed from parent rect, split percentage 0.5 default.
- BadWindow on events is tolerated everywhere; WM never exits on a bad window.

## Phase 1a learnings (wm-core)
- Arena dealloc MUST set the slot to `None` (tombstone), not just push onto the
  free list — otherwise live-node counts and invariant checks see stale nodes.
  (`free.push(id)` alone kept `node_count()` wrong and `check_invariants` failed.)
- `split_rect` clamps percent to [MIN_PERCENT, MAX_PERCENT] = [0.05, 0.95] and
  guarantees ≥1 px per child for sizes ≥2 px; children always tile exactly.
- Rects are derived from the root on demand (`Tree::rects()`), never stored —
  structure and geometry can never drift apart.
- Focus-direction neighbor search: lexicographic score (primary distance *1000 +
  perpendicular distance); iteration order is tree order, so ties are deterministic.
- `move_window` swaps the two leaf *window ids* (not node positions) — simple and
  keeps tree structure valid; a later phase may want true i3-style reordering.
- `check_invariants()` verifies reachability, no cycles, no duplicate windows,
  focus validity — call it after every mutating op in tests.
- Test count so far: config 44, wm-core 27 (5 unit + 22 integration incl. proptest).