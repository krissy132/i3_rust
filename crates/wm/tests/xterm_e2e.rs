//! End-to-end test with **real** client processes: Xvfb + the real WM binary
//! + three real `xterm` processes.
//!
//! This is the acceptance scenario: three real terminals must be managed by
//! the running WM, tiled into the expected layout, reported through the real
//! IPC socket, cleaned up when the clients exit — with everything verified
//! over X11 and through IPC, never through internal data structures or mocks.
//!
//! Like every X11 scenario it runs through [`common::setup`]: on platforms
//! where X11 is unsupported the whole test is skipped loudly (marker printed),
//! everywhere else a broken environment fails the test.

mod common;

use std::process::Command;

use common::{SKIP_MSG, setup, wm_bin};
use i3neu_protocol::SOCKET_ENV_VAR;
#[cfg(unix)]
use i3neu_protocol::socket;
#[cfg(unix)]
use i3neu_protocol::{Reply, Request, decode_reply};
use i3neu_wm_core::Rect;

/// The expected tiling on the 1280x720 screen (see the task's acceptance
/// table): left half full height, right half split into top and bottom.
fn expected_rects() -> Vec<Rect> {
    vec![
        Rect::new(0, 0, 640, 720),
        Rect::new(640, 0, 640, 360),
        Rect::new(640, 360, 640, 360),
    ]
}

/// Send one request over the real IPC socket and read the (single) reply.
#[cfg(unix)]
fn request(conn: &mut socket::Conn, request: &Request) -> Reply {
    // Serialize without the trailing newline: `Conn::write_line` appends
    // exactly one line terminator — double-framing would desynchronize the
    // request/reply stream.
    let json = serde_json::to_string(request).expect("encode request");
    conn.write_line(&json).expect("write request");
    let line = conn
        .read_line()
        .expect("read reply")
        .expect("server closed without answering");
    decode_reply(&line).expect("server sent a malformed reply")
}

