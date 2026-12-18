#[cfg(not(target_os = "windows"))]
use std::collections::HashMap;
#[cfg(not(target_os = "windows"))]
use std::io::{BufRead, BufReader};
#[cfg(not(target_os = "windows"))]
use std::process::{Child, Command, Stdio};
#[cfg(not(target_os = "windows"))]
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(not(target_os = "windows"))]
use std::sync::{Arc, mpsc};
#[cfg(not(target_os = "windows"))]
use std::thread;
#[cfg(not(target_os = "windows"))]
use std::time::{Duration, Instant};

#[cfg(not(target_os = "windows"))]
use i3neu_bar::Bar;
#[cfg(not(target_os = "windows"))]
use i3neu_bar::config::{BarConfig, BarPadding, ModuleConfig};
#[cfg(not(target_os = "windows"))]
use i3neu_bar::modules::workspaces::WorkspacesModule;
use i3neu_bar::modules::{Module, ModuleOutput};
#[cfg(not(target_os = "windows"))]
use i3neu_bar::render::BarRenderer;
#[cfg(not(target_os = "windows"))]
use x11rb::connection::Connection;
#[cfg(not(target_os = "windows"))]
use x11rb::protocol::xproto::{
    AtomEnum, ConfigureWindowAux, ConnectionExt, CreateWindowAux, EventMask, ImageFormat,
    ImageOrder, MapState, Window, WindowClass,
};
#[cfg(not(target_os = "windows"))]
use x11rb::rust_connection::RustConnection;

#[cfg(not(target_os = "windows"))]
const WIDTH: u16 = 320;
#[cfg(not(target_os = "windows"))]
const HEIGHT: u16 = 28;

#[cfg(not(target_os = "windows"))]
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[cfg(not(target_os = "windows"))]
#[test]
fn renderer_uploads_masked_text_pixels_to_the_window() {
    let display = TestDisplay::start();
    let (conn, screen_num) = connect_with_retry(&display.name);
    let setup = conn.setup();
    let screen = &setup.roots[screen_num];
    let visual = screen
        .allowed_depths
        .iter()
        .flat_map(|depth| &depth.visuals)
        .find(|visual| visual.visual_id == screen.root_visual)
        .expect("root visual must be present in the X11 setup");
    let format = setup
        .pixmap_formats
        .iter()
        .find(|format| format.depth == screen.root_depth)
        .expect("root depth must have a pixmap format");
    let red_mask = visual.red_mask;
    let green_mask = visual.green_mask;
    let blue_mask = visual.blue_mask;
    let bits_per_pixel = format.bits_per_pixel as usize;
    let scanline_pad_bits = format.scanline_pad as usize;
    let image_byte_order = setup.image_byte_order;
    let root_depth = screen.root_depth;
    let root_visual = screen.root_visual;
    let default_colormap = screen.default_colormap;

    let window = conn.generate_id().expect("must generate a window id");
    conn.create_window(
        root_depth,
        window,
        screen.root,
        0,
        0,
        WIDTH,
        HEIGHT,
        0,
        WindowClass::INPUT_OUTPUT,
        root_visual,
        &CreateWindowAux::new()
            .override_redirect(1)
            .event_mask(EventMask::EXPOSURE),
    )
    .expect("must create the test window")
    .check()
    .expect("must create the test window");
    conn.map_window(window)
        .expect("must map the test window")
        .check()
        .expect("must map the test window");

    let mut config = BarConfig {
        background: "#112233".to_string(),
        foreground: "#ffffff".to_string(),
        font_size: 14,
        font_family: "DejaVuSans".to_string(),
        padding: BarPadding {
            left: 4,
            right: 4,
            top: 2,
            bottom: 2,
        },
        modules: vec![ModuleConfig {
            name: "test".to_string(),
            enabled: true,
            config: HashMap::new(),
        }],
        ..BarConfig::default()
    };
    config.update_interval_ms = 1_000;

    let conn = Arc::new(conn);
    let mut renderer = BarRenderer::new(
        conn.clone(),
        window,
        default_colormap,
        root_visual,
        root_depth,
        config,
        u32::from(WIDTH),
        u32::from(HEIGHT),
        screen_num,
    )
    .expect("must create the bar renderer");

    let mut outputs = HashMap::new();
    outputs.insert(
        "test".to_string(),
        ModuleOutput {
            text: "TEST".to_string(),
            fg: Some("#ffffff".to_string()),
            ..ModuleOutput::default()
        },
    );
    renderer
        .render(&outputs)
        .expect("must render the test text");

    let image = conn
        .get_image(ImageFormat::Z_PIXMAP, window, 0, 0, WIDTH, HEIGHT, u32::MAX)
        .expect("must request the rendered window")
        .reply()
        .expect("must receive the rendered window");

    let mask = red_mask | green_mask | blue_mask;
    let background = encode_color(0x11, red_mask)
        | encode_color(0x22, green_mask)
        | encode_color(0x33, blue_mask);
    let foreground = encode_color(0xFF, red_mask)
        | encode_color(0xFF, green_mask)
        | encode_color(0xFF, blue_mask);

    let mut changed_pixels = 0;
    let mut foreground_pixels = 0;
    for row in 0..usize::from(HEIGHT) {
        for column in 0..usize::from(WIDTH) {
            let pixel = decode_pixel(
                &image.data,
                row,
                column,
                usize::from(WIDTH),
                bits_per_pixel,
                scanline_pad_bits,
                image_byte_order,
            ) & mask;
            if pixel != background {
                changed_pixels += 1;
            }
            if pixel == foreground {
                foreground_pixels += 1;
            }
        }
    }

    assert!(
        changed_pixels > 0,
        "the rendered window must contain text pixels"
    );
    assert!(
        foreground_pixels > 0,
        "the rendered window must contain foreground-colored pixels"
    );
}

