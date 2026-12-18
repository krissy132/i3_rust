//! X11 appearance reload tests against a real Xvfb server.
//!
//! These tests exercise the WM as a process: they reload its TOML config over
//! IPC, then inspect the live X server. The cursor resource itself is not
//! queryable through the core X11 protocol, so cursor coverage verifies the
//! controlled-failure logs and the WM's continued operation instead.

mod common;

#[cfg(not(unix))]
#[test]
fn x11_appearance_tests_require_unix() {
    println!("{}", common::SKIP_MSG);
    assert_ne!(
        std::env::consts::FAMILY,
        "unix",
        "the X11 appearance tests must only be compiled on Unix"
    );
}

#[cfg(unix)]
mod unix {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    use common::{Client, Wm, Xvfb};
    use i3neu_protocol::socket;
    use i3neu_protocol::{Reply, Request, decode_reply};
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{
        ConnectionExt, CreateWindowAux, Drawable, ImageFormat, Visualtype, WindowClass,
    };

    use super::common;

    const STARTUP_TIMEOUT: Duration = Duration::from_secs(15);
    const POLL_INTERVAL: Duration = Duration::from_millis(25);
    const SAMPLE_X: i16 = 640;
    const SAMPLE_Y: i16 = 360;

    struct TestEnv {
        // Field order matters: the WM must die before its X server.
        wm: Wm,
        _xvfb: Xvfb,
        client: Client,
        config_path: PathBuf,
    }

    fn setup(config: &str) -> TestEnv {
        let xvfb = Xvfb::start().expect("Xvfb must be available for X11 tests");
        let config_path = common::unique("appearance.toml");
        fs::write(&config_path, config).expect("write appearance test config");
        let wm = Wm::start_with(&xvfb, Some(&config_path));
        let client = Client::connect(&xvfb);
        TestEnv {
            wm,
            _xvfb: xvfb,
            client,
            config_path,
        }
    }

    fn reload(env: &TestEnv) {
        let mut conn = socket::connect(&env.wm.socket).expect("connect to the WM IPC socket");
        let request = serde_json::to_string(&Request::ReloadConfig).expect("encode reload request");
        conn.write_line(&request).expect("send reload request");
        let line = conn
            .read_line()
            .expect("read reload reply")
            .expect("WM closed without answering the reload request");
        let reply = decode_reply(&line).expect("decode reload reply");
        assert!(
            matches!(reply, Reply::Ok),
            "appearance reload was rejected: {reply:?}"
        );
    }

    fn write_and_reload(env: &TestEnv, config: &str) {
        fs::write(&env.config_path, config).expect("write reloaded appearance config");
        reload(env);
    }

    fn root_visual(client: &Client) -> Visualtype {
        let setup = client.conn().setup();
        let screen = setup
            .roots
            .iter()
            .find(|screen| screen.root == client.root)
            .expect("the client root must be present in the X11 setup");
        screen
            .allowed_depths
            .iter()
            .flat_map(|depth| &depth.visuals)
            .find(|visual| visual.visual_id == screen.root_visual)
            .copied()
            .expect("the root visual must be present in the X11 setup")
    }

    fn decode_pixel(client: &Client, data: &[u8]) -> u32 {
        let setup = client.conn().setup();
        let screen = setup
            .roots
            .iter()
            .find(|screen| screen.root == client.root)
            .expect("the client root must be present in the X11 setup");
        let format = setup
            .pixmap_formats
            .iter()
            .find(|format| format.depth == screen.root_depth)
            .expect("the root depth must have a pixmap format");
        let bits_per_pixel = usize::from(format.bits_per_pixel);
        let bytes_per_pixel = bits_per_pixel / 8;
        assert_eq!(bits_per_pixel % 8, 0, "unexpected bits per pixel");
        assert!(
            data.len() >= bytes_per_pixel,
            "GetImage returned a truncated pixel"
        );
        let bytes = &data[..bytes_per_pixel];
        let little_endian = u8::from(setup.image_byte_order)
            == u8::from(x11rb::protocol::xproto::ImageOrder::LSB_FIRST);
        match bits_per_pixel {
            16 => {
                if little_endian {
                    u32::from(bytes[0]) | (u32::from(bytes[1]) << 8)
                } else {
                    u32::from(bytes[1]) | (u32::from(bytes[0]) << 8)
                }
            }
            24 => {
                if little_endian {
                    u32::from(bytes[0]) | (u32::from(bytes[1]) << 8) | (u32::from(bytes[2]) << 16)
                } else {
                    u32::from(bytes[2]) | (u32::from(bytes[1]) << 8) | (u32::from(bytes[0]) << 16)
                }
            }
            32 => {
                if little_endian {
                    u32::from_le_bytes(bytes.try_into().expect("four pixel bytes"))
                } else {
                    u32::from_be_bytes(bytes.try_into().expect("four pixel bytes"))
                }
            }
            other => panic!("unsupported root bits per pixel: {other}"),
        }
    }

