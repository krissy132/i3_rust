//! X11 integration tests for the `[power]` DPMS settings.
//!
//! The WM must apply configured timeouts/enabled state when the X server offers
//! DPMS, leave the server untouched when the `[power]` section is missing, and
//! keep running with a warning when the extension is unavailable (as on the
//! stock Xvfb build used by the test suite).

mod common;

use std::fs;
use std::time::{Duration, Instant};

use common::{Client, SKIP_MSG, STARTUP_TIMEOUT, Wm, Xvfb, unique};
use x11rb::protocol::dpms::ConnectionExt as _;
use x11rb::protocol::xproto::ConnectionExt as _;

fn write_config(name: &str, power_section: &str) -> std::path::PathBuf {
    let path = unique(name);
    let config =
        format!("[terminal]\ncommand = \"xterm\"\n\n[bar]\nenabled = false\n\n{power_section}\n");
    fs::write(&path, config).expect("write power test config");
    path
}

fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    while Instant::now() < deadline {
        if cond() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("timed out waiting for: {what}");
}

#[test]
fn power_section_applies_dpms_when_supported_and_is_graceful_when_not() {
    let Some(xvfb) = Xvfb::start() else {
        println!("{SKIP_MSG}");
        return;
    };
    let client = Client::connect(&xvfb);
    let dpms_present = client
        .conn()
        .query_extension(x11rb::protocol::dpms::X11_EXTENSION_NAME.as_bytes())
        .expect("query extensions")
        .reply()
        .expect("extension query reply")
        .present;

    if dpms_present {
        client
            .conn()
            .dpms_set_timeouts(111, 222, 333)
            .expect("set sentinel timeouts")
            .check()
            .expect("check sentinel timeouts");
        client
            .conn()
            .dpms_enable()
            .expect("enable sentinel DPMS")
            .check()
            .expect("check sentinel enable");

        let config_path = write_config(
            "power-dpms.toml",
            "[power]\ndpms = true\nstandby_after = 10\nsuspend_after = 20\noff_after = 30\n",
        );
        let mut wm = Wm::start_with(&xvfb, Some(&config_path));

        wait_until("configured DPMS timeouts", || {
            let ok = client
                .conn()
                .dpms_get_timeouts()
                .ok()
                .and_then(|cookie| cookie.reply().ok())
                .is_some_and(|reply| {
                    (
                        reply.standby_timeout,
                        reply.suspend_timeout,
                        reply.off_timeout,
                    ) == (10, 20, 30)
                });
            let enabled = client
                .conn()
                .dpms_info()
                .ok()
                .and_then(|cookie| cookie.reply().ok())
                .is_some_and(|reply| reply.state);
            ok && enabled
        });
        assert!(wm.alive(), "WM died while applying DPMS settings");

        // Reload with DPMS disabled: the server state must follow.
        fs::write(
            &config_path,
            "[terminal]\ncommand = \"xterm\"\n\n[bar]\nenabled = false\n\n[power]\ndpms = false\n",
        )
        .expect("rewrite config to disable DPMS");
        wait_until("DPMS disabled after reload", || {
            client
                .conn()
                .dpms_info()
                .ok()
                .and_then(|cookie| cookie.reply().ok())
                .is_some_and(|reply| !reply.state)
        });
        assert!(wm.alive(), "WM died while disabling DPMS");
    } else {
        let config_path = write_config(
            "power-unsupported.toml",
            "[power]\ndpms = true\nstandby_after = 10\nsuspend_after = 20\noff_after = 30\n",
        );
        let mut wm = Wm::start_with(&xvfb, Some(&config_path));
        wm.wait_stderr("does not offer the DPMS extension");
        assert!(
            wm.alive(),
            "WM must keep running when the DPMS extension is missing"
        );
    }
}

#[test]
fn missing_power_section_leaves_dpms_untouched() {
    let Some(xvfb) = Xvfb::start() else {
        println!("{SKIP_MSG}");
        return;
    };
    let client = Client::connect(&xvfb);
    let dpms_present = client
        .conn()
        .query_extension(x11rb::protocol::dpms::X11_EXTENSION_NAME.as_bytes())
        .expect("query extensions")
        .reply()
        .expect("extension query reply")
        .present;

    if dpms_present {
        // Sentinel values set before the WM starts must still be in place.
        client
            .conn()
            .dpms_set_timeouts(111, 222, 333)
            .expect("set sentinel timeouts")
            .check()
            .expect("check sentinel timeouts");
    }

    let config_path = write_config("power-absent.toml", "");
    let mut wm = Wm::start_with(&xvfb, Some(&config_path));
    assert!(wm.alive(), "WM died without a [power] section");

    if dpms_present {
        let reply = client
            .conn()
            .dpms_get_timeouts()
            .expect("get timeouts")
            .reply()
            .expect("timeouts reply");
        assert_eq!(reply.standby_timeout, 111);
        assert_eq!(reply.suspend_timeout, 222);
        assert_eq!(reply.off_timeout, 333);
    }
}
