//! Dry-run behaviour of `scripts/install.sh`.
//!
//! A dry run has one job: predict an installation without performing it.
//! These tests run the real installer with `--dry-run` against temporary
//! prefixes and prove — by comparing a full snapshot of the directory tree
//! (kind, exact bytes, permission bits and modification time) before and
//! after — that nothing was created, removed, overwritten or even touched.
//! They also cover the failure paths a dry run must still report: missing
//! binaries, an invalid prefix and a foreign `config` binary.
//!
//! The real-install half of the installer matrix (a genuine install into a
//! temporary prefix, an update over an existing i3neu binary, a foreign
//! `config` blocking an install, a read-only prefix refusing a real install)
//! lives in `installation.rs`; together the two files cover the whole matrix.

#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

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
        "i3neu-dryrun-{name}-{}-{}",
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

/// Run `scripts/install.sh` with the given arguments (debug binaries).
fn installer(arguments: &[&str]) -> std::process::Output {
    let script = repo_root().join("scripts").join("install.sh");
    Command::new(&script)
        .arg("--profile")
        .arg("debug")
        .args(arguments)
        .output()
        .unwrap_or_else(|err| panic!("could not run {}: {err}", script.display()))
}

/// The numeric uid of the test process (0 = root).
fn current_uid() -> u32 {
    let output = Command::new("id").arg("-u").output().expect("run id -u");
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .expect("parse the uid")
}

/// What the filesystem looks like at one path.
#[derive(Debug, PartialEq, Eq)]
struct Entry {
    kind: Kind,
    /// The exact bytes of a regular file.
    content: Option<Vec<u8>>,
    /// Permission bits (mode & 0o7777).
    mode: u32,
    /// Modification time of a regular file; a changed timestamp means the
    /// file was rewritten even when the bytes came out identical.
    modified: Option<SystemTime>,
}

#[derive(Debug, PartialEq, Eq, Copy, Clone)]
enum Kind {
    File,
    Dir,
    Other,
}

/// Snapshot the whole tree under `root`, keyed by path relative to `root`.
fn snapshot_tree(root: &Path) -> BTreeMap<PathBuf, Entry> {
    let mut map = BTreeMap::new();
    collect(root, root, &mut map);
    map
}

fn collect(root: &Path, dir: &Path, map: &mut BTreeMap<PathBuf, Entry>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        let rel = path.strip_prefix(root).unwrap_or(&path).to_path_buf();
        let mode = meta.permissions().mode() & 0o7777;
        if meta.is_dir() {
            map.insert(
                rel.clone(),
                Entry {
                    kind: Kind::Dir,
                    content: None,
                    mode,
                    modified: None,
                },
            );
            collect(root, &path, map);
        } else if meta.is_file() {
            map.insert(
                rel,
                Entry {
                    kind: Kind::File,
                    content: fs::read(&path).ok(),
                    mode,
                    modified: meta.modified().ok(),
                },
            );
        } else {
            map.insert(
                rel,
                Entry {
                    kind: Kind::Other,
                    content: None,
                    mode,
                    modified: None,
                },
            );
        }
    }
}

/// The differences between two snapshots as a human-readable report.
fn diff(before: &BTreeMap<PathBuf, Entry>, after: &BTreeMap<PathBuf, Entry>) -> String {
    let mut report = String::new();
    for (path, entry) in after {
        match before.get(path) {
            None => report.push_str(&format!("  created:  {path:?}\n")),
            Some(old) if old != entry => report.push_str(&format!("  modified: {path:?}\n")),
            Some(_) => {}
        }
    }
    for path in before.keys() {
        if !after.contains_key(path) {
            report.push_str(&format!("  removed:  {path:?}\n"));
        }
    }
    report
}

/// Fail unless the two snapshots are identical — same paths, same kinds,
/// same bytes, same modes, same timestamps. This is what proves a dry run
/// created, removed, overwrote and touched nothing.
fn assert_unchanged(
    context: &str,
    before: &BTreeMap<PathBuf, Entry>,
    after: &BTreeMap<PathBuf, Entry>,
) {
    if before != after {
        panic!("{context}\n{}", diff(before, after));
    }
}

