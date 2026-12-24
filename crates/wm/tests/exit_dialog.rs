#![cfg(unix)]

//! Real X11/XTEST integration tests for the exit dialog and controlled WM
//! shutdown. Every assertion is made against the X server, the IPC socket or
//! the real WM process — never against internal fields.

mod common;

use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use common::{
    BUTTON_PRESS, BUTTON_RELEASE, Client, Wm, Xvfb, click_at, keycode_for_keysym, pointer_button,
    pointer_move, slot_bit_for_keysym, sym, tap_key, unique,
};
use i3neu_protocol::socket;
use i3neu_protocol::{Reply, Request, decode_reply};
use i3neu_wm::exit_dialog::{
    DIALOG_HEIGHT, DIALOG_TITLE, DIALOG_WIDTH, cancel_button_rect, confirm_button_rect,
};
use x11rb::CURRENT_TIME;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ButtonIndex, ConnectionExt, EventMask, GrabMode, GrabStatus, ImageFormat, ModMask,
    Window,
};
use x11rb::rust_connection::RustConnection;

const KEYSYM_ESCAPE: u32 = 0xff1b;

fn wait_for<T>(mut check: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(value) = check() {
            return Some(value);
        }
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn start_env() -> (Xvfb, Wm, Client) {
    let xvfb = Xvfb::try_start().expect("Xvfb must start for the exit-dialog tests");
    let wm = Wm::start(&xvfb);
    let client = Client::connect(&xvfb);
    (xvfb, wm, client)
}

fn start_env_with_bar() -> (Xvfb, Wm, Client) {
    let xvfb = Xvfb::try_start().expect("Xvfb must start for the exit-dialog tests");
    let config = unique("exit-bar-config.toml");
    std::fs::write(
        &config,
        "[terminal]\ncommand = \"xterm\"\n\n[bar]\nenabled = true\nposition = \"top\"\nheight = 28\nfont_family = \"DejaVuSans\"\nmodules = []\n",
    )
    .expect("write bar-enabled config");
    let wm = Wm::start_with(&xvfb, Some(&config));
    let client = Client::connect(&xvfb);
    (xvfb, wm, client)
}

fn request(conn: &mut socket::Conn, request: &Request) -> Reply {
    let json = serde_json::to_string(request).expect("encode request");
    conn.write_line(&json).expect("write request");
    let line = conn
        .read_line()
        .expect("read reply")
        .expect("server closed without answering");
    decode_reply(&line).expect("server sent a malformed reply")
}

fn send_exit(socket_path: &Path) -> Reply {
    let mut conn = socket::connect(socket_path).expect("connect to the IPC socket");
    let reply = request(&mut conn, &Request::Exit);
    assert!(
        matches!(reply, Reply::Ok),
        "Exit request must be accepted, got {reply:?}"
    );
    reply
}

fn find_dialog(client: &Client) -> Option<Window> {
    client.root_children().into_iter().find(|&window| {
        client.is_viewable(window) && client.title(window).as_deref() == Some(DIALOG_TITLE)
    })
}

fn wait_dialog(client: &Client) -> Window {
    wait_for(|| find_dialog(client)).expect("the exit confirmation dialog must appear")
}

fn wait_dialog_gone(client: &Client) {
    wait_for(|| find_dialog(client).is_none().then_some(()))
        .expect("the exit confirmation dialog must disappear");
}

fn count_dialogs(client: &Client) -> usize {
    client
        .root_children()
        .into_iter()
        .filter(|&window| {
            client.is_viewable(window) && client.title(window).as_deref() == Some(DIALOG_TITLE)
        })
        .count()
}

fn dialog_geometry(client: &Client, dialog: Window) -> (i16, i16, u16, u16) {
    let geometry = client
        .conn()
        .get_geometry(dialog)
        .expect("GetGeometry")
        .reply()
        .expect("GetGeometry reply");
    (geometry.x, geometry.y, geometry.width, geometry.height)
}

fn intern(conn: &RustConnection, name: &str) -> u32 {
    conn.intern_atom(false, name.as_bytes())
        .expect("InternAtom")
        .reply()
        .expect("InternAtom reply")
        .atom
}

fn property_exists(conn: &RustConnection, window: Window, name: &str) -> bool {
    let atom = intern(conn, name);
    conn.get_property(false, window, atom, AtomEnum::ANY, 0, 1)
        .expect("GetProperty")
        .reply()
        .expect("GetProperty reply")
        .type_
        != 0
}

fn property_u32(conn: &RustConnection, window: Window, name: &str) -> Option<u32> {
    let atom = intern(conn, name);
    let reply = conn
        .get_property(false, window, atom, AtomEnum::ANY, 0, 1)
        .ok()?
        .reply()
        .ok()?;
    reply.value32().and_then(|mut values| values.next())
}

fn window_exists(conn: &RustConnection, window: Window) -> bool {
    conn.get_window_attributes(window)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .is_some()
}

fn find_dock_window(client: &Client) -> Option<Window> {
    let dock_atom = intern(client.conn(), "_NET_WM_WINDOW_TYPE_DOCK");
    let type_atom = intern(client.conn(), "_NET_WM_WINDOW_TYPE");
    for window in client.root_children() {
        if !client.is_override_redirect(window) {
            continue;
        }
        let Ok(cookie) = client
            .conn()
            .get_property(false, window, type_atom, AtomEnum::ATOM, 0, 1)
        else {
            continue;
        };
        let Ok(reply) = cookie.reply() else {
            continue;
        };
        let Some(values) = reply.value32() else {
            continue;
        };
        if values.into_iter().any(|atom| atom == dock_atom) {
            return Some(window);
        }
    }
    None
}

fn probe_keyboard_free(client: &Client) {
    let reply = client
        .conn()
        .grab_keyboard(
            false,
            client.root,
            CURRENT_TIME,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
        )
        .expect("GrabKeyboard")
        .reply()
        .expect("GrabKeyboard reply");
    assert_eq!(
        reply.status,
        GrabStatus::SUCCESS,
        "the dialog's keyboard grab must have been released"
    );
    client
        .conn()
        .ungrab_keyboard(CURRENT_TIME)
        .expect("UngrabKeyboard")
        .check()
        .expect("UngrabKeyboard check");
}

fn probe_keyboard_held(client: &Client) {
    let reply = client
        .conn()
        .grab_keyboard(
            false,
            client.root,
            CURRENT_TIME,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
        )
        .expect("GrabKeyboard")
        .reply()
        .expect("GrabKeyboard reply");
    assert_eq!(
        reply.status,
        GrabStatus::ALREADY_GRABBED,
        "the open dialog must own the temporary keyboard grab"
    );
}

fn probe_pointer_free(client: &Client) {
    let reply = client
        .conn()
        .grab_pointer(
            true,
            client.root,
            EventMask::NO_EVENT,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
            Window::from(0u32),
            x11rb::protocol::xproto::Cursor::from(0u32),
            CURRENT_TIME,
        )
        .expect("GrabPointer")
        .reply()
        .expect("GrabPointer reply");
    assert_eq!(
        reply.status,
        GrabStatus::SUCCESS,
        "the exit dialog must never grab the pointer"
    );
    client
        .conn()
        .ungrab_pointer(CURRENT_TIME)
        .expect("UngrabPointer")
        .check()
        .expect("UngrabPointer check");
}

fn press_combo(client: &Client, keys: &[u32]) {
    let keycodes: Vec<u8> = keys
        .iter()
        .map(|&keysym| {
            keycode_for_keysym(client, keysym)
                .unwrap_or_else(|| panic!("no keycode for keysym {keysym:#x}"))
        })
        .collect();
    common::tap_keys(client, &keycodes);
}

#[test]
fn default_exit_keybinding_opens_the_dialog_and_escape_cancels() {
    let (_xvfb, mut wm, client) = start_env();

    // The minimal config has no explicit exit binding; the in-memory default
    // migration must add Mod4+Shift+E without rewriting the file.
    press_combo(&client, &[sym::SUPER_L, sym::SHIFT_L, u32::from(b'E')]);
    let dialog = wait_dialog(&client);
    assert!(window_exists(client.conn(), dialog));
    assert!(wm.alive(), "opening the dialog must not exit the WM");

    let escape = keycode_for_keysym(&client, KEYSYM_ESCAPE).expect("Escape key");
    tap_key(&client, escape);
    wait_dialog_gone(&client);
    assert!(
        wm.alive(),
        "cancelling the dialog must leave the WM running"
    );
}

#[test]
fn ipc_exit_opens_a_rendered_centered_dialog_and_escape_restores_focus() {
    let (xvfb, mut wm, client) = start_env();
    let probe = Client::connect(&xvfb);

    let win = client.create_window("exit-cancel-window", false);
    client.map_window(win);
    client.wait_tiled(win);
    client.wait_focus(win);

    send_exit(&wm.socket);
    let dialog = wait_dialog(&client);
    assert!(
        wm.alive(),
        "an IPC Exit request is only a request; it must wait for confirmation"
    );
    let dialogs = count_dialogs(&client);
    assert_eq!(dialogs, 1, "exactly one confirmation dialog must be open");

    // Geometry: centered on the active 1280x720 monitor and the configured
    // dialog size, not somewhere off-screen or at 0,0.
    wait_for(|| {
        let (_x, y, width, height) = dialog_geometry(&client, dialog);
        (width == DIALOG_WIDTH && height == DIALOG_HEIGHT && y == (720 - 200) / 2).then_some(())
    })
    .expect("the dialog must have the configured size and monitor-centered position");
    let (x, y, width, height) = dialog_geometry(&client, dialog);
    assert_eq!(width, DIALOG_WIDTH);
    assert_eq!(height, DIALOG_HEIGHT);
    assert_eq!(y, (720 - DIALOG_HEIGHT as i16) / 2);
    assert_eq!(
        x,
        (1280 - DIALOG_WIDTH as i16) / 2,
        "dialog must be horizontally centered on the active monitor"
    );

    // Real rendering: the dialog must contain more than one color (background,
    // border, text and buttons), not an empty black window.
    wait_for(|| {
        let image = client
            .conn()
            .get_image(
                ImageFormat::Z_PIXMAP,
                dialog,
                0,
                0,
                DIALOG_WIDTH,
                DIALOG_HEIGHT,
                u32::MAX,
            )
            .ok()?
            .reply()
            .ok()?;
        let first = image.data.get(..4)?;
        let different = image
            .data
            .as_chunks::<4>()
            .0
            .iter()
            .any(|pixel| pixel.as_slice() != first);
        different.then_some(())
    })
    .expect("the dialog must render visible title/body/button pixels");

    // Keyboard is grabbed by the dialog, the pointer is not grabbed/confined.
    client.wait_focus(dialog);
    probe_keyboard_held(&probe);
    probe_pointer_free(&probe);
    pointer_move(&client, 20, 700);
    wait_for(|| {
        client
            .pointer_position()
            .filter(|&(px, py)| px == 20 && py == 700)
            .map(|_| ())
    })
    .expect("the pointer must move freely while the dialog is open");
    assert!(find_dialog(&client) == Some(dialog));

    let escape = keycode_for_keysym(&client, KEYSYM_ESCAPE).expect("Escape key");
    tap_key(&client, escape);
    wait_dialog_gone(&client);
    assert!(!window_exists(client.conn(), dialog));
    assert!(wm.alive(), "Escape must cancel, never shut down");
    assert!(
        wm.socket.exists(),
        "the IPC socket must stay alive after a cancelled dialog"
    );
    client.wait_focus(win);
    probe_keyboard_free(&probe);
    probe_pointer_free(&probe);
}

#[test]
fn cancel_button_click_restores_focus_and_keeps_the_wm_running() {
    let (xvfb, mut wm, client) = start_env();
    let probe = Client::connect(&xvfb);

    let win = client.create_window("exit-button-cancel-window", false);
    client.map_window(win);
    client.wait_tiled(win);
    client.wait_focus(win);

    send_exit(&wm.socket);
    let dialog = wait_dialog(&client);
    client.wait_focus(dialog);
    let (dx, dy, _, _) = dialog_geometry(&client, dialog);
    let cancel = cancel_button_rect();
    let (cx, cy) = cancel.center();
    click_at(&client, dx + cx, dy + cy);

    wait_dialog_gone(&client);
    assert!(wm.alive(), "clicking Abbrechen must not shut down");
    assert!(wm.socket.exists());
    client.wait_focus(win);
    probe_keyboard_free(&probe);
    probe_pointer_free(&probe);

    // After a cancellation the WM is back in a normal state and a fresh exit
    // request opens one new dialog (no stale closed-dialog state).
    send_exit(&wm.socket);
    let second = wait_dialog(&client);
    assert_ne!(second, dialog);
    assert_eq!(count_dialogs(&client), 1);
    let escape = keycode_for_keysym(&client, KEYSYM_ESCAPE).expect("Escape key");
    tap_key(&client, escape);
    wait_dialog_gone(&client);
    assert!(wm.alive());
    client.wait_focus(win);
}

#[test]
fn refused_keyboard_grab_keeps_the_foreign_grab_and_still_cancels() {
    let (xvfb, mut wm, client) = start_env();
    let holder = Client::connect(&xvfb);
    let probe = Client::connect(&xvfb);

    let win = client.create_window("exit-refused-grab-window", false);
    client.map_window(win);
    client.wait_tiled(win);
    client.wait_focus(win);

    // Another client owns the keyboard before the dialog opens.
    let reply = holder
        .conn()
        .grab_keyboard(
            false,
            holder.root,
            CURRENT_TIME,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
        )
        .expect("GrabKeyboard")
        .reply()
        .expect("GrabKeyboard reply");
    assert_eq!(reply.status, GrabStatus::SUCCESS);
    holder.conn().flush().expect("flush holder grab");

    send_exit(&wm.socket);
    let dialog = wait_dialog(&client);
    client.wait_focus(dialog);
    // The dialog's GrabKeyboard was refused; it must not pretend to own the
    // keyboard or release the other client's grab.
    probe_keyboard_held(&probe);

    // Cancel with the pointer while the foreign keyboard grab is still held.
    let (dx, dy, _, _) = dialog_geometry(&client, dialog);
    let cancel = cancel_button_rect();
    let (cx, cy) = cancel.center();
    click_at(&client, dx + cx, dy + cy);
    wait_dialog_gone(&client);
    assert!(wm.alive());
    assert!(wm.socket.exists());
    client.wait_focus(win);
    probe_keyboard_held(&probe);

    // Releasing the real owner returns the keyboard to normal, and the dialog
    // left no grab of its own behind.
    holder
        .conn()
        .ungrab_keyboard(CURRENT_TIME)
        .expect("UngrabKeyboard")
        .check()
        .expect("UngrabKeyboard check");
    holder.conn().flush().expect("flush holder ungrab");
    wait_for(|| {
        let reply = probe
            .conn()
            .grab_keyboard(
                false,
                probe.root,
                CURRENT_TIME,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
            )
            .expect("GrabKeyboard")
            .reply()
            .expect("GrabKeyboard reply");
        if reply.status == GrabStatus::SUCCESS {
            probe
                .conn()
                .ungrab_keyboard(CURRENT_TIME)
                .expect("UngrabKeyboard")
                .check()
                .expect("UngrabKeyboard check");
            probe.conn().flush().expect("flush probe ungrab");
            Some(())
        } else {
            None
        }
    })
    .expect("the keyboard must be free after the foreign grab is released");
    probe_pointer_free(&probe);
}

#[test]
fn repeated_exit_requests_keep_one_dialog_and_confirm_shuts_down_cleanly() {
    let (xvfb, mut wm, client) = start_env_with_bar();
    let probe = Client::connect(&xvfb);

    let win1 = client.create_window("exit-confirm-window-1", false);
    client.map_window(win1);
    client.wait_tiled(win1);
    client.wait_focus(win1);

    // The bar is running as its own EWMH dock.
    let dock = wait_for(|| find_dock_window(&client)).expect("the bar dock must be mapped");

    // EWMH state established by the WM before shutdown.
    let supporting = property_u32(client.conn(), client.root, "_NET_SUPPORTING_WM_CHECK")
        .expect("_NET_SUPPORTING_WM_CHECK must point at the helper window");
    assert!(window_exists(client.conn(), supporting));
    for property in [
        "_NET_SUPPORTED",
        "_NET_SUPPORTING_WM_CHECK",
        "_NET_ACTIVE_WINDOW",
        "_NET_CLIENT_LIST",
        "_NET_DESKTOP_NAMES",
        "_NET_NUMBER_OF_DESKTOPS",
        "_NET_CURRENT_DESKTOP",
        "_I3NEU_WM_PID",
    ] {
        assert!(
            property_exists(client.conn(), client.root, property),
            "{property} must exist while the WM runs"
        );
    }
    assert!(
        property_exists(client.conn(), client.root, "_NET_CLIENT_LIST")
            && property_u32(client.conn(), client.root, "_NET_SUPPORTING_WM_CHECK").is_some()
    );

    send_exit(&wm.socket);
    let dialog = wait_dialog(&client);
    client.wait_focus(dialog);

    // Duplicate requests while the dialog is open must not open a second
    // dialog or queue another confirmation.
    send_exit(&wm.socket);
    send_exit(&wm.socket);
    thread::sleep(Duration::from_millis(150));
    assert_eq!(
        count_dialogs(&client),
        1,
        "repeated exit requests must never create a second dialog"
    );
    assert_eq!(find_dialog(&client), Some(dialog));
    assert!(wm.alive());

    // Normal WM events (mapping and tiling a new client) keep being processed
    // while the modal dialog is open; focus stays on the dialog.
    let win2 = client.create_window("exit-confirm-window-2", false);
    client.map_window(win2);
    let win2_rect = client.wait_tiled(win2);
    assert!(!win2_rect.is_degenerate());
    client.wait_focus(dialog);
    assert_eq!(count_dialogs(&client), 1);
    let win2_rect_before_exit = client.geometry(win2).expect("win2 geometry");
    let win1_rect_before_exit = client.geometry(win1).expect("win1 geometry");

    // Enter confirms.
    let enter = keycode_for_keysym(&client, sym::RETURN).expect("Return key");
    tap_key(&client, enter);
    let status = wm
        .wait_exit(Duration::from_secs(10))
        .expect("confirming the dialog must terminate the WM process");
    assert!(
        status.success(),
        "controlled shutdown must exit cleanly, got {status}"
    );
    assert!(
        !wm.socket.exists(),
        "the IPC socket file must be removed on shutdown"
    );

    // Clients and the X server are untouched: no window was closed or moved.
    assert_eq!(client.geometry(win1), Some(win1_rect_before_exit));
    assert_eq!(client.geometry(win2), Some(win2_rect_before_exit));
    assert!(
        client.is_viewable(win1),
        "client window 1 must remain mapped"
    );
    assert!(
        client.is_viewable(win2),
        "client window 2 must remain mapped"
    );
    assert!(
        client.conn().query_tree(client.root).is_ok(),
        "the X server must remain alive and responsive"
    );
    let extra = client.create_window("post-shutdown-probe", true);
    assert!(window_exists(client.conn(), extra));

    // Bar and EWMH helper windows are gone.
    wait_for(|| (!window_exists(client.conn(), dock)).then_some(()))
        .expect("the bar dock window must be destroyed on shutdown");
    wait_for(|| (!window_exists(client.conn(), supporting)).then_some(()))
        .expect("the EWMH supporting window must be destroyed on shutdown");

    // All own EWMH root properties and the PID property are removed.
    for property in [
        "_NET_SUPPORTED",
        "_NET_SUPPORTING_WM_CHECK",
        "_NET_ACTIVE_WINDOW",
        "_NET_CLIENT_LIST",
        "_NET_DESKTOP_NAMES",
        "_NET_NUMBER_OF_DESKTOPS",
        "_NET_CURRENT_DESKTOP",
        "_I3NEU_WM_PID",
    ] {
        assert!(
            !property_exists(client.conn(), client.root, property),
            "{property} must be removed on shutdown"
        );
    }

    // Root event subscriptions (SubstructureRedirect etc.) are gone.
    let attrs = client
        .conn()
        .get_window_attributes(client.root)
        .expect("GetWindowAttributes")
        .reply()
        .expect("GetWindowAttributes reply");
    assert_eq!(
        u32::from(attrs.all_event_masks) & u32::from(EventMask::SUBSTRUCTURE_REDIRECT),
        0,
        "the WM's root event mask must be cleared on shutdown"
    );

    // Passive keyboard and button grabs are released, and no active grab is
    // left behind.
    let e_code = keycode_for_keysym(&client, u32::from(b'E')).expect("E keycode");
    let shift_bit = slot_bit_for_keysym(&client, sym::SHIFT_L).expect("Shift modifier slot");
    let super_bit = slot_bit_for_keysym(&client, sym::SUPER_L).expect("Super modifier slot");
    let exit_mask = ModMask::from(shift_bit | super_bit);
    probe
        .conn()
        .grab_key(
            true,
            probe.root,
            exit_mask,
            e_code,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
        )
        .expect("GrabKey")
        .check()
        .expect("the WM's key grab must have been released");
    probe
        .conn()
        .ungrab_key(e_code, probe.root, exit_mask)
        .expect("UngrabKey");
    probe
        .conn()
        .grab_button(
            true,
            probe.root,
            EventMask::BUTTON_PRESS,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
            Window::from(0u32),
            x11rb::protocol::xproto::Cursor::from(0u32),
            ButtonIndex::from(1u8),
            ModMask::from(0u16),
        )
        .expect("GrabButton")
        .check()
        .expect("the WM's passive button grab must have been released");
    probe
        .conn()
        .ungrab_button(ButtonIndex::from(1u8), probe.root, ModMask::from(0u16))
        .expect("UngrabButton");
    probe_keyboard_free(&probe);
    probe_pointer_free(&probe);

    // Repeated shutdown works as well: a fresh WM can take over the same X
    // server (the root is usable) and shut down cleanly by the confirm button.
    let config2 = unique("exit-second-config.toml");
    std::fs::write(
        &config2,
        "[terminal]\ncommand = \"xterm\"\n\n[bar]\nenabled = false\n",
    )
    .expect("write second config");
    let mut wm2 = Wm::start_with(&xvfb, Some(&config2));
    let socket2 = wm2.socket.clone();
    send_exit(&socket2);
    let dialog2 = wait_dialog(&client);
    client.wait_focus(dialog2);
    let (dx, dy, _, _) = dialog_geometry(&client, dialog2);
    let confirm = confirm_button_rect();
    let (bx, by) = confirm.center();
    click_at(&client, dx + bx, dy + by);
    let status2 = wait_exit_after_shutdown(&mut wm2);
    assert!(status2.success(), "second WM must also shut down cleanly");
    assert!(!socket2.exists(), "second IPC socket must be removed");
    assert!(client.is_viewable(win1));
    assert!(client.is_viewable(win2));
}

/// Whether another client can install its own passive grab for `button` on
/// the root with no modifiers. Returns true when the grab was granted (and
/// cleaned up again), false when the WM still holds a conflicting grab.
fn probe_button_grab_free(client: &Client, button: u8) -> bool {
    let button_index = ButtonIndex::from(button);
    let modifiers = ModMask::from(0u16);
    let granted = client
        .conn()
        .grab_button(
            false,
            client.root,
            EventMask::BUTTON_PRESS,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
            Window::from(0u32),
            x11rb::protocol::xproto::Cursor::from(0u32),
            button_index,
            modifiers,
        )
        .map_err(|err| err.to_string())
        .and_then(|cookie| cookie.check().map_err(|err| err.to_string()))
        .is_ok();
    if granted {
        let _ = client
            .conn()
            .ungrab_button(button_index, client.root, modifiers);
        let _ = client.conn().flush();
    }
    granted
}

#[test]
fn buffered_confirmation_event_shuts_down_without_waiting_for_another_event() {
    let xvfb = Xvfb::try_start().expect("Xvfb must start for the exit-dialog tests");
    // The test hook pauses before the pre-poll drain while the dialog is open,
    // so the confirmation key event arrives while the WM is still before that
    // drain. The loop must notice the confirmation after draining buffered
    // events and must not block in poll() waiting for another X11 event.
    let mut wm = Wm::start_with_env(
        &xvfb,
        Some(&common::hermetic_config()),
        &[("I3NEU_TEST_PAUSE_BEFORE_DRAIN_MS", "600")],
    );
    let client = Client::connect(&xvfb);

    send_exit(&wm.socket);
    let dialog = wait_dialog(&client);
    client.wait_focus(dialog);

    // Send the confirming key while the WM is in the pause before the drain.
    let enter = keycode_for_keysym(&client, sym::RETURN).expect("Return key");
    tap_key(&client, enter);

    let status = wm
        .wait_exit(Duration::from_secs(5))
        .expect("buffered exit confirmation must shut the WM down without another X11 event");
    assert!(
        status.success(),
        "controlled shutdown after a buffered event must exit cleanly, got {status}"
    );
}

#[test]
fn background_clicks_are_suppressed_while_dialog_is_open_but_dialog_buttons_work() {
    let (_xvfb, mut wm, client) = start_env();
    let probe = Client::connect(&_xvfb);

    let app = client.create_click_tracker("modal-click-target");
    client.map_window(app);
    client.wait_tiled(app);
    client.wait_focus(app);

    send_exit(&wm.socket);
    let dialog = wait_dialog(&client);
    client.wait_focus(dialog);
    probe_pointer_free(&probe);

    // While the dialog is open, the temporary passive grab for a non-primary
    // button is held by the WM (still without any active pointer grab).
    wait_for(|| (!probe_button_grab_free(&probe, 3)).then_some(()))
        .expect("the dialog must temporarily grab mouse button 3 on the root window");

    // A left click on the background application must not reach the app.
    click_at(&client, 50, 50);
    let (presses, releases) = client.wait_for_button_events(Duration::from_millis(300));
    assert!(
        presses.is_empty() && releases.is_empty(),
        "background left click leaked through the modal dialog: presses={presses:?} releases={releases:?}"
    );

    // The same holds for another mouse button.
    pointer_move(&client, 50, 50);
    pointer_button(&client, BUTTON_PRESS, 3, 50, 50);
    pointer_button(&client, BUTTON_RELEASE, 3, 50, 50);
    let (presses, releases) = client.wait_for_button_events(Duration::from_millis(300));
    assert!(
        presses.is_empty() && releases.is_empty(),
        "background button-3 click leaked through the modal dialog: presses={presses:?} releases={releases:?}"
    );

    // The dialog's own cancel button still receives clicks and works.
    let (dx, dy, _, _) = dialog_geometry(&client, dialog);
    let cancel = cancel_button_rect();
    let (cx, cy) = cancel.center();
    click_at(&client, dx + cx, dy + cy);
    wait_dialog_gone(&client);
    assert!(wm.alive(), "clicking Abbrechen must not shut down");
    client.wait_focus(app);

    // The temporary grabs are gone, and normal clicks pass through again.
    assert!(
        probe_button_grab_free(&probe, 3),
        "temporary dialog mouse grabs must be released when the dialog closes"
    );
    probe_pointer_free(&probe);
    click_at(&client, 50, 50);
    assert!(
        client.wait_for_button_press(app, Duration::from_secs(2)),
        "normal click-to-focus replay must work again after the dialog closes"
    );
}

#[test]
fn queued_ipc_actions_after_exit_do_not_mutate_the_session() {
    let (_xvfb, mut wm, client) = start_env();

    let win1 = client.create_window("queued-action-focus-1", false);
    let win2 = client.create_window("queued-action-focus-2", false);
    client.map_window(win1);
    client.map_window(win2);
    client.wait_tiled(win1);
    client.wait_tiled(win2);
    client.wait_focus(win2);

    // Hold a server grab so the WM's reply-waiting work at the top of the
    // loop (config reload re-reads the keyboard mapping) blocks until we
    // release it. This lets us queue Exit followed by FocusWindow in the same
    // action batch deterministically.
    client
        .conn()
        .grab_server()
        .expect("GrabServer")
        .check()
        .expect("GrabServer check");

    let mut conn = socket::connect(&wm.socket).expect("connect to the IPC socket");
    let reply = request(&mut conn, &Request::ReloadConfig);
    assert!(matches!(reply, Reply::Ok), "reload must succeed: {reply:?}");
    thread::sleep(Duration::from_millis(150));

    let reply = request(&mut conn, &Request::Exit);
    assert!(
        matches!(reply, Reply::Ok),
        "exit must be accepted: {reply:?}"
    );
    let reply = request(&mut conn, &Request::FocusWindow { window_id: win1 });
    assert!(
        matches!(reply, Reply::Ok),
        "focus action must be queued: {reply:?}"
    );

    client
        .conn()
        .ungrab_server()
        .expect("UngrabServer")
        .check()
        .expect("UngrabServer check");

    let dialog = wait_dialog(&client);
    client.wait_focus(dialog);
    // Give the event loop time to finish the whole queued action batch.
    thread::sleep(Duration::from_millis(200));

    let Reply::Windows { windows } = request(&mut conn, &Request::GetWindows { workspace: None })
    else {
        panic!("GetWindows reply expected");
    };
    let focused: Vec<u32> = windows
        .iter()
        .filter(|window| window.focused)
        .map(|window| window.window_id)
        .collect();
    assert_eq!(
        focused,
        vec![win2],
        "queued action after Exit must be ignored while the dialog is open"
    );

    let escape = keycode_for_keysym(&client, KEYSYM_ESCAPE).expect("Escape key");
    tap_key(&client, escape);
    wait_dialog_gone(&client);
    assert!(wm.alive(), "cancelling the dialog must keep the WM running");
    client.wait_focus(win2);
}

// The second WM lives inside the logout test above; this helper keeps the
// process-exit assertion in one place.
fn wait_exit_after_shutdown(wm: &mut Wm) -> std::process::ExitStatus {
    wm.wait_exit(Duration::from_secs(10))
        .expect("the second WM must exit after confirmation")
}