#[cfg(not(target_os = "windows"))]
#[test]
fn cached_glyphs_follow_the_baseline_after_height_resize() {
    let display = TestDisplay::start();
    let (conn, screen_num) = connect_with_retry(&display.name);
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let root_depth = screen.root_depth;
    let root_visual = screen.root_visual;
    let default_colormap = screen.default_colormap;
    let window = conn.generate_id().expect("must generate a window id");
    conn.create_window(
        root_depth,
        window,
        root,
        0,
        0,
        WIDTH,
        HEIGHT,
        0,
        WindowClass::INPUT_OUTPUT,
        root_visual,
        &CreateWindowAux::new().override_redirect(1),
    )
    .expect("must create the resize test window")
    .check()
    .expect("must create the resize test window");
    conn.map_window(window)
        .expect("must map the resize test window")
        .check()
        .expect("must map the resize test window");

    let config = BarConfig {
        background: "#000000".to_string(),
        foreground: "#ffffff".to_string(),
        font_size: 14,
        font_family: "DejaVuSans".to_string(),
        modules: vec![ModuleConfig {
            name: "test".to_string(),
            enabled: true,
            config: HashMap::new(),
        }],
        ..BarConfig::default()
    };
    let conn = Arc::new(conn);
    let mut renderer = BarRenderer::new(
        conn.clone(),
        window,
        default_colormap,
        root_visual,
        root_depth,
        config,
        u32::from(WIDTH),
        u32::from(HEIGHT),
        screen_num,
    )
    .expect("must create the resize renderer");
    let mut outputs = HashMap::new();
    outputs.insert(
        "test".to_string(),
        ModuleOutput {
            text: "A".to_string(),
            ..ModuleOutput::default()
        },
    );

    renderer
        .render(&outputs)
        .expect("must render at the initial height");
    let initial = changed_row_bounds(&conn, screen_num, window, WIDTH, HEIGHT)
        .expect("the initial glyph must have visible pixels");

    let resized_height = HEIGHT * 2;
    renderer
        .resize(u32::from(WIDTH), u32::from(resized_height))
        .expect("must resize the renderer");
    conn.configure_window(
        window,
        &ConfigureWindowAux::new()
            .width(u32::from(WIDTH))
            .height(u32::from(resized_height)),
    )
    .expect("must resize the test window")
    .check()
    .expect("must resize the test window");
    renderer
        .render(&outputs)
        .expect("must render the cached glyph at the new height");
    let resized = changed_row_bounds(&conn, screen_num, window, WIDTH, resized_height)
        .expect("the resized glyph must have visible pixels");

    let expected_shift = usize::from(HEIGHT) / 2;
    assert_eq!(
        resized.0 - initial.0,
        expected_shift,
        "the cached glyph top must follow the resized baseline"
    );
    assert_eq!(
        resized.1 - initial.1,
        expected_shift,
        "the cached glyph bottom must follow the resized baseline"
    );
}

