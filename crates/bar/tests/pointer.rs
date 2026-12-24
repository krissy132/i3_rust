#![cfg(not(target_os = "windows"))]

//! Real pointer-grab integration tests for the status bar.
//!
//! Each test starts its own X server and drives the pointer with XTEST, so the
//! grab state, pointer confinement and drag lifecycle are verified against the
//! server itself, never by inspecting the bar's internal fields.

use std::io::{BufRead, BufReader};
use std::os::unix::net::UnixStream;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use i3neu_bar::Bar;
use i3neu_bar::config::BarConfig;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, EventMask, GrabMode, GrabStatus, MapState, Window};
use x11rb::protocol::xtest;
use x11rb::rust_connection::RustConnection;

fn connect_with_retry(display: &str) -> (RustConnection, usize) {
    let mut last_error = None;
    for _ in 0..100 {
        match x11rb::connect(Some(display)) {
            Ok(connection) => return connection,
            Err(error) => {
                last_error = Some(error);
                thread::sleep(Duration::from_millis(10));
            }
        }
    }
    panic!(
        "could not connect to display {display}: {}",
        last_error.expect("a connection error must be recorded")
    );
}

fn wait_for<T>(mut check: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(value) = check() {
            return Some(value);
        }
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

struct TestDisplay {
    child: Child,
    name: String,
}

impl TestDisplay {
    fn start() -> Self {
        Self::start_xvfb(800, 600)
    }

    fn start_xvfb(width: u16, height: u16) -> Self {
        let screen = format!("{width}x{height}x24");
        let mut child = Command::new("Xvfb")
            .args([
                "-displayfd",
                "1",
                "-screen",
                "0",
                &screen,
                "-nolisten",
                "tcp",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("Xvfb must be available for the bar pointer tests");
        let name = read_display_name(&mut child);
        Self { child, name }
    }
}

impl Drop for TestDisplay {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(format!(
            "/tmp/.X11-unix/X{}",
            self.name.trim_start_matches(':')
        ));
    }
}

/// Xephyr gives us a resizable RandR display for the screen-change abort test.
struct NestedDisplay {
    _host: TestDisplay,
    child: Child,
    name: String,
}

impl NestedDisplay {
    fn start() -> Self {
        let host = TestDisplay::start_xvfb(1280, 1024);
        let mut child = Command::new("Xephyr")
            .args([
                "-displayfd",
                "1",
                "-screen",
                "800x600x24",
                "-resizeable",
                "-nolisten",
                "tcp",
            ])
            .env("DISPLAY", &host.name)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("Xephyr must be available for the RandR pointer test");
        let name = read_display_name(&mut child);
        Self {
            _host: host,
            child,
            name,
        }
    }
}

impl Drop for NestedDisplay {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn read_display_name(child: &mut Child) -> String {
    let stdout = child
        .stdout
        .take()
        .expect("display child stdout must be piped");
    let (tx, rx) = mpsc::channel();
    let _ = thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        if reader.read_line(&mut line).is_ok() {
            let _ = tx.send(line);
        }
    });
    let line = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the X server must report its display number");
    let number = line.trim();
    assert!(!number.is_empty(), "the X server reported an empty display");
    format!(":{number}")
}

struct RunningBar {
    shutdown: Arc<AtomicBool>,
    wakeup: Option<UnixStream>,
    done: mpsc::Receiver<anyhow::Result<()>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl RunningBar {
    fn stop(mut self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(mut wakeup) = self.wakeup.take() {
            let _ = std::io::Write::write(&mut wakeup, &[1]);
        }
        let result = self
            .done
            .recv_timeout(Duration::from_secs(5))
            .expect("the bar must stop after the shutdown signal");
        result.expect("the bar event loop must not fail");
        if let Some(thread) = self.thread.take() {
            thread.join().expect("the bar thread must not panic");
        }
    }
}

impl Drop for RunningBar {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(mut wakeup) = self.wakeup.take() {
            let _ = std::io::Write::write(&mut wakeup, &[1]);
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn start_bar(display: &str, mut config: BarConfig) -> RunningBar {
    config.draggable = true;
    config.modules.clear();
    let (bar_conn, screen_num) = connect_with_retry(display);
    let shutdown = Arc::new(AtomicBool::new(false));
    let (wakeup_reader, wakeup_writer) =
        UnixStream::pair().expect("create a shutdown wakeup socket pair");
    let mut bar = Bar::new(bar_conn, screen_num, config, Some(shutdown.clone()))
        .expect("must create the bar");
    bar.set_shutdown_wakeup(wakeup_reader);
    let (tx, rx) = mpsc::channel();
    let thread = thread::spawn(move || {
        let _ = tx.send(bar.run());
    });
    RunningBar {
        shutdown,
        wakeup: Some(wakeup_writer),
        done: rx,
        thread: Some(thread),
    }
}

fn dock_window(conn: &RustConnection, root: Window) -> Option<Window> {
    let children = conn.query_tree(root).ok()?.reply().ok()?.children;
    children.into_iter().find(|&window| {
        conn.get_window_attributes(window)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .is_some_and(|attributes| {
                attributes.override_redirect && attributes.map_state == MapState::VIEWABLE
            })
    })
}

fn geometry(conn: &RustConnection, window: Window) -> Option<(i16, i16, u16, u16)> {
    let reply = conn.get_geometry(window).ok()?.reply().ok()?;
    Some((reply.x, reply.y, reply.width, reply.height))
}

fn xtest_event(conn: &RustConnection, root: Window, type_: u8, detail: u8, x: i16, y: i16) {
    xtest::fake_input(conn, type_, detail, 0, root, x, y, 0)
        .expect("XTEST fake_input")
        .check()
        .expect("XTEST fake_input errored");
    conn.flush().expect("flush XTEST input");
}

fn pointer_move(conn: &RustConnection, root: Window, x: i16, y: i16) {
    xtest_event(
        conn,
        root,
        x11rb::protocol::xproto::MOTION_NOTIFY_EVENT,
        0,
        x,
        y,
    );
}

fn button(conn: &RustConnection, root: Window, press: bool, x: i16, y: i16) {
    let type_ = if press {
        x11rb::protocol::xproto::BUTTON_PRESS_EVENT
    } else {
        x11rb::protocol::xproto::BUTTON_RELEASE_EVENT
    };
    xtest_event(conn, root, type_, 1, x, y);
}

/// Try to actively grab the pointer and immediately release it if granted.
/// `SUCCESS` proves no other client currently holds the pointer.
fn probe_pointer_grab(conn: &RustConnection, root: Window) -> GrabStatus {
    let status = conn
        .grab_pointer(
            true,
            root,
            EventMask::NO_EVENT,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
            Window::from(0u32),
            x11rb::protocol::xproto::Cursor::from(0u32),
            x11rb::CURRENT_TIME,
        )
        .expect("GrabPointer")
        .reply()
        .expect("GrabPointer reply")
        .status;
    if status == GrabStatus::SUCCESS {
        conn.ungrab_pointer(x11rb::CURRENT_TIME)
            .expect("UngrabPointer")
            .check()
            .expect("UngrabPointer check");
        conn.flush().expect("flush pointer ungrab");
    }
    status
}

fn wait_pointer_grab_available(conn: &RustConnection, root: Window) {
    wait_for(|| (probe_pointer_grab(conn, root) == GrabStatus::SUCCESS).then_some(()))
        .expect("the pointer must not remain grabbed");
}

fn wait_pointer_grab_held_by_another(conn: &RustConnection, root: Window) {
    wait_for(|| (probe_pointer_grab(conn, root) != GrabStatus::SUCCESS).then_some(()))
        .expect("the bar must hold the pointer grab during an active drag");
}

fn pointer_root_position(conn: &RustConnection, root: Window) -> Option<(i16, i16)> {
    let reply = conn.query_pointer(root).ok()?.reply().ok()?;
    Some((reply.root_x, reply.root_y))
}

#[test]
fn bar_never_grabs_or_confines_the_pointer_at_rest_and_drags_with_a_temporary_grab() {
    let display = TestDisplay::start();
    let (conn, screen_num) = connect_with_retry(&display.name);
    let root = conn.setup().roots[screen_num].root;
    let _bar = start_bar(
        &display.name,
        BarConfig {
            position: "top".to_string(),
            height: 28,
            ..BarConfig::default()
        },
    );

    let dock = wait_for(|| dock_window(&conn, root)).expect("the bar must be mapped");
    let initial = geometry(&conn, dock).expect("bar geometry");
    assert_eq!(
        (initial.0, initial.1, initial.2, initial.3),
        (0, 0, 800, 28)
    );

    // At rest the pointer is completely free: another client can grab it.
    wait_pointer_grab_available(&conn, root);

    // Press on the bar starts the short-lived drag grab.
    pointer_move(&conn, root, 400, 14);
    button(&conn, root, true, 400, 14);
    wait_pointer_grab_held_by_another(&conn, root);

    // Move far outside the bar strip. With the old `confine_to = bar` the
    // pointer would be clamped to y < 28 and the bar could never move down.
    pointer_move(&conn, root, 400, 320);
    wait_for(|| {
        let (_, y, _, _) = geometry(&conn, dock)?;
        (y > 100).then_some(())
    })
    .expect("the dragged bar must follow the pointer below the bar strip");
    let (_, pointer_y) = pointer_root_position(&conn, root).expect("query pointer");
    assert!(
        pointer_y > 200,
        "the pointer was confined to the bar window (root y = {pointer_y})"
    );

    // Releasing button 1 releases the drag grab with the release timestamp.
    // The centre at y = 320 is closest to the bottom edge, so the bar docks
    // there instead of staying mid-screen.
    button(&conn, root, false, 400, 320);
    wait_pointer_grab_available(&conn, root);
    wait_for(|| {
        let (_, y, _, _) = geometry(&conn, dock)?;
        (y == 572).then_some(())
    })
    .expect("the bar must dock back to the nearest screen edge after the release");

    // A second drag proves the grab lifecycle is reusable and leaves no state
    // behind from the first drag.
    let (x, y, _, _) = geometry(&conn, dock).expect("bar geometry");
    let grab_x = x + 20;
    let grab_y = y + 10;
    pointer_move(&conn, root, grab_x, grab_y);
    button(&conn, root, true, grab_x, grab_y);
    wait_pointer_grab_held_by_another(&conn, root);
    pointer_move(&conn, root, grab_x, 100);
    wait_for(|| {
        let (_, y, _, _) = geometry(&conn, dock)?;
        (y < 300).then_some(())
    })
    .expect("the second drag must move the bar");
    button(&conn, root, false, grab_x, 100);
    wait_pointer_grab_available(&conn, root);
}

#[test]
fn bar_does_not_start_a_drag_when_the_pointer_grab_is_refused() {
    let display = TestDisplay::start();
    let (conn, screen_num) = connect_with_retry(&display.name);
    let root = conn.setup().roots[screen_num].root;
    let _bar = start_bar(
        &display.name,
        BarConfig {
            position: "top".to_string(),
            height: 28,
            ..BarConfig::default()
        },
    );
    let dock = wait_for(|| dock_window(&conn, root)).expect("the bar must be mapped");
    let initial = geometry(&conn, dock).expect("bar geometry");

    // Another client owns the pointer. `owner_events = true` still delivers
    // the press to the bar window, while the bar's own GrabPointer is refused.
    let reply = conn
        .grab_pointer(
            true,
            root,
            EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
            Window::from(0u32),
            x11rb::protocol::xproto::Cursor::from(0u32),
            x11rb::CURRENT_TIME,
        )
        .expect("GrabPointer")
        .reply()
        .expect("GrabPointer reply");
    assert_eq!(reply.status, GrabStatus::SUCCESS);

    pointer_move(&conn, root, 400, 14);
    button(&conn, root, true, 400, 14);
    pointer_move(&conn, root, 400, 250);
    thread::sleep(Duration::from_millis(200));
    assert_eq!(
        geometry(&conn, dock),
        Some(initial),
        "a refused grab must not start a drag"
    );

    button(&conn, root, false, 400, 250);
    conn.ungrab_pointer(x11rb::CURRENT_TIME)
        .expect("UngrabPointer")
        .check()
        .expect("UngrabPointer check");
    conn.flush().expect("flush pointer ungrab");

    // Once the pointer is free again the bar's own drag still works.
    pointer_move(&conn, root, 400, 14);
    button(&conn, root, true, 400, 14);
    wait_pointer_grab_held_by_another(&conn, root);
    pointer_move(&conn, root, 400, 260);
    wait_for(|| {
        let (_, y, _, _) = geometry(&conn, dock)?;
        (y > 50).then_some(())
    })
    .expect("the bar must drag normally after the competing grab is gone");
    button(&conn, root, false, 400, 260);
    wait_pointer_grab_available(&conn, root);
}

#[test]
fn bar_releases_an_active_pointer_grab_when_it_stops() {
    let display = TestDisplay::start();
    let (conn, screen_num) = connect_with_retry(&display.name);
    let root = conn.setup().roots[screen_num].root;
    let bar = start_bar(
        &display.name,
        BarConfig {
            position: "top".to_string(),
            height: 28,
            ..BarConfig::default()
        },
    );
    let dock = wait_for(|| dock_window(&conn, root)).expect("the bar must be mapped");

    pointer_move(&conn, root, 400, 14);
    button(&conn, root, true, 400, 14);
    wait_pointer_grab_held_by_another(&conn, root);
    pointer_move(&conn, root, 400, 180);
    wait_for(|| {
        let (_, y, _, _) = geometry(&conn, dock)?;
        (y > 50).then_some(())
    })
    .expect("the bar must be mid-drag before shutdown");

    // Stop the bar thread while the drag grab is still active.
    bar.stop();
    button(&conn, root, false, 400, 180);

    wait_pointer_grab_available(&conn, root);
    assert!(
        conn.get_window_attributes(dock)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .is_none(),
        "the bar window must be destroyed when the bar stops"
    );
}

#[test]
fn bar_aborts_a_drag_grab_and_realigns_on_screen_change() {
    let display = NestedDisplay::start();
    set_display_mode(&display.name, 800, 600);

    let (conn, screen_num) = connect_with_retry(&display.name);
    let root = conn.setup().roots[screen_num].root;
    let _bar = start_bar(
        &display.name,
        BarConfig {
            position: "bottom".to_string(),
            height: 20,
            ..BarConfig::default()
        },
    );
    let dock = wait_for(|| dock_window(&conn, root)).expect("the bar must be mapped");
    wait_for(|| {
        let (x, y, width, height) = geometry(&conn, dock)?;
        (x == 0 && y == 580 && width == 800 && height == 20).then_some(())
    })
    .expect("the bar must start at the bottom of the 800x600 display");

    pointer_move(&conn, root, 400, 590);
    button(&conn, root, true, 400, 590);
    wait_pointer_grab_held_by_another(&conn, root);
    pointer_move(&conn, root, 400, 300);
    wait_for(|| {
        let (_, y, _, _) = geometry(&conn, dock)?;
        (y < 500).then_some(())
    })
    .expect("the bar must be mid-drag before the screen changes");

    // A RandR screen change invalidates the drag coordinates and must abort
    // the grab rather than leave the pointer trapped on the old screen.
    set_display_mode(&display.name, 640, 480);
    wait_for(|| {
        let (x, y, width, height) = geometry(&conn, dock)?;
        (x == 0 && y == 460 && width == 640 && height == 20).then_some(())
    })
    .expect("the bar must follow the resized root window");
    wait_pointer_grab_available(&conn, root);
    button(&conn, root, false, 400, 300);
}

fn set_display_mode(display: &str, width: u16, height: u16) {
    let mode = format!("{width}x{height}");
    let output = Command::new("xrandr")
        .args(["--display", display, "--output", "default", "--mode", &mode])
        .output()
        .expect("xrandr must be available for the RandR integration test");
    assert!(
        output.status.success(),
        "xrandr must resize {display}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}
