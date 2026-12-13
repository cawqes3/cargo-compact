//! Mapping from artifact file names to crate stems.

/// A dependency artifact's crate stem: `libfoo-<16 hex>.rlib` -> `foo`.
/// `build_script_build-<hash>` is never swept (it is always live).
pub fn artifact_stem(file_name: &str) -> Option<&str> {
    const EXT: [&str; 9] = [
        ".rlib", ".rmeta", ".d", ".o", ".so", ".a", ".dylib", ".dll", ".lib",
    ];
    let ext = EXT.iter().find(|e| file_name.ends_with(**e))?;
    let base = &file_name[..file_name.len() - ext.len()];
    // strip trailing -<16 hex>
    let bytes = base.as_bytes();
    if bytes.len() < 18 || bytes[bytes.len() - 17] != b'-' {
        return None;
    }
    let hash_part = &base[base.len() - 16..];
    if !hash_part.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let stem = &base[..base.len() - 17];
    let stem = stem.strip_prefix("lib").unwrap_or(stem);
    if stem.starts_with("build_script_build") {
        return None;
    }
    Some(stem)
}