#[cfg(not(target_os = "windows"))]
#[test]
fn bar_follows_root_resolution_changes() {
    let display = NestedDisplay::start();
    set_display_mode(&display.name, 800, 600);

    let (conn, screen_num) = connect_with_retry(&display.name);
    let root = conn.setup().roots[screen_num].root;
    let root_geometry = conn
        .get_geometry(root)
        .expect("must query the root geometry")
        .reply()
        .expect("must receive the root geometry");
    assert_eq!(root_geometry.width, 800);
    assert_eq!(root_geometry.height, 600);

    let (bar_conn, bar_screen_num) = connect_with_retry(&display.name);
    let shutdown = Arc::new(AtomicBool::new(false));
    let thread_shutdown = shutdown.clone();
    let (done_tx, done_rx) = mpsc::channel();
    let config = BarConfig {
        position: "bottom".to_string(),
        height: 20,
        font_family: "DejaVuSans".to_string(),
        modules: Vec::new(),
        ..BarConfig::default()
    };
    let thread = thread::spawn(move || {
        let bar = Bar::new(bar_conn, bar_screen_num, config, Some(thread_shutdown))
            .expect("must create the bar");
        let result = bar.run();
        done_tx.send(result).ok();
    });

    let bar_window = wait_for(|| find_dock_window(&conn, root)).expect("the bar must be mapped");
    let initial_geometry = conn
        .get_geometry(bar_window)
        .expect("must query the bar geometry")
        .reply()
        .expect("must receive the bar geometry");
    assert_eq!(initial_geometry.width, 800);
    assert_eq!(initial_geometry.height, 20);
    assert_eq!(initial_geometry.y, 580);

    set_display_mode(&display.name, 640, 480);

    wait_for(|| {
        let geometry = conn.get_geometry(bar_window).ok()?.reply().ok()?;
        (geometry.width == 640 && geometry.height == 20 && geometry.y == 460).then_some(())
    })
    .expect("the bar must follow the new root geometry");

    let partial_atom = conn
        .intern_atom(false, b"_NET_WM_STRUT_PARTIAL")
        .expect("must intern _NET_WM_STRUT_PARTIAL")
        .reply()
        .expect("must receive _NET_WM_STRUT_PARTIAL")
        .atom;
    wait_for(|| {
        let values = read_cardinals(&conn, bar_window, partial_atom, 12)?;
        (values.len() == 12 && values[3] == 20 && values[10] == 0 && values[11] == 640)
            .then_some(())
    })
    .expect("the strut must use the current root width");

    shutdown.store(true, Ordering::Release);
    // Wake the event loop if it is waiting for an X11 event.
    set_display_mode(&display.name, 800, 600);
    done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the bar must stop after the shutdown signal")
        .expect("the bar event loop must not fail");
    thread.join().expect("the bar thread must not panic");
}

