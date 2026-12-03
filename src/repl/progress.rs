use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use nu_ansi_term::Style;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::prompt::human_duration;
use super::style::Palette;
use crate::icons::{self, IconSet};
use crate::progress::{Failure, Outcome, OutcomeKind, Progress, Surface, TransferKind};
use crate::theme::{ColorDepth, shimmer};

const FRAME: Duration = Duration::from_millis(100);
const MIN_BAR: usize = 10;
const MAX_BAR: usize = 30;
/// Object names give way to the counts below this width, then the counts give way to them.
const MIN_CURRENT: usize = 16;

/// The live lines of a transfer on stderr, redrawn in place from a thread; erased when finished.
/// Does nothing when stderr isn't a terminal: the caller prints the outcome either way.
pub struct ProgressView {
    state: Arc<Mutex<Progress>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl ProgressView {
    pub fn start(initial: Progress, palette: Palette) -> ProgressView {
        let state = Arc::new(Mutex::new(initial));
        let stop = Arc::new(AtomicBool::new(false));
        let handle = std::io::stderr().is_terminal().then(|| {
            let (state, stop) = (state.clone(), stop.clone());
            std::thread::spawn(move || draw(&state, &stop, &palette))
        });
        ProgressView { state, stop, handle }
    }

    pub fn update(&self, f: impl FnOnce(&mut Progress)) {
        f(&mut self.state.lock().unwrap_or_else(PoisonError::into_inner));
    }

    pub fn finish(mut self) -> Progress {
        self.halt();
        self.state.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn halt(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            h.thread().unpark();
            let _ = h.join();
        }
    }
}

impl Drop for ProgressView {
    fn drop(&mut self) {
        self.halt();
    }
}

fn draw(state: &Mutex<Progress>, stop: &AtomicBool, palette: &Palette) {
    let mut err = std::io::stderr();
    let mut rate = Rate::default();
    let mut drawn: Vec<usize> = Vec::new();
    let mut tick = 0usize;
    loop {
        let cols = crossterm::terminal::size().map_or(80, |(c, _)| c as usize).max(2);
        let mut frame = String::from("\x1b[?2026h");
        frame.push_str(&erase(&drawn, cols));
        let stopping = stop.load(Ordering::Relaxed);
        if !stopping {
            let p = state.lock().unwrap_or_else(PoisonError::into_inner).clone();
            let per_sec = rate.sample(&p, Instant::now());
            // one column spare: a line that fills the last column leaves the cursor in a pending wrap
            let text = render_live(&p, per_sec, cols - 1, tick, palette);
            drawn = text.lines().map(|l| crate::output::strip_ansi(l).width()).collect();
            frame.push_str(&text.replace('\n', "\r\n"));
        }
        frame.push_str("\x1b[?2026l");
        let _ = err.write_all(frame.as_bytes());
        let _ = err.flush();
        if stopping {
            break;
        }
        tick += 1;
        std::thread::park_timeout(FRAME);
    }
}

/// Clears the drawn lines from the last row up, leaving the cursor where the first began.
/// Terminals reflow lines on resize, so a line wider than the terminal now takes several rows.
/// Row by row because tmux moves the screen into the scrollback when one erase clears it all.
fn erase(drawn: &[usize], cols: usize) -> String {
    let rows: usize = drawn.iter().map(|w| w.div_ceil(cols).max(1)).sum();
    if rows == 0 {
        return String::new();
    }
    format!("\r\x1b[2K{}", "\x1b[A\x1b[2K".repeat(rows - 1))
}

/// A transfer's speed, averaged over a few seconds so the rate and ETA don't jitter.
#[derive(Default)]
pub struct Rate {
    last: Option<(Instant, u64)>,
    per_sec: Option<f64>,
}

impl Rate {
    /// Feeds the progress at `now`; the smoothed rate is in the unit `render_live` shows it in.
    pub fn sample(&mut self, p: &Progress, now: Instant) -> Option<f64> {
        const SMOOTHING_SECS: f64 = 3.0;
        let amount = Measure::of(p).amount(p);
        match self.last {
            None => self.last = Some((now, amount)),
            Some((then, before)) => {
                let dt = now.saturating_duration_since(then).as_secs_f64();
                if dt >= 0.25 {
                    let instant = amount.saturating_sub(before) as f64 / dt;
                    let k = 1.0 - (-dt / SMOOTHING_SECS).exp();
                    self.per_sec = Some(self.per_sec.map_or(instant, |r| r + (instant - r) * k));
                    self.last = Some((now, amount));
                }
            }
        }
        self.per_sec
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Measure {
    Bytes,
    Rows,
}

impl Measure {
    /// An import is measured by the input it has read; an export or dump by rows, unless its size is known.
    fn of(p: &Progress) -> Measure {
        if p.kind == TransferKind::Import || p.total_bytes.is_some() { Measure::Bytes } else { Measure::Rows }
    }

    fn amount(self, p: &Progress) -> u64 {
        match self {
            Measure::Bytes => p.bytes,
            Measure::Rows => p.rows,
        }
    }

    /// The total to measure against, and whether it is only an estimate.
    fn goal(self, p: &Progress) -> Option<(u64, bool)> {
        match self {
            Measure::Bytes => p.total_bytes.filter(|t| *t > 0).map(|t| (t, false)),
            Measure::Rows => p.rows_estimate.filter(|t| *t > 0).map(|t| (t, true)),
        }
    }

    fn rate(self, per_sec: f64) -> String {
        match self {
            Measure::Bytes => format!("{}/s", size(per_sec as u64)),
            Measure::Rows => format!("{} rows/s", compact(per_sec as u64)),
        }
    }
}

/// The live lines (headline, meter, counts), each at most `width` columns, joined by `\n`.
/// `rate` comes from `Rate::sample`; `tick` advances the spinner and shimmer.
pub fn render_live(p: &Progress, rate: Option<f64>, width: usize, tick: usize, palette: &Palette) -> String {
    [headline(p, width, palette), meter(p, rate, width, tick, palette), counts(p, width, tick, palette)]
        .iter()
        .map(|l| l.paint(palette))
        .collect::<Vec<_>>()
        .join("\n")
}

fn headline(p: &Progress, width: usize, pal: &Palette) -> Spans {
    let th = &pal.theme;
    let mut s = Spans::default();
    s.push(doing(p.kind), pal.fg(th.accent).bold());
    s.push(" ", Style::new());
    s.push(&p.source, Style::new());
    s.push(format!(" {} ", icons::glyph("→")), pal.fg(th.muted));
    s.push(&p.target, Style::new());
    if let Some(d) = &p.detail {
        let d = icons::plain(d);
        if s.width() + 3 + d.width() <= width {
            s.push("   ", Style::new());
            s.push(d, pal.fg(th.muted));
        }
    }
    s.truncate(width);
    s
}

fn meter(p: &Progress, rate: Option<f64>, width: usize, tick: usize, pal: &Palette) -> Spans {
    let th = &pal.theme;
    let measure = Measure::of(p);
    let done = measure.amount(p);
    let speed = rate.filter(|r| *r >= 1.0).map(|r| measure.rate(r));
    let frames = icons::spinner();
    let mut s = Spans::default();
    s.push(frames[tick % frames.len()], pal.fg(th.accent2).bold());
    s.push(" ", Style::new());
    let mut parts = Vec::new();
    let Some((total, estimated)) = measure.goal(p) else {
        let amount = match measure {
            Measure::Bytes => format!("{} {}", size(done), if p.kind == TransferKind::Import { "read" } else { "written" }),
            Measure::Rows => plural(done, "row"),
        };
        parts.push(Part::new(9, Spans::one(amount, Style::new())));
        if let Some(speed) = speed {
            parts.push(Part::new(2, Spans::one(speed, Style::new())));
        }
        parts.push(Part::new(1, Spans::one(clock(p.started.elapsed()), pal.fg(th.muted))));
        s.append(join(fit(parts, width.saturating_sub(s.width())), pal));
        s.truncate(width);
        return s;
    };
    let tilde = if estimated { "~" } else { "" };
    let mut fraction = done as f64 / total as f64;
    fraction = fraction.min(if estimated { 0.99 } else { 1.0 });
    let pct = format!("{:>w$}", format!("{tilde}{}%", (fraction * 100.0).floor()), w = 4 + tilde.len());
    parts.push(Part::new(3, pair(measure, done, total, estimated)));
    if let Some(speed) = speed {
        parts.push(Part::new(1, Spans::one(speed, Style::new())).reserve(match measure {
            Measure::Bytes => 10,
            Measure::Rows => 13,
        }));
    }
    let eta = rate.filter(|r| *r >= 1.0 && done < total).map(|r| Duration::from_secs_f64((total - done) as f64 / r));
    if let Some(eta) = eta.filter(|e| e.as_secs() < 100 * 3600) {
        let mut e = Spans::one("ETA ", pal.fg(th.muted));
        e.push(format!("{tilde}{}", clock(eta)), Style::new());
        parts.push(Part::new(2, e).reserve(9 + tilde.len()));
    }
    let head = s.width() + 2 + pct.width();
    let parts = fit(parts, width.saturating_sub(head + 2 + MIN_BAR));
    let fields = if parts.is_empty() { 0 } else { 2 + layout_width(&parts) };
    let bar_width = width.saturating_sub(head + fields).min(MAX_BAR);
    if bar_width >= 3 {
        s.append(bar(fraction, bar_width, pal));
        s.push("  ", Style::new());
    }
    s.push(pct, Style::new().bold());
    if !parts.is_empty() {
        s.push("  ", Style::new());
        s.append(join(parts, pal));
    }
    s.truncate(width);
    s
}

fn counts(p: &Progress, width: usize, tick: usize, pal: &Palette) -> Spans {
    let th = &pal.theme;
    let quiet = pal.fg(th.muted);
    let mut parts = Vec::new();
    match (p.kind, Measure::of(p)) {
        (TransferKind::Import, _) => {
            parts.push(Part::new(3, Spans::one(plural(p.rows, "row"), quiet)));
            parts.push(Part::new(2, Spans::one(plural(p.statements, "statement"), quiet)));
        }
        (_, Measure::Rows) => parts.push(Part::new(3, Spans::one(format!("{} written", size(p.bytes)), quiet))),
        (_, Measure::Bytes) => parts.push(Part::new(3, Spans::one(plural(p.rows, "row"), quiet))),
    }
    if p.errors > 0 {
        parts.push(Part::new(4, Spans::one(plural(p.errors, "error"), pal.fg(th.warning))));
    }
    let mut s = Spans::one("  ", Style::new());
    let budget = width.saturating_sub(s.width());
    let sep = icons::plain(" · ").width();
    match p.current.as_deref().filter(|c| !c.is_empty()) {
        None => s.append(join(fit(parts, budget), pal)),
        Some(current) => {
            let current = icons::plain(current);
            let keep = current.width().min(MIN_CURRENT);
            let parts = fit(parts, budget.saturating_sub(keep + sep));
            let rest = if parts.is_empty() { 0 } else { sep + layout_width(&parts) };
            let mut name = Spans::default();
            let colors = shimmer(current.chars().count(), tick, th.muted, th.fg);
            for (c, color) in current.chars().zip(colors) {
                name.push(c.to_string(), pal.fg(color));
            }
            name.truncate(budget.saturating_sub(rest));
            s.append(name);
            if !parts.is_empty() {
                s.push(icons::plain(" · "), pal.fg(th.muted));
                s.append(join(parts, pal));
            }
        }
    }
    s.truncate(width);
    s
}

/// `━━━━━╸━━━━`: a thin track, filled to the half cell.
fn bar(fraction: f64, width: usize, pal: &Palette) -> Spans {
    let th = &pal.theme;
    let (full, half, empty) = match (icons::current(), pal.depth) {
        (IconSet::Ascii, _) => ("#", "-", "-"),
        // without colour the filled and empty parts must differ by shape
        (_, ColorDepth::None) => ("█", "▌", "░"),
        _ => ("━", "╸", "━"),
    };
    let halves = (fraction * (width * 2) as f64).round() as usize;
    let (filled, partial) = (halves / 2, halves % 2 == 1);
    let mut s = Spans::one(full.repeat(filled), pal.fg(th.accent));
    if partial {
        s.push(half, pal.fg(th.accent));
    }
    s.push(empty.repeat(width - filled - partial as usize), pal.fg(th.border));
    s
}

fn pair(measure: Measure, done: u64, total: u64, estimated: bool) -> Spans {
    let tilde = if estimated { "~" } else { "" };
    let text = match measure {
        Measure::Bytes => {
            let (scale, unit) = unit_of(total);
            let num = |n: u64| if scale == 1 { n.to_string() } else { format!("{:.1}", n as f64 / scale as f64) };
            let total = num(total);
            format!("{:>w$}/{tilde}{total} {unit}", num(done), w = total.len())
        }
        Measure::Rows => format!("{}/{tilde}{} rows", compact(done), compact(total)),
    };
    Spans::one(text, Style::new())
}

/// How a transfer ended, without a trailing newline. A success is one line; its counts move to
/// the lines below when they would wrap at `width`.
pub fn render_outcome(o: &Outcome, width: usize, palette: &Palette, surface: Surface) -> String {
    let p = &o.progress;
    let th = &palette.theme;
    let ic = icons::get();
    match &o.result {
        OutcomeKind::Done { objects, transactions } => {
            let what = match p.kind {
                TransferKind::Import => format!("Imported {}", p.source),
                TransferKind::Export => format!("Exported {} to {}", p.source, p.target),
                TransferKind::Dump => format!("Dumped {} to {}", p.source, p.target),
            };
            let head = palette.success(&format!("{} {}", ic.ok, icons::plain(&what)));
            let mut facts: Vec<String> = objects.iter().cloned().collect();
            facts.extend(work(p));
            facts.extend(transactions.iter().cloned());
            if p.errors > 0 {
                facts.push(palette.warning(&format!("{} skipped", plural(p.errors, "error"))));
            }
            summary(head, palette.muted(&format!("in {}", human_duration(o.elapsed))), facts, width, palette)
        }
        OutcomeKind::Cancelled { state, resume_hint } => {
            let head = palette.paint(palette.fg(th.warning).bold(), &format!("{} {} cancelled", ic.warning, noun(p.kind)));
            let after = palette.muted(&format!("after {}", human_duration(o.elapsed)));
            let mut s = summary(head, after, work(p).to_vec(), width, palette);
            s.push_str(&format!("\n  {}", icons::plain(state)));
            if let Some(h) = resume_hint {
                s.push_str(&format!("\n  {}{}", palette.info("hint: "), icons::plain(&h.text(surface))));
            }
            s
        }
        OutcomeKind::Failed(f) => failure(p, f, palette, surface),
    }
}

fn summary(head: String, took: String, facts: Vec<String>, width: usize, pal: &Palette) -> String {
    let sep = pal.muted(&icons::plain(" · "));
    let visible = |s: &str| crate::output::strip_ansi(s).width();
    let line = format!("{head} {took} {} {}", pal.muted(&icons::plain("—")), facts.join(&sep));
    if visible(&line) <= width {
        return line;
    }
    let mut lines = vec![format!("{head} {took}")];
    let mut current = String::new();
    for fact in facts {
        if !current.is_empty() && 2 + visible(&current) + visible(&sep) + visible(&fact) > width {
            lines.push(format!("  {current}"));
            current.clear();
        }
        if !current.is_empty() {
            current.push_str(&sep);
        }
        current.push_str(&fact);
    }
    lines.push(format!("  {current}"));
    lines.join("\n")
}

fn failure(p: &Progress, f: &Failure, pal: &Palette, surface: Surface) -> String {
    let x = icons::get().error;
    let head = match (&f.location, f.statement_index) {
        (Some(at), _) => format!("{x} Stopped at {at}"),
        (None, Some(n)) => format!("{x} Stopped at statement {}", count(n)),
        (None, None) => format!("{x} {} failed", noun(p.kind)),
    };
    let mut s = pal.error(&icons::plain(&head));
    if let (Some(_), Some(n)) = (&f.location, f.statement_index) {
        s.push_str(&pal.muted(&format!(" (statement {})", count(n))));
    }
    let code = f.code.as_ref().map_or("ERROR".to_string(), |c| format!("ERROR {c}"));
    s.push_str(&format!("\n  {}  {}", pal.paint(pal.fg(pal.theme.error), &code), f.message));
    if let Some(d) = &f.db_detail {
        s.push_str(&format!("\n  {}{d}", pal.muted("detail: ")));
    }
    if let Some(h) = &f.db_hint {
        s.push_str(&format!("\n  {}{h}", pal.info("hint: ")));
    }
    if let Some(sql) = &f.statement {
        let first = f.statement_line;
        let last = first.map_or(0, |n| n + sql.lines().count().saturating_sub(1) as u64);
        let w = last.to_string().len().max(4);
        for (i, line) in sql.lines().enumerate() {
            let no = first.map_or(String::new(), |n| (n + i as u64).to_string());
            s.push_str(&format!("\n  {}{line}", pal.muted(&format!("{no:>w$} {} ", icons::glyph("│")))));
        }
    }
    s.push_str(&format!("\n  {}", icons::plain(&f.state)));
    if let Some(h) = &f.hint {
        s.push_str(&format!("\n  {}{}", pal.info("hint: "), icons::plain(&h.text(surface))));
    }
    s
}

/// The counts that say how much was done: rows and statements for an import, rows and size otherwise.
fn work(p: &Progress) -> [String; 2] {
    match p.kind {
        TransferKind::Import => [plural(p.rows, "row"), plural(p.statements, "statement")],
        _ => [plural(p.rows, "row"), size(p.bytes)],
    }
}

fn doing(kind: TransferKind) -> &'static str {
    match kind {
        TransferKind::Import => "Importing",
        TransferKind::Export => "Exporting",
        TransferKind::Dump => "Dumping",
    }
}

fn noun(kind: TransferKind) -> &'static str {
    match kind {
        TransferKind::Import => "Import",
        TransferKind::Export => "Export",
        TransferKind::Dump => "Dump",
    }
}

fn count(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn plural(n: u64, one: &str) -> String {
    format!("{} {one}{}", count(n), if n == 1 { "" } else { "s" })
}

/// `9,999`, `52.3k`, `1.2M`: short enough to sit in the meter.
fn compact(n: u64) -> String {
    if n < 10_000 {
        return count(n);
    }
    let mut v = n as f64;
    for unit in ["k", "M", "G"] {
        v /= 1000.0;
        if v < 999.95 || unit == "G" {
            return format!("{v:.1}{unit}");
        }
    }
    unreachable!()
}

/// Divisor and unit for a byte count, in the 1024-based units Postgres prints.
fn unit_of(n: u64) -> (u64, &'static str) {
    let mut scale = 1u64;
    for unit in ["B", "kB", "MB", "GB", "TB"] {
        if n < scale * 1024 || unit == "TB" {
            return (scale, unit);
        }
        scale *= 1024;
    }
    unreachable!()
}

fn size(n: u64) -> String {
    match unit_of(n) {
        (1, unit) => format!("{n} {unit}"),
        (scale, unit) => format!("{:.1} {unit}", n as f64 / scale as f64),
    }
}

/// `0:04`, `12:05`, `1:02:03`.
fn clock(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
}

/// Styled text measured in terminal columns before it is painted.
#[derive(Default)]
struct Spans(Vec<(String, Style)>);

impl Spans {
    fn one(text: impl Into<String>, style: Style) -> Spans {
        Spans(vec![(text.into(), style)])
    }

    fn push(&mut self, text: impl Into<String>, style: Style) {
        self.0.push((text.into(), style));
    }

    fn append(&mut self, other: Spans) {
        self.0.extend(other.0);
    }

    fn width(&self) -> usize {
        self.0.iter().map(|(t, _)| t.width()).sum()
    }

    /// Cuts to `width` columns, ending in an ellipsis where something was cut.
    fn truncate(&mut self, width: usize) {
        if self.width() <= width {
            return;
        }
        let ellipsis = icons::glyph("…");
        let room = width.saturating_sub(ellipsis.width());
        let mut used = 0;
        let mut out = Vec::new();
        let mut last = Style::new();
        'spans: for (text, style) in &self.0 {
            let mut kept = String::new();
            for c in text.chars() {
                let w = c.width().unwrap_or(0);
                if used + w > room {
                    if !kept.is_empty() {
                        out.push((kept, *style));
                    }
                    last = *style;
                    break 'spans;
                }
                used += w;
                kept.push(c);
            }
            out.push((kept, *style));
        }
        if width >= ellipsis.width() {
            out.push((ellipsis.to_string(), last));
        }
        self.0 = out;
    }

    fn paint(&self, pal: &Palette) -> String {
        self.0.iter().map(|(t, style)| if *style == Style::new() { t.clone() } else { pal.paint(*style, t) }).collect()
    }
}

/// A field of a line, dropped lowest `priority` first when the line is too narrow.
struct Part {
    priority: u8,
    spans: Spans,
    /// Columns the field is laid out with however short it is now, so what follows doesn't jitter.
    reserve: usize,
}

impl Part {
    fn new(priority: u8, spans: Spans) -> Part {
        Part { priority, spans, reserve: 0 }
    }

