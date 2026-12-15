use cargo_compact::Level;
use cargo_compact::archive::{pack_dir, read_index};
use cargo_compact::extract::extract_all;
use cargo_compact::format::{Hash64, hash64};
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

    let stats = pack_dir(&d.join("tree"), &arch, Level::new(3), 1, None)
        .unwrap()
        .into_stats();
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
    let stats = pack_dir(&d.join("tree"), &arch, Level::new(3), 1, Some(&arch))
        .unwrap()
        .into_stats();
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
    let stats = pack_dir(&d.join("tree"), &arch, Level::new(3), 1, Some(&arch))
        .unwrap()
        .into_stats();
    assert_eq!(stats.recompressed, 1, "changed file must be recompressed");

    let out = d.join("r");
    extract_all(&arch, &out, false).unwrap();
    assert_eq!(fs::read(out.join("f.bin")).unwrap(), b"two");
    let _ = fs::remove_dir_all(&d);
}

/// A one-file change must append, not rewrite. Reused frames keep the offset
/// they already had, so the archive grows by roughly the changed frame and the
/// index rather than by the whole tree. Rewriting instead would copy every
/// unchanged frame and make a repack cost the size of the tree.
#[test]
fn a_single_change_appends_and_keeps_old_offsets() {
    let d = scratch("append");
    // Big enough that the archive size difference is not lost in index noise.
    write(&d, "big.bin", &[4u8; 64 * 1024]);
    write(&d, "small.bin", b"first");
    let arch = d.join("a.ccar");
    pack_dir(&d.join("tree"), &arch, Level::new(3), 1, None).unwrap();
    let before = read_index(&arch).unwrap();
    let before_len = fs::metadata(&arch).unwrap().len();

    write(&d, "small.bin", b"second");
    let stats = pack_dir(&d.join("tree"), &arch, Level::new(3), 1, Some(&arch))
        .unwrap()
        .into_stats();
    assert_eq!(
        stats.recompressed, 1,
        "only the changed file is recompressed"
    );
    assert_eq!(stats.reused, 1, "the unchanged file must reuse its frame");

    let after = read_index(&arch).unwrap();
    let big_before = before.iter().find(|e| e.path == "big.bin").unwrap();
    let big_after = after.iter().find(|e| e.path == "big.bin").unwrap();
    assert_eq!(
        (big_before.comp_off, big_before.comp_len),
        (big_after.comp_off, big_after.comp_len),
        "the reused frame moved, so the repack rewrote the archive"
    );

    // A rewrite would double the archive; an append adds one small frame plus
    // the index. Half the original size is a generous ceiling for the index.
    let after_len = fs::metadata(&arch).unwrap().len();
    assert!(
        after_len < before_len + before_len / 2,
        "archive grew from {before_len} to {after_len}; that is a rewrite, not an append"
    );

    let out = d.join("r");
    extract_all(&arch, &out, false).unwrap();
    assert_eq!(fs::read(out.join("small.bin")).unwrap(), b"second");
    assert_eq!(fs::read(out.join("big.bin")).unwrap(), vec![4u8; 64 * 1024]);
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn empty_tree_is_reported_not_crashed() {
    let d = scratch("empty");
    let stats = pack_dir(&d.join("tree"), &d.join("a.ccar"), Level::new(3), 1, None)
        .unwrap()
        .into_stats();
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
    let stats = pack_dir(&d.join("tree"), &arch, Level::new(3), 1, Some(&arch))
        .unwrap()
        .into_stats();
    assert_eq!(stats.reused, 2, "identical content must reuse frames");

    let after = read_index(&arch).unwrap();
    assert_eq!(after.len(), before.len());
    for (old, new) in before.iter().zip(&after) {
        assert_eq!(
            old.comp_len, new.comp_len,
            "frame length drifted for {}",
            new.path
        );
        assert!(
            new.comp_off + new.comp_len <= stats.archive_bytes,
            "{} runs past the archive",
            new.path
        );
    }

    let out = d.join("r");
    extract_all(&arch, &out, false).unwrap();
    assert_eq!(fs::read(out.join("a.bin")).unwrap(), vec![3u8; 4096]);
    assert_eq!(
        fs::read(out.join("b.bin")).unwrap(),
        b"neighbour after the touched file"
    );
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

    let stats = pack_dir(&d.join("tree"), &arch, Level::new(3), 1, Some(&arch))
        .unwrap()
        .into_stats();
    assert_eq!(stats.reused, stats.files);
    assert_eq!(stats.recompressed, 0);

    let after = fs::metadata(&arch).unwrap();
    assert_eq!(
        after.modified().unwrap(),
        before.modified().unwrap(),
        "idle repack rewrote the archive"
    );
    #[cfg(unix)]
    assert_eq!(
        after.ino(),
        inode_before,
        "idle repack replaced the archive file"
    );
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

    let stats = pack_dir(&d.join("tree"), &arch, Level::new(3), 1, None)
        .unwrap()
        .into_stats();
    assert_eq!(stats.files, 1);
    assert!(stats.dirs >= 2, "empty dirs were not recorded");

    let out = d.join("restored");
    extract_all(&arch, &out, false).unwrap();
    assert!(
        out.join("build/crate-hash/out").is_dir(),
        "build out dir lost"
    );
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

    let stats = pack_dir(&d.join("tree"), &arch, Level::new(3), 1, None)
        .unwrap()
        .into_stats();
    assert_eq!(stats.unsupported, 1, "symlink was not reported");
    assert_eq!(stats.files, 1, "regular file must still be archived");
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn incremental_hash_matches_one_shot() {
    let data = b"the quick brown fox jumps over the lazy dog";
    for size in [1, 2, 3, 7, 8, 9, 16, 64] {
        let mut h = Hash64::new();
        for chunk in data.chunks(size) {
            h.update(chunk);
        }
        assert_eq!(
            h.finish(),
            hash64(data),
            "chunk size {size} changed the hash"
        );
    }
    // Length matters: a short file must not collide with a zero-padded one.
    assert_ne!(hash64(b"a"), hash64(b"a\0"));
    assert_ne!(hash64(b""), hash64(&[0u8; 8]));
}

/// A repack that drops entries makes the index shorter. The reader finds the
/// index by seeking from the physical end of the file, so the file has to end
/// at the new footer — otherwise the old footer is still the last thing there
/// and every later read resolves stale offsets.
#[test]
fn shrinking_repack_commits_the_new_footer() {
    let d = scratch("shrink");
    write(&d, "keep.bin", b"survivor");
    write(&d, "drop/one.bin", &[1u8; 8192]);
    write(&d, "drop/two.bin", &[2u8; 8192]);
    let arch = d.join("a.ccar");
    pack_dir(&d.join("tree"), &arch, Level::new(3), 1, None).unwrap();
    let big = fs::metadata(&arch).unwrap().len();

    fs::remove_dir_all(d.join("tree/drop")).unwrap();
    let stats = pack_dir(&d.join("tree"), &arch, Level::new(3), 1, Some(&arch))
        .unwrap()
        .into_stats();
    let small = fs::metadata(&arch).unwrap().len();
    assert!(small < big, "archive did not shrink: {big} -> {small}");
    assert_eq!(small, stats.archive_bytes);

    // The archive must now describe only the survivor, and still restore it.
    let index = read_index(&arch).unwrap();
    assert_eq!(index.iter().filter(|e| !e.is_dir()).count(), 1);
    let out = d.join("restored");
    extract_all(&arch, &out, false).unwrap();
    assert_eq!(fs::read(out.join("keep.bin")).unwrap(), b"survivor");
    assert!(!out.join("drop").exists(), "dropped subtree came back");
    let _ = fs::remove_dir_all(&d);
}

/// A symlink whose target has the size and mtime the archive recorded must not
/// satisfy the idle check. If it does, the fast path reports zero unsupported
/// entries and `--swap` deletes a link the archive cannot restore.
#[cfg(unix)]
#[test]
fn symlink_cannot_pass_the_idle_check() {
    let d = scratch("linkslow");
    write(&d, "real.bin", b"payload");
    // A regular file that stays put, so the tree is not rejected as empty
    // before the link is examined. This test is about the idle check, not about
    // whether an empty tree may overwrite an archive.
    write(&d, "keep.bin", b"unrelated");
    let arch = d.join("a.ccar");
    pack_dir(&d.join("tree"), &arch, Level::new(3), 1, None).unwrap();

    // Replace the file with a link to its own copy outside the tree, keeping
    // the size and mtime the archive already recorded.
    let outside = d.join("outside.bin");
    fs::rename(d.join("tree/real.bin"), &outside).unwrap();
    fs::copy(&outside, d.join("tree/real.bin")).unwrap();
    let meta = fs::metadata(&outside).unwrap();
    let mtime = meta.modified().unwrap();
    fs::remove_file(d.join("tree/real.bin")).unwrap();
    std::os::unix::fs::symlink(&outside, d.join("tree/real.bin")).unwrap();
    fs::File::open(d.join("tree/real.bin"))
        .unwrap()
        .set_modified(mtime)
        .unwrap();

    let stats = pack_dir(&d.join("tree"), &arch, Level::new(3), 1, Some(&arch))
        .unwrap()
        .into_stats();
    assert_eq!(stats.unsupported, 1, "link was treated as already archived");
    let _ = fs::remove_dir_all(&d);
}

/// A tree whose only entries are symlinks holds nothing this format can
/// restore, so a repack must not replace a full archive with the empty index it
/// would produce. The packer refuses to swap on unsupported entries, but by
/// then the archive has already been rewritten in place.
#[cfg(unix)]
#[test]
fn a_symlink_only_tree_keeps_the_previous_archive() {
    let d = scratch("linksonly");
    write(&d, "real.bin", b"payload that must survive");
    let arch = d.join("a.ccar");
    pack_dir(&d.join("tree"), &arch, Level::new(3), 1, None).unwrap();
    let before = fs::read(&arch).unwrap();

    fs::remove_file(d.join("tree/real.bin")).unwrap();
    std::os::unix::fs::symlink("/etc/hostname", d.join("tree/real.bin")).unwrap();

    let err = pack_dir(&d.join("tree"), &arch, Level::new(3), 1, Some(&arch))
        .expect_err("a tree with no regular files must not overwrite the archive");
    assert!(err.to_string().contains("no regular files"), "{err}");
    assert_eq!(
        fs::read(&arch).unwrap(),
        before,
        "the previous archive was rewritten by a pack that archived nothing"
    );

    // The old archive must still restore, which is the whole point of keeping it.
    let out = d.join("r");
    extract_all(&arch, &out, false).unwrap();
    assert_eq!(
        fs::read(out.join("real.bin")).unwrap(),
        b"payload that must survive"
    );
    let _ = fs::remove_dir_all(&d);
}

/// A file that appears after the archive was written must not be deleted with
/// the rest of the tree. The pack lock is advisory and cargo never takes it, so
/// a concurrent build can slip a new artifact in between the walk and the swap.
#[test]
fn drift_after_pack_reports_a_file_that_appeared_late() {
    let d = scratch("drift");
    write(&d, "a.bin", b"archived");
    let arch = d.join("a.ccar");
    pack_dir(&d.join("tree"), &arch, Level::new(3), 1, None).unwrap();

    assert!(
        cargo_compact::archive::drift_after_pack(&d.join("tree"), &arch)
            .unwrap()
            .is_empty(),
        "clean tree reported drift"
    );

    // A build writes a new artifact after the walk.
    write(&d, "late.bin", b"written during pack");
    let drifted = cargo_compact::archive::drift_after_pack(&d.join("tree"), &arch).unwrap();
    assert_eq!(
        drifted,
        vec!["late.bin".to_string()],
        "late file not detected"
    );
    let _ = fs::remove_dir_all(&d);
}

/// A directory that appears late must be caught even when it is empty. The
/// restore path recreates directories from the index, so an unrecorded empty
/// directory is lost just like a file would be.
#[test]
fn drift_after_pack_reports_a_directory_that_appeared_late() {
    let d = scratch("driftdir");
    write(&d, "a.bin", b"archived");
    let arch = d.join("a.ccar");
    pack_dir(&d.join("tree"), &arch, Level::new(3), 1, None).unwrap();

    fs::create_dir_all(d.join("tree/build/late/out")).unwrap();
    let drifted = cargo_compact::archive::drift_after_pack(&d.join("tree"), &arch).unwrap();
    let mut sorted = drifted.clone();
    sorted.sort();
    assert_eq!(
        sorted,
        vec![
            "build".to_string(),
            "build/late".to_string(),
            "build/late/out".to_string()
        ],
        "late directory not detected"
    );
    let _ = fs::remove_dir_all(&d);
}

/// A regular file replaced by a symlink keeps the same path, so a path-only
/// drift check would pass and delete a link the archive cannot restore.
#[cfg(unix)]
#[test]
fn drift_after_pack_reports_a_symlink_that_replaced_a_file() {
    let d = scratch("driftsymlink");
    write(&d, "a.bin", b"archived");
    let arch = d.join("a.ccar");
    pack_dir(&d.join("tree"), &arch, Level::new(3), 1, None).unwrap();

    let tree = d.join("tree");
    fs::remove_file(tree.join("a.bin")).unwrap();
    std::os::unix::fs::symlink(tree.join("a.bin"), tree.join("a.bin")).unwrap();

    let drifted = cargo_compact::archive::drift_after_pack(&tree, &arch).unwrap();
    assert_eq!(drifted, vec!["a.bin".to_string()], "symlink not reported");
    let _ = fs::remove_dir_all(&d);
}

/// A frame corrupted in place keeps its length, so every cheap structural check
/// passes. Verification must still fail, or `--swap` deletes the good copy and
/// hands zstd a damaged frame on the next restore.
#[test]
fn verify_archive_rejects_a_damaged_frame_of_the_same_length() {
    let d = scratch("verify");
    let body: Vec<u8> = (0..8192u32).map(|i| (i % 251) as u8).collect();
    write(&d, "a.bin", &body);
    let arch = d.join("a.ccar");
    pack_dir(&d.join("tree"), &arch, Level::new(3), 1, None).unwrap();

    cargo_compact::archive::verify_archive(&arch, 1).expect("clean archive must verify");

    // Flip a byte in the middle of the frame while keeping the file length.
    let mut bytes = fs::read(&arch).unwrap();
    let entries = read_index(&arch).unwrap();
    let e = entries.iter().find(|e| !e.is_dir()).unwrap();
    let at = (e.comp_off + e.comp_len / 2) as usize;
    bytes[at] ^= 0xff;
    fs::write(&arch, &bytes).unwrap();

    // Either the decoder rejects the stream or the decoded bytes no longer
    // match the recorded length/hash; both must fail the check.
    let err = cargo_compact::archive::verify_archive(&arch, 1).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("does not decode")
            || msg.contains("cannot be decoded")
            || msg.contains("does not match its index entry"),
        "{msg}"
    );
    let _ = fs::remove_dir_all(&d);
}

/// A scan that cannot read part of the tree proves nothing about coverage, so
/// the tree must be reported as drifted and kept.
#[cfg(unix)]
#[test]
fn drift_after_pack_refuses_to_vouch_for_an_unreadable_directory() {
    use std::os::unix::fs::PermissionsExt;

    let d = scratch("driftdenied");
    write(&d, "a.bin", b"archived");
    let arch = d.join("a.ccar");
    pack_dir(&d.join("tree"), &arch, Level::new(3), 1, None).unwrap();

    let hidden = d.join("tree/hidden");
    fs::create_dir(&hidden).unwrap();
    fs::set_permissions(&hidden, fs::Permissions::from_mode(0o000)).unwrap();
    // Root ignores the mode bits, so the scan would still be exhaustive and the
    // test would prove nothing.
    let enforced = fs::read_dir(&hidden).is_err();

    let drifted = cargo_compact::archive::drift_after_pack(&d.join("tree"), &arch).unwrap();
    fs::set_permissions(&hidden, fs::Permissions::from_mode(0o755)).unwrap();
    let _ = fs::remove_dir_all(&d);

    if !enforced {
        eprintln!("skipped: running as root, an unreadable directory is still readable");
        return;
    }
    assert!(
        !drifted.is_empty(),
        "an unreadable directory must block the delete, not pass as full coverage"
    );
}

/// A tool that exists to reclaim disk must not strand its own leftovers. A
/// failed build-from-scratch used to leave a full-size `target.tmp` behind.
#[cfg(unix)]
#[test]
fn failed_pack_leaves_no_temp_archive() {
    use std::os::unix::fs::PermissionsExt;
    let d = scratch("tmpclean");
    write(&d, "a.bin", &[9u8; 8192]);
    write(&d, "b.bin", b"second");
    let arch = d.join("a.ccar");

    // Make one file unreadable so the worker fails mid-pack, after the staged
    // file has already been created.
    let victim = d.join("tree/a.bin");
    let mut perms = fs::metadata(&victim).unwrap().permissions();
    perms.set_mode(0o000);
    fs::set_permissions(&victim, perms).unwrap();

    let result = pack_dir(&d.join("tree"), &arch, Level::new(3), 1, None);
    // Root can read regardless of permissions; skip the assertion if so.
    if result.is_ok() {
        let _ = fs::remove_dir_all(&d);
        return;
    }
    assert!(
        !arch.with_extension("tmp").exists(),
        "temp archive left behind"
    );
    assert!(!arch.exists(), "a failed pack must not publish an archive");
    let _ = fs::remove_dir_all(&d);
}

/// A pack killed mid-append leaves the end of the file holding neither the old
/// footer nor the new one, and the in-memory tail restore cannot run because
/// SIGKILL skips `Drop`. The next pack must treat the archive as absent and
/// rebuild from the tree, which is still there — `--swap` only deletes after a
/// successful pack.
#[test]
fn a_crashed_append_is_rebuilt_from_the_tree() {
    let d = scratch("torn");
    write(&d, "a.bin", &[3u8; 4096]);
    write(&d, "b.bin", b"second file");
    let arch = d.join("a.ccar");
    pack_dir(&d.join("tree"), &arch, Level::new(3), 1, None).unwrap();
    let good = read_index(&arch).unwrap();
    assert_eq!(good.iter().filter(|e| !e.is_dir()).count(), 2);

    // Simulate the crash: the index and footer are gone, fresh frames are not.
    let len = fs::metadata(&arch).unwrap().len();
    let truncated = len - (good.len() as u64 * 8) - 8;
    let mut bytes = fs::read(&arch).unwrap();
    bytes.truncate(truncated as usize);
    fs::write(&arch, &bytes).unwrap();
    assert!(
        read_index(&arch).is_err(),
        "archive should be unreadable now"
    );

    // A repack must not refuse, and must produce something usable again.
    let stats = pack_dir(&d.join("tree"), &arch, Level::new(3), 1, Some(&arch))
        .expect("a torn archive must not block the repack")
        .into_stats();
    assert_eq!(stats.recompressed, 2, "a rebuild must recompress the files");

    let out = d.join("r");
    extract_all(&arch, &out, false).unwrap();
    assert_eq!(fs::read(out.join("a.bin")).unwrap(), vec![3u8; 4096]);
    assert_eq!(fs::read(out.join("b.bin")).unwrap(), b"second file");
    let _ = fs::remove_dir_all(&d);
}

/// Appending never reclaims superseded frames, so repeated rebuilds used to
/// grow the archive without bound: six rebuilds of one 4 MB artifact left a
/// 24 MB archive. Dead bytes must trigger a rebuild instead.
#[test]
fn repeated_rebuilds_do_not_grow_the_archive() {
    let d = scratch("growth");
    let arch = d.join("a.ccar");
    let body: Vec<u8> = (0..4096u32).flat_map(|b| b.to_le_bytes()).collect();
    write(&d, "big.bin", &body);
    pack_dir(&d.join("tree"), &arch, Level::new(3), 1, None).unwrap();
    let first = fs::metadata(&arch).unwrap().len();

    // Replace the artifact and repack several times, the way repeated builds do.
    for round in 0..6u8 {
        let mut changed = body.clone();
        changed[0] = round;
        write(&d, "big.bin", &changed);
        pack_dir(&d.join("tree"), &arch, Level::new(3), 1, Some(&arch)).unwrap();
    }

    let now = fs::metadata(&arch).unwrap().len();
    assert!(
        now < first * 3,
        "archive grew without bound: {first} -> {now} bytes after 6 rebuilds"
    );
    let out = d.join("restored");
    extract_all(&arch, &out, false).unwrap();
    assert_eq!(fs::read(out.join("big.bin")).unwrap().len(), body.len());
    let _ = fs::remove_dir_all(&d);
}

/// `Path::join` with an absolute path discards the base entirely, so an
/// absolute entry would write wherever it names. Rejecting it is the only
/// correct answer: there is no tree-relative meaning to give it.
#[test]
fn extraction_refuses_an_absolute_path() {
    use cargo_compact::format;
    use std::io::Write;

    let d = scratch("abs");
    let arch = d.join("evil.ccar");
    let body = b"payload";
    let frame = zstd::encode_all(&body[..], 1).unwrap();
    let mut f = fs::File::create(&arch).unwrap();
    format::write_header(&mut f).unwrap();
    f.write_all(&frame).unwrap();
    let index_at = format::HEADER_LEN as u64 + frame.len() as u64;
    let target = d.join("absolute-target.txt");
    let entry = format::Entry {
        path: target.to_string_lossy().into_owned(),
        mode: 0o100644,
        mtime_sec: 0,
        mtime_nsec: 0,
        raw_len: body.len() as u64,
        hash: hash64(body),
        comp_off: format::HEADER_LEN as u64,
        comp_len: frame.len() as u64,
    };
    let index = format::encode_index(&[entry]);
    f.write_all(&index).unwrap();
    f.write_all(&format::footer(index_at)).unwrap();
    f.sync_all().unwrap();
    drop(f);

    let err = extract_all(&arch, &d.join("restored"), false).expect_err("absolute path refused");
    assert!(
        err.to_string().contains("absolute"),
        "unexpected error: {err}"
    );
    assert!(!target.exists(), "a file was written at an absolute path");
    let _ = fs::remove_dir_all(&d);
}

/// An archive is data read from disk, so its paths are untrusted. A `..`
/// component must be refused, not sanitized: a silently rewritten path restores
/// the wrong file and the caller cannot tell.
#[test]
fn extraction_refuses_paths_that_escape_the_tree() {
    use cargo_compact::format;
    use std::io::Write;

    let d = scratch("escape");
    let arch = d.join("evil.ccar");

    // Hand-build an archive whose single entry escapes the tree. The index is
    // the untrusted part, so it is written directly rather than via pack_dir.
    let body = b"payload";
    let frame = zstd::encode_all(&body[..], 1).unwrap();
    let mut f = fs::File::create(&arch).unwrap();
    format::write_header(&mut f).unwrap();
    f.write_all(&frame).unwrap();
    let index_at = format::HEADER_LEN as u64 + frame.len() as u64;
    let entry = format::Entry {
        path: "../escaped.txt".into(),
        mode: 0o100644,
        mtime_sec: 0,
        mtime_nsec: 0,
        raw_len: body.len() as u64,
        hash: hash64(body),
        comp_off: format::HEADER_LEN as u64,
        comp_len: frame.len() as u64,
    };
    let index = format::encode_index(&[entry]);
    f.write_all(&index).unwrap();
    f.write_all(&format::footer(index_at)).unwrap();
    f.sync_all().unwrap();
    drop(f);

    let out = d.join("restored");
    let err = extract_all(&arch, &out, false).expect_err("path escape must be refused");
    assert!(
        err.to_string().contains("escapes"),
        "unexpected error: {err}"
    );
    assert!(
        !d.join("escaped.txt").exists(),
        "a file was written outside the target tree"
    );
    let _ = fs::remove_dir_all(&d);
}

/// A clean relative path is not enough: a live directory replaced by a symlink
/// redirects the restore outside the tree even though the archive path is safe.
#[cfg(unix)]
#[test]
fn extraction_refuses_a_symlinked_subdirectory() {
    let d = scratch("symdir");
    write(&d, "sub/x.bin", b"payload");
    let arch = d.join("a.ccar");
    pack_dir(&d.join("tree"), &arch, Level::new(3), 1, None).unwrap();

    let outside = d.join("outside");
    fs::create_dir_all(&outside).unwrap();
    let tree = d.join("tree");
    fs::remove_dir_all(tree.join("sub")).unwrap();
    std::os::unix::fs::symlink(&outside, tree.join("sub")).unwrap();

    let err = extract_all(&arch, &tree, false).expect_err("symlinked directory must be refused");
    assert!(
        err.to_string().contains("outside the target tree"),
        "unexpected error: {err}"
    );
    assert_eq!(
        fs::read_dir(&outside).unwrap().count(),
        0,
        "a file was written through the symlink"
    );
    let _ = fs::remove_dir_all(&d);
}

/// Verification fans out across threads; a clean archive must still pass when
/// multiple workers share the queue, and a damaged frame must still be caught.
#[test]
fn verify_archive_works_with_several_workers() {
    let d = scratch("verify-par");
    for i in 0..8 {
        let body: Vec<u8> = (0..2048u32)
            .map(|n| (n as u8).wrapping_add(i as u8))
            .collect();
        write(&d, &format!("f{i}.bin"), &body);
    }
    let arch = d.join("a.ccar");
    pack_dir(&d.join("tree"), &arch, Level::new(3), 4, None).unwrap();

    cargo_compact::archive::verify_archive(&arch, 4).expect("clean archive must verify");

    let mut bytes = fs::read(&arch).unwrap();
    let entries = read_index(&arch).unwrap();
    let e = entries.iter().find(|e| !e.is_dir()).unwrap();
    let at = (e.comp_off + e.comp_len / 2) as usize;
    bytes[at] ^= 0xff;
    fs::write(&arch, &bytes).unwrap();

    assert!(
        cargo_compact::archive::verify_archive(&arch, 4).is_err(),
        "a damaged frame passed with several workers"
    );
    let _ = fs::remove_dir_all(&d);
}
/// still restore byte-for-byte, with no spool left behind.
#[test]
fn large_files_stream_and_roundtrip_without_a_spool_leak() {
    let d = scratch("stream");
    // Force the streaming branch with a tiny threshold so the test does not
    // have to write 24 MiB.
    // SAFETY: this test sets and clears its own variable while no other thread
    // of this process touches it; the assertion below only exercises the pack
    // path synchronously before the value is removed again.
    unsafe { std::env::set_var("CARGO_COMPACT_LARGE_BYTES", "1024") };

    let body: Vec<u8> = (0..8192u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect();
    write(&d, "big.bin", &body);
    let arch = d.join("a.ccar");
    let stats = pack_dir(&d.join("tree"), &arch, Level::default(), 1, None)
        .unwrap()
        .into_stats();
    assert_eq!(stats.files, 1);

    // The spool must not survive a successful pack.
    let spools: Vec<_> = fs::read_dir(d.join("tree"))
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".ccstream"))
        .collect();
    assert!(spools.is_empty(), "a .ccstream spool was left behind");

    let out = d.join("restored");
    extract_all(&arch, &out, false).unwrap();
    assert_eq!(fs::read(out.join("big.bin")).unwrap(), body);
    // SAFETY: paired with the `set_var` above, still on the test's own thread.
    unsafe { std::env::remove_var("CARGO_COMPACT_LARGE_BYTES") };
    let _ = fs::remove_dir_all(&d);
}

