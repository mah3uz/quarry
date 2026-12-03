use std::borrow::Cow;
use std::io::{self, BufRead};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use tokio::sync::mpsc;

use super::input::Input;
use super::reader::{Item, ScriptReader};
use super::{Compression, DumpOrigin, ImportOptions, InputInfo, OnError, TxMode};
use crate::db::{Backend, Connection, DbError, DbResult, ErrorKind, ExecEvent, Notice, quote_literal};
use crate::progress::{Failure, Hint, Outcome, OutcomeKind, Progress, TransferKind};
use crate::special::{self, Special};
use crate::sql::classify::{self, TxEffect};
use crate::sql::lexer::{Token, TokenKind, tokenize, unquote_ident};

const SLICE: Duration = Duration::from_millis(50);
const SLICE_STATEMENTS: u32 = 500;
/// Statements sent without waiting for each one's reply: at most this many, and this many bytes.
const WINDOW: usize = 500;
const WINDOW_BYTES: usize = 1 << 20;
/// Statements are classified from this many leading bytes; a dump's INSERT can be megabytes.
const HEAD: usize = 1024;
const EXCERPT: usize = 300;
const KEEP: usize = 5;
/// Notices kept per statement; a loop with RAISE NOTICE can send thousands.
const NOTICE_CAP: usize = 100;
const SAVEPOINT: &str = "quarry_import";
const READ_ONLY: &str = "Read-only mode: statement refused (use \\readonly off to allow writes)";
const DESTRUCTIVE: &[&str] = &["drop", "truncate", "shutdown", "unconditional_update", "unconditional_delete"];
const OBJECTS: &[(&str, &str, &str)] = &[
    ("TABLE", "table", "tables"),
    ("VIEW", "view", "views"),
    ("FUNCTION", "function", "functions"),
    ("PROCEDURE", "procedure", "procedures"),
    ("TRIGGER", "trigger", "triggers"),
    ("INDEX", "index", "indexes"),
    ("SEQUENCE", "sequence", "sequences"),
];

/// A statement or client command the prescan points at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub line: u64,
    /// `COMMIT`, `VACUUM`, `\c shop`, or the destructive rule's reason.
    pub what: String,
}

/// What a script holds, from one pass of the reader with nothing executed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Prescan {
    pub statements: u64,
    /// Statements by main verb (`INSERT`, `CREATE`, `OTHER`), most frequent first.
    pub kinds: Vec<(String, u64)>,
    /// Statements the default destructive-warning rules flag.
    pub destructive: Vec<Found>,
    /// First BEGIN / START TRANSACTION / COMMIT / ROLLBACK.
    pub transaction_control: Option<Found>,
    /// First statement or client command that can't run inside a transaction block.
    pub non_transactional: Option<Found>,
    /// First CREATE / ALTER / DROP / RENAME / TRUNCATE.
    pub ddl: Option<Found>,
    pub copy_blocks: u64,
    /// Client commands, without pg_dump's `\restrict` / `\unrestrict`.
    pub meta: Vec<Found>,
}

/// Splits and classifies the script `open` returns, executing nothing. Stdin can't be read twice,
/// so it has no prescan.
pub fn prescan(open: impl Fn() -> io::Result<Input>, backend: Backend, delimiter: &str) -> io::Result<Prescan> {
    let input = open()?;
    let rules: Vec<String> = DESTRUCTIVE.iter().map(|r| r.to_string()).collect();
    let mut scan = Prescan::default();
    for item in ScriptReader::new(input.reader, backend, delimiter) {
        match item? {
            Item::Sql { text, line, .. } => {
                let shape = Shape::of(&text, backend);
                scan.statements += 1;
                bump(&mut scan.kinds, shape.verb.as_deref());
                let full = matches!(shape.verb.as_deref(), Some("UPDATE" | "DELETE")) || shape.first.as_deref() == Some("WITH");
                let judged = if full { Cow::Borrowed(text.as_str()) } else { Cow::Owned(shape.head) };
                if let Some(d) = classify::destructive(&judged, backend, &rules) {
                    scan.destructive.push(Found { line, what: d.reason });
                }
                let first = shape.first.unwrap_or_default();
                if shape.tx != TxEffect::None && scan.transaction_control.is_none() {
                    scan.transaction_control = Some(Found { line, what: first.clone() });
                }
                if shape.ddl && scan.ddl.is_none() {
                    scan.ddl = Some(Found { line, what: first });
                }
                if let Some(what) = shape.non_tx
                    && scan.non_transactional.is_none()
                {
                    scan.non_transactional = Some(Found { line, what });
                }
            }
            Item::Meta { text, line } => {
                if ignored_meta(&text, backend) {
                    continue;
                }
                if scan.non_transactional.is_none() && changes_connection(&text, backend) {
                    scan.non_transactional = Some(Found { line, what: text.clone() });
                }
                scan.meta.push(Found { line, what: text });
            }
            Item::CopyData(_) => {}
            Item::CopyEnd { .. } => scan.copy_blocks += 1,
        }
    }
    scan.kinds.sort_by_key(|k| std::cmp::Reverse(k.1));
    Ok(scan)
}

