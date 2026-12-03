use std::path::{Path, PathBuf};

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use unicode_width::UnicodeWidthStr;

use super::dialogs::{DialogResult, ModalLayout, centered, frame};
use super::sidebar::compact_count;
use super::widgets::input::Input;
use super::worker::ConnId;
use crate::dump::DumpOptions;
use crate::icons::{self, IconSet};
use crate::import::Compression;
use crate::output::TableFormat;
use crate::output::file::compression_for;
use crate::theme::Theme;

pub const FORMATS: [(TableFormat, &str, &str); 5] = [
    (TableFormat::Csv, "CSV", "csv"),
    (TableFormat::Tsv, "TSV", "tsv"),
    (TableFormat::Json, "JSON", "json"),
    (TableFormat::JsonLines, "JSONL", "jsonl"),
    (TableFormat::SqlInsert, "SQL INSERT", "sql"),
];

const CONTENT: [&str; 3] = ["schema and data", "schema only", "data only"];
const LIST_ROWS: usize = 8;

/// What a transfer dialog was opened on.
#[derive(Clone, Debug, PartialEq)]
pub enum Origin {
    /// A table from the explorer or a table tab; `filter` is the tab's current filter.
    Table { conn: ConnId, schema: String, name: String, estimate: Option<u64>, filter: Option<Filtered> },
    /// A query tab's result, re-run into the file.
    /// `database` and `setup` put the new connection where the tab's session is.
    Query { conn: ConnId, sql: String, database: Option<String>, setup: Option<String> },
    /// A database to dump; `database` overrides the connection's own.
    Database { conn: ConnId, name: String, database: Option<String> },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Filtered {
    pub filter: String,
    pub order: Option<String>,
    /// Rows matching the filter, when the tab has counted them.
    pub count: Option<u64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DumpTable {
    /// As `DumpOptions::tables` takes it: `name` or `schema.name`.
    pub name: String,
    pub estimate: Option<u64>,
    pub checked: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Submit {
    Export { path: PathBuf, format: TableFormat, header: bool, use_filter: bool },
    Dump { path: PathBuf, opts: DumpOptions, rows_estimate: Option<u64> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Field {
    Format,
    File,
    Rows,
    Options,
    Scope,
    Content,
    Batch,
    Tables,
}

pub struct TransferForm {
    pub origin: Origin,
    title: String,
    pub path: Input,
    field: Field,
    pub format: usize,
    pub header: bool,
    pub use_filter: bool,
    pub tables: Vec<DumpTable>,
    pub selected_only: bool,
    pub content: usize,
    pub batch: Input,
    cursor: usize,
    offset: usize,
    /// The file exists and Enter was pressed once: the next Enter replaces it.
    overwrite: bool,
    pub error: Option<String>,
}

impl TransferForm {
    pub fn export(origin: Origin, title: String, default_name: &str) -> Self {
        let use_filter = matches!(&origin, Origin::Table { filter: Some(_), .. });
        TransferForm { use_filter, field: Field::Format, ..Self::base(origin, title, &format!("{default_name}.csv")) }
    }

    pub fn dump(origin: Origin, title: String, default_name: &str, tables: Vec<DumpTable>) -> Self {
        let selected_only = tables.iter().any(|t| t.checked);
        TransferForm { tables, selected_only, field: Field::File, ..Self::base(origin, title, &format!("{default_name}.sql.gz")) }
    }

    fn base(origin: Origin, title: String, path: &str) -> Self {
        TransferForm {
            origin,
            title,
            path: Input::new(path),
            field: Field::File,
            format: 0,
            header: true,
            use_filter: false,
            tables: Vec::new(),
            selected_only: false,
            content: 0,
            batch: Input::new(&DumpOptions::default().rows_per_insert.to_string()),
            cursor: 0,
            offset: 0,
            overwrite: false,
            error: None,
        }
    }

    fn is_dump(&self) -> bool {
        matches!(self.origin, Origin::Database { .. })
    }

    fn fields(&self) -> Vec<Field> {
        if self.is_dump() {
            let mut f = vec![Field::File, Field::Scope, Field::Content];
            if self.content != 1 {
                f.push(Field::Batch);
            }
            if self.selected_only {
                f.push(Field::Tables);
            }
            return f;
        }
        let mut f = vec![Field::Format, Field::File];
        if matches!(&self.origin, Origin::Table { filter: Some(_), .. }) {
            f.push(Field::Rows);
        }
        if self.has_header_option() {
            f.push(Field::Options);
        }
        f
    }

    fn has_header_option(&self) -> bool {
        matches!(FORMATS[self.format].0, TableFormat::Csv | TableFormat::Tsv)
    }

    fn step(&mut self, forward: bool) {
        let fields = self.fields();
        let i = fields.iter().position(|f| *f == self.field).unwrap_or(0);
        let n = fields.len();
        self.field = fields[if forward { (i + 1) % n } else { (i + n - 1) % n }];
    }

    /// Picks a format, carrying the file's extension along (`orders.csv.gz` → `orders.json.gz`).
    fn set_format(&mut self, i: usize) {
        let old = FORMATS[self.format].2;
        self.format = i;
        let path = self.path.value();
        let (stem, compressed) = match [".gz", ".zst"].iter().find(|s| path.to_ascii_lowercase().ends_with(*s)) {
            Some(s) => path.split_at(path.len() - s.len()),
            None => (path.as_str(), ""),
        };
        if let Some(base) = stem.strip_suffix(&format!(".{old}")) {
            self.path.set_value(&format!("{base}.{}{compressed}", FORMATS[i].2));
        }
    }

    fn cycle_format(&mut self, forward: bool) {
        let n = FORMATS.len();
        self.set_format(if forward { (self.format + 1) % n } else { (self.format + n - 1) % n });
    }

    pub fn handle_paste(&mut self, text: &str) {
        match self.field {
            Field::File => {
                self.path.handle_paste(text);
                self.edited();
            }
            Field::Batch => {
                let digits: String = text.chars().filter(char::is_ascii_digit).collect();
                self.batch.handle_paste(&digits);
            }
            _ => {}
        }
    }

    fn edited(&mut self) {
        self.error = None;
        self.overwrite = false;
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> DialogResult<(Origin, Submit)> {
        if !self.fields().contains(&self.field) {
            self.field = self.fields()[0];
        }
        if key.code == KeyCode::Esc && self.overwrite {
            self.edited();
            return DialogResult::None;
        }
        if key.code != KeyCode::Enter {
            self.overwrite = false;
        }
        let list = self.field == Field::Tables;
        match key.code {
            KeyCode::Esc => return DialogResult::Close,
            KeyCode::Enter => return self.submit(),
            KeyCode::Tab if self.field == Field::File => {
                if let Some(done) = complete_path(&self.path.value()) {
                    self.path.set_value(&done);
                    self.edited();
                } else {
                    self.step(true);
                }
            }
            KeyCode::Tab => self.step(true),
            KeyCode::BackTab => self.step(false),
            KeyCode::Down | KeyCode::Char('j') if list && self.cursor + 1 < self.tables.len() => self.cursor += 1,
            KeyCode::Up | KeyCode::Char('k') if list && self.cursor > 0 => self.cursor -= 1,
            KeyCode::Down => self.step(true),
            KeyCode::Up => self.step(false),
            _ => self.field_key(key),
        }
        DialogResult::None
    }

    fn field_key(&mut self, key: KeyEvent) {
        let code = key.code;
        let (back, on) = (
            matches!(code, KeyCode::Left | KeyCode::Char('h')),
            matches!(code, KeyCode::Right | KeyCode::Char('l') | KeyCode::Char(' ')),
        );
        match self.field {
            Field::Format if back || on => self.cycle_format(on),
            Field::File => {
                self.path.handle_key(key);
                self.edited();
            }
            Field::Rows if back || on => self.use_filter = !self.use_filter,
            Field::Options if back || on => self.header = !self.header,
            Field::Scope if back || on => {
                self.selected_only = !self.selected_only;
                self.error = None;
            }
            Field::Content if back || on => self.content = if on { (self.content + 1) % 3 } else { (self.content + 2) % 3 },
            Field::Batch => {
                if !matches!(code, KeyCode::Char(c) if !c.is_ascii_digit()) {
                    self.batch.handle_key(key);
                }
            }
            Field::Tables => match code {
                KeyCode::Char(' ') => {
                    if let Some(t) = self.tables.get_mut(self.cursor) {
                        t.checked = !t.checked;
                    }
                }
                KeyCode::Char('a') => {
                    let all = self.tables.iter().all(|t| t.checked);
                    self.tables.iter_mut().for_each(|t| t.checked = !all);
                }
                KeyCode::PageDown => self.cursor = (self.cursor + LIST_ROWS).min(self.tables.len().saturating_sub(1)),
                KeyCode::PageUp => self.cursor = self.cursor.saturating_sub(LIST_ROWS),
                _ => {}
            },
            _ => {}
        }
    }

    fn submit(&mut self) -> DialogResult<(Origin, Submit)> {
        let typed = self.path.value();
        let typed = typed.trim();
        if typed.is_empty() {
            self.error = Some("Enter a file name".into());
            return DialogResult::None;
        }
        let path = crate::conn::url::expand_tilde(typed);
        if path.is_dir() {
            self.error = Some(format!("{typed} is a directory"));
            return DialogResult::None;
        }
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty() && !d.is_dir()) {
            self.error = Some(format!("No such directory: {}", dir.display()));
            return DialogResult::None;
        }
        let submit = if self.is_dump() {
            let rows_per_insert = match self.batch.value().parse::<usize>() {
                Ok(n) if n > 0 => n,
                _ => {
                    self.error = Some("Rows per INSERT must be a number above 0".into());
                    return DialogResult::None;
                }
            };
            let tables: Vec<String> = if self.selected_only {
                self.tables.iter().filter(|t| t.checked).map(|t| t.name.clone()).collect()
            } else {
                Vec::new()
            };
            if self.selected_only && tables.is_empty() {
                self.error = Some("Check at least one table, or dump the whole database".into());
                return DialogResult::None;
            }
            let opts = DumpOptions { tables, schema_only: self.content == 1, data_only: self.content == 2, rows_per_insert };
            Submit::Dump { path: path.clone(), opts, rows_estimate: self.dump_estimate(self.selected_only) }
        } else {
            Submit::Export { path: path.clone(), format: FORMATS[self.format].0, header: self.header, use_filter: self.use_filter }
        };
        if path.exists() && !self.overwrite {
            self.overwrite = true;
            self.error = None;
            return DialogResult::None;
        }
        DialogResult::Emit((self.origin.clone(), submit))
    }

    /// Estimated rows the dump covers: all tables, or the checked ones.
    fn dump_estimate(&self, checked_only: bool) -> Option<u64> {
        let picked = self.tables.iter().filter(|t| !checked_only || t.checked);
        let known: Vec<u64> = picked.filter_map(|t| t.estimate).collect();
        (!known.is_empty()).then(|| known.iter().sum())
    }

    pub fn render(&mut self, screen: Rect, buf: &mut Buffer, theme: &Theme) -> (ModalLayout, Option<(u16, u16)>) {
        let list = if self.is_dump() && self.selected_only { self.tables.len().clamp(1, LIST_ROWS) as u16 } else { 0 };
        let rows = if self.is_dump() { 5 + list } else { 5 + matches!(self.origin, Origin::Query { .. }) as u16 };
        let area = centered(screen, 74, rows + 6);
        let inner = frame(area, buf, theme, &self.title, theme.border_focus);
        let x = inner.x + 2;
        let vx = x + 10;
        let vw = inner.width.saturating_sub(14);
        let mut y = inner.y + 1;
        let mut cursor = None;
        let label = |buf: &mut Buffer, y: u16, text: &str, focused: bool| {
            let st = if focused { Style::default().fg(theme.accent).add_modifier(Modifier::BOLD) } else { Style::default().fg(theme.muted) };
            buf.set_string(x, y, text, st);
        };
        let quiet = Style::default().fg(theme.muted);
        if !self.is_dump() {
            let focused = self.field == Field::Format;
            label(buf, y, "Format", focused);
            let names: Vec<String> = FORMATS.iter().map(|f| f.1.to_string()).collect();
            radios(buf, vx, y, &names, self.format, focused, theme);
            y += 1;
        }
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
        let target = crate::conn::url::expand_tilde(self.path.value().trim());
        let how = match compression_for(&target) {
            Compression::Gzip => "gzip, from extension",
            Compression::Zstd => "zstd, from extension",
            _ => "uncompressed · .gz or .zst compresses",
        };
        let place = super::jobs::home_relative(&target);
        let room = (vw as usize).saturating_sub(how.width() + 3);
        buf.set_string(vx, y, format!("{} · {how}", shorten_left(&place, room)), quiet);
        y += 1;
        if self.is_dump() {
            y = self.render_dump(buf, theme, (x, vx, vw), y, &mut cursor);
        } else {
            y = self.render_export(buf, theme, (x, vx, vw), y);
        }
        let _ = y;
        let fy = inner.y + inner.height - 1;
        let w = inner.width.saturating_sub(4) as usize;
        let name = Path::new(self.path.value().trim()).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if let Some(e) = &self.error {
            buf.set_stringn(x, fy - 1, format!("{} {e}", icons::get().error), w, Style::default().fg(theme.error));
        } else if self.overwrite {
            let text = format!("{} {name} exists: {} again replaces it, esc keeps it", icons::get().warning, icons::enter());
            buf.set_stringn(x, fy - 1, text, w, Style::default().fg(theme.warning));
        }
        let (go, go_bg) = match (self.overwrite, self.is_dump()) {
            (true, _) => (" Overwrite ", theme.warning),
            (_, true) => (" Dump ", theme.accent),
            _ => (" Export ", theme.accent),
        };
        let cancel = " Cancel ";
        let cx = inner.x + inner.width - cancel.width() as u16 - 2;
        let gx = cx - go.width() as u16 - 1;
        buf.set_string(gx, fy, go, Style::default().bg(go_bg).fg(theme.bg).add_modifier(Modifier::BOLD));
        buf.set_string(cx, fy, cancel, Style::default().bg(theme.highlight).fg(theme.fg));
        let verb = if self.is_dump() { "dump" } else { "export" };
        let hint = match self.field {
            Field::Tables => format!("{} {verb}  space check  a all  tab next", icons::enter()),
            Field::File | Field::Batch => format!("{} {verb}  tab next  esc close", icons::enter()),
            _ => format!("{} {verb}  ←→ change  tab next", icons::enter()),
        };
        buf.set_stringn(x, fy, icons::plain(&hint), gx.saturating_sub(x + 1) as usize, quiet);
        let layout = ModalLayout {
            area,
            yes: Some(Rect { x: gx, y: fy, width: go.width() as u16, height: 1 }),
            cancel: Some(Rect { x: cx, y: fy, width: cancel.width() as u16, height: 1 }),
        };
        (layout, cursor)
    }

    fn render_export(&self, buf: &mut Buffer, theme: &Theme, (x, vx, vw): (u16, u16, u16), mut y: u16) -> u16 {
        let quiet = Style::default().fg(theme.muted);
        let label = |buf: &mut Buffer, y: u16, text: &str, focused: bool| {
            let st = if focused { Style::default().fg(theme.accent).add_modifier(Modifier::BOLD) } else { quiet };
            buf.set_string(x, y, text, st);
        };
        match &self.origin {
            Origin::Query { sql, .. } => {
                label(buf, y, "Query", false);
                let one = sql.split_whitespace().collect::<Vec<_>>().join(" ");
                buf.set_string(vx, y, shorten(&one, vw as usize), Style::default().fg(theme.fg));
                y += 1;
                label(buf, y, "Rows", false);
                buf.set_string(vx, y, "every row · the query runs again on its own connection", quiet);
            }
            Origin::Table { estimate, filter: None, .. } => {
                label(buf, y, "Rows", false);
                let est = estimate.map(|n| format!("  ~{} rows", compact_count(n as i64))).unwrap_or_default();
                buf.set_string(vx, y, "whole table", Style::default().fg(theme.fg));
                buf.set_string(vx + 11, y, est, quiet);
            }
            Origin::Table { estimate, filter: Some(f), .. } => {
                let focused = self.field == Field::Rows;
                label(buf, y, "Rows", focused);
                let est = estimate.map(|n| format!(" ~{}", compact_count(n as i64))).unwrap_or_default();
                let count = f.count.map(|n| format!(" {}", compact_count(n as i64))).unwrap_or_default();
                let names = [format!("whole table{est}"), format!("current filter{count}")];
                let end = radios(buf, vx, y, &names, self.use_filter as usize, focused, theme);
                let room = (vx + vw).saturating_sub(end + 2) as usize;
                if room > 4 {
                    buf.set_string(end + 2, y, shorten(&f.filter, room), quiet);
                }
            }
            Origin::Database { .. } => {}
        }
        y += 1;
        let focused = self.field == Field::Options;
        label(buf, y, "Options", focused);
        match FORMATS[self.format].0 {
            TableFormat::Csv | TableFormat::Tsv => {
                let st = if focused { Style::default().fg(theme.fg).bg(theme.highlight) } else { Style::default().fg(theme.fg) };
                buf.set_string(vx, y, format!("{} header row", if self.header { "[x]" } else { "[ ]" }), st);
            }
            TableFormat::Json => {
                buf.set_string(vx, y, "an array of objects", quiet);
            }
            TableFormat::JsonLines => {
                buf.set_string(vx, y, "one object per line", quiet);
            }
            _ => {
                let into = match &self.origin {
                    Origin::Table { schema, name, .. } => format!("{schema}.{name}"),
                    _ => "query_result".into(),
                };
                buf.set_string(vx, y, shorten(&format!("INSERT INTO {into}, 1 row each"), vw as usize), quiet);
            }
        }
        y + 1
    }

    fn render_dump(&mut self, buf: &mut Buffer, theme: &Theme, (x, vx, vw): (u16, u16, u16), mut y: u16, cursor: &mut Option<(u16, u16)>) -> u16 {
        let quiet = Style::default().fg(theme.muted);
        let label = |buf: &mut Buffer, y: u16, text: &str, focused: bool| {
            let st = if focused { Style::default().fg(theme.accent).add_modifier(Modifier::BOLD) } else { quiet };
            buf.set_string(x, y, text, st);
        };
        let focused = self.field == Field::Scope;
        label(buf, y, "Scope", focused);
        let all = self.dump_estimate(false).map(|n| format!(" ~{}", compact_count(n as i64))).unwrap_or_default();
        let checked = self.tables.iter().filter(|t| t.checked).count();
        let names = [format!("whole database{all}"), format!("selected tables {checked} of {}", self.tables.len())];
        radios(buf, vx, y, &names, self.selected_only as usize, focused, theme);
        y += 1;
        let focused = self.field == Field::Content;
        label(buf, y, "Content", focused);
        let names: Vec<String> = CONTENT.iter().map(|s| s.to_string()).collect();
        radios(buf, vx, y, &names, self.content, focused, theme);
        y += 1;
        let focused = self.field == Field::Batch;
        let applies = self.content != 1;
        label(buf, y, "Batch", focused);
        let field = Rect { x: vx, y, width: 8, height: 1 };
        if focused {
            buf.set_style(field, Style::default().bg(theme.highlight));
        }
        let c = self.batch.render(field, buf, theme, focused);
        if focused {
            *cursor = c;
        }
        if !applies {
            buf.set_style(field, quiet);
        }
        let note = if applies { "rows per INSERT" } else { "rows per INSERT · no data in a schema-only dump" };
        buf.set_string(vx + 9, y, note, quiet);
        y += 1;
        if !self.selected_only {
            return y;
        }
        let focused = self.field == Field::Tables;
        label(buf, y, "Tables", focused);
        if self.tables.is_empty() {
            buf.set_string(vx, y, "no tables loaded for this database", quiet);
            return y + 1;
        }
        self.cursor = self.cursor.min(self.tables.len() - 1);
        if self.cursor < self.offset {
            self.offset = self.cursor;
        } else if self.cursor >= self.offset + LIST_ROWS {
            self.offset = self.cursor + 1 - LIST_ROWS;
        }
        let shown = self.tables.len().min(LIST_ROWS);
        for (i, t) in self.tables.iter().enumerate().skip(self.offset).take(shown) {
            let row = Rect { x: vx, y, width: vw, height: 1 };
            let here = focused && i == self.cursor;
            let bg = if here { theme.selection } else { theme.surface };
            buf.set_style(row, Style::default().bg(bg));
            let mark = if t.checked { "[x]" } else { "[ ]" };
            let st = Style::default().fg(if t.checked { theme.fg } else { theme.muted }).bg(bg);
            buf.set_string(vx + 1, y, mark, Style::default().fg(if t.checked { theme.accent } else { theme.muted }).bg(bg));
            let est = t.estimate.map(|n| format!("~{}", compact_count(n as i64))).unwrap_or_default();
            let name_w = (vw as usize).saturating_sub(est.width() + 7);
            buf.set_string(vx + 5, y, shorten(&t.name, name_w), if here { st.add_modifier(Modifier::BOLD) } else { st });
            buf.set_string(vx + vw - est.width() as u16 - 1, y, &est, Style::default().fg(theme.muted).bg(bg));
            y += 1;
        }
        if self.tables.len() > LIST_ROWS {
            let more = format!("{}–{} of {}", self.offset + 1, self.offset + shown, self.tables.len());
            buf.set_string(x, y - 1, more, quiet);
        }
        y
    }
}

/// `● CSV  ○ TSV …`; returns where the row ends.
fn radios(buf: &mut Buffer, x: u16, y: u16, names: &[String], on: usize, focused: bool, theme: &Theme) -> u16 {
    radio_row(buf, x, y, names, on, focused, &[], theme)
}

/// Like `radios`, with the choices `disabled` marks drawn faint.
#[allow(clippy::too_many_arguments)]
pub(super) fn radio_row(buf: &mut Buffer, x: u16, y: u16, names: &[String], on: usize, focused: bool, disabled: &[bool], theme: &Theme) -> u16 {
    let ascii = icons::current() == IconSet::Ascii;
    let mut cx = x;
    for (i, name) in names.iter().enumerate() {
        let picked = i == on;
        let dot = match (ascii, picked) {
            (true, true) => "(*)",
            (true, false) => "( )",
            (false, true) => "●",
            (false, false) => "○",
        };
        let off = disabled.get(i).copied().unwrap_or(false);
        let dot_st = Style::default().fg(if off { theme.border } else if picked { theme.accent } else { theme.muted });
        let text_st = match (picked, focused) {
            _ if off => Style::default().fg(theme.border),
            (true, true) => Style::default().fg(theme.fg).add_modifier(Modifier::BOLD),
            (true, false) | (false, true) => Style::default().fg(theme.fg),
            (false, false) => Style::default().fg(theme.muted),
        };
        buf.set_string(cx, y, dot, dot_st);
        cx += dot.width() as u16 + 1;
        buf.set_string(cx, y, name, text_st);
        cx += name.width() as u16 + 3;
    }
    cx.saturating_sub(3)
}

pub(super) fn shorten(s: &str, width: usize) -> String {
    if s.width() <= width {
        return s.to_string();
    }
    let mut out = String::new();
    for c in s.chars() {
        if out.width() + c.to_string().width() + 1 > width {
            break;
        }
        out.push(c);
    }
    out.push('…');
    out
}

/// `…/exports/orders.csv`: a path keeps its file name when it is too long.
pub(super) fn shorten_left(s: &str, width: usize) -> String {
    if s.width() <= width {
        return s.to_string();
    }
    let mut tail: Vec<char> = Vec::new();
    for c in s.chars().rev() {
        if tail.iter().collect::<String>().width() + c.to_string().width() + 1 > width {
            break;
        }
        tail.push(c);
    }
    std::iter::once('…').chain(tail.into_iter().rev()).collect()
}

/// Completes a typed path as far as it is unambiguous; `None` when there is nothing to add.
pub fn complete_path(typed: &str) -> Option<String> {
    let (dir_part, prefix) = match typed.rfind('/') {
        Some(i) => typed.split_at(i + 1),
        None => ("", typed),
    };
    let dir = match dir_part {
        "" => PathBuf::from("."),
        d => crate::conn::url::expand_tilde(d),
    };
    let mut matches: Vec<(String, bool)> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path().is_dir()))
        .filter(|(n, _)| n.starts_with(prefix) && (prefix.starts_with('.') || !n.starts_with('.')))
        .collect();
    matches.sort();
    let done = match matches.as_slice() {
        [] => return None,
        [(name, dir)] => format!("{dir_part}{name}{}", if *dir { "/" } else { "" }),
        [(first, _), rest @ ..] => {
            let common = rest.iter().fold(first.clone(), |acc, (n, _)| {
                acc.chars().zip(n.chars()).take_while(|(a, b)| a == b).map(|(a, _)| a).collect()
            });
            format!("{dir_part}{common}")
        }
    };
    (done != typed).then_some(done)
}

#[cfg(test)]
mod tests {
    use crossterm::event::KeyModifiers;

    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn table(filter: Option<&str>) -> Origin {
        Origin::Table {
            conn: 0,
            schema: "public".into(),
            name: "orders".into(),
            estimate: Some(2_400_000),
            filter: filter.map(|f| Filtered { filter: f.into(), order: None, count: Some(12) }),
        }
    }

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("quarry-transfer-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn submitted(r: DialogResult<(Origin, Submit)>) -> Submit {
        match r {
            DialogResult::Emit((_, s)) => s,
            _ => panic!("expected the dialog to submit"),
        }
    }

    /// Switching format must not leave `orders.csv` holding JSON, and must keep the compression.
    #[test]
    fn the_extension_follows_the_format_and_keeps_compression() {
        let mut f = TransferForm::export(table(None), "Export".into(), "orders");
        f.path.set_value("out/orders.csv.gz");
        f.handle_key(key(KeyCode::Right));
        f.handle_key(key(KeyCode::Right));
        assert_eq!(FORMATS[f.format].0, TableFormat::Json);
        assert_eq!(f.path.value(), "out/orders.json.gz");
        f.handle_key(key(KeyCode::Left));
        f.handle_key(key(KeyCode::Left));
        f.handle_key(key(KeyCode::Left));
        assert_eq!(FORMATS[f.format].0, TableFormat::SqlInsert);
        assert_eq!(f.path.value(), "out/orders.sql.gz");
        f.path.set_value("mine.txt");
        f.handle_key(key(KeyCode::Right));
        assert_eq!(f.path.value(), "mine.txt");
    }

    #[test]
    fn rows_scope_is_offered_only_with_a_filter_and_defaults_to_it() {
        let f = TransferForm::export(table(None), "Export".into(), "orders");
        assert!(!f.fields().contains(&Field::Rows));
        let mut f = TransferForm::export(table(Some("status = 'open'")), "Export".into(), "orders");
        assert!(f.use_filter);
        f.handle_key(key(KeyCode::Down));
        f.handle_key(key(KeyCode::Down));
        assert_eq!(f.field, Field::Rows);
        f.handle_key(key(KeyCode::Char(' ')));
        assert!(!f.use_filter);
    }

    /// The header switch exists for CSV and TSV only; JSON has no header to drop.
    #[test]
    fn header_option_comes_and_goes_with_the_format() {
        let mut f = TransferForm::export(table(None), "Export".into(), "orders");
        assert!(f.fields().contains(&Field::Options));
        f.field = Field::Options;
        f.handle_key(key(KeyCode::Char(' ')));
        assert!(!f.header);
        f.field = Field::Format;
        f.handle_key(key(KeyCode::Right));
        f.handle_key(key(KeyCode::Right));
        assert!(!f.fields().contains(&Field::Options));
    }

    #[test]
    fn typing_edits_the_path_and_enter_submits_it() {
        let d = tmp("submit");
        let mut f = TransferForm::export(table(None), "Export".into(), "orders");
        f.handle_key(key(KeyCode::Tab));
        f.path.set_value(&format!("{}/", d.display()));
        for c in "o.tsv".chars() {
            f.handle_key(key(KeyCode::Char(c)));
        }
        match submitted(f.handle_key(key(KeyCode::Enter))) {
            Submit::Export { path, format, header, use_filter } => {
                assert_eq!(path, d.join("o.tsv"));
                assert_eq!(format, TableFormat::Csv);
                assert!(header && !use_filter);
            }
            other => panic!("unexpected {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    /// An existing file is replaced only after a second, deliberate Enter; Esc backs out of that.
    #[test]
    fn an_existing_file_asks_before_it_is_replaced() {
        let d = tmp("overwrite");
        let target = d.join("orders.csv");
        std::fs::write(&target, "old").unwrap();
        let mut f = TransferForm::export(table(None), "Export".into(), "orders");
        f.path.set_value(&target.display().to_string());
        assert!(matches!(f.handle_key(key(KeyCode::Enter)), DialogResult::None));
        assert!(f.overwrite);
        assert!(matches!(f.handle_key(key(KeyCode::Esc)), DialogResult::None));
        assert!(!f.overwrite);
        f.handle_key(key(KeyCode::Enter));
        assert!(matches!(f.handle_key(key(KeyCode::Enter)), DialogResult::Emit(_)));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_missing_directory_is_refused_in_the_dialog() {
        let mut f = TransferForm::export(table(None), "Export".into(), "orders");
        f.path.set_value("/no/such/dir/orders.csv");
        assert!(matches!(f.handle_key(key(KeyCode::Enter)), DialogResult::None));
        assert!(f.error.as_deref().is_some_and(|e| e.starts_with("No such directory")));
    }

    fn dump_form() -> TransferForm {
        let tables = ["a", "b", "c"].iter().map(|n| DumpTable { name: n.to_string(), estimate: Some(10), checked: false }).collect();
        let origin = Origin::Database { conn: 0, name: "shop".into(), database: None };
        TransferForm::dump(origin, "Dump shop".into(), "shop", tables)
    }

    #[test]
    fn dump_picks_tables_content_and_batch_size() {
        let d = tmp("dump");
        let mut f = dump_form();
        f.path.set_value(&d.join("shop.sql").display().to_string());
        f.handle_key(key(KeyCode::Down));
        f.handle_key(key(KeyCode::Right));
        assert!(f.selected_only);
        f.handle_key(key(KeyCode::Down));
        f.handle_key(key(KeyCode::Right));
        f.handle_key(key(KeyCode::Right));
        assert_eq!(f.content, 2);
        f.handle_key(key(KeyCode::Down));
        assert_eq!(f.field, Field::Batch);
        f.handle_key(key(KeyCode::Backspace));
        f.handle_key(key(KeyCode::Char('x')));
        f.handle_key(key(KeyCode::Char('0')));
        assert_eq!(f.batch.value(), "500");
        f.handle_key(key(KeyCode::Down));
        assert!(matches!(f.handle_key(key(KeyCode::Enter)), DialogResult::None), "no table checked yet");
        f.handle_key(key(KeyCode::Down));
        f.handle_key(key(KeyCode::Char(' ')));
        match submitted(f.handle_key(key(KeyCode::Enter))) {
            Submit::Dump { opts, .. } => {
                assert_eq!(opts.tables, vec!["b".to_string()]);
                assert!(opts.data_only && !opts.schema_only);
                assert_eq!(opts.rows_per_insert, 500);
            }
            other => panic!("unexpected {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Schema only writes no rows, so the batch size is skipped while moving through the fields.
    #[test]
    fn schema_only_skips_the_batch_field() {
        let mut f = dump_form();
        f.content = 1;
        assert!(!f.fields().contains(&Field::Batch));
        let d = tmp("schema");
        f.path.set_value(&d.join("s.sql").display().to_string());
        match submitted(f.handle_key(key(KeyCode::Enter))) {
            Submit::Dump { opts, .. } => assert!(opts.schema_only && opts.tables.is_empty()),
            other => panic!("unexpected {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_dump_opened_on_a_table_starts_with_that_table_checked() {
        let tables = vec![DumpTable { name: "a".into(), estimate: Some(5), checked: true }, DumpTable { name: "b".into(), estimate: Some(7), checked: false }];
        let f = TransferForm::dump(Origin::Database { conn: 0, name: "x".into(), database: None }, "Dump".into(), "x", tables);
        assert!(f.selected_only);
        assert_eq!(f.dump_estimate(true), Some(5));
        assert_eq!(f.dump_estimate(false), Some(12));
    }

    #[test]
    fn tab_completes_a_path_as_far_as_it_is_unambiguous() {
        let d = tmp("complete");
        std::fs::create_dir(d.join("exports")).unwrap();
        std::fs::write(d.join("orders_2024.csv"), "").unwrap();
        std::fs::write(d.join("orders_2025.csv"), "").unwrap();
        let base = format!("{}/", d.display());
        assert_eq!(complete_path(&format!("{base}ex")), Some(format!("{base}exports/")));
        assert_eq!(complete_path(&format!("{base}or")), Some(format!("{base}orders_202")));
        assert_eq!(complete_path(&format!("{base}orders_202")), None);
        assert_eq!(complete_path(&format!("{base}zz")), None);
        let _ = std::fs::remove_dir_all(&d);
    }
}
