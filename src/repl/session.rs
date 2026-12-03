use std::cell::Cell;
use std::io::{BufRead, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tokio::runtime::Handle;
use tokio::sync::mpsc;

use super::editing::SharedEdit;
use super::highlight::highlight;
use super::prompt::{PromptInfo, human_duration};
use super::progress::{ProgressView, render_outcome};
use super::style::Palette;
use crate::complete::{CompleteOptions, Completer, Extras, KeywordCasing};
use crate::config::Config;
use crate::conn::ConnSpec;
use crate::conn::ssh::Tunnel;
use crate::db::{Backend, Catalog, Column, Connection, DbError, ErrorKind, ExecEvent, Notice, PlanNode, Row, Summary};
use crate::import::run::{self as import_run, Importer, Prescan, Step};
use crate::import::{ImportOptions, OnError, TxMode, input};
use crate::output::sink::Sinks;
use crate::progress::{Failure, Outcome as TransferOutcome, OutcomeKind, Progress, Surface, TransferKind};
use crate::output::{self, Expanded, OutputOptions, TableFormat, pager};
use crate::special::favorites::Favorites;
use crate::special::{self, Special, Titled, introspect};
use crate::sql::classify;
use crate::sql::split::{self, Terminator};
use crate::theme::ColorDepth;

/// Destructive statements listed when asking before a script runs.
const DESTRUCTIVE_SHOWN: usize = 5;

pub enum Flow {
    Continue,
    Quit,
    /// Switch to the full-screen TUI with the current connection.
    Tui,
}

struct Block {
    columns: Vec<Column>,
    rows: Vec<Row>,
    summary: Summary,
}

struct Outcome {
    blocks: Vec<Block>,
    notices: Vec<Notice>,
    result: Result<(), DbError>,
    truncated: Option<usize>,
    /// The rows went to stdout as they arrived, so the blocks hold none.
    streamed: bool,
    elapsed: Duration,
}

pub struct Session {
    pub rt: Handle,
    pub spec: ConnSpec,
    pub conn: Connection,
    pub tunnel: Option<Tunnel>,
    pub config: Config,
    pub palette: Palette,
    pub opts: OutputOptions,
    pub timing: bool,
    pub pager_enabled: bool,
    pub pager_cmd: Option<String>,
    pub sinks: Sinks,
    pub favorites: Favorites,
    pub readonly: bool,
    pub edit: SharedEdit,
    pub interactive: bool,
    pub prompt_format: String,
    pub last: Option<(Duration, bool)>,
    pub last_query: Option<String>,
    /// Text to pre-fill the next prompt with (after `\e`, `\format`).
    pub pending_buffer: Option<String>,
    pub continue_on_error: bool,
    /// History entries (most recent last) for `\history`; filled by the REPL loop.
    pub history_snapshot: Vec<String>,
    /// The saved connection this session is on, if it was opened by name.
    pub saved_name: Option<String>,
    /// How many statements and commands have failed, so a script can tell that one just did.
    pub errors: Cell<usize>,
    /// Directory of each script being run, innermost last (`None`: stdin), for `\ir`.
    pub script_dirs: Vec<Option<PathBuf>>,
}

impl Session {
    pub fn out(&self, text: &str) {
        if self.interactive && std::io::stdout().is_terminal() {
            pager::page_or_print(text, self.pager_cmd.as_deref(), self.pager_enabled);
        } else {
            let mut so = std::io::stdout().lock();
            let _ = so.write_all(text.as_bytes());
            let _ = so.flush();
        }
    }

    fn msg(&self, text: &str) {
        println!("{text}");
    }

    fn err(&self, text: &str) {
        eprintln!("{}", self.palette.error(text));
    }

    /// `err` with the error icon in front, counted as a failure.
    fn fail(&self, text: &str) {
        self.err(&format!("{} {text}", crate::icons::get().error));
        self.count_error();
    }

    fn count_error(&self) {
        self.errors.set(self.errors.get() + 1);
    }

    /// `handle_input`, also telling whether everything in it succeeded.
    pub fn handle_input_checked(&mut self, input: &str) -> (bool, Flow) {
        let before = self.errors.get();
        let flow = self.handle_input(input);
        (self.errors.get() == before, flow)
    }

    pub fn prompt_info(&self) -> PromptInfo {
        let info = self.conn.info();
        let backend = match self.conn.backend() {
            Backend::MySql if info.is_mariadb => "MariaDB".to_string(),
            b => b.name().to_string(),
        };
        let (user, host, port) = match self.spec.backend {
            Backend::Sqlite => (String::new(), String::new(), None),
            _ => (
                info.user
                    .as_deref()
                    .map(|u| u.split('@').next().unwrap_or(u).to_string())
                    .unwrap_or_else(|| self.spec.user_or_default()),
                info.host.clone().unwrap_or_else(|| self.spec.host_or_default().to_string()),
                info.port.or(self.spec.port),
            ),
        };
        let database = match self.spec.backend {
            Backend::Sqlite => self.spec.label(),
            _ => info.database.clone().or_else(|| self.spec.database.clone()).unwrap_or_default(),
        };
        PromptInfo {
            backend,
            backend_icon: crate::icons::get().backend(self.conn.backend(), info.is_mariadb),
            user,
            host,
            port,
            database,
            in_transaction: self.conn.in_transaction(),
            readonly: self.readonly,
            last_elapsed: self.last.map(|l| l.0),
            last_ok: self.last.map(|l| l.1),
        }
    }

    fn color_opts(&self) -> OutputOptions {
        let mut o = self.opts.clone();
        o.terminal_width = terminal_width();
        o
    }

    fn plain_opts(&self) -> OutputOptions {
        let mut o = self.color_opts();
        o.color = ColorDepth::None;
        o
    }

    /// Kicks off a catalog load. SQLite loads inline (a second connection to `:memory:` would see
    /// a different database); servers load on a separate connection so the prompt stays responsive.
    pub fn refresh_catalog(&mut self) {
        let backend = self.conn.backend();
        if backend == Backend::Sqlite {
            match self.rt.block_on(self.conn.load_catalog()) {
                Ok(cat) => install_catalog(&self.edit, &self.config, &self.favorites, cat),
                Err(e) => self.err(&format!("could not load schema for completion: {e}")),
            }
            return;
        }
        let spec = self.spec.clone();
        let edit = self.edit.clone();
        let config = self.config.clone();
        let favorites = self.favorites.clone();
        self.rt.spawn(async move {
            if let Ok(mut c) = Connection::connect(&spec).await
                && let Ok(cat) = c.load_catalog().await {
                    install_catalog(&edit, &config, &favorites, cat);
                }
        });
    }

    pub fn current_catalog(&self) -> Option<Arc<Catalog>> {
        self.edit.read().unwrap().completer.as_ref().map(|c| c.catalog.clone())
    }

    /// Entry point for one submitted buffer.
    pub fn handle_input(&mut self, input: &str) -> Flow {
        let text = input.trim();
        if text.is_empty() {
            return Flow::Continue;
        }
        let backend = self.conn.backend();
        match special::parse(text, backend) {
            Some(Ok(Special::Source { path, opts })) if text.split_whitespace().next() == Some("\\ir") => {
                let path = match self.script_dirs.last() {
                    Some(Some(dir)) if Path::new(&path).is_relative() => dir.join(&path).to_string_lossy().into_owned(),
                    _ => path,
                };
                return self.run_special(Special::Source { path, opts });
            }
            Some(Ok(cmd)) => return self.run_special(cmd),
            Some(Err(msg)) => {
                self.err(&msg);
                self.count_error();
                return Flow::Continue;
            }
            None => {}
        }
        if let Some(delim) = parse_delimiter_cmd(text) {
            self.set_delimiter(delim);
            return Flow::Continue;
        }
        self.run_sql(text, None);
        Flow::Continue
    }

    fn set_variable(&mut self, name: &str, value: Option<&str>) {
        static NOTED: AtomicBool = AtomicBool::new(false);
        if name == "ON_ERROR_STOP" {
            self.continue_on_error = !value.is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "on" | "true" | "yes" | "1"));
        } else if self.interactive && !NOTED.swap(true, Ordering::Relaxed) {
            self.msg(&self.palette.muted("Only ON_ERROR_STOP has an effect; other psql variables are accepted and ignored."));
        }
    }

    fn set_delimiter(&mut self, delim: String) {
        self.msg(&self.palette.muted(&format!("Changed delimiter to {delim}")));
        self.edit.write().unwrap().delimiter = delim;
    }

    fn delimiter(&self) -> String {
        self.edit.read().unwrap().delimiter.clone()
    }

    /// Splits and runs a SQL script. Returns false if a statement failed (and stopped the script).
    pub fn run_sql(&mut self, text: &str, force_vertical: Option<bool>) -> bool {
        let backend = self.conn.backend();
        let stmts = split::split(text, backend, &self.delimiter());
        self.last_query = Some(text.to_string());
        let mut ok = true;
        for st in stmts {
            let vertical = force_vertical.unwrap_or(st.terminator == Terminator::Vertical);
            if !self.run_statement(&st.text, vertical) {
                ok = false;
                if !self.continue_on_error {
                    break;
                }
            }
        }
        ok
    }

    fn confirm(&self, question: &str) -> bool {
        if !self.interactive || !std::io::stdin().is_terminal() {
            return true;
        }
        print!("{} {} ", question, self.palette.muted("[y/N]"));
        let _ = std::io::stdout().flush();
        let mut ans = String::new();
        if std::io::stdin().read_line(&mut ans).is_err() {
            return false;
        }
        matches!(ans.trim().to_ascii_lowercase().as_str(), "y" | "yes")
    }

    pub fn run_statement(&mut self, sql: &str, vertical: bool) -> bool {
        let backend = self.conn.backend();
        if self.readonly && !classify::is_read_only(sql, backend) {
            self.fail("Read-only mode: statement refused (use \\readonly off to allow writes)");
            self.last = Some((Duration::ZERO, false));
            return false;
        }
        if let Some(d) = classify::destructive(sql, backend, &self.config.main.destructive_warning)
            && self.interactive && std::io::stdin().is_terminal() {
                eprintln!("{} {}", self.palette.warning(&format!("{} Destructive statement:", crate::icons::get().warning)), self.palette.warning(&d.reason));
                eprintln!("  {}", render_sql(&truncate_sql(sql, 400), backend, &self.palette));
                if !self.confirm(&self.palette.warning("Do you want to proceed?")) {
                    self.msg(&self.palette.muted("Aborted."));
                    return true;
                }
            }

        let live = (!self.interactive && self.opts.format.is_machine() && !self.sinks.is_active())
            .then(|| self.plain_opts());
        let outcome = self.execute_streaming(sql, live);
        self.after_execute(sql, &outcome);
        self.present(sql, &outcome, vertical);
        if outcome.result.is_err() {
            self.count_error();
        }
        outcome.result.is_ok()
    }

    fn after_execute(&mut self, sql: &str, outcome: &Outcome) {
        let backend = self.conn.backend();
        self.last = Some((outcome.elapsed, outcome.result.is_ok()));
        if self.config.main.log_queries {
            log_query(&self.config.log_path(), sql, outcome);
        }
        if outcome.result.is_err() {
            return;
        }
        if classify::use_database(sql, backend).is_some()
            && let Some(db) = self.conn.info().database.clone() {
                self.spec.database = Some(db);
            }
        if self.config.main.auto_refresh_catalog && classify::changes_schema(sql, backend) {
            self.refresh_catalog();
        }
    }

    /// With `live`, rows are written to stdout in that format as they arrive instead of being kept.
    fn execute_streaming(&mut self, sql: &str, live: Option<OutputOptions>) -> Outcome {
        let row_limit = if self.interactive && std::io::stdin().is_terminal() { self.config.main.row_limit } else { 0 };
        let cancel = self.conn.cancel_handle();
        let palette = self.palette.clone();
        let conn = &mut self.conn;
        let started = Instant::now();
        self.rt.block_on(async move {
            let (tx, mut rx) = mpsc::channel::<ExecEvent>(32);
            let exec = async move {
                let tx = tx;
                conn.execute(sql, &tx).await
            };
            tokio::pin!(exec);
            let ctrl_c = tokio::signal::ctrl_c();
            tokio::pin!(ctrl_c);
            let mut blocks: Vec<Block> = Vec::new();
            let mut notices = Vec::new();
            let mut result = None;
            let mut rx_open = true;
            let mut cancelled = false;
            let mut discard = false;
            let mut truncated = None;
            let mut stdout_closed = false;
            let mut asked = false;
            let mut waited = Duration::ZERO;
            let mut stream: Option<output::Stream> = None;
            loop {
                tokio::select! {
                    r = &mut exec, if result.is_none() => result = Some(r),
                    ev = rx.recv(), if rx_open => match ev {
                        None => rx_open = false,
                        Some(ExecEvent::Columns(columns)) => {
                            if let Some(opts) = &live {
                                let ended = stream.take().map(output::Stream::close).unwrap_or_default();
                                let (next, head) = output::Stream::open(columns.clone(), opts.clone());
                                stream = Some(next);
                                stdout_closed |= write_stdout(&(ended + &head)).is_err();
                            }
                            blocks.push(Block { columns, rows: Vec::new(), summary: Summary::default() });
                        }
                        Some(ExecEvent::Rows(mut rows)) => {
                            if discard {
                                continue;
                            }
                            if blocks.is_empty() {
                                blocks.push(Block { columns: Vec::new(), rows: Vec::new(), summary: Summary::default() });
                            }
                            let b = blocks.last_mut().unwrap();
                            if live.is_some() {
                                let part = stream.as_mut().map(|s| s.rows(&rows)).unwrap_or_default();
                                stdout_closed |= write_stdout(&part).is_err();
                                // Nobody is reading any more (`| head`), so the rest isn't worth fetching.
                                if stdout_closed {
                                    discard = true;
                                    let _ = cancel.cancel().await;
                                    rx.close();
                                }
                                continue;
                            }
                            b.rows.append(&mut rows);
                            if row_limit > 0 && !asked && b.rows.len() > row_limit {
                                asked = true;
                                let q = format!(
                                    "{} {}",
                                    palette.warning(&format!("The result has more than {row_limit} rows.")),
                                    "Fetch and show all of them?"
                                );
                                let asked_at = Instant::now();
                                let fetch_all = ask_blocking(&q, &palette);
                                waited += asked_at.elapsed();
                                if !fetch_all {
                                    b.rows.truncate(row_limit);
                                    truncated = Some(row_limit);
                                    discard = true;
                                    let _ = cancel.cancel().await;
                                    rx.close();
                                }
                            }
                        }
                        Some(ExecEvent::Done(s)) => {
                            match blocks.last_mut() {
                                Some(b) if b.summary == Summary::default() => b.summary = s,
                                _ => blocks.push(Block { columns: Vec::new(), rows: Vec::new(), summary: s }),
                            }
                        }
                        Some(ExecEvent::Notice(n)) => notices.push(n),
                    },
                    _ = &mut ctrl_c, if !cancelled => {
                        cancelled = true;
                        let _ = cancel.cancel().await;
                    }
                }
                if result.is_some() && !rx_open {
                    break;
                }
            }
            if let Some(s) = stream {
                let _ = write_stdout(&s.close());
            }
            let mut result = result.unwrap_or(Ok(()));
            if (truncated.is_some() || stdout_closed)
                && let Err(e) = &result
                    && (e.kind == ErrorKind::Cancelled || e.message.to_ascii_lowercase().contains("cancel") || e.message.contains("interrupt")) {
                        result = Ok(());
                    }
            Outcome { blocks, notices, result, truncated, streamed: live.is_some(), elapsed: started.elapsed().saturating_sub(waited) }
        })
    }

    fn present(&mut self, sql: &str, o: &Outcome, vertical: bool) {
        let backend = self.conn.backend();
        let mut color = self.color_opts();
        let mut plain = self.plain_opts();
        if vertical {
            color.expanded = Expanded::On;
            plain.expanded = Expanded::On;
        }
        let mut screen = String::new();
        let mut file = String::new();
        for n in &o.notices {
            let line = format!("{}: {}\n", n.severity, n.message);
            screen.push_str(&self.palette.warning(&line));
            file.push_str(&line);
        }
        let n_blocks = o.blocks.len();
        let failed = o.result.is_err();
        for (i, b) in o.blocks.iter().enumerate() {
            if failed && b.rows.is_empty() {
                continue;
            }
            let elapsed = (self.timing && i + 1 == n_blocks).then_some(o.elapsed);
            if !b.columns.is_empty() && !o.streamed {
                screen.push_str(&output::render(&b.columns, &b.rows, &color));
                if self.sinks.is_active() {
                    file.push_str(&output::render(&b.columns, &b.rows, &plain));
                }
            }
            if failed || (self.opts.format.is_machine() && !self.interactive) {
                continue;
            }
            let status = output::render_status(&b.summary, b.rows.len(), elapsed, &color);
            if !status.is_empty() {
                screen.push_str(&status);
                if !status.ends_with('\n') {
                    screen.push('\n');
                }
            }
        }
        if let Some(n) = o.truncated {
            screen.push_str(&self.palette.muted(&format!("(showing the first {n} rows)\n")));
        }
        if let Err(e) = &o.result {
            screen.push_str(&format_error(e, sql, backend, &self.palette));
        } else if o.blocks.is_empty() && self.interactive && !self.opts.format.is_machine() {
            let t = if self.timing { format!(" {} {}", crate::icons::glyph("·"), human_duration(o.elapsed)) } else { String::new() };
            screen.push_str(&self.palette.muted(&format!("OK{t}\n")));
        }

        let redirected = self.sinks.is_redirected_once();
        if let Err(e) = self.sinks.write_result(&file) {
            self.err(&format!("could not write output: {e}"));
        }
        if redirected {
            if let Err(e) = &o.result {
                eprint!("{}", format_error(e, sql, backend, &self.palette));
            }
            return;
        }
        if o.result.is_err() && !self.interactive {
            eprint!("{screen}");
        } else {
            self.out(&screen);
        }
    }

    fn print_titled(&mut self, items: Vec<Titled>) {
        let color = self.color_opts();
        let plain = self.plain_opts();
        let backend = self.conn.backend();
        let mut screen = String::new();
        let mut file = String::new();
        for t in items {
            if let Some(title) = &t.title {
                screen.push_str(&self.palette.accent(title));
                screen.push('\n');
                file.push_str(title);
                file.push('\n');
            }
            if let Some(text) = &t.text {
                screen.push_str(&render_sql(text, backend, &self.palette));
                screen.push('\n');
                file.push_str(text);
                file.push('\n');
            } else if !t.result.columns.is_empty() {
                screen.push_str(&output::render(&t.result.columns, &t.result.rows, &color));
                file.push_str(&output::render(&t.result.columns, &t.result.rows, &plain));
            }
            if let Some(f) = &t.footer {
                screen.push_str(&self.palette.muted(f));
                screen.push('\n');
                file.push_str(f);
                file.push('\n');
            }
        }
        let redirected = self.sinks.is_redirected_once();
        let _ = self.sinks.write_result(&file);
        if !redirected {
            self.out(&screen);
        }
    }

    pub fn run_special(&mut self, cmd: Special) -> Flow {
        let started = Instant::now();
        match self.rt.block_on(introspect::run(&mut self.conn, &cmd)) {
            Ok(Some(items)) => {
                self.last = Some((started.elapsed(), true));
                self.print_titled(items);
                return Flow::Continue;
            }
            Ok(None) => {}
            Err(e) => {
                self.fail(&e.to_string());
                self.last = Some((started.elapsed(), false));
                return Flow::Continue;
            }
        }
        let p = self.palette.clone();
        match cmd {
            Special::Quit => return Flow::Quit,
            Special::Tui => return Flow::Tui,
            Special::Help(topic) => self.print_help(topic.as_deref()),
            Special::Connect { target } => self.connect_to(target),
            Special::Expanded(mode) => {
                let next = mode.unwrap_or(match self.opts.expanded {
                    Expanded::Off => Expanded::On,
                    Expanded::On => Expanded::Auto,
                    Expanded::Auto => Expanded::Off,
                });
                self.opts.expanded = next;
                self.msg(&p.muted(&format!("Expanded display is {}.", match next {
                    Expanded::On => "on",
                    Expanded::Off => "off",
                    Expanded::Auto => "used automatically",
                })));
            }
            Special::Timing(v) => {
                self.timing = v.unwrap_or(!self.timing);
                self.msg(&p.muted(&format!("Timing is {}.", if self.timing { "on" } else { "off" })));
            }
            Special::TableFormat(None) => {
                let names: Vec<String> = TableFormat::ALL
                    .iter()
                    .map(|(n, f)| if *f == self.opts.format { p.accent(n) } else { n.to_string() })
                    .collect();
                self.msg(&format!("Formats: {}", names.join(", ")));
            }
            Special::TableFormat(Some(f)) => {
                self.opts.format = f;
                self.msg(&p.muted(&format!("Output format set to {}.", f.name())));
            }
            Special::Pager(cmd) => {
                self.pager_enabled = true;
                if let Some(c) = cmd {
                    self.msg(&p.muted(&format!("PAGER set to {c}.")));
                    self.pager_cmd = Some(c);
                } else {
                    self.msg(&p.muted("Pager enabled."));
                }
            }
            Special::NoPager => {
                self.pager_enabled = false;
                self.msg(&p.muted("Pager disabled."));
            }
            Special::Tee { path, overwrite } => match self.sinks.tee(&path, overwrite) {
                Ok(()) => self.msg(&p.muted(&format!("Logging results to {path}."))),
                Err(e) => self.fail(&format!("{path}: {e}")),
            },
            Special::NoTee => {
                self.sinks.notee();
                self.msg(&p.muted("Stopped logging results."));
            }
            Special::Once { path, overwrite } => {
                if let Err(e) = self.sinks.once(&path, overwrite) {
                    self.fail(&format!("{path}: {e}"));
                }
            }
            Special::PipeOnce { command } => self.sinks.pipe_once(&command),
            Special::Edit { file, query } => self.edit_external(file, query),
            Special::Source { path, opts } => {
                let saved = self.last_query.clone();
                let (_, flow) = self.script(Some(Path::new(&path)), opts, Surface::Repl);
                self.last_query = saved;
                return flow;
            }
            Special::Clip { query } => {
                let text = query.or_else(|| self.last_query.clone()).unwrap_or_default();
                match arboard::Clipboard::new().and_then(|mut c| c.set_text(text)) {
                    Ok(()) => self.msg(&p.muted("Copied to clipboard.")),
                    Err(e) => self.fail(&format!("clipboard unavailable: {e}")),
                }
            }
            Special::Watch { seconds, clear, query } => {
                let q = query.or_else(|| self.last_query.clone());
                match q {
                    Some(q) => self.watch(&q, seconds, clear),
                    None => self.fail("nothing to watch: give a query or run one first"),
                }
            }
            Special::Favorite { name: None, .. } => self.list_favorites(),
            Special::Favorite { name: Some(name), args } => match self.favorites.expand(&name, &args) {
                Ok(sql) => {
                    if !self.config.main.less_chatty {
                        self.msg(&format!("{} {}", p.muted(">"), render_sql(&sql, self.conn.backend(), &p)));
                    }
                    self.run_sql(&sql, None);
                }
                Err(e) => self.fail(&e.to_string()),
            },
            Special::FavoriteSave { name, query } => {
                self.favorites.queries.insert(name.clone(), query);
                match self.favorites.save() {
                    Ok(()) => {
                        self.msg(&p.success(&format!("Saved favorite '{name}'.")));
                        self.sync_extras();
                    }
                    Err(e) => self.fail(&e.to_string()),
                }
            }
            Special::FavoriteDelete { name } => {
                if self.favorites.queries.remove(&name).is_none() {
                    self.fail(&format!("no favorite named '{name}'"));
                } else if let Err(e) = self.favorites.save() {
                    self.fail(&e.to_string());
                } else {
                    self.msg(&p.muted(&format!("Deleted favorite '{name}'.")));
                    self.sync_extras();
                }
            }
            Special::Refresh => {
                self.refresh_catalog();
                self.msg(&p.muted(&crate::icons::plain("Refreshing completions in the background…")));
            }
            Special::System { command } => {
                let status = std::process::Command::new("sh").arg("-c").arg(&command).status();
                if let Err(e) = status {
                    self.fail(&e.to_string());
                }
            }
            Special::Echo(text) => self.msg(&text),
            Special::Prompt(fmt) => {
                self.prompt_format = fmt.unwrap_or_else(|| "auto".into());
                self.msg(&p.muted(&format!("Prompt set to {:?}.", self.prompt_format)));
            }
            Special::Delimiter(d) => self.set_delimiter(d),
            Special::Theme(None) => {
                let names = crate::theme::list_all(&self.config.themes_dir());
                let names: Vec<String> =
                    names.iter().map(|n| if *n == self.palette.theme.name { p.accent(n) } else { n.clone() }).collect();
                self.msg(&format!("Themes: {}", names.join(", ")));
            }
            Special::Theme(Some(name)) => match crate::theme::load(&name, &self.config.themes_dir()) {
                Ok(theme) => {
                    self.set_theme(theme);
                    self.msg(&self.palette.success(&format!("Theme set to {name}.")));
                }
                Err(e) => self.fail(&e.to_string()),
            },
            Special::Format { query } => {
                let q = query.or_else(|| self.last_query.clone()).unwrap_or_default();
                let formatted = crate::sql::format::format_sql(&q, self.conn.backend(), &Default::default());
                self.msg(&render_sql(&formatted, self.conn.backend(), &p));
                self.pending_buffer = Some(formatted);
            }
            Special::Explain { analyze, query } => {
                let started = Instant::now();
                match self.rt.block_on(self.conn.explain(&query, analyze)) {
                    Ok(plan) => {
                        let mut s = String::new();
                        render_plan(&plan, "", true, true, &p, &mut s);
                        if self.timing {
                            s.push_str(&p.muted(&format!("{}\n", human_duration(started.elapsed()))));
                        }
                        self.out(&s);
                    }
                    Err(e) => {
                        eprint!("{}", format_error(&e, &query, self.conn.backend(), &p));
                        self.count_error();
                    }
                }
            }
            Special::ReadOnly(v) => self.set_readonly(v.unwrap_or(!self.readonly)),
            Special::Export { format, path, query } => self.export(format, &path, &query),
            Special::Dump(a) => {
                if self.conn.in_transaction() {
                    eprintln!("{}", p.warning("The dump reads on its own connection: it sees committed data only, not this transaction's changes."));
                }
                let _ = self.dump_cmd(&a);
            }
            Special::Copy(a) => self.copy_cmd(&a),
            Special::LoadExtension { path } => match self.rt.block_on(self.conn.load_extension(&path)) {
                Ok(()) => self.msg(&p.muted(&format!("Loaded {path}."))),
                Err(e) => self.fail(&e.to_string()),
            },
            Special::History(n) => {
                let n = n.unwrap_or(20);
                let start = self.history_snapshot.len().saturating_sub(n);
                let mut s = String::new();
                for (i, h) in self.history_snapshot[start..].iter().enumerate() {
                    s.push_str(&p.muted(&format!("{:>5}  ", start + i + 1)));
                    s.push_str(&render_sql(h, self.conn.backend(), &p));
                    s.push('\n');
                }
                self.out(&s);
            }
            Special::Llm { question } => self.ask_llm(&question),
            Special::Set { name, value } => self.set_variable(&name, value.as_deref()),
            Special::Unset { name } => self.set_variable(&name, Some("off")),
            other => self.fail(&format!("{other:?} is not available here")),
        }
        Flow::Continue
    }

    fn ask_llm(&mut self, question: &str) {
        let p = self.palette.clone();
        let catalog = self.current_catalog();
        let version = self.conn.info().version.clone();
        let llm = self.config.llm.clone();
        if let Err(e) = crate::llm::check(&llm) {
            self.fail(&e.to_string());
            return;
        }
        let spinner = super::spinner::Spinner::start(crate::icons::plain(&format!("Asking {}…", crate::llm::describe(&llm))).into_owned(), p.clone());
        let req = crate::llm::Request { question, backend: self.conn.backend(), server_version: &version, catalog: catalog.as_deref() };
        let answer = crate::llm::ask(&llm, &req);
        spinner.stop();
        match answer {
            Ok(a) if a.sql.is_empty() => self.msg(&a.explanation),
            Ok(a) => {
                if !a.explanation.is_empty() {
                    self.msg(&p.muted(&a.explanation));
                }
                self.msg(&p.muted("Review the query below and press Enter to run it."));
                self.pending_buffer = Some(a.sql);
            }
            Err(e) => self.fail(&e.to_string()),
        }
    }

    pub fn set_theme(&mut self, theme: crate::theme::Theme) {
        self.palette = Palette::new(theme.clone(), self.palette.depth);
        self.opts.theme = Arc::new(theme);
        self.edit.write().unwrap().palette = self.palette.clone();
    }

    fn set_readonly(&mut self, on: bool) {
        let sql = match (self.conn.backend(), on) {
            (Backend::Postgres, true) => "SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY",
            (Backend::Postgres, false) => "SET SESSION CHARACTERISTICS AS TRANSACTION READ WRITE",
            (Backend::MySql, true) => "SET SESSION TRANSACTION READ ONLY",
            (Backend::MySql, false) => "SET SESSION TRANSACTION READ WRITE",
            (Backend::Sqlite, true) => "PRAGMA query_only = ON",
            (Backend::Sqlite, false) => "PRAGMA query_only = OFF",
        };
        match self.rt.block_on(self.conn.query(sql)) {
            Ok(_) => {
                self.readonly = on;
                self.msg(&self.palette.muted(&format!("Read-only mode {}.", if on { "on" } else { "off" })));
            }
            Err(e) => self.fail(&e.to_string()),
        }
    }

    fn sync_extras(&self) {
        let mut st = self.edit.write().unwrap();
        if let Some(c) = &st.completer {
            let mut extras = c.extras.clone();
            extras.favorites = self.favorites.queries.keys().cloned().collect();
            let nc = Completer::new(c.backend, c.catalog.clone(), c.options.clone(), extras);
            st.completer = Some(Arc::new(nc));
        }
    }

    fn list_favorites(&self) {
        let p = &self.palette;
        if self.favorites.queries.is_empty() {
            self.msg(&p.muted("No favorite queries. Save one with \\fs name query"));
            return;
        }
        let mut s = String::new();
        for (name, q) in &self.favorites.queries {
            s.push_str(&p.accent(name));
            s.push('\n');
            s.push_str("  ");
            s.push_str(&render_sql(q, self.conn.backend(), p));
            s.push('\n');
        }
        self.out(&s);
    }

    fn print_help(&self, topic: Option<&str>) {
        let p = &self.palette;
        let backend = self.conn.backend();
        let mut s = String::new();
        let topic = topic.map(|t| t.to_ascii_lowercase());
        let mut last_cat = None;
        for spec in special::registry() {
            if !spec.backends.is_empty() && !spec.backends.contains(&backend) {
                continue;
            }
            if let Some(t) = &topic {
                let hit = spec.names.iter().any(|n| n.to_ascii_lowercase().contains(t.as_str()))
                    || spec.description.to_ascii_lowercase().contains(t.as_str());
                if !hit {
                    continue;
                }
            }
            if last_cat != Some(spec.category) {
                s.push_str(&p.accent(&format!("\n{:?}\n", spec.category)));
                last_cat = Some(spec.category);
            }
            let names = spec.names.join(", ");
            s.push_str(&format!(
                "  {:<28} {}\n",
                p.paint(p.fg(p.theme.accent2), &pad(spec.syntax, 28)),
                spec.description
            ));
            if spec.names.len() > 1 {
                s.push_str(&p.muted(&format!("  {:<28} aliases: {names}\n", "")));
            }
        }
        if topic.is_none() {
            s.push_str(&p.muted(
                "\nKeys: Tab complete · Ctrl-R history search · Alt-Enter run now · F2 smart completion · F3 multi-line · F4 vi/emacs · Ctrl-D quit\n",
            ));
        }
        self.out(&crate::icons::plain(&s));
    }

    fn connect_to(&mut self, target: Option<String>) {
        let p = self.palette.clone();
        let Some(target) = target else {
            let db = self.conn.info().database.clone().unwrap_or_default();
            self.msg(&format!("You are connected to {} {}", p.accent(&self.spec.display_url()), p.muted(&format!("(database {db})"))));
            return;
        };
        let mut password_command = None;
        let saved_name = self.config.connections.contains_key(&target).then(|| target.clone());
        let new_spec = if let Some(saved) = self.config.connections.get(&target) {
            match crate::cli::saved_spec(&target, saved) {
                Ok((spec, command)) => {
                    password_command = command;
                    Some(spec)
                }
                Err(e) => {
                    self.fail(&format!("{e:#}"));
                    return;
                }
            }
        } else if target.contains("://") || crate::conn::url::looks_like_sqlite_path(&target)
            || (self.conn.backend() == Backend::Sqlite)
        {
            match ConnSpec::parse(&target).or_else(|_| Ok::<_, String>(ConnSpec::sqlite(crate::conn::url::expand_tilde(&target)))) {
                Ok(mut s) => {
                    if s.backend == self.spec.backend && s.password.is_none() && s.user == self.spec.user {
                        s.password = self.spec.password.clone();
                    }
                    Some(s)
                }
                Err(e) => {
                    self.fail(&e.to_string());
                    return;
                }
            }
        } else {
            None
        };
        match new_spec {
            Some(mut spec) => {
                if spec.backend != Backend::Sqlite {
                    crate::conn::passfile::apply_defaults(&mut spec);
                }
                match self.rt.block_on(crate::cli::open(spec, password_command.as_deref(), false, true)) {
                Ok(opened) => {
                    self.conn = opened.conn;
                    self.saved_name = saved_name;
                    self.readonly |= opened.spec.readonly;
                    self.spec = opened.spec;
                    self.tunnel = opened.tunnel;
                    self.edit.write().unwrap().backend = self.conn.backend();
                    self.opts.backend = self.conn.backend();
                    self.msg(&p.success(&format!("Connected to {}", self.spec.display_url())));
                    self.refresh_catalog();
                }
                Err(e) => self.fail(&format!("{e:#}")),
                }
            }
            None => match self.rt.block_on(self.conn.change_database(&target)) {
                Ok(()) => {
                    self.spec.database = Some(target.clone());
                    self.msg(&p.success(&format!("You are now connected to database \"{target}\"")));
                    self.refresh_catalog();
                }
                Err(e) => self.fail(&e.to_string()),
            },
        }
    }

    fn edit_external(&mut self, file: Option<String>, query: Option<String>) {
        let editor = std::env::var("VISUAL").or_else(|_| std::env::var("EDITOR")).unwrap_or_else(|_| "vi".into());
        let (path, temp) = match &file {
            Some(f) => (crate::conn::url::expand_tilde(f), false),
            None => {
                let path = std::env::temp_dir().join(format!("quarry-{}.sql", std::process::id()));
                let initial = query.or_else(|| self.last_query.clone()).unwrap_or_default();
                if let Err(e) = write_private(&path, &initial) {
                    self.fail(&e.to_string());
                    return;
                }
                (path, true)
            }
        };
        let mut parts = shell_words::split(&editor).unwrap_or_else(|_| vec![editor.clone()]);
        let prog = parts.remove(0);
        let status = std::process::Command::new(prog).args(parts).arg(&path).status();
        match status {
            Ok(s) if s.success() => match std::fs::read_to_string(&path) {
                Ok(text) => self.pending_buffer = Some(text.trim_end().to_string()),
                Err(e) => self.fail(&e.to_string()),
            },
            Ok(s) => self.fail(&format!("editor exited with {s}")),
            Err(e) => self.fail(&format!("could not start editor '{editor}': {e}")),
        }
        if temp {
            let _ = std::fs::remove_file(&path);
        }
    }

    /// Runs a script file (`None`: stdin) through the importer: SQL mixed with client commands on
    /// their own lines, as psql and mysql input files are. Stops at the first error unless
    /// `continue_on_error`, and at `\q`, which it passes on.
    pub fn import_script(&mut self, path: Option<&Path>, opts: ImportOptions) -> (bool, Flow) {
        self.script(path, opts, Surface::Cli)
    }

    fn script(&mut self, path: Option<&Path>, opts: ImportOptions, surface: Surface) -> (bool, Flow) {
        self.script_dirs.push(path.and_then(Path::parent).map(Path::to_path_buf));
        let r = self.run_import(path, opts, surface);
        self.script_dirs.pop();
        r
    }

    fn run_import(&mut self, path: Option<&Path>, mut opts: ImportOptions, surface: Surface) -> (bool, Flow) {
        let before = self.errors.get();
        let backend = self.conn.backend();
        let delimiter = self.delimiter();
        opts.read_only = self.readonly;
        if self.continue_on_error {
            opts.on_error = OnError::Continue;
        }
        let spool = match path {
            None if opts.tx != TxMode::None && !std::io::stdin().is_terminal() => match self.spool_stdin() {
                Some(Ok(s)) => Some(s),
                Some(Err(e)) => {
                    self.fail(&format!("stdin: {e}"));
                    return (false, Flow::Continue);
                }
                None => {
                    self.fail("Cancelled; nothing was executed.");
                    return (false, Flow::Continue);
                }
            },
            _ => None,
        };
        let path = path.or(spool.as_ref().map(|s| s.path.as_path()));
        let scan = match path {
            Some(p) => {
                let name = match &spool {
                    Some(_) => "stdin".to_string(),
                    None => p.file_name().map_or_else(|| p.display().to_string(), |n| n.to_string_lossy().into_owned()),
                };
                match self.prescan(p, &name, backend, &delimiter) {
                    Some(Ok(scan)) => Some(scan),
                    Some(Err(e)) => {
                        self.fail(&e.to_string());
                        return (false, Flow::Continue);
                    }
                    None => {
                        self.fail("Cancelled; nothing was executed.");
                        return (false, Flow::Continue);
                    }
                }
            }
            None => None,
        };
        if let (Some(p), Some(scan)) = (path, &scan)
            && spool.is_none()
            && !opts.dry_run
            && !self.confirm_destructive(p, scan)
        {
            self.msg(&self.palette.muted("Aborted."));
            return (true, Flow::Continue);
        }
        let input = match path {
            Some(p) => input::open_scanned(p).map(|mut i| {
                if spool.is_some() {
                    i.info.path = None;
                }
                i
            }),
            None => input::stdin(),
        };
        let input = match input {
            Ok(i) => i,
            Err(e) => {
                self.fail(&e.to_string());
                return (false, Flow::Continue);
            }
        };
        let had_ddl = scan.as_ref().is_some_and(|s| s.ddl.is_some());
        let (mut on_error, dry_run) = (opts.on_error, opts.dry_run);
        let mut importer = Importer::new(input, scan, backend, &delimiter, self.spec.label(), opts);
        // Rows written straight to a terminal would be erased by the progress lines redrawn on stderr.
        let terminals = std::io::stdout().is_terminal() && std::io::stderr().is_terminal();
        let live = (!self.interactive && self.opts.format.is_machine() && !self.sinks.is_active() && !terminals)
            .then(|| self.plain_opts());
        let limit = if self.interactive && std::io::stdin().is_terminal() { self.config.main.row_limit } else { 0 };
        let shown = Arc::new(Mutex::new(Shown { live, limit, ..Default::default() }));
        let sink = shown.clone();
        importer.show_results(Box::new(move |ev| sink.lock().unwrap_or_else(PoisonError::into_inner).event(ev)));
        let mut log = (self.config.main.log_queries && !dry_run).then(|| open_log(&self.config.log_path())).flatten().map(std::io::BufWriter::new);
        let sink = shown.clone();
        importer.on_statement(Box::new(move |d| {
            if !d.notices.is_empty() {
                sink.lock().unwrap_or_else(PoisonError::into_inner).notices.extend(d.notices.iter().cloned());
            }
            if let Some(log) = log.as_mut()
                && !crate::repl::editing::is_sensitive(d.sql)
            {
                let status = d.error.map_or("ok".to_string(), |e| format!("error: {}", e.message.replace('\n', " ")));
                write_log(log, d.elapsed, &status, d.sql);
            }
        }));

        let mut view = Some(ProgressView::start(importer.progress(), self.palette.clone()));
        let mut ctrl_c = Box::pin(tokio::signal::ctrl_c());
        let mut flow = Flow::Continue;
        let outcome = loop {
            let cancel = self.conn.cancel_handle();
            let conn = &mut self.conn;
            let (step, interrupted) = self.rt.block_on(async {
                let step = importer.step(conn);
                tokio::pin!(step);
                tokio::select! {
                    s = &mut step => (s, false),
                    _ = &mut ctrl_c => {
                        let _ = cancel.cancel().await;
                        (step.await, true)
                    }
                }
            });
            self.show_results(&shown, &mut view, &importer);
            match step {
                Step::Finished(o) => break *o,
                _ if interrupted => break self.rt.block_on(importer.abort(&mut self.conn)),
                Step::Running => {}
                Step::Meta { text, line } => {
                    view.take().map(ProgressView::finish);
                    let guard = on_error == OnError::Continue && backend == Backend::Postgres && self.conn.in_transaction();
                    if guard {
                        let _ = self.rt.block_on(self.conn.query("SAVEPOINT quarry_command"));
                    }
                    let (ok, next) = self.handle_input_checked(&text);
                    let wanted = if self.continue_on_error { OnError::Continue } else { OnError::Stop };
                    if wanted != on_error {
                        importer.set_on_error(wanted);
                        on_error = wanted;
                    }
                    if guard {
                        let end = if ok { "RELEASE SAVEPOINT quarry_command" } else { "ROLLBACK TO SAVEPOINT quarry_command" };
                        let _ = self.rt.block_on(self.conn.query(end));
                    }
                    if let Flow::Quit = next {
                        flow = Flow::Quit;
                        break self.rt.block_on(importer.end_here(&mut self.conn));
                    }
                    if !ok && on_error == OnError::Stop {
                        let o = self.rt.block_on(importer.abort(&mut self.conn));
                        break command_failed(o, &text, line);
                    }
                    view = Some(ProgressView::start(importer.progress(), self.palette.clone()));
                }
            }
            if let Some(v) = &view {
                let now = importer.progress();
                v.update(|p| *p = now);
            }
        };
        drop(view);
        if let Some(s) = shown.lock().unwrap_or_else(PoisonError::into_inner).stream.take() {
            let _ = write_stdout(&s.close());
        }

        let done = matches!(outcome.result, OutcomeKind::Done { .. });
        let errors = outcome.progress.errors.max(u64::from(!done));
        self.errors.set(self.errors.get() + errors as usize);
        for f in importer.failures() {
            let code = f.code.as_deref().map_or("ERROR".to_string(), |c| format!("ERROR {c}"));
            let at = f.location.as_deref().unwrap_or("");
            self.err(&format!("{} {at}  {code}  {}", crate::icons::get().error, f.message));
        }
        if std::io::stderr().is_terminal() || errors > 0 || dry_run {
            eprintln!("{}", render_outcome(&outcome, terminal_width(), &self.palette, surface));
        }
        self.last = Some((outcome.elapsed, errors == 0));
        if let Some(db) = self.conn.info().database.clone() {
            self.spec.database = Some(db);
        }
        if had_ddl && self.interactive && self.config.main.auto_refresh_catalog {
            self.refresh_catalog();
        }
        (self.errors.get() == before, flow)
    }

    /// Prints the rows the script's statements returned since the last step, with the progress
    /// lines out of the way.
    fn show_results(&mut self, shown: &Mutex<Shown>, view: &mut Option<ProgressView>, importer: &Importer) {
        let (blocks, notices, truncated) = {
            let mut s = shown.lock().unwrap_or_else(PoisonError::into_inner);
            (std::mem::take(&mut s.blocks), std::mem::take(&mut s.notices), s.truncated.take())
        };
        if blocks.is_empty() && notices.is_empty() {
            return;
        }
        let paused = view.take().map(ProgressView::finish).is_some();
        // Notices go to stderr, so a machine format on stdout stays parseable.
        for n in &notices {
            eprintln!("{}", self.palette.warning(&format!("{}: {}", n.severity, n.message)));
        }
        let o = Outcome { blocks, notices: Vec::new(), result: Ok(()), truncated, streamed: false, elapsed: Duration::ZERO };
        // A script's statements aren't timed one by one; the summary has the total.
        let timing = std::mem::replace(&mut self.timing, false);
        self.present("", &o, false);
        self.timing = timing;
        if paused {
            *view = Some(ProgressView::start(importer.progress(), self.palette.clone()));
        }
    }

    /// Splits and classifies a script file before it runs, with a spinner when that takes a while.
    /// `None` when Ctrl-C stopped it.
    fn prescan(&self, path: &Path, name: &str, backend: Backend, delimiter: &str) -> Option<std::io::Result<Prescan>> {
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = tokio::sync::oneshot::channel();
        let (file, delim, halt) = (path.to_path_buf(), delimiter.to_string(), stop.clone());
        std::thread::spawn(move || {
            let open = || {
                input::open(&file).map(|mut i| {
                    i.reader = Box::new(Stoppable { inner: i.reader, stop: halt.clone() });
                    i
                })
            };
            let _ = tx.send(import_run::prescan(open, backend, &delim));
        });
        self.wait_cancellable(rx, &stop, &format!("Checking {name}…"), "checking the file stopped unexpectedly")
    }

    /// Copies stdin to a private temp file, so it can be checked first and run in one transaction
    /// like a file. `None` when Ctrl-C stopped it.
    fn spool_stdin(&self) -> Option<std::io::Result<SpoolFile>> {
        let spool = match SpoolFile::create() {
            Ok(s) => s,
            Err(e) => return Some(Err(e)),
        };
        let mut file = match spool.file.try_clone() {
            Ok(f) => f,
            Err(e) => return Some(Err(e)),
        };
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = tokio::sync::oneshot::channel();
        let halt = stop.clone();
        let dir = spool.path.parent().map(Path::to_path_buf).unwrap_or_default();
        std::thread::spawn(move || {
            let _ = tx.send(copy_until(&mut std::io::stdin().lock(), &mut file, &halt, &dir));
        });
        self.wait_cancellable(rx, &stop, "Reading stdin…", "reading stdin stopped unexpectedly").map(|r| r.map(|()| spool))
    }

    fn wait_cancellable<T>(
        &self,
        rx: tokio::sync::oneshot::Receiver<std::io::Result<T>>,
        stop: &AtomicBool,
        label: &str,
        lost: &'static str,
    ) -> Option<std::io::Result<T>> {
        let label = crate::icons::plain(label).into_owned();
        let palette = self.palette.clone();
        self.rt.block_on(async move {
            let ctrl_c = tokio::signal::ctrl_c();
            tokio::pin!(ctrl_c);
            let delay = tokio::time::sleep(Duration::from_millis(200));
            tokio::pin!(delay);
            let mut rx = rx;
            let mut spinner = None;
            loop {
                tokio::select! {
                    r = &mut rx => return Some(r.unwrap_or_else(|_| Err(std::io::Error::other(lost)))),
                    _ = &mut delay, if spinner.is_none() => spinner = Some(super::spinner::Spinner::start(label.clone(), palette.clone())),
                    _ = &mut ctrl_c => {
                        stop.store(true, Ordering::Relaxed);
                        return None;
                    }
                }
            }
        })
    }

    /// One question for every destructive statement in the file, instead of one per statement.
    fn confirm_destructive(&self, path: &Path, scan: &Prescan) -> bool {
        if scan.destructive.is_empty() || self.config.main.destructive_warning.is_empty() || !self.interactive {
            return true;
        }
        let p = &self.palette;
        let n = scan.destructive.len();
        let head = format!("{} {n} destructive statement{} in {}:", crate::icons::get().warning, if n == 1 { "" } else { "s" }, path.display());
        eprintln!("{}", p.warning(&head));
        for f in scan.destructive.iter().take(DESTRUCTIVE_SHOWN) {
            eprintln!("  {} {}", p.muted(&format!("{}:", f.line)), p.warning(&f.what));
        }
        if n > DESTRUCTIVE_SHOWN {
            eprintln!("  {}", p.muted(&crate::icons::plain(&format!("… and {} more", n - DESTRUCTIVE_SHOWN))));
        }
        self.confirm(&p.warning("Do you want to proceed?"))
    }

    fn watch(&mut self, query: &str, seconds: f64, clear: bool) {
        let interval = Duration::from_secs_f64(seconds.max(0.1));
        let p = self.palette.clone();
        loop {
            if clear {
                print!("\x1b[2J\x1b[H");
            }
            println!(
                "{}",
                p.muted(&crate::icons::plain(&format!("Every {seconds}s · {} · Ctrl-C to stop", chrono::Local::now().format("%H:%M:%S"))))
            );
            let saved = std::mem::replace(&mut self.pager_enabled, false);
            let ok = self.run_sql(query, None);
            self.pager_enabled = saved;
            if !ok {
                break;
            }
            let stop = self.rt.block_on(async {
                tokio::select! {
                    _ = tokio::time::sleep(interval) => false,
                    _ = tokio::signal::ctrl_c() => true,
                }
            });
            if stop {
                break;
            }
        }
    }

    fn export(&mut self, format: TableFormat, path: &str, query: &str) {
        let started = Instant::now();
        let dest = crate::conn::url::expand_tilde(path);
        let mut out = match crate::output::file::FileOut::create(&dest, true) {
            Ok(o) => o,
            Err(e) => return self.fail(&format!("{}: {e}", dest.display())),
        };
        let mut opts = self.plain_opts();
        opts.format = format;
        opts.expanded = Expanded::Off;
        opts.max_field_width = None;
        let source = truncate_sql(&query.split_whitespace().collect::<Vec<_>>().join(" "), 48);
        let view = ProgressView::start(Progress::new(TransferKind::Export, source, dest.display().to_string()), self.palette.clone());
        let cancel = self.conn.cancel_handle();
        let conn = &mut self.conn;
        let stream_rows = format.is_machine();
        let (result, cancelled, write_err, rows) = self.rt.block_on(async {
            let (tx, mut rx) = mpsc::channel::<ExecEvent>(32);
            let exec = async move {
                let tx = tx;
                conn.execute(query, &tx).await
            };
            tokio::pin!(exec);
            let ctrl_c = tokio::signal::ctrl_c();
            tokio::pin!(ctrl_c);
            let mut result = None;
            let mut rx_open = true;
            let mut cancelled = false;
            let mut write_err: Option<std::io::Error> = None;
            let mut stream: Option<output::Stream> = None;
            let mut blocks: Vec<(Vec<Column>, Vec<Row>)> = Vec::new();
            let mut rows = 0u64;
            loop {
                tokio::select! {
                    r = &mut exec, if result.is_none() => result = Some(r),
                    ev = rx.recv(), if rx_open => match ev {
                        None => rx_open = false,
                        Some(ExecEvent::Columns(columns)) => {
                            if write_err.is_some() {
                                continue;
                            }
                            if stream_rows {
                                let ended = stream.take().map(output::Stream::close).unwrap_or_default();
                                let (next, head) = output::Stream::open(columns, opts.clone());
                                stream = Some(next);
                                if let Err(e) = out.write_all((ended + &head).as_bytes()) {
                                    write_err = Some(e);
                                }
                            } else {
                                blocks.push((columns, Vec::new()));
                            }
                        }
                        Some(ExecEvent::Rows(mut batch)) => {
                            if write_err.is_some() {
                                continue;
                            }
                            rows += batch.len() as u64;
                            if stream_rows {
                                let part = stream.as_mut().map(|s| s.rows(&batch)).unwrap_or_default();
                                if let Err(e) = out.write_all(part.as_bytes()) {
                                    write_err = Some(e);
                                }
                            } else if let Some((_, r)) = blocks.last_mut() {
                                r.append(&mut batch);
                            }
                            let bytes = out.written();
                            view.update(|p| {
                                p.rows = rows;
                                p.bytes = bytes;
                            });
                            if write_err.is_some() {
                                let _ = cancel.cancel().await;
                            }
                        }
                        Some(_) => {}
                    },
                    _ = &mut ctrl_c, if !cancelled => {
                        cancelled = true;
                        let _ = cancel.cancel().await;
                    }
                }
                if result.is_some() && !rx_open {
                    break;
                }
            }
            if write_err.is_none() {
                let tail = match stream {
                    Some(s) => s.close(),
                    None => blocks.iter().filter(|(c, _)| !c.is_empty()).map(|(c, r)| output::render(c, r, &opts)).collect(),
                };
                if let Err(e) = out.write_all(tail.as_bytes()) {
                    write_err = Some(e);
                }
            }
            (result.unwrap_or(Ok(())), cancelled, write_err, rows)
        });
        let bytes = out.written();
        view.update(|p| {
            p.rows = rows;
            p.bytes = bytes;
        });
        let progress = view.finish();
        let width = terminal_width();
        let failed = |message: String, code: Option<String>, state: &str| {
            OutcomeKind::Failed(Failure {
                location: Some(dest.display().to_string()),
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
        };
        let kept = if dest.exists() { "The existing file was left as it was." } else { "No file was written." };
        let kind = if cancelled {
            OutcomeKind::Cancelled { state: kept.to_string(), resume_hint: None }
        } else if let Some(e) = write_err {
            failed(e.to_string(), None, kept)
        } else if let Err(e) = result {
            drop(out);
            eprint!("{}", format_error(&e, query, self.conn.backend(), &self.palette));
            self.count_error();
            return self.msg(&self.palette.muted(kept));
        } else {
            match out.finish() {
                Ok(_) => OutcomeKind::Done { objects: None, transactions: None },
                Err(e) => failed(e.to_string(), None, kept),
            }
        };
        let ok = matches!(kind, OutcomeKind::Done { .. });
        if !ok {
            self.count_error();
        }
        let outcome = TransferOutcome { progress, elapsed: started.elapsed(), result: kind };
        self.msg(&render_outcome(&outcome, width, &self.palette, Surface::Repl));
    }
}

/// The rows a script's statements return: written as they arrive (`live`), or kept for the
/// session to print between steps.
#[derive(Default)]
struct Shown {
    live: Option<OutputOptions>,
    stream: Option<output::Stream>,
    stdout_closed: bool,
    /// Rows kept per result (0: all).
    limit: usize,
    blocks: Vec<Block>,
    notices: Vec<Notice>,
    truncated: Option<usize>,
}

impl Shown {
    fn event(&mut self, ev: ExecEvent) {
        match ev {
            ExecEvent::Columns(columns) => match &self.live {
                Some(opts) => {
                    let ended = self.stream.take().map(output::Stream::close).unwrap_or_default();
                    let (stream, head) = output::Stream::open(columns, opts.clone());
                    self.stream = Some(stream);
                    self.write(&(ended + &head));
                }
                None => self.blocks.push(Block { columns, rows: Vec::new(), summary: Summary::default() }),
            },
            ExecEvent::Rows(mut rows) => {
                if let Some(s) = self.stream.as_mut() {
                    let part = s.rows(&rows);
                    self.write(&part);
                    return;
                }
                let Some(b) = self.blocks.last_mut() else { return };
                if self.limit > 0 && b.rows.len() + rows.len() > self.limit {
                    rows.truncate(self.limit.saturating_sub(b.rows.len()));
                    self.truncated = Some(self.limit);
                }
                b.rows.append(&mut rows);
            }
            ExecEvent::Done(summary) => match self.stream.take() {
                Some(s) => self.write(&s.close()),
                None => {
                    if let Some(b) = self.blocks.last_mut() {
                        b.summary = summary;
                    }
                }
            },
            ExecEvent::Notice(n) => self.notices.push(n),
        }
    }

    /// Once nobody reads stdout any more (`| head`), the rest is dropped.
    fn write(&mut self, text: &str) {
        if !self.stdout_closed {
            self.stdout_closed = write_stdout(text).is_err();
        }
    }
}

/// stdin kept on disk while a script runs; the file goes away with this value.
struct SpoolFile {
    path: PathBuf,
    file: std::fs::File,
}

impl SpoolFile {
    fn create() -> std::io::Result<SpoolFile> {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let path = std::env::temp_dir().join(format!("quarry-stdin-{}-{nanos}.sql", std::process::id()));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        Ok(SpoolFile { file: opts.open(&path)?, path })
    }
}

impl Drop for SpoolFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

const SPOOL_CHECK_EVERY: u64 = 32 << 20;
const SPOOL_MIN_FREE: u64 = 128 << 20;

fn free_bytes(dir: &Path) -> Option<u64> {
    let out = std::process::Command::new("df").arg("-Pk").arg(dir).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let kb: u64 = text.lines().nth(1)?.split_whitespace().nth(3)?.parse().ok()?;
    Some(kb * 1024)
}

fn copy_until(from: &mut impl Read, to: &mut impl Write, stop: &AtomicBool, dir: &Path) -> std::io::Result<()> {
    let mut buf = vec![0u8; 256 * 1024];
    let (mut copied, mut next_check) = (0u64, SPOOL_CHECK_EVERY);
    while !stop.load(Ordering::Relaxed) {
        let n = match from.read(&mut buf) {
            Ok(0) => return to.flush(),
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        to.write_all(&buf[..n])?;
        copied += n as u64;
        if copied >= next_check {
            next_check = copied + SPOOL_CHECK_EVERY;
            if let Some(free) = free_bytes(dir)
                && free < SPOOL_MIN_FREE.max(copied / 10)
            {
                return Err(std::io::Error::other(format!(
                    "{} is nearly full after copying {} MiB; save the script and use -f FILE, or use --no-transaction to stream it",
                    dir.display(),
                    copied >> 20
                )));
            }
        }
    }
    Err(std::io::Error::other("cancelled"))
}

/// Lets Ctrl-C end a prescan that is still reading.
struct Stoppable {
    inner: Box<dyn BufRead + Send>,
    stop: Arc<AtomicBool>,
}

impl Stoppable {
    fn check(&self) -> std::io::Result<()> {
        match self.stop.load(Ordering::Relaxed) {
            true => Err(std::io::Error::other("cancelled")),
            false => Ok(()),
        }
    }
}

impl Read for Stoppable {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.check()?;
        self.inner.read(buf)
    }
}

impl BufRead for Stoppable {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        self.check()?;
        self.inner.fill_buf()
    }

    fn consume(&mut self, n: usize) {
        self.inner.consume(n);
    }
}

