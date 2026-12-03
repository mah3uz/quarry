use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

use flate2::write::GzEncoder;
use zstd::stream::write::Encoder as ZstdEncoder;

use super::sink::open_private;
use crate::import::Compression;

enum Encoder {
    Plain(BufWriter<File>),
    Gzip(GzEncoder<BufWriter<File>>),
    Zstd(ZstdEncoder<'static, BufWriter<File>>),
}

impl Write for Encoder {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Encoder::Plain(w) => w.write(buf),
            Encoder::Gzip(w) => w.write(buf),
            Encoder::Zstd(w) => w.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Encoder::Plain(w) => w.flush(),
            Encoder::Gzip(w) => w.flush(),
            Encoder::Zstd(w) => w.flush(),
        }
    }
}

/// A file being written by an export or dump. Bytes go to a temporary file beside `path`,
/// compressed when the name ends in `.gz` or `.zst`; [`FileOut::finish`] completes the stream and
/// renames it into place, so a cancelled or failed write never leaves a partial file at `path`.
/// Dropping without `finish` removes the temporary file.
pub struct FileOut {
    path: PathBuf,
    tmp: PathBuf,
    encoder: Option<Encoder>,
    compression: Compression,
    written: u64,
}

impl FileOut {
    /// Creates the temporary file with private permissions (as `write_private` does).
    /// Fails if `path` exists and `overwrite` is false.
    pub fn create(path: &Path, overwrite: bool) -> io::Result<FileOut> {
        if !overwrite && path.exists() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} already exists (use --overwrite to replace it)", path.display()),
            ));
        }
        let name = path
            .file_name()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "not a file name"))?;
        let mut tmp_name = std::ffi::OsString::from(".");
        tmp_name.push(name);
        tmp_name.push(".quarry-partial");
        let tmp = path.with_file_name(tmp_name);
        let writer = BufWriter::new(open_private(&tmp, true)?);
        let compression = compression_for(path);
        let encoder = match compression {
            Compression::None => Encoder::Plain(writer),
            Compression::Gzip => Encoder::Gzip(GzEncoder::new(writer, flate2::Compression::default())),
            Compression::Zstd => match ZstdEncoder::new(writer, 3) {
                Ok(e) => Encoder::Zstd(e),
                Err(e) => {
                    let _ = fs::remove_file(&tmp);
                    return Err(e);
                }
            },
        };
        Ok(FileOut {
            path: path.to_path_buf(),
            tmp,
            encoder: Some(encoder),
            compression,
            written: 0,
        })
    }

    pub fn compression(&self) -> Compression {
        self.compression
    }

    /// Bytes handed to the writer so far (before compression).
    pub fn written(&self) -> u64 {
        self.written
    }

    pub fn finish(mut self) -> io::Result<PathBuf> {
        let encoder = self.encoder.take().expect("encoder present until finish");
        let buffered = match encoder {
            Encoder::Plain(w) => w,
            Encoder::Gzip(e) => e.finish()?,
            Encoder::Zstd(e) => e.finish()?,
        };
        let file = buffered.into_inner().map_err(|e| e.into_error())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&self.tmp, &self.path)?;
        self.tmp = PathBuf::new();
        Ok(std::mem::take(&mut self.path))
    }
}

impl Drop for FileOut {
    fn drop(&mut self) {
        if !self.tmp.as_os_str().is_empty() {
            self.encoder = None;
            let _ = fs::remove_file(&self.tmp);
        }
    }
}

impl Write for FileOut {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let encoder = self.encoder.as_mut().expect("encoder present until finish");
        let n = encoder.write(buf)?;
        self.written += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.encoder.as_mut().expect("encoder present until finish").flush()
    }
}

/// Compression implied by a file name: `.gz` → gzip, `.zst` → zstd, otherwise none.
pub fn compression_for(path: &Path) -> Compression {
    match path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).as_deref() {
        Some("gz") => Compression::Gzip,
        Some("zst") => Compression::Zstd,
        _ => Compression::None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("quarry-fileout-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn compression_follows_extension_case_insensitively() {
        assert_eq!(compression_for(Path::new("a.sql")), Compression::None);
        assert_eq!(compression_for(Path::new("a.sql.gz")), Compression::Gzip);
        assert_eq!(compression_for(Path::new("a.SQL.GZ")), Compression::Gzip);
        assert_eq!(compression_for(Path::new("a.sql.zst")), Compression::Zstd);
        assert_eq!(compression_for(Path::new("a.ZST")), Compression::Zstd);
    }

    #[test]
    fn dropping_without_finish_leaves_nothing() {
        let d = dir("drop");
        let target = d.join("out.sql.gz");
        let mut f = FileOut::create(&target, false).unwrap();
        f.write_all(b"partial").unwrap();
        assert!(d.join(".out.sql.gz.quarry-partial").exists());
        drop(f);
        assert_eq!(fs::read_dir(&d).unwrap().count(), 0);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn existing_file_needs_overwrite_and_is_untouched_until_finish() {
        let d = dir("exists");
        let target = d.join("out.sql");
        fs::write(&target, "old").unwrap();
        let err = FileOut::create(&target, false).err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        let mut f = FileOut::create(&target, true).unwrap();
        f.write_all(b"new").unwrap();
        f.flush().unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "old");
        assert_eq!(f.written(), 3);
        assert_eq!(f.finish().unwrap(), target);
        assert_eq!(fs::read_to_string(&target).unwrap(), "new");
        assert_eq!(fs::read_dir(&d).unwrap().count(), 1);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn written_counts_bytes_before_compression() {
        let d = dir("written");
        let target = d.join("out.sql.zst");
        let mut f = FileOut::create(&target, false).unwrap();
        f.write_all(&vec![b'a'; 100_000]).unwrap();
        assert_eq!(f.written(), 100_000);
        assert_eq!(f.compression(), Compression::Zstd);
        f.finish().unwrap();
        assert!(fs::metadata(&target).unwrap().len() < 1000);
        let _ = fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn finished_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let d = dir("perm");
        let target = d.join("out.sql");
        let mut f = FileOut::create(&target, false).unwrap();
        f.write_all(b"x").unwrap();
        f.finish().unwrap();
        assert_eq!(fs::metadata(&target).unwrap().permissions().mode() & 0o077, 0);
        let _ = fs::remove_dir_all(&d);
    }
}