#[test]
fn a_dry_run_with_a_nonexistent_prefix_succeeds_and_changes_nothing() {
    let base = temp_dir("missing-prefix");
    let _cleanup = Cleanup(base.clone());
    let prefix = base.join("prefix"); // deliberately not created
    assert!(
        !prefix.exists(),
        "the test setup must start without a prefix"
    );

    let before = snapshot_tree(&base);
    let output = installer(&["--prefix", prefix.to_str().expect("a path"), "--dry-run"]);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();

    assert!(
        output.status.success(),
        "a dry run with a nonexistent prefix must succeed:\n{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    // Every planned step must be announced …
    assert!(
        stdout.contains("would create"),
        "the missing bin directory must be announced: {stdout}"
    );
    for binary in ["i3neu-wm", "i3neu-gui", "config"] {
        assert!(
            stdout.contains(binary),
            "the planned install of {binary} must be announced: {stdout}"
        );
    }
    // … and nothing may be created, not even the prefix itself.
    assert!(
        !prefix.exists(),
        "the dry run created the prefix {}",
        prefix.display()
    );
    assert!(
        !prefix.join("bin").exists(),
        "the dry run created the bin directory"
    );
    let after = snapshot_tree(&base);
    assert_unchanged("the dry run changed the filesystem", &before, &after);
}

#[test]
fn a_dry_run_with_an_existing_prefix_changes_nothing() {
    let base = temp_dir("existing-prefix");
    let _cleanup = Cleanup(base.clone());
    let prefix = base.join("prefix");
    fs::create_dir_all(prefix.join("bin")).expect("create the prefix and bin dir");
    // An unrelated file that must survive byte-for-byte.
    fs::write(prefix.join("keep-me"), b"do not touch\n").expect("write the unrelated file");
    // An existing bin directory makes the writability check apply.
    let before = snapshot_tree(&base);

    let output = installer(&["--prefix", prefix.to_str().expect("a path"), "--dry-run"]);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        output.status.success(),
        "a dry run with an existing prefix must succeed:\n{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let after = snapshot_tree(&base);
    assert_unchanged("the dry run changed the filesystem", &before, &after);
    assert_eq!(
        fs::read(prefix.join("keep-me")).expect("read the unrelated file"),
        b"do not touch\n",
        "the unrelated file must be byte-identical"
    );
}

#[test]
fn a_dry_run_needs_no_write_privileges_and_no_root() {
    // The script itself must never escalate: no elevation command anywhere.
    let script = fs::read_to_string(repo_root().join("scripts").join("install.sh"))
        .expect("read the installer");
    for forbidden in ["sudo", "pkexec"] {
        assert!(
            !script.contains(forbidden),
            "the installer must not call {forbidden}"
        );
    }

    // A prefix without write permission: the dry run must still succeed,
    // because predicting an install needs no write access at all.
    let base = temp_dir("readonly-prefix");
    let _cleanup = Cleanup(base.clone());
    let prefix = base.join("ro");
    fs::create_dir_all(&prefix).expect("create the prefix");
    let mut permissions = fs::metadata(&prefix)
        .expect("stat the prefix")
        .permissions();
    permissions.set_mode(0o555);
    fs::set_permissions(&prefix, permissions).expect("make the prefix read-only");

    let before = snapshot_tree(&base);
    let output = installer(&["--prefix", prefix.to_str().expect("a path"), "--dry-run"]);
    assert!(
        output.status.success(),
        "a dry run must never fail on permissions:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !prefix.join("bin").exists(),
        "the dry run must not create anything inside the read-only prefix"
    );
    let after = snapshot_tree(&base);
    assert_unchanged("the dry run changed the filesystem", &before, &after);

    // The contrast that makes the dry run meaningful: the real install into
    // the same read-only prefix fails (only checkable for a non-root user,
    // for whom the permission bits actually bind).
    if current_uid() != 0 {
        let output = installer(&["--prefix", prefix.to_str().expect("a path")]);
        assert!(
            !output.status.success(),
            "a real install into a read-only prefix must fail"
        );
        assert!(
            !prefix.join("bin").exists(),
            "the refused real install must not create the bin directory"
        );
    }

    // Restore the mode so the temporary tree can always be removed.
    let mut permissions = fs::metadata(&prefix)
        .expect("stat the prefix")
        .permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&prefix, permissions).expect("restore the prefix mode");
}

#[test]
fn a_dry_run_with_missing_binaries_reports_clearly() {
    // An isolated copy of the installer in a repo-shaped directory: its ROOT
    // then has no target/debug binaries, so the missing-binary check fires.
    let isolated = temp_dir("missing-binaries");
    let _cleanup = Cleanup(isolated.clone());
    let scripts = isolated.join("scripts");
    fs::create_dir_all(&scripts).expect("create the scripts dir");
    let script = scripts.join("install.sh");
    fs::copy(repo_root().join("scripts").join("install.sh"), &script).expect("copy the installer");
    let prefix = isolated.join("prefix"); // nonexistent on purpose

    let output = Command::new("sh")
        .arg(&script)
        .args([
            "--profile",
            "debug",
            "--prefix",
            prefix.to_str().expect("a path"),
            "--dry-run",
        ])
        .output()
        .expect("run the isolated installer");
    assert!(
        !output.status.success(),
        "a dry run without release binaries must fail"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("does not exist"),
        "the missing-binary error must say so: {stderr}"
    );
    assert!(
        stderr.contains("cargo build"),
        "the missing-binary error must say how to fix it: {stderr}"
    );
    assert!(
        !prefix.exists(),
        "the failed dry run must not create the prefix"
    );
}