/// A client command in the script failed: the import stopped there as for a failed statement.
fn command_failed(o: TransferOutcome, text: &str, line: u64) -> TransferOutcome {
    let OutcomeKind::Cancelled { state, resume_hint } = o.result else { return o };
    let f = Failure {
        location: Some(format!("{}:{line}", o.progress.source)),
        statement_index: None,
        code: None,
        message: format!("{text} failed"),
        statement: None,
        statement_line: Some(line),
        state,
        hint: resume_hint,
        db_detail: None,
        db_hint: None,
    };
    TransferOutcome { result: OutcomeKind::Failed(f), ..o }
}

fn write_stdout(text: &str) -> std::io::Result<()> {
    let mut so = std::io::stdout().lock();
    so.write_all(text.as_bytes())?;
    so.flush()
}

fn log_query(path: &std::path::Path, sql: &str, o: &Outcome) {
    if crate::repl::editing::is_sensitive(sql) {
        return;
    }
    let status = match &o.result {
        Ok(()) => "ok".to_string(),
        Err(e) => format!("error: {}", e.message.replace('\n', " ")),
    };
    if let Some(mut f) = open_log(path) {
        write_log(&mut f, o.elapsed, &status, sql);
    }
}

fn open_log(path: &std::path::Path) -> Option<std::fs::File> {
    let _ = ensure_dir(path);
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path).ok()
}