/// What one call of [`Importer::step`] ended with.
#[derive(Debug)]
pub enum Step {
    Running,
    /// A client command: the caller runs it, then calls `step` again.
    Meta { text: String, line: u64 },
    Finished(Box<Outcome>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Plan {
    Each,
    /// Commit every `n` statements and at the end (`u64::MAX`: once). MySQL turns autocommit off
    /// instead of BEGIN, since its DDL commits anyway.
    Wrap(u64),
}

/// Takes the result events of statements that return rows; see [`Importer::show_results`].
pub type Results = Box<dyn FnMut(ExecEvent) + Send>;

/// One executed statement, as [`Importer::on_statement`] sees it.
pub struct StatementDone<'a> {
    pub sql: &'a str,
    pub line: u64,
    /// For a statement sent in a batch, the batch's time divided evenly.
    pub elapsed: Duration,
    /// The server's command tag; `None` for a statement sent in a batch.
    pub status: Option<&'a str>,
    pub rows: u64,
    pub error: Option<&'a DbError>,
    /// What the server said while running it. For a batch, the notices that can't be told apart
    /// by statement go with the last one; MySQL warnings are read only for the last statement.
    pub notices: &'a [Notice],
}

/// Called after every statement the server ran, in order.
pub type Observer = Box<dyn FnMut(&StatementDone<'_>) + Send>;

/// Runs a script on a connection in slices, so the caller can draw progress and take Ctrl-C.
pub struct Importer {
    reader: ScriptReader<Box<dyn BufRead + Send>>,
    consumed: Arc<AtomicU64>,
    backend: Backend,
    opts: ImportOptions,
    plan: Plan,
    /// Why statements commit on their own under `TxMode::Auto`.
    reason: Option<String>,
    refusal: Option<(String, u64)>,
    progress: Progress,
    started: bool,
    finished: Option<Outcome>,
    /// The connection was already in a transaction: it stays the user's to end.
    user_tx: bool,
    /// We sent BEGIN and haven't ended it.
    ours: bool,
    /// MySQL autocommit value to restore; `Some` while we have it off.
    autocommit: Option<String>,
    batch: u64,
    /// Statements that succeeded and are committed / are waiting in an open transaction.
    kept: u64,
    pending: u64,
    /// Line of the first statement whose work isn't committed yet.
    uncommitted: Option<u64>,
    /// A statement was sent and its result not yet seen (the step future may have been dropped).
    inflight: Option<u64>,
    index: u64,
    ddl_done: u64,
    objects: [u64; OBJECTS.len()],
    kinds: Vec<(String, u64)>,
    warnings: u64,
    failures: Vec<Failure>,
    results: Option<Results>,
    observer: Option<Observer>,
    /// Statements to send together; see [`Importer::batchable`].
    window: Vec<Queued>,
    window_bytes: usize,
    /// MySQL: below max_allowed_packet.
    window_cap: usize,
    /// Session setup run again from before `--from-line`.
    replayed: Vec<String>,
    /// The client command last handed to the caller, and its line.
    command: Option<(String, u64)>,
    /// A client command ended the transaction that held statements of this import.
    ended: Option<String>,
    /// MySQL's ROLLBACK couldn't undo changes to non-transactional tables.
    nontx_left: bool,
}

struct Queued {
    text: String,
    raw: Option<Vec<u8>>,
    line: u64,
    index: u64,
    shape: Shape,
}

impl Importer {
    /// `target` labels the connection, e.g. `postgres@local/shop`.
    pub fn new(input: Input, prescan: Option<Prescan>, backend: Backend, delimiter: &str, target: String, opts: ImportOptions) -> Importer {
        let source = match &input.info.path {
            Some(p) => p.file_name().map_or_else(|| p.display().to_string(), |n| n.to_string_lossy().into_owned()),
            None => "stdin".to_string(),
        };
        let mut progress = Progress::new(TransferKind::Import, source, target);
        progress.total_bytes = input.info.total_bytes;
        let (plan, reason, refusal) = plan(backend, opts.tx, prescan.as_ref());
        progress.detail = detail(&input.info, reason.as_deref());
        Importer {
            reader: ScriptReader::new(input.reader, backend, delimiter),
            consumed: input.consumed,
            backend,
            opts,
            plan,
            reason,
            refusal,
            progress,
            started: false,
            finished: None,
            user_tx: false,
            ours: false,
            autocommit: None,
            batch: 0,
            kept: 0,
            pending: 0,
            uncommitted: None,
            inflight: None,
            index: 0,
            ddl_done: 0,
            objects: [0; OBJECTS.len()],
            kinds: Vec::new(),
            warnings: 0,
            failures: Vec::new(),
            results: None,
            observer: None,
            window: Vec::new(),
            window_bytes: 0,
            window_cap: WINDOW_BYTES,
            replayed: Vec::new(),
            command: None,
            ended: None,
            nontx_left: false,
        }
    }

    pub fn progress(&self) -> Progress {
        let mut p = self.progress.clone();
        p.bytes = self.consumed.load(Ordering::Relaxed);
        p
    }

    /// Statements skipped under `OnError::Continue` (the first few).
    pub fn failures(&self) -> &[Failure] {
        &self.failures
    }

    /// Hands the events of statements that return rows (a script's SELECTs) to `sink`, from their
    /// columns on, instead of dropping them.
    pub fn show_results(&mut self, sink: Results) {
        self.results = Some(sink);
    }

    /// For `\set ON_ERROR_STOP` in the script, from the next statement on.
    pub fn set_on_error(&mut self, on_error: OnError) {
        self.opts.on_error = on_error;
    }

    pub fn on_statement(&mut self, observer: Observer) {
        self.observer = Some(observer);
    }

    fn observe(&mut self, done: StatementDone<'_>) {
        if let Some(f) = self.observer.as_mut() {
            f(&done);
        }
    }

    /// Runs statements for about 50 ms. A COPY block always runs to its end within one step.
    pub async fn step(&mut self, conn: &mut Connection) -> Step {
        if let Some(o) = &self.finished {
            return Step::Finished(Box::new(o.clone()));
        }
        if let Some(o) = self.after_command(conn).await {
            return self.finish(o);
        }
        if !self.started {
            self.started = true;
            if let Some(o) = self.start(conn).await {
                return self.finish(o);
            }
        }
        let began = Instant::now();
        let mut n = 0;
        loop {
            if n >= SLICE_STATEMENTS || began.elapsed() >= SLICE {
                if let Some(o) = self.flush(conn).await {
                    return self.finish(o);
                }
                return Step::Running;
            }
            let item = match self.reader.next() {
                None => {
                    if let Some(o) = self.flush(conn).await {
                        return self.finish(o);
                    }
                    let o = self.end(conn).await;
                    return self.finish(o);
                }
                Some(Err(e)) => {
                    let line = self.reader.line();
                    if let Some(o) = self.flush(conn).await {
                        return self.finish(o);
                    }
                    let o = self.input_failed(conn, e, line).await;
                    return self.finish(o);
                }
                Some(Ok(item)) => item,
            };
            match item {
                Item::Sql { text, raw, line, .. } => {
                    n += 1;
                    if let Some(o) = self.statement(conn, text, raw, line).await {
                        return self.finish(o);
                    }
                }
                Item::Meta { text, line } => {
                    let connects = changes_connection(&text, self.backend);
                    let before = self.opts.from_line.is_some_and(|f| line < f);
                    if (before && !connects) || self.opts.dry_run || ignored_meta(&text, self.backend) {
                        continue;
                    }
                    if before {
                        self.replayed.push(text.clone());
                    }
                    if let Some(o) = self.flush(conn).await {
                        return self.finish(o);
                    }
                    // Under -1 a script may run inside the transaction; whether it ended it is checked after.
                    let leaves = connects || (runs_script(&text, self.backend) && self.opts.tx != TxMode::Single);
                    if (self.ours || self.autocommit.is_some())
                        && leaves
                        && let Some(o) = self.leave_transaction(conn, &text, line).await
                    {
                        return self.finish(o);
                    }
                    self.command = Some((text.clone(), line));
                    return Step::Meta { text, line };
                }
                // The data of a COPY that was skipped or refused.
                Item::CopyData(_) | Item::CopyEnd { .. } => {}
            }
        }
    }

    /// Ends the import after Ctrl-C; the caller has already cancelled the running statement.
    pub async fn abort(&mut self, conn: &mut Connection) -> Outcome {
        if let Some(o) = &self.finished {
            return o.clone();
        }
        let o = match self.after_command(conn).await {
            Some(o) => o,
            None => self.cancelled(conn, None).await,
        };
        self.finished = Some(o.clone());
        o
    }

    /// Ends the import where it is (`\q` in the script), committing what ran as at the end of the input.
    pub async fn end_here(&mut self, conn: &mut Connection) -> Outcome {
        if let Some(o) = &self.finished {
            return o.clone();
        }
        let o = match self.after_command(conn).await {
            Some(o) => o,
            None => self.end(conn).await,
        };
        self.finished = Some(o.clone());
        o
    }

    /// Before a client command replaces the connection, which would drop what our transaction holds.
    async fn leave_transaction(&mut self, conn: &mut Connection, text: &str, line: u64) -> Option<Outcome> {
        if self.opts.tx == TxMode::Single {
            let e = DbError::query(format!("{text} can't run inside the import's transaction"));
            return Some(self.stop(conn, line, text, e).await);
        }
        if let Err(e) = self.commit(conn).await {
            return Some(self.stop(conn, line, "COMMIT", e).await);
        }
        if let Some(saved) = self.autocommit.take() {
            let _ = control(conn, &format!("SET autocommit = {saved}")).await;
        }
        self.plan = Plan::Each;
        let why = if changes_connection(text, self.backend) { "changed the connection" } else { "runs another script" };
        self.reason = Some(format!("{text} {why}"));
        None
    }

    /// A script the command ran, or a new connection, may have ended the transaction holding our statements.
    async fn after_command(&mut self, conn: &mut Connection) -> Option<Outcome> {
        let (text, line) = self.command.take()?;
        if conn.in_transaction() || !(self.ours || self.user_tx || self.pending > 0) {
            return None;
        }
        let n = std::mem::take(&mut self.pending);
        let from = self.uncommitted.take().unwrap_or(line);
        (self.ours, self.user_tx, self.batch) = (false, false, 0);
        let cmd = text.split_whitespace().next().unwrap_or(&text);
        if n > 0 {
            self.ended = Some(if changes_connection(&text, self.backend) {
                format!("{cmd} at line {line} replaced the connection, rolling back {} from line {from} in its open transaction.", statements(n))
            } else {
                format!("{cmd} at line {line} ended the open transaction, which committed or rolled back {} from line {from}.", statements(n))
            });
        }
        if self.opts.tx == TxMode::Single && self.plan != Plan::Each {
            let e = DbError::query(format!("{cmd} ended the import's transaction"));
            return Some(self.stop(conn, line, &text, e).await);
        }
        None
    }

    fn finish(&mut self, o: Outcome) -> Step {
        self.finished = Some(o.clone());
        Step::Finished(Box::new(o))
    }

    async fn start(&mut self, conn: &mut Connection) -> Option<Outcome> {
        if let Some((message, line)) = self.refusal.take() {
            let f = Failure {
                location: Some(self.location(line)),
                statement_index: None,
                code: None,
                message,
                statement: None,
                statement_line: Some(line),
                state: "Nothing was executed.".into(),
                hint: Some(Hint::OwnTransactions),
                db_detail: None,
                db_hint: None,
            };
            return Some(self.outcome(OutcomeKind::Failed(f)));
        }
        if self.opts.dry_run {
            return None;
        }
        self.user_tx = conn.in_transaction();
        if self.user_tx {
            self.plan = Plan::Each;
            self.reason = None;
            let d = self.progress.detail.take().map_or(String::new(), |d| d + " · ");
            self.progress.detail = Some(d + "inside your open transaction");
        }
        if self.backend == Backend::MySql && matches!(self.plan, Plan::Wrap(_)) {
            let saved = match conn.query("SELECT @@autocommit").await {
                Ok(rs) => rs.rows.first().and_then(|r| r.first()).map(|v| v.display().into_owned()),
                Err(e) => return Some(self.setup_failed(e)),
            };
            let saved = saved.filter(|v| v == "0").unwrap_or_else(|| "1".into());
            if let Err(e) = control(conn, "SET autocommit = 0").await {
                return Some(self.setup_failed(e));
            }
            self.autocommit = Some(saved);
        }
        if self.backend == Backend::MySql && self.opts.on_error == OnError::Stop {
            let packet = match conn.query("SELECT @@max_allowed_packet").await {
                Ok(rs) => rs.rows.first().and_then(|r| r.first()).and_then(|v| v.display().parse::<usize>().ok()),
                Err(_) => None,
            };
            self.window_cap = packet.map_or(0, |p| p.saturating_sub(1).min(WINDOW_BYTES));
        }
        None
    }

    fn setup_failed(&self, e: DbError) -> Outcome {
        let f = Failure {
            location: None,
            statement_index: None,
            code: e.code.clone(),
            message: e.message,
            statement: None,
            statement_line: None,
            state: "Nothing was executed.".into(),
            hint: None,
            db_detail: e.detail,
            db_hint: e.hint,
        };
        self.outcome(OutcomeKind::Failed(f))
    }

    /// `Some` when the import ends here.
    async fn statement(&mut self, conn: &mut Connection, text: String, raw: Option<Vec<u8>>, line: u64) -> Option<Outcome> {
        self.index += 1;
        if self.opts.from_line.is_some_and(|f| line < f) {
            return self.replay(conn, text, raw, line).await;
        }
        let shape = Shape::of(&text, self.backend);
        self.progress.line = Some(line);
        self.progress.statements += 1;
        if let Some(t) = &shape.table
            && self.progress.current.as_ref() != Some(t)
        {
            self.progress.current = Some(t.clone());
        }
        if self.opts.dry_run {
            bump(&mut self.kinds, shape.verb.as_deref());
            return None;
        }
        if self.batchable(conn, &shape, &text, raw.as_deref()) {
            let index = self.index;
            return self.queue(conn, Queued { text, raw, line, index, shape }).await;
        }
        if let Some(o) = self.flush(conn).await {
            return Some(o);
        }
        if self.opts.read_only && !classify::is_read_only(&text, self.backend) {
            return self.failed(conn, line, &text, DbError::query(READ_ONLY), false).await;
        }
        if let Some(why) = self.cannot_wrap(&shape) {
            return self.failed(conn, line, &text, DbError::query(why), false).await;
        }
        if raw.is_some() && self.backend != Backend::MySql {
            let e = DbError::query(format!(
                "line {line} is not valid UTF-8; convert the file first, e.g. iconv -f latin1 -t utf-8"
            ));
            return self.failed(conn, line, &text, e, false).await;
        }
        if let Err(e) = self.begin(conn).await {
            return self.failed(conn, line, &text, e, false).await;
        }
        let savepoint = self.opts.on_error == OnError::Continue
            && self.backend == Backend::Postgres
            && conn.in_transaction()
            && !shape.controls_tx;
        if savepoint && let Err(e) = control(conn, &format!("SAVEPOINT {SAVEPOINT}")).await {
            return self.failed(conn, line, &text, e, false).await;
        }
        if let Some(target) = &shape.copy
            && let Err(e) = copy_target_check(conn, target).await
        {
            return self.failed(conn, line, &text, e, savepoint).await;
        }
        self.inflight = Some(line);
        let started = Instant::now();
        let (mut notices, mut status) = (Vec::new(), None);
        let res = match &shape.copy {
            Some(_) => self.copy(conn, &text).await,
            None => {
                let (res, d) = exec(conn, &text, raw.as_deref(), self.results.as_mut()).await;
                self.warnings += d.warnings;
                (notices, status) = (d.notices, d.status);
                res.map_err(Fail::Db)
            }
        };
        let elapsed = started.elapsed();
        self.inflight = None;
        let error = match &res {
            Err(Fail::Db(e)) => Some(e),
            _ => None,
        };
        let rows = *res.as_ref().unwrap_or(&0);
        self.observe(StatementDone { sql: &text, line, elapsed, status: status.as_deref(), rows, error, notices: &notices });
        match res {
            Ok(rows) => {
                self.progress.rows += rows;
                if savepoint && let Err(e) = control(conn, &format!("RELEASE SAVEPOINT {SAVEPOINT}")).await {
                    return self.failed(conn, line, &text, e, false).await;
                }
                self.succeeded(conn.in_transaction(), &shape, line);
                self.commit_batch(conn, line, &text).await
            }
            Err(Fail::Db(e)) => self.failed(conn, line, &text, e, savepoint).await,
            Err(Fail::Input(e)) => Some(self.input_failed(conn, e, line).await),
        }
    }

    /// Before `--from-line`: the session setup a dump starts with runs again, everything else is skipped.
    async fn replay(&mut self, conn: &mut Connection, text: String, raw: Option<Vec<u8>>, line: u64) -> Option<Outcome> {
        let shape = Shape::of(&text, self.backend);
        if self.opts.dry_run || !shape.setup {
            return None;
        }
        let started = Instant::now();
        let (res, d) = exec(conn, &text, raw.as_deref(), None).await;
        let error = res.as_ref().err();
        let elapsed = started.elapsed();
        self.observe(StatementDone { sql: &text, line, elapsed, status: d.status.as_deref(), rows: d.rows, error, notices: &d.notices });
        if let Err(e) = res {
            return self.failed(conn, line, &text, e, false).await;
        }
        self.replayed.push(shape.head.split_whitespace().collect::<Vec<_>>().join(" "));
        None
    }

    /// Statements that return no rows and can't end a transaction, under `OnError::Stop`: nothing may
    /// run after one that fails. In a Postgres transaction every later statement fails too; MySQL stops
    /// a multi-statement query at the first error, and only DML goes so nothing commits implicitly.
    fn batchable(&self, conn: &Connection, shape: &Shape, text: &str, raw: Option<&[u8]>) -> bool {
        let verbs: &[&str] = match self.backend {
            Backend::Postgres if conn.in_transaction() && raw.is_none() => {
                &["INSERT", "UPDATE", "DELETE", "CREATE", "ALTER", "DROP", "COMMENT", "GRANT", "REVOKE", "TRUNCATE", "SET"]
            }
            Backend::MySql => &["INSERT", "REPLACE", "UPDATE", "DELETE"],
            Backend::Sqlite if conn.in_transaction() && raw.is_none() => &["INSERT", "REPLACE", "UPDATE", "DELETE"],
            _ => return false,
        };
        self.opts.on_error == OnError::Stop
            && !self.opts.read_only
            && raw.map_or(text.len(), <[u8]>::len) + 3 <= self.window_cap
            && shape.first.as_deref().is_some_and(|v| verbs.contains(&v))
            && shape.non_tx.is_none()
            && !mentions(text, "returning")
    }

    async fn queue(&mut self, conn: &mut Connection, q: Queued) -> Option<Outcome> {
        let bytes = q.raw.as_ref().map_or(q.text.len(), Vec::len) + 3;
        if self.window_bytes + bytes > self.window_cap
            && let Some(o) = self.flush(conn).await
        {
            return Some(o);
        }
        self.window_bytes += bytes;
        self.window.push(q);
        // A commit must not land between statements already sent.
        let commits = match self.plan {
            Plan::Wrap(n) if !self.user_tx => self.batch + self.window.len() as u64 >= n,
            _ => false,
        };
        if self.window.len() >= WINDOW || commits {
            return self.flush(conn).await;
        }
        None
    }

    /// Runs the queued statements; `Some` when the import ends here.
    async fn flush(&mut self, conn: &mut Connection) -> Option<Outcome> {
        if self.window.is_empty() {
            return None;
        }
        let window = std::mem::take(&mut self.window);
        self.window_bytes = 0;
        let sql: Vec<&[u8]> = window.iter().map(|q| q.raw.as_deref().unwrap_or(q.text.as_bytes())).collect();
        let before = conn.in_transaction();
        self.inflight = Some(window[0].line);
        let started = Instant::now();
        let batch = conn.execute_batch(&sql).await;
        let each = started.elapsed() / window.len() as u32;
        self.inflight = None;
        // MySQL with autocommit off: the first statement opens the transaction.
        let in_tx = before || conn.in_transaction();
        self.warnings += batch.done.iter().map(|s| u64::from(s.warnings)).sum::<u64>();
        let mut notices = vec![Vec::new(); window.len()];
        for (n, s) in notices.iter_mut().zip(&batch.done).filter(|(_, s)| s.warnings > 0) {
            let w = u64::from(s.warnings);
            n.push(Notice { severity: "Warning".into(), message: format!("{} (details are read only for the last statement of a batch)", plural(w, "warning")) });
        }
        let last = batch.done.len().min(window.len() - 1);
        if self.backend == Backend::MySql && batch.error.is_none() && batch.done.last().is_some_and(|s| s.warnings > 0) {
            let shown = show_warnings(conn).await;
            if !shown.is_empty() {
                notices[last] = shown;
            }
        }
        notices[last].extend(batch.notices.iter().take(NOTICE_CAP).cloned());
        for (i, (q, s)) in window.iter().zip(&batch.done).enumerate() {
            let rows = s.rows_affected.unwrap_or(0);
            self.observe(StatementDone { sql: &q.text, line: q.line, elapsed: each, status: None, rows, error: None, notices: &notices[i] });
        }
        if let Some(e) = &batch.error {
            let q = &window[batch.done.len()];
            self.observe(StatementDone { sql: &q.text, line: q.line, elapsed: each, status: None, rows: 0, error: Some(e), notices: &notices[last] });
        }
        for (q, s) in window.iter().zip(&batch.done) {
            self.progress.rows += s.rows_affected.unwrap_or(0);
            self.succeeded(in_tx, &q.shape, q.line);
            if let Some(o) = self.commit_batch(conn, q.line, &q.text).await {
                return Some(o);
            }
        }
        let e = batch.error?;
        let ran = batch.done.len();
        let q = &window[ran];
        // The statements queued after it didn't run.
        self.progress.statements -= (window.len() - ran - 1) as u64;
        self.progress.line = Some(q.line);
        self.index = q.index;
        self.failed(conn, q.line, &q.text, e, false).await
    }

    fn cannot_wrap(&self, shape: &Shape) -> Option<String> {
        if self.user_tx || self.plan == Plan::Each || (self.backend == Backend::MySql && self.opts.tx != TxMode::Single) {
            return None;
        }
        let first = shape.first.as_deref().unwrap_or("");
        if shape.tx != TxEffect::None {
            return Some(format!("{first} can't run inside the import's transaction: the script manages its own transactions"));
        }
        if let Some(what) = &shape.non_tx {
            return Some(format!("{what} can't run inside a transaction"));
        }
        if self.backend == Backend::MySql && shape.ddl {
            return Some(format!("{first} commits on MySQL, so the script can't run in one transaction"));
        }
        None
    }

    async fn begin(&mut self, conn: &mut Connection) -> DbResult<()> {
        if self.plan == Plan::Each || self.backend == Backend::MySql || self.user_tx || conn.in_transaction() {
            return Ok(());
        }
        control(conn, "BEGIN").await?;
        self.ours = true;
        self.batch = 0;
        Ok(())
    }

    fn succeeded(&mut self, in_tx: bool, shape: &Shape, line: u64) {
        if shape.ddl {
            self.ddl_done += 1;
        }
        if let Some(i) = shape.object {
            self.objects[i] += 1;
        }
        // `COMMIT AND CHAIN` ends the transaction it ran in although a new one is open after it.
        if in_tx && !shape.ends {
            if self.pending == 0 {
                self.uncommitted = Some(line);
            }
            self.pending += 1;
        } else {
            self.kept += if shape.rolls_back { 0 } else { self.pending + 1 };
            self.pending = 0;
            self.uncommitted = None;
        }
    }

    async fn commit_batch(&mut self, conn: &mut Connection, line: u64, text: &str) -> Option<Outcome> {
        let Plan::Wrap(n) = self.plan else { return None };
        if self.user_tx {
            return None;
        }
        self.batch += 1;
        if self.batch < n {
            return None;
        }
        match self.commit(conn).await {
            Ok(()) => None,
            Err(e) => self.failed(conn, line, text, e, false).await,
        }
    }

    async fn commit(&mut self, conn: &mut Connection) -> DbResult<()> {
        self.batch = 0;
        // Postgres answers COMMIT in an aborted transaction with a ROLLBACK, not an error.
        if self.ours && conn.in_transaction() && self.backend == Backend::Postgres && aborted(conn).await {
            let e = DbError::query("the transaction was aborted by an earlier error, so COMMIT would roll it back");
            return Err(DbError { code: Some("25P02".into()), ..e });
        }
        if (self.ours && conn.in_transaction()) || self.autocommit.is_some() {
            control(conn, "COMMIT").await?;
        }
        self.ours = false;
        self.kept += self.pending;
        self.pending = 0;
        self.uncommitted = None;
        Ok(())
    }

    async fn copy(&mut self, conn: &mut Connection, text: &str) -> Result<u64, Fail> {
        let Some(pg) = conn.postgres_mut() else {
            return Err(Fail::Db(DbError::other("COPY … FROM stdin needs Postgres")));
        };
        let mut sink = pg.copy_in(text).await.map_err(Fail::Db)?;
        let mut failed = None;
        loop {
            match self.reader.next() {
                Some(Ok(Item::CopyData(data))) => {
                    if failed.is_none()
                        && let Err(e) = sink.send(Bytes::from(data)).await
                    {
                        if self.opts.on_error == OnError::Stop {
                            return Err(Fail::Db(e));
                        }
                        failed = Some(e);
                    }
                }
                Some(Ok(Item::CopyEnd { .. })) => break,
                Some(Ok(_)) | None => {
                    return Err(Fail::Input(io::Error::new(io::ErrorKind::InvalidData, "COPY data ended without its \\. line")));
                }
                Some(Err(e)) => return Err(Fail::Input(e)),
            }
        }
        match failed {
            Some(e) => Err(Fail::Db(e)),
            None => sink.finish().await.map_err(Fail::Db),
        }
    }

    /// `Some` when the import ends here.
    async fn failed(&mut self, conn: &mut Connection, line: u64, text: &str, e: DbError, savepoint: bool) -> Option<Outcome> {
        if e.kind == ErrorKind::Cancelled {
            return Some(self.cancelled(conn, Some(line)).await);
        }
        self.progress.errors += 1;
        let fatal = e.kind == ErrorKind::Connection || (self.backend == Backend::MySql && e.code.as_deref() == Some("1213"));
        let ended = !fatal && self.server_ended(conn, text).await;
        if self.opts.on_error == OnError::Continue && !fatal {
            if savepoint {
                let undo = async {
                    control(conn, &format!("ROLLBACK TO SAVEPOINT {SAVEPOINT}")).await?;
                    control(conn, &format!("RELEASE SAVEPOINT {SAVEPOINT}")).await
                };
                if let Err(e2) = undo.await {
                    return Some(self.stop(conn, line, text, e2).await);
                }
            }
            let mut e = e;
            if ended {
                e.message.push_str("\nThe server rolled back the transaction it ran in.");
                return Some(self.stop(conn, line, text, e).await);
            }
            if self.backend == Backend::Postgres && !savepoint && conn.in_transaction() && aborted(conn).await {
                e.message.push_str("\nThe transaction is aborted, so every statement after it would fail.");
                return Some(self.stop(conn, line, text, e).await);
            }
            if self.failures.len() < KEEP {
                let mut f = self.failure(line, text, e);
                f.state = "Skipped.".into();
                self.failures.push(f);
            }
            return None;
        }
        Some(self.stop(conn, line, text, e).await)
    }

    /// After a failed statement: whether the server rolled back the transaction it ran in. MySQL's
    /// status is stale after an error, and a statement that commits implicitly did so before failing.
    async fn server_ended(&mut self, conn: &mut Connection, text: &str) -> bool {
        if !(self.ours || self.user_tx || self.pending > 0) {
            return false;
        }
        if self.backend == Backend::MySql {
            let _ = control(conn, "DO 0").await;
        }
        if conn.in_transaction() {
            return false;
        }
        self.user_tx = false;
        if self.backend == Backend::MySql && Shape::of(text, self.backend).commits {
            self.kept += std::mem::take(&mut self.pending);
            self.uncommitted = None;
            return false;
        }
        true
    }

    async fn stop(&mut self, conn: &mut Connection, line: u64, text: &str, e: DbError) -> Outcome {
        let lost = e.kind == ErrorKind::Connection;
        let mut f = self.failure(line, text, e);
        let rolled = self.roll_back(conn).await;
        let resume = self.uncommitted.unwrap_or(line);
        let (state, hint) = self.state(rolled, lost, resume);
        f.state = state;
        f.hint = hint;
        self.outcome(OutcomeKind::Failed(f))
    }

    async fn input_failed(&mut self, conn: &mut Connection, e: io::Error, line: u64) -> Outcome {
        let rolled = self.roll_back(conn).await;
        let resume = self.uncommitted.unwrap_or(line);
        let (state, _) = self.state(rolled, false, resume);
        let f = Failure {
            location: Some(self.location(line)),
            statement_index: None,
            code: None,
            message: e.to_string(),
            statement: None,
            statement_line: None,
            state,
            hint: None,
            db_detail: None,
            db_hint: None,
        };
        self.outcome(OutcomeKind::Failed(f))
    }

    /// `at`: the cancelled statement's line, or `None` when the step was dropped or between statements.
    async fn cancelled(&mut self, conn: &mut Connection, at: Option<u64>) -> Outcome {
        let unknown = at.is_none() && self.inflight.is_some();
        let line = at.or(self.inflight).unwrap_or_else(|| self.reader.line());
        let rolled = self.roll_back(conn).await;
        let resume = self.uncommitted.unwrap_or(line);
        let (mut state, _) = self.state(rolled, false, resume);
        if !rolled && unknown {
            state.push_str(&format!(" The statement at line {line} may have completed."));
        }
        let resume_hint = (self.kept > 0 && !self.user_tx).then_some(Hint::ResumeFrom(resume));
        self.outcome(OutcomeKind::Cancelled { state, resume_hint })
    }

    /// Rolls back what the import (or the script) left open; the user's own transaction stays.
    async fn roll_back(&mut self, conn: &mut Connection) -> bool {
        let ours = std::mem::take(&mut self.ours);
        if self.user_tx {
            return false;
        }
        self.pending = 0;
        if let Some(saved) = self.autocommit.take() {
            self.nontx_left = rollback(conn).await;
            let _ = control(conn, &format!("SET autocommit = {saved}")).await;
            return true;
        }
        // Not in a transaction any more after a failed COMMIT or a lost connection: the server rolled ours back.
        if !conn.in_transaction() {
            return ours;
        }
        self.nontx_left = rollback(conn).await;
        true
    }

    fn state(&self, rolled: bool, lost: bool, resume: u64) -> (String, Option<Hint>) {
        let ddl = if self.backend == Backend::MySql && self.ddl_done > 0 {
            " MySQL can't roll back DDL: tables created before the error remain."
        } else {
            ""
        };
        if self.user_tx {
            return ("Your transaction is still open: ROLLBACK undoes the import.".into(), None);
        }
        // Running the file again would repeat what a client command or a non-transactional table kept.
        let clean = self.ended.is_none() && !self.nontx_left;
        let from = clean.then_some(Hint::ResumeFrom(resume));
        let (s, hint) = if lost {
            let s = "The connection was lost; the server rolled back what wasn't committed.".to_string();
            match self.kept {
                0 => (s, None),
                n => (format!("{s} {} before line {resume} committed.{ddl}", statements(n)), from),
            }
        } else if rolled {
            let remain = if self.nontx_left { ", but changes to non-transactional tables remain" } else { "" };
            match self.kept {
                0 if clean && ddl.is_empty() => ("Rolled back — nothing changed.".into(), Some(Hint::SkipFailing)),
                0 => (format!("Rolled back{remain}.{ddl}"), clean.then_some(Hint::SkipFailing)),
                n => (format!("Rolled back to line {resume}{remain}; {} before it committed.{ddl}", statements(n)), from),
            }
        } else {
            match self.kept {
                0 if self.ended.is_some() => (String::new(), None),
                0 => ("Nothing was committed.".into(), None),
                n => (format!("{} before line {resume} committed.", statements(n)), from),
            }
        };
        match &self.ended {
            Some(e) if s.is_empty() => (e.clone(), hint),
            Some(e) => (format!("{s} {e}"), hint),
            None => (s, hint),
        }
    }

    async fn end(&mut self, conn: &mut Connection) -> Outcome {
        if self.opts.dry_run {
            self.kinds.sort_by_key(|k| std::cmp::Reverse(k.1));
            let kinds = self.kinds.iter().map(|(k, n)| format!("{n} {k}")).collect::<Vec<_>>().join(" · ");
            let objects = Some(if kinds.is_empty() { "no statements".into() } else { kinds });
            let transactions = Some(format!("dry run: would run as {}", self.plan_text()));
            return self.outcome(OutcomeKind::Done { objects, transactions });
        }
        if self.ours || self.autocommit.is_some() {
            let line = self.reader.line();
            if let Err(e) = self.commit(conn).await {
                return self.stop(conn, line, "COMMIT", e).await;
            }
        }
        if let Some(saved) = self.autocommit.take()
            && let Err(e) = control(conn, &format!("SET autocommit = {saved}")).await
        {
            let line = self.reader.line();
            return self.stop(conn, line, &format!("SET autocommit = {saved}"), e).await;
        }
        let mut facts = vec![self.plan_text()];
        if let Some(f) = self.opts.from_line.filter(|_| !self.replayed.is_empty()) {
            let shown: Vec<&str> = self.replayed.iter().take(3).map(String::as_str).collect();
            let more = if self.replayed.len() > 3 { format!(" and {} more", self.replayed.len() - 3) } else { String::new() };
            facts.push(format!("session setup before line {f} replayed: {}{more}", shown.join(", ")));
        }
        if let Some(e) = &self.ended {
            facts.push(e.trim_end_matches('.').to_string());
        }
        if !self.user_tx && conn.in_transaction() {
            facts.push("the script left a transaction open".into());
        }
        if self.warnings > 0 {
            facts.push(plural(self.warnings, "warning"));
        }
        if !self.failures.is_empty() {
            let lines: Vec<String> = self.failures.iter().filter_map(|f| f.statement_line).map(|l| l.to_string()).collect();
            let more = if self.progress.errors > self.failures.len() as u64 { ", …" } else { "" };
            facts.push(format!("failed at line {}{more}", lines.join(", ")));
        }
        let objects: Vec<String> = OBJECTS
            .iter()
            .zip(self.objects)
            .filter(|(_, n)| *n > 0)
            .map(|((_, one, many), n)| format!("{n} {}", if n == 1 { one } else { many }))
            .collect();
        let objects = (!objects.is_empty()).then(|| objects.join(" · "));
        self.outcome(OutcomeKind::Done { objects, transactions: Some(facts.join(" · ")) })
    }

    fn plan_text(&self) -> String {
        match self.plan {
            _ if self.user_tx => "inside your open transaction (not committed)".into(),
            Plan::Wrap(u64::MAX) if self.backend == Backend::MySql => {
                "autocommit off: committed at each DDL statement and at the end".into()
            }
            Plan::Wrap(u64::MAX) => "1 transaction".into(),
            Plan::Wrap(n) => format!("committed every {n} statements"),
            Plan::Each => match &self.reason {
                Some(r) => format!("each statement committed on its own: {r}"),
                None => "each statement committed on its own".into(),
            },
        }
    }

    fn failure(&self, line: u64, text: &str, e: DbError) -> Failure {
        Failure {
            location: Some(self.location(line)),
            statement_index: Some(self.index),
            code: e.code,
            message: e.message,
            statement: Some(excerpt(text)),
            statement_line: Some(line),
            state: String::new(),
            hint: None,
            db_detail: e.detail,
            db_hint: e.hint,
        }
    }

    fn location(&self, line: u64) -> String {
        format!("{}:{line}", self.progress.source)
    }

    fn outcome(&self, result: OutcomeKind) -> Outcome {
        Outcome { progress: self.progress(), elapsed: self.progress.started.elapsed(), result }
    }
}

fn plan(backend: Backend, tx: TxMode, scan: Option<&Prescan>) -> (Plan, Option<String>, Option<(String, u64)>) {
    let blocker = scan.and_then(|s| {
        let control = s.transaction_control.as_ref().map(|f| (format!("{} at line {}: the script manages its own transactions", f.what, f.line), f.line));
        let non_tx = s.non_transactional.as_ref().map(|f| (format!("{} at line {} can't run inside a transaction", f.what, f.line), f.line));
        control.or(non_tx)
    });
    match tx {
        TxMode::None => (Plan::Each, None, None),
        TxMode::Single | TxMode::Every(_) => {
            let n = match tx {
                TxMode::Every(n) => n.max(1),
                _ => u64::MAX,
            };
            let ddl = scan.and_then(|s| s.ddl.as_ref()).filter(|_| backend == Backend::MySql && tx == TxMode::Single);
            let refusal = match ddl {
                Some(f) => Some((format!("{} at line {}: MySQL commits each DDL statement, so the script can't run in one transaction", f.what, f.line), f.line)),
                None => blocker.filter(|_| backend != Backend::MySql || tx == TxMode::Single),
            };
            (Plan::Wrap(n), None, refusal)
        }
        TxMode::Auto if backend == Backend::MySql => (Plan::Wrap(u64::MAX), None, None),
        TxMode::Auto => match scan {
            None => (Plan::Each, Some("input read as it arrives".into()), None),
            Some(s) => match (&s.transaction_control, &s.non_transactional) {
                (Some(_), _) => (Plan::Each, Some("script manages its own transactions".into()), None),
                (None, Some(f)) => (Plan::Each, Some(format!("{} can't run in a transaction", f.what)), None),
                (None, None) => (Plan::Wrap(u64::MAX), None, None),
            },
        },
    }
}

fn detail(info: &InputInfo, reason: Option<&str>) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    match info.compression {
        Compression::Gzip => parts.push("gzip".into()),
        Compression::Zstd => parts.push("zstd".into()),
        Compression::None => {}
    }
    if info.archive_entry.is_some() {
        parts.push("tar".into());
    }
    match &info.origin {
        DumpOrigin::PgDump { version: Some(v) } => {
            parts.push(format!("PostgreSQL {} dump", v.split('.').next().unwrap_or(v)));
        }
        DumpOrigin::PgDump { version: None } => parts.push("PostgreSQL dump".into()),
        DumpOrigin::MySqlDump => parts.push("mysqldump".into()),
        DumpOrigin::MariaDbDump => parts.push("mariadb-dump".into()),
        DumpOrigin::SqliteDump => parts.push("sqlite3 dump".into()),
        DumpOrigin::Quarry => parts.push("quarry dump".into()),
        DumpOrigin::Unknown => {}
    }
    if let Some(b) = info.total_bytes {
        parts.push(size(b));
    }
    parts.extend(reason.map(str::to_string));
    (!parts.is_empty()).then(|| parts.join(" · "))
}

fn size(b: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = b as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    match u {
        0 => format!("{b} B"),
        _ if v < 10.0 => format!("{v:.1} {}", UNITS[u]),
        _ => format!("{v:.0} {}", UNITS[u]),
    }
}

fn plural(n: u64, one: &str) -> String {
    if n == 1 { format!("1 {one}") } else { format!("{n} {one}s") }
}

fn statements(n: u64) -> String {
    plural(n, "statement")
}

fn excerpt(sql: &str) -> String {
    match sql.char_indices().nth(EXCERPT) {
        Some((i, _)) => format!("{}…", &sql[..i]),
        None => sql.to_string(),
    }
}

fn mentions(text: &str, word: &str) -> bool {
    text.as_bytes().windows(word.len()).any(|w| w.eq_ignore_ascii_case(word.as_bytes()))
}

fn bump(kinds: &mut Vec<(String, u64)>, verb: Option<&str>) {
    let verb = verb.unwrap_or("OTHER");
    match kinds.iter_mut().find(|(k, _)| k == verb) {
        Some((_, n)) => *n += 1,
        None => kinds.push((verb.to_string(), 1)),
    }
}

/// pg_dump 18's `\restrict` / `\unrestrict` guard psql against a malicious server; nothing to do here.
fn ignored_meta(text: &str, backend: Backend) -> bool {
    backend == Backend::Postgres && matches!(text.split_whitespace().next(), Some("\\restrict" | "\\unrestrict"))
}

fn changes_connection(text: &str, backend: Backend) -> bool {
    matches!(special::parse(text, backend), Some(Ok(Special::Connect { target: Some(_) })))
}

fn runs_script(text: &str, backend: Backend) -> bool {
    matches!(special::parse(text, backend), Some(Ok(Special::Source { .. })))
}

enum Fail {
    Db(DbError),
    Input(io::Error),
}

#[derive(Default)]
struct Drained {
    rows: u64,
    warnings: u64,
    notices: Vec<Notice>,
    status: Option<String>,
}

/// Runs one statement, counting rows affected and keeping the first notices; the events of a
/// statement that returns rows go to `results`, or are dropped.
async fn exec(
    conn: &mut Connection,
    sql: &str,
    raw: Option<&[u8]>,
    mut results: Option<&mut Results>,
) -> (DbResult<u64>, Drained) {
    let (tx, mut rx) = mpsc::channel(16);
    let run = async move {
        let tx = tx;
        match raw {
            Some(bytes) => conn.execute_raw(bytes, &tx).await,
            None => conn.execute(sql, &tx).await,
        }
    };
    let drain = async {
        let mut d = Drained::default();
        let mut returned_rows = false;
        while let Some(ev) = rx.recv().await {
            if let ExecEvent::Columns(_) = ev {
                returned_rows = true;
            }
            if let ExecEvent::Done(s) = &ev {
                d.warnings += u64::from(s.warnings);
                d.status = s.status.clone();
                if !returned_rows {
                    d.rows += s.rows_affected.unwrap_or(0);
                }
            }
            match (ev, results.as_mut()) {
                (ev, Some(sink)) if returned_rows => sink(ev),
                (ExecEvent::Notice(n), _) if d.notices.len() < NOTICE_CAP => d.notices.push(n),
                _ => {}
            }
        }
        d
    };
    let (res, d) = tokio::join!(run, drain);
    let rows = d.rows;
    (res.map(|_| rows), d)
}

async fn show_warnings(conn: &mut Connection) -> Vec<Notice> {
    let Ok(rs) = conn.query("SHOW WARNINGS").await else { return Vec::new() };
    let text = |r: &[crate::db::Value], i: usize| r.get(i).map(|v| v.display().into_owned()).unwrap_or_default();
    rs.rows
        .iter()
        .take(NOTICE_CAP)
        .map(|r| Notice { severity: text(r, 0), message: format!("{} ({})", text(r, 2), text(r, 1)) })
        .collect()
}

async fn control(conn: &mut Connection, sql: &str) -> DbResult<()> {
    exec(conn, sql, None, None).await.0.map(|_| ())
}

/// Postgres: the open transaction failed and accepts nothing but its end.
async fn aborted(conn: &mut Connection) -> bool {
    matches!(control(conn, "SELECT 1").await, Err(e) if e.code.as_deref() == Some("25P02"))
}

/// ROLLBACK; true when MySQL couldn't undo changes to non-transactional tables (warning 1196).
async fn rollback(conn: &mut Connection) -> bool {
    let (_, d) = exec(conn, "ROLLBACK", None, None).await;
    d.notices.iter().any(|n| n.message.ends_with("(1196)"))
}

/// tokio-postgres loses its place in the protocol when COPY fails at Execute (and `copy_in` then
/// closes the connection), so a target COPY would fail on is checked first.
async fn copy_target_check(conn: &mut Connection, target: &CopyTarget) -> DbResult<()> {
    let pg = Backend::Postgres;
    let columns = target.columns.iter().map(|c| quote_literal(c, pg)).collect::<Vec<_>>().join(", ");
    let sql = format!(
        "SELECT CASE WHEN r.oid IS NULL THEN '42P01' \
           WHEN NOT has_table_privilege(r.oid, 'INSERT') THEN '42501' \
           WHEN (SELECT relkind FROM pg_class WHERE oid = r.oid) NOT IN ('r', 'p', 'f', 'v') \
             OR ((SELECT relkind FROM pg_class WHERE oid = r.oid) = 'v' \
               AND NOT EXISTS (SELECT 1 FROM pg_trigger t WHERE t.tgrelid = r.oid AND t.tgtype & 68 = 68)) THEN '42809' \
           ELSE (SELECT '42703 ' || c FROM unnest(ARRAY[{columns}]::text[]) c \
             WHERE NOT EXISTS (SELECT 1 FROM pg_attribute a \
               WHERE a.attrelid = r.oid AND a.attname = c AND a.attnum > 0 AND NOT a.attisdropped) LIMIT 1) END \
         FROM (SELECT to_regclass({}) AS oid) r",
        quote_literal(&target.table, pg)
    );
    let rs = conn.query(&sql).await?;
    let problem = rs.rows.first().and_then(|r| r.first()).filter(|v| !v.is_null()).map(|v| v.display().into_owned());
    let Some(problem) = problem else { return Ok(()) };
    let table = &target.table;
    let (code, message) = match problem.split_once(' ') {
        Some((code, column)) => (code.to_string(), format!("column \"{column}\" of relation \"{table}\" does not exist")),
        None => {
            let message = match problem.as_str() {
                "42P01" => format!("relation \"{table}\" does not exist"),
                "42501" => format!("permission denied for table {table}"),
                _ => format!("\"{table}\" is not a table COPY can load"),
            };
            (problem, message)
        }
    };
    Err(DbError { code: Some(code), ..DbError::query(message) })
}

struct CopyTarget {
    /// As written, for `to_regclass`.
    table: String,
    /// As stored: unquoted names folded to lower case.
    columns: Vec<String>,
}

/// What the executor needs to know about a statement, read from its first bytes.
struct Shape {
    /// The leading bytes, MySQL `/*! … */` unwrapped.
    head: String,
    first: Option<String>,
    verb: Option<String>,
    tx: TxEffect,
    /// Transaction control a savepoint of ours must not wrap.
    controls_tx: bool,
    /// Ends the transaction it runs in, even when `AND CHAIN` opens the next.
    ends: bool,
    rolls_back: bool,
    /// Only sets session state; replayed before `--from-line`.
    setup: bool,
    /// MySQL commits the open transaction before running it.
    commits: bool,
    ddl: bool,
    non_tx: Option<String>,
    object: Option<usize>,
    table: Option<String>,
    copy: Option<CopyTarget>,
}

impl Shape {
    fn of(text: &str, backend: Backend) -> Shape {
        let head = unwrap_conditional(prefix(text), backend);
        let toks: Vec<Token> = tokenize(&head, backend).into_iter().filter(|t| !t.is_trivia()).take(16).collect();
        let up: Vec<String> = toks.iter().map(|t| if t.is_word() { t.text(&head).to_ascii_uppercase() } else { String::new() }).collect();
        let w = |i: usize| up.get(i).map_or("", String::as_str);
        let first = (!w(0).is_empty()).then(|| w(0).to_string());
        let verb = if w(0) == "WITH" { classify::main_verb(text, backend) } else { first.clone() };
        let controls_tx = matches!(w(0), "BEGIN" | "START" | "COMMIT" | "END" | "ABORT" | "ROLLBACK" | "SAVEPOINT" | "RELEASE")
            || (w(0) == "PREPARE" && w(1) == "TRANSACTION");
        let tx = if controls_tx { classify::transaction_effect(&head, backend) } else { TxEffect::None };
        let ends = tx != TxEffect::None && matches!(w(0), "COMMIT" | "END" | "ABORT" | "ROLLBACK" | "PREPARE");
        let setup = match (backend, w(0)) {
            (Backend::Postgres | Backend::MySql, "SET") => w(1) != "TRANSACTION",
            (Backend::MySql, "USE") | (Backend::Sqlite, "PRAGMA") => true,
            (Backend::Postgres, "SELECT") => only_set_config(&toks, &up),
            _ => false,
        };
        let non_tx = match (backend, w(0), w(1)) {
            (Backend::Postgres | Backend::Sqlite, "VACUUM", _) => Some("VACUUM".to_string()),
            (Backend::Sqlite, "ATTACH" | "DETACH", _) => Some(w(0).to_string()),
            (Backend::Postgres, "CREATE" | "DROP", "DATABASE" | "TABLESPACE" | "SUBSCRIPTION")
            | (Backend::Postgres, "COMMIT" | "ROLLBACK", "PREPARED")
            | (Backend::Postgres, "ALTER", "SYSTEM")
            | (Backend::Postgres, "REINDEX", "DATABASE" | "SYSTEM") => Some(format!("{} {}", w(0), w(1))),
            (Backend::Postgres, v, _) if v != "REFRESH" && up.iter().any(|w| w == "CONCURRENTLY") => {
                Some(format!("{v} … CONCURRENTLY"))
            }
            _ => None,
        };
        let object = (w(0) == "CREATE")
            .then(|| {
                let stop = toks.iter().zip(&up).position(|(t, u)| t.kind == TokenKind::LParen || matches!(u.as_str(), "ON" | "FOR" | "AS"));
                up[..stop.unwrap_or(up.len())].iter().find_map(|u| OBJECTS.iter().position(|o| o.0 == u))
            })
            .flatten();
        let name_at = match w(0) {
            "INSERT" | "REPLACE" => up.iter().position(|u| u == "INTO").map(|i| i + 1),
            "COPY" => Some(1),
            "CREATE" if object == Some(0) => up.iter().position(|u| u == "TABLE").map(|i| {
                if w(i + 1) == "IF" { i + 4 } else { i + 1 }
            }),
            _ => None,
        };
        let table = name_at.and_then(|i| name(&head, &toks, i)).map(|(_, shown, _)| shown);
        let copy = (backend == Backend::Postgres && w(0) == "COPY").then(|| copy_target(text)).flatten();
        let ddl = matches!(w(0), "CREATE" | "ALTER" | "DROP" | "RENAME" | "TRUNCATE");
        Shape {
            rolls_back: ends && matches!(w(0), "ROLLBACK" | "ABORT"),
            commits: ddl
                || tx != TxEffect::None
                || matches!(w(0), "GRANT" | "REVOKE" | "LOCK" | "UNLOCK" | "ANALYZE" | "CHECK" | "OPTIMIZE" | "REPAIR" | "FLUSH" | "RESET" | "CACHE"),
            ddl,
            ends,
            setup,
            head: head.into_owned(),
            first,
            verb,
            tx,
            controls_tx,
            non_tx,
            object,
            table,
            copy,
        }
    }
}

/// `SELECT [pg_catalog.]set_config(…)` and nothing more, as pg_dump writes it.
fn only_set_config(toks: &[Token], up: &[String]) -> bool {
    let at = if up.get(1).is_some_and(|w| w == "PG_CATALOG") { 3 } else { 1 };
    if up.get(at).is_none_or(|w| w != "SET_CONFIG") || toks.get(at + 1).is_none_or(|t| t.kind != TokenKind::LParen) {
        return false;
    }
    let mut depth = 0;
    for (i, t) in toks.iter().enumerate().skip(at + 1) {
        match t.kind {
            TokenKind::LParen => depth += 1,
            TokenKind::RParen => depth -= 1,
            _ => {}
        }
        if depth == 0 {
            // `toks` holds at most 16 tokens, so a full list may hide more.
            return i + 1 == toks.len() && toks.len() < 16;
        }
    }
    false
}

fn prefix(text: &str) -> &str {
    if text.len() <= HEAD {
        return text;
    }
    let mut i = HEAD;
    while !text.is_char_boundary(i) {
        i -= 1;
    }
    &text[..i]
}

/// The server runs what's inside `/*!40101 … */`, so that is what to classify.
fn unwrap_conditional(head: &str, backend: Backend) -> Cow<'_, str> {
    if backend != Backend::MySql || !head.contains("/*") {
        return Cow::Borrowed(head);
    }
    let mut out = String::with_capacity(head.len());
    for t in tokenize(head, backend) {
        let s = t.text(head);
        if t.kind != TokenKind::ConditionalComment {
            out.push_str(s);
            continue;
        }
        let inner = s.strip_prefix("/*!").or_else(|| s.strip_prefix("/*M!")).unwrap_or(s);
        let inner = inner.trim_start_matches(|c: char| c.is_ascii_digit());
        out.push(' ');
        out.push_str(inner.strip_suffix("*/").unwrap_or(inner));
        out.push(' ');
    }
    Cow::Owned(out)
}

