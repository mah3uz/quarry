use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::import::Compression;

/// A file being written by an export or dump. Bytes go to a temporary file beside `path`,
/// compressed when the name ends in `.gz` or `.zst`; [`FileOut::finish`] completes the stream and
/// renames it into place, so a cancelled or failed write never leaves a partial file at `path`.
/// Dropping without `finish` removes the temporary file.
pub struct FileOut {
    path: PathBuf,
}

impl FileOut {
    /// Creates the temporary file with private permissions (as `write_private` does).
    /// Fails if `path` exists and `overwrite` is false.
    pub fn create(path: &Path, overwrite: bool) -> io::Result<FileOut> {
        let _ = (path, overwrite);
        todo!("file out: create")
    }

    pub fn compression(&self) -> Compression {
        todo!("file out: compression")
    }

    /// Bytes handed to the writer so far (before compression).
    pub fn written(&self) -> u64 {
        todo!("file out: written")
    }

    pub fn finish(self) -> io::Result<PathBuf> {
        let _ = self.path;
        todo!("file out: finish")
    }
}

impl Write for FileOut {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let _ = buf;
        todo!("file out: write")
    }

    fn flush(&mut self) -> io::Result<()> {
        todo!("file out: flush")
    }
}

/// Compression implied by a file name: `.gz` → gzip, `.zst` → zstd, otherwise none.
pub fn compression_for(path: &Path) -> Compression {
    let _ = path;
    todo!("file out: compression_for")
}