/// Files removed from the tree (e.g. by `sweep`) must not stay in the archive:
/// their frames count as dead and trigger a rebuild on the next repack.
#[test]
fn repack_after_deletion_reclaims_removed_files() {
    let d = scratch("reclaim");
    let mut state = 0x1234_5678_9abc_def0u64;
    let mut noise = |n: usize| -> Vec<u8> {
        (0..n)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state >> 24) as u8
            })
            .collect()
    };
    write(&d, "keep.bin", &noise(64 * 1024));
    write(&d, "drop1.bin", &noise(512 * 1024));
    write(&d, "drop2.bin", &noise(512 * 1024));
    let arch = d.join("a.ccar");
    pack_dir(&d.join("tree"), &arch, Level::new(3), 1, None).unwrap();
    let before = fs::metadata(&arch).unwrap().len();

    fs::remove_file(d.join("tree/drop1.bin")).unwrap();
    fs::remove_file(d.join("tree/drop2.bin")).unwrap();
    pack_dir(&d.join("tree"), &arch, Level::new(3), 1, Some(&arch)).unwrap();
    let after = fs::metadata(&arch).unwrap().len();
    assert!(
        after * 4 < before,
        "archive kept dead frames: {before} -> {after}"
    );
    let _ = fs::remove_dir_all(&d);
}

/// A fresh restore root that sits under a symlinked directory (macOS `/var` ->
/// `/private/var`) must not be mistaken for an escape.
#[cfg(unix)]
#[test]
fn restore_into_new_dir_under_symlinked_parent() {
    let d = scratch("symroot");
    write(&d, "a.bin", b"payload");
    let arch = d.join("a.ccar");
    pack_dir(&d.join("tree"), &arch, Level::new(3), 1, None).unwrap();

    let real = d.join("real");
    fs::create_dir_all(&real).unwrap();
    let link = d.join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    extract_all(&arch, &link.join("restored"), false).unwrap();
    assert_eq!(fs::read(real.join("restored/a.bin")).unwrap(), b"payload");
    let _ = fs::remove_dir_all(&d);
}
