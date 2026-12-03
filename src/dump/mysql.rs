use std::io::Write;

use mysql_async::consts::ColumnType;
use mysql_async::prelude::*;
use mysql_async::{Column, Conn, Row, Value as MyValue};

use super::{DumpOptions, DumpSummary, OnProgress};
use crate::conn::url::ConnSpec;
use crate::db::mysql::{MyConn, my_err};
use crate::db::{DbError, DbResult};

/// mysqldump's default net_buffer_length: an extended INSERT is cut before it reaches this size.
const NET_BUFFER: usize = 1024 * 1024 - 1025;
const PROGRESS_ROWS: u64 = 10_000;
const HEX: &[u8; 16] = b"0123456789ABCDEF";

const HEADER: &str = "\
/*!40101 SET @OLD_CHARACTER_SET_CLIENT=@@CHARACTER_SET_CLIENT */;
/*!40101 SET @OLD_CHARACTER_SET_RESULTS=@@CHARACTER_SET_RESULTS */;
/*!40101 SET @OLD_COLLATION_CONNECTION=@@COLLATION_CONNECTION */;
/*!50503 SET NAMES utf8mb4 */;
/*!40103 SET @OLD_TIME_ZONE=@@TIME_ZONE */;
/*!40103 SET TIME_ZONE='+00:00' */;
/*!40014 SET @OLD_UNIQUE_CHECKS=@@UNIQUE_CHECKS, UNIQUE_CHECKS=0 */;
/*!40014 SET @OLD_FOREIGN_KEY_CHECKS=@@FOREIGN_KEY_CHECKS, FOREIGN_KEY_CHECKS=0 */;
/*!40101 SET @OLD_SQL_MODE=@@SQL_MODE, SQL_MODE='NO_AUTO_VALUE_ON_ZERO' */;
/*!40111 SET @OLD_SQL_NOTES=@@SQL_NOTES, SQL_NOTES=0 */;

";

const FOOTER: &str = "\
/*!40103 SET TIME_ZONE=@OLD_TIME_ZONE */;

/*!40101 SET SQL_MODE=@OLD_SQL_MODE */;
/*!40014 SET FOREIGN_KEY_CHECKS=@OLD_FOREIGN_KEY_CHECKS */;
/*!40014 SET UNIQUE_CHECKS=@OLD_UNIQUE_CHECKS */;
/*!40101 SET CHARACTER_SET_CLIENT=@OLD_CHARACTER_SET_CLIENT */;
/*!40101 SET CHARACTER_SET_RESULTS=@OLD_CHARACTER_SET_RESULTS */;
/*!40101 SET COLLATION_CONNECTION=@OLD_COLLATION_CONNECTION */;
/*!40111 SET SQL_NOTES=@OLD_SQL_NOTES */;

-- Dump completed
";

pub async fn dump(
    spec: &ConnSpec,
    out: &mut (dyn Write + Send),
    opts: &DumpOptions,
    progress: OnProgress<'_>,
) -> DbResult<DumpSummary> {
    let db = spec.database.clone().ok_or_else(|| DbError::other("choose a database to dump"))?;
    let mut my = MyConn::connect(spec).await?;
    let version = my.info().version.clone();
    let conn = my.raw();
    // utf8mb4 keeps escaping byte-safe (no multibyte charset can hide a backslash in a trail byte),
    // sql_mode '' keeps backslash escapes and backtick quoting in SHOW CREATE, and UTC matches the
    // script's TIME_ZONE so TIMESTAMP values load unchanged.
    for sql in [
        "SET SESSION sql_mode = ''",
        "SET NAMES utf8mb4",
        "SET SESSION time_zone = '+00:00'",
        "SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ",
        "START TRANSACTION WITH CONSISTENT SNAPSHOT",
        "SAVEPOINT quarry_dump",
    ] {
        conn.query_drop(sql).await.map_err(my_err)?;
    }

    let mut objects: Vec<(String, String)> = conn.query("SHOW FULL TABLES").await.map_err(my_err)?;
    objects.sort();
    if !opts.tables.is_empty() {
        objects = select_tables(objects, &opts.tables, &db)?;
    }
    let mut tables = Vec::new();
    let mut views = Vec::new();
    for (name, kind) in objects {
        match kind.as_str() {
            "BASE TABLE" => tables.push(name),
            "VIEW" => views.push(name),
            _ => return Err(DbError::other(format!("can't dump {} {}: unsupported object type", kind, ident(&name)))),
        }
    }

    let mut d = Dumper { conn, out, progress, opts, summary: DumpSummary::default() };
    d.w(format!("-- quarry dump of {} ({version})\n\n", one_line(&db)))?;
    d.w(HEADER)?;
    if !opts.data_only {
        for v in &views {
            d.view_stand_in(v).await?;
        }
    }
    for t in &tables {
        d.table(t).await?;
    }
    if !opts.data_only {
        if opts.tables.is_empty() {
            d.events().await?;
            d.routines().await?;
        }
        for v in &views {
            d.view(v).await?;
        }
    }
    d.w(FOOTER)?;
    d.out.flush().map_err(io_err)?;
    let summary = d.summary;
    let _ = my.raw().query_drop("COMMIT").await;
    Ok(summary)
}

