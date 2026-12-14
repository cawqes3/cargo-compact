use cargo_compact::archive::pack_dir;
use cargo_compact::store::{gc_store, pack_shared};
use cargo_compact::{Level, index_path, unpack};
use std::fs;
use std::path::PathBuf;

struct DirGuard(PathBuf);

impl Drop for DirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn scratch(tag: &str) -> (PathBuf, DirGuard) {
    let d = std::env::temp_dir().join(format!("cc-store-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    let guard = DirGuard(d.clone());
    (d, guard)
}

#[test]
fn shared_store_deduplicates_across_two_worktrees() {
    let (d, _g) = scratch("dedup");
    let store = d.join("store");
    let ta = d.join("wt_a/target");
    let tb = d.join("wt_b/target");
    fs::create_dir_all(ta.join("debug/deps")).unwrap();
    fs::create_dir_all(tb.join("debug/deps")).unwrap();

    let shared_bytes: Vec<u8> = (0..65536u32).map(|i| (i % 251) as u8).collect();
    fs::write(ta.join("debug/deps/libshared.rlib"), &shared_bytes).unwrap();
    fs::write(ta.join("debug/deps/liba.rlib"), b"worktree-a-only").unwrap();
    fs::write(tb.join("debug/deps/libshared.rlib"), &shared_bytes).unwrap();
    fs::write(tb.join("debug/deps/libb.rlib"), b"worktree-b-only").unwrap();

    let s1 = pack_shared(&ta, &store, Level::new(3), 2, true).unwrap();
    assert_eq!(s1.files, 2);
    assert_eq!(s1.recompressed, 2);
    assert!(!ta.exists());
    assert!(index_path(&ta).is_file());

    let s2 = pack_shared(&tb, &store, Level::new(3), 2, true).unwrap();
    assert_eq!(s2.files, 2);
    assert_eq!(s2.reused, 1, "shared blob should be deduplicated");
    assert_eq!(s2.recompressed, 1, "only worktree-b-only should compress");
    assert!(!tb.exists());

    assert_eq!(unpack(&ta).unwrap(), 2);
    assert_eq!(unpack(&tb).unwrap(), 2);
    assert_eq!(
        fs::read(ta.join("debug/deps/libshared.rlib")).unwrap(),
        shared_bytes
    );
    assert_eq!(
        fs::read(tb.join("debug/deps/libb.rlib")).unwrap(),
        b"worktree-b-only"
    );
}

#[test]
fn gc_prunes_deleted_worktree_blobs_and_keeps_live() {
    let (d, _g) = scratch("gc");
    let store = d.join("store");
    let ta = d.join("wt_a/target");
    let tb = d.join("wt_b/target");
    fs::create_dir_all(ta.join("debug/deps")).unwrap();
    fs::create_dir_all(tb.join("debug/deps")).unwrap();

    let shared_bytes: Vec<u8> = (0..32768u32).map(|i| (i % 199) as u8).collect();
    fs::write(ta.join("debug/deps/libshared.rlib"), &shared_bytes).unwrap();
    fs::write(ta.join("debug/deps/liba.rlib"), b"unique-a-bytes").unwrap();
    fs::write(tb.join("debug/deps/libshared.rlib"), &shared_bytes).unwrap();
    fs::write(tb.join("debug/deps/libb.rlib"), b"unique-b-bytes-to-prune").unwrap();

    pack_shared(&ta, &store, Level::new(3), 1, true).unwrap();
    pack_shared(&tb, &store, Level::new(3), 1, true).unwrap();

    // Agent B finishes and its worktree is deleted.
    fs::remove_dir_all(d.join("wt_b")).unwrap();

    let dry = gc_store(&store, true).unwrap();
    assert_eq!(dry.live_refs, 1);
    assert_eq!(dry.pruned_refs, 1);
    assert_eq!(dry.live_blobs, 2);
    assert_eq!(dry.removed_blobs, 1);

    let real = gc_store(&store, false).unwrap();
    assert_eq!(real.pruned_refs, 1);
    assert_eq!(real.removed_blobs, 1);
    assert_eq!(real.live_blobs, 2);

    let second = gc_store(&store, false).unwrap();
    assert_eq!(second.pruned_refs, 0);
    assert_eq!(second.removed_blobs, 0);
    assert_eq!(second.live_blobs, 2);

    assert_eq!(unpack(&ta).unwrap(), 2);
    assert_eq!(
        fs::read(ta.join("debug/deps/liba.rlib")).unwrap(),
        b"unique-a-bytes"
    );
}

#[test]
fn unpack_already_current_uses_mtime_fast_path_and_streaming_hash() {
    let (d, _g) = scratch("fastpath");
    let target = d.join("target");
    let file_a = target.join("debug/deps/a.rlib");
    let file_b = target.join("debug/deps/b.rlib");
    fs::create_dir_all(file_a.parent().unwrap()).unwrap();
    fs::write(&file_a, vec![7u8; 4096]).unwrap();
    fs::write(&file_b, b"second").unwrap();

    cargo_compact::pack(&target, Level::new(1), 2, true).unwrap();
    assert_eq!(unpack(&target).unwrap(), 2);
    // Warm run with matching mtimes should skip every file.
    assert_eq!(unpack(&target).unwrap(), 0);

    // Touch mtime without changing bytes: streaming hash fallback must still skip.
    fs::write(&file_b, b"second").unwrap();
    assert_eq!(unpack(&target).unwrap(), 0);

    // Corrupt bytes with same size: must detect mismatch and restore.
    fs::write(&file_b, b"SECOND").unwrap();
    assert_eq!(unpack(&target).unwrap(), 1);
    assert_eq!(fs::read(&file_b).unwrap(), b"second");
    let _ = pack_dir;
}

#[test]
fn concurrent_gc_and_pack_shared_preserve_all_blobs() {
    let (d, _g) = scratch("concur-gc");
    let store = d.join("store");
    let shared_bytes: Vec<u8> = (0..32768u32).map(|i| (i % 197) as u8).collect();

    let mut targets = Vec::new();
    for i in 0..4 {
        let t = d.join(format!("wt_{i}/target"));
        fs::create_dir_all(t.join("debug/deps")).unwrap();
        fs::write(t.join("debug/deps/libshared.rlib"), &shared_bytes).unwrap();
        fs::write(t.join("debug/deps/libu.rlib"), format!("unique-{i}")).unwrap();
        targets.push(t);
    }

    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let gc_stop = std::sync::Arc::clone(&stop);
    let gc_store_dir = store.clone();
    let gc_thread = std::thread::spawn(move || {
        while !gc_stop.load(std::sync::atomic::Ordering::Relaxed) {
            gc_store(&gc_store_dir, false).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    });

    std::thread::scope(|s| {
        for t in &targets {
            let st = store.clone();
            s.spawn(move || {
                pack_shared(t, &st, Level::new(3), 2, true).unwrap();
            });
        }
    });
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    gc_thread.join().unwrap();

    for (i, t) in targets.iter().enumerate() {
        assert!(!t.exists(), "target should be swapped out");
        assert_eq!(unpack(t).unwrap(), 2);
        assert_eq!(
            fs::read(t.join("debug/deps/libshared.rlib")).unwrap(),
            shared_bytes
        );
        assert_eq!(
            fs::read_to_string(t.join("debug/deps/libu.rlib")).unwrap(),
            format!("unique-{i}")
        );
    }
}

#[test]
fn shared_pack_with_max_packers_one_cli_succeeds() {
    let (d, _g) = scratch("maxpack1");
    let bin = env!("CARGO_BIN_EXE_cargo-compact");
    let store = d.join("store");
    let ta = d.join("wt_a/target");
    let tb = d.join("wt_b/target");
    fs::create_dir_all(ta.join("debug/deps")).unwrap();
    fs::create_dir_all(tb.join("debug/deps")).unwrap();
    fs::write(ta.join("debug/deps/a.rlib"), b"alpha").unwrap();
    fs::write(tb.join("debug/deps/b.rlib"), b"beta").unwrap();

    let mut children = Vec::new();
    for t in [&ta, &tb] {
        let child = std::process::Command::new(bin)
            .args(["pack", "--shared", "--swap", "--target-dir"])
            .arg(t)
            .env("CARGO_COMPACT_STORE", &store)
            .env("CARGO_COMPACT_MAX_PACKERS", "1")
            .spawn()
            .unwrap();
        children.push(child);
    }
    for mut c in children {
        assert!(c.wait().unwrap().success());
    }
    assert!(!ta.exists() && !tb.exists());
    assert_eq!(unpack(&ta).unwrap(), 1);
    assert_eq!(unpack(&tb).unwrap(), 1);
}