#[cfg(not(target_os = "windows"))]
#[test]
fn workspace_occupancy_uses_only_the_ewmh_client_list() {
    let display = TestDisplay::start();
    let (conn, screen_num) = connect_with_retry(&display.name);
    let root = conn.setup().roots[screen_num].root;

    let managed = conn
        .generate_id()
        .expect("must generate a managed window id");
    let unmanaged = conn
        .generate_id()
        .expect("must generate an unmanaged window id");
    for window in [managed, unmanaged] {
        conn.create_window(
            conn.setup().roots[screen_num].root_depth,
            window,
            root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_OUTPUT,
            conn.setup().roots[screen_num].root_visual,
            &CreateWindowAux::new().override_redirect(1),
        )
        .expect("must create a test window")
        .check()
        .expect("must create a test window");
    }

    set_cardinal(&conn, root, "_NET_CURRENT_DESKTOP", &[0]);
    set_cardinal(&conn, root, "_NET_NUMBER_OF_DESKTOPS", &[3]);
    set_window_list(&conn, root, "_NET_CLIENT_LIST", &[managed]);
    set_cardinal(&conn, managed, "_NET_WM_DESKTOP", &[1]);
    // The unmanaged root child is on workspace 3. It must not make that
    // workspace appear occupied.
    set_cardinal(&conn, unmanaged, "_NET_WM_DESKTOP", &[2]);

    let mut config = HashMap::new();
    config.insert("show_empty".to_string(), toml::Value::Boolean(false));
    config.insert(
        "format_active".to_string(),
        toml::Value::String("[{num}]".to_string()),
    );
    config.insert(
        "format_inactive".to_string(),
        toml::Value::String("({num})".to_string()),
    );
    config.insert(
        "format_urgent".to_string(),
        toml::Value::String("!{num}!".to_string()),
    );
    let mut module = WorkspacesModule::new(&ModuleConfig {
        name: "workspaces".to_string(),
        enabled: true,
        config,
    });
    let ctx = i3neu_bar::modules::ModuleContext {
        conn: &conn,
        root,
        screen_num,
    };
    let output = module
        .update(&ctx)
        .expect("the workspaces module must update");
    assert_eq!(output.text, "[1](2)");

    set_atom_list(
        &conn,
        managed,
        "_NET_WM_STATE",
        &["_NET_WM_STATE_DEMANDS_ATTENTION"],
    );
    let output = module
        .update(&ctx)
        .expect("the workspaces module must update urgent state");
    assert_eq!(output.text, "[1]!2!");

    set_atom_list(&conn, managed, "_NET_WM_STATE", &[]);
    let output = module
        .update(&ctx)
        .expect("the workspaces module must clear urgent state");
    assert_eq!(output.text, "[1](2)");
}

#[cfg(not(target_os = "windows"))]
#[test]
fn current_desktop_property_change_refreshes_the_bar_immediately() {
    let display = TestDisplay::start();
    let (conn, screen_num) = connect_with_retry(&display.name);
    let root = conn.setup().roots[screen_num].root;

    set_cardinal(&conn, root, "_NET_CURRENT_DESKTOP", &[0]);
    set_cardinal(&conn, root, "_NET_NUMBER_OF_DESKTOPS", &[2]);

    let mut workspace_config = HashMap::new();
    workspace_config.insert(
        "format_active".to_string(),
        toml::Value::String("[{num}]".to_string()),
    );
    workspace_config.insert(
        "format_inactive".to_string(),
        toml::Value::String("({num})".to_string()),
    );
    let config = BarConfig {
        position: "bottom".to_string(),
        height: u32::from(HEIGHT),
        background: "#101010".to_string(),
        foreground: "#ffffff".to_string(),
        font_family: "DejaVuSans".to_string(),
        // The property event, not polling, must cause this refresh.
        update_interval_ms: 60_000,
        modules: vec![ModuleConfig {
            name: "workspaces".to_string(),
            enabled: true,
            config: workspace_config,
        }],
        ..BarConfig::default()
    };

    let (bar_conn, bar_screen_num) = connect_with_retry(&display.name);
    let shutdown = Arc::new(AtomicBool::new(false));
    let thread_shutdown = shutdown.clone();
    let (done_tx, done_rx) = mpsc::channel();
    let thread = thread::spawn(move || {
        let bar = Bar::new(bar_conn, bar_screen_num, config, Some(thread_shutdown))
            .expect("must create the bar");
        done_tx.send(bar.run()).ok();
    });

    let bar_window = wait_for(|| find_dock_window(&conn, root)).expect("the bar must be mapped");
    // Wait for the initial text render so a later image change can only come
    // from the property-event refresh.
    wait_for_rendered_bar(&conn, bar_window);
    let initial = capture_window(&conn, bar_window);

    set_cardinal(&conn, root, "_NET_CURRENT_DESKTOP", &[1]);
    let elapsed = wait_for_changed_frame(&conn, bar_window, &initial);
    assert!(
        elapsed < Duration::from_secs(1),
        "the workspace refresh took too long"
    );

    shutdown.store(true, Ordering::Release);
    done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the bar must stop after the shutdown signal")
        .expect("the bar event loop must not fail");
    thread.join().expect("the bar thread must not panic");
}

