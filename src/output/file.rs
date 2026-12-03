use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

use flate2::write::GzEncoder;
use zstd::stream::write::Encoder as ZstdEncoder;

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

/// A file being written by an export or dump. Bytes go to a new temporary file beside `path`,
/// compressed when the name ends in `.gz` or `.zst`; [`FileOut::finish`] completes the stream and
/// renames it into place, so a cancelled or failed write never leaves a partial file at `path`.
/// Dropping without `finish` removes the temporary file. An existing target that is not a regular
/// file (a FIFO, a device such as `/dev/stdout`) is written directly instead.
pub struct FileOut {
    path: PathBuf,
    tmp: Option<PathBuf>,
    encoder: Option<Encoder>,
    compression: Compression,
    written: u64,
}

impl FileOut {
    /// Fails if `path` exists and `overwrite` is false, or is a directory (which the direct open refuses).
    pub fn create(path: &Path, overwrite: bool) -> io::Result<FileOut> {
        // Renaming over a symlink would replace the link itself, so write where it points.
        let resolved = match fs::symlink_metadata(path) {
            Ok(m) if m.file_type().is_symlink() && fs::metadata(path).is_ok_and(|t| t.is_file()) => Some(fs::canonicalize(path)?),
            _ => None,
        };
        let path = resolved.as_deref().unwrap_or(path);
        let existing = match fs::metadata(path) {
            Ok(m) => Some(m),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        if !overwrite && existing.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} already exists (use --overwrite to replace it)", path.display()),
            ));
        }
        let (tmp, file) = match existing {
            Some(m) if !m.is_file() => (None, OpenOptions::new().write(true).open(path)?),
            _ => {
                let (tmp, file) = create_temp(path)?;
                (Some(tmp), file)
            }
        };
        let compression = compression_for(path);
        let mut out = FileOut { path: path.to_path_buf(), tmp, encoder: None, compression, written: 0 };
        let writer = BufWriter::new(file);
        out.encoder = Some(match compression {
            Compression::None => Encoder::Plain(writer),
            Compression::Gzip => Encoder::Gzip(GzEncoder::new(writer, flate2::Compression::default())),
            Compression::Zstd => Encoder::Zstd(ZstdEncoder::new(writer, 3)?),
        });
        Ok(out)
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
        if let Some(tmp) = &self.tmp {
            file.sync_all()?;
            drop(file);
            fs::rename(tmp, &self.path)?;
            self.tmp = None;
            // The file is already in place, so failing here would misreport it as not written.
            #[cfg(unix)]
            let _ = sync_dir(&self.path);
        }
        Ok(std::mem::take(&mut self.path))
    }
}

/// A temporary file beside `path` under a name no one can guess or claim first: `create_new` is
/// O_EXCL, which also refuses a symlink planted at that name.
fn create_temp(path: &Path) -> io::Result<(PathBuf, File)> {
    use std::hash::{BuildHasher, Hasher};
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "not a file name"))?;
    for _ in 0..16 {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u32(std::process::id());
        h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos()));
        let mut tmp_name = std::ffi::OsString::from(".");
        tmp_name.push(name);
        tmp_name.push(format!(".{:016x}.quarry-partial", h.finish()));
        let tmp = path.with_file_name(tmp_name);
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&tmp) {
            Ok(file) => return Ok((tmp, file)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("could not create a temporary file beside {}", path.display())))
}

/// Makes the rename durable: the new directory entry survives a power loss.
#[cfg(unix)]
fn sync_dir(path: &Path) -> io::Result<()> {
    let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    File::open(dir)?.sync_all()
}

