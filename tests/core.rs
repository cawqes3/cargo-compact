use cargo_compact::*;
use std::fs;

#[test]
fn stems_strip_hashes_and_lib_prefix() {
    assert_eq!(
        artifact_stem("libserde-1a2b3c4d5e6f7a8b.rlib"),
        Some("serde")
    );
    assert_eq!(artifact_stem("serde-1a2b3c4d5e6f7a8b.rmeta"), Some("serde"));
    assert_eq!(
        artifact_stem("my_crate-0123456789abcdef.d"),
        Some("my_crate")
    );
    assert_eq!(artifact_stem("libfoo-0123456789abcdef.so"), Some("foo"));
    assert_eq!(artifact_stem("foo.o"), None);
    assert_eq!(artifact_stem("build_script_build-0123456789abcdef"), None);
    assert_eq!(artifact_stem("README.md"), None);
    assert_eq!(artifact_stem("foo-nothexhay-0123456789abcde.rlib"), None);
}

#[test]
fn profile_dir_maps_dev_to_debug() {
    assert_eq!(profile_dir("dev"), "debug");
    assert_eq!(profile_dir("release"), "release");
    assert_eq!(profile_dir("bench"), "release");
    assert_eq!(profile_dir("custom"), "custom");
}

#[test]
fn lock_names_parse_without_toml() {
    let dir = std::env::temp_dir().join(format!("cc-lock-{}", std::process::id()));
    let _ = fs::create_dir_all(&dir);
    let path = dir.join("Cargo.lock");
    fs::write(
        &path,
        r#"
version = 4

[[package]]
name = "serde"
version = "1.0.228"

[[package]]
name = "toml"
version = "0.8.0"
"#,
    )
    .unwrap();
    let names = lock_names(&path).unwrap();
    assert!(names.contains("serde"));
    assert!(names.contains("toml"));
    assert_eq!(names.len(), 2);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn sweep_removes_orphans_and_keeps_live() {
    let root = std::env::temp_dir().join(format!("cc-sweep-{}", std::process::id()));
    let deps = root.join("debug/deps");
    fs::create_dir_all(&deps).unwrap();
    fs::write(root.join("Cargo.lock"), "[[package]]\nname = \"live\"\n").unwrap();
    fs::write(deps.join("liblive-0123456789abcdef.rlib"), b"keepme").unwrap();
    fs::write(deps.join("libdead-0123456789abcdef.rlib"), b"dropme").unwrap();
    fs::write(deps.join("notes.txt"), b"untouched").unwrap();

    let rep = sweep(&root, "dev", false);
    assert_eq!(rep.removed_files, 1);
    assert!(deps.join("liblive-0123456789abcdef.rlib").exists());
    assert!(!deps.join("libdead-0123456789abcdef.rlib").exists());
    assert!(deps.join("notes.txt").exists());
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn sweep_keeps_hyphenated_crates() {
    // Rust artifact names use underscores; Cargo.lock names use hyphens.
    let root = std::env::temp_dir().join(format!("cc-hyphen-{}", std::process::id()));
    let deps = root.join("debug/deps");
    fs::create_dir_all(&deps).unwrap();
    fs::write(
        root.join("Cargo.lock"),
        "[[package]]\nname = \"unicode-ident\"\n",
    )
    .unwrap();
    fs::write(deps.join("libunicode_ident-0123456789abcdef.rlib"), b"live").unwrap();

    let rep = sweep(&root, "dev", false);
    assert_eq!(rep.removed_files, 0, "hyphenated crate was wrongly swept");
    assert!(deps.join("libunicode_ident-0123456789abcdef.rlib").exists());
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn normalize_maps_hyphens_to_underscores() {
    assert_eq!(normalize_crate_name("unicode-ident"), "unicode_ident");
    assert_eq!(normalize_crate_name("serde"), "serde");
    assert_eq!(normalize_crate_name("a-b-c"), "a_b_c");
}

#[test]
fn sweep_dry_run_changes_nothing() {
    let root = std::env::temp_dir().join(format!("cc-dry-{}", std::process::id()));
    let deps = root.join("debug/deps");
    fs::create_dir_all(&deps).unwrap();
    fs::write(root.join("Cargo.lock"), "[[package]]\nname = \"live\"\n").unwrap();
    fs::write(deps.join("libdead-0123456789abcdef.rlib"), b"x").unwrap();

    let rep = sweep(&root, "dev", true);
    assert_eq!(rep.removed_files, 1);
    assert!(deps.join("libdead-0123456789abcdef.rlib").exists());
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn lock_is_exclusive_and_releases() {
    let root = std::env::temp_dir().join(format!("cc-lockfile-{}", std::process::id()));
    let target = root.join("target");
    fs::create_dir_all(&target).unwrap();
    {
        let _l = acquire_lock(&target).unwrap();
        assert!(acquire_lock(&target).is_err());
    }
    let _l = acquire_lock(&target).unwrap();
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn config_merge_strips_only_marked_block() {
    let text = "[build]\njobs = 4\n# >>> cargo-compact >>>\n[env]\nX = \"1\"\n# <<< cargo-compact <<<\n[net]\noffline = true\n";
    let out = cargo_compact::cargo_config::strip_marked_block(text);
    assert!(out.contains("jobs = 4"));
    assert!(out.contains("offline = true"));
    assert!(!out.contains("X = \"1\""));
}

#[test]
fn config_merge_leaves_unmarked_text_alone() {
    let text = "[build]\njobs = 4\n";
    assert_eq!(cargo_compact::cargo_config::strip_marked_block(text), text);
}

/// Two target directories in one project used to share a single `target.ccar`,
/// so the second build's archive overwrote the first's and a swap could delete
/// a tree against its sibling's index.
#[test]
fn sibling_target_directories_get_separate_archives() {
    let root = std::env::temp_dir().join(format!("cc-sib-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let a = root.join("target");
    let b = root.join("target2");
    fs::create_dir_all(&a).unwrap();
    fs::create_dir_all(&b).unwrap();
    fs::write(a.join("a.rlib"), b"alpha").unwrap();
    fs::write(b.join("b.rlib"), b"beta").unwrap();

    assert_ne!(
        archive_path(&a),
        archive_path(&b),
        "sibling targets must not share an archive"
    );
    // The default layout keeps its established name.
    assert!(archive_path(&a).ends_with("target.ccar"));

    pack(&a, Level::new(1), 1, false).unwrap();
    pack(&b, Level::new(1), 1, false).unwrap();
    let ea = cargo_compact::archive::read_index(&archive_path(&a)).unwrap();
    let eb = cargo_compact::archive::read_index(&archive_path(&b)).unwrap();
    assert_eq!(ea.iter().filter(|e| !e.is_dir()).count(), 1);
    assert_eq!(eb.iter().filter(|e| !e.is_dir()).count(), 1);
    assert_ne!(ea[0].path, eb[0].path, "archives were mixed up");
    let _ = fs::remove_dir_all(&root);
}

/// A restore must not start while another holder is working.
///
/// Restore writes the tree, so it can neither run alongside a pack (which
/// appends in place, leaving a torn footer at the end of the file until it
/// commits) nor alongside another restore (both truncate the same files).
/// These are two threads, not two processes, so `flock` is exercised on the
/// same fd table.
#[test]
fn a_reader_waits_for_a_writer_holding_the_lock() {
    let root = std::env::temp_dir().join(format!("cc-lockwait-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("target")).unwrap();
    let target = root.join("target");

    let held = std::sync::Arc::new(std::sync::Barrier::new(2));
    let acquired = held.clone();
    let dir = target.clone();
    let writer = std::thread::spawn(move || {
        let guard = acquire_lock(&dir).unwrap();
        // Signal only after the lock is ours, so the reader starts waiting
        // rather than racing to take it first.
        acquired.wait();
        std::thread::sleep(std::time::Duration::from_millis(200));
        drop(guard);
    });
    held.wait();

    let started = std::time::Instant::now();
    let read = acquire_write(&target).unwrap();
    // The writer sleeps 200 ms while holding the lock. If the reader did not
    // wait, it lands in single-digit milliseconds and the assertion fails.
    assert!(
        started.elapsed() >= std::time::Duration::from_millis(150),
        "reader took the lock while a writer held it, after {:?}",
        started.elapsed()
    );
    drop(read);
    writer.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

/// A repack of a nearly idle tree must extend the archive, not rebuild it.
///
/// The packer used to write into a staging file while telling `pack_dir` that
/// the *real* archive was the previous one, so the two paths never matched and
/// every repack silently copied the whole tree.
#[test]
fn a_repack_extends_the_archive_instead_of_rebuilding_it() {
    let root = std::env::temp_dir().join(format!("cc-append-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let target = root.join("target");
    fs::create_dir_all(target.join("debug/deps")).unwrap();
    fs::write(target.join("debug/deps/big.rlib"), vec![7u8; 128 * 1024]).unwrap();
    fs::write(target.join("debug/deps/one.rmeta"), b"one").unwrap();

    let first = pack(&target, Level::new(1), 1, false).unwrap();
    assert_eq!(first.recompressed, 2);
    let archive = archive_path(&target);
    let before_len = fs::metadata(&archive).unwrap().len();
    let before = cargo_compact::archive::read_index(&archive).unwrap();
    let big_before = before
        .iter()
        .find(|e| e.path.ends_with("big.rlib"))
        .expect("index lists the big artifact");

    fs::write(target.join("debug/deps/one.rmeta"), b"two").unwrap();
    let stats = pack(&target, Level::new(1), 1, false).unwrap();
    assert_eq!(stats.recompressed, 1, "only the changed file is compressed");
    assert_eq!(stats.reused, 1, "the unchanged artifact reuses its frame");

    let after_len = fs::metadata(&archive).unwrap().len();
    assert!(
        after_len < before_len + before_len / 2,
        "archive grew from {before_len} to {after_len}; every frame was copied"
    );
    let after = cargo_compact::archive::read_index(&archive).unwrap();
    let big_after = after
        .iter()
        .find(|e| e.path.ends_with("big.rlib"))
        .expect("index still lists the big artifact");
    assert_eq!(
        (big_before.comp_off, big_before.comp_len),
        (big_after.comp_off, big_after.comp_len),
        "the reused frame moved, so the repack rewrote the archive"
    );

    // The archive the append produced must still be readable end to end.
    let out = root.join("restored");
    cargo_compact::extract::extract_all(&archive, &out, false).unwrap();
    assert_eq!(
        fs::read(out.join("debug/deps/big.rlib")).unwrap(),
        vec![7u8; 128 * 1024]
    );
    assert_eq!(fs::read(out.join("debug/deps/one.rmeta")).unwrap(), b"two");
    let _ = fs::remove_dir_all(&root);
}

/// A pack that finds no regular files must not destroy the archive that still
/// holds the last good copy. `pack_dir` writes as it goes, so this used to
/// replace a full archive with a directory-only index and only then reject it.
#[test]
fn empty_pack_keeps_the_previous_archive_intact() {
    let root = std::env::temp_dir().join(format!("cc-empty-{}", std::process::id()));
    let target = root.join("target");
    fs::create_dir_all(target.join("debug/deps")).unwrap();
    fs::write(target.join("debug/deps/a.rlib"), b"artifact bytes").unwrap();

    let stats = pack(&target, Level::new(1), 1, false).unwrap();
    assert_eq!(stats.files, 1);

    let archive = archive_path(&target);
    let before = fs::read(&archive).unwrap();

    // Everything is gone except the directory skeleton the build left behind.
    fs::remove_file(target.join("debug/deps/a.rlib")).unwrap();
    let err = pack(&target, Level::new(1), 1, false).unwrap_err();
    assert!(err.to_string().contains("no regular files"), "{err}");

    assert_eq!(
        fs::read(&archive).unwrap(),
        before,
        "the previous archive was replaced by an empty one"
    );
    assert!(
        !archive.with_extension("ccar.tmp").exists(),
        "staged archive left behind"
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn format_bytes_and_duration_are_human_readable() {
    use std::time::Duration;
    assert_eq!(format_bytes(512), "512 B");
    assert_eq!(format_bytes(4096), "4 KiB");
    assert_eq!(format_bytes(15 * 1024 * 1024), "15.0 MiB");
    assert_eq!(format_bytes(2 * 1024 * 1024 * 1024), "2.00 GiB");

    assert_eq!(format_duration(Duration::from_millis(270)), "270 ms");
    assert_eq!(format_duration(Duration::from_millis(1250)), "1.25s");
}

#[test]
fn autostart_is_safe_noop_when_disabled() {
    // Runs under CARGO_COMPACT_DISABLE=1 in tests; verifies the public build.rs
    // hook can be invoked cleanly without panicking or failing.
    cargo_compact::autostart();
}

fn age(path: &std::path::Path, hours_ago: u64) {
    let t = std::time::SystemTime::now() - std::time::Duration::from_secs(hours_ago * 3600);
    let f = fs::File::options().write(true).open(path).unwrap();
    f.set_modified(t).unwrap();
}

#[test]
fn generation_sweep_drops_old_hashes_in_all_layouts() {
    let root = std::env::temp_dir().join(format!("cc-gen-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let dbg = root.join("debug");
    let deps = dbg.join("deps");
    fs::create_dir_all(&deps).unwrap();
    fs::write(
        root.join("Cargo.lock"),
        "[[package]]\nname = \"app\"\n\n[[package]]\nname = \"syn\"\n",
    )
    .unwrap();
    // five test-binary generations: newest two kept, older three dropped
    for (i, h) in [
        "aaaaaaaaaaaaaaa1",
        "aaaaaaaaaaaaaaa2",
        "aaaaaaaaaaaaaaa3",
        "aaaaaaaaaaaaaaa4",
        "aaaaaaaaaaaaaaa5",
    ]
    .iter()
    .enumerate()
    {
        let p = deps.join(format!("app-{h}"));
        fs::write(&p, vec![0u8; 100]).unwrap();
        age(&p, (4 - i as u64) * 10);
    }
    // incremental: crate-<13 base36>
    let inc = dbg.join("incremental");
    for (name, hrs) in [
        ("app-0abcdefghijkl", 0u64),
        ("app-1abcdefghijkl", 20),
        ("app-2abcdefghijkl", 30),
    ] {
        let d = inc.join(name).join("s-1");
        fs::create_dir_all(&d).unwrap();
        let f = d.join("dep-graph.bin");
        fs::write(&f, vec![0u8; 50]).unwrap();
        age(&f, hrs);
    }
    // new build layout: build/<pkg>/<hash>/
    let build = dbg.join("build");
    for (h, hrs) in [
        ("bbbbbbbbbbbbbbb1", 0u64),
        ("bbbbbbbbbbbbbbb2", 20),
        ("bbbbbbbbbbbbbbb3", 30),
    ] {
        let d = build.join("syn").join(h).join("out");
        fs::create_dir_all(&d).unwrap();
        let f = d.join("gen.rs");
        fs::write(&f, vec![0u8; 10]).unwrap();
        age(&f, hrs);
    }

    let dry = sweep(&root, "dev", true);
    assert_eq!(dry.removed_files, 3 + 1 + 1);
    assert!(
        deps.join("app-aaaaaaaaaaaaaaa1").exists(),
        "dry run deleted"
    );

    let rep = sweep(&root, "dev", false);
    assert_eq!(rep.removed_files, 5);
    let left = fs::read_dir(&deps).unwrap().count();
    assert_eq!(left, 2, "newest two generations stay");
    assert!(inc.join("app-0abcdefghijkl").exists());
    assert!(inc.join("app-1abcdefghijkl").exists());
    assert!(!inc.join("app-2abcdefghijkl").exists());
    assert!(build.join("syn/bbbbbbbbbbbbbbb1").exists());
    assert!(build.join("syn/bbbbbbbbbbbbbbb2").exists());
    assert!(!build.join("syn/bbbbbbbbbbbbbbb3").exists());
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn generation_sweep_keeps_recent_generations() {
    let root = std::env::temp_dir().join(format!("cc-gen-recent-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let deps = root.join("debug/deps");
    fs::create_dir_all(&deps).unwrap();
    fs::write(root.join("Cargo.lock"), "[[package]]\nname = \"foo\"\n").unwrap();
    for h in ["cccccccccccccccc", "dddddddddddddddd", "eeeeeeeeeeeeeeee"] {
        fs::write(deps.join(format!("libfoo-{h}.rlib")), b"x").unwrap();
    }
    let rep = sweep(&root, "dev", false);
    assert_eq!(rep.removed_files, 0, "generations built together must stay");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn generation_sweep_skips_shared_stems_and_non_ascii_names() {
    let root = std::env::temp_dir().join(format!("cc-gen-shared-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let deps = root.join("debug/deps");
    fs::create_dir_all(&deps).unwrap();
    // `integration` (test binaries of many members) is not a package;
    // `syn` has two versions locked; neither may be pruned.
    fs::write(
        root.join("Cargo.lock"),
        "[[package]]\nname = \"syn\"\n\n[[package]]\nname = \"syn\"\n",
    )
    .unwrap();
    for (i, h) in ["1111111111111111", "2222222222222222", "3333333333333333"]
        .iter()
        .enumerate()
    {
        for stem in ["integration", "libsyn"] {
            let ext = if stem == "libsyn" { ".rlib" } else { "" };
            let p = deps.join(format!("{stem}-{h}{ext}"));
            fs::write(&p, b"x").unwrap();
            age(&p, (2 - i as u64) * 30);
        }
    }
    let inc = root.join("debug/incremental");
    fs::create_dir_all(inc.join("日本語日本語日本語日本語")).unwrap();
    let rep = sweep(&root, "dev", false);
    assert_eq!(rep.removed_files, 0, "shared stems must survive");
    let _ = fs::remove_dir_all(&root);
}
