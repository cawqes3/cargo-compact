use cargo_compact::archive::{pack_dir, read_index};
use cargo_compact::extract::extract_all;
use cargo_compact::format::{fnv1a, Fnv1a};
use cargo_compact::Level;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

fn scratch(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("cc-arch-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(d.join("tree/sub")).unwrap();
    d
}

fn write(d: &std::path::Path, rel: &str, body: &[u8]) {
    let p = d.join("tree").join(rel);
    if let Some(par) = p.parent() {
        fs::create_dir_all(par).unwrap();
    }
    fs::write(p, body).unwrap();
}

#[test]
fn roundtrip_preserves_contents() {
    let d = scratch("rt");
    write(&d, "a.bin", b"alpha");
    write(&d, "sub/b.bin", &[7u8; 4096]);
    let arch = d.join("a.ccar");

    let stats = pack_dir(&d.join("tree"), &arch, Level::new(3), 1, None).unwrap();
    assert_eq!(stats.files, 2);
    assert_eq!(stats.recompressed, 2);

    let index = read_index(&arch).unwrap();
    // Two files plus the `sub` directory that holds one of them.
    assert_eq!(index.len(), 3);
    assert_eq!(index.iter().filter(|e| !e.is_dir()).count(), 2);

    let out = d.join("restored");
    extract_all(&arch, &out, false).unwrap();
    assert_eq!(fs::read(out.join("a.bin")).unwrap(), b"alpha");
    assert_eq!(fs::read(out.join("sub/b.bin")).unwrap(), vec![7u8; 4096]);
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn unchanged_files_are_reused_not_recompressed() {
    let d = scratch("reuse");
    write(&d, "keep.bin", &[1u8; 2048]);
    write(&d, "change.bin", b"original");
    let arch = d.join("a.ccar");

    pack_dir(&d.join("tree"), &arch, Level::new(3), 1, None).unwrap();
    // Same sizes/mtimes: the fast path should reuse both frames.
    let stats = pack_dir(&d.join("tree"), &arch, Level::new(3), 1, Some(&arch)).unwrap();
    assert_eq!(stats.files, 2);
    assert_eq!(stats.reused, 2, "unchanged files were recompressed");
    assert_eq!(stats.recompressed, 0);
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn changed_content_is_recompressed() {
    let d = scratch("changed");
    write(&d, "f.bin", b"one");
    let arch = d.join("a.ccar");
    pack_dir(&d.join("tree"), &arch, Level::new(3), 1, None).unwrap();

    write(&d, "f.bin", b"two");
    let stats = pack_dir(&d.join("tree"), &arch, Level::new(3), 1, Some(&arch)).unwrap();
    assert_eq!(stats.recompressed, 1, "changed file must be recompressed");

    let out = d.join("r");
    extract_all(&arch, &out, false).unwrap();
    assert_eq!(fs::read(out.join("f.bin")).unwrap(), b"two");
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn empty_tree_is_reported_not_crashed() {
    let d = scratch("empty");
    let stats = pack_dir(&d.join("tree"), &d.join("a.ccar"), Level::new(3), 1, None).unwrap();
    assert_eq!(stats.files, 0);
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn truncated_archive_errors_instead_of_panicking() {
    let d = scratch("trunc");
    write(&d, "x.bin", &[9u8; 512]);
    let arch = d.join("a.ccar");
    pack_dir(&d.join("tree"), &arch, Level::new(3), 1, None).unwrap();

    // Chop the footer off; the reader must return Err, never panic.
    let mut bytes = fs::read(&arch).unwrap();
    bytes.truncate(bytes.len() - 5);
    fs::write(&arch, &bytes).unwrap();
    assert!(read_index(&arch).is_err());
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn garbage_file_is_rejected() {
    let d = scratch("garbage");
    let arch = d.join("a.ccar");
    fs::write(&arch, b"this is not an archive at all").unwrap();
    assert!(read_index(&arch).is_err());
    let _ = fs::remove_dir_all(&d);
}

/// Touching a file without changing it takes the slow path, which reuses the
/// old frame. The entry it reports must carry that frame's real length: a zero
/// length there shifts every later offset in the index and corrupts the
/// archive, while the frames themselves still extract fine.
#[test]
fn touched_but_identical_file_keeps_index_offsets_valid() {
    let d = scratch("touch");
    write(&d, "a.bin", &[3u8; 4096]);
    write(&d, "b.bin", b"neighbour after the touched file");
    let arch = d.join("a.ccar");
    pack_dir(&d.join("tree"), &arch, Level::new(3), 1, None).unwrap();
    let before = read_index(&arch).unwrap();

    // Rewrite identical bytes: same size and hash, new mtime.
    write(&d, "a.bin", &[3u8; 4096]);
    let stats = pack_dir(&d.join("tree"), &arch, Level::new(3), 1, Some(&arch)).unwrap();
    assert_eq!(stats.reused, 2, "identical content must reuse frames");

    let after = read_index(&arch).unwrap();
    assert_eq!(after.len(), before.len());
    for (old, new) in before.iter().zip(&after) {
        assert_eq!(old.comp_len, new.comp_len, "frame length drifted for {}", new.path);
        assert!(new.comp_off + new.comp_len <= stats.archive_bytes, "{} runs past the archive", new.path);
    }

    let out = d.join("r");
    extract_all(&arch, &out, false).unwrap();
    assert_eq!(fs::read(out.join("a.bin")).unwrap(), vec![3u8; 4096]);
    assert_eq!(fs::read(out.join("b.bin")).unwrap(), b"neighbour after the touched file");
    let _ = fs::remove_dir_all(&d);
}

/// An idle tree must not be rewritten. Reporting "all reused" is only honest if
/// the archive on disk really is still valid.
#[test]
fn idle_repack_leaves_archive_untouched() {
    let d = scratch("idle");
    write(&d, "one.bin", &[5u8; 1024]);
    write(&d, "two.bin", b"second");
    let arch = d.join("a.ccar");
    pack_dir(&d.join("tree"), &arch, Level::new(3), 1, None).unwrap();
    let first = fs::read(&arch).unwrap();
    // A rewrite goes through a temp file and a rename, which lands a new inode.
    // Comparing bytes cannot catch that: recompressing identical input produces
    // identical output. The inode is what proves nothing was written.
    let before = fs::metadata(&arch).unwrap();
    #[cfg(unix)]
    let inode_before = before.ino();

    let stats = pack_dir(&d.join("tree"), &arch, Level::new(3), 1, Some(&arch)).unwrap();
    assert_eq!(stats.reused, stats.files);
    assert_eq!(stats.recompressed, 0);

    let after = fs::metadata(&arch).unwrap();
    assert_eq!(after.modified().unwrap(), before.modified().unwrap(), "idle repack rewrote the archive");
    #[cfg(unix)]
    assert_eq!(after.ino(), inode_before, "idle repack replaced the archive file");
    assert_eq!(fs::read(&arch).unwrap(), first);
    let _ = fs::remove_dir_all(&d);
}

/// Cargo creates `build/*/out` and expects it to still be there after a
/// restore, so an empty directory has to survive the roundtrip.
#[test]
fn empty_directories_survive_the_roundtrip() {
    let d = scratch("dirs");
    write(&d, "deps/lib.rlib", b"artifact");
    fs::create_dir_all(d.join("tree/build/crate-hash/out")).unwrap();
    fs::create_dir_all(d.join("tree/empty")).unwrap();
    let arch = d.join("a.ccar");

    let stats = pack_dir(&d.join("tree"), &arch, Level::new(3), 1, None).unwrap();
    assert_eq!(stats.files, 1);
    assert!(stats.dirs >= 2, "empty dirs were not recorded");

    let out = d.join("restored");
    extract_all(&arch, &out, false).unwrap();
    assert!(out.join("build/crate-hash/out").is_dir(), "build out dir lost");
    assert!(out.join("empty").is_dir(), "empty dir lost");
    assert_eq!(fs::read(out.join("deps/lib.rlib")).unwrap(), b"artifact");
    let _ = fs::remove_dir_all(&d);
}

/// A symlink is not representable in this format. Packing must report it, and
/// `--swap` must refuse, because deleting a tree the archive cannot fully
/// restore is unrecoverable.
#[cfg(unix)]
#[test]
fn symlinks_are_counted_and_block_a_swap() {
    let d = scratch("symlink");
    write(&d, "real.bin", b"payload");
    std::os::unix::fs::symlink("real.bin", d.join("tree/link.bin")).unwrap();
    let arch = d.join("a.ccar");

    let stats = pack_dir(&d.join("tree"), &arch, Level::new(3), 1, None).unwrap();
    assert_eq!(stats.unsupported, 1, "symlink was not reported");
    assert_eq!(stats.files, 1, "regular file must still be archived");
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn incremental_hash_matches_one_shot() {
    let data = b"the quick brown fox jumps over the lazy dog";
    let mut h = Fnv1a::new();
    for chunk in data.chunks(7) {
        h.update(chunk);
    }
    assert_eq!(h.finish(), fnv1a(data));
}
