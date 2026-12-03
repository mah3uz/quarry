pub mod input;
pub mod reader;
pub mod run;

/// Compression of an input or output stream. Detected from magic bytes on input, chosen from the
/// file extension on output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Compression {
    None,
    Gzip,
    Zstd,
}

/// Which tool wrote a script, from its first lines.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DumpOrigin {
    Unknown,
    /// `-- PostgreSQL database dump`; the server version from `-- Dumped from database version 18.1`.
    PgDump { version: Option<String> },
    MySqlDump,
    MariaDbDump,
    /// sqlite3 `.dump`: `PRAGMA foreign_keys=OFF;` then `BEGIN TRANSACTION;`.
    SqliteDump,
    /// A dump written by quarry's own `\dump`.
    Quarry,
}

/// What was found about an input before any statement ran.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InputInfo {
    /// `None` for stdin.
    pub path: Option<std::path::PathBuf>,
    /// Size of the file on disk (compressed size for a compressed file).
    pub total_bytes: Option<u64>,
    pub compression: Compression,
    /// The `.sql` entry read from a tar archive.
    pub archive_entry: Option<String>,
    pub origin: DumpOrigin,
}

/// When an import commits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxMode {
    /// One transaction on Postgres and SQLite unless the script manages its own or contains a
    /// statement that can't run in one; MySQL commits at each DDL statement and at the end.
    Auto,
    /// Everything in one transaction; refuse to start when the script can't run in one.
    Single,
    /// Commit every N statements.
    Every(u64),
    /// Each statement commits on its own.
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnError {
    Stop,
    /// Skip failing statements (a savepoint per statement inside a transaction on Postgres) and
    /// count them.
    Continue,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportOptions {
    pub tx: TxMode,
    pub on_error: OnError,
    /// Split and classify without executing.
    pub dry_run: bool,
    /// Resume: skip statements before this 1-based input line.
    pub from_line: Option<u64>,
    /// Fail every statement that writes, as the session's read-only mode does.
    pub read_only: bool,
}

impl Default for ImportOptions {
    fn default() -> Self {
        ImportOptions { tx: TxMode::Auto, on_error: OnError::Stop, dry_run: false, from_line: None, read_only: false }
    }
}