fn select_tables(objects: Vec<(String, String)>, wanted: &[String], db: &str) -> DbResult<Vec<(String, String)>> {
    let mut names = Vec::with_capacity(wanted.len());
    for w in wanted {
        let name = match w.split_once('.') {
            _ if objects.iter().any(|(n, _)| n == w) => w.as_str(),
            Some((schema, name)) if schema == db => name,
            Some((schema, _)) => {
                return Err(DbError::other(format!("can't dump {w}: the dump connection is on database {db}, not {schema}")));
            }
            None => w.as_str(),
        };
        if !objects.iter().any(|(n, _)| n == name) {
            return Err(DbError::other(format!("no table or view named {w} in {db}")));
        }
        names.push(name.to_string());
    }
    Ok(objects.into_iter().filter(|(n, _)| names.contains(n)).collect())
}

struct Dumper<'a> {
    conn: &'a mut Conn,
    out: &'a mut (dyn Write + Send),
    progress: OnProgress<'a>,
    opts: &'a DumpOptions,
    summary: DumpSummary,
}

impl Dumper<'_> {
    fn w(&mut self, s: impl AsRef<[u8]>) -> DbResult<()> {
        self.out.write_all(s.as_ref()).map_err(io_err)
    }

    fn banner(&mut self, what: &str, name: &str) -> DbResult<()> {
        self.w(format!("--\n-- {what} {}\n--\n\n", one_line(&ident(name))))
    }

    fn report(&mut self, name: &str) {
        (self.progress)(name, self.summary.rows);
    }

    async fn show_create(&mut self, sql: String, want: usize) -> DbResult<Row> {
        let row: Option<Row> = self.conn.query_first(&sql).await.map_err(my_err)?;
        match row {
            Some(r) if r.len() > want && text(&r, want).is_some() => Ok(r),
            _ => Err(DbError::other(format!("{sql} returned no definition (missing privileges?)"))),
        }
    }

    async fn view_stand_in(&mut self, view: &str) -> DbResult<()> {
        let cols: Vec<String> = self
            .conn
            .exec(
                "SELECT COLUMN_NAME FROM information_schema.COLUMNS \
                 WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ? ORDER BY ORDINAL_POSITION",
                (view,),
            )
            .await
            .map_err(my_err)?;
        self.banner("Temporary view structure for view", view)?;
        let v = ident(view);
        self.w(format!("DROP TABLE IF EXISTS {v};\nDROP VIEW IF EXISTS {v};\n"))?;
        if !cols.is_empty() {
            let list: Vec<String> = cols.iter().map(|c| format!(" 1 AS {}", ident(c))).collect();
            self.w(format!("CREATE VIEW {v} AS SELECT\n{};\n", list.join(",\n")))?;
        }
        self.w("\n")
    }

    async fn view(&mut self, view: &str) -> DbResult<()> {
        self.report(view);
        let r = self.show_create(format!("SHOW CREATE VIEW {}", ident(view)), 1).await?;
        self.banner("Final view structure for view", view)?;
        let collation = text(&r, 3).unwrap_or_default();
        self.w(format!(
            "DROP VIEW IF EXISTS {};\nSET @saved_col_connection = @@collation_connection;\n\
             SET collation_connection = {};\n",
            ident(view),
            lit(&collation)
        ))?;
        self.w(text(&r, 1).unwrap_or_default())?;
        self.w(";\nSET collation_connection = @saved_col_connection;\n\n")?;
        self.summary.views += 1;
        Ok(())
    }

    async fn table(&mut self, table: &str) -> DbResult<()> {
        self.report(table);
        self.summary.tables += 1;
        if !self.opts.data_only {
            let r = self.show_create(format!("SHOW CREATE TABLE {}", ident(table)), 1).await?;
            self.banner("Table structure for table", table)?;
            self.w(format!("DROP TABLE IF EXISTS {};\n", ident(table)))?;
            self.w(text(&r, 1).unwrap_or_default())?;
            self.w(";\n\n")?;
        }
        if !self.opts.schema_only {
            self.data(table).await?;
        }
        self.conn.query_drop("ROLLBACK TO SAVEPOINT quarry_dump").await.map_err(my_err)?;
        if !self.opts.data_only {
            self.triggers(table).await?;
        }
        Ok(())
    }

    async fn data(&mut self, table: &str) -> DbResult<()> {
        let cols: Vec<(String, String, String)> = self
            .conn
            .exec(
                "SELECT COLUMN_NAME, EXTRA, DATA_TYPE FROM information_schema.COLUMNS \
                 WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ? ORDER BY ORDINAL_POSITION",
                (table,),
            )
            .await
            .map_err(my_err)?;
        let generated =
            |extra: &str| ["VIRTUAL GENERATED", "STORED GENERATED", "PERSISTENT GENERATED"].iter().any(|g| extra.contains(g));
        let complete = cols.iter().any(|(_, e, _)| generated(e) || e.contains("INVISIBLE"));
        let names: Vec<String> = cols.iter().filter(|(_, e, _)| !generated(e)).map(|(n, _, _)| ident(n)).collect();
        // A FLOAT's own text form has 6 digits; as a DOUBLE it prints enough to reload to the same float.
        let select: Vec<String> = cols
            .iter()
            .filter(|(_, e, _)| !generated(e))
            .map(|(n, _, t)| match t.eq_ignore_ascii_case("float") {
                true => format!("{} + 0e0", ident(n)),
                false => ident(n),
            })
            .collect();
        if names.is_empty() {
            return Ok(());
        }
        let list = names.join(",");
        let prefix = match complete {
            true => format!("INSERT INTO {} ({list}) VALUES ", ident(table)),
            false => format!("INSERT INTO {} VALUES ", ident(table)),
        };
        self.banner("Dumping data for table", table)?;

        let per_insert = self.opts.rows_per_insert.max(1);
        let mut qr = self.conn.query_iter(format!("SELECT {} FROM {}", select.join(","), ident(table))).await.map_err(my_err)?;
        let kinds: Vec<Kind> = qr.columns().map(|c| c.iter().map(kind).collect()).unwrap_or_default();
        let mut row_buf = Vec::new();
        let (mut stmt_rows, mut stmt_len) = (0usize, 0usize);
        while let Some(row) = qr.next().await.map_err(my_err)? {
            row_buf.clear();
            row_buf.push(b'(');
            for (i, (v, k)) in row.unwrap_raw().into_iter().zip(&kinds).enumerate() {
                if i > 0 {
                    row_buf.push(b',');
                }
                push_value(&mut row_buf, v, *k);
            }
            row_buf.push(b')');
            if stmt_rows > 0 && (stmt_rows >= per_insert || stmt_len + 1 + row_buf.len() >= NET_BUFFER) {
                self.out.write_all(b";\n").map_err(io_err)?;
                stmt_rows = 0;
            }
            if stmt_rows == 0 {
                self.out.write_all(prefix.as_bytes()).map_err(io_err)?;
                stmt_len = prefix.len();
            } else {
                self.out.write_all(b",").map_err(io_err)?;
                stmt_len += 1;
            }
            self.out.write_all(&row_buf).map_err(io_err)?;
            stmt_len += row_buf.len();
            stmt_rows += 1;
            self.summary.rows += 1;
            if self.summary.rows.is_multiple_of(PROGRESS_ROWS) {
                (self.progress)(table, self.summary.rows);
            }
        }
        drop(qr);
        if stmt_rows > 0 {
            self.w(";\n")?;
        }
        self.w("\n")
    }

    async fn triggers(&mut self, table: &str) -> DbResult<()> {
        let names: Vec<String> = self
            .conn
            .exec(
                "SELECT TRIGGER_NAME FROM information_schema.TRIGGERS \
                 WHERE EVENT_OBJECT_SCHEMA = DATABASE() AND EVENT_OBJECT_TABLE = ? \
                 ORDER BY EVENT_MANIPULATION, ACTION_TIMING, ACTION_ORDER",
                (table,),
            )
            .await
            .map_err(my_err)?;
        for name in names {
            self.report(&name);
            let r = self.show_create(format!("SHOW CREATE TRIGGER {}", ident(&name)), 2).await?;
            let (mode, create, collation) = (text(&r, 1), text(&r, 2), text(&r, 4));
            self.compound(None, None, mode, collation, create.unwrap_or_default())?;
            self.summary.other_objects += 1;
        }
        Ok(())
    }

    async fn events(&mut self) -> DbResult<()> {
        let names: Vec<String> = self
            .conn
            .query("SELECT EVENT_NAME FROM information_schema.EVENTS WHERE EVENT_SCHEMA = DATABASE() ORDER BY EVENT_NAME")
            .await
            .map_err(my_err)?;
        if !names.is_empty() {
            self.w("--\n-- Dumping events\n--\n\n")?;
        }
        for name in names {
            self.report(&name);
            let r = self.show_create(format!("SHOW CREATE EVENT {}", ident(&name)), 3).await?;
            let drop = format!("DROP EVENT IF EXISTS {}", ident(&name));
            let (mode, tz, create, collation) = (text(&r, 1), text(&r, 2), text(&r, 3), text(&r, 5));
            self.compound(Some(drop), tz, mode, collation, create.unwrap_or_default())?;
            self.summary.other_objects += 1;
        }
        Ok(())
    }

    async fn routines(&mut self) -> DbResult<()> {
        let names: Vec<(String, String)> = self
            .conn
            .query(
                "SELECT ROUTINE_TYPE, ROUTINE_NAME FROM information_schema.ROUTINES \
                 WHERE ROUTINE_SCHEMA = DATABASE() ORDER BY ROUTINE_TYPE, ROUTINE_NAME",
            )
            .await
            .map_err(my_err)?;
        if !names.is_empty() {
            self.w("--\n-- Dumping routines\n--\n\n")?;
        }
        for (kind, name) in names {
            self.report(&name);
            let r = self.show_create(format!("SHOW CREATE {kind} {}", ident(&name)), 2).await?;
            let drop = format!("DROP {kind} IF EXISTS {}", ident(&name));
            let (mode, create, collation) = (text(&r, 1), text(&r, 2), text(&r, 4));
            self.compound(Some(drop), None, mode, collation, create.unwrap_or_default())?;
            self.summary.other_objects += 1;
        }
        Ok(())
    }

    /// Writes a stored program under the sql_mode, collation and time zone it was created with;
    /// the client charset stays utf8mb4 because the text was read as utf8mb4.
    fn compound(
        &mut self,
        drop: Option<String>,
        time_zone: Option<String>,
        sql_mode: Option<String>,
        collation: Option<String>,
        create: String,
    ) -> DbResult<()> {
        let mut s = String::new();
        if let Some(drop) = drop {
            s += &format!("{drop};\n");
        }
        s += "SET @saved_col_connection = @@collation_connection;\nSET @saved_sql_mode = @@sql_mode;\n";
        if let Some(tz) = &time_zone {
            s += &format!("SET @saved_time_zone = @@time_zone;\nSET time_zone = {};\n", lit(tz));
        }
        if let Some(c) = &collation {
            s += &format!("SET collation_connection = {};\n", lit(c));
        }
        s += &format!("SET sql_mode = {};\nDELIMITER ;;\n{create} ;;\nDELIMITER ;\n", lit(&sql_mode.unwrap_or_default()));
        s += "SET sql_mode = @saved_sql_mode;\nSET collation_connection = @saved_col_connection;\n";
        if time_zone.is_some() {
            s += "SET time_zone = @saved_time_zone;\n";
        }
        s += "\n";
        self.w(s)
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Number,
    Binary,
    Text,
}

