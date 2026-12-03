use std::time::{Duration, Instant};

/// What a long transfer (import, export, dump) is doing, shared by the REPL and TUI renderers.
#[derive(Clone, Debug)]
pub struct Progress {
    pub kind: TransferKind,
    /// File name or `stdin`, shown in the headline.
    pub source: String,
    /// Where it goes: `postgres@local/shop` for an import, the file for an export or dump.
    pub target: String,
    /// e.g. `gzip · PostgreSQL 18 dump · 84 MB`.
    pub detail: Option<String>,
    /// Bytes of the input consumed (import: compressed bytes read) or of the output written.
    pub bytes: u64,
    /// Known size, for a percentage and an ETA; `None` for stdin.
    pub total_bytes: Option<u64>,
    pub rows: u64,
    /// Estimated rows for an export or dump total; shown with `~`.
    pub rows_estimate: Option<u64>,
    pub statements: u64,
    pub errors: u64,
    /// Table or object being worked on.
    pub current: Option<String>,
    /// Line of the input where the current statement starts (import only).
    pub line: Option<u64>,
    pub started: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferKind {
    Import,
    Export,
    Dump,
}

/// How a finished transfer ended, for the summary line.
#[derive(Clone, Debug)]
pub struct Outcome {
    pub progress: Progress,
    pub elapsed: Duration,
    pub result: OutcomeKind,
}

#[derive(Clone, Debug)]
pub enum OutcomeKind {
    Done {
        /// e.g. `41 tables · 3 views`.
        objects: Option<String>,
        /// e.g. `1 transaction`, `committed every 1000 statements`.
        transactions: Option<String>,
    },
    Failed(Failure),
    Cancelled {
        /// What happened to the work: `Rolled back — nothing changed.` or what was kept.
        state: String,
        resume_hint: Option<String>,
    },
}

#[derive(Clone, Debug)]
pub struct Failure {
    /// `shop.sql.gz:18233`, or the output file for an export.
    pub location: Option<String>,
    pub statement_index: Option<u64>,
    /// Backend code: `23505`, `1062`.
    pub code: Option<String>,
    pub message: String,
    /// The failing statement, already truncated for display.
    pub statement: Option<String>,
    /// First line number of `statement`.
    pub statement_line: Option<u64>,
    /// `Rolled back — nothing changed.` / `Tables created before the error remain (MySQL can't roll back DDL).`
    pub state: String,
    /// `Re-run with --continue to skip failing statements.`
    pub hint: Option<String>,
}

impl Progress {
    pub fn new(kind: TransferKind, source: impl Into<String>, target: impl Into<String>) -> Progress {
        Progress {
            kind,
            source: source.into(),
            target: target.into(),
            detail: None,
            bytes: 0,
            total_bytes: None,
            rows: 0,
            rows_estimate: None,
            statements: 0,
            errors: 0,
            current: None,
            line: None,
            started: Instant::now(),
        }
    }
}