fn write_log(f: &mut impl Write, elapsed: Duration, status: &str, sql: &str) {
    let _ = writeln!(f, "{}\t{}\t{}\t{}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"), human_duration(elapsed), status, sql.replace('\n', " "));
}

pub fn install_catalog(edit: &SharedEdit, config: &Config, favorites: &Favorites, catalog: Catalog) {
    let backend = catalog.backend;
    let casing = match config.main.keyword_casing.to_ascii_lowercase().as_str() {
        "upper" => KeywordCasing::Upper,
        "lower" => KeywordCasing::Lower,
        _ => KeywordCasing::Auto,
    };
    let mut st = edit.write().unwrap();
    let options = CompleteOptions {
        keyword_casing: casing,
        smart: st.smart_completion,
        join_suggestions: config.main.join_suggestions,
        ..Default::default()
    };
    let extras = Extras {
        specials: special::registry()
            .iter()
            .filter(|s| s.backends.is_empty() || s.backends.contains(&backend))
            .flat_map(|s| s.names.iter().map(move |n| (n.to_string(), s.description.to_string())))
            .collect(),
        favorites: favorites.queries.keys().cloned().collect(),
        ..Default::default()
    };
    st.completer = Some(Arc::new(Completer::new(backend, Arc::new(catalog), options, extras)));
}

