# Knowledge cache (lazy-coder)

## ETAPPE 2 learnings (keybindings, verified 2026-12-11 on this box)
- Keybinding integration tests: `crates/wm/tests/keybindings.rs` — real Xvfb, the
  real WM binary, and **real key presses** via XTEST (`tap_keys` in the harness).
  The acceptance question ("does Mod4+Return open a terminal?") is proven there:
  a real xterm window with the configured title appears and is tiled.
- Orphans deleted: `crates/wm/src/keys.rs` and `crates/wm/src/waker.rs` were never
  declared in `lib.rs` (never compiled) — keys.rs duplicated `keysym.rs`'s logic
  with different types (u32 vs u16 masks). waker.rs was an early wakeup sketch;
  the mechanism actually used is described under "Event loop" below.
- Keysym name tables had **drifted** (config accepted F13..F35, KP_*, XF86*,
  Latin-1 supplement, modifier aliases that the wm table rejected → `config
  --check` accepted names the running WM never grabbed). Fixed structurally:
  the table lives ONLY in `crates/config/src/keysym.rs` (X11-free), and
  `i3neu_wm::keysym::keysym_from_name` delegates to it, adding the rule "a
  modifier key is not a bindable key". Two names were missing in the config
  table (Shift_Lock, ISO_Lock) — added.
- **XKB gotcha**: `xkb::get_state` answers an `Access` error unless the
  connection did the `xkb::use_extension` handshake first. The harness now does
  it once in `Client::try_connect` (idempotent, cheap). Without it every lock
  check saw "no lock engaged".
- **Real WM bug found by the new tests**: on `MapRequest` the WM ran
  `apply_layout()` (→ `set_input_focus`) *before* `map_window`, so the focus call
  hit a not-yet-viewable window (`Match` error) and the focus stayed on
  PointerRoot forever. Fix in `x11.rs`: map first, then lay out.
- xterm overwrites its `-T` title from the shell's prompt (Debian bash sets the
  title via an escape sequence) — a spawn test must keep a shell out of the way:
  `xterm -display :N -T title -e sleep 300` (same trick as the harness's
  `Xterm::start`), otherwise the title check finds "user@host: …" instead.
- Xvfb on this box picks display **:0** (no WSLg here — the WSL notes from the
  old box do not apply); `-displayfd` startup is ~50 ms, so a full X11 test
  (~200 ms) is dominated by the WM + client startup.
- clippy 1.100 `zombie_processes`: dropping a `Child` handle without `wait()` is
  a hard error now. The reap path waits explicitly; the `MAX_TRACKED_CHILDREN`
  cap was removed (dropping a *live* child's handle was the zombie risk; the idle
  pass reaps exited children, so the list tracks live children only).
- Marker-file spawns (`touch <unique path>`) are the cleanest way to prove a
  keybinding ran a command; marker paths come from `common::unique(tag)`.

## Event loop: blocking `poll()` with a socket-pair wakeup (2026-12-11)
- The loop no longer wakes every 15 ms (`IDLE_POLL_INTERVAL` removed). It blocks
  in `libc::poll()` on two fds: the X11 connection (`conn.stream().as_raw_fd()`)
  and the read end of a `UnixStream::pair()`.
- IPC reload wakeup: `WmState::with_wakeup` holds the callback from
  `X11Backend::wakeup_sender()`; `reload()` calls it only after the config was
  parsed, validated and published on the `ReloadSignal`. The callback writes one
  byte to the socket pair; the loop drains all bytes and
  `apply_pending_config()` re-grabs the keys on the next iteration.
- Why not an X11 `ClientMessage`: `SendEvent` from a second connection to a
  helper window (tried with `propagate=true` and with the root as target) did not
  reliably reach the primary connection's event queue, and `EventMask` has no
  `CLIENT_MESSAGE` variant. A process-local socket pair has no event-mask
  semantics and needs no X round trip. It costs one `libc` dependency (0.2.191)
  for `poll(2)`; the single `unsafe` block is the `poll` call itself and is
  justified in the code.
- No busy loop: `timeout = -1` unless a spawned child had to fall back to idle
  reaping (thread creation failed, extremely rare) — then 250 ms.
- Zombies: every `Spawn`/`Exec` child gets a waiter thread that calls
  `Child::wait()`, so the exit status is collected the instant the process exits
  even while the loop is blocked. `reap_children()` remains as the fallback for
  the (rare) case where the thread cannot be started.
