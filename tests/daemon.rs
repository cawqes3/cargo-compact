use cargo_compact::{acquire_daemon_lock, archive::read_index, archive_path, unpack};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_cargo-compact");

struct DirGuard(PathBuf);

impl Drop for DirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard(Option<Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn scratch(tag: &str) -> (PathBuf, DirGuard) {
    let d = std::env::temp_dir().join(format!("cc-daemon-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(d.join("target/debug/deps")).unwrap();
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

fn base_cmd() -> Command {
    let mut cmd = Command::new(BIN);
    for var in [
        "CARGO_COMPACT_DISABLE",
        "CARGO_COMPACT_SHARED",
        "CARGO_COMPACT_STORE",
        "CARGO_COMPACT_SHIM_DEPTH",
    ] {
        cmd.env_remove(var);
    }
    cmd
}

#[test]
fn daemon_one_shot_packs_and_swaps_target_dir() {
    let (d, _g) = scratch("oneshot");
    let target = d.join("target");
    let artifact = target.join("debug/deps/libdemo-0123456789abcdef.rlib");
    fs::write(&artifact, vec![42u8; 4096]).unwrap();

    let out = base_cmd()
        .args(["daemon", "--idle", "0", "--swap", "--target-dir"])
        .arg(&target)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "daemon failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!target.exists(), "target/ should be removed after --swap");
    assert!(archive_path(&target).is_file(), "archive should exist");

    let restored = unpack(&target).unwrap();
    assert_eq!(restored, 1);
    assert_eq!(fs::read(&artifact).unwrap(), vec![42u8; 4096]);
}

#[cfg(unix)]
#[test]
fn daemon_wait_pid_waits_for_process_before_swapping() {
    let (d, _g) = scratch("waitpid");
    let target = d.join("target");
    fs::write(target.join("debug/deps/a.rlib"), b"payload").unwrap();

    let sleeper = Command::new("sleep").arg("0.5").spawn().unwrap();
    let pid = sleeper.id();
    let mut sleeper_guard = ChildGuard(Some(sleeper));

    let daemon = base_cmd()
        .args(["daemon", "--idle", "0", "--swap", "--wait-pid"])
        .arg(pid.to_string())
        .arg("--target-dir")
        .arg(&target)
        .spawn()
        .unwrap();
    let mut daemon_guard = ChildGuard(Some(daemon));

    std::thread::sleep(Duration::from_millis(120));
    assert!(
        target.is_dir(),
        "daemon reclaimed target/ while waited pid was still alive"
    );

    let status = sleeper_guard.0.take().unwrap().wait().unwrap();
    assert!(status.success());
    let d_status = daemon_guard.0.take().unwrap().wait().unwrap();
    assert!(d_status.success());
    assert!(!target.exists(), "target/ should be reclaimed after exit");
    assert!(archive_path(&target).is_file());
}

#[test]
fn daemon_detach_writes_log_and_reclaims() {
    let (d, _g) = scratch("detach");
    let target = d.join("target");
    fs::write(target.join("debug/deps/a.rlib"), b"detached payload").unwrap();

    let out = base_cmd()
        .args([
            "daemon",
            "--detach",
            "--idle",
            "0",
            "--swap",
            "--target-dir",
        ])
        .arg(&target)
        .output()
        .unwrap();
    assert!(out.status.success());

    let done = wait_until(Duration::from_secs(6), || {
        !target.exists() && archive_path(&target).is_file()
    });
    assert!(done, "detached daemon did not finish reclaiming in time");
    assert!(
        cargo_compact::log_path(&target).is_file(),
        "detached daemon should create a log file"
    );
}

#[test]
fn daemon_duplicate_instance_exits_cleanly() {
    let (d, _g) = scratch("dup");
    let target = d.join("target");
    fs::write(target.join("debug/deps/a.rlib"), b"keep").unwrap();

    let _lock = acquire_daemon_lock(&target).unwrap();
    let out = base_cmd()
        .args(["daemon", "--idle", "0", "--swap", "--target-dir"])
        .arg(&target)
        .output()
        .unwrap();
    assert!(out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("already running"), "stderr: {stderr}");
    assert!(target.is_dir(), "duplicate daemon must not modify target/");
}

#[test]
fn daemon_lock_does_not_block_unpack_while_idle() {
    let (d, _g) = scratch("splitlock");
    let target = d.join("target");
    let file = target.join("debug/deps/a.rlib");
    fs::write(&file, b"restorable").unwrap();

    cargo_compact::pack(&target, cargo_compact::Level::new(1), 1, true).unwrap();
    assert!(!target.exists());

    let _daemon_lock = acquire_daemon_lock(&target).unwrap();
    let count = unpack(&target).unwrap();
    assert_eq!(count, 1);
    assert_eq!(fs::read(&file).unwrap(), b"restorable");
}

#[test]
fn daemon_watch_repacks_after_subsequent_change() {
    let (d, _g) = scratch("watch");
    let target = d.join("target");
    let first = target.join("debug/deps/first.rlib");
    let second = target.join("debug/deps/second.rlib");
    fs::write(&first, b"one").unwrap();

    let child = base_cmd()
        .args(["daemon", "--watch", "--idle", "0", "--keep", "--target-dir"])
        .arg(&target)
        .spawn()
        .unwrap();
    let _child_guard = ChildGuard(Some(child));

    let arch = archive_path(&target);
    assert!(
        wait_until(Duration::from_secs(6), || {
            arch.is_file() && has_entry(&arch, "debug/deps/first.rlib")
        }),
        "watch daemon did not pack initial tree"
    );

    std::thread::sleep(Duration::from_millis(100));
    fs::write(&second, b"two").unwrap();
    assert!(
        wait_until(Duration::from_secs(6), || has_entry(
            &arch,
            "debug/deps/second.rlib"
        )),
        "watch daemon did not repack after subsequent file write"
    );
}

fn has_entry(archive: &Path, rel: &str) -> bool {
    read_index(archive)
        .map(|entries| entries.iter().any(|e| e.path == rel))
        .unwrap_or(false)
}

#[test]
fn active_guard_interrupts_pack_without_deleting_target() {
    let (d, _g) = scratch("active-guard");
    let target = d.join("target");
    let store = d.join("store");
    let file = target.join("debug/deps/keep.rlib");
    fs::write(&file, b"keep-me").unwrap();

    let guard = cargo_compact::acquire_active_guard(&target).unwrap();
    let e1 = cargo_compact::pack(&target, cargo_compact::Level::new(1), 1, true).unwrap_err();
    assert_eq!(e1.kind(), std::io::ErrorKind::Interrupted);
    assert!(
        file.is_file(),
        "local pack must keep target/ when interrupted"
    );

    let e2 =
        cargo_compact::store::pack_shared(&target, &store, cargo_compact::Level::new(1), 1, true)
            .unwrap_err();
    assert_eq!(e2.kind(), std::io::ErrorKind::Interrupted);
    assert!(
        file.is_file(),
        "shared pack must keep target/ when interrupted"
    );
    drop(guard);

    cargo_compact::pack(&target, cargo_compact::Level::new(1), 1, true).unwrap();
    assert!(!target.exists());
}
