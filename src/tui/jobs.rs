use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::runtime::Handle;
use tokio::sync::{Notify, mpsc};

use super::app::Level;
use super::sidebar::compact_count;
use super::worker::{AppEvent, AppSender};
use crate::conn::ConnSpec;
use crate::db::{Connection, DbError, ExecEvent};
use crate::dump::{DumpOptions, DumpSummary};
use crate::output::file::FileOut;
use crate::output::{self, OutputOptions, TableFormat};
use crate::progress::{Failure, Outcome, OutcomeKind, Progress, TransferKind};
use crate::repl::progress::Rate;

pub enum Work {
    /// Runs `sql` (after `setup`, e.g. a search_path) and streams its rows into the file.
    Export { spec: ConnSpec, setup: Option<String>, sql: String, opts: OutputOptions, header: bool },
    Dump { spec: ConnSpec, opts: DumpOptions },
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
}

impl Job {
    pub fn start(rt: &Handle, app: AppSender, id: u64, spec: JobSpec) -> Job {
        let kind = match spec.work {
            Work::Export { .. } => TransferKind::Export,
            Work::Dump { .. } => TransferKind::Dump,
        };
        let mut progress = Progress::new(kind, spec.source.clone(), home_relative(&spec.path));
        progress.rows_estimate = spec.rows_estimate;
        let cancel = Arc::new(Notify::new());
        let first = progress.clone();
        let signal = cancel.clone();
        rt.spawn(async move {
            let report = Reporter { app: app.clone(), id, last: None };
            // a panic in the transfer must still end the job, or the status bar would spin forever
            let (outcome, size) = match tokio::spawn(run(spec, first.clone(), report, signal)).await {
                Ok(done) => done,
                Err(e) => {
                    let result = failed(&first.target, format!("internal error: {e}"), None, "No file was written.");
                    (Outcome { elapsed: first.started.elapsed(), progress: first, result }, None)
                }
            };
            let _ = app.send(super::Event::App(AppEvent::Job { id, event: JobEvent::Done { outcome: Box::new(outcome), size } }));
        });
        Job { id, progress, rate: None, sampler: Rate::default(), cancel, cancelling: false }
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
    let kept = if spec.path.exists() { "The existing file was left as it was." } else { "No file was written." };
    let ended = match FileOut::create(&spec.path, true) {
        Err(e) => Ended::Failed { message: e.to_string(), code: None },
        Ok(mut out) => {
            let ended = match spec.work {
                Work::Export { spec, setup, sql, opts, header } => {
                    export(&spec, setup.as_deref(), &sql, opts, header, &mut out, &mut p, &mut report, &cancel).await
                }
                Work::Dump { spec, opts } => dump(&spec, &opts, &mut out, &mut p, &mut report, &cancel).await,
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

/// The toast for a finished job.
pub fn notice(o: &Outcome, size: Option<u64>) -> (Level, String) {
    let p = &o.progress;
    let what = noun(p.kind);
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
            facts.push(seconds(o.elapsed));
            (Level::Success, format!("{done} {} → {}", facts.join(" · "), p.target))
        }
        OutcomeKind::Cancelled { state, .. } => (Level::Warning, format!("{what} cancelled. {state}")),
        OutcomeKind::Failed(f) => {
            let code = f.code.as_deref().map(|c| format!(" [{c}]")).unwrap_or_default();
            (Level::Error, format!("{what} failed{code}: {} {}", f.message.trim(), f.state))
        }
    }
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

fn bytes(n: u64) -> String {
    let mut scale = 1u64;
    for unit in ["B", "kB", "MB", "GB"] {
        if n < scale * 1024 {
            return if scale == 1 { format!("{n} B") } else { format!("{:.1} {unit}", n as f64 / scale as f64) };
        }
        scale *= 1024;
    }
    format!("{:.1} TB", n as f64 / scale as f64)
}

fn seconds(d: Duration) -> String {
    let s = d.as_secs_f64();
    if s < 60.0 { format!("{s:.1}s") } else { format!("{}m {:02}s", d.as_secs() / 60, d.as_secs() % 60) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(kind: TransferKind) -> Job {
        let mut progress = Progress::new(kind, "public.orders", "~/orders.csv.gz");
        progress.rows_estimate = Some(2_400_000);
        Job { id: 1, progress, rate: None, sampler: Rate::default(), cancel: Arc::new(Notify::new()), cancelling: false }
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
        assert_eq!(text, "Exported 2,400 rows · 84.0 kB · 1.2s → ~/orders.csv.gz");
    }

    #[test]
    fn a_dump_notice_counts_its_objects() {
        let o = outcome(TransferKind::Dump, OutcomeKind::Done { objects: Some("3 tables · 1 view".into()), transactions: None });
        assert_eq!(notice(&o, Some(10)).1, "Dumped 2,400 rows · 3 tables · 1 view · 10 B · 1.2s → ~/orders.csv.gz");
    }

    #[test]
    fn failure_and_cancel_notices_say_what_happened_to_the_file() {
        let f = outcome(TransferKind::Export, failed("~/o.csv", "relation \"x\" does not exist".into(), Some("42P01".into()), "No file was written."));
        assert_eq!(notice(&f, None), (Level::Error, "Export failed [42P01]: relation \"x\" does not exist No file was written.".into()));
        let c = outcome(TransferKind::Dump, OutcomeKind::Cancelled { state: "No file was written.".into(), resume_hint: None });
        assert_eq!(notice(&c, None), (Level::Warning, "Dump cancelled. No file was written.".into()));
    }

    #[test]
    fn dump_objects_skip_what_is_absent() {
        let s = DumpSummary { tables: 2, views: 0, other_objects: 1, rows: 9 };
        assert_eq!(objects(&s).as_deref(), Some("2 tables · 1 other object"));
        assert_eq!(objects(&DumpSummary::default()), None);
    }
}
