use std::cell::RefCell;
use std::io::{self, BufRead, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use unicode_width::UnicodeWidthStr;

use super::dialogs::{DialogResult, ModalLayout, centered, frame};
use super::jobs::bytes;
use super::transfer::{complete_path, radio_row, shorten, shorten_left};
use super::widgets::input::Input;
use super::worker::ConnId;
use crate::conn::ConnSpec;
use crate::db::Backend;
use crate::icons;
use crate::import::input;
use crate::import::run::{self, Prescan};
use crate::import::{Compression, DumpOrigin, ImportOptions, InputInfo, OnError, TxMode};
use crate::theme::Theme;

/// Typing pauses this long before the file is read again.
const PAUSE: Duration = Duration::from_millis(300);
const TX: [&str; 3] = ["one (roll back on error)", "every 1000", "none"];
const TX_MODES: [TxMode; 3] = [TxMode::Auto, TxMode::Every(1000), TxMode::None];
const ON_ERROR: [&str; 2] = ["stop", "skip and count"];

/// What reading the file found, before anything runs.
#[derive(Clone, Debug)]
pub struct Detected {
    pub info: InputInfo,
    pub scan: Prescan,
    /// Source line where the first destructive statement starts.
    pub first_destructive: Option<String>,
}

/// A file to read in the background: `generation` tells a stale answer from the current one.
pub struct DetectJob {
    pub generation: u64,
    pub path: PathBuf,
    pub backend: Backend,
    pub stop: Arc<AtomicBool>,
}

#[derive(Clone, Debug)]
pub struct ImportSubmit {
    pub conn: ConnId,
    pub spec: ConnSpec,
    pub path: PathBuf,
    pub scan: Prescan,
    pub opts: ImportOptions,
}

enum Scan {
    Idle,
    Pending(Instant),
    Reading,
    Ready(Box<Detected>),
    Failed(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Field {
    File,
    Transaction,
    OnError,
}

const FIELDS: [Field; 3] = [Field::File, Field::Transaction, Field::OnError];

pub struct ImportForm {
    conn: ConnId,
    spec: ConnSpec,
    title: String,
    pub path: Input,
    field: Field,
    tx: usize,
    /// The transaction choice was picked by hand, so a new file doesn't reset it.
    tx_chosen: bool,
    on_error: usize,
    read_only: bool,
    /// Destructive statements take a second Enter (the `destructive_warning` setting is on).
    confirm_destructive: bool,
    scan: Scan,
    generation: u64,
    stop: Arc<AtomicBool>,
    confirming: bool,
    pub error: Option<String>,
    dry_button: Option<Rect>,
}

impl Drop for ImportForm {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl ImportForm {
    pub fn new(conn: ConnId, spec: ConnSpec, read_only: bool, confirm_destructive: bool, path: &str) -> Self {
        let title = format!("Import into {}", spec.label());
        let mut form = ImportForm {
            conn,
            spec,
            title,
            path: Input::new(path).with_placeholder("~/backups/shop.sql.gz"),
            field: Field::File,
            tx: 0,
            tx_chosen: false,
            on_error: 0,
            read_only,
            confirm_destructive,
            scan: Scan::Idle,
            generation: 0,
            stop: Arc::new(AtomicBool::new(false)),
            confirming: false,
            error: None,
            dry_button: None,
        };
        if !path.trim().is_empty() {
            form.scan = Scan::Pending(Instant::now() - PAUSE);
        }
        form
    }

    fn backend(&self) -> Backend {
        self.spec.backend
    }

    fn detected_ref(&self) -> Option<&Detected> {
        match &self.scan {
            Scan::Ready(d) => Some(d),
            _ => None,
        }
    }

    /// Reading the file is pending or under way: the dialog animates.
    pub fn busy(&self) -> bool {
        matches!(self.scan, Scan::Pending(_) | Scan::Reading)
    }

    /// The file to read now that typing has paused.
    pub fn due(&mut self) -> Option<DetectJob> {
        let Scan::Pending(at) = self.scan else { return None };
        if at.elapsed() < PAUSE {
            return None;
        }
        self.stop.store(true, Ordering::Relaxed);
        self.stop = Arc::new(AtomicBool::new(false));
        self.generation += 1;
        self.scan = Scan::Reading;
        Some(DetectJob { generation: self.generation, path: self.target(), backend: self.backend(), stop: self.stop.clone() })
    }

    pub fn detected(&mut self, generation: u64, result: Result<Detected, String>) {
        if generation != self.generation || !matches!(self.scan, Scan::Reading) {
            return;
        }
        self.error = None;
        self.scan = match result {
            Ok(d) => Scan::Ready(Box::new(d)),
            Err(e) => Scan::Failed(e),
        };
        if !self.tx_chosen || !self.tx_enabled(self.tx) {
            self.tx = if self.tx_enabled(0) { 0 } else { 2 };
        }
    }

    fn target(&self) -> PathBuf {
        crate::conn::url::expand_tilde(self.path.value().trim())
    }

    fn edited(&mut self) {
        self.error = None;
        self.confirming = false;
        self.stop.store(true, Ordering::Relaxed);
        self.scan = if self.path.value().trim().is_empty() { Scan::Idle } else { Scan::Pending(Instant::now()) };
    }

    /// Why one transaction (or one every 1000 statements) can't hold this script on Postgres or SQLite.
    fn tx_blocker(&self) -> Option<String> {
        if self.backend() == Backend::MySql {
            return None;
        }
        let s = &self.detected_ref()?.scan;
        if let Some(f) = &s.transaction_control {
            return Some(format!("{} at line {}: the script manages its own transactions", f.what, f.line));
        }
        s.non_transactional.as_ref().map(|f| format!("{} at line {} can't run inside a transaction", f.what, f.line))
    }

    fn tx_enabled(&self, i: usize) -> bool {
        i == 2 || self.tx_blocker().is_none()
    }

    /// A client command (`\c`, `\set`) the TUI has no session to run it in.
    fn client_command(&self) -> Option<String> {
        let d = self.detected_ref()?;
        let f = d.scan.meta.iter().find(|f| !harmless(&f.what))?;
        Some(format!("{} at line {} is a client command: run this file with \\i in the REPL", f.what, f.line))
    }

    /// Why Import is off; a dry run only needs the file read.
    fn import_blocked(&self) -> Option<String> {
        if self.read_only {
            return Some("Read-only connection: import is off (a dry run still works)".into());
        }
        self.client_command()
    }

    fn not_ready(&self) -> Option<String> {
        match &self.scan {
            Scan::Ready(_) => None,
            Scan::Idle => Some("Enter the file to import".into()),
            Scan::Failed(e) => Some(e.clone()),
            Scan::Pending(_) | Scan::Reading => Some("Still reading the file…".into()),
        }
    }

    pub fn handle_paste(&mut self, text: &str) {
        if self.field == Field::File {
            self.path.handle_paste(text);
            self.edited();
        }
    }

    pub fn dry_run_at(&self, column: u16, row: u16) -> bool {
        self.dry_button.is_some_and(|r| column >= r.x && column < r.x + r.width && row >= r.y && row < r.y + r.height)
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> DialogResult<ImportSubmit> {
        let dry = key.code == KeyCode::Char('d') && key.modifiers.contains(KeyModifiers::CONTROL);
        if key.code == KeyCode::Esc && self.confirming {
            self.confirming = false;
            return DialogResult::None;
        }
        if key.code != KeyCode::Enter {
            self.confirming = false;
        }
        match key.code {
            _ if dry => return self.submit(true),
            KeyCode::Esc => return DialogResult::Close,
            KeyCode::Enter => return self.submit(false),
            KeyCode::Tab if self.field == Field::File => match complete_path(&self.path.value()) {
                Some(done) => {
                    self.path.set_value(&done);
                    self.edited();
                }
                None => self.step(true),
            },
            KeyCode::Tab | KeyCode::Down => self.step(true),
            KeyCode::BackTab | KeyCode::Up => self.step(false),
            _ => self.field_key(key),
        }
        DialogResult::None
    }

    fn step(&mut self, forward: bool) {
        let i = FIELDS.iter().position(|f| *f == self.field).unwrap_or(0);
        let n = FIELDS.len();
        self.field = FIELDS[if forward { (i + 1) % n } else { (i + n - 1) % n }];
    }

    fn field_key(&mut self, key: KeyEvent) {
        let back = matches!(key.code, KeyCode::Left | KeyCode::Char('h'));
        let on = matches!(key.code, KeyCode::Right | KeyCode::Char('l') | KeyCode::Char(' '));
        match self.field {
            Field::File => {
                let before = self.path.value();
                self.path.handle_key(key);
                if self.path.value() != before {
                    self.edited();
                }
            }
            Field::Transaction if back || on => {
                let mut i = self.tx;
                for _ in 0..TX.len() {
                    i = if on { (i + 1) % TX.len() } else { (i + TX.len() - 1) % TX.len() };
                    if self.tx_enabled(i) {
                        break;
                    }
                }
                if i != self.tx {
                    self.tx = i;
                    self.tx_chosen = true;
                }
            }
            Field::OnError if back || on => self.on_error = 1 - self.on_error,
            _ => {}
        }
    }

    fn submit(&mut self, dry_run: bool) -> DialogResult<ImportSubmit> {
        if let Some(why) = self.not_ready() {
            self.error = Some(why);
            return DialogResult::None;
        }
        if !dry_run && let Some(why) = self.import_blocked() {
            self.error = Some(why);
            return DialogResult::None;
        }
        let Some(d) = self.detected_ref() else { return DialogResult::None };
        let scan = d.scan.clone();
        if !dry_run && self.confirm_destructive && !scan.destructive.is_empty() && !self.confirming {
            self.confirming = true;
            self.error = None;
            return DialogResult::None;
        }
        let opts = ImportOptions {
            tx: TX_MODES[self.tx],
            on_error: if self.on_error == 1 { OnError::Continue } else { OnError::Stop },
            dry_run,
            from_line: None,
            read_only: self.read_only,
        };
        DialogResult::Emit(ImportSubmit { conn: self.conn, spec: self.spec.clone(), path: self.target(), scan, opts })
    }

    pub fn render(&mut self, screen: Rect, buf: &mut Buffer, theme: &Theme, spinner: &str) -> (ModalLayout, Option<(u16, u16)>) {
        let area = centered(screen, 78, 11);
        let inner = frame(area, buf, theme, &self.title, theme.border_focus);
        let x = inner.x + 2;
        let vx = x + 13;
        let vw = inner.width.saturating_sub(17);
        let quiet = Style::default().fg(theme.muted);
        let label = |buf: &mut Buffer, y: u16, text: &str, focused: bool| {
            let st = if focused { Style::default().fg(theme.accent).add_modifier(Modifier::BOLD) } else { quiet };
            buf.set_string(x, y, text, st);
        };
        let mut y = inner.y + 1;
        let mut cursor = None;

        let focused = self.field == Field::File;
        label(buf, y, "File", focused);
        let field = Rect { x: vx, y, width: vw, height: 1 };
        if focused {
            buf.set_style(field, Style::default().bg(theme.highlight));
        }
        let c = self.path.render(field, buf, theme, focused);
        if focused {
            cursor = c;
        }
        y += 1;

        label(buf, y, "Detected", false);
        let w = vw as usize;
        match &self.scan {
            Scan::Idle => {
                buf.set_stringn(vx, y, "a .sql file, gzip or zstd compressed, or a .tar of one", w, quiet);
            }
            Scan::Pending(_) | Scan::Reading => {
                buf.set_string(vx, y, spinner, Style::default().fg(theme.accent2).add_modifier(Modifier::BOLD));
                let name = file_name(&self.target());
                buf.set_stringn(vx + 2, y, format!("reading {}…", shorten_left(&name, w.saturating_sub(12))), w.saturating_sub(2), quiet);
            }
            Scan::Failed(e) => {
                buf.set_stringn(vx, y, format!("{} {e}", icons::get().error), w, Style::default().fg(theme.error));
            }
            Scan::Ready(d) => {
                buf.set_stringn(vx, y, detail(d), w, Style::default().fg(theme.fg));
            }
        }
        y += 1;

        let focused = self.field == Field::Transaction;
        label(buf, y, "Transaction", focused);
        let names: Vec<String> = TX.iter().map(|s| s.to_string()).collect();
        let disabled: Vec<bool> = (0..TX.len()).map(|i| !self.tx_enabled(i)).collect();
        radio_row(buf, vx, y, &names, self.tx, focused, &disabled, theme);
        y += 1;
        let note = match (self.tx_blocker(), self.detected_ref()) {
            (Some(why), _) => Some(format!("one transaction is off: {why}")),
            (None, Some(d)) if self.backend() == Backend::MySql && d.scan.ddl.is_some() => {
                Some("MySQL commits at each CREATE, ALTER or DROP: DDL can't be rolled back".into())
            }
            _ => None,
        };
        if let Some(note) = note {
            buf.set_string(vx, y, shorten(&note, w), quiet);
        }
        y += 1;

        let focused = self.field == Field::OnError;
        label(buf, y, "On error", focused);
        let names: Vec<String> = ON_ERROR.iter().map(|s| s.to_string()).collect();
        radio_row(buf, vx, y, &names, self.on_error, focused, &[], theme);

        let fy = inner.y + inner.height - 1;
        let mw = inner.width.saturating_sub(4) as usize;
        let destructive = self.detected_ref().map(|d| (d.scan.destructive.len(), d.scan.destructive.first().map(|f| f.line), d.first_destructive.clone()));
        let warn = Style::default().fg(theme.warning);
        let message = if let Some(e) = &self.error {
            Some((format!("{} {e}", icons::get().error), Style::default().fg(theme.error)))
        } else if self.confirming {
            let n = destructive.as_ref().map_or(0, |d| d.0);
            Some((format!("{} {}: {} again imports, esc goes back", icons::get().warning, destructive_count(n), icons::enter()), warn))
        } else if let Some(why) = self.import_blocked() {
            Some((format!("{} {why}", icons::get().warning), warn))
        } else {
            match destructive {
                Some((n, Some(line), first)) if n > 0 => {
                    let what = first.map(|s| s.split_whitespace().collect::<Vec<_>>().join(" ")).unwrap_or_default();
                    let what = what.trim_end_matches(';');
                    Some((format!("{} {} · line {line} {what}", icons::get().warning, destructive_count(n)), warn))
                }
                _ => None,
            }
        };
        if let Some((text, st)) = message {
            buf.set_string(x, fy - 1, shorten(&text, mw), st);
        }

        let ready = self.detected_ref().is_some();
        let can_import = ready && self.import_blocked().is_none();
        let off = Style::default().bg(theme.highlight).fg(theme.muted);
        let (go, go_style) = match (can_import, self.confirming) {
            (false, _) => (" Import ", off),
            (true, true) => (" Import anyway ", Style::default().bg(theme.warning).fg(theme.bg).add_modifier(Modifier::BOLD)),
            (true, false) => (" Import ", Style::default().bg(theme.accent).fg(theme.bg).add_modifier(Modifier::BOLD)),
        };
        let dry = " Dry run ";
        let cancel = " Cancel ";
        let cx = inner.x + inner.width - cancel.width() as u16 - 2;
        let gx = cx - go.width() as u16 - 1;
        let dx = gx - dry.width() as u16 - 1;
        buf.set_string(dx, fy, dry, if ready { Style::default().bg(theme.highlight).fg(theme.fg) } else { off });
        buf.set_string(gx, fy, go, go_style);
        buf.set_string(cx, fy, cancel, Style::default().bg(theme.highlight).fg(theme.fg));
        let hint = match self.field {
            Field::File => format!("{} import  ^D dry run  tab next", icons::enter()),
            _ => format!("{} import  ^D dry run  ←→ change", icons::enter()),
        };
        buf.set_stringn(x, fy, icons::plain(&hint), dx.saturating_sub(x + 1) as usize, quiet);
        self.dry_button = Some(Rect { x: dx, y: fy, width: dry.width() as u16, height: 1 });
        let layout = ModalLayout {
            area,
            yes: Some(Rect { x: gx, y: fy, width: go.width() as u16, height: 1 }),
            cancel: Some(Rect { x: cx, y: fy, width: cancel.width() as u16, height: 1 }),
        };
        (layout, cursor)
    }
}

/// `\echo` prints and changes nothing, so an import can pass over it.
pub fn harmless(meta: &str) -> bool {
    meta.split_whitespace().next() == Some("\\echo")
}

fn destructive_count(n: usize) -> String {
    format!("{n} destructive statement{}", if n == 1 { "" } else { "s" })
}

fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned())
}

/// `gzip · PostgreSQL 18 dump · 84.0 MB · 4,108 statements`
fn detail(d: &Detected) -> String {
    let mut parts: Vec<String> = Vec::new();
    match d.info.compression {
        Compression::Gzip => parts.push("gzip".into()),
        Compression::Zstd => parts.push("zstd".into()),
        Compression::None => {}
    }
    if d.info.archive_entry.is_some() {
        parts.push("tar".into());
    }
    match &d.info.origin {
        DumpOrigin::PgDump { version: Some(v) } => parts.push(format!("PostgreSQL {} dump", v.split('.').next().unwrap_or(v))),
        DumpOrigin::PgDump { version: None } => parts.push("PostgreSQL dump".into()),
        DumpOrigin::MySqlDump => parts.push("mysqldump".into()),
        DumpOrigin::MariaDbDump => parts.push("mariadb-dump".into()),
        DumpOrigin::SqliteDump => parts.push("sqlite3 dump".into()),
        DumpOrigin::Quarry => parts.push("quarry dump".into()),
        DumpOrigin::Unknown => {}
    }
    parts.extend(d.info.total_bytes.map(bytes));
    let n = d.scan.statements;
    parts.push(format!("{} statement{}", grouped(n), if n == 1 { "" } else { "s" }));
    parts.join(" · ")
}

/// `4,108`
pub fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Opens and splits the file, executing nothing. Runs on a blocking thread; `stop` abandons it.
pub fn detect(job: &DetectJob) -> Result<Detected, String> {
    let path = &job.path;
    let name = file_name(path);
    if path.is_dir() {
        return Err(format!("{name} is a directory"));
    }
    let info = RefCell::new(None);
    let open = || {
        input::open(path).map(|mut i| {
            info.replace(Some(i.info.clone()));
            i.reader = Box::new(Stoppable { inner: i.reader, stop: job.stop.clone() });
            i
        })
    };
    let scan = run::prescan(open, job.backend, ";").map_err(|e| short_error(&e, path))?;
    let first_destructive = scan.destructive.first().and_then(|f| {
        let lines = open().ok()?.reader.split(b'\n');
        let line = lines.into_iter().nth(usize::try_from(f.line).ok()?.checked_sub(1)?)?.ok()?;
        Some(String::from_utf8_lossy(&line).trim().to_string())
    });
    let info = info.into_inner().ok_or_else(|| format!("{name}: nothing to read"))?;
    Ok(Detected { info, scan, first_destructive })
}

/// The error with the file's name in place of its full path, which the File line already shows.
fn short_error(e: &io::Error, path: &Path) -> String {
    let name = file_name(path);
    match e.kind() {
        io::ErrorKind::NotFound => format!("{name}: no such file"),
        io::ErrorKind::PermissionDenied => format!("{name}: permission denied"),
        _ => {
            let text = e.to_string().replace(&path.display().to_string(), &name);
            match text.find(" (os error") {
                Some(i) => text[..i].to_string(),
                None => text,
            }
        }
    }
}

struct Stoppable {
    inner: Box<dyn BufRead + Send>,
    stop: Arc<AtomicBool>,
}

impl Stoppable {
    fn check(&self) -> io::Result<()> {
        match self.stop.load(Ordering::Relaxed) {
            true => Err(io::Error::other("stopped")),
            false => Ok(()),
        }
    }
}

impl Read for Stoppable {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.check()?;
        self.inner.read(buf)
    }
}

impl BufRead for Stoppable {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        self.check()?;
        self.inner.fill_buf()
    }

    fn consume(&mut self, n: usize) {
        self.inner.consume(n);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::import::run::Found;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl_d() -> KeyEvent {
        KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL)
    }

    fn form(backend: Backend, read_only: bool) -> ImportForm {
        let mut spec = ConnSpec::new(backend);
        spec.database = Some("shop".into());
        ImportForm::new(7, spec, read_only, true, "")
    }

    fn found(line: u64, what: &str) -> Found {
        Found { line, what: what.into() }
    }

    fn info() -> InputInfo {
        InputInfo {
            path: None,
            total_bytes: Some(88_080_384),
            compression: Compression::Gzip,
            archive_entry: None,
            origin: DumpOrigin::PgDump { version: Some("18.1".into()) },
        }
    }

    /// Types a path and lets the background read answer with `scan`.
    fn read(f: &mut ImportForm, scan: Prescan) {
        f.path.set_value("/backups/shop.sql.gz");
        f.edited();
        f.scan = Scan::Pending(Instant::now() - PAUSE);
        let job = f.due().expect("the pause is over");
        f.detected(job.generation, Ok(Detected { info: info(), scan, first_destructive: Some("DROP TABLE public.users;".into()) }));
    }

    fn submitted(r: DialogResult<ImportSubmit>) -> ImportSubmit {
        match r {
            DialogResult::Emit(s) => s,
            _ => panic!("expected the dialog to submit"),
        }
    }

    #[test]
    fn typing_waits_for_a_pause_before_reading_the_file() {
        let mut f = form(Backend::Postgres, false);
        for c in "a.sql".chars() {
            f.handle_key(key(KeyCode::Char(c)));
        }
        assert!(f.busy());
        assert!(f.due().is_none(), "still typing");
        f.scan = Scan::Idle;
        f.handle_key(key(KeyCode::Left));
        assert!(matches!(f.scan, Scan::Idle), "moving the cursor isn't an edit");
        for _ in 0..5 {
            f.handle_key(key(KeyCode::Delete));
            f.handle_key(key(KeyCode::Backspace));
        }
        assert!(!f.busy(), "an empty path reads nothing");
    }

    /// A file that changed while it was being read must not show the old file's findings.
    #[test]
    fn a_stale_answer_is_dropped() {
        let mut f = form(Backend::Postgres, false);
        f.path.set_value("old.sql");
        f.scan = Scan::Pending(Instant::now() - PAUSE);
        let old = f.due().unwrap();
        f.path.set_value("new.sql");
        f.edited();
        assert!(old.stop.load(Ordering::Relaxed), "editing stops the old read");
        f.scan = Scan::Pending(Instant::now() - PAUSE);
        let new = f.due().unwrap();
        f.detected(old.generation, Err("old.sql: no such file".into()));
        assert!(matches!(f.scan, Scan::Reading));
        f.detected(new.generation, Ok(Detected { info: info(), scan: Prescan::default(), first_destructive: None }));
        assert!(f.detected_ref().is_some());
    }

    #[test]
    fn nothing_runs_before_the_file_is_read_or_when_it_failed() {
        let mut f = form(Backend::Postgres, false);
        assert!(matches!(f.handle_key(key(KeyCode::Enter)), DialogResult::None));
        assert_eq!(f.error.as_deref(), Some("Enter the file to import"));
        f.path.set_value("shop.dump");
        f.scan = Scan::Reading;
        f.generation = 1;
        f.handle_key(key(KeyCode::Enter));
        assert_eq!(f.error.as_deref(), Some("Still reading the file…"));
        f.detected(1, Err("shop.dump is a pg_dump custom-format archive; restore it with pg_restore".into()));
        assert_eq!(f.error, None, "the answer replaces the wait");
        assert!(matches!(f.handle_key(ctrl_d()), DialogResult::None));
        assert!(f.error.as_deref().is_some_and(|e| e.contains("pg_restore")));
    }

    /// A script with its own BEGIN/COMMIT can't be wrapped in ours: only "none" stays, and the
    /// choice follows the next file when it wasn't picked by hand.
    #[test]
    fn transaction_choices_follow_the_script() {
        let mut f = form(Backend::Sqlite, false);
        read(&mut f, Prescan { statements: 9, transaction_control: Some(found(2, "BEGIN")), ..Default::default() });
        assert_eq!(f.tx, 2);
        assert!(!f.tx_enabled(0) && !f.tx_enabled(1));
        assert!(f.tx_blocker().unwrap().contains("BEGIN at line 2"));
        f.field = Field::Transaction;
        f.handle_key(key(KeyCode::Right));
        assert_eq!(f.tx, 2, "disabled choices are skipped");
        read(&mut f, Prescan { statements: 9, ..Default::default() });
        assert_eq!(f.tx, 0, "a clean script runs in one transaction");
        f.handle_key(key(KeyCode::Right));
        assert_eq!(f.tx, 1);
        let s = submitted(f.handle_key(key(KeyCode::Enter)));
        assert_eq!(s.opts.tx, TxMode::Every(1000));
        read(&mut f, Prescan { statements: 9, non_transactional: Some(found(4, "VACUUM")), ..Default::default() });
        assert_eq!(f.tx, 2, "a hand-picked choice still gives way when it can't run");
    }

    /// MySQL commits its DDL anyway, so "one" stays available, with that said.
    #[test]
    fn mysql_keeps_one_transaction_and_warns_about_ddl() {
        let mut f = form(Backend::MySql, false);
        read(&mut f, Prescan { statements: 3, transaction_control: Some(found(1, "START")), ddl: Some(found(2, "CREATE")), ..Default::default() });
        assert!(f.tx_enabled(0));
        assert_eq!(f.tx, 0);
        assert_eq!(submitted(f.handle_key(key(KeyCode::Enter))).opts.tx, TxMode::Auto);
    }

    #[test]
    fn destructive_statements_take_a_second_enter_and_esc_backs_out() {
        let mut f = form(Backend::Postgres, false);
        read(&mut f, Prescan { statements: 50, destructive: vec![found(23, "DROP statement"), found(40, "DROP statement")], ..Default::default() });
        assert!(matches!(f.handle_key(key(KeyCode::Enter)), DialogResult::None));
        assert!(f.confirming);
        assert!(matches!(f.handle_key(key(KeyCode::Esc)), DialogResult::None), "Esc leaves the confirmation, not the dialog");
        assert!(!f.confirming);
        f.handle_key(key(KeyCode::Enter));
        let s = submitted(f.handle_key(key(KeyCode::Enter)));
        assert!(!s.opts.dry_run);
        assert_eq!(s.opts.on_error, OnError::Stop);
        assert_eq!(s.path, PathBuf::from("/backups/shop.sql.gz"));
        assert_eq!(s.conn, 7);
    }

    /// A dry run changes nothing, so it needs no confirmation.
    #[test]
    fn a_dry_run_goes_straight_through() {
        let mut f = form(Backend::Postgres, false);
        read(&mut f, Prescan { statements: 2, destructive: vec![found(1, "DROP statement")], ..Default::default() });
        assert!(submitted(f.handle_key(ctrl_d())).opts.dry_run);
    }

    #[test]
    fn with_the_warning_setting_off_destructive_statements_import_at_once() {
        let mut f = form(Backend::Postgres, false);
        f.confirm_destructive = false;
        read(&mut f, Prescan { statements: 2, destructive: vec![found(1, "DROP statement")], ..Default::default() });
        assert!(matches!(f.handle_key(key(KeyCode::Enter)), DialogResult::Emit(_)));
    }

    #[test]
    fn read_only_turns_import_off_but_not_the_dry_run() {
        let mut f = form(Backend::Postgres, true);
        read(&mut f, Prescan { statements: 2, ..Default::default() });
        assert!(matches!(f.handle_key(key(KeyCode::Enter)), DialogResult::None));
        assert!(f.error.as_deref().is_some_and(|e| e.starts_with("Read-only")));
        let s = submitted(f.handle_key(ctrl_d()));
        assert!(s.opts.dry_run && s.opts.read_only);
    }

    #[test]
    fn a_client_command_turns_import_off_unless_it_only_echoes() {
        let mut f = form(Backend::Postgres, false);
        read(&mut f, Prescan { statements: 2, meta: vec![found(3, "\\echo loading")], ..Default::default() });
        assert!(matches!(f.handle_key(key(KeyCode::Enter)), DialogResult::Emit(_)));
        read(&mut f, Prescan { statements: 2, meta: vec![found(3, "\\echo hi"), found(9, "\\c other")], ..Default::default() });
        assert!(matches!(f.handle_key(key(KeyCode::Enter)), DialogResult::None));
        assert!(f.error.as_deref().is_some_and(|e| e.contains("\\c other at line 9")));
    }

    #[test]
    fn on_error_skip_continues() {
        let mut f = form(Backend::Postgres, false);
        read(&mut f, Prescan { statements: 2, ..Default::default() });
        f.handle_key(key(KeyCode::Up));
        assert_eq!(f.field, Field::OnError);
        f.handle_key(key(KeyCode::Char(' ')));
        assert_eq!(submitted(f.handle_key(key(KeyCode::Enter))).opts.on_error, OnError::Continue);
    }

    #[test]
    fn the_detected_line_names_compression_origin_size_and_statements() {
        let d = Detected { info: info(), scan: Prescan { statements: 4108, ..Default::default() }, first_destructive: None };
        assert_eq!(detail(&d), "gzip · PostgreSQL 18 dump · 84.0 MB · 4,108 statements");
        assert_eq!(grouped(1_234_567), "1,234,567");
        assert_eq!(grouped(999), "999");
    }

    fn fixture(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/dumps").join(name)
    }

    fn job(path: PathBuf, backend: Backend) -> DetectJob {
        DetectJob { generation: 1, path, backend, stop: Arc::new(AtomicBool::new(false)) }
    }

    #[test]
    fn detect_reads_a_compressed_dump_and_finds_its_first_drop() {
        let dir = std::env::temp_dir().join(format!("quarry-import-detect-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("shop.sql.gz");
        let mut gz = flate2::write::GzEncoder::new(std::fs::File::create(&path).unwrap(), flate2::Compression::fast());
        std::io::Write::write_all(&mut gz, b"-- a comment\nCREATE TABLE t (id int);\n\nDROP TABLE t;\nBEGIN;\nCOMMIT;\n").unwrap();
        gz.finish().unwrap();
        let d = detect(&job(path, Backend::Postgres)).unwrap();
        assert_eq!(d.info.compression, Compression::Gzip);
        assert_eq!(d.scan.statements, 4);
        assert_eq!(d.first_destructive.as_deref(), Some("DROP TABLE t;"));
        assert_eq!(d.scan.transaction_control.as_ref().map(|f| f.line), Some(5));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn detect_says_what_is_wrong_with_the_file() {
        let e = detect(&job(PathBuf::from("/no/such/shop.sql"), Backend::Postgres)).unwrap_err();
        assert_eq!(e, "shop.sql: no such file");
        let e = detect(&job(fixture("pg18_custom.dump"), Backend::Postgres)).unwrap_err();
        assert!(e.starts_with("pg18_custom.dump is a pg_dump") && e.contains("pg_restore"), "{e}");
        let e = detect(&job(fixture(""), Backend::Postgres)).unwrap_err();
        assert!(e.ends_with("is a directory"), "{e}");
    }

    /// Closing the dialog or typing on must not leave an 80 MB file being read for nothing.
    #[test]
    fn a_stopped_read_ends_with_an_error() {
        let j = job(fixture("pg18_plain.sql"), Backend::Postgres);
        j.stop.store(true, Ordering::Relaxed);
        assert!(detect(&j).is_err());
    }
}
