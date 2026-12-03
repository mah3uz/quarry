use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::runtime::Handle;
use tokio::sync::{Notify, mpsc};

use super::app::Level;
use super::sidebar::compact_count;
use super::tabs::{MessageKind, Tone};
use super::worker::{AppEvent, AppSender, ConnId};
use crate::conn::ConnSpec;
use crate::db::{Backend, Connection, DbError, ExecEvent};
use crate::dump::{DumpOptions, DumpSummary};
use crate::import::run::{Importer, Prescan, Step};
use crate::import::{ImportOptions, input};
use crate::output::file::FileOut;
use crate::output::{self, OutputOptions, TableFormat};
use crate::progress::{Failure, Hint, Outcome, OutcomeKind, Progress, Surface, TransferKind};
use crate::repl::progress::Rate;
use crate::repl::prompt::human_duration;

pub enum Work {
    /// Runs `sql` (after `setup`, e.g. a search_path) and streams its rows into the file.
    Export { spec: ConnSpec, setup: Option<String>, sql: String, opts: OutputOptions, header: bool },
    Dump { spec: ConnSpec, opts: DumpOptions },
    /// Runs the script at `JobSpec::path` on a connection of its own.
    Import { spec: ConnSpec, scan: Prescan, opts: ImportOptions },
}

pub struct JobSpec {
    pub work: Work,
    pub path: PathBuf,
    /// What is transferred, for the status bar: `public.orders`, `query`, `shop`.
    pub source: String,
    pub rows_estimate: Option<u64>,
}

pub enum JobEvent {
    Progress(Progress),
    /// `size` is the finished file's size on disk (after compression).
    Done { outcome: Box<Outcome>, size: Option<u64> },
}

/// A running export or dump, as the app sees it.
pub struct Job {
    pub id: u64,
    pub progress: Progress,
    pub rate: Option<f64>,
    sampler: Rate,
    cancel: Arc<Notify>,
    pub cancelling: bool,
    pub dry_run: bool,
    /// Highlights the failing statement in the outcome.
    pub backend: Backend,
    /// The connection whose explorer reloads when the job ends: the import ran DDL.
    pub refresh: Option<ConnId>,
}

impl Job {
    pub fn start(rt: &Handle, app: AppSender, id: u64, spec: JobSpec) -> Job {
        let (kind, target, dry_run, backend) = match &spec.work {
            Work::Export { spec: c, .. } => (TransferKind::Export, home_relative(&spec.path), false, c.backend),
            Work::Dump { spec: c, .. } => (TransferKind::Dump, home_relative(&spec.path), false, c.backend),
            Work::Import { spec: c, opts, .. } => (TransferKind::Import, c.label(), opts.dry_run, c.backend),
        };
        let mut progress = Progress::new(kind, spec.source.clone(), target);
        progress.rows_estimate = spec.rows_estimate;
        if kind == TransferKind::Import {
            progress.total_bytes = std::fs::metadata(&spec.path).ok().map(|m| m.len());
        }
        let cancel = Arc::new(Notify::new());
        let first = progress.clone();
        let signal = cancel.clone();
        rt.spawn(async move {
            let report = Reporter { app: app.clone(), id, last: None };
            let task = match kind {
                // the importer reads and decompresses the file synchronously between statements
                TransferKind::Import => tokio::task::spawn_blocking({
                    let first = first.clone();
                    move || Handle::current().block_on(run(spec, first, report, signal))
                }),
                _ => tokio::spawn(run(spec, first.clone(), report, signal)),
            };
            // a panic in the transfer must still end the job, or the status bar would spin forever
            let (outcome, size) = match task.await {
                Ok(done) => done,
                Err(e) => {
                    let state = if kind == TransferKind::Import { "The import stopped; check what it left." } else { "No file was written." };
                    let result = failed(&first.target, format!("internal error: {e}"), None, state);
                    (Outcome { elapsed: first.started.elapsed(), progress: first, result }, None)
                }
            };
            let _ = app.send(super::Event::App(AppEvent::Job { id, event: JobEvent::Done { outcome: Box::new(outcome), size } }));
        });
        Job { id, progress, rate: None, sampler: Rate::default(), cancel, cancelling: false, dry_run, backend, refresh: None }
    }

    pub fn cancel(&mut self) {
        self.cancel.notify_one();
        self.cancelling = true;
    }

    pub fn update(&mut self, p: Progress) {
        self.rate = self.sampler.sample(&p, Instant::now());
        self.progress = p;
    }
}

/// Sends progress to the app at most ten times a second.
struct Reporter {
    app: AppSender,
    id: u64,
    last: Option<Instant>,
}

impl Reporter {
    fn progress(&mut self, p: &Progress) {
        if self.last.is_some_and(|t| t.elapsed() < Duration::from_millis(100)) {
            return;
        }
        self.last = Some(Instant::now());
        let _ = self.app.send(super::Event::App(AppEvent::Job { id: self.id, event: JobEvent::Progress(p.clone()) }));
    }
}

