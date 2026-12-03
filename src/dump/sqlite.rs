use std::fmt::Write as _;
use std::io::Write;
use std::path::Path;

use rusqlite::{Connection, OpenFlags, types::ValueRef};
use tokio::sync::mpsc;

use super::{DumpOptions, DumpSummary, OnProgress};
use crate::conn::url::ConnSpec;
use crate::db::{DbError, DbResult, ErrorKind};

const PROGRESS_EVERY: u64 = 10_000;
const MAX_STATEMENT: usize = 1 << 20;
const FLUSH_AT: usize = 64 << 10;

enum Msg {
    Data(Vec<u8>),
    Progress(String, u64),
}

pub async fn dump(
    spec: &ConnSpec,
    out: &mut (dyn Write + Send),
    opts: &DumpOptions,
    progress: OnProgress<'_>,
) -> DbResult<DumpSummary> {
    let path = match &spec.path {
        Some(p) if !p.as_os_str().is_empty() && p.as_os_str() != ":memory:" => p.clone(),
        _ => return Err(DbError::query("cannot dump an in-memory SQLite database")),
    };
    let opts = opts.clone();
    let (tx, mut rx) = mpsc::channel(32);
    let task = tokio::task::spawn_blocking(move || run(&path, &opts, tx));
    let mut write_err = None;
    while let Some(msg) = rx.recv().await {
        match msg {
            Msg::Data(bytes) => {
                if let Err(e) = out.write_all(&bytes) {
                    write_err = Some(DbError::other(format!("write failed: {e}")));
                    break;
                }
            }
            Msg::Progress(name, rows) => progress(&name, rows),
        }
    }
    drop(rx);
    let result = task.await.map_err(|e| DbError::other(format!("dump task failed: {e}")))?;
    match write_err {
        Some(e) => Err(e),
        None => result,
    }
}

fn lite_err(e: rusqlite::Error) -> DbError {
    DbError::query(e.to_string())
}

fn ident(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn one_line(s: &str) -> String {
    s.replace(['\n', '\r'], " ")
}

fn hex(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len() * 2);
    for byte in b {
        let _ = write!(s, "{byte:02x}");
    }
    s
}

struct Sink {
    tx: mpsc::Sender<Msg>,
    buf: Vec<u8>,
}

impl Sink {
    fn put(&mut self, s: &str) -> DbResult<()> {
        self.buf.extend_from_slice(s.as_bytes());
        if self.buf.len() >= FLUSH_AT {
            self.flush()?;
        }
        Ok(())
    }

    fn flush(&mut self) -> DbResult<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let data = std::mem::take(&mut self.buf);
        self.send(Msg::Data(data))
    }

    fn send(&self, msg: Msg) -> DbResult<()> {
        self.tx.blocking_send(msg).map_err(|_| DbError::new(ErrorKind::Cancelled, "dump output closed"))
    }

    fn progress(&mut self, name: &str, rows: u64) -> DbResult<()> {
        self.flush()?;
        self.send(Msg::Progress(name.to_string(), rows))
    }
}

fn push_value(out: &mut String, v: ValueRef<'_>) {
    match v {
        ValueRef::Null => out.push_str("NULL"),
        ValueRef::Integer(i) => {
            let _ = write!(out, "{i}");
        }
        ValueRef::Real(f) if f.is_nan() => out.push_str("NULL"),
        ValueRef::Real(f) if f.is_infinite() => out.push_str(if f > 0.0 { "9e999" } else { "-9e999" }),
        ValueRef::Real(f) => {
            let _ = write!(out, "{f:?}");
        }
        ValueRef::Text(t) => match std::str::from_utf8(t) {
            Ok(s) if !s.contains('\0') => {
                for (i, piece) in s.split('\r').enumerate() {
                    if i > 0 {
                        out.push_str("||char(13)||");
                    }
                    out.push('\'');
                    out.push_str(&piece.replace('\'', "''"));
                    out.push('\'');
                }
            }
            _ => {
                let _ = write!(out, "CAST(X'{}' AS TEXT)", hex(t));
            }
        },
        ValueRef::Blob(b) => {
            let _ = write!(out, "X'{}'", hex(b));
        }
    }
}

struct Obj {
    kind: String,
    name: String,
    tbl: String,
    sql: String,
}

fn objects(conn: &Connection) -> DbResult<Vec<Obj>> {
    let mut stmt = conn
        .prepare(
            "SELECT type, name, tbl_name, sql FROM sqlite_schema \
             WHERE sql IS NOT NULL AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' ORDER BY rowid",
        )
        .map_err(lite_err)?;
    let rows = stmt
        .query_map([], |r| Ok(Obj { kind: r.get(0)?, name: r.get(1)?, tbl: r.get(2)?, sql: r.get(3)? }))
        .map_err(lite_err)?;
    rows.collect::<Result<_, _>>().map_err(lite_err)
}

