//! Installation of the terminal command and the editor.
//!
//! These tests run the real `scripts/install.sh` against a temporary prefix and
//! then use what it installed. They answer the questions a user has after a
//! build: does `config` really end up next to `i3neu-gui`, does it find the
//! editor installed next to it, and does a foreign `config` stop the install
//! instead of being overwritten?

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// The repository this crate lives in (`…/i3_rust`).
fn repo_root() -> PathBuf {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    manifest
        .parent()
        .and_then(Path::parent)
        .expect("the gui crate has a workspace parent")
        .to_path_buf()
}

/// A unique temporary directory.
fn temp_dir(name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "i3neu-install-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system time")
            .as_nanos()
    ));
    fs::create_dir_all(&path).expect("create temporary directory");
    path
}

/// Removes a temporary directory when it goes out of scope — even on panic.
/// The installer tests copy hundreds of megabytes of binaries per prefix;
/// without this, repeated test runs would fill the temporary filesystem.
struct Cleanup(PathBuf);

impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Run `scripts/install.sh` with the given arguments.
fn installer(arguments: &[&str]) -> std::process::Output {
    let script = repo_root().join("scripts").join("install.sh");
    Command::new(&script)
        .arg("--profile")
        .arg("debug")
        .args(arguments)
        .output()
        .unwrap_or_else(|err| panic!("could not run {}: {err}", script.display()))
}

/// Wait until `path` exists, or run out of patience.
fn wait_for(path: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.exists() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    path.exists()
}

#[test]
fn the_installer_puts_the_terminal_command_next_to_the_editor() {
    let prefix = temp_dir("prefix");
    let _cleanup = Cleanup(prefix.clone());
    let output = installer(&["--prefix", prefix.to_str().expect("a usable prefix path")]);

    assert!(
        output.status.success(),
        "the installer failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let bin_dir = prefix.join("bin");
    assert!(
        bin_dir.join("config").is_file(),
        "the terminal command was not installed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(bin_dir.join("i3neu-gui").is_file());
    assert!(bin_dir.join("i3neu-wm").is_file());

    // Executable, for everyone — not just for the installing user.
    let mode = fs::metadata(bin_dir.join("config"))
        .expect("stat the installed command")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o755, "the installed command is not executable");

    // The installed command reports itself, and answers --version, without
    // needing a display or an editor.
    let version = Command::new(bin_dir.join("config"))
        .arg("--version")
        .output()
        .expect("run the installed command");
    assert!(version.status.success());
    assert!(String::from_utf8_lossy(&version.stdout).contains("i3neu config"));
}

#[test]
fn an_installed_command_finds_the_editor_installed_next_to_it() {
    // The install layout is the layout the launcher relies on: the editor is
    // its sibling. Copying the two into one fresh directory proves the
    // resolution rule works with an installed (not cargo-built) pair.
    let prefix = temp_dir("sibling");
    let _cleanup = Cleanup(prefix.clone());
    let output = installer(&["--prefix", prefix.to_str().expect("a usable prefix path")]);
    assert!(
        output.status.success(),
        "the installer failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let layout = temp_dir("sibling-layout");
    let _cleanup = Cleanup(layout.clone());
    fs::copy(prefix.join("bin").join("config"), layout.join("config"))
        .expect("copy the installed command");
    fs::copy(
        prefix.join("bin").join("i3neu-gui"),
        layout.join("i3neu-gui"),
    )
    .expect("copy the installed editor");
    for binary in ["config", "i3neu-gui"] {
        let mut permissions = fs::metadata(layout.join(binary))
            .expect("stat the copied binary")
            .permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(layout.join(binary), permissions).expect("chmod the copied binary");
    }

    // A stand-in editor that proves it ran. The installed command must start it
    // *because it is next to it* — no PATH entry, no environment override.
    let stand_in = layout.join("i3neu-gui");
    let stand_in_pid = layout.join("stand-in.pid");
    let stand_in_started = layout.join("stand-in.started");
    fs::write(
        &stand_in,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$$\" > '{}'\ntouch '{}'\nsleep 30\n",
            stand_in_pid.display(),
            stand_in_started.display()
        ),
    )
    .expect("write the stand-in editor");
    let mut permissions = fs::metadata(&stand_in)
        .expect("stat the stand-in editor")
        .permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&stand_in, permissions).expect("make the stand-in editor executable");

    let started = Command::new(layout.join("config"))
        .current_dir("/")
        .env("DISPLAY", ":99")
        .env_remove("I3NEU_GUI_BINARY")
        .output()
        .expect("run the installed command");
    assert!(
        started.status.success(),
        "the installed command failed: {}",
        String::from_utf8_lossy(&started.stderr)
    );
    assert!(
        wait_for(&stand_in_started, Duration::from_secs(10)),
        "the installed command did not start the editor installed next to it"
    );

    // Clean up the stand-in editor that outlives the launcher.
    if let Ok(pid) = fs::read_to_string(&stand_in_pid)
        && let Ok(pid) = pid.trim().parse::<u32>()
    {
        let _ = Command::new("kill").arg("-9").arg(pid.to_string()).status();
    }
    let _ = fs::remove_dir_all(&layout);
}