- Regression tests: `reload_via_ipc_switches_keybindings` (IPC reload changes
  grabs: new binding works, old one does not) and `no_zombie_processes_after_spawn`
  (polls `/proc/<pid>/task/<pid>/children`, asserts no `Z` state), both in
  `crates/wm/tests/ipc_e2e.rs`. `xterm_e2e` step 12 now polls IPC windows with
  `STARTUP_TIMEOUT`/`POLL_INTERVAL` instead of a fixed sleep.

## Keybinding regression under the blocking poll loop (fixed 2026-12-11)
- **Symptom**: with the new `libc::poll` loop, the 8 keybinding tests failed
  intermittently (different tests per run, 12–40 s of timeouts, "marker never
  created", "focus never reached"). Reproduced deterministically with
  `taskset -c 0 cargo test -p i3neu-wm --test keybindings -- --test-threads=1`:
  2–4 failures per 5 runs on the same box where normal parallel runs passed.
- **Evidence** (WM `stderr` copied live from the harness's unique capture
  file, `RUST_LOG=i3neu_wm=debug`): every WM receives two `MappingNotify`
  events ~25–50 ms after startup (`first_keycode=8 count=248`, then `0/0`).
  Each one ran `ungrab_all_keys()` → `issue_grabs()`. In failing runs the WM
  log contains the refresh, but no `keybinding triggered` for the test's first
  press; the press arrived while the grabs were released.
- **A/B matrix** (same box, `taskset -c 0`, `--test-threads=1`; the drain is
  the fix component that dispatches x11rb-buffered events before `poll`):

  | refresh | drain before `poll` | result |
  |---|---|---|
  | full `UngrabKey`/`GrabKey` | no (pre-fix) | 2–4 failures / 5 runs |
  | full `UngrabKey`/`GrabKey` | yes | 5 failures / 6 runs |
  | delta only | no | 0 failures / 6 runs |
  | delta only | yes | 0 failures / 5 runs + acceptance 10/10 |

  Also: temporarily skipping the `MappingNotify` refresh entirely was 5/5
  green. The drain alone does **not** fix the regression; the delta grab alone
  does. That isolates the cause to the un-grab/re-grab window.
- **Root cause**: `UngrabKey(AnyKey, AnyModifier)` followed by fresh `GrabKey`
  requests leaves a window in which the server has no grab for a combination.
  A press in that window is routed to the focused client (or the root), never
  to the WM, so the binding is silently lost. The same sequence existed before
  `7498c5e`; the new loop's timing moved the refresh into the test's first
  press, which turned the latent race into a reliable regression.
- **Fix (no test changes)**:
  1. Track the grabs that are really installed (`installed_grabs`, separate
     from the desired plan because `GrabKey` can fail with `BadAccess`).
  2. On refresh, grab only combinations that are new and release only ones
     that are gone; grab first, release afterwards. An unchanged plan (the
     normal `MappingNotify` case) issues no X request at all. The bulk
     `UngrabKey(AnyKey, AnyModifier)` is gone; it could only have removed this
     client's own grabs, which the delta now does precisely.
  3. `drain_pending_events()` at the top of each loop iteration dispatches
     events that a reply-waiting call (`GetKeyboardMapping`, `GetProperty`,
     grab `.check()`) has already pulled into x11rb's internal queue. Without
     it, `poll()` can sleep on the fd while an event sits in the queue. This is
     correctness hardening, not the keybinding fix (delta alone is green).
  4. `poll()` now also handles `POLLHUP`/`POLLERR`/`POLLNVAL` on the wakeup fd
     by disabling that fd instead of spinning on the error.
- Decision: keep `libc::poll` (the `xterm_e2e` gain depends on the blocking
  loop). A helper reader thread or an X11 `ClientMessage` wakeup is not
  needed; the socket pair works, and the regression was not in the wakeup
  mechanism at all.
- Verification (after the fix): 10/10 keybinding runs green (0.59–0.62 s
  each), 10/10 `xterm_e2e` runs green, 5/5 full workspace runs green;
  keybindings back to ~0.6 s parallel / ~2.2 s single-threaded. Numbers per
  run are in the session report.

## Xvfb harness quirks found while fixing (WSL/Debian)
- WSLg occupies display :0, so Xvfb's `-displayfd 2` stderr starts with
  `_XSERVTransSocketUNIXCreateListener: ...` warnings *before* the display
  number line. The harness must scan stderr lines for the first parseable
  number, not read line 1 (on plain Linux/CI the number comes first; both
  work now).
- Xvfb socket check: `/tmp/.X11-unix/X<display>` appears once the server is up.
- WSL drvfs (`/mnt/c`, 9p) currently has a broken chdir(): stat/ls/open work,
  `cd` (and WSL's own --cd) fail with ENOENT, session-dependent and decaying
  over time; `wsl --shutdown` only helps briefly. Files created by root under
  the `uid=1000` mount still appear as kris. Workaround used: robocopy the
  workspace to `\\wsl.localhost\Debian\home\kris\i3run` (ext4) and run the
  heavy verification natively there.
- Test screen size is 1280x720 (matches the fixes.md acceptance table; was
  1280x1024 before).

## Verified mechanism: cargo feature for integration tests only
- `[features] test-hooks = []` plus a **self dev-dependency**
  (`i3neu-wm = { path = ".", features = ["test-hooks"] }`) DOES propagate the
  feature to the bin target that integration tests spawn: the debug test build
  of `target/debug/i3neu-wm` contains the hook string; the release build does
  not (grep count 0). cargo maintainers' advice (cfg(test) doesn't reach
  integration tests; required-features only disables targets) confirmed by
  experiment, not by docs.

## Environment

Repo state: i3_neu git HEAD = `992581a` (repaired commit). Uncommitted user work kept:
`crates/wm/Cargo.toml` (dev-deps x11rb+proptest), `crates/wm/src/x11.rs` (SUBSTRUCTURE_REDIRECT
added to subscribe mask), untracked `crates/wm/tests/*` (~1200 lines Xvfb harness).
`x11-flush-fix.patch` does NOT exist anywhere (not on disk, not in i3_neu.zip) — the two
changes it describes are implemented manually from the description in fixes.md §2.

Root cause of the X11 flush bug (verified in x11rb-0.14.0 registry source):
`RustConnection::wait_for_raw_event_with_sequence` does NOT flush the write buffer before
blocking on read (only `wait_for_reply` calls `flush_impl`). So all VoidCookie requests
issued by event handlers (map_window/configure_window/set_input_focus) stay buffered.
=> an earlier `.check()`-only attempt flushed the MapRequest (check waits for the error
reply -> flush) producing mapped-but-1x1 windows; the following configure_window stayed
buffered. Fix = BOTH `.check()` in subscribe() AND explicit `flush()` after every event.

x11rb 0.14 API facts (verified in registry, not guessed):
- `CreateWindowAux::override_redirect<I: Into<Option<u32>>>` (Bool32 = u32!) — passing a
  `bool` fails to compile; use `u32::from(flag)`.
- `WindowClass::INPUT_OUTPUT` is SCREAMING_CASE (struct with consts, not an enum variant).
- Window ids must come from `conn.generate_id()`; `0` is not a valid XID.
- `VoidCookie::check() -> Result<(), ReplyError>`; `Connection::flush() -> Result<(), _>`.
- `ConnectionExt` must be imported for create_window/change_property/map_window/... .
- cargo env var for the bin is `CARGO_BIN_EXE_i3neu-wm` (dash kept, not underscore).
- Cargo docs/maintainers (users.rust-lang.org 40593): `cfg(test)` does NOT apply to
  integration tests; `required-features` only *disables* a target. Plan for §6 test-hook:
  cargo feature `test-hooks` (default off) + self dev-dependency enabling it for tests;
  verify empirically that release keeps it compiled out.

Platform: WSL Debian 2 has Xvfb + cargo + rustc (no xterm) — X11 integration tests can be
really executed there. Windows box: X11 tests skip via SKIP_MSG.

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

## Phase 1b/2 learnings (protocol + wm)
- wm crate is split lib+bin so platform-independent logic (state, request
  handling, client) is public and testable on Windows; the unix socket
  server stays cfg(unix)-gated.
- `handle_request` is a pure fn over `&mut WmState` — the accept loop just
  feeds it decoded requests from detached per-connection threads.
- Server robustness: malformed line -> error reply; poisoned state mutex ->
  `into_inner()` recover; serialization failure -> logged fallback error
  reply. One bad client can never kill the server.
- Socket path resolution order: CLI arg -> `$I3NEU_IPC_SOCKET` ->
  `$XDG_RUNTIME_DIR/i3neu/ipc.sock`; if all None the WM exits asking for
  `--socket` (no libc/uid fallback, no unsafe).
- `WmState::reload` uses `load_with_fallback` (user config -> backup ->
  builtin default) so a broken file can never break the running session.
- clap: `Cli.command` is `Option<Command>`; `None` == run the WM.
- Windows gotchas hit: `is_finished` on JoinHandle and `PoisonError::get_mut`
  are unstable; `Set-Content` rewrote line endings (cargo fmt fixed);
  clippy flags `const` assertions and redundant same-type casts.
- Test count so far: config 44, wm-core 27, protocol 14, wm 13. Workspace
  total 96 tests green; `cargo clippy --workspace --all-targets -D warnings`
  clean; `cargo fmt --all --check` clean.
- GitHub: repo `i3_rust` (user krissy132) NOT yet created/pushed. Token via
  `"protocol=https\nhost=github.com\n\n" | git credential fill` (never print).

## Phase 1b learnings (x11rb backend, session glue)
- `crates/wm/src/session.rs`: platform-independent `Session` wrapping `Tree` +
  title map + alternating split orientation; `crates/wm/src/x11.rs`: the only
  `x11rb` talker. Both compile on Windows (no `#[cfg(unix)]` gating needed —
  the connection just fails at runtime there).
- x11rb 0.14 API gotchas (verified in the local registry):
  - `EventMask` masks combine with `|` at runtime only (`bitmask!` macro, not
    const fn) — compute the root mask inside `subscribe()`, never in a `const`.
  - `RustConnection::connect(Option<&str>)` returns `(Self, screen_index)`;
    `conn.setup().roots[screen]` gives root + pixel size (u16 — cast to u32).
  - `set_input_focus(revert_to, focus, time)`; there is no `change_active_window`
    (that's WM hints) — raise focused windows with `configure_window` +
    `StackMode::ABOVE` instead.
  - Replies come via `Cookie::reply()` (not `query()`); `VoidCookie` drops
    errors silently — request failures (e.g. BadWindow) then surface as
    `Event::Error` in the stream, which is exactly where we tolerate them.
  - `ErrorKind` lives in `x11rb::protocol` (not `x11_utils`); `X11Error` in
    `x11rb::x11_utils`. `intern_atom` wants `&[u8]`; `get_property`'s generic
    type params need concrete atoms (`AtomEnum::STRING`, not `.into()`).
  - `PropertyNotifyEvent.state != Property::NEW_VALUE` means delete.
  - `CURRENT_TIME` is re-exported at the `x11rb` crate root.
- Session layout: first window = tree root, so `next_orientation` starts at
  `Vertical` — the first *actual* split is horizontal, matching the i3 feel.
- Focus follows manage: `manage` sets focus to the new window, so
  `resize(Right)` grows the new window's side — tests must focus explicitly
  before asserting resize direction.
- IPC server thread + X11 loop on main thread: server thread is detached
  (JoinHandle dropped); process exits when the event loop returns.
- Test count after Phase 1b: config 44 (39+5), wm-core 28 (5+23), protocol 14
  (6+8), wm 26 (21 lib + 5 bin), gui 0 → workspace 112 green.

## Phase 4 learnings (persistence + crash recovery, 2026-12-11)
- **Snapshot format**: flat arena (`TreeSnapshot { version, nodes, root, focused }`)
  with `SnapshotNode::{Leaf, Split}` tagged JSON. The flat arena is deliberate:
  cycles, dangling indices, shared children, orphans and out-of-range focus are
  *representable* and can therefore be rejected with a typed error instead of a
  panic. `MAX_SNAPSHOT_NODES`/`MAX_SNAPSHOT_DEPTH` bound hostile input; the
  depth walk is iterative and the restore recursion is bounded by it.
- `Tree::snapshot()` is two-pass (allocate all new indices, then translate child
  references) because a wrap node can sit at a higher arena index than its
  parent. Tombstones/free slots are dropped and the result is deterministic.
- `Tree::from_snapshot_with_windows()` rebuilds only surviving leaves, collapses
  splits whose other side vanished, falls back to the first remaining window if
  the focused one is gone, and runs `check_invariants()` before returning.
- **Rects/screen are not persisted**; restore derives them from the current
  screen. Resolution changes and a different root geometry cannot make the
  saved layout stale.
- **`next_orientation` lives in the state file, not in `TreeSnapshot`**: it is
  session policy, not tree structure. `Session::restored(tree, orientation)`
  resumes the alternating split rhythm after a crash.
- **Session token**: `_I3NEU_SESSION_TOKEN` on the root window, 16 random bytes
  from `/dev/urandom` as 32 hex chars (clock+PID fallback; no new dependency).
  Root properties live exactly as long as one X server, so a state file whose
  token differs belongs to another server and is ignored (window ids are not
  portable). A malformed existing property is replaced.
- **State file**: `ProjectDirs::from("", "", "i3neu")` → `state_dir()` with
  `data_local_dir()` fallback, `--state`/`$I3NEU_STATE_PATH` override. Versioned
  JSON with size-limited reads (1 MiB), user-only temp files (0600).
- **Writes are latest-wins on a writer thread** (`Mutex<Option<State>> +
  Condvar`): the event loop never blocks on disk, bursts coalesce, and a write
  failure is logged once per failure streak. `write_state` = temp + `fsync` +
  `rename` + directory `fsync` (best effort); the target is never truncated.
- **Reads never brick startup**: every error except "not found" logs a warning
  and quarantines the file as `state.json.corrupt`; a missing file is a normal
  first start. The window is then tiled fresh but existing windows are still
  adopted.
- **Startup ordering**: install `SubstructureRedirect` first, then establish the
  token/load state, then `QueryTree` adoption. A window mapped concurrently is
  therefore either in the scan or arrives as a `MapRequest`, never lost.
  Adoption takes only viewable, non-override-redirect, non-InputOnly top-levels,
  reads titles (`_NET_WM_NAME` as UTF8_STRING, then `WM_NAME`), restores the
  saved tree for survivors, inserts unknown windows fresh, and flushes.
- **Adoption bug found by review**: a restored tree has no title map yet, so
  `Session::is_managed` must treat the **tree** as canonical (not the title
  map); `manage` must refresh the title of an already-managed tree window and
  `set_title` must insert it. Otherwise every restored window was reported as a
  duplicate and lost its title. Unit test:
  `restored_tree_is_managed_before_titles_are_read`.
- **Title type bug**: `_NET_WM_NAME` is `UTF8_STRING`, not `STRING`; requesting
  it as `STRING` makes the server return zero bytes. The atom is now interned
  and requested with its real type before falling back to `WM_NAME`.
- **Test-spec changes required by adoption** (explained in the Phase 4 report):
  1. `kill9_leaves_windows_behind_and_a_new_wm_takes_over` (5g): the old windows
     are now adopted and tiled, so `fresh` no longer fills the screen and the
     final assertion checks all four windows tile the screen (old windows are
     managed, not merely alive).
  2. `configure_request_for_unmanaged_window_is_fulfilled`: a window mapped
     before WM startup is now adopted, so the ICCCM scenario creates an
     *unmapped* window after startup instead; the ConfigureRequest check is
     unchanged and the map-then-tile check is stronger.
- **No controlled restart/shutdown IPC yet**: pending state is only flushed on a
  normal process drop; after `kill -9` the newest complete async write wins.
- New Xvfb scenarios (`crates/wm/tests/persistence.rs`): kill-9 restore of
  structure/ratios/focus, window closed while down, window mapped while down,
  fresh X server ignores old state, unwritable state path non-fatal. Corrupt
  variants (empty/truncated/binary/wrong schema/wrong version/cyclic tree/
  oversized) are in `robustness.rs`; atomicity/quarantine/size/coalescing are
  unit-tested in `crates/wm/src/persist.rs`.

## X11/Xvfb facts verified for the keybinding work (2026-12-12)
- **Xvfb modifier map on this box** (`xmodmap -display :N`): `shift` → Shift_L
  0x32/0x3e, `lock` → Caps_Lock 0x42, `control` → 0x25/0x69, `mod1` → Alt_L
  0x40/0x6c, `mod2` → Num_Lock 0x4d, `mod4` → Super_L 0x85/0x86 + Hyper_L 0xcf.
  The keybinding tests therefore bind `Mod4` **only after reading the map** —
  `common::super_modifier()` names whichever slot really holds Super_L, so a
  different Xvfb/Xorg layout cannot silently break every test.
- **XTEST is available in Xvfb** (`xmodmap`/`xdpyinfo` list XTEST opcode 132,
  XKEYBOARD opcode 135). `x11rb`'s `xtest` feature is needed only by the tests,
  so it is enabled in `[dev-dependencies]` only — a plain `cargo build --release`
  never enables it.
- **x11rb quirk**: `GetModifierMappingReply` has *no* `keycodes_per_modifier`
  field (it is parsed but dropped), only the flat `keycodes` list. It is always
  8 × per-modifier entries, so `per = keycodes.len() / 8` recovers it. Both the
  WM and the harness derive it that way.
- **`ClientMessage` with `NoEventMask` reaches a client that selected nothing**:
  verified experimentally (a window with no event mask selected received the
  `WM_DELETE_WINDOW` message from `send_event`). That is what makes the WM's
  polite `kill` work against a plain test window with no event selection.
- **XKB**: `xkb::get_state` returns `locked_mods`/`base_mods` for the core
  keyboard (`ID::USE_CORE_KBD`, i.e. 256) — this is how the tests *prove* Num
  Lock/Caps Lock really engaged instead of hoping they did.
- `xkeysym` reports names with the `XK_` prefix (`Keysym::name() == Some("XK_Return")`),
  and has no name → keysym lookup at all, which is why `config/src/keysym.rs`
  owns the table and `xkeysym::key::*` only supplies the raw values.
