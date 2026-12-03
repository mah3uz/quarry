mod mysql;
mod postgres;
mod sqlite;

use std::io::Write;

use crate::conn::url::ConnSpec;
use crate::db::{Backend, DbResult};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DumpOptions {
    /// Tables to dump (`name` or `schema.name`); empty for the whole database.
    pub tables: Vec<String>,
    pub schema_only: bool,
    pub data_only: bool,
    /// Rows per INSERT statement where data is written as INSERTs.
    pub rows_per_insert: usize,
}

impl Default for DumpOptions {
    fn default() -> Self {
        DumpOptions { tables: Vec::new(), schema_only: false, data_only: false, rows_per_insert: 500 }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DumpSummary {
    pub tables: usize,
    pub views: usize,
    /// Routines, triggers, sequences, indexes and other objects.
    pub other_objects: usize,
    pub rows: u64,
}

/// Called as the dump proceeds: the object being written and rows written so far in total.
pub type OnProgress<'a> = &'a mut (dyn FnMut(&str, u64) + Send);

/// Writes a schema-and-data SQL script of the database `spec` points at to `out`, from a
/// consistent snapshot on a connection of its own. The script reloads with quarry and with the
/// backend's own client (psql, mysql, sqlite3).
pub async fn dump(
    spec: &ConnSpec,
    out: &mut (dyn Write + Send),
    opts: &DumpOptions,
    progress: OnProgress<'_>,
) -> DbResult<DumpSummary> {
    match spec.backend {
        Backend::Postgres => postgres::dump(spec, out, opts, progress).await,
        Backend::MySql => mysql::dump(spec, out, opts, progress).await,
        Backend::Sqlite => sqlite::dump(spec, out, opts, progress).await,
    }
}
