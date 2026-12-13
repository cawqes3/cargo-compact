//! On-disk container format: a log of per-file zstd frames plus an index.
//!
//! Layout:
//!   header (16 bytes: magic, version, reserved)
//!   body   (concatenated zstd frames, one per file)
//!   index  (entries, encoded back to back)
//!   footer (u64 index_offset, 8-byte magic)
//!
//! One frame per file is what makes packing incremental: an unchanged file's
//! compressed bytes can be copied into the new archive without recompressing.

use std::io::{self, Read, Write};

pub const MAGIC: &[u8; 8] = b"CCARLOG1";
pub const FOOTER_MAGIC: &[u8; 8] = b"CCARIDX1";
pub const HEADER_LEN: usize = 16;
pub const FOOTER_LEN: usize = 16;

/// One archived file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub path: String,
    pub mode: u32,
    pub mtime_sec: i64,
    pub mtime_nsec: u32,
    pub raw_len: u64,
    pub hash: u64,
    pub comp_off: u64,
    pub comp_len: u64,
}

/// `st_mode` bits that classify an entry, and the directory value among them.
const MODE_TYPE_MASK: u32 = 0o170000;
const MODE_DIR: u32 = 0o040000;
/// `st_mode` for a stored directory. Cargo creates `build/*/out` and expects it
/// to survive, so an empty directory is archived as an entry with no frame.
pub const DIR_MODE: u32 = MODE_DIR | 0o755;

impl Entry {
    /// A directory rather than a file: no frame, no body bytes.
    pub fn is_dir(&self) -> bool {
        self.mode & MODE_TYPE_MASK == MODE_DIR
    }

    /// Same identity as another entry. Size plus content hash only: mtime is
    /// recorded but deliberately not compared, because restoring a tree cannot
    /// portably set mtimes and a spurious mtime change would defeat reuse.
    pub fn same_content(&self, other: &Entry) -> bool {
        self.raw_len == other.raw_len && self.hash == other.hash
    }
}

const HASH_SEED: u64 = 0x9e37_79b9_7f4a_7c15;
const HASH_MUL: u64 = 0x517c_c1b7_2722_0a95;

/// Content hash used to decide whether a touched file still matches its
/// archived frame.
///
/// FNV-1a was the first choice here and cost ~40% of compression time: it
/// consumes one byte per round with a serial dependency, so it runs at roughly
/// 1 GB/s. Artifacts are hundreds of megabytes, which made the hash the second
/// most expensive thing a pack did. This folds eight bytes per round instead,
/// keeps the same incremental contract, and is only ever compared for equality,
/// so it does not need cryptographic strength.
#[derive(Debug, Clone)]
pub struct Hash64 {
    state: u64,
    /// Bytes that did not fill a whole word yet, so update can be called with
    /// arbitrary chunk boundaries and still hash the same stream.
    tail: [u8; 8],
    tail_len: usize,
}

impl Hash64 {
    pub fn new() -> Self {
        Hash64 {
            state: HASH_SEED,
            tail: [0; 8],
            tail_len: 0,
        }
    }

    #[inline]
    fn mix(&mut self, word: u64) {
        self.state = (self.state.rotate_left(5) ^ word).wrapping_mul(HASH_MUL);
    }

    pub fn update(&mut self, mut bytes: &[u8]) {
        if self.tail_len > 0 {
            let take = (8 - self.tail_len).min(bytes.len());
            self.tail[self.tail_len..self.tail_len + take].copy_from_slice(&bytes[..take]);
            self.tail_len += take;
            bytes = &bytes[take..];
            if self.tail_len < 8 {
                return;
            }
            let word = u64::from_le_bytes(self.tail);
            self.mix(word);
            self.tail_len = 0;
        }
        let mut words = bytes.chunks_exact(8);
        for w in words.by_ref() {
            self.mix(u64::from_le_bytes([
                w[0], w[1], w[2], w[3], w[4], w[5], w[6], w[7],
            ]));
        }
        let rest = words.remainder();
        self.tail[..rest.len()].copy_from_slice(rest);
        self.tail_len = rest.len();
    }

    pub fn finish(&self) -> u64 {
        // Fold the partial word in with its length so "a" and "a\0" differ.
        let mut h = self.state;
        let mut word = [0u8; 8];
        word[..self.tail_len].copy_from_slice(&self.tail[..self.tail_len]);
        h = (h.rotate_left(5) ^ u64::from_le_bytes(word) ^ (self.tail_len as u64))
            .wrapping_mul(HASH_MUL);
        h
    }
}

