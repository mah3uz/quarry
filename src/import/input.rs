use std::fs::File;
use std::io::{self, BufRead, BufReader, Cursor, Read};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::Arc;

use super::{Compression, DumpOrigin, InputInfo};

type Stream = Box<dyn Read + Send>;

const ORIGIN_PEEK: usize = 8192;
const TAR_BLOCK: usize = 512;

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
    open_with(path, true)
}

/// Like [`open`] for a file whose scan already passed: a tar ends with its `.sql` entry instead of
/// reading the rest of the archive for a second one.
pub fn open_scanned(path: &Path) -> io::Result<Input> {
    open_with(path, false)
}

fn open_with(path: &Path, whole_tar: bool) -> io::Result<Input> {
    let file = File::open(path).map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))?;
    let meta = file.metadata()?;
    let total = meta.is_file().then_some(meta.len());
    build(Box::new(file), Some(path), total, whole_tar)
}

/// Reads a script from stdin, with the same detection as [`open`].
pub fn stdin() -> io::Result<Input> {
    build(Box::new(io::stdin()), None, None, true)
}

struct Counting<R> {
    inner: R,
    count: Arc<AtomicU64>,
}

impl<R: Read> Read for Counting<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.count.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

fn build(raw: Stream, path: Option<&Path>, total_bytes: Option<u64>, whole_tar: bool) -> io::Result<Input> {
    let label = path.map_or_else(|| "<stdin>".to_string(), |p| p.display().to_string());
    let consumed = Arc::new(AtomicU64::new(0));
    let counted: Stream = Box::new(Counting { inner: raw, count: consumed.clone() });

    let (compression, stream) = decompress(counted)?;
    let (archive_entry, stream) = unpack(stream, &label, whole_tar)?;
    let (origin, reader) = text(stream, &label)?;

    Ok(Input {
        reader: Box::new(BufReader::new(reader)),
        info: InputInfo {
            path: path.map(Path::to_path_buf),
            total_bytes,
            compression,
            archive_entry,
            origin,
        },
        consumed,
    })
}

/// Reads up to `n` bytes (fewer only at end of input) and gives them back in front of the rest.
fn peek(mut r: Stream, n: usize) -> io::Result<(Vec<u8>, Stream)> {
    let mut head = Vec::with_capacity(n);
    (&mut r).take(n as u64).read_to_end(&mut head)?;
    let again: Stream = Box::new(Cursor::new(head.clone()).chain(r));
    Ok((head, again))
}

fn decompress(stream: Stream) -> io::Result<(Compression, Stream)> {
    let (head, stream) = peek(stream, 4)?;
    if head.starts_with(&[0x1F, 0x8B]) {
        Ok((Compression::Gzip, Box::new(flate2::read::MultiGzDecoder::new(stream))))
    } else if head.starts_with(&[0x28, 0xB5, 0x2F, 0xFD]) {
        Ok((Compression::Zstd, Box::new(zstd::stream::read::Decoder::new(stream)?)))
    } else {
        Ok((Compression::None, stream))
    }
}

fn unpack(stream: Stream, label: &str, whole_tar: bool) -> io::Result<(Option<String>, Stream)> {
    let (head, stream) = peek(stream, TAR_BLOCK)?;
    if head.len() < TAR_BLOCK || &head[257..262] != b"ustar" {
        return Ok((None, stream));
    }
    let (tx, rx) = sync_channel(8);
    let name = label.to_string();
    std::thread::Builder::new()
        .name("quarry-tar".into())
        .spawn(move || {
            if let Err(e) = read_archive(stream, &name, &tx, whole_tar) {
                let _ = tx.send(Msg::Err(e));
            }
        })?;
    match rx.recv() {
        Ok(Msg::Entry(name)) => Ok((Some(name), Box::new(ChannelReader { rx, buf: Vec::new(), pos: 0, done: false }))),
        Ok(Msg::Err(e)) => Err(e),
        _ => Err(io::Error::other(format!("{label}: archive reader stopped unexpectedly"))),
    }
}

enum Msg {
    Entry(String),
    Data(Vec<u8>),
    Err(io::Error),
}

struct ChannelReader {
    rx: Receiver<Msg>,
    buf: Vec<u8>,
    pos: usize,
    done: bool,
}

