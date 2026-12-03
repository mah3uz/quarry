use std::io::{self, BufRead};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use super::InputInfo;

/// A script ready to read: decompressed, unpacked from tar, BOM stripped.
pub struct Input {
    pub reader: Box<dyn BufRead + Send>,
    pub info: InputInfo,
    /// Bytes read from the underlying file or stdin so far (compressed bytes for a compressed
    /// file), for progress against `info.total_bytes`.
    pub consumed: Arc<AtomicU64>,
}

/// Opens `path`, detecting gzip / zstd / tar / tar.gz / tar.zst by magic bytes (not extension).
/// A pg_dump custom archive (`PGDMP`) is an error that names `pg_restore`.
pub fn open(path: &Path) -> io::Result<Input> {
    let _ = path;
    todo!("import input: open")
}

/// Reads a script from stdin, with the same detection as [`open`].
pub fn stdin() -> io::Result<Input> {
    todo!("import input: stdin")
}
