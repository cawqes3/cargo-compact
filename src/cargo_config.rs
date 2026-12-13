//! Editing `.cargo/config.toml` without clobbering the user's settings.
//!
//! Our settings live between two marker comments. Re-running replaces only that
//! block; everything the user wrote is preserved verbatim.

/// Opening marker for the managed block.
pub const BEGIN: &str = "# >>> cargo-compact >>>";
/// Closing marker for the managed block.
pub const END: &str = "# <<< cargo-compact <<<";

/// Remove a previously written marked block so it can be replaced.
pub fn strip_marked_block(text: &str) -> String {
    let mut out = String::new();
    let mut inside = false;
    for line in text.lines() {
        if line.trim() == BEGIN {
            inside = true;
        } else if line.trim() == END {
            inside = false;
        } else if !inside {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// The block we append, given the chosen `profile.dev.debug` value.
pub fn managed_block(debug: &str) -> String {
    format!(
        "{BEGIN}\n[env]\nCARGO_PROFILE_DEV_DEBUG = \"{debug}\"\nCARGO_INCREMENTAL = \"0\"\n{END}\n"
    )
}