impl Default for Hash64 {
    fn default() -> Self {
        Self::new()
    }
}

/// One-shot hash of an in-memory slice.
pub fn hash64(bytes: &[u8]) -> u64 {
    let mut h = Hash64::new();
    h.update(bytes);
    h.finish()
}

fn put_u16(w: &mut Vec<u8>, v: u16) {
    w.extend_from_slice(&v.to_le_bytes());
}
fn put_u32(w: &mut Vec<u8>, v: u32) {
    w.extend_from_slice(&v.to_le_bytes());
}
fn put_u64(w: &mut Vec<u8>, v: u64) {
    w.extend_from_slice(&v.to_le_bytes());
}
fn put_i64(w: &mut Vec<u8>, v: i64) {
    w.extend_from_slice(&v.to_le_bytes());
}

pub fn write_header(w: &mut impl Write) -> io::Result<()> {
    let mut buf = Vec::with_capacity(HEADER_LEN);
    buf.extend_from_slice(MAGIC);
    buf.push(1); // version
    buf.extend_from_slice(&[0u8; 7]);
    w.write_all(&buf)
}

pub fn read_header(r: &mut impl Read) -> io::Result<()> {
    let mut buf = [0u8; HEADER_LEN];
    r.read_exact(&mut buf)?;
    if &buf[..8] != MAGIC {
        return Err(io::Error::other("not a cargo-compact archive"));
    }
    if buf[8] != 1 {
        return Err(io::Error::other(format!("unsupported version {}", buf[8])));
    }
    Ok(())
}

pub fn encode_index(entries: &[Entry]) -> Vec<u8> {
    let mut w = Vec::new();
    for e in entries {
        let path = e.path.as_bytes();
        put_u16(&mut w, path.len() as u16);
        w.extend_from_slice(path);
        put_u32(&mut w, e.mode);
        put_i64(&mut w, e.mtime_sec);
        put_u32(&mut w, e.mtime_nsec);
        put_u64(&mut w, e.raw_len);
        put_u64(&mut w, e.hash);
        put_u64(&mut w, e.comp_off);
        put_u64(&mut w, e.comp_len);
    }
    w
}

struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> io::Result<&'a [u8]> {
        let end = self.pos + n;
        if end > self.data.len() {
            return Err(io::Error::other("truncated index"));
        }
        let s = &self.data[self.pos..end];
        self.pos = end;
        Ok(s)
    }
    fn u16(&mut self) -> io::Result<u16> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }
    fn u32(&mut self) -> io::Result<u32> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn u64(&mut self) -> io::Result<u64> {
        let b = self.take(8)?;
        Ok(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }
    fn i64(&mut self) -> io::Result<i64> {
        Ok(self.u64()? as i64)
    }
}

pub fn decode_index(data: &[u8]) -> io::Result<Vec<Entry>> {
    let mut c = Cursor { data, pos: 0 };
    let mut out = Vec::new();
    while c.pos < data.len() {
        let path_len = c.u16()? as usize;
        let path = String::from_utf8_lossy(c.take(path_len)?).into_owned();
        let mode = c.u32()?;
        let mtime_sec = c.i64()?;
        let mtime_nsec = c.u32()?;
        let raw_len = c.u64()?;
        let hash = c.u64()?;
        let comp_off = c.u64()?;
        let comp_len = c.u64()?;
        out.push(Entry {
            path,
            mode,
            mtime_sec,
            mtime_nsec,
            raw_len,
            hash,
            comp_off,
            comp_len,
        });
    }
    Ok(out)
}

/// Encode the footer: body length (index offset) then a magic marker.
pub fn footer(index_offset: u64) -> [u8; FOOTER_LEN] {
    let mut f = [0u8; FOOTER_LEN];
    f[..8].copy_from_slice(&index_offset.to_le_bytes());
    f[8..].copy_from_slice(FOOTER_MAGIC);
    f
}

pub fn parse_footer(f: &[u8; FOOTER_LEN]) -> io::Result<u64> {
    if &f[8..] != FOOTER_MAGIC {
        return Err(io::Error::other("bad archive footer"));
    }
    let mut off = [0u8; 8];
    off.copy_from_slice(&f[..8]);
    Ok(u64::from_le_bytes(off))
}
