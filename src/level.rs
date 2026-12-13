//! zstd compression level, validated once at construction.

use crate::MAX_ZSTD_LEVEL;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Level(u8);

impl Level {
    /// Level 3 costs ~60% less CPU than 6 for ~7% more bytes.
    pub const DEFAULT: Level = Level(3);

    /// Clamp into zstd's supported range; the value is inherently small so no error.
    pub fn new(n: u8) -> Level {
        Level(n.clamp(1, MAX_ZSTD_LEVEL))
    }

    pub fn get(self) -> u8 {
        self.0
    }
}

impl Default for Level {
    fn default() -> Self {
        Level::DEFAULT
    }
}