    fn sample_root_pixel(client: &Client, x: i16, y: i16) -> u32 {
        let reply = client
            .conn()
            .get_image(
                ImageFormat::Z_PIXMAP,
                Drawable::from(client.root),
                x,
                y,
                1,
                1,
                u32::MAX,
            )
            .expect("request root image")
            .reply()
            .expect("receive root image");
        decode_pixel(client, &reply.data)
    }

    fn channel(pixel: u32, mask: u32) -> u8 {
        if mask == 0 {
            return 0;
        }
        let shift = mask.trailing_zeros();
        let width = mask.count_ones();
        let maximum = if width == 32 {
            u32::MAX
        } else {
            (1u32 << width) - 1
        };
        let value = (pixel >> shift) & maximum;
        ((value * 255 + maximum / 2) / maximum) as u8
    }

    fn rgb_matches(pixel: u32, visual: &Visualtype, expected: (u8, u8, u8)) -> bool {
        let red = channel(pixel, visual.red_mask);
        let green = channel(pixel, visual.green_mask);
        let blue = channel(pixel, visual.blue_mask);
        red.abs_diff(expected.0) <= 2
            && green.abs_diff(expected.1) <= 2
            && blue.abs_diff(expected.2) <= 2
    }

    /// Expose a small area of the root so the server repaints it with the
    /// currently configured root background.
    fn repaint_root_area(env: &TestEnv) {
        let conn = env.client.conn();
        let setup = conn.setup();
        let screen = setup
            .roots
            .iter()
            .find(|screen| screen.root == env.client.root)
            .expect("the client root must be present in the X11 setup");
        let window = conn.generate_id().expect("generate repaint window ID");
        conn.create_window(
            screen.root_depth,
            window,
            screen.root,
            SAMPLE_X - 8,
            SAMPLE_Y - 8,
            16,
            16,
            0,
            WindowClass::INPUT_OUTPUT,
            screen.root_visual,
            &CreateWindowAux::new().override_redirect(1),
        )
        .expect("create repaint window")
        .check()
        .expect("repaint window creation was rejected");
        conn.map_window(window)
            .expect("map repaint window")
            .check()
            .expect("repaint window mapping was rejected");
        conn.unmap_window(window)
            .expect("unmap repaint window")
            .check()
            .expect("repaint window unmapping was rejected");
        conn.destroy_window(window)
            .expect("destroy repaint window")
            .check()
            .expect("repaint window destruction was rejected");
        conn.flush().expect("flush repaint requests");
        std::thread::sleep(Duration::from_millis(20));
    }

    fn wait_for_root_rgb(env: &TestEnv, expected: (u8, u8, u8)) {
        let visual = root_visual(&env.client);
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        let mut last = None;
        while Instant::now() < deadline {
            repaint_root_area(env);
            let pixel = sample_root_pixel(&env.client, SAMPLE_X, SAMPLE_Y);
            last = Some(pixel);
            if rgb_matches(pixel, &visual, expected) {
                return;
            }
            std::thread::sleep(POLL_INTERVAL);
        }
        let visual = root_visual(&env.client);
        panic!(
            "root background did not become {expected:?}; last pixel was {last:?}; \
             masks were r={:#x} g={:#x} b={:#x}; WM log: {}",
            visual.red_mask,
            visual.green_mask,
            visual.blue_mask,
            env.wm.stderr()
        );
    }

    fn wait_for_border_rgb(env: &TestEnv, expected: (u8, u8, u8)) {
        let visual = root_visual(&env.client);
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        let mut last = None;
        while Instant::now() < deadline {
            // (1, 1) is inside the focused window's two-pixel border while
            // avoiding the WM's one-pixel EWMH supporting window at (0, 0).
            let pixel = sample_root_pixel(&env.client, 1, 1);
            last = Some(pixel);
            if rgb_matches(pixel, &visual, expected) {
                return;
            }
            std::thread::sleep(POLL_INTERVAL);
        }
        panic!("focused border did not become {expected:?}; last pixel was {last:?}");
    }

    fn toml_string(value: &str) -> String {
        value.replace('\\', "\\\\").replace('"', "\\\"")
    }

    fn cursor_png(path: &Path) {
        cursor_png_with_size(path, 16, 16);
    }

    fn cursor_png_with_size(path: &Path, width: u32, height: u32) {
        let mut image = image::RgbaImage::new(width, height);
        for y in 0..height {
            for x in 0..width {
                image.put_pixel(x, y, image::Rgba([0xff, 0xff, 0xff, 0xff]));
            }
        }
        image
            .save_with_format(path, image::ImageFormat::Png)
            .expect("save cursor PNG");
    }

    fn transparent_cursor_png(path: &Path) {
        let mut image = image::RgbaImage::new(4, 4);
        for y in 0..4 {
            for x in 0..4 {
                image.put_pixel(x, y, image::Rgba([0xff, 0xff, 0xff, 0x00]));
            }
        }
        image
            .save_with_format(path, image::ImageFormat::Png)
            .expect("save transparent cursor PNG");
    }