#[test]
fn a_foreign_config_binary_blocks_the_install() {
    // `config` is a common short name: an existing binary of that name must stop
    // the install instead of being replaced without the user's say-so.
    let prefix = temp_dir("foreign");
    let _cleanup = Cleanup(prefix.clone());
    let foreign = prefix.join("bin").join("config");
    fs::create_dir_all(foreign.parent().expect("the bin dir has a parent"))
        .expect("create the foreign bin directory");
    fs::write(&foreign, b"#!/bin/sh\necho someone-else\n").expect("write the foreign command");
    let mut permissions = fs::metadata(&foreign)
        .expect("stat the foreign command")
        .permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&foreign, permissions).expect("make the foreign command executable");

    let output = installer(&["--prefix", prefix.to_str().expect("a usable prefix path")]);
    assert!(
        !output.status.success(),
        "the install must refuse to replace a foreign `config`: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("config") && stderr.contains("not the i3neu binary"),
        "the refusal must name the conflict: {stderr}"
    );
    assert_eq!(
        fs::read_to_string(&foreign).expect("read the untouched foreign command"),
        "#!/bin/sh\necho someone-else\n",
        "the foreign command must be left exactly as it was"
    );

    // --force is the documented way through; it installs all three binaries.
    let output = installer(&[
        "--prefix",
        prefix.to_str().expect("a usable prefix path"),
        "--force",
    ]);
    assert!(
        output.status.success(),
        "the forced install failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(prefix.join("bin").join("config").is_file());
    assert!(prefix.join("bin").join("i3neu-gui").is_file());
}

#[test]
fn the_installer_rejects_a_bad_profile_and_names_the_build() {
    // A typo in the build profile must be refused with a message that says what
    // the accepted values are — and the missing-build path of the same option
    // handling tells the user how to produce the binaries.
    let prefix = temp_dir("no-build");
    let _cleanup = Cleanup(prefix.clone());
    let output = Command::new(repo_root().join("scripts").join("install.sh"))
        .arg("--profile")
        .arg("a-profile-that-does-not-exist")
        .arg("--prefix")
        .arg(&prefix)
        .output()
        .expect("run the installer with an unknown profile");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--profile") && stderr.contains("release"),
        "a bad profile must name the accepted values: {stderr}"
    );
    assert!(
        !prefix.join("bin").join("config").exists(),
        "a refused install must not install anything"
    );

    let output = Command::new(repo_root().join("scripts").join("install.sh"))
        .arg("--bogus-option")
        .arg("--prefix")
        .arg(&prefix)
        .output()
        .expect("run the installer with an unknown option");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--bogus-option") && stderr.contains("--help"),
        "an unknown option must be refused and point at --help: {stderr}"
    );
}

// -----------------------------------------------------------------
// The remaining installer requirements.
// -----------------------------------------------------------------