#[test]
fn three_real_xterms_tile_the_screen_and_are_reported_over_ipc() {
    let Some(mut env) = setup() else {
        // Only reachable on platforms without X11 support; setup() itself
        // prints the loud skip marker.
        println!("{SKIP_MSG}");
        return;
    };

    // 1+3. Three real xterm clients, each with a unique window title.
    let titles = ["xterm-e2e-a", "xterm-e2e-b", "xterm-e2e-c"];
    let mut xterms = Vec::new();
    for title in titles {
        let xterm = common::Xterm::start(&env.xvfb, title)
            .unwrap_or_else(|err| panic!("could not start a real xterm client: {err}"));
        xterms.push(xterm);
    }

    // 4. Wait until the X server reports three viewable top-level windows
    //    (i.e. the WM registered and mapped the real clients) and until the
    //    layout has settled into an exact, stable tiling.
    let wins = env.client.wait_viewable_children(3);
    assert_eq!(
        wins.len(),
        3,
        "exactly three top-level windows are expected, got: {wins:?}"
    );
    let rects = env.client.wait_tiles(&wins);

    // 5. Identify every window by its real WM_NAME title, read from the X
    //    server — no assumptions about mapping order.
    let mut by_title = Vec::new();
    for &win in &wins {
        let title = env
            .client
            .title(win)
            .unwrap_or_else(|| panic!("window {win} has no WM_NAME title"));
        by_title.push((win, title));
    }
    let mut seen: Vec<&str> = by_title.iter().map(|(_, t)| t.as_str()).collect();
    seen.sort_unstable();
    let mut expected: Vec<&str> = titles.to_vec();
    expected.sort_unstable();
    assert_eq!(
        seen, expected,
        "the three xterm windows were not identified by their titles"
    );

    // 6+7. The geometries were read from the X server (wait_tiles did that);
    //    every window is really mapped on screen.
    for &win in &wins {
        assert!(
            env.client.is_mapped(win),
            "xterm window {win} is not mapped"
        );
    }
    for (win, title) in &by_title {
        println!(
            "measured over X11: {title} (window {win}) -> {:?}",
            env.client.geometry(*win)
        );
    }
    println!("X11 tiling rects: {rects:?}");

    // 8. The expected layout: left half full height, right half split top and
    //    bottom. Compared as a set, because which xterm lands where depends
    //    on the (unobservable) map order.
    let mut got: Vec<Rect> = rects.clone();
    got.sort_by_key(|r| (r.x, r.y, r.width, r.height));
    let mut want = expected_rects();
    want.sort_by_key(|r| (r.x, r.y, r.width, r.height));
    assert_eq!(
        got, want,
        "the three real xterm windows did not get the expected layout"
    );
    // Each xterm window's own geometry is one of the expected rects.
    for (win, title) in &by_title {
        let rect = env
            .client
            .geometry(*win)
            .unwrap_or_else(|| panic!("cannot read the geometry of {title} ({win})"));
        assert!(
            expected_rects().contains(&rect),
            "{title} ({win}) has geometry {rect:?}, outside the expected layout"
        );
    }

    // 9. The real IPC status: raw socket first …
    #[cfg(unix)]
    {
        let mut conn =
            socket::connect(&env.wm.socket).expect("connect to the WM's real IPC socket");
        let Reply::Windows { windows } =
            request(&mut conn, &Request::GetWindows { workspace: None })
        else {
            panic!("expected a Windows reply from the real IPC socket");
        };
        // 10. … three real windows, matching the X server exactly.
        assert_eq!(
            windows.len(),
            3,
            "the WM does not report three windows over IPC: {windows:?}"
        );
        println!("real IPC reports {} windows:", windows.len());
        for info in &windows {
            println!(
                "  window {} '{}' rect {:?}",
                info.window_id, info.name, info.rect
            );
        }
        for info in &windows {
            assert!(
                wins.contains(&info.window_id),
                "IPC reports window {}, which is not one of the three real \
                 xterm windows",
                info.window_id
            );
            assert!(
                titles.contains(&info.name.as_str()),
                "IPC reports window title {:?}, expected one of {titles:?}",
                info.name
            );
            let ipc_rect = Rect::new(info.rect.x, info.rect.y, info.rect.width, info.rect.height);
            let x_rect = env
                .client
                .geometry(info.window_id)
                .expect("geometry query for an IPC-reported window failed");
            assert_eq!(
                x_rect, ipc_rect,
                "IPC rect for window {} does not match the X server geometry",
                info.window_id
            );
        }
    }

    // … and the real CLI client reports the same.
    let out = Command::new(wm_bin())
        .arg("status")
        .env(SOCKET_ENV_VAR, &env.wm.socket)
        .output()
        .expect("failed to run the i3neu CLI");
    assert!(
        out.status.success(),
        "status failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    // The single workspace is focused, and the CLI marks focused workspaces
    // with " *" — the marker is part of the expected output.
    assert!(stdout.contains("workspace 1 * (3 windows)"), "{stdout}");
    assert_eq!(
        stdout
            .lines()
            .filter(|line| line.starts_with("  window "))
            .count(),
        3,
        "the CLI status must report exactly three real windows: {stdout}"
    );

    // 11. Terminate the clients, one by one, and confirm each really exits.
    for (i, xterm) in xterms.iter_mut().enumerate() {
        let status = xterm
            .terminate()
            .unwrap_or_else(|| panic!("xterm {} did not exit on termination", titles[i]));
        println!("xterm {} exited with {status}", titles[i]);
    }

    // 12. The X server destroys the dead clients' windows, and the WM must
    //     drop them from its session: no window left, not one reported over
    //     IPC, and the WM process stays healthy.
    let deadline = std::time::Instant::now() + common::STARTUP_TIMEOUT;
    loop {
        let left = env.client.viewable_children();
        if left.is_empty() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "windows survived their clients: {left:?}"
        );
        std::thread::sleep(common::POLL_INTERVAL);
    }
    #[cfg(unix)]
    {
        let deadline = std::time::Instant::now() + common::STARTUP_TIMEOUT;
        loop {
            let mut conn =
                socket::connect(&env.wm.socket).expect("connect to the WM's real IPC socket");
            let Reply::Windows { windows } =
                request(&mut conn, &Request::GetWindows { workspace: None })
            else {
                panic!("expected a Windows reply from the real IPC socket");
            };
            if windows.is_empty() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the WM still reports windows after the clients exited: {windows:?}"
            );
            std::thread::sleep(common::POLL_INTERVAL);
        }
    }
    assert!(env.wm.alive(), "the WM died after the clients exited");

    // 13. Cleanup evidence: no leftover processes, no leftover socket/temp
    //     files. Everything is killed and removed by the RAII guards, also on
    //     the failure paths above.
    let socket_path = env.wm.socket.clone();
    let mut pids = vec![env.wm.pid(), env.xvfb.pid()];
    pids.extend(xterms.iter().map(common::Xterm::pid));
    drop(env);
    drop(xterms);
    assert!(
        !socket_path.exists(),
        "the WM left its IPC socket file behind: {}",
        socket_path.display()
    );
    #[cfg(target_os = "linux")]
    for pid in pids {
        assert!(
            !std::path::Path::new(&format!("/proc/{pid}")).exists(),
            "process {pid} was not cleaned up"
        );
    }
}