fn is_virtual(o: &Obj) -> bool {
    o.sql.get(..20).is_some_and(|s| s.eq_ignore_ascii_case("CREATE VIRTUAL TABLE"))
}

fn same(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

fn run(path: &Path, opts: &DumpOptions, tx: mpsc::Sender<Msg>) -> DbResult<DumpSummary> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| DbError::new(ErrorKind::Connection, e.to_string()))?;
    conn.busy_timeout(std::time::Duration::from_secs(5)).map_err(lite_err)?;
    conn.execute_batch("BEGIN").map_err(lite_err)?;

    let all = objects(&conn)?;
    let filter: Vec<&str> = opts.tables.iter().map(|t| t.strip_prefix("main.").unwrap_or(t.as_str())).collect();
    for name in &filter {
        if !all.iter().any(|o| matches!(o.kind.as_str(), "table" | "view") && same(&o.name, name)) {
            return Err(DbError::query(format!("no such table: {name}")));
        }
    }
    let vtables: Vec<&str> = all.iter().filter(|o| o.kind == "table" && is_virtual(o)).map(|o| o.name.as_str()).collect();
    let owner = |o: &Obj| {
        vtables.iter().copied().find(|v| {
            o.name.len() > v.len() + 1 && o.name.is_char_boundary(v.len()) && same(&o.name[..v.len()], v) && o.name.as_bytes()[v.len()] == b'_'
        })
    };
    let wanted = |name: &str| filter.is_empty() || filter.iter().any(|f| same(f, name));

    let tables: Vec<&Obj> = all
        .iter()
        .filter(|o| o.kind == "table")
        .filter(|o| match (is_virtual(o), owner(o)) {
            (true, _) => !opts.data_only && wanted(&o.name),
            (false, Some(v)) => !opts.data_only && wanted(v),
            (false, None) => wanted(&o.name),
        })
        .collect();
    let dumped = |tbl: &str| tables.iter().any(|t| same(&t.name, tbl));

    let mut sink = Sink { tx, buf: Vec::new() };
    let mut summary = DumpSummary::default();
    let file = path.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
    sink.put(&format!("-- quarry dump of {} (SQLite {})\n", one_line(&file), rusqlite::version()))?;
    sink.put("PRAGMA foreign_keys=OFF;\nBEGIN TRANSACTION;\n")?;

    let mut writable = false;
    for t in &tables {
        sink.progress(&t.name, summary.rows)?;
        summary.tables += 1;
        if is_virtual(t) {
            if !writable {
                sink.put("PRAGMA writable_schema=ON;\n")?;
                writable = true;
            }
            sink.put(&format!(
                "INSERT INTO sqlite_schema(type,name,tbl_name,rootpage,sql) VALUES('table',{n},{n},0,{});\n",
                quote(&t.sql),
                n = quote(&t.name),
            ))?;
            continue;
        }
        if !opts.data_only {
            let create = match (owner(t), t.sql.strip_prefix("CREATE TABLE ")) {
                (Some(_), Some(rest)) => format!("CREATE TABLE IF NOT EXISTS {rest}"),
                _ => t.sql.clone(),
            };
            sink.put(&format!("{create};\n"))?;
        }
        if !opts.schema_only {
            dump_rows(&conn, &mut sink, &mut summary, &t.name, opts.rows_per_insert.max(1))?;
        }
    }

    let has_seq = conn
        .query_row("SELECT count(*) FROM sqlite_schema WHERE name = 'sqlite_sequence'", [], |r| r.get::<_, i64>(0))
        .map_err(lite_err)?
        > 0;
    if has_seq && !opts.schema_only {
        let mut stmt = conn.prepare("SELECT name, seq FROM sqlite_sequence ORDER BY rowid").map_err(lite_err)?;
        let seqs: Vec<(String, i64)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(lite_err)?
            .collect::<Result<_, _>>()
            .map_err(lite_err)?;
        let seqs: Vec<_> = seqs.into_iter().filter(|(n, _)| dumped(n)).collect();
        if !seqs.is_empty() {
            if !writable {
                sink.put("PRAGMA writable_schema=ON;\n")?;
                writable = true;
            }
            sink.put("CREATE TABLE IF NOT EXISTS sqlite_sequence(name,seq);\n")?;
            if filter.is_empty() {
                sink.put("DELETE FROM sqlite_sequence;\n")?;
            } else {
                let names: Vec<String> = seqs.iter().map(|(n, _)| quote(n)).collect();
                sink.put(&format!("DELETE FROM sqlite_sequence WHERE name IN ({});\n", names.join(",")))?;
            }
            for (name, seq) in &seqs {
                sink.put(&format!("INSERT INTO sqlite_sequence VALUES({},{seq});\n", quote(name)))?;
            }
        }
    }

    if !opts.data_only {
        for o in all.iter().filter(|o| matches!(o.kind.as_str(), "view" | "trigger" | "index")) {
            let keep = match o.kind.as_str() {
                "view" => wanted(&o.name),
                _ => dumped(&o.tbl) || filter.iter().any(|f| same(f, &o.tbl)),
            };
            if !keep {
                continue;
            }
            sink.put(&format!("{};\n", o.sql))?;
            if o.kind == "view" {
                summary.views += 1;
            } else {
                summary.other_objects += 1;
            }
        }
    }
    if writable {
        sink.put("PRAGMA writable_schema=OFF;\n")?;
    }
    sink.put("COMMIT;\n")?;
    sink.flush()?;
    let _ = conn.execute_batch("COMMIT");
    Ok(summary)
}

