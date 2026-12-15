#![cfg(unix)]

use cargo_compact::{Level, archive_path, pack};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_cargo-compact");

struct DirGuard(PathBuf);

impl Drop for DirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn scratch(tag: &str) -> (PathBuf, DirGuard) {
    let d = std::env::temp_dir().join(format!("cc-shim-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    let guard = DirGuard(d.clone());
    (d, guard)
}

fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    pred()
}

fn shim_cmd(root: &Path) -> Command {
    let mut cmd = Command::new(BIN);
    cmd.current_dir(root);
    for var in [
        "CARGO_COMPACT_DISABLE",
        "CARGO_COMPACT_NO_RESTORE",
        "CARGO_COMPACT_NO_RECLAIM",
        "CARGO_COMPACT_QUIET",
        "CARGO_COMPACT_SHIM_DEPTH",
        "CARGO_COMPACT_SHARED",
        "CARGO_COMPACT_STORE",
        "CARGO_TARGET_DIR",
    ] {
        cmd.env_remove(var);
    }
    // Tests exercise reclaim mechanics, not the 30-minute production delay.
    cmd.env("CARGO_COMPACT_IDLE", "0");
    cmd
}

#[cfg(unix)]
fn write_fake_cargo(root: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let script = root.join("fake-cargo");
    fs::write(
        &script,
        r#"#!/bin/sh
if [ "$1" = "--version" ]; then
  echo "cargo 1.89.0"
  exit 0
fi
if [ "$1" = "locate-project" ]; then
  echo "$FAKE_MANIFEST"
  exit 0
fi
if [ -n "$FAKE_EXPECT_FILE" ] && [ ! -f "$FAKE_EXPECT_FILE" ]; then
  echo "missing restored file: $FAKE_EXPECT_FILE" >&2
  exit 9
fi
if [ -n "$FAKE_WRITE_FILE" ]; then
  mkdir -p "$(dirname "$FAKE_WRITE_FILE")"
  printf 'built-artifact' > "$FAKE_WRITE_FILE"
fi
exit "${FAKE_EXIT:-0}"
"#,
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    script
}

#[cfg(unix)]
#[test]
fn shim_restores_with_stderr_hints_and_reclaims_after_build() {
    let (d, _g) = scratch("restore");
    let fake_cargo = write_fake_cargo(&d);
    let target = d.join("target");
    let dep = target.join("debug/deps/liba.rlib");
    fs::create_dir_all(dep.parent().unwrap()).unwrap();
    fs::write(&dep, b"cached-rlib").unwrap();
    pack(&target, Level::new(1), 1, true).unwrap();
    assert!(!target.exists());

    let out = shim_cmd(&d)
        .args(["run", "build"])
        .env("CARGO_COMPACT_REAL_CARGO", &fake_cargo)
        .env("FAKE_MANIFEST", d.join("Cargo.toml"))
        .env("FAKE_EXPECT_FILE", &dep)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "shim failed: {stderr}");
    assert!(
        stderr.contains("unpacking"),
        "missing unpacking hint: {stderr}"
    );
    assert!(
        stderr.contains("unpacked"),
        "missing unpacked summary: {stderr}"
    );
    assert!(stderr.contains(" in "), "missing elapsed time: {stderr}");

    assert!(
        wait_until(Duration::from_secs(6), || !target.exists()),
        "shim reclaim did not delete target/"
    );
    assert!(archive_path(&target).is_file());
}

#[cfg(unix)]
#[test]
fn shim_reclaims_even_when_build_fails() {
    let (d, _g) = scratch("failbuild");
    let fake_cargo = write_fake_cargo(&d);
    let target = d.join("target");
    let artifact = target.join("debug/deps/partial.rmeta");

    let out = shim_cmd(&d)
        .args(["run", "check"])
        .env("CARGO_COMPACT_REAL_CARGO", &fake_cargo)
        .env("FAKE_MANIFEST", d.join("Cargo.toml"))
        .env("FAKE_WRITE_FILE", &artifact)
        .env("FAKE_EXIT", "1")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));

    assert!(
        wait_until(Duration::from_secs(6), || {
            !target.exists() && archive_path(&target).is_file()
        }),
        "failed build left target/ unreclaimed"
    );
}

#[cfg(unix)]
#[test]
fn shim_handles_clippy_and_ignores_bare_version() {
    let (d, _g) = scratch("clippy");
    let fake_cargo = write_fake_cargo(&d);
    let target = d.join("target");
    let dep = target.join("debug/deps/liba.rlib");
    fs::create_dir_all(dep.parent().unwrap()).unwrap();
    fs::write(&dep, b"clippy-dep").unwrap();
    pack(&target, Level::new(1), 1, true).unwrap();
    assert!(!target.exists());

    // `cargo --version` must not restore the archive.
    let ver = shim_cmd(&d)
        .args(["run", "--version"])
        .env("CARGO_COMPACT_REAL_CARGO", &fake_cargo)
        .env("FAKE_MANIFEST", d.join("Cargo.toml"))
        .output()
        .unwrap();
    assert!(ver.status.success());
    assert!(!target.exists(), "cargo --version must not restore target/");

    // `cargo clippy` must restore before running and reclaim afterwards.
    let clippy = shim_cmd(&d)
        .args(["run", "clippy"])
        .env("CARGO_COMPACT_REAL_CARGO", &fake_cargo)
        .env("FAKE_MANIFEST", d.join("Cargo.toml"))
        .env("FAKE_EXPECT_FILE", &dep)
        .output()
        .unwrap();
    assert!(
        clippy.status.success(),
        "clippy shim failed: {}",
        String::from_utf8_lossy(&clippy.stderr)
    );
    assert!(
        wait_until(Duration::from_secs(6), || !target.exists()),
        "clippy build left target/ unreclaimed"
    );
}

#[test]
fn shim_recursion_guard_stops_at_max_depth() {
    let (d, _g) = scratch("recurse");
    let out = shim_cmd(&d)
        .args(["run", "build"])
        .env("CARGO_COMPACT_SHIM_DEPTH", "3")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(127));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("shim recursion"),
        "expected recursion message, got: {stderr}"
    );
}

#[cfg(unix)]
#[test]
fn shim_respects_cargo_compact_idle_env() {
    let (d, _g) = scratch("idle-env");
    let fake_cargo = write_fake_cargo(&d);
    let target = d.join("target");
    let dep = target.join("debug/deps/libidle.rlib");
    fs::create_dir_all(dep.parent().unwrap()).unwrap();
    fs::write(&dep, b"idle-test").unwrap();

    let out = shim_cmd(&d)
        .args(["run", "build"])
        .env("CARGO_COMPACT_REAL_CARGO", &fake_cargo)
        .env("FAKE_MANIFEST", d.join("Cargo.toml"))
        .env("CARGO_COMPACT_IDLE", "2")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "shim failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Must NOT delete target/ immediately while inside the 2s idle grace window.
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        target.is_dir(),
        "target/ was reclaimed before CARGO_COMPACT_IDLE elapsed"
    );

    assert!(
        wait_until(Duration::from_secs(8), || {
            !target.exists() && archive_path(&target).is_file()
        }),
        "target/ was not reclaimed after CARGO_COMPACT_IDLE elapsed"
    );
}