    fn reserve(self, reserve: usize) -> Part {
        Part { reserve, ..self }
    }

    fn width(&self) -> usize {
        self.spans.width().max(self.reserve)
    }
}

fn layout_width(parts: &[Part]) -> usize {
    let sep = icons::plain(" · ").width();
    parts.iter().map(Part::width).sum::<usize>() + sep * parts.len().saturating_sub(1)
}

/// Drops the least important parts until the rest fit in `width`; a lone part is kept for truncation.
fn fit(mut parts: Vec<Part>, width: usize) -> Vec<Part> {
    while parts.len() > 1 && layout_width(&parts) > width {
        let least = parts.iter().enumerate().min_by_key(|(_, p)| p.priority).map(|(i, _)| i).unwrap_or(0);
        parts.remove(least);
    }
    parts
}

fn join(parts: Vec<Part>, pal: &Palette) -> Spans {
    let mut s = Spans::default();
    for (i, part) in parts.into_iter().enumerate() {
        if i > 0 {
            s.push(icons::plain(" · "), pal.fg(pal.theme.muted));
        }
        s.append(part.spans);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::progress::Hint;
    use crate::output::strip_ansi;
    use crate::theme::Theme;

    const MB: u64 = 1024 * 1024;

    fn pal() -> Palette {
        Palette::new(Theme::default(), ColorDepth::TrueColor)
    }

    fn import() -> Progress {
        let mut p = Progress::new(TransferKind::Import, "shop.sql.gz", "postgres@local/shop");
        p.detail = Some("gzip · PostgreSQL 18 dump · 100 MB".into());
        p.bytes = 25 * MB;
        p.total_bytes = Some(100 * MB);
        p.rows = 1_204_331;
        p.statements = 3_812;
        p.current = Some("public.order_items".into());
        p
    }

    fn export() -> Progress {
        let mut p = Progress::new(TransferKind::Export, "public.orders", "orders.csv.gz");
        p.rows = 1_204_331;
        p.bytes = 40 * MB;
        p
    }

    fn lines(p: &Progress, rate: Option<f64>, width: usize) -> Vec<String> {
        strip_ansi(&render_live(p, rate, width, 3, &pal())).lines().map(str::to_string).collect()
    }

    #[test]
    fn a_known_size_shows_percent_size_rate_and_eta() {
        let l = lines(&import(), Some(5.0 * MB as f64), 100);
        assert_eq!(l.len(), 3);
        assert!(l[0].starts_with("Importing shop.sql.gz → postgres@local/shop   gzip · PostgreSQL 18 dump"), "{}", l[0]);
        assert!(l[1].ends_with("25%   25.0/100.0 MB · 5.0 MB/s · ETA 0:15"), "75 MB left at 5 MB/s: {}", l[1]);
        assert_eq!(l[2], "  public.order_items · 1,204,331 rows · 3,812 statements");
    }

    #[test]
    fn the_bar_fills_with_the_fraction_and_keeps_its_width() {
        let plain = Palette::new(Theme::default(), ColorDepth::None);
        let bar_of = |done| {
            let mut p = import();
            p.bytes = done;
            let out = render_live(&p, None, 100, 0, &plain);
            out.lines().nth(1).unwrap().chars().skip(2).take_while(|c| *c != ' ').collect::<String>()
        };
        assert_eq!(bar_of(0), "░".repeat(MAX_BAR));
        assert_eq!(bar_of(100 * MB), "█".repeat(MAX_BAR), "the track doesn't grow when full");
        assert_eq!(bar_of(50 * MB), format!("{}{}", "█".repeat(15), "░".repeat(15)));
        assert_eq!(bar_of(51 * MB), format!("{}▌{}", "█".repeat(15), "░".repeat(14)), "half cells between whole ones");
    }

    #[test]
    fn no_eta_until_there_is_a_rate_and_none_once_done() {
        assert!(!lines(&import(), None, 100)[1].contains("ETA"));
        assert!(!lines(&import(), Some(0.2), 100)[1].contains("ETA"), "a stalled transfer has no ETA");
        let mut done = import();
        done.bytes = 100 * MB;
        let l = lines(&done, Some(MB as f64), 100);
        assert!(l[1].contains("100%") && !l[1].contains("ETA"), "{}", l[1]);
    }

    #[test]
    fn stdin_has_no_total_so_no_bar_percent_or_eta() {
        let mut p = import();
        p.total_bytes = None;
        p.started = Instant::now() - Duration::from_millis(7_500);
        let l = lines(&p, Some(2.5 * MB as f64), 100);
        assert_eq!(l[1], format!("{} 25.0 MB read · 2.5 MB/s · 0:07", icons::spinner()[3]));
    }

    #[test]
    fn an_estimated_total_is_marked_and_never_claims_completion() {
        let mut p = export();
        p.rows_estimate = Some(2_500_000);
        let l = lines(&p, Some(50_000.0), 100);
        assert!(l[0].starts_with("Exporting public.orders → orders.csv.gz"));
        assert!(l[1].ends_with("~48%  1.2M/~2.5M rows · 50.0k rows/s · ETA ~0:25"), "{}", l[1]);
        assert_eq!(l[2], "  40.0 MB written");
        p.rows = 3_000_000;
        let l = lines(&p, Some(50_000.0), 100);
        assert!(l[1].contains("~99%") && !l[1].contains("ETA"), "past the estimate: {}", l[1]);
    }

    #[test]
    fn an_export_of_unknown_size_counts_rows() {
        let mut p = export();
        p.kind = TransferKind::Dump;
        p.started = Instant::now() - Duration::from_millis(65_500);
        let l = lines(&p, Some(12_345.0), 100);
        assert!(l[0].starts_with("Dumping public.orders"));
        assert_eq!(l[1], format!("{} 1,204,331 rows · 12.3k rows/s · 1:05", icons::spinner()[3]));
    }

    #[test]
    fn errors_show_only_when_there_are_some() {
        assert!(!lines(&import(), None, 100)[2].contains("error"));
        let mut p = import();
        p.errors = 2;
        assert!(lines(&p, None, 100)[2].ends_with("3,812 statements · 2 errors"));
    }

    #[test]
    fn narrowing_cuts_the_object_name_before_dropping_counts() {
        let mut p = import();
        p.current = Some("archive.order_items_partitioned_by_month_2025".into());
        let at = |w| lines(&p, Some(5.0 * MB as f64), w);
        assert_eq!(at(60)[2], "  archive.order_items_p… · 1,204,331 rows · 3,812 statements");
        assert_eq!(at(45)[2], "  archive.order_items_parti… · 1,204,331 rows", "statements go before rows");
        assert!(at(60)[1].contains("MB/s"), "the bar shrinks before anything goes");
        let meter = at(55)[1].clone();
        assert!(meter.contains("25.0/100.0 MB") && meter.contains("ETA") && !meter.contains("MB/s"), "rate goes first: {meter}");
        assert!(!at(40)[1].contains("ETA") && at(40)[1].contains("25%"));
        assert!(!at(40)[0].contains("gzip"), "the detail goes before the names are cut");
    }

    #[test]
    fn no_line_is_ever_wider_than_asked() {
        let mut long = import();
        long.source = "/home/someone/backups/2026/production-shop-full-dump.sql.gz".into();
        long.current = Some("a_schema_with_a_long_name.a_table_with_an_even_longer_name".into());
        long.errors = 12_345;
        let mut est = export();
        est.rows_estimate = Some(9_000_000);
        let mut stdin = import();
        stdin.total_bytes = None;
        for p in [import(), long, export(), est, stdin] {
            for width in 0..=120 {
                for rate in [None, Some(123_456.0)] {
                    for (i, l) in lines(&p, rate, width).iter().enumerate() {
                        assert!(l.width() <= width, "line {i} is {} wide at {width}: {l:?}", l.width());
                    }
                }
            }
        }
    }

    #[test]
    fn without_colour_nothing_is_escaped() {
        let plain = Palette::new(Theme::default(), ColorDepth::None);
        assert!(!render_live(&import(), Some(1e6), 100, 0, &plain).contains('\x1b'));
    }

    fn outcome(progress: Progress, result: OutcomeKind) -> String {
        let o = Outcome { progress, elapsed: Duration::from_millis(7_200), result };
        strip_ansi(&render_outcome(&o, usize::MAX, &pal(), Surface::Cli)).into_owned()
    }

    #[test]
    fn success_says_what_was_done_in_one_line() {
        let mut p = import();
        p.rows = 2_413_002;
        p.statements = 4_108;
        let done = OutcomeKind::Done { objects: None, transactions: Some("1 transaction".into()) };
        let ok = icons::get().ok;
        assert_eq!(
            outcome(p.clone(), done.clone()),
            format!("{ok} Imported shop.sql.gz in 7.20 s — 2,413,002 rows · 4,108 statements · 1 transaction")
        );
        p.errors = 3;
        assert!(outcome(p, done).ends_with("1 transaction · 3 errors skipped"), "--continue says what it skipped");
        let mut d = export();
        d.kind = TransferKind::Dump;
        d.source = "shop".into();
        d.target = "shop.sql.zst".into();
        let dumped = OutcomeKind::Done { objects: Some("41 tables · 3 views".into()), transactions: None };
        assert_eq!(
            outcome(d, dumped),
            format!("{ok} Dumped shop to shop.sql.zst in 7.20 s — 41 tables · 3 views · 1,204,331 rows · 40.0 MB")
        );
    }

    #[test]
    fn a_summary_too_wide_for_the_terminal_breaks_before_the_counts_not_mid_word() {
        let o = Outcome { progress: import(), elapsed: Duration::from_millis(7_200), result: OutcomeKind::Done { objects: None, transactions: Some("1 transaction".into()) } };
        let out = strip_ansi(&render_outcome(&o, 60, &pal(), Surface::Cli)).into_owned();
        assert_eq!(out, format!("{} Imported shop.sql.gz in 7.20 s\n  1,204,331 rows · 3,812 statements · 1 transaction", icons::get().ok));
        let out = strip_ansi(&render_outcome(&o, 40, &pal(), Surface::Cli)).into_owned();
        assert_eq!(out, format!("{} Imported shop.sql.gz in 7.20 s\n  1,204,331 rows · 3,812 statements\n  1 transaction", icons::get().ok));
    }

    #[test]
    fn a_failure_shows_where_why_the_statement_and_the_state_left() {
        let f = Failure {
            location: Some("shop.sql.gz:18233".into()),
            statement_index: Some(3_902),
            code: Some("23505".into()),
            message: "duplicate key value violates unique constraint \"users_pkey\"".into(),
            statement: Some("INSERT INTO public.users\nVALUES (42, 'ana', …);".into()),
            statement_line: Some(18_233),
            state: "Rolled back — nothing changed.".into(),
            hint: Some(Hint::SkipFailing),
            db_detail: Some("Key (id)=(42) already exists.".into()),
            db_hint: None,
        };
        let x = icons::get().error;
        assert_eq!(
            outcome(import(), OutcomeKind::Failed(f.clone())),
            [
                format!("{x} Stopped at shop.sql.gz:18233 (statement 3,902)").as_str(),
                "  ERROR 23505  duplicate key value violates unique constraint \"users_pkey\"",
                "  detail: Key (id)=(42) already exists.",
                "  18233 │ INSERT INTO public.users",
                "  18234 │ VALUES (42, 'ana', …);",
                "  Rolled back — nothing changed.",
                "  hint: Fix it and run the file again, or use --continue-on-error to skip failing statements.",
            ]
            .join("\n")
        );
        let bare = Failure { location: None, statement_index: None, code: None, statement: None, hint: None, db_detail: None, ..f };
        assert_eq!(
            outcome(export(), OutcomeKind::Failed(bare)),
            format!("{x} Export failed\n  ERROR  duplicate key value violates unique constraint \"users_pkey\"\n  Rolled back — nothing changed.")
        );
    }

    #[test]
    fn a_cancel_says_how_far_it_got_and_how_to_resume() {
        let c = OutcomeKind::Cancelled { state: "Committed up to line 18232.".into(), resume_hint: Some(Hint::ResumeFrom(18233)) };
        assert_eq!(
            outcome(import(), c),
            format!(
                "{} Import cancelled after 7.20 s — 1,204,331 rows · 3,812 statements\n  Committed up to line 18232.\n  hint: Fix it and run again with --from-line 18233 to continue.",
                icons::get().warning
            )
        );
    }

    #[test]
    fn the_rate_rides_out_bursts() {
        let mut p = import();
        let t0 = Instant::now();
        let mut rate = Rate::default();
        let mut at = |secs: f64, bytes: u64| {
            p.bytes = bytes;
            rate.sample(&p, t0 + Duration::from_secs_f64(secs))
        };
        assert_eq!(at(0.0, 0), None, "one sample has no rate");
        assert_eq!(at(0.1, 1), None, "too soon to tell");
        for i in 1..=40 {
            at(i as f64 * 0.25, i * MB / 4);
        }
        let steady = at(10.25, 41 * MB / 4).unwrap();
        assert!((steady / MB as f64 - 1.0).abs() < 0.01, "converges to 1 MB/s: {steady}");
        let burst = at(10.5, 41 * MB / 4 + 10 * MB).unwrap();
        assert!(burst < 5.0 * MB as f64, "10 MB landing in 0.25 s nudges the rate, not to 40 MB/s: {burst}");
    }

    #[test]
    fn erasing_clears_the_rows_a_resize_reflowed_lines_into() {
        let rows = |drawn: &[usize], cols| {
            let e = erase(drawn, cols);
            assert!(e.is_empty() || e.starts_with("\r"), "from the start of the row");
            (e.matches("\x1b[2K").count(), e.matches("\x1b[A").count())
        };
        assert_eq!(rows(&[], 80), (0, 0));
        assert_eq!(rows(&[70], 80), (1, 0));
        assert_eq!(rows(&[70, 70, 30], 80), (3, 2));
        assert_eq!(rows(&[79, 60, 0], 40), (5, 4), "79 and 60 columns take two rows each at 40");
    }

    #[test]
    fn numbers_read_at_a_glance() {
        assert_eq!(count(0), "0");
        assert_eq!(count(1_204_331), "1,204,331");
        assert_eq!(compact(9_999), "9,999");
        assert_eq!(compact(52_310), "52.3k");
        assert_eq!(compact(999_990), "1.0M");
        assert_eq!(size(812), "812 B");
        assert_eq!(size(84 * MB + MB / 5), "84.2 MB");
        assert_eq!(clock(Duration::from_secs(4)), "0:04");
        assert_eq!(clock(Duration::from_secs(3723)), "1:02:03");
        assert_eq!(plural(1, "row"), "1 row");
    }
}
