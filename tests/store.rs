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