/// A possibly qualified name starting at significant token `i`: as written, unquoted for display,
/// and the index of the token after it.
fn name(src: &str, toks: &[Token], mut i: usize) -> Option<(String, String, usize)> {
    let part = |t: &Token| t.is_word() || t.kind == TokenKind::QuotedIdent;
    let start = toks.get(i).filter(|t| part(t))?.start;
    let mut shown = Vec::new();
    let mut end;
    loop {
        let t = toks[i];
        shown.push(if t.kind == TokenKind::QuotedIdent { unquote_ident(t.text(src)) } else { t.text(src).to_string() });
        end = t.end;
        match (toks.get(i + 1), toks.get(i + 2)) {
            (Some(dot), Some(next)) if dot.kind == TokenKind::Dot && part(next) => i += 2,
            _ => break,
        }
    }
    Some((src[start..end].to_string(), shown.join("."), i + 1))
}

/// `COPY name [(columns)] FROM stdin`, tested as the reader tests it.
fn copy_target(sql: &str) -> Option<CopyTarget> {
    let toks: Vec<Token> = tokenize(sql, Backend::Postgres).into_iter().filter(|t| !t.is_trivia()).collect();
    let stdin = toks.windows(2).any(|p| p[0].text(sql).eq_ignore_ascii_case("from") && p[1].text(sql).eq_ignore_ascii_case("stdin"));
    if !stdin {
        return None;
    }
    let (table, _, after) = name(sql, &toks, 1)?;
    let mut columns = Vec::new();
    if toks.get(after).is_some_and(|t| t.kind == TokenKind::LParen) {
        for t in toks[after + 1..].iter().take_while(|t| t.kind != TokenKind::RParen) {
            match t.kind {
                TokenKind::QuotedIdent => columns.push(unquote_ident(t.text(sql))),
                _ if t.is_word() => columns.push(t.text(sql).to_ascii_lowercase()),
                _ => {}
            }
        }
    }
    Some(CopyTarget { table, columns })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shape_reads_through_mysql_conditional_comments() {
        let s = Shape::of("/*!50001 DROP VIEW IF EXISTS `big_orders`*/", Backend::MySql);
        assert_eq!(s.verb.as_deref(), Some("DROP"), "the server runs the inside, so it is a DROP");
        assert!(s.ddl);
        let s = Shape::of("/*!50003 CREATE*/ /*!50017 DEFINER=`root`@`localhost`*/ /*!50003 TRIGGER `t` BEFORE UPDATE ON `c` FOR EACH ROW BEGIN SET NEW.x = 1; END */", Backend::MySql);
        assert_eq!(s.object.map(|i| OBJECTS[i].0), Some("TRIGGER"));
        assert_eq!(s.tx, TxEffect::None, "BEGIN inside a trigger body is not transaction control");
    }

    #[test]
    fn shape_finds_the_table_being_loaded() {
        let t = |sql: &str, b| Shape::of(sql, b).table;
        assert_eq!(t("INSERT INTO `customers` VALUES (1)", Backend::MySql).as_deref(), Some("customers"));
        assert_eq!(t("insert ignore into shop.t values (1)", Backend::MySql).as_deref(), Some("shop.t"));
        assert_eq!(t("CREATE TABLE IF NOT EXISTS \"My T\" (a int)", Backend::Postgres).as_deref(), Some("My T"));
        assert_eq!(t("COPY public.orders (id) FROM stdin", Backend::Postgres).as_deref(), Some("public.orders"));
        assert_eq!(t("CREATE INDEX i ON t (a)", Backend::Postgres), None);
    }

    #[test]
    fn statements_that_cannot_run_in_a_transaction_are_named() {
        let n = |sql: &str, b| Shape::of(sql, b).non_tx;
        assert_eq!(n("VACUUM ANALYZE t", Backend::Postgres).as_deref(), Some("VACUUM"));
        assert_eq!(n("create index concurrently i on t (a)", Backend::Postgres).as_deref(), Some("CREATE … CONCURRENTLY"));
        assert_eq!(n("REFRESH MATERIALIZED VIEW CONCURRENTLY m", Backend::Postgres), None, "allowed in a transaction");
        assert_eq!(n("DROP DATABASE x", Backend::Postgres).as_deref(), Some("DROP DATABASE"));
        assert_eq!(n("vacuum", Backend::Sqlite).as_deref(), Some("VACUUM"));
        assert_eq!(n("CREATE TABLE t (a int)", Backend::Postgres), None);
    }

    #[test]
    fn copy_target_keeps_the_name_as_written_and_folds_columns() {
        let c = copy_target("COPY public.\"Orders\" (id, \"Total\", Meta) FROM stdin").unwrap();
        assert_eq!(c.table, "public.\"Orders\"");
        assert_eq!(c.columns, ["id", "Total", "meta"]);
        assert!(copy_target("COPY t TO stdout").is_none());
        assert!(copy_target("COPY t FROM '/tmp/x'").is_none());
    }

    #[test]
    fn auto_wraps_only_a_script_without_its_own_transactions() {
        let clean = Prescan::default();
        assert_eq!(plan(Backend::Postgres, TxMode::Auto, Some(&clean)).0, Plan::Wrap(u64::MAX));
        assert_eq!(plan(Backend::Postgres, TxMode::Auto, None).0, Plan::Each, "stdin can't be checked first");
        let own = Prescan { transaction_control: Some(Found { line: 2, what: "BEGIN".into() }), ..Default::default() };
        let (p, reason, refusal) = plan(Backend::Sqlite, TxMode::Auto, Some(&own));
        assert_eq!((p, reason.as_deref(), refusal), (Plan::Each, Some("script manages its own transactions"), None));
        assert!(plan(Backend::Postgres, TxMode::Single, Some(&own)).2.is_some());
        assert_eq!(plan(Backend::MySql, TxMode::Auto, Some(&own)).0, Plan::Wrap(u64::MAX), "MySQL: autocommit off");
        let ddl = Prescan { ddl: Some(Found { line: 3, what: "CREATE".into() }), ..Default::default() };
        assert!(plan(Backend::MySql, TxMode::Single, Some(&ddl)).2.is_some());
        assert!(plan(Backend::Postgres, TxMode::Single, Some(&ddl)).2.is_none());
    }
}