enum Ended {
    Ok(Option<String>),
    Cancelled,
    Failed { message: String, code: Option<String> },
}

impl From<DbError> for Ended {
    fn from(e: DbError) -> Ended {
        Ended::Failed { message: e.message.clone(), code: e.code.clone() }
    }
}

async fn run(spec: JobSpec, mut p: Progress, mut report: Reporter, cancel: Arc<Notify>) -> (Outcome, Option<u64>) {
    if let Work::Import { spec: conn, scan, opts } = spec.work {
        return (import(&conn, &spec.path, scan, opts, p, &mut report, &cancel).await, None);
    }
    let kept = if spec.path.exists() { "The existing file was left as it was." } else { "No file was written." };
    let ended = match FileOut::create(&spec.path, true) {
        Err(e) => Ended::Failed { message: e.to_string(), code: None },
        Ok(mut out) => {
            let ended = match spec.work {
                Work::Export { spec, setup, sql, opts, header } => {
                    export(&spec, setup.as_deref(), &sql, opts, header, &mut out, &mut p, &mut report, &cancel).await
                }
                Work::Dump { spec, opts } => dump(&spec, &opts, &mut out, &mut p, &mut report, &cancel).await,
                Work::Import { .. } => unreachable!("imports return above"),
            };
            p.bytes = out.written();
            match ended {
                Ended::Ok(objects) => match out.finish() {
                    Ok(_) => Ended::Ok(objects),
                    Err(e) => Ended::Failed { message: e.to_string(), code: None },
                },
                other => other,
            }
        }
    };
    let size = matches!(ended, Ended::Ok(_)).then(|| std::fs::metadata(&spec.path).ok().map(|m| m.len())).flatten();
    let result = match ended {
        Ended::Ok(objects) => OutcomeKind::Done { objects, transactions: None },
        Ended::Cancelled => OutcomeKind::Cancelled { state: kept.to_string(), resume_hint: None },
        Ended::Failed { message, code } => failed(&p.target, message, code, kept),
    };
    (Outcome { elapsed: p.started.elapsed(), progress: p, result }, size)
}

fn failed(location: &str, message: String, code: Option<String>, state: &str) -> OutcomeKind {
    OutcomeKind::Failed(Failure {
        location: Some(location.to_string()),
        statement_index: None,
        code,
        message,
        statement: None,
        statement_line: None,
        state: state.to_string(),
        hint: None,
        db_detail: None,
        db_hint: None,
    })
}

#[allow(clippy::too_many_arguments)]
async fn export(
    spec: &ConnSpec,
    setup: Option<&str>,
    sql: &str,
    opts: OutputOptions,
    header: bool,
    out: &mut FileOut,
    p: &mut Progress,
    report: &mut Reporter,
    cancel: &Notify,
) -> Ended {
    let mut conn = tokio::select! {
        c = Connection::connect(spec) => match c {
            Ok(c) => c,
            Err(e) => return e.into(),
        },
        _ = cancel.notified() => return Ended::Cancelled,
    };
    if let Some(sql) = setup
        && let Err(e) = conn.query(sql).await
    {
        return e.into();
    }
    let handle = conn.cancel_handle();
    let keep_header = header || !matches!(opts.format, TableFormat::Csv | TableFormat::Tsv);
    let (tx, mut rx) = mpsc::channel::<ExecEvent>(32);
    let exec = async move {
        let tx = tx;
        conn.execute(sql, &tx).await
    };
    tokio::pin!(exec);
    let mut result = None;
    let mut rx_open = true;
    let mut cancelled = false;
    let mut write_err: Option<std::io::Error> = None;
    let mut stream: Option<output::Stream> = None;
    loop {
        tokio::select! {
            r = &mut exec, if result.is_none() => result = Some(r),
            ev = rx.recv(), if rx_open => match ev {
                None => rx_open = false,
                Some(ExecEvent::Columns(columns)) if write_err.is_none() => {
                    let ended = stream.take().map(output::Stream::close).unwrap_or_default();
                    let (next, head) = output::Stream::open(columns, opts.clone());
                    stream = Some(next);
                    let head = if keep_header { head } else { String::new() };
                    if let Err(e) = out.write_all((ended + &head).as_bytes()) {
                        write_err = Some(e);
                    }
                }
                Some(ExecEvent::Rows(batch)) if write_err.is_none() => {
                    p.rows += batch.len() as u64;
                    let part = stream.as_mut().map(|s| s.rows(&batch)).unwrap_or_default();
                    if let Err(e) = out.write_all(part.as_bytes()) {
                        write_err = Some(e);
                        let _ = handle.cancel().await;
                    }
                    p.bytes = out.written();
                    report.progress(p);
                }
                Some(_) => {}
            },
            _ = cancel.notified(), if !cancelled => {
                cancelled = true;
                let _ = handle.cancel().await;
            }
        }
        if result.is_some() && !rx_open {
            break;
        }
    }
    if write_err.is_none()
        && let Some(s) = stream
        && let Err(e) = out.write_all(s.close().as_bytes())
    {
        write_err = Some(e);
    }
    match (cancelled, write_err, result) {
        (true, _, _) => Ended::Cancelled,
        (_, Some(e), _) => Ended::Failed { message: e.to_string(), code: None },
        (_, None, Some(Err(e))) => e.into(),
        _ => Ended::Ok(None),
    }
}

