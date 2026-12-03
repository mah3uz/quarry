use std::collections::HashSet;
use std::io::{self, BufRead, BufReader, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use bytes::Bytes;
use tokio::sync::mpsc;
use tokio_postgres::types::Type;

use super::progress::{ProgressView, render_outcome};
use super::session::{Session, format_error, terminal_width};
use crate::db::postgres::PgConn;
use crate::db::{Backend, DbError, DbResult};
use crate::dump::{DumpOptions, DumpSummary};
use crate::output::file::FileOut;
use crate::progress::{Failure, Outcome, OutcomeKind, Progress, Surface, TransferKind};
use crate::special::transfer::{CopyArgs, CopyDirection, CopyFile, DumpArgs};

const CHUNK: usize = 64 * 1024;

/// Counts what passes through, so progress can read the size while the writer is borrowed.
struct Tally<W> {
    inner: W,
    bytes: Arc<AtomicU64>,
}

impl<W: Write> Write for Tally<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.bytes.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

enum Ended {
    Done(Option<String>),
    Cancelled,
    Failed { message: String, code: Option<String> },
}

impl Session {
    /// `\dump` and `--dump`; false when it did not complete.
    pub fn dump_cmd(&mut self, a: &DumpArgs) -> bool {
        let started = Instant::now();
        let to_stdout = a.path.as_deref() == Some("-");
        let dest = (!to_stdout).then(|| PathBuf::from(a.path.clone().unwrap_or_else(|| self.default_dump_name())));
        let mut file = None;
        let mut stdout = to_stdout.then(|| io::BufWriter::with_capacity(CHUNK, io::stdout()));
        if let Some(dest) = &dest {
            if dest.is_file() && !a.overwrite && !self.confirm_overwrite(dest) {
                self.transfer_fail(&format!("{} already exists (use -o to overwrite it)", dest.display()));
                return false;
            }
            match FileOut::create(dest, true) {
                Ok(f) => file = Some(f),
                Err(e) => {
                    self.transfer_fail(&format!("{}: {e}", dest.display()));
                    return false;
                }
            }
        }
        let target = dest.as_ref().map_or_else(|| "stdout".to_string(), |d| d.display().to_string());
        let source = self.spec.display_url();
        let view = ProgressView::start(Progress::new(TransferKind::Dump, source, target.clone()), self.palette.clone());
        let mut opts = DumpOptions { tables: a.tables.clone(), schema_only: a.schema_only, data_only: a.data_only, ..DumpOptions::default() };
        if let Some(n) = a.rows_per_insert {
            opts.rows_per_insert = n;
        }
        let bytes = Arc::new(AtomicU64::new(0));
        let spec = &self.spec;
        let result = self.rt.block_on(async {
            let mut on = |name: &str, rows: u64| {
                let written = bytes.load(Ordering::Relaxed);
                view.update(|p| {
                    p.current = Some(name.to_string());
                    p.rows = rows;
                    p.bytes = written;
                });
            };
            let run = async {
                match file.as_mut() {
                    Some(f) => {
                        let mut out = Tally { inner: f, bytes: bytes.clone() };
                        crate::dump::dump(spec, &mut out, &opts, &mut on).await
                    }
                    None => {
                        let inner = stdout.as_mut().expect("stdout when there is no file");
                        let mut out = Tally { inner, bytes: bytes.clone() };
                        crate::dump::dump(spec, &mut out, &opts, &mut on).await
                    }
                }
            };
            tokio::select! {
                r = run => Some(r),
                _ = tokio::signal::ctrl_c() => None,
            }
        });
        let mut ended = match result {
            None => Ended::Cancelled,
            Some(Err(e)) => Ended::Failed { message: e.message, code: e.code },
            Some(Ok(summary)) => {
                view.update(|p| p.rows = summary.rows);
                match file.map(FileOut::finish).transpose() {
                    Ok(_) => Ended::Done(Some(objects(&summary))),
                    Err(e) => Ended::Failed { message: e.to_string(), code: None },
                }
            }
        };
        if let Some(mut w) = stdout {
            let reason = match &ended {
                Ended::Done(_) => None,
                Ended::Cancelled => Some("cancelled"),
                Ended::Failed { message, .. } => Some(message.as_str()),
            };
            match reason {
                // A script piped onward must show it is incomplete even where the exit status is lost.
                Some(reason) => {
                    let _ = write!(w, "\n-- quarry dump FAILED: {}\n", reason.replace(['\r', '\n'], " "));
                    let _ = w.flush();
                }
                None => {
                    if let Err(e) = w.flush() {
                        ended = Ended::Failed { message: format!("write failed: {e}"), code: None };
                    }
                }
            }
        }
        view.update(|p| p.bytes = bytes.load(Ordering::Relaxed));
        let kept = match &dest {
            Some(d) if d.exists() => "The existing file was left as it was.",
            Some(_) => "No file was written.",
            None => "The output stopped part way.",
        };
        self.report(started, view.finish(), ended, dest.as_deref().map(Path::display).map(|d| d.to_string()), kept, to_stdout)
    }

    pub fn copy_cmd(&mut self, a: &CopyArgs) {
        if self.conn.backend() != Backend::Postgres {
            return self.transfer_fail("\\copy is for Postgres; use \\i to load a file or \\export to write a query's result");
        }
        match a.direction {
            CopyDirection::From => self.copy_from(a),
            CopyDirection::To => self.copy_to(a),
        }
    }

    fn copy_from(&mut self, a: &CopyArgs) {
        let started = Instant::now();
        let sql = format!("COPY {} FROM STDIN {}", a.target, a.options);
        if !self.precheck(a) {
            return;
        }
        let (label, total, mut input, consumed) = match &a.file {
            CopyFile::Path(p) => match crate::import::input::open(Path::new(p)) {
                Ok(input) => (p.clone(), input.info.total_bytes, Input::Chunks(spawn_reader(input.reader)), Some(input.consumed)),
                Err(e) => return self.transfer_fail(&e.to_string()),
            },
            _ => {
                let _rt = self.rt.enter();
                ("stdin".to_string(), None, Input::stdin(), None)
            }
        };
        let mut progress = Progress::new(TransferKind::Import, format!("{label} into {}", table_name(&a.target)), "");
        progress.total_bytes = total;
        let view = ProgressView::start(progress, self.palette.clone());
        let rt = self.rt.clone();
        let Some(pg) = self.conn.postgres_mut() else { return };
        let result = rt.block_on(async {
            let mut sink = match pg.copy_in(&sql).await {
                Ok(s) => s,
                Err(e) => return Err(Fail::Db(e)),
            };
            let ctrl_c = tokio::signal::ctrl_c();
            tokio::pin!(ctrl_c);
            let mut sent = 0u64;
            let stopped = loop {
                tokio::select! {
                    chunk = input.next() => match chunk {
                        None => return sink.finish().await.map_err(Fail::Db),
                        Some(Err(e)) => break Fail::Io(e),
                        Some(Ok(data)) => {
                            sent += data.len() as u64;
                            if let Err(e) = sink.send(Bytes::from(data)).await {
                                return Err(Fail::Db(e));
                            }
                            let read = consumed.as_ref().map_or(sent, |c| c.load(Ordering::Relaxed));
                            view.update(|p| p.bytes = read);
                        }
                    },
                    _ = &mut ctrl_c => break Fail::Cancelled,
                }
            };
            Err(sink.abort().await.map_or_else(Fail::Db, |()| stopped))
        });
        let rows = *result.as_ref().unwrap_or(&0);
        view.update(|p| p.rows = rows);
        let ended = self.copy_end(result.map(|_| None), &sql);
        let progress = view.finish();
        self.report(started, progress, ended, None, "No rows were copied.", false);
    }

    fn copy_to(&mut self, a: &CopyArgs) {
        let started = Instant::now();
        let sql = format!("COPY {} TO STDOUT {}", a.target, a.options);
        let dest = match &a.file {
            CopyFile::Path(p) => Some(PathBuf::from(p)),
            _ => None,
        };
        let mut file = None;
        if let Some(d) = &dest {
            match FileOut::create(d, true) {
                Ok(f) => file = Some(f),
                Err(e) => return self.transfer_fail(&format!("{}: {e}", d.display())),
            }
        }
        let target = dest.as_ref().map_or_else(|| "stdout".to_string(), |d| d.display().to_string());
        let source = if a.target.starts_with('(') { "query".to_string() } else { table_name(&a.target) };
        let view = ProgressView::start(Progress::new(TransferKind::Export, source, target), self.palette.clone());
        let rt = self.rt.clone();
        let Some(pg) = self.conn.postgres_mut() else { return };
        let result = rt.block_on(async {
            let mut out = pg.copy_out(&sql).await.map_err(Fail::Db)?;
            let ctrl_c = tokio::signal::ctrl_c();
            tokio::pin!(ctrl_c);
            let mut written = 0u64;
            let stopped = loop {
                tokio::select! {
                    item = out.next() => match item {
                        None => return Ok(()),
                        Some(Err(e)) => return Err(Fail::Db(e)),
                        Some(Ok(data)) => {
                            let res = match file.as_mut() {
                                Some(f) => f.write_all(&data),
                                None => io::stdout().write_all(&data),
                            };
                            if let Err(e) = res {
                                break Fail::Io(e);
                            }
                            written += data.len() as u64;
                            view.update(|p| p.bytes = written);
                        }
                    },
                    _ = &mut ctrl_c => break Fail::Cancelled,
                }
            };
            out.abort().await;
            Err(stopped)
        });
        let result = result.and_then(|()| match file.take().map(FileOut::finish).transpose() {
            Ok(_) => Ok(None),
            Err(e) => Err(Fail::Io(e)),
        });
        let ended = self.copy_end(result, &sql);
        let kept = if dest.as_ref().is_some_and(|d| d.exists()) { "The existing file was left as it was." } else { "No file was written." };
        let progress = view.finish();
        let shown = dest.as_ref().map(|d| d.display().to_string());
        self.report(started, progress, ended, shown, kept, dest.is_none());
    }

    /// Refuses what COPY FROM would refuse once started, which costs the session its connection.
    fn precheck(&mut self, a: &CopyArgs) -> bool {
        let (table, columns) = split_target(&a.target);
        let Some(pg) = self.conn.postgres_mut() else { return false };
        match self.rt.block_on(copy_from_refusal(pg, table, &columns)) {
            Ok(None) => true,
            Ok(Some(why)) => {
                self.transfer_fail(&why);
                false
            }
            Err(e) => {
                eprint!("{}", format_error(&e, "", Backend::Postgres, &self.palette));
                self.transfer_error();
                false
            }
        }
    }

    fn copy_end(&self, result: Result<Option<String>, Fail>, sql: &str) -> Ended {
        match result {
            Ok(objects) => Ended::Done(objects),
            Err(Fail::Cancelled) => Ended::Cancelled,
            Err(Fail::Io(e)) => Ended::Failed { message: e.to_string(), code: None },
            Err(Fail::Db(e)) => {
                eprint!("{}", format_error(&e, sql, Backend::Postgres, &self.palette));
                self.transfer_error();
                Ended::Failed { message: String::new(), code: None }
            }
        }
    }

    /// An empty failure message means the error was already printed.
    fn report(&self, started: Instant, progress: Progress, ended: Ended, location: Option<String>, kept: &str, data_on_stdout: bool) -> bool {
        let result = match ended {
            Ended::Done(objects) => OutcomeKind::Done { objects, transactions: None },
            Ended::Cancelled => OutcomeKind::Cancelled { state: kept.to_string(), resume_hint: None },
            Ended::Failed { message, code } => {
                if message.is_empty() {
                    return false;
                }
                OutcomeKind::Failed(Failure {
                    location,
                    statement_index: None,
                    code,
                    message,
                    statement: None,
                    statement_line: None,
                    state: kept.to_string(),
                    hint: None,
                    db_detail: None,
                    db_hint: None,
                })
            }
        };
        let ok = matches!(result, OutcomeKind::Done { .. });
        if !ok {
            self.transfer_error();
        }
        let text = render_outcome(&Outcome { progress, elapsed: started.elapsed(), result }, terminal_width(), &self.palette, Surface::Repl);
        let stderr_tty = io::stderr().is_terminal();
        if !ok || (data_on_stdout && stderr_tty) {
            eprintln!("{text}");
        } else if !data_on_stdout && (self.interactive || stderr_tty) {
            println!("{text}");
        }
        ok
    }

    fn default_dump_name(&self) -> String {
        let name = match (&self.spec.path, &self.spec.database) {
            (Some(p), _) => p.file_stem().map(|s| s.to_string_lossy().into_owned()),
            (None, Some(d)) => Some(d.clone()),
            _ => None,
        };
        format!("{}.sql", name.filter(|n| !n.is_empty() && n != ":memory:").unwrap_or_else(|| "dump".into()))
    }

    fn confirm_overwrite(&self, path: &Path) -> bool {
        if !self.interactive || !io::stdin().is_terminal() || !io::stderr().is_terminal() {
            return false;
        }
        eprint!("{} already exists. Overwrite? [y/N] ", path.display());
        let _ = io::stderr().flush();
        let mut line = String::new();
        io::stdin().read_line(&mut line).is_ok() && matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
    }

    fn transfer_fail(&self, text: &str) {
        eprintln!("{}", self.palette.error(&format!("{} {text}", crate::icons::get().error)));
        self.transfer_error();
    }

    fn transfer_error(&self) {
        self.errors.set(self.errors.get() + 1);
    }
}

enum Fail {
    Db(DbError),
    Io(io::Error),
    Cancelled,
}

fn objects(s: &DumpSummary) -> String {
    let n = |count: usize, one: &str, many: &str| (count > 0).then(|| format!("{count} {}", if count == 1 { one } else { many }));
    [n(s.tables, "table", "tables"), n(s.views, "view", "views"), n(s.other_objects, "other object", "other objects")]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ")
}

fn table_name(target: &str) -> String {
    split_target(target).0.to_string()
}

/// The table and the column names of `table [(columns)]`, split outside double quotes.
fn split_target(target: &str) -> (&str, Vec<&str>) {
    let (mut quoted, mut open, mut start) = (false, None, 0);
    let mut columns = Vec::new();
    for (i, c) in target.char_indices() {
        match c {
            '"' => quoted = !quoted,
            '(' if !quoted && open.is_none() => {
                open = Some(i);
                start = i + 1;
            }
            ',' | ')' if !quoted && open.is_some() => {
                columns.push(target[start..i].trim());
                start = i + 1;
                if c == ')' {
                    break;
                }
            }
            _ => {}
        }
    }
    columns.retain(|c| !c.is_empty());
    (target[..open.unwrap_or(target.len())].trim(), columns)
}

/// Why COPY FROM would refuse, in the server's words and order; checked here because past its start the
/// refusal costs the connection.
async fn copy_from_refusal(pg: &PgConn, table: &str, columns: &[&str]) -> DbResult<Option<String>> {
    let rel = pg
        .rows(
            "SELECT c.oid, c.relname::text, c.relkind::text, has_table_privilege(c.oid, 'INSERT'),
                    has_any_column_privilege(c.oid, 'INSERT'), row_security_active(c.oid),
                    EXISTS (SELECT FROM pg_trigger t WHERE t.tgrelid = c.oid AND t.tgtype & 69 = 69) -- INSTEAD OF INSERT, row
             FROM pg_class c WHERE c.oid = to_regclass($1)",
            &[(&table, Type::TEXT)],
        )
        .await?;
    let Some(r) = rel.first() else {
        return Ok(Some(format!("relation \"{table}\" does not exist")));
    };
    let (oid, name, kind): (u32, String, String) = (r.get(0), r.get(1), r.get(2));
    let cols = if columns.is_empty() {
        let sql = "SELECT attname::text, true, false, has_column_privilege($1, attnum, 'INSERT')
                   FROM pg_attribute WHERE attrelid = $1 AND attnum > 0 AND NOT attisdropped AND attgenerated = ''";
        pg.rows(sql, &[(&oid, Type::OID)]).await?
    } else {
        let sql = "SELECT l.name, a.attnum IS NOT NULL, coalesce(a.attgenerated <> '', false),
                          coalesce(has_column_privilege($1, a.attnum, 'INSERT'), false)
                   FROM (SELECT (parse_ident(n))[1] AS name, i FROM unnest($2::text[]) WITH ORDINALITY AS u(n, i)) l
                   LEFT JOIN pg_attribute a ON a.attrelid = $1 AND a.attname = l.name AND a.attnum > 0 AND NOT a.attisdropped
                   ORDER BY l.i";
        pg.rows(sql, &[(&oid, Type::OID), (&columns, Type::TEXT_ARRAY)]).await?
    };
    let mut seen = HashSet::new();
    for c in &cols {
        let (col, exists, generated): (String, bool, bool) = (c.get(0), c.get(1), c.get(2));
        if !exists {
            return Ok(Some(format!("column \"{col}\" of relation \"{name}\" does not exist")));
        }
        if generated {
            return Ok(Some(format!("column \"{col}\" is a generated column")));
        }
        if !seen.insert(col.clone()) {
            return Ok(Some(format!("column \"{col}\" specified more than once")));
        }
    }
    let (table_insert, any_insert, rls, instead_of_insert): (bool, bool, bool, bool) = (r.get(3), r.get(4), r.get(5), r.get(6));
    if !table_insert && !(any_insert && cols.iter().all(|c| c.get::<_, bool>(3))) {
        return Ok(Some(format!("permission denied for table {name}")));
    }
    if rls {
        return Ok(Some("COPY FROM not supported with row-level security".into()));
    }
    if !matches!(kind.as_str(), "r" | "p" | "f") && !instead_of_insert {
        let what = match kind.as_str() {
            "v" => "view",
            "m" => "materialized view",
            "S" => "sequence",
            _ => "non-table relation",
        };
        return Ok(Some(format!("cannot copy to {what} \"{name}\"")));
    }
    Ok(None)
}

/// Reads on a thread so the transfer can be cancelled while a read waits.
fn spawn_reader(mut reader: Box<dyn BufRead + Send>) -> mpsc::Receiver<io::Result<Vec<u8>>> {
    let (tx, rx) = mpsc::channel(4);
    std::thread::spawn(move || {
        loop {
            let mut buf = Vec::with_capacity(CHUNK);
            let read = (&mut reader).take(CHUNK as u64).read_to_end(&mut buf);
            let item = match read {
                Ok(_) if buf.is_empty() => return,
                Ok(_) => Ok(buf),
                Err(e) => Err(e),
            };
            let stop = item.is_err();
            if tx.blocking_send(item).is_err() || stop {
                return;
            }
        }
    });
    rx
}

/// Standard input ends at a `\.` line, as in psql, and is passed on as lines arrive from a terminal.
fn spawn_stdin_reader() -> mpsc::Receiver<io::Result<Vec<u8>>> {
    let (tx, rx) = mpsc::channel(4);
    std::thread::spawn(move || {
        let mut reader = BufReader::new(io::stdin());
        loop {
            let mut buf = Vec::with_capacity(CHUNK);
            let mut last = false;
            loop {
                let start = buf.len();
                match reader.read_until(b'\n', &mut buf) {
                    Ok(0) => last = true,
                    Ok(_) if matches!(&buf[start..], b"\\.\n" | b"\\.\r\n" | b"\\.") => {
                        buf.truncate(start);
                        last = true;
                    }
                    Ok(_) => {}
                    Err(e) => {
                        let _ = tx.blocking_send(Err(e));
                        return;
                    }
                }
                if last || buf.len() >= CHUNK || reader.buffer().is_empty() {
                    break;
                }
            }
            if !buf.is_empty() && tx.blocking_send(Ok(buf)).is_err() {
                return;
            }
            if last {
                return;
            }
        }
    });
    rx
}

enum Input {
    Chunks(mpsc::Receiver<io::Result<Vec<u8>>>),
    #[cfg(unix)]
    Terminal(TerminalLines),
}

impl Input {
    /// Needs the runtime entered.
    fn stdin() -> Input {
        #[cfg(unix)]
        if io::stdin().is_terminal()
            && let Ok(t) = TerminalLines::open()
        {
            return Input::Terminal(t);
        }
        Input::Chunks(spawn_stdin_reader())
    }

    async fn next(&mut self) -> Option<io::Result<Vec<u8>>> {
        match self {
            Input::Chunks(rx) => rx.recv().await,
            #[cfg(unix)]
            Input::Terminal(t) => t.next().await,
        }
    }
}

/// Lines typed at the terminal up to a `\.` line, read without a thread: a thread blocked in a read would
/// go on taking the REPL's keystrokes after a cancel.
#[cfg(unix)]
struct TerminalLines {
    tty: tokio::net::unix::pipe::Receiver,
    pending: Vec<u8>,
    done: bool,
}

#[cfg(unix)]
impl TerminalLines {
    /// Its own open of the terminal, so non-blocking mode doesn't reach the line editor's.
    fn open() -> io::Result<TerminalLines> {
        let tty = tokio::net::unix::pipe::OpenOptions::new().unchecked(true).open_receiver("/dev/tty")?;
        Ok(TerminalLines { tty, pending: Vec::new(), done: false })
    }

    /// Cancel-safe: nothing read is lost when the future is dropped.
    async fn next(&mut self) -> Option<io::Result<Vec<u8>>> {
        use tokio::io::AsyncReadExt;
        while !self.done {
            self.pending.reserve(CHUNK);
            match self.tty.read_buf(&mut self.pending).await {
                Ok(0) => {
                    self.done = true;
                    if self.pending == b"\\." {
                        self.pending.clear();
                    }
                    break;
                }
                Ok(_) => {}
                Err(e) => {
                    self.done = true;
                    return Some(Err(e));
                }
            }
            let mut start = 0;
            while let Some(len) = self.pending[start..].iter().position(|&b| b == b'\n') {
                if matches!(&self.pending[start..=start + len], b"\\.\n" | b"\\.\r\n") {
                    self.pending.truncate(start);
                    self.done = true;
                    break;
                }
                start += len + 1;
            }
            if !self.done && start > 0 {
                let rest = self.pending.split_off(start);
                return Some(Ok(std::mem::replace(&mut self.pending, rest)));
            }
        }
        Some(std::mem::take(&mut self.pending)).filter(|p| !p.is_empty()).map(Ok)
    }
}