#[cfg(not(target_os = "windows"))]
#[test]
fn battery_charging_state_refreshes_within_the_dedicated_cadence() {
    let display = TestDisplay::start();
    let (conn, screen_num) = connect_with_retry(&display.name);
    let root = conn.setup().roots[screen_num].root;
    let fixture = BatteryFixture::new();

    let mut battery_config = HashMap::new();
    battery_config.insert(
        "bat_path".to_string(),
        toml::Value::String(fixture.path.to_string_lossy().into_owned()),
    );
    battery_config.insert("show_icon".to_string(), toml::Value::Boolean(false));
    battery_config.insert("show_percentage".to_string(), toml::Value::Boolean(true));
    battery_config.insert("low_threshold".to_string(), toml::Value::Integer(20));
    battery_config.insert("critical_threshold".to_string(), toml::Value::Integer(10));
    let config = BarConfig {
        position: "bottom".to_string(),
        height: u32::from(HEIGHT),
        background: "#101010".to_string(),
        foreground: "#ffffff".to_string(),
        font_family: "DejaVuSans".to_string(),
        // Only the battery module's dedicated cadence may trigger this update.
        update_interval_ms: 60_000,
        modules: vec![ModuleConfig {
            name: "battery".to_string(),
            enabled: true,
            config: battery_config,
        }],
        ..BarConfig::default()
    };

    let (bar_conn, bar_screen_num) = connect_with_retry(&display.name);
    let shutdown = Arc::new(AtomicBool::new(false));
    let thread_shutdown = shutdown.clone();
    let (done_tx, done_rx) = mpsc::channel();
    let thread = thread::spawn(move || {
        let bar = Bar::new(bar_conn, bar_screen_num, config, Some(thread_shutdown))
            .expect("must create the bar");
        done_tx.send(bar.run()).ok();
    });

    let bar_window = wait_for(|| find_dock_window(&conn, root)).expect("the bar must be mapped");
    // Wait for the initial text render before changing the fixture.
    wait_for_rendered_bar(&conn, bar_window);
    let charging = capture_window(&conn, bar_window);

    fixture.write_status("Discharging");
    let elapsed = wait_for_changed_frame(&conn, bar_window, &charging);
    assert!(
        elapsed <= Duration::from_millis(250),
        "the battery refresh exceeded its 250 ms detection bound"
    );

    shutdown.store(true, Ordering::Release);
    done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the bar must stop after the shutdown signal")
        .expect("the bar event loop must not fail");
    thread.join().expect("the bar thread must not panic");
}

#[cfg(target_os = "windows")]
#[test]
fn renderer_uploads_masked_text_pixels_to_the_window() {
    // no-assert-ok: X11 is unsupported on this platform
    eprintln!("X11-TESTS-SKIPPED: X11 is unsupported on this platform (no X server)");
}

#[cfg(target_os = "windows")]
#[test]
fn cached_glyphs_follow_the_baseline_after_height_resize() {
    // no-assert-ok: X11 is unsupported on this platform
    eprintln!("X11-TESTS-SKIPPED: X11 is unsupported on this platform (no X server)");
}

#[cfg(target_os = "windows")]
#[test]
fn workspace_occupancy_uses_only_the_ewmh_client_list() {
    // no-assert-ok: X11 is unsupported on this platform
    eprintln!("X11-TESTS-SKIPPED: X11 is unsupported on this platform (no X server)");
}

#[cfg(target_os = "windows")]
#[test]
fn current_desktop_property_change_refreshes_the_bar_immediately() {
    // no-assert-ok: X11 is unsupported on this platform
    eprintln!("X11-TESTS-SKIPPED: X11 is unsupported on this platform (no X server)");
}

#[cfg(target_os = "windows")]
#[test]
fn battery_charging_state_refreshes_within_the_dedicated_cadence() {
    // no-assert-ok: X11 is unsupported on this platform
    eprintln!("X11-TESTS-SKIPPED: X11 is unsupported on this platform (no X server)");
}