fn kind(c: &Column) -> Kind {
    use ColumnType::*;
    match c.column_type() {
        MYSQL_TYPE_TINY | MYSQL_TYPE_SHORT | MYSQL_TYPE_LONG | MYSQL_TYPE_INT24 | MYSQL_TYPE_LONGLONG
        | MYSQL_TYPE_FLOAT | MYSQL_TYPE_DOUBLE | MYSQL_TYPE_DECIMAL | MYSQL_TYPE_NEWDECIMAL => Kind::Number,
        MYSQL_TYPE_BIT | MYSQL_TYPE_GEOMETRY | MYSQL_TYPE_VECTOR => Kind::Binary,
        MYSQL_TYPE_TINY_BLOB | MYSQL_TYPE_MEDIUM_BLOB | MYSQL_TYPE_LONG_BLOB | MYSQL_TYPE_BLOB | MYSQL_TYPE_VAR_STRING
        | MYSQL_TYPE_STRING | MYSQL_TYPE_VARCHAR
            if c.character_set() == 63 =>
        {
            Kind::Binary
        }
        _ => Kind::Text,
    }
}

fn push_value(buf: &mut Vec<u8>, v: Option<MyValue>, kind: Kind) {
    let bytes = match v {
        None | Some(MyValue::NULL) => return buf.extend_from_slice(b"NULL"),
        Some(MyValue::Bytes(b)) => b,
        Some(other) => other.as_sql(true).into_bytes(),
    };
    match kind {
        Kind::Number if !bytes.is_empty() && bytes.iter().all(|b| b.is_ascii_digit() || b"+-.eE".contains(b)) => {
            buf.extend_from_slice(&bytes)
        }
        Kind::Binary if !bytes.is_empty() => {
            buf.extend_from_slice(b"0x");
            for b in &bytes {
                buf.extend_from_slice(&[HEX[(b >> 4) as usize], HEX[(b & 15) as usize]]);
            }
        }
        _ => push_literal(buf, &bytes),
    }
}