async fn dump(spec: &ConnSpec, opts: &DumpOptions, out: &mut FileOut, p: &mut Progress, report: &mut Reporter, cancel: &Notify) -> Ended {
    let mut on = |object: &str, rows: u64| {
        p.current = Some(object.to_string());
        p.rows = rows;
        report.progress(p);
    };
    // dropping the dump closes its connection, which ends the server's snapshot
    let r = tokio::select! {
        r = crate::dump::dump(spec, out, opts, &mut on) => r,
        _ = cancel.notified() => return Ended::Cancelled,
    };
    match r {
        Ok(summary) => {
            p.rows = summary.rows;
            p.current = None;
            Ended::Ok(objects(&summary))
        }
        Err(e) => e.into(),
    }
}

async fn import(spec: &ConnSpec, path: &Path, scan: Prescan, opts: ImportOptions, p: Progress, report: &mut Reporter, cancel: &Notify) -> Outcome {
    let stopped = |p: Progress, result: OutcomeKind| Outcome { elapsed: p.started.elapsed(), progress: p, result };
    let mut conn = tokio::select! {
        c = Connection::connect(spec) => match c {
            Ok(c) => c,
            Err(e) => {
                let result = failed(&spec.label(), e.message, e.code, "Nothing was executed.");
                return stopped(p, result);
            }
        },
        _ = cancel.notified() => return stopped(p, OutcomeKind::Cancelled { state: "Nothing was executed.".into(), resume_hint: None }),
    };
    let script = match input::open(path) {
        Ok(i) => i,
        Err(e) => {
            let result = failed(&p.source, e.to_string(), None, "Nothing was executed.");
            return stopped(p, result);
        }
    };
    let mut importer = Importer::new(script, Some(scan), spec.backend, ";", spec.label(), opts);
    loop {
        let handle = conn.cancel_handle();
        let (step, interrupted) = {
            let step = importer.step(&mut conn);
            tokio::pin!(step);
            tokio::select! {
                s = &mut step => (s, false),
                _ = cancel.notified() => {
                    let _ = handle.cancel().await;
                    (step.await, true)
                }
            }
        };
        report.progress(&importer.progress());
        match step {
            Step::Finished(o) => return *o,
            _ if interrupted => return importer.abort(&mut conn).await,
            Step::Running => {}
            Step::Meta { text, .. } if super::import::harmless(&text) => {}
            Step::Meta { text, line } => {
                let o = importer.abort(&mut conn).await;
                return client_command(o, &text, line);
            }
        }
    }
}

/// The script reached a client command (`\c`, `\set`) the TUI has no session to run.
fn client_command(o: Outcome, text: &str, line: u64) -> Outcome {
    let state = match o.result {
        OutcomeKind::Cancelled { state, .. } => state,
        OutcomeKind::Failed(f) => f.state,
        OutcomeKind::Done { .. } => String::new(),
    };
    let command = text.split_whitespace().next().unwrap_or(text);
    let failure = Failure {
        location: Some(format!("{}:{line}", o.progress.source)),
        statement_index: None,
        code: None,
        message: format!("client command {command} at line {line} isn't supported in the TUI; run this file with \\i in the REPL"),
        statement: Some(text.to_string()),
        statement_line: Some(line),
        state,
        hint: None,
        db_detail: None,
        db_hint: None,
    };
    Outcome { result: OutcomeKind::Failed(failure), ..o }
}

