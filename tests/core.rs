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
    fs::create_dir_all(&root).unwrap();
    {
        let _l = acquire_lock(&root).unwrap();
        assert!(acquire_lock(&root).is_err());
    }
    let _l = acquire_lock(&root).unwrap();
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