#[cfg(target_os = "windows")]
#[test]
fn bar_follows_root_resolution_changes() {
    // no-assert-ok: X11 is unsupported on this platform
    eprintln!("X11-TESTS-SKIPPED: X11 is unsupported on this platform (no X server)");
}

#[cfg(not(target_os = "windows"))]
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

#[cfg(not(target_os = "windows"))]
fn find_dock_window(conn: &RustConnection, root: Window) -> Option<Window> {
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

#[cfg(not(target_os = "windows"))]
fn read_cardinals(
    conn: &RustConnection,
    window: Window,
    property: u32,
    count: usize,
) -> Option<Vec<u32>> {
    let reply = conn
        .get_property(false, window, property, AtomEnum::CARDINAL, 0, count as u32)
        .ok()?
        .reply()
        .ok()?;
    reply.value32().map(|values| values.collect())
}

#[cfg(not(target_os = "windows"))]
fn set_cardinal(conn: &RustConnection, window: Window, name: &str, values: &[u32]) {
    let atom = conn
        .intern_atom(false, name.as_bytes())
        .expect("must intern a cardinal property")
        .reply()
        .expect("must receive a cardinal property")
        .atom;
    let data: Vec<u8> = values
        .iter()
        .flat_map(|value| value.to_ne_bytes())
        .collect();
    conn.change_property(
        x11rb::protocol::xproto::PropMode::REPLACE,
        window,
        atom,
        AtomEnum::CARDINAL,
        32,
        values.len() as u32,
        &data,
    )
    .expect("must set a cardinal property")
    .check()
    .expect("must set a cardinal property");
    conn.flush().expect("must flush property changes");
}

#[cfg(not(target_os = "windows"))]
fn set_window_list(conn: &RustConnection, window: Window, name: &str, values: &[Window]) {
    let atom = conn
        .intern_atom(false, name.as_bytes())
        .expect("must intern a window-list property")
        .reply()
        .expect("must receive a window-list property")
        .atom;
    let data: Vec<u8> = values
        .iter()
        .flat_map(|value| value.to_ne_bytes())
        .collect();
    conn.change_property(
        x11rb::protocol::xproto::PropMode::REPLACE,
        window,
        atom,
        AtomEnum::WINDOW,
        32,
        values.len() as u32,
        &data,
    )
    .expect("must set a window-list property")
    .check()
    .expect("must set a window-list property");
    conn.flush().expect("must flush property changes");
}

#[cfg(not(target_os = "windows"))]
fn set_atom_list(conn: &RustConnection, window: Window, property_name: &str, atom_names: &[&str]) {
    let property = conn
        .intern_atom(false, property_name.as_bytes())
        .expect("must intern an atom-list property")
        .reply()
        .expect("must receive an atom-list property")
        .atom;
    let atoms: Vec<u32> = atom_names
        .iter()
        .map(|name| {
            conn.intern_atom(false, name.as_bytes())
                .expect("must intern an atom-list value")
                .reply()
                .expect("must receive an atom-list value")
                .atom
        })
        .collect();
    let data: Vec<u8> = atoms.iter().flat_map(|atom| atom.to_ne_bytes()).collect();
    conn.change_property(
        x11rb::protocol::xproto::PropMode::REPLACE,
        window,
        property,
        AtomEnum::ATOM,
        32,
        atoms.len() as u32,
        &data,
    )
    .expect("must set an atom-list property")
    .check()
    .expect("must set an atom-list property");
    conn.flush().expect("must flush atom-list property changes");
}

#[cfg(not(target_os = "windows"))]
fn changed_row_bounds(
    conn: &RustConnection,
    screen_num: usize,
    window: Window,
    width: u16,
    height: u16,
) -> Option<(usize, usize)> {
    let setup = conn.setup();
    let screen = &setup.roots[screen_num];
    let visual = screen
        .allowed_depths
        .iter()
        .flat_map(|depth| &depth.visuals)
        .find(|visual| visual.visual_id == screen.root_visual)
        .expect("root visual must be present");
    let format = setup
        .pixmap_formats
        .iter()
        .find(|format| format.depth == screen.root_depth)
        .expect("root depth must have a pixmap format");
    let mask = visual.red_mask | visual.green_mask | visual.blue_mask;
    let image = conn
        .get_image(ImageFormat::Z_PIXMAP, window, 0, 0, width, height, u32::MAX)
        .expect("must capture resized text")
        .reply()
        .expect("must receive resized text");

    let mut top = None;
    let mut bottom = None;
    for row in 0..usize::from(height) {
        let row_changed = (0..usize::from(width)).any(|column| {
            decode_pixel(
                &image.data,
                row,
                column,
                usize::from(width),
                usize::from(format.bits_per_pixel),
                usize::from(format.scanline_pad),
                setup.image_byte_order,
            ) & mask
                != 0
        });
        if row_changed {
            top.get_or_insert(row);
            bottom = Some(row);
        }
    }
    top.map(|top| (top, bottom.unwrap_or(top)))
}

#[cfg(not(target_os = "windows"))]
fn capture_window(conn: &RustConnection, window: Window) -> Vec<u8> {
    conn.get_image(ImageFormat::Z_PIXMAP, window, 0, 0, WIDTH, HEIGHT, u32::MAX)
        .expect("must capture the bar window")
        .reply()
        .expect("must receive the bar window image")
        .data
}

#[cfg(not(target_os = "windows"))]
fn wait_for_rendered_bar(conn: &RustConnection, window: Window) {
    let mut previous = None;
    let mut stable_checks = 0_u8;
    wait_for(|| {
        let image = capture_window(conn, window);
        if previous.as_ref() == Some(&image) {
            stable_checks = stable_checks.saturating_add(1);
        } else {
            previous = Some(image.clone());
            stable_checks = 0;
        }

        let (pixels, _) = image.as_chunks::<4>();
        let first_pixel = *pixels.first()?;
        let rendered = pixels.iter().any(|pixel| *pixel != first_pixel);
        // Require several identical observations so a later image change
        // cannot be confused with the initial render still settling.
        (rendered && stable_checks >= 2).then_some(())
    })
    .expect("the bar must render its module text");
}

#[cfg(not(target_os = "windows"))]
fn wait_for_changed_frame(conn: &RustConnection, window: Window, initial: &[u8]) -> Duration {
    let started = Instant::now();
    let mut first_changed = None;
    let mut previous = None;
    let mut stable_checks = 0_u8;

    wait_for(|| {
        let image = capture_window(conn, window);
        if image == initial {
            previous = None;
            stable_checks = 0;
            return None;
        }

        if first_changed.is_none() {
            first_changed = Some(started.elapsed());
        }
        if previous.as_ref() == Some(&image) {
            stable_checks = stable_checks.saturating_add(1);
        } else {
            previous = Some(image.clone());
            stable_checks = 0;
        }

        // Wait for the changed frame to settle, but report the time of the
        // first changed frame so settling time does not distort the bound.
        (stable_checks >= 2).then_some(first_changed.unwrap_or_default())
    })
    .expect("the bar must render a changed, settled frame")
}

#[cfg(not(target_os = "windows"))]
struct BatteryFixture {
    path: std::path::PathBuf,
}

#[cfg(not(target_os = "windows"))]
impl BatteryFixture {
    fn new() -> Self {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "i3neu-bar-battery-test-{}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create battery fixture directory");
        std::fs::write(path.join("capacity"), "5\n").expect("write battery capacity");
        std::fs::write(path.join("status"), "Charging\n").expect("write charging status");
        Self { path }
    }

    fn write_status(&self, status: &str) {
        // Replace the fixture file atomically so the module can never observe
        // a truncated or empty status between writes.
        let temporary = self.path.join("status.tmp");
        std::fs::write(&temporary, format!("{status}\n")).expect("write battery status");
        std::fs::rename(&temporary, self.path.join("status")).expect("replace battery status");
    }
}