impl Drop for FileOut {
    fn drop(&mut self) {
        if let Some(tmp) = self.tmp.take() {
            self.encoder = None;
            let _ = fs::remove_file(tmp);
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

    fn names(d: &Path) -> Vec<String> {
        fs::read_dir(d).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect()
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
        let names = names(&d);
        assert!(names.len() == 1 && names[0].starts_with(".out.sql.gz.") && names[0].ends_with(".quarry-partial"), "{names:?}");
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

    #[test]
    fn two_writers_to_one_path_each_finish_their_own_whole_file() {
        let d = dir("race");
        let target = d.join("out.sql");
        let mut a = FileOut::create(&target, true).unwrap();
        a.write_all(&vec![b'a'; 10_000]).unwrap();
        let mut b = FileOut::create(&target, true).unwrap();
        b.write_all(b"b").unwrap();
        a.finish().unwrap();
        assert_eq!(fs::read(&target).unwrap(), vec![b'a'; 10_000], "the first writer's file is not mixed with the second's");
        b.finish().unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"b");
        assert_eq!(names(&d), ["out.sql"]);
        let _ = fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_planted_at_the_old_temp_name_is_not_followed() {
        use std::os::unix::fs::PermissionsExt;
        let d = dir("plant");
        let victim = d.join("victim");
        fs::write(&victim, "precious").unwrap();
        std::os::unix::fs::symlink(&victim, d.join(".out.sql.quarry-partial")).unwrap();
        let mut f = FileOut::create(&d.join("out.sql"), true).unwrap();
        f.write_all(b"dump").unwrap();
        let tmp = f.tmp.clone().unwrap();
        assert_eq!(fs::symlink_metadata(&tmp).unwrap().permissions().mode() & 0o777, 0o600);
        f.finish().unwrap();
        assert_eq!(fs::read_to_string(&victim).unwrap(), "precious");
        assert_eq!(fs::read_to_string(d.join("out.sql")).unwrap(), "dump");
        let _ = fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_target_keeps_its_link_and_the_file_it_points_to_gets_the_bytes() {
        let d = dir("symlink");
        let real = d.join("real.sql");
        fs::write(&real, "old").unwrap();
        let link = d.join("link.sql");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let mut f = FileOut::create(&link, true).unwrap();
        f.write_all(b"new").unwrap();
        f.finish().unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink(), "the link was replaced by a plain file");
        assert_eq!(fs::read_to_string(&real).unwrap(), "new");
        let _ = fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn a_fifo_target_is_written_through_and_stays_a_fifo() {
        use std::io::Read;
        use std::os::unix::fs::FileTypeExt;
        let d = dir("fifo");
        let fifo = d.join("pipe.sql.gz");
        assert!(std::process::Command::new("mkfifo").arg(&fifo).status().unwrap().success());
        let reader = {
            let fifo = fifo.clone();
            std::thread::spawn(move || {
                let mut text = String::new();
                flate2::read::GzDecoder::new(File::open(fifo).unwrap()).read_to_string(&mut text).unwrap();
                text
            })
        };
        let mut f = FileOut::create(&fifo, true).unwrap();
        f.write_all(b"select 1;\n").unwrap();
        f.finish().unwrap();
        assert!(fs::metadata(&fifo).unwrap().file_type().is_fifo(), "the FIFO was replaced");
        assert_eq!(reader.join().unwrap(), "select 1;\n", "compression still follows the name");
        assert_eq!(names(&d), ["pipe.sql.gz"]);
        let _ = fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn a_device_target_is_written_directly() {
        use std::os::unix::fs::FileTypeExt;
        let mut f = FileOut::create(Path::new("/dev/null"), true).unwrap();
        f.write_all(b"x").unwrap();
        f.finish().unwrap();
        assert!(fs::metadata("/dev/null").unwrap().file_type().is_char_device());
    }

    #[test]
    fn a_directory_or_missing_parent_fails_before_anything_is_written() {
        let d = dir("isdir");
        let err = FileOut::create(&d, true).err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::IsADirectory);
        let err = FileOut::create(&d.join("no/such/out.sql"), true).err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert!(names(&d).is_empty());
        let _ = fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn a_bare_file_name_syncs_the_current_directory() {
        sync_dir(Path::new("out.sql")).unwrap();
    }
}