    #[test]
    fn appearance_reload_updates_background_and_missing_section_restores_defaults() {
        let mut env = setup(
            "[terminal]\ncommand = \"xterm\"\n[bar]\nenabled = false\n\
             [appearance]\nfocus_border_color = \"#ff0000\"\n\
             unfocused_border_color = \"#00ff00\"\nbackground_color = \"#0000ff\"\n",
        );

        let managed = env.client.create_window("appearance-border", false);
        env.client.map_window(managed);
        env.client.wait_tiled(managed);

        // A reload must reach the live X server, not just the config model.
        write_and_reload(
            &env,
            "[terminal]\ncommand = \"xterm\"\n[bar]\nenabled = false\n\
             [appearance]\nfocus_border_color = \"#00ff00\"\n\
             unfocused_border_color = \"#ff0000\"\nbackground_color = \"#ff0000\"\n",
        );
        wait_for_border_rgb(&env, (0, 0xff, 0));

        // The tiled client covers the whole root. Unmap it so the next pixel
        // sample observes the root itself rather than the client's inherited
        // background.
        env.client.unmap_window(managed);
        wait_for_root_rgb(&env, (0xff, 0, 0));

        // Map it again to verify that removing the appearance section resets
        // the focused border to its documented default.
        env.client.map_window(managed);
        env.client.wait_tiled(managed);
        write_and_reload(
            &env,
            "[terminal]\ncommand = \"xterm\"\n[bar]\nenabled = false\n",
        );
        wait_for_border_rgb(&env, (0x78, 0xa9, 0xff));

        env.client.unmap_window(managed);
        wait_for_root_rgb(&env, (0x1e, 0x1e, 0x2e));

        assert!(env.wm.alive(), "WM died during an appearance reload");
    }

    #[test]
    fn invalid_cursor_reload_is_nonfatal_and_removing_it_restores_the_default() {
        // The file contains PNG data but deliberately has no `.png` suffix:
        // the WM must determine the format from the content, not the name.
        let cursor_path = common::unique("cursor.bin");
        cursor_png(&cursor_path);
        let missing_path = common::unique("missing-cursor.png");
        let oversized_path = common::unique("oversized-cursor.png");
        cursor_png_with_size(&oversized_path, 1025, 1);
        let transparent_path = common::unique("transparent-cursor.png");
        transparent_cursor_png(&transparent_path);

        let mut env = setup(&format!(
            "[terminal]\ncommand = \"xterm\"\n[bar]\nenabled = false\n\
             [appearance]\ncursor_image = \"{}\"\n",
            toml_string(&cursor_path.to_string_lossy())
        ));
        env.wm.wait_stderr("loaded cursor image");

        // The path is syntactically valid config, but the file does not exist.
        // The reload itself remains successful and the prior cursor stays in
        // use; the WM must neither die nor lose its root-window cursor.
        write_and_reload(
            &env,
            &format!(
                "[terminal]\ncommand = \"xterm\"\n[bar]\nenabled = false\n\
                 [appearance]\ncursor_image = \"{}\"\n",
                toml_string(&missing_path.to_string_lossy())
            ),
        );
        env.wm.wait_stderr("failed to load cursor image");
        assert!(env.wm.alive(), "WM died on an invalid cursor image reload");

        // Oversized images are rejected from their header dimensions, before
        // the full RGBA buffer is allocated.
        write_and_reload(
            &env,
            &format!(
                "[terminal]\ncommand = \"xterm\"\n[bar]\nenabled = false\n\
                 [appearance]\ncursor_image = \"{}\"\n",
                toml_string(&oversized_path.to_string_lossy())
            ),
        );
        env.wm.wait_stderr("cursor image is too large (1025x1)");
        assert!(env.wm.alive(), "WM died on an oversized cursor image");

        // A fully transparent image has no visible cursor pixels and must be
        // rejected rather than installed as an invisible cursor.
        write_and_reload(
            &env,
            &format!(
                "[terminal]\ncommand = \"xterm\"\n[bar]\nenabled = false\n\
                 [appearance]\ncursor_image = \"{}\"\n",
                toml_string(&transparent_path.to_string_lossy())
            ),
        );
        env.wm.wait_stderr("cursor image is completely transparent");
        assert!(env.wm.alive(), "WM died on a transparent cursor image");

        // Removing the cursor restores the X11 default. This also exercises
        // freeing the stale custom cursor after the root has been switched.
        write_and_reload(
            &env,
            "[terminal]\ncommand = \"xterm\"\n[bar]\nenabled = false\n",
        );
        env.wm.wait_stderr("reset cursor to the X11 default");
        assert!(env.wm.alive(), "WM died while resetting the cursor");

        let stderr = env.wm.stderr();
        assert!(
            !stderr.contains("BadMatch") && !stderr.contains("BadValue"),
            "the X server rejected a cursor request: {stderr}"
        );

        let _ = fs::remove_file(cursor_path);
        let _ = fs::remove_file(missing_path);
        let _ = fs::remove_file(oversized_path);
        let _ = fs::remove_file(transparent_path);
    }
}
