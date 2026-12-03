use std::collections::VecDeque;
use std::io::{self, BufRead};

use crate::db::Backend;
use crate::sql::lexer::{Token, TokenKind, is_space, token_at, tokens};
use crate::sql::split::{self, Statement, Terminator};

const COPY_BATCH: usize = 64 * 1024;

/// One unit of a script, in input order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Item {
    /// A complete SQL statement, without its terminator. `raw` is `None` when the statement is
    /// valid UTF-8 (`text` is then exact); otherwise it holds the statement's bytes exactly as
    /// read (mysqldump writes binary columns raw) and `text` has U+FFFD for each invalid byte.
    Sql { text: String, raw: Option<Vec<u8>>, line: u64, terminator: Terminator },
    /// A client command on its own line at a statement boundary (`\echo`, `\c db`, `.read f`); a
    /// bare `use db` stays SQL. `DELIMITER` is handled by the reader and not returned.
    Meta { text: String, line: u64 },
    /// Data lines that follow `COPY … FROM stdin;` (Postgres), each ending in `\n`, batched.
    CopyData(Vec<u8>),
    /// The `\.` line that ends a COPY block.
    CopyEnd { line: u64 },
}

/// Splits a script into [`Item`]s as it reads, in time linear in the input and memory bounded by
/// the longest statement. Splits exactly as [`crate::sql::split::split`] does.
pub struct ScriptReader<R: BufRead> {
    input: R,
    backend: Backend,
    delimiter: String,
    /// Unconsumed input. Bytes that aren't valid UTF-8 are replaced by 0x01, which the lexer
    /// reads as an unknown character, so offsets match the input.
    buf: String,
    /// Offsets in `buf` of the replaced bytes, with the original byte.
    bad: Vec<(usize, u8)>,
    /// Where the current statement begins in `buf`.
    start: usize,
    /// Tokens before this offset have been examined.
    scanned: usize,
    first_code: Option<usize>,
    /// The token at `scanned` is still open (string, comment, dollar quote) and needs more lines.
    open: Option<Resume>,
    /// A candidate terminator was inside a routine body; only an `END` can close that body.
    need_end: bool,
    /// Parenthesis depth of the current statement; on Postgres `;` ends it only at 0.
    parens: usize,
    /// An offset in `buf` and its line number.
    mark: (usize, u64),
    next_line: u64,
    copy: Option<Copy>,
    queue: VecDeque<(u64, Item)>,
    error: Option<io::Error>,
    done: bool,
    line: Vec<u8>,
}

struct Copy {
    line: u64,
    data: Vec<u8>,
    data_line: u64,
}

enum Resume {
    /// Lexing this prefix followed by a new line continues the open token exactly.
    Prefix(String),
    /// The token can only close on a line containing this.
    Closer(&'static str),
}

enum Candidate {
    No,
    At(usize),
    Defer,
}

impl<R: BufRead> ScriptReader<R> {
    /// `delimiter` is the starting statement delimiter (`;` unless the session changed it).
    pub fn new(input: R, backend: Backend, delimiter: &str) -> Self {
        ScriptReader {
            input,
            backend,
            delimiter: delimiter.to_string(),
            buf: String::new(),
            bad: Vec::new(),
            start: 0,
            scanned: 0,
            first_code: None,
            open: None,
            need_end: false,
            parens: 0,
            mark: (0, 1),
            next_line: 1,
            copy: None,
            queue: VecDeque::new(),
            error: None,
            done: false,
            line: Vec::new(),
        }
    }

    /// 1-based line where the next item starts.
    pub fn line(&self) -> u64 {
        if let Some((line, _)) = self.queue.front() {
            return *line;
        }
        if let Some(c) = &self.copy {
            return if c.data.is_empty() { self.next_line } else { c.data_line };
        }
        match self.first_code {
            Some(off) => self.mark.1 + newlines(&self.buf[self.mark.0..off]),
            None => self.next_line,
        }
    }

    /// The delimiter in force (changes on `DELIMITER //`).
    pub fn delimiter(&self) -> &str {
        &self.delimiter
    }

    fn step(&mut self) -> io::Result<()> {
        self.line.clear();
        if self.input.read_until(b'\n', &mut self.line)? == 0 {
            self.done = true;
            return self.finish();
        }
        let n = self.next_line;
        self.next_line += 1;
        if self.copy.is_some() {
            self.copy_line(n);
            return Ok(());
        }
        let (text, bad) = decode(std::mem::take(&mut self.line));
        let result = self.sql_line(&text, &bad, n);
        self.line = text.into_bytes();
        result
    }