#[cfg(not(target_os = "windows"))]
impl Drop for BatteryFixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[cfg(not(target_os = "windows"))]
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

#[cfg(not(target_os = "windows"))]
struct TestDisplay {
    child: Child,
    name: String,
}

#[cfg(not(target_os = "windows"))]
impl TestDisplay {
    fn start() -> Self {
        Self::start_with_size(320, 64)
    }

    fn start_with_size(width: u16, height: u16) -> Self {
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
            .expect("Xvfb must be available for the X11 integration test");
        let stdout = child.stdout.take().expect("Xvfb stdout must be piped");
        let (display_tx, display_rx) = mpsc::channel();
        let _ = thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut display_number = String::new();
            if reader.read_line(&mut display_number).is_ok() {
                let _ = display_tx.send(display_number);
            }
        });

        let display_number = display_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("Xvfb must report its display number within ten seconds");
        let display_number = display_number.trim();
        assert!(
            !display_number.is_empty(),
            "Xvfb did not report a display number"
        );

        Self {
            child,
            name: format!(":{display_number}"),
        }
    }
}

#[cfg(not(target_os = "windows"))]
impl Drop for TestDisplay {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(not(target_os = "windows"))]
struct NestedDisplay {
    _host: TestDisplay,
    child: Child,
    name: String,
}