fn objects(s: &DumpSummary) -> Option<String> {
    let mut parts = Vec::new();
    for (n, one) in [(s.tables, "table"), (s.views, "view"), (s.other_objects, "other object")] {
        if n > 0 {
            parts.push(format!("{n} {one}{}", if n == 1 { "" } else { "s" }));
        }
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// `~/exports/orders.csv` for a path under the home directory.
pub fn home_relative(path: &Path) -> String {
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    match dirs::home_dir().and_then(|h| abs.strip_prefix(&h).ok().map(Path::to_path_buf)) {
        Some(rest) => format!("~/{}", rest.display()),
        None => abs.display().to_string(),
    }
}

/// What the status bar shows for a running job.
#[derive(Debug, PartialEq)]
pub struct Status {
    /// `Exporting public.orders`, `Cancelling dump of shop`.
    pub head: String,
    /// Done so far against the estimated total, below 1 until the job ends.
    pub fraction: Option<f64>,
    /// `1.3M rows`, `380k rows/s`, the object being written.
    pub facts: Vec<String>,
}

pub fn status(job: &Job) -> Status {
    let p = &job.progress;
    if p.kind == TransferKind::Import {
        return import_status(job);
    }
    let head = match (job.cancelling, p.kind) {
        (true, kind) => format!("Cancelling {} of {}", noun(kind).to_lowercase(), p.source),
        (_, TransferKind::Export) => format!("Exporting {}", p.source),
        (_, TransferKind::Dump) => format!("Dumping {}", p.source),
        (_, TransferKind::Import) => format!("Importing {}", p.source),
    };
    let fraction = p.rows_estimate.filter(|t| *t > 0).map(|t| (p.rows as f64 / t as f64).min(0.99));
    let mut facts = vec![rows(p.rows)];
    if let Some(r) = job.rate.filter(|r| *r >= 1.0) {
        facts.push(format!("{} rows/s", compact_count(r as i64)));
    }
    if let Some(c) = p.current.as_deref().filter(|c| !c.is_empty() && *c != p.source) {
        facts.push(c.to_string());
    }
    Status { head, fraction, facts }
}

/// `Importing shop.sql.gz  ━━━━╸━━━━━ 46% · 1.2M rows · 2,048 statements · public.orders · 12.4 MB/s`:
/// the bar follows the bytes read, which is all that is known of the total.
fn import_status(job: &Job) -> Status {
    let p = &job.progress;
    let head = match (job.cancelling, job.dry_run) {
        (true, _) => format!("Cancelling import of {}", p.source),
        (false, true) => format!("Dry run of {}", p.source),
        (false, false) => format!("Importing {}", p.source),
    };
    let fraction = p.total_bytes.filter(|t| *t > 0).map(|t| (p.bytes as f64 / t as f64).min(0.99));
    let mut facts = Vec::new();
    if !job.dry_run {
        facts.push(rows(p.rows));
    }
    facts.push(statements(p.statements));
    if p.errors > 0 {
        facts.push(format!("{} skipped", super::import::grouped(p.errors)));
    }
    facts.extend(p.current.clone().filter(|c| !c.is_empty()));
    if let Some(r) = job.rate.filter(|r| *r >= 1.0) {
        facts.push(format!("{}/s", bytes(r as u64)));
    }
    Status { head, fraction, facts }
}

/// The toast for a finished job.
pub fn notice(o: &Outcome, size: Option<u64>) -> (Level, String) {
    let p = &o.progress;
    let what = noun(p.kind);
    if p.kind == TransferKind::Import {
        return import_notice(o);
    }
    match &o.result {
        OutcomeKind::Done { objects, .. } => {
            let done = match p.kind {
                TransferKind::Dump => "Dumped",
                TransferKind::Import => "Imported",
                TransferKind::Export => "Exported",
            };
            let mut facts = vec![rows(p.rows)];
            facts.extend(objects.clone().filter(|_| p.kind == TransferKind::Dump));
            facts.extend(size.map(bytes));
            facts.push(human_duration(o.elapsed));
            (Level::Success, format!("{done} {} → {}", facts.join(" · "), p.target))
        }
        OutcomeKind::Cancelled { state, .. } => (Level::Warning, format!("{what} cancelled. {state}")),
        OutcomeKind::Failed(f) => {
            let code = f.code.as_deref().map(|c| format!(" [{c}]")).unwrap_or_default();
            (Level::Error, format!("{what} failed{code}: {} {}", f.message.trim(), f.state))
        }
    }
}

fn import_notice(o: &Outcome) -> (Level, String) {
    let p = &o.progress;
    match &o.result {
        OutcomeKind::Done { objects, .. } => {
            let mut facts = vec![rows(p.rows)];
            if p.errors > 0 {
                facts.push(format!("{} skipped", super::import::grouped(p.errors)));
            }
            facts.extend(objects.clone());
            facts.push(human_duration(o.elapsed));
            let level = if p.errors > 0 { Level::Warning } else { Level::Success };
            (level, format!("Imported {} → {}", facts.join(" · "), p.target))
        }
        OutcomeKind::Cancelled { state, .. } => (Level::Warning, format!("Import cancelled. {state}")),
        OutcomeKind::Failed(f) => {
            let at = f.location.as_deref().map(|l| format!(" at {l}")).unwrap_or_default();
            let code = f.code.as_deref().map(|c| format!(" [{c}]")).unwrap_or_default();
            (Level::Error, format!("Import failed{at}{code}: {} {}", f.message.trim(), f.state))
        }
    }
}

/// A dry run's toast: the statements it found by kind and how they would commit.
pub fn dry_run_notice(o: &Outcome) -> (Level, String) {
    match &o.result {
        OutcomeKind::Done { objects, transactions } => {
            let kinds = objects.clone().unwrap_or_default();
            let plan = transactions.as_deref().unwrap_or_default().trim_start_matches("dry run: ");
            (Level::Info, format!("Dry run of {}: {} · {kinds} · {plan}", o.progress.source, statements(o.progress.statements)))
        }
        _ => import_notice(o),
    }
}

/// The whole outcome, in the REPL's words, for the Messages pane: the toast only has room for its start.
pub fn details(o: &Outcome, size: Option<u64>, backend: Backend) -> (MessageKind, Vec<Vec<(Tone, String)>>) {
    let p = &o.progress;
    let indent = |tone, text: &str| vec![(Tone::Text, "  ".to_string()), (tone, text.to_string())];
    let hint = |h: &str| vec![(Tone::Text, "  ".to_string()), (Tone::Info, "hint: ".to_string()), (Tone::Text, h.to_string())];
    let next = |h: &Hint| hint(&h.text(Surface::Tui));
    let took = human_duration(o.elapsed);
    match &o.result {
        OutcomeKind::Done { objects, transactions } => {
            let head = match p.kind {
                TransferKind::Import => format!("Imported {} into {}", p.source, p.target),
                TransferKind::Export => format!("Exported {} to {}", p.source, p.target),
                TransferKind::Dump => format!("Dumped {} to {}", p.source, p.target),
            };
            let mut facts: Vec<String> = objects.iter().cloned().collect();
            facts.extend(work(p, size));
            facts.extend(transactions.iter().cloned());
            let mut line = indent(Tone::Muted, &facts.join(" · "));
            if p.errors > 0 {
                line.push((Tone::Muted, " · ".into()));
                line.push((Tone::Warning, format!("{} skipped", counted(p.errors, "error"))));
            }
            let kind = if p.errors > 0 { MessageKind::Notice } else { MessageKind::Ok };
            (kind, vec![vec![(Tone::Text, head), (Tone::Muted, format!(" in {took}"))], line])
        }
        OutcomeKind::Cancelled { state, resume_hint } => {
            let mut lines = vec![
                vec![(Tone::Text, format!("{} cancelled", noun(p.kind))), (Tone::Muted, format!(" after {took}"))],
                indent(Tone::Muted, &work(p, None).join(" · ")),
                indent(Tone::Text, state),
            ];
            lines.extend(resume_hint.as_ref().map(next));
            (MessageKind::Notice, lines)
        }
        OutcomeKind::Failed(f) => {
            let mut head = vec![(Tone::Error, match (p.kind, &f.location, f.statement_index) {
                (TransferKind::Import, Some(at), _) => format!("Import failed at {at}"),
                (TransferKind::Import, None, Some(n)) => format!("Import failed at statement {}", super::import::grouped(n)),
                (TransferKind::Import, None, None) => "Import failed".to_string(),
                (kind, _, _) => format!("{} of {} to {} failed", noun(kind), p.source, p.target),
            })];
            if let (TransferKind::Import, Some(_), Some(n)) = (p.kind, &f.location, f.statement_index) {
                head.push((Tone::Muted, format!(" (statement {})", super::import::grouped(n))));
            }
            let code = f.code.as_ref().map_or("ERROR".to_string(), |c| format!("ERROR {c}"));
            let mut message = f.message.trim().lines();
            let mut lines = vec![head, vec![(Tone::Text, "  ".into()), (Tone::Error, format!("{code}  {}", message.next().unwrap_or_default()))]];
            lines.extend(message.map(|l| indent(Tone::Error, l)));
            if let Some(d) = &f.db_detail {
                lines.push(vec![(Tone::Text, "  ".into()), (Tone::Muted, "detail: ".into()), (Tone::Text, d.clone())]);
            }
            if let Some(h) = &f.db_hint {
                lines.push(hint(h));
            }
            if let Some(sql) = &f.statement {
                let first = f.statement_line;
                let last = first.map_or(0, |n| n + sql.lines().count().saturating_sub(1) as u64);
                let w = last.to_string().len().max(4);
                for (i, line) in sql.lines().enumerate() {
                    let no = first.map_or(String::new(), |n| (n + i as u64).to_string());
                    lines.push(vec![(Tone::Muted, format!("  {no:>w$} {} ", crate::icons::glyph("│"))), (Tone::Sql(backend), line.to_string())]);
                }
            }
            if !f.state.is_empty() {
                lines.push(indent(Tone::Text, &f.state));
            }
            lines.extend(f.hint.as_ref().map(next));
            (MessageKind::Error, lines)
        }
    }
}

/// The title, as the dialog that started it had, of an outcome the user has to read: a failure,
/// or a cancel that left work to resume.
pub fn needs_reading(o: &Outcome) -> Option<String> {
    let p = &o.progress;
    match &o.result {
        OutcomeKind::Failed(_) | OutcomeKind::Cancelled { resume_hint: Some(_), .. } => Some(match p.kind {
            TransferKind::Import => format!("Import into {}", p.target),
            kind => format!("{} {}", noun(kind), p.source),
        }),
        _ => None,
    }
}

/// How much was done: rows and statements for an import, rows and the file's size otherwise.
fn work(p: &Progress, size: Option<u64>) -> [String; 2] {
    match p.kind {
        TransferKind::Import => [counted(p.rows, "row"), counted(p.statements, "statement")],
        _ => [counted(p.rows, "row"), bytes(size.unwrap_or(p.bytes))],
    }
}

fn counted(n: u64, one: &str) -> String {
    format!("{} {one}{}", super::import::grouped(n), if n == 1 { "" } else { "s" })
}

fn statements(n: u64) -> String {
    format!("{} statement{}", super::import::grouped(n), if n == 1 { "" } else { "s" })
}

fn noun(kind: TransferKind) -> &'static str {
    match kind {
        TransferKind::Import => "Import",
        TransferKind::Export => "Export",
        TransferKind::Dump => "Dump",
    }
}

fn rows(n: u64) -> String {
    let count = match n {
        1_000..10_000 => format!("{},{:03}", n / 1000, n % 1000),
        _ => compact_count(n as i64),
    };
    format!("{count} row{}", if n == 1 { "" } else { "s" })
}

pub(super) fn bytes(n: u64) -> String {
    let mut scale = 1u64;
    for unit in ["B", "kB", "MB", "GB"] {
        if n < scale * 1024 {
            return if scale == 1 { format!("{n} B") } else { format!("{:.1} {unit}", n as f64 / scale as f64) };
        }
        scale *= 1024;
    }
    format!("{:.1} TB", n as f64 / scale as f64)
}


#[cfg(test)]
mod tests {
    use super::*;

    fn job(kind: TransferKind) -> Job {
        let mut progress = Progress::new(kind, "public.orders", "~/orders.csv.gz");
        progress.rows_estimate = Some(2_400_000);
        Job { id: 1, progress, rate: None, sampler: Rate::default(), cancel: Arc::new(Notify::new()), cancelling: false, dry_run: false, backend: Backend::Postgres, refresh: None }
    }

    #[test]
    fn status_shows_what_runs_how_far_and_how_fast() {
        let mut j = job(TransferKind::Export);
        j.progress.rows = 1_300_000;
        j.rate = Some(380_000.0);
        let s = status(&j);
        assert_eq!(s.head, "Exporting public.orders");
        assert!((s.fraction.unwrap() - 1.3 / 2.4).abs() < 1e-9);
        assert_eq!(s.facts, vec!["1.3M rows".to_string(), "380k rows/s".to_string()]);
    }

    /// An estimate is only an estimate: the bar must not read 100% while rows are still coming.
    #[test]
    fn an_estimate_never_shows_finished() {
        let mut j = job(TransferKind::Export);
        j.progress.rows = 3_000_000;
        assert_eq!(status(&j).fraction, Some(0.99));
        j.progress.rows_estimate = None;
        assert_eq!(status(&j).fraction, None);
    }

    #[test]
    fn a_dump_names_the_table_it_is_on_and_cancelling_says_so() {
        let mut j = job(TransferKind::Dump);
        j.progress.source = "shop".into();
        j.progress.current = Some("public.orders".into());
        assert!(status(&j).facts.contains(&"public.orders".to_string()));
        j.cancelling = true;
        assert_eq!(status(&j).head, "Cancelling dump of shop");
    }

    fn outcome(kind: TransferKind, result: OutcomeKind) -> Outcome {
        let mut progress = Progress::new(kind, "public.orders", "~/orders.csv.gz");
        progress.rows = 2_400;
        Outcome { progress, elapsed: Duration::from_millis(1_250), result }
    }

    #[test]
    fn success_notice_names_rows_size_time_and_the_file() {
        let o = outcome(TransferKind::Export, OutcomeKind::Done { objects: None, transactions: None });
        let (level, text) = notice(&o, Some(86_016));
        assert_eq!(level, Level::Success);
        assert_eq!(text, "Exported 2,400 rows · 84.0 kB · 1.25 s → ~/orders.csv.gz");
    }

    #[test]
    fn a_dump_notice_counts_its_objects() {
        let o = outcome(TransferKind::Dump, OutcomeKind::Done { objects: Some("3 tables · 1 view".into()), transactions: None });
        assert_eq!(notice(&o, Some(10)).1, "Dumped 2,400 rows · 3 tables · 1 view · 10 B · 1.25 s → ~/orders.csv.gz");
    }

    #[test]
    fn failure_and_cancel_notices_say_what_happened_to_the_file() {
        let f = outcome(TransferKind::Export, failed("~/o.csv", "relation \"x\" does not exist".into(), Some("42P01".into()), "No file was written."));
        assert_eq!(notice(&f, None), (Level::Error, "Export failed [42P01]: relation \"x\" does not exist No file was written.".into()));
        let c = outcome(TransferKind::Dump, OutcomeKind::Cancelled { state: "No file was written.".into(), resume_hint: None });
        assert_eq!(notice(&c, None), (Level::Warning, "Dump cancelled. No file was written.".into()));
    }

    fn import_job() -> Job {
        let mut j = job(TransferKind::Import);
        j.progress.source = "shop.sql.gz".into();
        j.progress.target = "postgres@local/shop".into();
        j.progress.rows_estimate = None;
        j.progress.total_bytes = Some(1000);
        j.progress.bytes = 460;
        j.progress.rows = 1_200_000;
        j.progress.statements = 2048;
        j.progress.current = Some("public.orders".into());
        j
    }

    /// An import only knows how much of the file it has read, so the bar follows the bytes.
    #[test]
    fn import_status_shows_bytes_read_rows_statements_and_the_table() {
        let mut j = import_job();
        j.rate = Some(13_002_342.0);
        let s = status(&j);
        assert_eq!(s.head, "Importing shop.sql.gz");
        assert!((s.fraction.unwrap() - 0.46).abs() < 1e-9);
        assert_eq!(s.facts, ["1.2M rows", "2,048 statements", "public.orders", "12.4 MB/s"].map(String::from).to_vec());
        j.progress.bytes = 1000;
        assert_eq!(status(&j).fraction, Some(0.99), "full only once it has finished");
        j.progress.errors = 3;
        assert!(status(&j).facts.contains(&"3 skipped".to_string()));
        j.cancelling = true;
        assert_eq!(status(&j).head, "Cancelling import of shop.sql.gz");
    }

    #[test]
    fn a_dry_run_says_so_and_counts_no_rows() {
        let mut j = import_job();
        j.dry_run = true;
        let s = status(&j);
        assert_eq!(s.head, "Dry run of shop.sql.gz");
        assert_eq!(s.facts[0], "2,048 statements");
    }

    fn import_outcome(result: OutcomeKind) -> Outcome {
        let mut progress = Progress::new(TransferKind::Import, "shop.sql.gz", "postgres@local/shop");
        progress.rows = 2_400;
        progress.statements = 12;
        Outcome { progress, elapsed: Duration::from_millis(1_250), result }
    }

    #[test]
    fn import_notices_name_where_it_failed_and_what_the_database_holds() {
        let done = import_outcome(OutcomeKind::Done { objects: Some("3 tables".into()), transactions: Some("1 transaction".into()) });
        assert_eq!(notice(&done, None), (Level::Success, "Imported 2,400 rows · 3 tables · 1.25 s → postgres@local/shop".into()));
        let f = Failure {
            location: Some("shop.sql.gz:23".into()),
            statement_index: Some(4),
            code: Some("42P01".into()),
            message: "relation \"x\" does not exist".into(),
            statement: None,
            statement_line: Some(23),
            state: "Rolled back — nothing changed.".into(),
            hint: None,
            db_detail: None,
            db_hint: None,
        };
        let failed = import_outcome(OutcomeKind::Failed(f));
        assert_eq!(
            notice(&failed, None),
            (Level::Error, "Import failed at shop.sql.gz:23 [42P01]: relation \"x\" does not exist Rolled back — nothing changed.".into())
        );
        let cancelled = import_outcome(OutcomeKind::Cancelled { state: "Rolled back — nothing changed.".into(), resume_hint: None });
        assert_eq!(notice(&cancelled, None), (Level::Warning, "Import cancelled. Rolled back — nothing changed.".into()));
    }

    #[test]
    fn skipped_statements_make_the_import_notice_a_warning() {
        let mut o = import_outcome(OutcomeKind::Done { objects: None, transactions: Some("1 transaction · failed at line 9".into()) });
        o.progress.errors = 1;
        assert_eq!(notice(&o, None), (Level::Warning, "Imported 2,400 rows · 1 skipped · 1.25 s → postgres@local/shop".into()));
    }

    #[test]
    fn a_dry_run_notice_counts_statements_by_kind() {
        let o = import_outcome(OutcomeKind::Done { objects: Some("10 INSERT · 2 CREATE".into()), transactions: Some("dry run: would run as 1 transaction".into()) });
        assert_eq!(dry_run_notice(&o), (Level::Info, "Dry run of shop.sql.gz: 12 statements · 10 INSERT · 2 CREATE · would run as 1 transaction".into()));
    }

    /// `\c` mid-script would need the REPL's session; the import stops there and says why.
    #[test]
    fn a_client_command_becomes_a_failure_that_keeps_the_rollback_state() {
        let aborted = import_outcome(OutcomeKind::Cancelled { state: "Rolled back — nothing changed.".into(), resume_hint: None });
        let o = client_command(aborted, "\\c other", 40);
        let OutcomeKind::Failed(f) = &o.result else { panic!("expected a failure") };
        assert_eq!(f.location.as_deref(), Some("shop.sql.gz:40"));
        assert_eq!(f.state, "Rolled back — nothing changed.");
        assert!(f.message.starts_with("client command \\c at line 40 isn't supported in the TUI"), "{}", f.message);
    }

    #[test]
    fn dump_objects_skip_what_is_absent() {
        let s = DumpSummary { tables: 2, views: 0, other_objects: 1, rows: 9 };
        assert_eq!(objects(&s).as_deref(), Some("2 tables · 1 other object"));
        assert_eq!(objects(&DumpSummary::default()), None);
    }

    /// A job finishing in milliseconds must not read "0.0s", as if it had done nothing.
    #[test]
    fn a_fast_job_says_how_fast() {
        let mut o = outcome(TransferKind::Export, OutcomeKind::Done { objects: None, transactions: None });
        o.elapsed = Duration::from_micros(3_200);
        assert_eq!(notice(&o, Some(10)).1, "Exported 2,400 rows · 10 B · 3.2 ms → ~/orders.csv.gz");
    }

    fn import_failure() -> Outcome {
        import_outcome(OutcomeKind::Failed(Failure {
            location: Some("shop_clean.sql:3".into()),
            statement_index: Some(2),
            code: Some("2BP01".into()),
            message: "cannot drop table customers because other objects depend on it".into(),
            statement: Some("DROP TABLE customers".into()),
            statement_line: Some(3),
            state: "Rolled back — nothing changed.".into(),
            hint: Some(Hint::SkipFailing),
            db_detail: Some("constraint orders_customer_fkey on table orders depends on table customers".into()),
            db_hint: Some("Use DROP ... CASCADE to drop the dependent objects too.".into()),
        }))
    }

    /// The toast is cut at 70 columns; the details keep the cause, the statement, the state and the hint.
    #[test]
    fn failure_details_keep_everything_the_toast_cuts() {
        let (kind, lines) = details(&import_failure(), None, Backend::Postgres);
        assert!(matches!(kind, MessageKind::Error));
        assert_eq!(
            super::super::tabs::plain(&lines),
            [
                "Import failed at shop_clean.sql:3 (statement 2)",
                "  ERROR 2BP01  cannot drop table customers because other objects depend on it",
                "  detail: constraint orders_customer_fkey on table orders depends on table customers",
                "  hint: Use DROP ... CASCADE to drop the dependent objects too.",
                &format!("     3 {} DROP TABLE customers", crate::icons::glyph("│")),
                "  Rolled back — nothing changed.",
                "  hint: Fix it and import again, or set On error to skip and count.",
            ]
            .join("\n")
        );
        assert!(lines[4].contains(&(Tone::Sql(Backend::Postgres), "DROP TABLE customers".into())), "the statement is highlighted as SQL");
        assert_eq!(needs_reading(&import_failure()).as_deref(), Some("Import into postgres@local/shop"));
    }

    #[test]
    fn an_export_failure_names_what_it_wrote_where() {
        let f = outcome(TransferKind::Export, failed("~/orders.csv.gz", "disk full".into(), None, "No file was written."));
        let (_, lines) = details(&f, None, Backend::Postgres);
        assert_eq!(super::super::tabs::plain(&lines), "Export of public.orders to ~/orders.csv.gz failed\n  ERROR  disk full\n  No file was written.");
        assert_eq!(needs_reading(&f).as_deref(), Some("Export public.orders"));
    }

    #[test]
    fn success_details_count_the_work_and_name_the_file_and_time() {
        let o = outcome(TransferKind::Export, OutcomeKind::Done { objects: None, transactions: None });
        let (kind, lines) = details(&o, Some(86_016), Backend::Postgres);
        assert!(matches!(kind, MessageKind::Ok));
        assert_eq!(super::super::tabs::plain(&lines), "Exported public.orders to ~/orders.csv.gz in 1.25 s\n  2,400 rows · 84.0 kB");
        assert_eq!(needs_reading(&o), None, "a success never interrupts");
        let mut i = import_outcome(OutcomeKind::Done { objects: Some("3 tables".into()), transactions: Some("1 transaction".into()) });
        i.progress.errors = 2;
        let (kind, lines) = details(&i, None, Backend::Postgres);
        assert!(matches!(kind, MessageKind::Notice), "skipped statements are worth a second look");
        assert_eq!(
            super::super::tabs::plain(&lines),
            "Imported shop.sql.gz into postgres@local/shop in 1.25 s\n  3 tables · 2,400 rows · 12 statements · 1 transaction · 2 errors skipped"
        );
    }

    /// A cancel that kept committed work says how to resume; one that kept nothing has nothing to act on.
    #[test]
    fn cancel_details_give_the_state_and_the_resume_hint() {
        let kept = OutcomeKind::Cancelled { state: "2 statements before line 9 committed.".into(), resume_hint: Some(Hint::ResumeFrom(9)) };
        let o = import_outcome(kept);
        let (kind, lines) = details(&o, None, Backend::Postgres);
        assert!(matches!(kind, MessageKind::Notice));
        assert_eq!(
            super::super::tabs::plain(&lines),
            "Import cancelled after 1.25 s\n  2,400 rows · 12 statements\n  2 statements before line 9 committed.\n  hint: Statements before line 9 are committed; import again from a file that starts there."
        );
        assert!(needs_reading(&o).is_some());
        let dump = outcome(TransferKind::Dump, OutcomeKind::Cancelled { state: "No file was written.".into(), resume_hint: None });
        assert_eq!(super::super::tabs::plain(&details(&dump, None, Backend::Postgres).1), "Dump cancelled after 1.25 s\n  2,400 rows · 0 B\n  No file was written.");
        assert_eq!(needs_reading(&dump), None);
    }
}