fn ask_blocking(question: &str, p: &Palette) -> bool {
    eprint!("{question} {} ", p.muted("[y/N]"));
    let _ = std::io::stderr().flush();
    let mut ans = String::new();
    std::io::stdin().read_line(&mut ans).is_ok() && matches!(ans.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

fn parse_delimiter_cmd(text: &str) -> Option<String> {
    let rest = text.strip_prefix("delimiter ").or_else(|| text.strip_prefix("DELIMITER "))?;
    let d = rest.trim();
    (!d.is_empty() && !d.contains(char::is_whitespace)).then(|| d.to_string())
}

fn pad(s: &str, w: usize) -> String {
    let width = unicode_width::UnicodeWidthStr::width(s);
    if width >= w { s.to_string() } else { format!("{s}{}", " ".repeat(w - width)) }
}

// Not terminal::size(): without a tty it spawns `tput` twice per call.
pub fn terminal_width() -> usize {
    crossterm::terminal::window_size().map(|s| s.columns as usize).unwrap_or(120).max(20)
}

fn truncate_sql(sql: &str, max: usize) -> String {
    if sql.len() <= max {
        return sql.to_string();
    }
    let mut end = max;
    while !sql.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{}", &sql[..end], crate::icons::glyph("…"))
}

pub fn render_sql(sql: &str, backend: Backend, p: &Palette) -> String {
    if p.depth == ColorDepth::None {
        return sql.to_string();
    }
    let styled = highlight(sql, usize::MAX, backend, p);
    styled.buffer.iter().map(|(style, text)| style.paint(text).to_string()).collect()
}

pub fn format_error(e: &DbError, sql: &str, backend: Backend, p: &Palette) -> String {
    let mut s = String::new();
    let x = crate::icons::get().error;
    let head = match (&e.code, e.kind) {
        (_, ErrorKind::Cancelled) => format!("{x} Cancelled"),
        (Some(code), _) => format!("{x} ERROR {code}"),
        (None, _) => format!("{x} ERROR"),
    };
    s.push_str(&p.error(&head));
    if e.kind != ErrorKind::Cancelled || !e.message.is_empty() {
        s.push_str("  ");
        s.push_str(&e.message);
    }
    s.push('\n');
    if let Some(pos) = e.position.filter(|p| *p > 0) {
        let char_idx = pos - 1;
        let byte_idx = sql.char_indices().nth(char_idx).map(|(i, _)| i).unwrap_or(sql.len());
        let line_start = sql[..byte_idx].rfind('\n').map(|i| i + 1).unwrap_or(0);
        let line_end = sql[byte_idx..].find('\n').map(|i| byte_idx + i).unwrap_or(sql.len());
        let line_no = sql[..line_start].matches('\n').count() + 1;
        let gutter = format!("{line_no:>4} {} ", crate::icons::glyph("│"));
        s.push_str(&p.muted(&gutter));
        s.push_str(&render_sql(&sql[line_start..line_end], backend, p));
        s.push('\n');
        let col = unicode_width::UnicodeWidthStr::width(&sql[line_start..byte_idx]);
        s.push_str(&" ".repeat(unicode_width::UnicodeWidthStr::width(gutter.as_str()) + col));
        s.push_str(&p.error("^"));
        s.push('\n');
    }
    if let Some(d) = &e.detail {
        s.push_str(&p.muted("  detail: "));
        s.push_str(d);
        s.push('\n');
    }
    if let Some(h) = &e.hint {
        s.push_str(&p.info("  hint: "));
        s.push_str(h);
        s.push('\n');
    }
    s
}

pub fn render_plan(node: &PlanNode, prefix: &str, last: bool, root: bool, p: &Palette, out: &mut String) {
    let branch = crate::icons::plain(if root { "" } else if last { "└─ " } else { "├─ " });
    out.push_str(&p.muted(prefix));
    out.push_str(&p.muted(&branch));
    out.push_str(&p.paint(p.fg(p.theme.accent).bold(), &node.label));
    let mut facts = Vec::new();
    if let Some(c) = node.total_cost {
        facts.push(format!("cost {c:.2}"));
    }
    if let Some(r) = node.plan_rows {
        facts.push(format!("rows {r:.0}"));
    }
    if let Some(t) = node.actual_time_ms {
        facts.push(format!("actual {t:.3} ms"));
    }
    if let Some(r) = node.actual_rows {
        facts.push(format!("actual rows {r:.0}"));
    }
    if let Some(l) = node.loops.filter(|l| *l > 1.0) {
        facts.push(format!("loops {l:.0}"));
    }
    if !facts.is_empty() {
        out.push_str(&p.muted(&format!("  ({})", facts.join(&crate::icons::plain(" · ")))));
    }
    out.push('\n');
    let child_prefix = if root { prefix.to_string() } else { format!("{prefix}{}", if last { "   ".into() } else { crate::icons::plain("│  ") }) };
    for (k, v) in &node.details {
        out.push_str(&p.muted(&child_prefix));
        out.push_str(&p.muted(&if node.children.is_empty() { "   ".into() } else { crate::icons::plain("│  ") }));
        out.push_str(&p.paint(p.fg(p.theme.muted), &format!("{k}: ")));
        out.push_str(v);
        out.push('\n');
    }
    let n = node.children.len();
    for (i, c) in node.children.iter().enumerate() {
        render_plan(c, &child_prefix, i + 1 == n, false, p, out);
    }
}

pub fn write_private(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path)?;
    f.write_all(text.as_bytes())
}

pub fn history_path(config: &Config) -> PathBuf {
    config.history_path()
}

pub fn ensure_dir(p: &std::path::Path) -> Result<()> {
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::Theme;

    fn plain() -> Palette {
        Palette::new(Theme::default(), ColorDepth::None)
    }

    #[test]
    fn a_script_result_cut_at_the_row_limit_says_so() {
        use crate::db::Value;
        let mut shown = Shown { limit: 3, ..Default::default() };
        shown.event(ExecEvent::Columns(vec![Column::new("n", "int")]));
        for chunk in [0..2, 2..5] {
            shown.event(ExecEvent::Rows(chunk.map(|i| vec![Value::Int(i)]).collect()));
        }
        assert_eq!(shown.blocks[0].rows.len(), 3);
        assert_eq!(shown.truncated, Some(3), "present() prints '(showing the first 3 rows)' from this");
    }

    #[test]
    fn error_caret_points_at_reported_position() {
        let mut e = DbError::query("syntax error at or near \"FORM\"");
        e.code = Some("42601".into());
        e.position = Some(10);
        let out = format_error(&e, "select 1\nFORM t", Backend::Postgres, &plain());
        let lines: Vec<&str> = out.lines().collect();
        assert!(lines[0].contains("42601"));
        assert_eq!(lines[1], "   2 │ FORM t");
        assert_eq!(lines[2].find('^'), Some(7), "{out}");
    }

    #[test]
    fn delimiter_command() {
        assert_eq!(parse_delimiter_cmd("delimiter //").as_deref(), Some("//"));
        assert_eq!(parse_delimiter_cmd("delimiter"), None);
    }

    #[test]
    fn plan_tree_renders_hierarchy() {
        let plan = PlanNode {
            label: "Hash Join".into(),
            children: vec![
                PlanNode { label: "Seq Scan on a".into(), ..Default::default() },
                PlanNode { label: "Hash".into(), children: vec![PlanNode { label: "Seq Scan on b".into(), ..Default::default() }], ..Default::default() },
            ],
            ..Default::default()
        };
        let mut s = String::new();
        render_plan(&plan, "", true, true, &plain(), &mut s);
        assert_eq!(s, "Hash Join\n├─ Seq Scan on a\n└─ Hash\n   └─ Seq Scan on b\n");
    }
}