#[test]
fn a_dry_run_with_an_invalid_prefix_fails_clearly() {
    // A prefix that is an existing file is not a directory.
    let base = temp_dir("invalid-prefix");
    let _cleanup = Cleanup(base.clone());
    let file = base.join("not-a-dir");
    fs::write(&file, b"x").expect("write the file");

    let before = snapshot_tree(&base);
    let output = installer(&["--prefix", file.to_str().expect("a path"), "--dry-run"]);
    assert!(
        !output.status.success(),
        "an invalid prefix must be refused"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("not a directory"),
        "the invalid prefix must be refused with a reason: {stderr}"
    );
    let after = snapshot_tree(&base);
    assert_unchanged("the refused dry run must change nothing", &before, &after);
    assert_eq!(
        fs::read(&file).expect("read the file"),
        b"x",
        "the file must be untouched"
    );

    // An empty prefix is refused too.
    let output = installer(&["--prefix", "", "--dry-run"]);
    assert!(!output.status.success(), "an empty prefix must be refused");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("must not be empty"),
        "an empty prefix must be refused with a reason: {stderr}"
    );
}

#[test]
fn a_dry_run_over_an_existing_installation_changes_nothing() {
    // Install for real first, so the prefix holds the three binaries with
    // real bytes, modes and timestamps.
    let base = temp_dir("over-installation");
    let _cleanup = Cleanup(base.clone());
    let prefix = base.join("prefix");
    let output = installer(&["--prefix", prefix.to_str().expect("a path")]);
    assert!(
        output.status.success(),
        "the setup install failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    for binary in ["i3neu-wm", "i3neu-gui", "config"] {
        assert!(
            prefix.join("bin").join(binary).is_file(),
            "{binary} was not installed"
        );
    }

    // The dry run over an installed prefix must leave every byte, mode and
    // timestamp untouched — no overwrite, no refresh, nothing.
    let before = snapshot_tree(&prefix);
    let output = installer(&["--prefix", prefix.to_str().expect("a path"), "--dry-run"]);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        output.status.success(),
        "the dry run over an installed prefix must succeed:\n{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let after = snapshot_tree(&prefix);
    assert_unchanged(
        "the dry run over an installed prefix changed the installation",
        &before,
        &after,
    );
}

#[test]
fn a_dry_run_with_a_foreign_config_does_not_touch_it() {
    // `config` is a common short name: a foreign binary of that name must
    // stop the dry run with the same refusal as the real install — and must
    // stay byte-identical.
    let base = temp_dir("foreign-config");
    let _cleanup = Cleanup(base.clone());
    let prefix = base.join("prefix");
    let bin = prefix.join("bin");
    fs::create_dir_all(&bin).expect("create the bin dir");
    let foreign = bin.join("config");
    fs::write(&foreign, b"#!/bin/sh\necho someone-else\n").expect("write the foreign config");
    let mut permissions = fs::metadata(&foreign)
        .expect("stat the foreign config")
        .permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&foreign, permissions).expect("make the foreign config executable");

    let before = snapshot_tree(&base);
    let output = installer(&["--prefix", prefix.to_str().expect("a path"), "--dry-run"]);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();

    // The dry run predicts the refusal instead of silently overwriting.
    assert!(
        !output.status.success(),
        "a foreign config must stop the dry run too:\n{stdout}"
    );
    assert!(
        stderr.contains("not the i3neu binary"),
        "the refusal must name the conflict: {stderr}"
    );
    // No i3neu binary may appear, and nothing may be modified.
    assert!(
        !prefix.join("bin").join("i3neu-wm").exists(),
        "no i3neu binary may appear"
    );
    assert!(
        !prefix.join("bin").join("i3neu-gui").exists(),
        "no i3neu binary may appear"
    );
    let after = snapshot_tree(&base);
    assert_unchanged(
        "the refused dry run changed the filesystem",
        &before,
        &after,
    );
    assert_eq!(
        fs::read(&foreign).expect("read the foreign config"),
        b"#!/bin/sh\necho someone-else\n",
        "the foreign config must be byte-identical"
    );
}