impl Read for ChannelReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.pos >= self.buf.len() {
            if self.done {
                return Ok(0);
            }
            match self.rx.recv() {
                Ok(Msg::Data(d)) => {
                    self.buf = d;
                    self.pos = 0;
                }
                Ok(Msg::Err(e)) => {
                    self.done = true;
                    return Err(e);
                }
                Ok(Msg::Entry(_)) | Err(_) => {
                    self.done = true;
                    return Ok(0);
                }
            }
        }
        let n = out.len().min(self.buf.len() - self.pos);
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

fn read_archive(stream: Stream, label: &str, tx: &SyncSender<Msg>, whole_tar: bool) -> io::Result<()> {
    let mut archive = tar::Archive::new(stream);
    let mut first: Option<String> = None;
    for entry in archive.entries()? {
        let mut entry = entry?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let name = entry.path()?.to_string_lossy().into_owned();
        if !name.to_ascii_lowercase().ends_with(".sql") {
            continue;
        }
        if let Some(first) = &first {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{label}: archive has more than one .sql file ({first} and {name}); extract the one to import"),
            ));
        }
        first = Some(name.clone());
        if tx.send(Msg::Entry(name)).is_err() {
            return Ok(());
        }
        let mut chunk = vec![0u8; 64 * 1024];
        loop {
            let n = entry.read(&mut chunk)?;
            if n == 0 {
                break;
            }
            if tx.send(Msg::Data(chunk[..n].to_vec())).is_err() {
                return Ok(());
            }
        }
        if !whole_tar {
            return Ok(());
        }
    }
    if first.is_none() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("{label}: archive has no .sql file")));
    }
    // Reach end of input so progress against the file size completes (tar stops at its end marker).
    io::copy(&mut archive.into_inner(), &mut io::sink())?;
    Ok(())
}

fn text(stream: Stream, label: &str) -> io::Result<(DumpOrigin, Stream)> {
    let (head, stream) = peek(stream, ORIGIN_PEEK)?;
    if head.starts_with(b"PGDMP") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{label} is a pg_dump custom-format archive; restore it with pg_restore"),
        ));
    }
    let wide = if head.starts_with(&[0xFF, 0xFE, 0x00, 0x00]) || head.starts_with(&[0x00, 0x00, 0xFE, 0xFF]) {
        Some("UTF-32")
    } else if head.starts_with(&[0xFF, 0xFE]) || head.starts_with(&[0xFE, 0xFF]) {
        Some("UTF-16")
    } else {
        None
    };
    if let Some(kind) = wide {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{label} is {kind}; convert it first, e.g. iconv -f {kind} -t UTF-8 {label} > converted.sql"),
        ));
    }
    let bom = if head.starts_with(&[0xEF, 0xBB, 0xBF]) { 3 } else { 0 };
    let origin = detect_origin(&String::from_utf8_lossy(&head[bom..]));
    let reader: Stream = if bom == 0 {
        stream
    } else {
        Box::new(Skipped { inner: stream, skip: bom })
    };
    Ok((origin, reader))
}

struct Skipped<R> {
    inner: R,
    skip: usize,
}

impl<R: Read> Read for Skipped<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.skip > 0 {
            let mut scratch = [0u8; 4096];
            let want = self.skip.min(scratch.len());
            let n = self.inner.read(&mut scratch[..want])?;
            if n == 0 {
                return Ok(0);
            }
            self.skip -= n;
        }
        self.inner.read(buf)
    }
}

