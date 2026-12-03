use std::io::{self, BufRead};

use crate::db::Backend;
use crate::sql::split::Terminator;

/// One unit of a script, in input order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Item {
    /// A complete SQL statement, without its terminator.
    Sql { text: String, line: u64, terminator: Terminator },
    /// A client command on its own line at a statement boundary (`\echo`, `\c db`, `.read f`,
    /// `use db`). `DELIMITER` is handled by the reader and not returned.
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
}

impl<R: BufRead> ScriptReader<R> {
    /// `delimiter` is the starting statement delimiter (`;` unless the session changed it).
    pub fn new(input: R, backend: Backend, delimiter: &str) -> Self {
        let _ = delimiter;
        ScriptReader { input, backend }
    }

    /// 1-based line where the next item starts.
    pub fn line(&self) -> u64 {
        todo!("script reader: line")
    }

    /// The delimiter in force (changes on `DELIMITER //`).
    pub fn delimiter(&self) -> &str {
        todo!("script reader: delimiter")
    }
}

impl<R: BufRead> Iterator for ScriptReader<R> {
    type Item = io::Result<Item>;

    fn next(&mut self) -> Option<Self::Item> {
        let _ = (&mut self.input, self.backend);
        todo!("script reader: next")
    }
}