    fn sql_line(&mut self, text: &str, bad: &[(usize, u8)], n: u64) -> io::Result<()> {
        if self.open.is_none() && self.first_code.is_none() && self.command(text, bad, n)? {
            return Ok(());
        }
        if self.buf.is_empty() {
            self.mark = (0, n);
        }
        let off = self.buf.len();
        self.buf.push_str(text);
        self.bad.extend(bad.iter().map(|&(i, b)| (off + i, b)));
        if let Some(r) = &self.open {
            if !r.may_close(text, self.backend) {
                return Ok(());
            }
            self.open = None;
        }
        self.scan(false)?;
        self.compact();
        Ok(())
    }

    /// Consumes a `DELIMITER x` line or queues a client command; the buffer holds only trivia.
    fn command(&mut self, text: &str, bad: &[(usize, u8)], n: u64) -> io::Result<bool> {
        let t = text.trim_matches(is_space);
        let delimiter = delimiter_arg(t);
        if delimiter.is_none() && !is_meta(t, self.backend) {
            return Ok(false);
        }
        if !bad.is_empty() {
            return Err(not_utf8(n));
        }
        match delimiter {
            Some(d) => self.delimiter = d.to_string(),
            None => self.queue.push_back((n, Item::Meta { text: t.to_string(), line: n })),
        }
        self.buf.clear();
        self.bad.clear();
        self.start = 0;
        self.scanned = 0;
        Ok(true)
    }

    fn copy_line(&mut self, n: u64) {
        let Some(c) = self.copy.as_mut() else { return };
        let body = self.line.strip_suffix(b"\n").unwrap_or(&self.line);
        if body.strip_suffix(b"\r").unwrap_or(body) == b"\\." {
            if !c.data.is_empty() {
                self.queue.push_back((c.data_line, Item::CopyData(std::mem::take(&mut c.data))));
            }
            self.queue.push_back((n, Item::CopyEnd { line: n }));
            self.copy = None;
            return;
        }
        if c.data.is_empty() {
            c.data_line = n;
        }
        c.data.extend_from_slice(&self.line);
        if c.data.len() >= COPY_BATCH {
            self.queue.push_back((c.data_line, Item::CopyData(std::mem::take(&mut c.data))));
        }
    }

    /// Examines the tokens from `scanned` on. Without `eof`, a last token that isn't the
    /// whitespace holding the final newline is open and is left for the next line.
    fn scan(&mut self, eof: bool) -> io::Result<()> {
        let mut pos = self.scanned;
        let mut deferred = false;
        let open = loop {
            if pos == self.buf.len() {
                break None;
            }
            let t = token_at(&self.buf, pos, self.backend);
            if !settled(t, &self.buf, eof) {
                break Some(t);
            }
            pos = t.end;
            if t.is_trivia() {
                continue;
            }
            self.first_code.get_or_insert(t.start);
            if t.is_word() && t.text(&self.buf).eq_ignore_ascii_case("end") {
                self.need_end = false;
            }
            let in_parens = self.backend == Backend::Postgres && self.parens > 0;
            match candidate(&self.buf, t, &self.delimiter, self.backend, in_parens, eof) {
                Candidate::Defer => {
                    deferred = true;
                    break Some(t);
                }
                Candidate::At(next) if !self.need_end && self.confirm(next)? => {
                    if self.copy.is_some() {
                        return self.start_copy(next);
                    }
                    pos = next;
                }
                found => {
                    if matches!(found, Candidate::At(_)) {
                        self.need_end = true;
                    }
                    match t.kind {
                        TokenKind::LParen => self.parens += 1,
                        TokenKind::RParen => self.parens = self.parens.saturating_sub(1),
                        _ => {}
                    }
                }
            }
        };
        match open {
            Some(t) => {
                self.scanned = t.start;
                if !t.is_trivia() {
                    self.first_code.get_or_insert(self.scanned);
                }
                self.open = Some(if deferred { Resume::Closer("") } else { Resume::of(t, &self.buf[self.scanned..]) });
            }
            None => {
                self.scanned = self.buf.len();
                if self.first_code.is_none() {
                    self.start = self.scanned;
                }
            }
        }
        Ok(())
    }