fn detect_origin(text: &str) -> DumpOrigin {
    let mut lines = text.lines();
    let first = lines.next().unwrap_or("");
    if first.starts_with("-- quarry dump") {
        return DumpOrigin::Quarry;
    }
    if first.trim_end() == "PRAGMA foreign_keys=OFF;" && lines.next().is_some_and(|l| l.trim_end() == "BEGIN TRANSACTION;") {
        return DumpOrigin::SqliteDump;
    }
    let all = || text.lines();
    if all().any(|l| l.starts_with("-- PostgreSQL database dump")) {
        let version = all()
            .find_map(|l| l.strip_prefix("-- Dumped from database version"))
            .and_then(|rest| rest.split_whitespace().next())
            .map(str::to_string);
        return DumpOrigin::PgDump { version };
    }
    for line in all() {
        if line.starts_with("-- MySQL dump") {
            return DumpOrigin::MySqlDump;
        }
        if line.starts_with("-- MariaDB dump") {
            return DumpOrigin::MariaDbDump;
        }
    }
    DumpOrigin::Unknown
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::file::FileOut;
    use std::fs;
    use std::io::Write;
    use std::path::PathBuf;

    const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/dumps");

    fn fixture(name: &str) -> Vec<u8> {
        fs::read(format!("{FIXTURES}/{name}")).unwrap()
    }

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("quarry-input-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn read_all(input: &mut Input) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        input.reader.read_to_end(&mut out)?;
        Ok(out)
    }

    fn gz(data: &[u8]) -> Vec<u8> {
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        e.write_all(data).unwrap();
        e.finish().unwrap()
    }

    fn tar_of(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut b = tar::Builder::new(Vec::new());
        for (name, data) in entries {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o644);
            h.set_cksum();
            b.append_data(&mut h, name, *data).unwrap();
        }
        b.into_inner().unwrap()
    }

    fn open_bytes(d: &Path, name: &str, bytes: &[u8]) -> io::Result<Input> {
        let p = d.join(name);
        fs::write(&p, bytes).unwrap();
        open(&p)
    }

    #[test]
    fn round_trip_through_file_out_is_byte_identical() {
        let d = dir("roundtrip");
        let data = fixture("pg18_plain.sql");
        for (name, comp) in [("a.sql", Compression::None), ("a.sql.gz", Compression::Gzip), ("a.sql.zst", Compression::Zstd)] {
            let p = d.join(name);
            let mut f = FileOut::create(&p, false).unwrap();
            f.write_all(&data).unwrap();
            f.finish().unwrap();
            let mut input = open(&p).unwrap();
            assert_eq!(input.info.compression, comp);
            assert_eq!(input.info.total_bytes, Some(fs::metadata(&p).unwrap().len()));
            assert_eq!(read_all(&mut input).unwrap(), data, "{name}");
            assert_eq!(input.consumed.load(Ordering::Relaxed), fs::metadata(&p).unwrap().len(), "{name}");
        }
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn detects_by_magic_not_extension() {
        let d = dir("magic");
        let data = fixture("sqlite.sql");
        let mut input = open_bytes(&d, "plain.sql.gz", &gz(&data)).unwrap();
        assert_eq!(input.info.compression, Compression::Gzip);
        assert_eq!(read_all(&mut input).unwrap(), data);
        let mut input = open_bytes(&d, "gzipped.txt", &data).unwrap();
        assert_eq!(input.info.compression, Compression::None);
        assert_eq!(read_all(&mut input).unwrap(), data);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn concatenated_gzip_members_are_all_read() {
        let d = dir("multigz");
        let mut bytes = gz(b"SELECT 1;\n");
        bytes.extend(gz(b"SELECT 2;\n"));
        let mut input = open_bytes(&d, "m.sql.gz", &bytes).unwrap();
        assert_eq!(read_all(&mut input).unwrap(), b"SELECT 1;\nSELECT 2;\n");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn tar_variants_yield_the_sql_entry() {
        let d = dir("tar");
        let data = fixture("mysql84.sql");
        let tar = tar_of(&[("README", b"hello"), ("dump/schema.sql", &data)]);
        let variants = [
            ("a.tar", tar.clone(), Compression::None),
            ("a.tar.gz", gz(&tar), Compression::Gzip),
            ("a.tar.zst", zstd::encode_all(&tar[..], 3).unwrap(), Compression::Zstd),
        ];
        for (name, bytes, comp) in variants {
            let mut input = open_bytes(&d, name, &bytes).unwrap();
            assert_eq!(input.info.compression, comp, "{name}");
            assert_eq!(input.info.archive_entry.as_deref(), Some("dump/schema.sql"), "{name}");
            assert_eq!(input.info.origin, DumpOrigin::MySqlDump, "{name}");
            assert_eq!(read_all(&mut input).unwrap(), data, "{name}");
            assert_eq!(input.consumed.load(Ordering::Relaxed), bytes.len() as u64, "{name}");
        }
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn two_sql_entries_is_an_error_naming_both() {
        let d = dir("tar2");
        let big = "SELECT 1;\n".repeat(3000);
        for first in [&b"SELECT 1;\n"[..], big.as_bytes()] {
            let tar = tar_of(&[("one.sql", first), ("two.sql", b"SELECT 2;\n")]);
            let err = match open_bytes(&d, "a.tar", &tar) {
                Err(e) => e,
                Ok(mut input) => read_all(&mut input).unwrap_err(),
            }
            .to_string();
            assert!(err.contains("more than one .sql file"), "{err}");
            assert!(err.contains("one.sql") && err.contains("two.sql"), "{err}");
        }
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn scanned_tar_ends_at_the_sql_entry_without_reading_the_tail() {
        let d = dir("tarlazy");
        let tail = vec![b'x'; 2 << 20];
        let tar = tar_of(&[("one.sql", b"SELECT 1;\n"), ("two.sql", b"SELECT 2;\n"), ("big.bin", &tail)]);
        let p = d.join("a.tar");
        fs::write(&p, &tar).unwrap();
        let mut input = open_scanned(&p).unwrap();
        assert_eq!(read_all(&mut input).unwrap(), b"SELECT 1;\n");
        assert!(input.consumed.load(Ordering::Relaxed) < 1 << 20, "read the tail");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn tar_without_sql_is_an_error() {
        let d = dir("tar0");
        let tar = tar_of(&[("notes.txt", b"x")]);
        let err = open_bytes(&d, "a.tar", &tar).err().unwrap().to_string();
        assert!(err.contains("no .sql file"), "{err}");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn utf8_bom_is_stripped() {
        let d = dir("bom8");
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice(&fixture("sqlite.sql"));
        let mut input = open_bytes(&d, "b.sql", &bytes).unwrap();
        assert_eq!(input.info.origin, DumpOrigin::SqliteDump);
        assert_eq!(read_all(&mut input).unwrap(), fixture("sqlite.sql"));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn utf16_and_utf32_are_refused_with_iconv_hint() {
        let d = dir("wide");
        for (bytes, kind) in [
            (vec![0xFF, 0xFE, b'S', 0], "UTF-16"),
            (vec![0xFE, 0xFF, 0, b'S'], "UTF-16"),
            (vec![0xFF, 0xFE, 0, 0, b'S', 0, 0, 0], "UTF-32"),
            (vec![0, 0, 0xFE, 0xFF, 0, 0, 0, b'S'], "UTF-32"),
        ] {
            let err = open_bytes(&d, "w.sql", &bytes).err().unwrap().to_string();
            assert!(err.contains(kind) && err.contains("iconv"), "{err}");
        }
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn pg_custom_archive_points_to_pg_restore() {
        let err = open(Path::new(&format!("{FIXTURES}/pg18_custom.dump"))).err().unwrap().to_string();
        assert!(err.contains("pg_restore") && err.contains("pg18_custom.dump"), "{err}");
    }

    #[test]
    fn origin_is_detected_for_each_fixture() {
        let cases = [
            ("pg18_plain.sql", DumpOrigin::PgDump { version: Some("18.6".into()) }),
            ("pg18_inserts.sql", DumpOrigin::PgDump { version: Some("18.6".into()) }),
            ("mysql84.sql", DumpOrigin::MySqlDump),
            ("sqlite.sql", DumpOrigin::SqliteDump),
        ];
        for (name, origin) in cases {
            let input = open(Path::new(&format!("{FIXTURES}/{name}"))).unwrap();
            assert_eq!(input.info.origin, origin, "{name}");
        }
    }

    #[test]
    fn origin_for_quarry_mariadb_and_unknown() {
        let d = dir("origin");
        let q = open_bytes(&d, "q.sql", b"-- quarry dump 0.3.0\nSELECT 1;\n").unwrap();
        assert_eq!(q.info.origin, DumpOrigin::Quarry);
        let m = open_bytes(&d, "m.sql", b"/*M!999999\\- enable the sandbox mode */\n-- MariaDB dump 10.19  Distrib 10.11\n").unwrap();
        assert_eq!(m.info.origin, DumpOrigin::MariaDbDump);
        let u = open_bytes(&d, "u.sql", b"SELECT 1;\n").unwrap();
        assert_eq!(u.info.origin, DumpOrigin::Unknown);
        let _ = fs::remove_dir_all(&d);
    }
}