#[cfg(not(target_os = "windows"))]
impl NestedDisplay {
    fn start() -> Self {
        let host = TestDisplay::start_with_size(1280, 1024);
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
            .expect("Xephyr must be available for the RandR integration test");
        let stdout = child.stdout.take().expect("Xephyr stdout must be piped");
        let (display_tx, display_rx) = mpsc::channel();
        let _ = thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut display_number = String::new();
            if reader.read_line(&mut display_number).is_ok() {
                let _ = display_tx.send(display_number);
            }
        });

        let display_number = display_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("Xephyr must report its display number within ten seconds");
        let display_number = display_number.trim();
        assert!(
            !display_number.is_empty(),
            "Xephyr did not report a display number"
        );

        Self {
            _host: host,
            child,
            name: format!(":{display_number}"),
        }
    }
}

#[cfg(not(target_os = "windows"))]
impl Drop for NestedDisplay {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(not(target_os = "windows"))]
fn connect_with_retry(display: &str) -> (RustConnection, usize) {
    let mut last_error = None;
    for _ in 0..100 {
        match x11rb::connect(Some(display)) {
            Ok(connection) => return connection,
            Err(error) => {
                last_error = Some(error);
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
    panic!(
        "could not connect to Xvfb display {display}: {}",
        last_error.expect("a connection error must be recorded")
    );
}

#[cfg(not(target_os = "windows"))]
fn encode_color(component: u8, mask: u32) -> u32 {
    let shift = mask.trailing_zeros();
    let width = mask.count_ones();
    let maximum = (1u32 << width) - 1;
    ((u32::from(component) * maximum + 127) / 255) << shift
}

#[cfg(not(target_os = "windows"))]
fn decode_pixel(
    data: &[u8],
    row: usize,
    column: usize,
    width: usize,
    bits_per_pixel: usize,
    scanline_pad_bits: usize,
    byte_order: ImageOrder,
) -> u32 {
    let scanline_bits = width * bits_per_pixel;
    let stride = scanline_bits.div_ceil(scanline_pad_bits) * scanline_pad_bits / 8;
    let bytes_per_pixel = bits_per_pixel / 8;
    let offset = row * stride + column * bytes_per_pixel;
    let bytes = &data[offset..offset + bytes_per_pixel];

    match bits_per_pixel {
        8 => u32::from(bytes[0]),
        16 => {
            if byte_order == ImageOrder::LSB_FIRST {
                u32::from(bytes[0]) | (u32::from(bytes[1]) << 8)
            } else {
                u32::from(bytes[1]) | (u32::from(bytes[0]) << 8)
            }
        }
        24 => {
            if byte_order == ImageOrder::LSB_FIRST {
                u32::from(bytes[0]) | (u32::from(bytes[1]) << 8) | (u32::from(bytes[2]) << 16)
            } else {
                u32::from(bytes[2]) | (u32::from(bytes[1]) << 8) | (u32::from(bytes[0]) << 16)
            }
        }
        32 => {
            if byte_order == ImageOrder::LSB_FIRST {
                u32::from_le_bytes(bytes.try_into().expect("four pixel bytes"))
            } else {
                u32::from_be_bytes(bytes.try_into().expect("four pixel bytes"))
            }
        }
        _ => panic!("unsupported bits_per_pixel: {bits_per_pixel}"),
    }
}