/// mysql_real_escape_string_quote's escapes; valid only while backslash escapes are on, which the
/// script's SQL_MODE guarantees.
fn push_literal(buf: &mut Vec<u8>, bytes: &[u8]) {
    buf.push(b'\'');
    for &b in bytes {
        match b {
            0 => buf.extend_from_slice(b"\\0"),
            b'\n' => buf.extend_from_slice(b"\\n"),
            b'\r' => buf.extend_from_slice(b"\\r"),
            b'\\' => buf.extend_from_slice(b"\\\\"),
            b'\'' => buf.extend_from_slice(b"\\'"),
            b'"' => buf.extend_from_slice(b"\\\""),
            0x1a => buf.extend_from_slice(b"\\Z"),
            _ => buf.push(b),
        }
    }
    buf.push(b'\'');
}

fn lit(s: &str) -> String {
    let mut buf = Vec::with_capacity(s.len() + 2);
    push_literal(&mut buf, s.as_bytes());
    String::from_utf8(buf).unwrap_or_default()
}

fn ident(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

fn one_line(s: &str) -> String {
    s.replace(['\n', '\r'], " ")
}

fn text(r: &Row, i: usize) -> Option<String> {
    r.get_opt::<Option<String>, _>(i).and_then(Result::ok).flatten()
}

fn io_err(e: std::io::Error) -> DbError {
    DbError::other(format!("writing the dump failed: {e}"))
}
