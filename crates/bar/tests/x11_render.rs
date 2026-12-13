#[cfg(not(target_os = "windows"))]
use std::collections::HashMap;
#[cfg(not(target_os = "windows"))]
use std::io::{BufRead, BufReader};
#[cfg(not(target_os = "windows"))]
use std::process::{Child, Command, Stdio};
#[cfg(not(target_os = "windows"))]
use std::sync::{Arc, mpsc};
#[cfg(not(target_os = "windows"))]
use std::thread;
#[cfg(not(target_os = "windows"))]
use std::time::Duration;

#[cfg(not(target_os = "windows"))]
use i3neu_bar::config::{BarConfig, BarPadding, ModuleConfig};
#[cfg(not(target_os = "windows"))]
use i3neu_bar::modules::ModuleOutput;
#[cfg(not(target_os = "windows"))]
use i3neu_bar::render::BarRenderer;
#[cfg(not(target_os = "windows"))]
use x11rb::connection::Connection;
#[cfg(not(target_os = "windows"))]
use x11rb::protocol::xproto::{
    ConnectionExt, CreateWindowAux, EventMask, ImageFormat, ImageOrder, WindowClass,
};
#[cfg(not(target_os = "windows"))]
use x11rb::rust_connection::RustConnection;

#[cfg(not(target_os = "windows"))]
const WIDTH: u16 = 320;
#[cfg(not(target_os = "windows"))]
const HEIGHT: u16 = 28;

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

#[cfg(target_os = "windows")]
#[test]
fn renderer_uploads_masked_text_pixels_to_the_window() {
    // no-assert-ok: X11 is unsupported on this platform
    eprintln!("X11-TESTS-SKIPPED: X11 is unsupported on this platform (no X server)");
}

#[cfg(not(target_os = "windows"))]
struct TestDisplay {
    child: Child,
    name: String,
}

#[cfg(not(target_os = "windows"))]
impl TestDisplay {
    fn start() -> Self {
        let mut child = Command::new("Xvfb")
            .args([
                "-displayfd",
                "1",
                "-screen",
                "0",
                "320x64x24",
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