fn dump_rows(conn: &Connection, sink: &mut Sink, summary: &mut DumpSummary, table: &str, per_insert: usize) -> DbResult<()> {
    let mut cols: Vec<String> = Vec::new();
    let mut any_hidden = false;
    {
        let mut info = conn.prepare(&format!("PRAGMA table_xinfo({})", ident(table))).map_err(lite_err)?;
        let rows = info.query_map([], |r| Ok((r.get::<_, String>(1)?, r.get::<_, i64>(6)?))).map_err(lite_err)?;
        for row in rows {
            let (name, hidden) = row.map_err(lite_err)?;
            if hidden == 0 {
                cols.push(ident(&name));
            } else {
                any_hidden = true;
            }
        }
    }
    if cols.is_empty() {
        return Ok(());
    }
    let head = if any_hidden {
        format!("INSERT INTO {}({}) VALUES", ident(table), cols.join(","))
    } else {
        format!("INSERT INTO {} VALUES", ident(table))
    };
    let mut stmt = conn.prepare(&format!("SELECT {} FROM {}", cols.join(","), ident(table))).map_err(lite_err)?;
    let mut rows = stmt.query([]).map_err(lite_err)?;
    let mut text = String::new();
    let mut in_stmt = 0usize;
    let mut since_progress = 0u64;
    while let Some(row) = rows.next().map_err(lite_err)? {
        if in_stmt == 0 {
            text.push_str(&head);
        } else {
            text.push(',');
        }
        text.push('(');
        for i in 0..cols.len() {
            if i > 0 {
                text.push(',');
            }
            push_value(&mut text, row.get_ref(i).map_err(lite_err)?);
        }
        text.push(')');
        in_stmt += 1;
        summary.rows += 1;
        since_progress += 1;
        if in_stmt >= per_insert || text.len() >= MAX_STATEMENT {
            text.push_str(";\n");
            sink.put(&text)?;
            text.clear();
            in_stmt = 0;
        }
        if since_progress >= PROGRESS_EVERY {
            since_progress = 0;
            sink.progress(table, summary.rows)?;
        }
    }
    if in_stmt > 0 {
        text.push_str(";\n");
        sink.put(&text)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::process::{Command, Stdio};

    use rusqlite::types::Value;

    use super::*;
    use crate::db::Backend;

    fn tmp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("quarry-dump-sqlite-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn source(path: &Path) -> bool {
        let c = Connection::open(path).unwrap();
        c.execute_batch(
            "CREATE TABLE customers (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL, note TEXT, avatar BLOB, score REAL);
             INSERT INTO customers(name, note, avatar, score) VALUES
               ('Ana', 'likes; semicolons', x'00ff', 0.1),
               ('Bo', 'line1' || char(10) || 'line2' || char(13, 10) || 'tab' || char(9), NULL, 1e-300),
               ('O''Brien', 'ünïcödé 日本語 🦀 \"quoted\"', x'', NULL),
               ('Dee', '', x'27', 5e-324);
             DELETE FROM customers WHERE name = 'Dee';
             CREATE TABLE nums (id INTEGER PRIMARY KEY, big INTEGER, small INTEGER, r REAL, n NUMERIC);
             INSERT INTO nums VALUES (1, 9223372036854775807, -9223372036854775808, 1.7976931348623157e308, 9.99),
                                     (2, 0, -1, -0.0, 120.5), (3, NULL, NULL, 9e999, '12abc'), (4, 1, 2, -9e999, 3);
             CREATE TABLE orders (id INTEGER PRIMARY KEY, customer_id INTEGER REFERENCES customers(id), total NUMERIC,
                                  doubled REAL GENERATED ALWAYS AS (total*2) VIRTUAL, stored INTEGER GENERATED ALWAYS AS (id+1) STORED);
             INSERT INTO orders(id, customer_id, total) VALUES (1,1,9.99),(2,2,0),(3,3,120.5);
             CREATE TABLE big (id INTEGER PRIMARY KEY, v TEXT);
             WITH RECURSIVE s(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM s WHERE i < 1234)
               INSERT INTO big SELECT i, 'row ''' || i || ''';' FROM s;
             CREATE TABLE \"we ird\"\"name\" (\"a b\" TEXT, \"c\"\"d\" INTEGER);
             INSERT INTO \"we ird\"\"name\" VALUES ('x', 1);
             CREATE VIEW big_orders AS SELECT * FROM orders WHERE total > 100;
             CREATE TRIGGER customers_touch AFTER UPDATE ON customers BEGIN UPDATE customers SET score = score + 1 WHERE id = NEW.id; END;
             CREATE INDEX orders_customer ON orders(customer_id);",
        )
        .unwrap();
        c.execute_batch(
            "CREATE VIRTUAL TABLE docs USING fts5(title, body);
             INSERT INTO docs VALUES ('first', 'the quick brown fox'), ('second', 'jumps over; the lazy ''dog''');",
        )
        .is_ok()
    }

    async fn run_dump(path: &Path, opts: &DumpOptions) -> (String, DumpSummary, Vec<(String, u64)>) {
        let mut spec = ConnSpec::new(Backend::Sqlite);
        spec.path = Some(path.to_path_buf());
        let mut out: Vec<u8> = Vec::new();
        let mut seen = Vec::new();
        let mut on = |n: &str, r: u64| seen.push((n.to_string(), r));
        let summary = dump(&spec, &mut out, opts, &mut on).await.unwrap();
        (String::from_utf8(out).unwrap(), summary, seen)
    }

    fn rows_of(c: &Connection, table: &str) -> Vec<Vec<Value>> {
        let mut stmt = c.prepare(&format!("SELECT * FROM {}", ident(table))).unwrap();
        let n = stmt.column_count();
        let mut rows: Vec<Vec<Value>> = stmt.query_map([], |r| (0..n).map(|i| r.get::<_, Value>(i)).collect()).unwrap().map(|r| r.unwrap()).collect();
        rows.sort_by_key(|r| format!("{r:?}"));
        rows
    }

    fn schema(c: &Connection) -> Vec<(String, String, String, String)> {
        let mut stmt = c.prepare("SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY name").unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get::<_, Option<String>>(3)?.unwrap_or_default())))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    }

    fn assert_same(src: &Path, copy: &Path, how: &str) {
        let a = Connection::open(src).unwrap();
        let b = Connection::open(copy).unwrap();
        assert_eq!(schema(&a), schema(&b), "{how}: sqlite_schema differs");
        for (_, table, _, _) in schema(&a).into_iter().filter(|s| s.0 == "table") {
            assert_eq!(rows_of(&a, &table), rows_of(&b, &table), "{how}: rows of {table} differ");
        }
    }

    #[tokio::test]
    async fn script_reloads_identically_with_rusqlite_and_sqlite3_cli() {
        let dir = tmp("roundtrip");
        let src = dir.join("src.db");
        let fts = source(&src);
        assert!(fts, "bundled SQLite should have fts5");
        let opts = DumpOptions { rows_per_insert: 100, ..Default::default() };
        let (script, summary, seen) = run_dump(&src, &opts).await;

        assert!(script.starts_with("-- quarry dump of src.db (SQLite "));
        let evil = dir.join("a\nDROP TABLE customers;\r.db");
        std::fs::copy(&src, &evil).unwrap();
        let (evil_script, ..) = run_dump(&evil, &opts).await;
        let header = evil_script.lines().next().unwrap();
        assert!(header.starts_with("-- quarry dump of a DROP TABLE customers; .db (SQLite "), "{header}");
        assert!(!evil_script.lines().any(|l| l.starts_with("DROP TABLE customers;")), "a file name cannot inject SQL");
        assert!(!script.contains("unistr"));
        assert_eq!(script.matches("INSERT INTO \"big\" VALUES").count(), 13, "1234 rows at 100 per statement");
        assert!(script.contains("INSERT INTO \"orders\"(\"id\",\"customer_id\",\"total\") VALUES"), "generated columns omitted");
        assert!(script.contains("line1\nline2"));
        assert_eq!((summary.views, summary.other_objects), (1, 2));
        assert!(seen.iter().any(|(n, _)| n == "big") && seen.iter().any(|(n, _)| n == "customers"));
        assert!(script.contains("PRAGMA writable_schema=ON;"));

        let viaconn = dir.join("via_rusqlite.db");
        Connection::open(&viaconn).unwrap().execute_batch(&script).unwrap();
        assert_same(&src, &viaconn, "rusqlite execute_batch");

        let viacli = dir.join("via_cli.db");
        let mut child = Command::new("sqlite3")
            .arg(&viacli)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(script.as_bytes()).unwrap();
        let res = child.wait_with_output().unwrap();
        assert!(res.status.success() && res.stderr.is_empty(), "sqlite3: {}", String::from_utf8_lossy(&res.stderr));
        assert_same(&src, &viacli, "sqlite3 CLI");

        let c = Connection::open(&viaconn).unwrap();
        let hits: i64 = c.query_row("SELECT count(*) FROM docs WHERE docs MATCH 'fox'", [], |r| r.get(0)).unwrap();
        assert_eq!(hits, 1);
        let seq: i64 = c.query_row("SELECT seq FROM sqlite_sequence WHERE name = 'customers'", [], |r| r.get(0)).unwrap();
        assert_eq!(seq, 4, "the deleted row's id stays consumed");
    }

    #[tokio::test]
    async fn table_filter_keeps_only_that_tables_objects() {
        let dir = tmp("filter");
        let src = dir.join("src.db");
        source(&src);
        let opts = DumpOptions { tables: vec!["main.orders".into()], ..Default::default() };
        let (script, summary, _) = run_dump(&src, &opts).await;
        assert!(script.contains("CREATE TABLE orders") && script.contains("orders_customer"));
        assert!(!script.contains("customers_touch") && !script.contains("CREATE TABLE customers"));
        assert!(!script.contains("big_orders") && !script.contains("sqlite_sequence"));
        assert_eq!((summary.tables, summary.rows, summary.views, summary.other_objects), (1, 3, 0, 1));
    }

    #[tokio::test]
    async fn unknown_table_is_an_error() {
        let dir = tmp("unknown");
        let src = dir.join("src.db");
        source(&src);
        let mut spec = ConnSpec::new(Backend::Sqlite);
        spec.path = Some(src);
        let opts = DumpOptions { tables: vec!["nope".into()], ..Default::default() };
        let err = dump(&spec, &mut Vec::new(), &opts, &mut |_, _| {}).await.unwrap_err();
        assert!(err.message.contains("nope"));
    }

    #[tokio::test]
    async fn schema_only_and_data_only() {
        let dir = tmp("modes");
        let src = dir.join("src.db");
        source(&src);
        let (schema_only, s, _) = run_dump(&src, &DumpOptions { schema_only: true, ..Default::default() }).await;
        assert!(schema_only.contains("CREATE TABLE big") && schema_only.contains("CREATE VIEW"));
        assert!(!schema_only.contains("INSERT INTO \"") && !schema_only.contains("sqlite_sequence"));
        assert_eq!(s.rows, 0);

        let (data_only, s, _) = run_dump(&src, &DumpOptions { data_only: true, ..Default::default() }).await;
        assert!(data_only.contains("INSERT INTO \"big\"") && data_only.contains("INSERT INTO sqlite_sequence"));
        assert!(!data_only.contains("CREATE TABLE customers") && !data_only.contains("CREATE VIEW"));
        assert!(!data_only.contains("CREATE INDEX") && !data_only.contains("CREATE TRIGGER"));
        assert!(s.rows >= 1234);
    }

    #[tokio::test]
    async fn progress_reports_every_ten_thousand_rows() {
        let dir = tmp("progress");
        let src = dir.join("src.db");
        Connection::open(&src)
            .unwrap()
            .execute_batch(
                "CREATE TABLE t (id INTEGER PRIMARY KEY);
                 WITH RECURSIVE s(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM s WHERE i < 25000) INSERT INTO t SELECT i FROM s;",
            )
            .unwrap();
        let (_, summary, seen) = run_dump(&src, &DumpOptions::default()).await;
        assert_eq!(summary.rows, 25_000);
        assert_eq!(seen, vec![("t".into(), 0), ("t".into(), 10_000), ("t".into(), 20_000)]);
    }
}
