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
        resume_hint: Option<Hint>,
    },
}

/// What to do next, as the executor knows it; each surface words it with its own flags and options.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hint {
    /// Run the file again, this time skipping the statements that fail.
    SkipFailing,
    /// Continue at this input line.
    ResumeFrom(u64),
    /// The script can't run in the transaction it asked for; let each statement commit on its own.
    OwnTransactions,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Surface {
    /// `quarry -f file` or a script on stdin.
    Cli,
    /// `\i` inside the REPL.
    Repl,
    Tui,
}

impl Hint {
    pub fn text(self, surface: Surface) -> String {
        match (self, surface) {
            (Hint::SkipFailing, Surface::Cli) => {
                "Fix it and run the file again, or use --continue-on-error to skip failing statements.".into()
            }
            (Hint::SkipFailing, Surface::Repl) => {
                "Fix it and run \\i again, or start quarry with --continue-on-error to skip failing statements.".into()
            }
            (Hint::SkipFailing, Surface::Tui) => "Fix it and import again, or set On error to skip and count.".into(),
            (Hint::ResumeFrom(n), Surface::Cli) => format!("Fix it and run again with --from-line {n} to continue."),
            (Hint::ResumeFrom(n), Surface::Repl) => format!("Fix it and run \\i --from-line {n} <file> to continue."),
            (Hint::ResumeFrom(n), Surface::Tui) => {
                format!("Statements before line {n} are committed; import again from a file that starts there.")
            }
            (Hint::OwnTransactions, Surface::Cli) => "Run it with --no-transaction: each statement then commits on its own.".into(),
            (Hint::OwnTransactions, Surface::Repl) => "Run \\i --no-transaction: each statement then commits on its own.".into(),
            (Hint::OwnTransactions, Surface::Tui) => "Set Transaction to none: each statement then commits on its own.".into(),
        }
    }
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
    pub hint: Option<Hint>,
    /// The database's own `detail` and `hint` for the error.
    pub db_detail: Option<String>,
    pub db_hint: Option<String>,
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