    /// Splits the statement up to `end`; true when `end` closes it at routine depth 0.
    fn confirm(&mut self, end: usize) -> io::Result<bool> {
        let stmts = split::split(&self.buf[self.start..end], self.backend, &self.delimiter);
        if stmts.last().is_some_and(|s| s.terminator == Terminator::None) {
            return Ok(false);
        }
        self.emit(stmts)?;
        self.start = end;
        self.first_code = None;
        self.need_end = false;
        self.parens = 0;
        Ok(true)
    }

    fn emit(&mut self, stmts: Vec<Statement>) -> io::Result<()> {
        let count = stmts.len();
        for (k, s) in stmts.into_iter().enumerate() {
            let (a, b) = (self.start + s.start, self.start + s.end);
            let seg = &self.buf[a..b];
            let lo = a + seg.len() - seg.trim_start_matches(is_space).len();
            let hi = a + seg.trim_end_matches(is_space).len();
            let line = self.line_at(lo);
            let (text, raw) = self.text_and_raw(lo, hi, s.text);
            if self.backend == Backend::Postgres && is_copy_from_stdin(&text) {
                if k + 1 < count {
                    return Err(invalid(format!("line {line}: COPY … FROM stdin must end its line")));
                }
                self.copy = Some(Copy { line, data: Vec::new(), data_line: 0 });
            }
            self.queue.push_back((line, Item::Sql { text, raw, line, terminator: s.terminator }));
        }
        Ok(())
    }

    fn start_copy(&mut self, rest: usize) -> io::Result<()> {
        if !tokens(&self.buf[rest..], self.backend).all(|t| t.is_trivia() && !t.unterminated) {
            let line = self.copy.as_ref().map_or(0, |c| c.line);
            return Err(invalid(format!("line {line}: COPY … FROM stdin must end its line")));
        }
        self.start = self.buf.len();
        self.scanned = self.buf.len();
        self.first_code = None;
        self.open = None;
        Ok(())
    }

    fn finish(&mut self) -> io::Result<()> {
        if self.copy.is_none() && (self.open.is_some() || self.scanned < self.buf.len()) {
            self.open = None;
            self.scan(true)?;
        }
        if self.copy.is_none() {
            let stmts = split::split(&self.buf[self.start..], self.backend, &self.delimiter);
            self.emit(stmts)?;
            self.start = self.buf.len();
            self.first_code = None;
        }
        match &self.copy {
            Some(c) => Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("input ended inside the COPY data of line {} (no \\. line)", c.line),
            )),
            None => Ok(()),
        }
    }

    fn compact(&mut self) {
        let cut = self.start;
        if cut == 0 {
            return;
        }
        self.line_at(cut);
        self.buf.drain(..cut);
        self.mark.0 = 0;
        self.start = 0;
        self.scanned -= cut;
        if let Some(f) = &mut self.first_code {
            *f -= cut;
        }
        let k = self.bad.partition_point(|&(i, _)| i < cut);
        self.bad.drain(..k);
        for e in &mut self.bad {
            e.0 -= cut;
        }
    }

    fn line_at(&mut self, off: usize) -> u64 {
        let line = self.mark.1 + newlines(&self.buf[self.mark.0..off]);
        self.mark = (off, line);
        line
    }

    fn text_and_raw(&self, lo: usize, hi: usize, text: String) -> (String, Option<Vec<u8>>) {
        let first = self.bad.partition_point(|&(i, _)| i < lo);
        let last = self.bad.partition_point(|&(i, _)| i < hi);
        if first == last {
            return (text, None);
        }
        let mut raw = self.buf.as_bytes()[lo..hi].to_vec();
        let mut shown = String::with_capacity(hi - lo + 2 * (last - first));
        let mut prev = lo;
        for &(i, byte) in &self.bad[first..last] {
            raw[i - lo] = byte;
            shown.push_str(&self.buf[prev..i]);
            shown.push(char::REPLACEMENT_CHARACTER);
            prev = i + 1;
        }
        shown.push_str(&self.buf[prev..hi]);
        (shown, Some(raw))
    }
}

impl<R: BufRead> Iterator for ScriptReader<R> {
    type Item = io::Result<Item>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some((_, item)) = self.queue.pop_front() {
                return Some(Ok(item));
            }
            if let Some(e) = self.error.take() {
                return Some(Err(e));
            }
            if self.done {
                return None;
            }
            if let Err(e) = self.step() {
                self.done = true;
                self.error = Some(e);
            }
        }
    }
}