#[test]
fn a_missing_release_binary_is_reported() {
    // Copy the installer into an isolated directory: its ROOT then has no
    // target/debug binaries, so the missing-binary check must fire.
    let isolated = temp_dir("isolated");
    let _cleanup = Cleanup(isolated.clone());
    let script = isolated.join("install.sh");
    fs::copy(repo_root().join("scripts").join("install.sh"), &script).expect("copy the installer");
    let prefix = temp_dir("missing-bin");
    let _cleanup = Cleanup(prefix.clone());

    // Run the copy through `sh`: the isolated copy must be executable in
    // principle, but spawning a shell script directly is more robust here.
    let output = Command::new("sh")
        .arg(&script)
        .arg("--profile")
        .arg("debug")
        .arg("--prefix")
        .arg(prefix.to_str().expect("a usable prefix path"))
        .output()
        .expect("run the installer from the isolated copy");
    assert!(
        !output.status.success(),
        "an install without release binaries must fail: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("does not exist"),
        "the missing-binary error must say so: {stderr}"
    );
    assert!(
        !prefix.join("bin").join("config").exists(),
        "a refused install must not install anything"
    );
}

#[test]
fn an_existing_i3neu_binary_is_updated() {
    // Installing again over an existing (different) i3neu binary updates it;
    // only a foreign `config` is protected.
    let prefix = temp_dir("update");
    let _cleanup = Cleanup(prefix.clone());
    let output = installer(&["--prefix", prefix.to_str().expect("a usable prefix path")]);
    assert!(
        output.status.success(),
        "the first install failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(prefix.join("bin").join("i3neu-wm").is_file());

    // Corrupt the installed window manager binary.
    fs::write(prefix.join("bin").join("i3neu-wm"), b"not the i3neu binary")
        .expect("write a foreign i3neu-wm");
    let output = installer(&["--prefix", prefix.to_str().expect("a usable prefix path")]);
    assert!(
        output.status.success(),
        "an update of an i3neu binary must be allowed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let updated = fs::read(prefix.join("bin").join("i3neu-wm")).expect("read the updated binary");
    let source = fs::read(repo_root().join("target").join("debug").join("i3neu-wm"))
        .expect("read the release binary to compare with");
    assert_eq!(updated, source, "the corrupted binary must be replaced");
}

#[test]
fn an_invalid_prefix_is_refused() {
    // A prefix that is an existing file is not a directory.
    let base = temp_dir("invalid-prefix");
    let _cleanup = Cleanup(base.clone());
    let file = base.join("not-a-dir");
    fs::write(&file, b"x").expect("write a file");
    let output = installer(&["--prefix", file.to_str().expect("a usable path")]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("not a directory"),
        "the invalid prefix must be refused: {stderr}"
    );

    // An empty prefix is refused too.
    let output = installer(&["--prefix", ""]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("must not be empty"),
        "an empty prefix must be refused: {stderr}"
    );
}

#[test]
fn a_read_only_prefix_is_refused() {
    // A prefix without write permission cannot receive the binaries.
    let base = temp_dir("readonly-prefix");
    let _cleanup = Cleanup(base.clone());
    let dir = base.join("ro");
    fs::create_dir_all(&dir).expect("create the read-only prefix");
    let mut permissions = fs::metadata(&dir).expect("stat the prefix").permissions();
    permissions.set_mode(0o555);
    fs::set_permissions(&dir, permissions).expect("make the prefix read-only");

    let output = installer(&["--prefix", dir.to_str().expect("a usable path")]);
    assert!(
        !output.status.success(),
        "an install into a read-only prefix must fail"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("cannot create") || stderr.contains("not writable"),
        "the refusal must explain the permission problem: {stderr}"
    );
    assert!(
        !dir.join("bin").join("config").exists(),
        "nothing may be installed into a read-only prefix"
    );
}

#[test]
fn a_test_installation_provides_the_terminal_command() {
    let prefix = temp_dir("terminal-command");
    let _cleanup = Cleanup(prefix.clone());
    let output = installer(&["--prefix", prefix.to_str().expect("a usable prefix path")]);
    assert!(
        output.status.success(),
        "the install failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let bin_dir = prefix.join("bin");
    for binary in ["i3neu-wm", "i3neu-gui", "config"] {
        assert!(
            bin_dir.join(binary).is_file(),
            "the installer did not provide {binary}"
        );
    }

    // The terminal command is installed next to the editor and answers --version.
    let version = Command::new(bin_dir.join("config"))
        .arg("--version")
        .output()
        .expect("run the installed config command");
    assert!(version.status.success());
    assert!(String::from_utf8_lossy(&version.stdout).contains("i3neu config"));
}