impl Resume {
    fn of(t: Token, text: &str) -> Resume {
        let text = &text[..t.end - t.start];
        if matches!(t.kind, TokenKind::BlockComment | TokenKind::ConditionalComment) {
            return Resume::Closer("*/");
        }
        let quote = if let Some(tag) = text.strip_prefix('$') {
            tag.find('$').map(|i| i + 1)
        } else {
            text.find(['\'', '"', '`', '['])
        };
        match quote {
            Some(i) => Resume::Prefix(text[..=i].to_string()),
            None => Resume::Closer(""),
        }
    }

    fn may_close(&self, line: &str, backend: Backend) -> bool {
        match self {
            Resume::Closer(c) => line.contains(c),
            Resume::Prefix(p) => {
                let s = format!("{p}{line}");
                tokens(&s, backend).next().is_some_and(|t| t.end < s.len())
            }
        }
    }
}

/// Without `eof`, the last token in `buf` may still grow unless it is the whitespace holding the
/// line's final newline.
fn settled(t: Token, buf: &str, eof: bool) -> bool {
    eof || t.end < buf.len() || t.kind == TokenKind::Whitespace
}

/// `split`'s terminator test at settled code token `t`, with the offset where the terminator
/// ends: `Defer` when a custom delimiter would reach into a token that isn't settled.
fn candidate(buf: &str, t: Token, delimiter: &str, backend: Backend, in_parens: bool, eof: bool) -> Candidate {
    let next = |at: usize| (at < buf.len()).then(|| token_at(buf, at, backend)).filter(|n| settled(*n, buf, eof));
    if t.kind == TokenKind::Backslash {
        return match next(t.end) {
            Some(n) if matches!(n.text(buf), "G" | "g") => Candidate::At(n.end),
            _ => Candidate::No,
        };
    }
    if delimiter.is_empty() || delimiter == ";" {
        return if t.kind == TokenKind::Semicolon && !in_parens { Candidate::At(t.end) } else { Candidate::No };
    }
    if matches!(t.kind, TokenKind::String | TokenKind::QuotedIdent) || !buf[t.start..].starts_with(delimiter) {
        return Candidate::No;
    }
    let stop = t.start + delimiter.len();
    let mut end = t.end;
    while end < stop {
        match next(end) {
            Some(n) => end = n.end,
            None => return Candidate::Defer,
        }
    }
    Candidate::At(end)
}

fn decode(bytes: Vec<u8>) -> (String, Vec<(usize, u8)>) {
    match String::from_utf8(bytes) {
        Ok(s) => (s, Vec::new()),
        Err(e) => {
            let bytes = e.into_bytes();
            let mut s = String::with_capacity(bytes.len());
            let mut bad = Vec::new();
            for chunk in bytes.utf8_chunks() {
                s.push_str(chunk.valid());
                for &b in chunk.invalid() {
                    bad.push((s.len(), b));
                    s.push('\u{1}');
                }
            }
            (s, bad)
        }
    }
}

fn delimiter_arg(t: &str) -> Option<&str> {
    let rest = t.get(..9).filter(|w| w.eq_ignore_ascii_case("delimiter")).map(|_| &t[9..])?;
    if !rest.starts_with(is_space) {
        return None;
    }
    rest.split(is_space).find(|w| !w.is_empty())
}

fn is_meta(t: &str, backend: Backend) -> bool {
    // pg_dump 18 wraps its output in \restrict / \unrestrict, which older clients don't know.
    (backend == Backend::Postgres && t.starts_with('\\'))
        || ((t.starts_with('\\') || t.starts_with('.')) && crate::special::submits_immediately(t, backend))
}

fn is_copy_from_stdin(sql: &str) -> bool {
    let mut words = tokens(sql, Backend::Postgres).filter(|t| !t.is_trivia()).map(|t| t.text(sql));
    if !words.next().is_some_and(|w| w.eq_ignore_ascii_case("copy")) {
        return false;
    }
    let mut after_from = false;
    words.any(|w| {
        let hit = after_from && w.eq_ignore_ascii_case("stdin");
        after_from = w.eq_ignore_ascii_case("from");
        hit
    })
}

fn newlines(s: &str) -> u64 {
    s.bytes().filter(|&b| b == b'\n').count() as u64
}

fn invalid(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

fn not_utf8(line: u64) -> io::Error {
    invalid(format!("line {line} is not valid UTF-8; convert the file first, e.g. iconv -f latin1 -t utf-8"))
}

#[cfg(test)]
mod tests;
