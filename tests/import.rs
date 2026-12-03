//! The import executor against real servers, each in its own `quarry_test_import_*` database or a
//! temp SQLite file (unreachable servers are skipped).

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use quarry::conn::ConnSpec;
use quarry::db::*;
use quarry::import::run::{Found, Importer, Step, prescan};
use quarry::import::{ImportOptions, OnError, TxMode, input};
use std::sync::{Arc, Mutex};

use quarry::progress::{Failure, Hint, Outcome, OutcomeKind, Surface};

/// Compile-time check: the TUI runs imports on spawned tasks.
#[allow(dead_code)]
fn importer_futures_are_send(i: &mut Importer, c: &mut Connection) {
    fn send<T: Send>(_: T) {}
    send(i.step(c));
    send(i.abort(c));
}

struct Run {
    outcome: Outcome,
    metas: Vec<(String, u64)>,
    failures: Vec<Failure>,
    seen: Vec<Seen>,
}

/// One call of the per-statement observer.
struct Seen {
    sql: String,
    line: u64,
    elapsed: Duration,
    error: Option<DbError>,
    notices: Vec<Notice>,
}

async fn import(conn: &mut Connection, path: &Path, opts: ImportOptions) -> Run {
    let backend = conn.backend();
    let scan = prescan(|| input::open(path), backend, ";").expect("prescan");
    let mut imp = Importer::new(input::open(path).expect("open"), Some(scan), backend, ";", "test".into(), opts);
    let mut metas = Vec::new();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    imp.on_statement(Box::new(move |d| {
        let (sql, line, elapsed) = (d.sql.to_string(), d.line, d.elapsed);
        sink.lock().unwrap().push(Seen { sql, line, elapsed, error: d.error.cloned(), notices: d.notices.to_vec() });
    }));
    loop {
        match imp.step(conn).await {
            Step::Running => {}
            Step::Meta { text, line } => metas.push((text, line)),
            Step::Finished(outcome) => {
                let seen = std::mem::take(&mut *seen.lock().unwrap());
                return Run { outcome: *outcome, metas, failures: imp.failures().to_vec(), seen };
            }
        }
    }
}

fn opts(tx: TxMode, on_error: OnError) -> ImportOptions {
    ImportOptions { tx, on_error, ..Default::default() }
}

fn done(o: &Outcome) -> (Option<&str>, &str) {
    match &o.result {
        OutcomeKind::Done { objects, transactions } => (objects.as_deref(), transactions.as_deref().unwrap_or("")),
        other => panic!("expected the import to finish, got {other:#?}"),
    }
}

fn failed(o: &Outcome) -> &Failure {
    match &o.result {
        OutcomeKind::Failed(f) => f,
        other => panic!("expected the import to fail, got {other:#?}"),
    }
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/dumps").join(name)
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("quarry-import-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join(name)
}

fn write(name: &str, content: impl AsRef<[u8]>) -> PathBuf {
    let path = scratch(name);
    std::fs::write(&path, content).unwrap();
    path
}

async fn q(conn: &mut Connection, sql: &str) -> ResultSet {
    conn.query(sql).await.unwrap_or_else(|e| panic!("{sql}\n  failed: {e:?}"))
}

async fn one(conn: &mut Connection, sql: &str) -> String {
    q(conn, sql).await.rows.first().and_then(|r| r.first()).map(|v| v.display().into_owned()).unwrap_or_default()
}

fn server_spec(env: &str, default: &str) -> ConnSpec {
    let url = std::env::var(env).unwrap_or_else(|_| default.to_string());
    let mut spec = ConnSpec::parse(&url).expect("valid test URL");
    spec.connect_timeout = Some(Duration::from_secs(3));
    spec
}

fn pg_admin() -> ConnSpec {
    server_spec("QUARRY_TEST_PG", "postgres://postgres@127.0.0.1:5432/postgres")
}

fn my_admin() -> ConnSpec {
    server_spec("QUARRY_TEST_MYSQL", "mysql://root@127.0.0.1:3306")
}

/// A throwaway server database named `quarry_test_import_<tag>`.
struct TestDb {
    admin: ConnSpec,
    spec: ConnSpec,
    name: String,
}

impl TestDb {
    async fn create(admin: ConnSpec, tag: &str) -> Option<(TestDb, Connection)> {
        let mut conn = match Connection::connect(&admin).await {
            Ok(c) => c,
            Err(e) => {
                eprintln!("SKIP: {} not reachable at {} ({e})", admin.backend, admin.display_url());
                return None;
            }
        };
        let name = format!("quarry_test_import_{tag}");
        let force = if admin.backend == Backend::Postgres { " WITH (FORCE)" } else { "" };
        q(&mut conn, &format!("DROP DATABASE IF EXISTS {name}{force}")).await;
        q(&mut conn, &format!("CREATE DATABASE {name}")).await;
        let spec = ConnSpec { database: Some(name.clone()), ..admin.clone() };
        let db = Connection::connect(&spec).await.expect("connect to test database");
        Some((TestDb { admin, spec, name }, db))
    }

    async fn connect(&self) -> Connection {
        Connection::connect(&self.spec).await.expect("connect to test database")
    }

    async fn drop(self, conn: Connection) {
        drop(conn);
        let mut admin = Connection::connect(&self.admin).await.expect("admin connection");
        let force = if self.admin.backend == Backend::Postgres { " WITH (FORCE)" } else { "" };
        q(&mut admin, &format!("DROP DATABASE IF EXISTS {}{force}", self.name)).await;
    }
}

async fn sqlite(name: &str) -> (PathBuf, Connection) {
    let path = scratch(name);
    let _ = std::fs::remove_file(&path);
    let spec = ConnSpec::parse(&format!("sqlite://{}", path.display())).expect("sqlite URL");
    (path, Connection::connect(&spec).await.expect("open sqlite file"))
}

async fn check_pg_fixture(c: &mut Connection) {
    assert_eq!(one(c, "SELECT count(*) FROM public.customers").await, "3");
    assert_eq!(one(c, "SELECT count(*) FROM public.orders").await, "3");
    assert_eq!(one(c, "SELECT encode(avatar, 'hex') FROM public.customers WHERE id = 1").await, "00ff");
    assert_eq!(one(c, "SELECT note FROM public.customers WHERE id = 2").await, "tab\there\nnewline");
    assert_eq!(one(c, "SELECT note FROM public.customers WHERE id = 3").await, "back\\slash \\. not end");
    assert_eq!(one(c, "SELECT meta::text FROM public.orders WHERE id = 1").await, r#"{"k": "v; x"}"#);
    assert_eq!(one(c, "SELECT string_agg(id::text, ',') FROM public.big_orders").await, "3", "the view works");
    assert_eq!(one(c, "SELECT last_value FROM public.customers_id_seq").await, "3");
    q(c, "UPDATE public.customers SET name = 'Ann' WHERE id = 1").await;
    assert_eq!(one(c, "SELECT created > '2026-06-01' FROM public.customers WHERE id = 1").await, "true", "the trigger fires");
}

#[tokio::test]
async fn pg_plain_dump_loads_in_one_transaction() {
    let Some((db, mut c)) = TestDb::create(pg_admin(), "pg").await else { return };
    let run = import(&mut c, &fixture("pg18_plain.sql"), ImportOptions::default()).await;
    let (objects, tx) = done(&run.outcome);
    assert_eq!(tx, "1 transaction");
    assert_eq!(objects, Some("2 tables · 1 view · 1 function · 1 trigger · 1 index · 2 sequences"));
    assert!(run.metas.is_empty(), "\\restrict / \\unrestrict are dropped silently: {:?}", run.metas);
    assert_eq!(run.outcome.progress.rows, 6, "rows from both COPY blocks");
    assert!(run.outcome.progress.detail.as_deref().unwrap_or("").starts_with("PostgreSQL 18 dump · "));
    assert!(!c.in_transaction());
    let mut fresh = db.connect().await;
    check_pg_fixture(&mut fresh).await;
    drop(fresh);
    db.drop(c).await;
}

#[tokio::test]
async fn pg_gzipped_dump_loads() {
    let Some((db, mut c)) = TestDb::create(pg_admin(), "pg_gz").await else { return };
    let path = scratch("pg18_plain.sql.gz");
    let mut gz = flate2::write::GzEncoder::new(std::fs::File::create(&path).unwrap(), flate2::Compression::default());
    gz.write_all(&std::fs::read(fixture("pg18_plain.sql")).unwrap()).unwrap();
    gz.finish().unwrap();
    let run = import(&mut c, &path, ImportOptions::default()).await;
    done(&run.outcome);
    assert!(run.outcome.progress.detail.as_deref().unwrap_or("").starts_with("gzip · PostgreSQL 18 dump"));
    assert_eq!(run.outcome.progress.bytes, std::fs::metadata(&path).unwrap().len(), "progress counts compressed bytes");
    check_pg_fixture(&mut c).await;
    db.drop(c).await;
}

#[tokio::test]
async fn pg_inserts_dump_loads() {
    let Some((db, mut c)) = TestDb::create(pg_admin(), "pg_ins").await else { return };
    let run = import(&mut c, &fixture("pg18_inserts.sql"), ImportOptions::default()).await;
    done(&run.outcome);
    assert_eq!(run.outcome.progress.rows, 6);
    check_pg_fixture(&mut c).await;
    db.drop(c).await;
}

#[tokio::test]
async fn mysql_dump_loads_raw_binary_routines_and_views() {
    let Some((db, mut c)) = TestDb::create(my_admin(), "my").await else { return };
    let run = import(&mut c, &fixture("mysql84.sql"), ImportOptions::default()).await;
    let (_, tx) = done(&run.outcome);
    assert!(tx.starts_with("autocommit off"), "{tx}");
    assert_eq!(one(&mut c, "SELECT @@autocommit").await, "1", "autocommit is restored");
    assert_eq!(one(&mut c, "SELECT HEX(avatar) FROM customers WHERE id = 1").await, "00FF", "the raw 0xFF byte went as is");
    assert_eq!(one(&mut c, "SELECT note FROM customers WHERE id = 2").await, "tab\there\nnewline");
    assert_eq!(one(&mut c, "SELECT note FROM customers WHERE id = 3").await, "back\\slash");
    assert_eq!(one(&mut c, "SELECT COUNT(*) FROM orders").await, "3");
    assert_eq!(one(&mut c, "SELECT GROUP_CONCAT(id) FROM big_orders").await, "3", "the final view, not the placeholder");
    let exists = |table: &str, column: &str, name: &str| {
        format!("SELECT COUNT(*) FROM information_schema.{table} WHERE {column} = '{name}' AND {}", if table == "ROUTINES" { "ROUTINE_SCHEMA = DATABASE()" } else if table == "TRIGGERS" { "TRIGGER_SCHEMA = DATABASE()" } else { "TABLE_SCHEMA = DATABASE()" })
    };
    assert_eq!(one(&mut c, &exists("VIEWS", "TABLE_NAME", "big_orders")).await, "1");
    assert_eq!(one(&mut c, &exists("TRIGGERS", "TRIGGER_NAME", "customers_touch")).await, "1");
    assert_eq!(one(&mut c, &exists("ROUTINES", "ROUTINE_NAME", "add_order")).await, "1");
    db.drop(c).await;
}

#[tokio::test]
async fn sqlite_dump_with_its_own_transaction_loads_unwrapped() {
    let (path, mut c) = sqlite("sqlite_dump.db").await;
    let run = import(&mut c, &fixture("sqlite.sql"), ImportOptions::default()).await;
    let (_, tx) = done(&run.outcome);
    assert_eq!(tx, "each statement committed on its own: script manages its own transactions");
    assert!(!c.in_transaction(), "the script's COMMIT ended its transaction");
    assert_eq!(one(&mut c, "SELECT hex(avatar) FROM customers WHERE id = 1").await, "00FF");
    assert_eq!(one(&mut c, "SELECT note FROM customers WHERE id = 2").await, "line1\nline2");
    assert_eq!(one(&mut c, "SELECT group_concat(id) FROM big_orders").await, "3");
    assert_eq!(one(&mut c, "SELECT seq FROM sqlite_sequence WHERE name = 'customers'").await, "3");
    drop(c);
    // The sqlite3 shell loading the same file is the reference for "identical".
    let reference = scratch("sqlite_reference.db");
    let _ = std::fs::remove_file(&reference);
    let dump = |db: &Path| std::process::Command::new("sqlite3").arg(db).arg(".dump").output().unwrap().stdout;
    let load = std::process::Command::new("sqlite3")
        .arg("-bail")
        .arg(&reference)
        .stdin(std::fs::File::open(fixture("sqlite.sql")).unwrap())
        .output();
    match load {
        Ok(out) if out.status.success() => {
            let (ours, theirs) = (dump(&path), dump(&reference));
            assert_eq!(String::from_utf8_lossy(&ours), String::from_utf8_lossy(&theirs));
        }
        _ => eprintln!("SKIP: sqlite3 shell not available for the reference comparison"),
    }
}

const FAILS_AT_5: &str = "CREATE TABLE t (id int);
INSERT INTO t VALUES (1);
INSERT INTO t VALUES (2);
INSERT INTO t VALUES (3);
INSERT INTO missing VALUES (4);
INSERT INTO t VALUES (5);
";

#[tokio::test]
async fn pg_failure_rolls_everything_back() {
    let Some((db, mut c)) = TestDb::create(pg_admin(), "pg_rollback").await else { return };
    let run = import(&mut c, &write("rollback-pg.sql", FAILS_AT_5), ImportOptions::default()).await;
    let f = failed(&run.outcome);
    assert_eq!(f.location.as_deref(), Some("rollback-pg.sql:5"));
    assert_eq!((f.statement_index, f.statement_line, f.code.as_deref()), (Some(5), Some(5), Some("42P01")));
    assert_eq!(f.statement.as_deref(), Some("INSERT INTO missing VALUES (4)"));
    assert_eq!(f.state, "Rolled back — nothing changed.");
    assert_eq!(one(&mut c, "SELECT to_regclass('public.t') IS NULL").await, "true", "the CREATE TABLE was rolled back too");
    assert!(!c.in_transaction());
    db.drop(c).await;
}

#[tokio::test]
async fn sqlite_failure_rolls_everything_back() {
    let (_, mut c) = sqlite("rollback.db").await;
    let run = import(&mut c, &write("rollback-lite.sql", FAILS_AT_5), ImportOptions::default()).await;
    let f = failed(&run.outcome);
    assert_eq!(f.statement_line, Some(5));
    assert_eq!(f.state, "Rolled back — nothing changed.");
    assert_eq!(one(&mut c, "SELECT count(*) FROM sqlite_master").await, "0");
}

#[tokio::test]
async fn mysql_failure_rolls_back_rows_and_says_ddl_stays() {
    let Some((db, mut c)) = TestDb::create(my_admin(), "my_rollback").await else { return };
    let run = import(&mut c, &write("rollback-my.sql", FAILS_AT_5), ImportOptions::default()).await;
    let f = failed(&run.outcome);
    assert_eq!(f.statement_line, Some(5));
    assert!(f.state.contains("MySQL can't roll back DDL: tables created before the error remain"), "{}", f.state);
    assert_eq!(one(&mut c, "SELECT COUNT(*) FROM t").await, "0", "the INSERTs after the DDL were rolled back");
    assert_eq!(f.hint, Some(Hint::ResumeFrom(2)));
    assert_eq!(one(&mut c, "SELECT @@autocommit").await, "1");
    db.drop(c).await;
}

#[tokio::test]
async fn mysql_commits_before_a_client_command_changes_the_connection() {
    let Some((db, mut c)) = TestDb::create(my_admin(), "my_conn").await else { return };
    let script = "CREATE TABLE t (id int);\nINSERT INTO t VALUES (1);\n\\u quarry_test_import_my_conn\nINSERT INTO t VALUES (2);\n";
    let path = write("reconnect-my.sql", script);
    let mut imp = Importer::new(input::open(&path).unwrap(), None, Backend::MySql, ";", "test".into(), ImportOptions::default());
    let mut other = db.connect().await;
    loop {
        match imp.step(&mut c).await {
            Step::Running => {}
            Step::Meta { line, .. } => {
                assert_eq!(line, 3);
                assert_eq!(one(&mut other, "SELECT COUNT(*) FROM t").await, "1", "a new connection would drop uncommitted rows");
                assert_eq!(one(&mut c, "SELECT @@autocommit").await, "1");
            }
            Step::Finished(o) => {
                done(&o);
                break;
            }
        }
    }
    assert_eq!(one(&mut other, "SELECT COUNT(*) FROM t").await, "2");
    drop(other);
    db.drop(c).await;
}

/// The rule exactly as pg_get_ruledef and pg_dump print it: its `;`s are inside parentheses.
const PG_RULE: &str = "CREATE RULE r2 AS
    ON INSERT TO public.log DO ( UPDATE public.counters SET n = 0;
 DELETE FROM public.cache;
);";

#[tokio::test]
async fn pg_rule_with_several_actions_loads_whole() {
    let Some((db, mut c)) = TestDb::create(pg_admin(), "pg_rule").await else { return };
    let script = format!(
        "CREATE TABLE public.log (id int);
CREATE TABLE public.counters (n int);
CREATE TABLE public.cache (k int);
INSERT INTO public.counters VALUES (5);
INSERT INTO public.cache VALUES (1), (2), (3);
{PG_RULE}
"
    );
    let run = import(&mut c, &write("rule.sql", script), opts(TxMode::Auto, OnError::Continue)).await;
    done(&run.outcome);
    assert_eq!((run.outcome.progress.errors, run.outcome.progress.statements), (0, 6));
    assert_eq!(one(&mut c, "SELECT count(*) FROM public.cache").await, "3", "no fragment of the rule ran on its own");
    q(&mut c, "SET search_path = ''").await;
    assert_eq!(one(&mut c, "SELECT pg_get_ruledef(oid) FROM pg_rewrite WHERE rulename = 'r2'").await, PG_RULE);
    q(&mut c, "INSERT INTO public.log VALUES (1)").await;
    assert_eq!(one(&mut c, "SELECT n FROM public.counters").await, "0");
    assert_eq!(one(&mut c, "SELECT count(*) FROM public.cache").await, "0", "both actions are in the rule");
    db.drop(c).await;
}

#[tokio::test]
async fn mysql_minus_minus_digit_is_arithmetic_and_the_next_statement_stands_alone() {
    let Some((db, mut c)) = TestDb::create(my_admin(), "my_dashdash").await else { return };
    let script = "CREATE TABLE d2 (a int PRIMARY KEY);
INSERT INTO d2 VALUES (1);
UPDATE d2 SET a=a--1;
INSERT INTO d2 VALUES (10);
INSERT INTO d2 VALUES (10);
";
    let run = import(&mut c, &write("dashdash-my.sql", script), ImportOptions::default()).await;
    let lines: Vec<_> = run.seen.iter().map(|s| (s.line, s.sql.as_str())).collect();
    assert_eq!(lines[2..4], [(3, "UPDATE d2 SET a=a--1"), (4, "INSERT INTO d2 VALUES (10)")]);
    let f = failed(&run.outcome);
    assert_eq!((f.statement_line, f.code.as_deref()), (Some(5), Some("1062")), "the duplicate is reported at its line");
    db.drop(c).await;
}

#[tokio::test]
async fn pg_continue_skips_failures_with_savepoints() {
    let Some((db, mut c)) = TestDb::create(pg_admin(), "pg_continue").await else { return };
    let script = "CREATE TABLE t (id int PRIMARY KEY);
INSERT INTO t VALUES (1);
INSERT INTO t VALUES (2);
INSERT INTO t VALUES (2);
INSERT INTO t VALUES (3);
INSERT INTO t VALUES (4);
INSERT INTO t VALUES (1/0);
INSERT INTO t VALUES (5);
INSERT INTO t VALUES (6);
INSERT INTO t VALUES (7);
";
    let run = import(&mut c, &write("continue.sql", script), opts(TxMode::Auto, OnError::Continue)).await;
    let (_, tx) = done(&run.outcome);
    assert_eq!(tx, "1 transaction · failed at line 4, 7");
    assert_eq!(run.outcome.progress.errors, 2);
    assert_eq!(run.failures.iter().map(|f| f.code.as_deref().unwrap_or("")).collect::<Vec<_>>(), ["23505", "22012"]);
    assert_eq!(one(&mut c, "SELECT string_agg(id::text, ',' ORDER BY id) FROM t").await, "1,2,3,4,5,6,7");
    db.drop(c).await;
}

#[tokio::test]
async fn pg_copy_into_a_missing_table_is_skipped_and_the_connection_survives() {
    let Some((db, mut c)) = TestDb::create(pg_admin(), "pg_copy").await else { return };
    let script = "CREATE TABLE good (id int);
CREATE TABLE bad (id int, x no_such_type);
COPY bad (id, x) FROM stdin;
1\ta
\\.
COPY good (id, nope) FROM stdin;
9
\\.
COPY good (id) FROM stdin;
1
2
\\.
INSERT INTO good VALUES (3);
";
    let run = import(&mut c, &write("copy.sql", script), opts(TxMode::Auto, OnError::Continue)).await;
    let (_, tx) = done(&run.outcome);
    assert_eq!(tx, "1 transaction · failed at line 2, 3, 6");
    let codes: Vec<&str> = run.failures.iter().map(|f| f.code.as_deref().unwrap_or("")).collect();
    assert_eq!(codes, ["42704", "42P01", "42703"]);
    assert_eq!(run.outcome.progress.rows, 3);
    assert_eq!(one(&mut c, "SELECT string_agg(id::text, ',' ORDER BY id) FROM good").await, "1,2,3");
    db.drop(c).await;
}

#[tokio::test]
async fn pg_from_line_skips_statements_and_copy_blocks_before_it() {
    let Some((db, mut c)) = TestDb::create(pg_admin(), "pg_from").await else { return };
    q(&mut c, "CREATE TABLE t (id int)").await;
    let script = "INSERT INTO t VALUES (1);
COPY t (id) FROM stdin;
2
\\.
INSERT INTO t VALUES (3);
\\echo hello
INSERT INTO t VALUES (4);
";
    let o = ImportOptions { from_line: Some(3), ..Default::default() };
    let run = import(&mut c, &write("from.sql", script), o).await;
    done(&run.outcome);
    assert_eq!(run.metas, [("\\echo hello".to_string(), 6)], "client commands go back to the caller");
    assert_eq!(one(&mut c, "SELECT string_agg(id::text, ',' ORDER BY id) FROM t").await, "3,4");
    db.drop(c).await;
}

#[tokio::test]
async fn dry_run_counts_and_changes_nothing() {
    let (_, mut c) = sqlite("dry.db").await;
    q(&mut c, "CREATE TABLE t (a)").await;
    let script = "CREATE TABLE u (a);\nINSERT INTO t VALUES (1);\nINSERT INTO t VALUES (2);\nINSERT INTO t VALUES (3);\nDELETE FROM t;\n";
    let path = write("dry.sql", script);
    let scan = prescan(|| input::open(&path), Backend::Sqlite, ";").unwrap();
    assert_eq!(scan.statements, 5);
    assert_eq!(scan.destructive, [Found { line: 5, what: "DELETE without a WHERE clause affects every row".into() }]);
    assert_eq!(scan.ddl, Some(Found { line: 1, what: "CREATE".into() }));
    let run = import(&mut c, &path, ImportOptions { dry_run: true, ..Default::default() }).await;
    let (objects, tx) = done(&run.outcome);
    assert_eq!(objects, Some("3 INSERT · 1 CREATE · 1 DELETE"));
    assert_eq!(tx, "dry run: would run as 1 transaction");
    assert_eq!(one(&mut c, "SELECT count(*) FROM t").await, "0");
    assert_eq!(one(&mut c, "SELECT count(*) FROM sqlite_master WHERE name = 'u'").await, "0");
}

#[tokio::test]
async fn single_transaction_refuses_a_script_with_its_own_commit() {
    let (_, mut c) = sqlite("single.db").await;
    let run = import(&mut c, &fixture("sqlite.sql"), opts(TxMode::Single, OnError::Stop)).await;
    let f = failed(&run.outcome);
    assert!(f.message.contains("BEGIN at line 2"), "{}", f.message);
    assert_eq!(f.state, "Nothing was executed.");
    assert_eq!(one(&mut c, "SELECT count(*) FROM sqlite_master").await, "0");
}

#[tokio::test]
async fn invalid_utf8_fails_its_statement_on_sqlite() {
    let (_, mut c) = sqlite("utf8.db").await;
    let run = import(&mut c, &write("latin1.sql", b"CREATE TABLE t (a);\nINSERT INTO t VALUES ('caf\xe9');\n"), ImportOptions::default()).await;
    let f = failed(&run.outcome);
    assert!(f.message.starts_with("line 2 is not valid UTF-8"), "{}", f.message);
    assert_eq!(f.state, "Rolled back — nothing changed.");
    assert_eq!(one(&mut c, "SELECT count(*) FROM sqlite_master").await, "0");
}

#[tokio::test]
async fn pg_abort_rolls_back() {
    let Some((db, mut c)) = TestDb::create(pg_admin(), "pg_abort").await else { return };
    let mut script = String::from("CREATE TABLE t (id int);\n");
    for i in 0..3000 {
        script.push_str(&format!("INSERT INTO t VALUES ({i});\n"));
    }
    let path = write("abort.sql", script);
    let scan = prescan(|| input::open(&path), Backend::Postgres, ";").unwrap();
    let mut imp = Importer::new(input::open(&path).unwrap(), Some(scan), Backend::Postgres, ";", "test".into(), ImportOptions::default());
    assert!(matches!(imp.step(&mut c).await, Step::Running), "3000 statements take more than one step");
    assert!(imp.progress().statements > 0);
    let o = imp.abort(&mut c).await;
    match &o.result {
        OutcomeKind::Cancelled { state, resume_hint } => {
            assert_eq!(state, "Rolled back — nothing changed.");
            assert_eq!(resume_hint, &None);
        }
        other => panic!("expected Cancelled, got {other:?}"),
    }
    assert_eq!(one(&mut c, "SELECT to_regclass('public.t') IS NULL").await, "true");
    db.drop(c).await;
}

#[tokio::test]
async fn pg_twenty_thousand_inserts_are_fast() {
    let Some((db, mut c)) = TestDb::create(pg_admin(), "pg_speed").await else { return };
    let mut script = String::from("CREATE TABLE t (id int, v text);\n");
    for i in 0..20_000 {
        script.push_str(&format!("INSERT INTO t VALUES ({i}, 'row {i}');\n"));
    }
    let path = write("speed.sql", script);
    let started = Instant::now();
    let run = import(&mut c, &path, ImportOptions::default()).await;
    let took = started.elapsed();
    eprintln!("20,000 INSERTs imported in {took:?}");
    done(&run.outcome);
    assert_eq!(run.outcome.progress.rows, 20_000);
    assert_eq!(one(&mut c, "SELECT count(*) FROM t").await, "20000");
    assert!(took < Duration::from_secs(20), "took {took:?}");
    db.drop(c).await;
}

/// 1 CREATE, then single-row INSERTs into `t (id)` of 1..=n; the one at line `bad_at` repeats id 1.
fn inserts_failing_at(n: u64, bad_at: u64) -> String {
    let mut s = String::from("CREATE TABLE t (id int PRIMARY KEY);\n");
    for i in 1..=n {
        let id = if i + 1 == bad_at { 1 } else { i };
        s.push_str(&format!("INSERT INTO t VALUES ({id});\n"));
    }
    s
}

#[tokio::test]
async fn pg_failure_inside_a_pipelined_window_is_its_own_and_rolls_back() {
    let Some((db, mut c)) = TestDb::create(pg_admin(), "pg_window").await else { return };
    let run = import(&mut c, &write("window-pg.sql", inserts_failing_at(200, 120)), ImportOptions::default()).await;
    let f = failed(&run.outcome);
    assert_eq!(f.location.as_deref(), Some("window-pg.sql:120"));
    assert_eq!((f.statement_index, f.statement_line, f.code.as_deref()), (Some(120), Some(120), Some("23505")));
    assert_eq!(f.statement.as_deref(), Some("INSERT INTO t VALUES (1)"));
    assert_eq!(f.state, "Rolled back — nothing changed.");
    assert_eq!(run.outcome.progress.errors, 1, "the statements after it only fail because the transaction aborted");
    assert_eq!(run.outcome.progress.statements, 120, "the statements after the failure didn't run");
    assert_eq!(one(&mut c, "SELECT to_regclass('public.t') IS NULL").await, "true");
    assert!(!c.in_transaction());
    db.drop(c).await;
}

#[tokio::test]
async fn mysql_failure_inside_a_batch_is_its_own_and_rolls_back_the_rows() {
    let Some((db, mut c)) = TestDb::create(my_admin(), "my_window").await else { return };
    let run = import(&mut c, &write("window-my.sql", inserts_failing_at(200, 120)), ImportOptions::default()).await;
    let f = failed(&run.outcome);
    assert_eq!(f.location.as_deref(), Some("window-my.sql:120"));
    assert_eq!((f.statement_index, f.statement_line, f.code.as_deref()), (Some(120), Some(120), Some("1062")));
    assert_eq!(f.statement.as_deref(), Some("INSERT INTO t VALUES (1)"));
    assert_eq!(run.outcome.progress.errors, 1);
    assert_eq!(run.outcome.progress.statements, 120);
    assert_eq!(one(&mut c, "SELECT COUNT(*) FROM t").await, "0", "the rows before it were in the transaction");
    assert_eq!(f.hint, Some(Hint::ResumeFrom(2)), "nothing after the DDL committed");
    assert_eq!(one(&mut c, "SELECT @@autocommit").await, "1");
    db.drop(c).await;
}

/// Multi-row INSERTs, an UPDATE and a DELETE, so rows affected differ from statements.
const COUNTS: &str = "CREATE TABLE t (id int PRIMARY KEY, v int);
INSERT INTO t VALUES (1, 0), (2, 0), (3, 0);
INSERT INTO t VALUES (4, 0);
UPDATE t SET v = 1 WHERE id <= 2;
INSERT INTO t VALUES (5, 0), (6, 0);
DELETE FROM t WHERE id = 6;
UPDATE t SET v = 2 WHERE id = 99;
";

async fn check_counts(conn: &mut Connection, name: &str) {
    let run = import(conn, &write(name, COUNTS), ImportOptions::default()).await;
    done(&run.outcome);
    let p = &run.outcome.progress;
    assert_eq!((p.statements, p.rows, p.errors), (7, 3 + 1 + 2 + 2 + 1, 0), "each statement's own row count, once");
    assert_eq!(one(conn, "SELECT COUNT(*) FROM t").await, "5");
}

#[tokio::test]
async fn pg_counts_statements_and_rows_exactly() {
    let Some((db, mut c)) = TestDb::create(pg_admin(), "pg_counts").await else { return };
    check_counts(&mut c, "counts-pg.sql").await;
    db.drop(c).await;
}

#[tokio::test]
async fn mysql_counts_statements_and_rows_exactly() {
    let Some((db, mut c)) = TestDb::create(my_admin(), "my_counts").await else { return };
    check_counts(&mut c, "counts-my.sql").await;
    db.drop(c).await;
}

/// The SELECTs see every INSERT before them, so their counts prove the order.
async fn check_results_in_order(conn: &mut Connection, name: &str) {
    let script = "CREATE TABLE t (id int);
INSERT INTO t VALUES (1);
INSERT INTO t VALUES (2);
SELECT COUNT(*) AS n FROM t;
INSERT INTO t VALUES (3);
INSERT INTO t VALUES (4);
INSERT INTO t VALUES (5);
SELECT COUNT(*) AS n FROM t;
INSERT INTO t VALUES (6);
";
    let path = write(name, script);
    let backend = conn.backend();
    let scan = prescan(|| input::open(&path), backend, ";").unwrap();
    let mut imp = Importer::new(input::open(&path).unwrap(), Some(scan), backend, ";", "test".into(), ImportOptions::default());
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = seen.clone();
    imp.show_results(Box::new(move |ev| sink.lock().unwrap().push(ev)));
    loop {
        match imp.step(conn).await {
            Step::Finished(o) => {
                assert_eq!(o.progress.rows, 6, "rows the SELECTs returned aren't rows imported");
                done(&o);
                break;
            }
            other => assert!(matches!(other, Step::Running), "{other:?}"),
        }
    }
    let shown: Vec<String> = seen
        .lock()
        .unwrap()
        .iter()
        .filter_map(|ev| match ev {
            ExecEvent::Columns(c) => Some(format!("columns {}", c[0].name)),
            ExecEvent::Rows(r) => Some(format!("rows {}", r[0][0].display())),
            ExecEvent::Done(_) => Some("done".into()),
            ExecEvent::Notice(_) => None,
        })
        .collect();
    assert_eq!(shown, ["columns n", "rows 2", "done", "columns n", "rows 5", "done"]);
    assert_eq!(one(conn, "SELECT COUNT(*) FROM t").await, "6");
}

#[tokio::test]
async fn pg_select_results_reach_the_sink_in_order() {
    let Some((db, mut c)) = TestDb::create(pg_admin(), "pg_results").await else { return };
    check_results_in_order(&mut c, "results-pg.sql").await;
    db.drop(c).await;
}

#[tokio::test]
async fn mysql_select_results_reach_the_sink_in_order() {
    let Some((db, mut c)) = TestDb::create(my_admin(), "my_results").await else { return };
    check_results_in_order(&mut c, "results-my.sql").await;
    db.drop(c).await;
}

#[tokio::test]
async fn pg_cancelled_statement_ends_the_import_with_a_resume_line() {
    let Some((db, mut c)) = TestDb::create(pg_admin(), "pg_cancel").await else { return };
    let script = "CREATE TABLE t (id int);\nINSERT INTO t VALUES (1);\nSELECT pg_sleep(10);\nINSERT INTO t VALUES (2);\n";
    let path = write("cancel.sql", script);
    let o = ImportOptions { tx: TxMode::None, on_error: OnError::Continue, ..Default::default() };
    let mut imp = Importer::new(input::open(&path).unwrap(), None, Backend::Postgres, ";", "test".into(), o);
    let cancel = c.cancel_handle();
    let mut watcher = db.connect().await;
    let (step, _) = tokio::join!(
        async {
            loop {
                match imp.step(&mut c).await {
                    Step::Running => continue,
                    other => break other,
                }
            }
        },
        async {
            // A cancel that lands before pg_sleep starts finds the session idle and does nothing.
            let sleeping = "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() AND state = 'active' AND query LIKE 'SELECT pg_sleep%'";
            while one(&mut watcher, sleeping).await == "0" {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            cancel.cancel().await.expect("cancel request");
        }
    );
    drop(watcher);
    let Step::Finished(o) = step else { panic!("a cancelled statement ends the import, even under --continue") };
    match &o.result {
        OutcomeKind::Cancelled { state, resume_hint } => {
            assert_eq!(state, "2 statements before line 3 committed.");
            assert_eq!(resume_hint, &Some(Hint::ResumeFrom(3)));
        }
        other => panic!("expected Cancelled, got {other:?}"),
    }
    assert_eq!(one(&mut c, "SELECT count(*) FROM t").await, "1");
    db.drop(c).await;
}

#[tokio::test]
async fn sqlite_select_results_reach_the_sink_in_order() {
    let (_, mut c) = sqlite("results.db").await;
    check_results_in_order(&mut c, "results-lite.sql").await;
}

#[tokio::test]
async fn sqlite_batched_inserts_count_exactly_and_a_mid_batch_failure_rolls_back() {
    let (_, mut c) = sqlite("batch.db").await;
    let mut ok = String::from("CREATE TABLE t (id INTEGER PRIMARY KEY);\n");
    for i in 0..500 {
        ok += &format!("INSERT INTO t VALUES ({i});\n");
    }
    let run = import(&mut c, &write("batch-ok.sql", &ok), ImportOptions::default()).await;
    assert_eq!(run.outcome.progress.rows, 500);
    done(&run.outcome);
    assert_eq!(one(&mut c, "SELECT count(*) FROM t").await, "500");

    let mut bad = String::new();
    for i in 1000..1300 {
        bad += &format!("INSERT INTO t VALUES ({i});\n");
    }
    bad += "INSERT INTO t VALUES (7);\n";
    for i in 1300..1400 {
        bad += &format!("INSERT INTO t VALUES ({i});\n");
    }
    let run = import(&mut c, &write("batch-bad.sql", &bad), ImportOptions::default()).await;
    let f = failed(&run.outcome);
    assert_eq!(f.statement_line, Some(301));
    assert_eq!(f.statement.as_deref(), Some("INSERT INTO t VALUES (7)"));
    assert_eq!(f.state, "Rolled back — nothing changed.");
    assert_eq!(one(&mut c, "SELECT count(*) FROM t").await, "500");
}

#[test]
fn a_hint_is_worded_for_the_surface_that_shows_it() {
    let skip = |s| Hint::SkipFailing.text(s);
    assert!(skip(Surface::Cli).contains("--continue-on-error") && skip(Surface::Cli).contains("run the file again"));
    assert!(skip(Surface::Repl).contains("\\i") && skip(Surface::Repl).contains("start quarry with --continue-on-error"));
    assert!(skip(Surface::Tui).contains("On error") && !skip(Surface::Tui).contains("--"), "the TUI has no flags");
    let from = |s| Hint::ResumeFrom(7).text(s);
    assert!(from(Surface::Cli).contains("--from-line 7"));
    assert!(from(Surface::Repl).contains("\\i --from-line 7"));
    assert!(from(Surface::Tui).contains("line 7") && !from(Surface::Tui).contains("--from-line"), "the TUI has no from-line");
    assert!(Hint::OwnTransactions.text(Surface::Cli).contains("--no-transaction"));
    assert!(Hint::OwnTransactions.text(Surface::Tui).contains("Transaction"));
}

#[tokio::test]
async fn the_observer_sees_every_statement_once_in_order_batched_or_not() {
    for (admin, tag) in [(pg_admin(), "obs_pg"), (my_admin(), "obs_my")] {
        let Some((db, mut c)) = TestDb::create(admin, tag).await else { continue };
        let script = "CREATE TABLE t (id int);\nINSERT INTO t VALUES (1);\nINSERT INTO t VALUES (2);\nSELECT COUNT(*) FROM t;\nINSERT INTO t VALUES (3);\n";
        let run = import(&mut c, &write(&format!("{tag}.sql"), script), opts(TxMode::Every(1000), OnError::Stop)).await;
        done(&run.outcome);
        let seen: Vec<(&str, u64)> = run.seen.iter().map(|s| (s.sql.as_str(), s.line)).collect();
        let want: Vec<(&str, u64)> = script.lines().map(|l| l.trim_end_matches(';')).zip(1..).collect();
        assert_eq!(seen, want, "{tag}: each statement once, in order, with its line");
        assert!(run.seen.iter().all(|s| s.error.is_none() && s.elapsed > Duration::ZERO), "{tag}: every statement has a duration");
        db.drop(c).await;
    }
}

#[tokio::test]
async fn a_failing_statement_is_observed_with_its_error_and_keeps_the_servers_detail() {
    let Some((db, mut c)) = TestDb::create(pg_admin(), "obs_fail").await else { return };
    let script = "CREATE TABLE t (id int PRIMARY KEY);\nINSERT INTO t VALUES (1);\nINSERT INTO t VALUES (1);\n";
    for (tag, tx) in [("plain", TxMode::None), ("batched", TxMode::Single)] {
        q(&mut c, "DROP TABLE IF EXISTS t").await;
        let run = import(&mut c, &write(&format!("obs_fail_{tag}.sql"), script), opts(tx, OnError::Stop)).await;
        let f = failed(&run.outcome);
        assert_eq!(f.db_detail.as_deref(), Some("Key (id)=(1) already exists."), "{tag}");
        assert_eq!(f.statement_line, Some(3), "{tag}");
        let last = run.seen.last().expect("observed");
        assert_eq!((last.line, last.error.is_some()), (3, true), "{tag}: the failed statement is observed too");
        assert_eq!(run.seen.len(), 3, "{tag}");
    }
    db.drop(c).await;
}

#[tokio::test]
async fn postgres_notices_arrive_with_the_statement_that_raised_them() {
    let Some((db, mut c)) = TestDb::create(pg_admin(), "obs_notice").await else { return };
    let script = "SELECT 1;\nDO $$ BEGIN RAISE NOTICE 'hello %', 1; END $$;\nSELECT 2;\n";
    let run = import(&mut c, &write("obs_notice.sql", script), opts(TxMode::None, OnError::Stop)).await;
    done(&run.outcome);
    let with: Vec<u64> = run.seen.iter().filter(|s| s.notices.iter().any(|n| n.message == "hello 1")).map(|s| s.line).collect();
    assert_eq!(with, [2], "{:?}", run.seen.iter().map(|s| (s.line, s.notices.len())).collect::<Vec<_>>());
    db.drop(c).await;
}

#[tokio::test]
async fn mysql_warnings_are_read_for_a_statement_that_reports_them() {
    let Some((db, mut c)) = TestDb::create(my_admin(), "obs_warn").await else { return };
    let script = "SET SESSION sql_mode = '';\nCREATE TABLE t (s varchar(3));\nINSERT INTO t VALUES ('abcdef');\n";
    let run = import(&mut c, &write("obs_warn.sql", script), opts(TxMode::None, OnError::Stop)).await;
    done(&run.outcome);
    let insert = run.seen.iter().find(|s| s.line == 3).expect("observed");
    assert!(insert.notices.iter().any(|n| n.severity == "Warning" && n.message.contains("Data truncated")), "{:?}", insert.notices);
    db.drop(c).await;
}

#[tokio::test]
async fn a_mysql_warning_inside_a_batch_is_still_reported() {
    let Some((db, mut c)) = TestDb::create(my_admin(), "obs_warn_batch").await else { return };
    let script = "SET SESSION sql_mode = '';\nCREATE TABLE t (s varchar(3));\nINSERT INTO t VALUES ('abcdef');\nINSERT INTO t VALUES ('x');\nINSERT INTO t VALUES ('ghijkl');\n";
    let run = import(&mut c, &write("obs_warn_batch.sql", script), opts(TxMode::Every(1000), OnError::Stop)).await;
    done(&run.outcome);
    let at = |line| run.seen.iter().find(|s| s.line == line).expect("observed");
    assert!(!at(3).notices.is_empty(), "an earlier statement's warning is at least counted");
    assert!(at(4).notices.is_empty());
    assert!(at(5).notices.iter().any(|n| n.message.contains("Data truncated")), "the last statement's warning has the server's text: {:?}", at(5).notices);
    db.drop(c).await;
}

#[tokio::test]
async fn mysql_delimiter_unit_failing_in_its_second_statement_fails_at_its_line_and_rolls_back() {
    let Some((db, mut c)) = TestDb::create(my_admin(), "my_unit").await else { return };
    let script = "CREATE TABLE d (a int PRIMARY KEY);\nDELIMITER //\nINSERT INTO d VALUES (1); INSERT INTO d VALUES (1)//\nINSERT INTO d VALUES (4)//\nDELIMITER ;\n";
    let run = import(&mut c, &write("unit-my.sql", script), ImportOptions::default()).await;
    let f = failed(&run.outcome);
    assert_eq!((f.statement_line, f.code.as_deref()), (Some(3), Some("1062")));
    assert_eq!(one(&mut c, "SELECT COUNT(*) FROM d").await, "0", "the unit's first INSERT ran and was rolled back");
    db.drop(c).await;
}

/// Like `import`, but runs `\i file` with a nested importer and `\c` on a new connection, as the REPL does.
async fn import_running_commands(conn: &mut Connection, path: &Path, opts: ImportOptions, spec: &ConnSpec) -> Outcome {
    let backend = conn.backend();
    let scan = prescan(|| input::open(path), backend, ";").expect("prescan");
    let mut imp = Importer::new(input::open(path).expect("open"), Some(scan), backend, ";", "test".into(), opts);
    loop {
        match imp.step(conn).await {
            Step::Running => {}
            Step::Meta { text, .. } => match text.split_once(' ') {
                Some(("\\i", file)) => {
                    done(&import(conn, Path::new(file.trim()), ImportOptions::default()).await.outcome);
                }
                Some(("\\c", _)) => *conn = Connection::connect(spec).await.expect("reconnect"),
                _ => panic!("unexpected client command {text}"),
            },
            Step::Finished(o) => return *o,
        }
    }
}

#[tokio::test]
async fn mysql_from_line_replays_the_session_setup_before_it() {
    let Some((db, mut c)) = TestDb::create(my_admin(), "my_h3").await else { return };
    let script = "/*!40103 SET TIME_ZONE='+00:00' */;
/*!40101 SET SQL_MODE='NO_AUTO_VALUE_ON_ZERO' */;
CREATE TABLE t (id int AUTO_INCREMENT PRIMARY KEY, v int);
INSERT INTO t VALUES (5,5);
INSERT INTO t VALUES (0,0);
";
    q(&mut c, "CREATE TABLE t (id int AUTO_INCREMENT PRIMARY KEY, v int)").await;
    q(&mut c, "INSERT INTO t VALUES (5,5)").await;
    let o = ImportOptions { from_line: Some(5), ..Default::default() };
    let run = import(&mut c, &write("h3-my.sql", script), o).await;
    let (_, facts) = done(&run.outcome);
    assert!(facts.contains("session setup before line 5 replayed: SET TIME_ZONE='+00:00', SET SQL_MODE='NO_AUTO_VALUE_ON_ZERO'"), "{facts}");
    assert_eq!(one(&mut c, "SELECT id FROM t WHERE v = 0").await, "0", "without the dump's SQL_MODE, id 0 becomes the next AUTO_INCREMENT");
    db.drop(c).await;
}

#[tokio::test]
async fn mysql_error_after_a_unit_of_several_statements_is_not_dropped() {
    let Some((db, mut c)) = TestDb::create(my_admin(), "my_unit_after").await else { return };
    let script = "CREATE TABLE d (a int PRIMARY KEY);\nDELIMITER //\nINSERT INTO d VALUES (1); INSERT INTO d VALUES (2); INSERT INTO d VALUES (3)//\nINSERT INTO d VALUES (2)//\nINSERT INTO d VALUES (4)//\nDELIMITER ;\n";
    let run = import(&mut c, &write("unit-after-my.sql", script), ImportOptions::default()).await;
    let f = failed(&run.outcome);
    assert_eq!((f.statement_line, f.code.as_deref()), (Some(4), Some("1062")), "the duplicate is its own statement's error");
    assert_eq!(one(&mut c, "SELECT COUNT(*) FROM d").await, "0");
    db.drop(c).await;
}

#[tokio::test]
async fn pg_from_line_replays_settings_and_connects_but_no_data_before_it() {
    let Some((db, mut c)) = TestDb::create(pg_admin(), "pg_h3").await else { return };
    let script = "\\connect quarry_test_import_pg_h3
SELECT pg_catalog.set_config('search_path', 'h3s', false);
CREATE SCHEMA h3s;
CREATE TABLE h3s.t (a int);
CREATE SEQUENCE h3s.seq;
SELECT pg_catalog.setval('h3s.seq', 42, true);
INSERT INTO t VALUES (1);
";
    q(&mut c, "CREATE SCHEMA h3s; CREATE TABLE h3s.t (a int); CREATE SEQUENCE h3s.seq").await;
    let o = ImportOptions { from_line: Some(7), ..Default::default() };
    let run = import(&mut c, &write("h3-pg.sql", script), o).await;
    done(&run.outcome);
    assert_eq!(run.metas, [("\\connect quarry_test_import_pg_h3".to_string(), 1)], "the database the rest belongs to");
    assert_eq!(one(&mut c, "SELECT count(*) FROM h3s.t").await, "1", "the INSERT found t through the replayed search_path");
    assert_eq!(one(&mut c, "SELECT last_value FROM h3s.seq").await, "1", "setval writes data, so it isn't replayed");
    db.drop(c).await;
}

#[tokio::test]
async fn pg_commit_by_an_included_script_is_counted_not_called_nothing_changed() {
    let Some((db, mut c)) = TestDb::create(pg_admin(), "pg_h4").await else { return };
    let inner = write("h4-inner.sql", "BEGIN;\nINSERT INTO nest VALUES (2);\nCOMMIT;\n");
    let outer = format!("CREATE TABLE nest (a int);\nINSERT INTO nest VALUES (1);\n\\i {}\nINSERT INTO nope VALUES (3);\n", inner.display());
    let o = import_running_commands(&mut c, &write("h4-outer.sql", outer), ImportOptions::default(), &db.spec).await;
    let f = failed(&o);
    assert_eq!(f.statement_line, Some(4));
    assert_eq!(f.state, "2 statements before line 4 committed.");
    assert_eq!(f.hint, Some(Hint::ResumeFrom(4)));
    assert_eq!(one(&mut c, "SELECT string_agg(a::text, ',' ORDER BY a) FROM nest").await, "1,2");
    db.drop(c).await;
}

#[tokio::test]
async fn pg_single_transaction_stops_when_an_included_script_ends_it() {
    let Some((db, mut c)) = TestDb::create(pg_admin(), "pg_h4_single").await else { return };
    let inner = write("h4s-inner.sql", "INSERT INTO nest VALUES (2);\nCOMMIT;\n");
    let outer = format!("CREATE TABLE nest (a int);\nINSERT INTO nest VALUES (1);\n\\i {}\nINSERT INTO nest VALUES (3);\n", inner.display());
    let o = import_running_commands(&mut c, &write("h4s-outer.sql", outer), opts(TxMode::Single, OnError::Stop), &db.spec).await;
    let f = failed(&o);
    assert_eq!(f.statement_line, Some(3));
    assert_eq!(f.state, "\\i at line 3 ended the open transaction, which committed or rolled back 2 statements from line 1.");
    assert_eq!(f.hint, None, "running the file again would repeat what the script committed");
    assert_eq!(one(&mut c, "SELECT count(*) FROM nest WHERE a = 3").await, "0", "nothing runs outside the one transaction");
    db.drop(c).await;
}

#[tokio::test]
async fn pg_connect_drops_the_scripts_open_transaction_and_says_so() {
    let Some((db, mut c)) = TestDb::create(pg_admin(), "pg_l4").await else { return };
    let script = "CREATE TABLE l4 (a int);
BEGIN;
INSERT INTO l4 VALUES (1);
\\c quarry_test_import_pg_l4
INSERT INTO l4 VALUES (2);
INSERT INTO nope VALUES (3);
";
    let o = import_running_commands(&mut c, &write("l4.sql", script), ImportOptions::default(), &db.spec).await;
    let f = failed(&o);
    assert_eq!(
        f.state,
        "2 statements before line 6 committed. \\c at line 4 replaced the connection, rolling back 2 statements from line 2 in its open transaction."
    );
    assert_eq!(f.hint, None, "resuming at line 6 would skip the rolled-back INSERT");
    assert_eq!(one(&mut c, "SELECT string_agg(a::text, ',') FROM l4").await, "2");
    db.drop(c).await;
}

#[tokio::test]
async fn pg_continue_stops_when_a_failure_outside_a_savepoint_aborts_the_transaction() {
    let Some((db, mut c)) = TestDb::create(pg_admin(), "pg_m1").await else { return };
    let script = "CREATE TABLE m1 (a int);\nINSERT INTO m1 VALUES (1);\nRELEASE SAVEPOINT nope;\nINSERT INTO m1 VALUES (2);\n";
    let run = import(&mut c, &write("m1.sql", script), opts(TxMode::Auto, OnError::Continue)).await;
    let f = failed(&run.outcome);
    assert_eq!(f.statement_line, Some(3));
    assert!(f.message.contains("aborted"), "{}", f.message);
    assert_eq!(f.state, "Rolled back — nothing changed.");
    assert_eq!(one(&mut c, "SELECT to_regclass('m1') IS NULL").await, "true");
    db.drop(c).await;
}

#[tokio::test]
async fn pg_continue_skips_a_failed_prepare_inside_its_savepoint() {
    let Some((db, mut c)) = TestDb::create(pg_admin(), "pg_m1_prepare").await else { return };
    let script = "CREATE TABLE m1 (a int);\nINSERT INTO m1 VALUES (1);\nPREPARE p AS INSERT INTO missing_tbl VALUES ($1);\nINSERT INTO m1 VALUES (2);\n";
    let run = import(&mut c, &write("m1-prepare.sql", script), opts(TxMode::Auto, OnError::Continue)).await;
    done(&run.outcome);
    assert_eq!(run.outcome.progress.errors, 1);
    assert_eq!(one(&mut c, "SELECT string_agg(a::text, ',' ORDER BY a) FROM m1").await, "1,2");
    db.drop(c).await;
}

#[tokio::test]
async fn pg_commit_of_an_aborted_transaction_is_a_failure_not_an_import() {
    let Some((db, mut c)) = TestDb::create(pg_admin(), "pg_m1_commit").await else { return };
    let path = write("m1-commit.sql", "CREATE TABLE m1 (a int);\nINSERT INTO m1 VALUES (1);\n\\echo done\n");
    let scan = prescan(|| input::open(&path), Backend::Postgres, ";").unwrap();
    let mut imp = Importer::new(input::open(&path).unwrap(), Some(scan), Backend::Postgres, ";", "test".into(), ImportOptions::default());
    let o = loop {
        match imp.step(&mut c).await {
            Step::Running => {}
            // A command whose own failure aborted the import's transaction.
            Step::Meta { .. } => assert!(c.query("SELECT 1/0").await.is_err()),
            Step::Finished(o) => break *o,
        }
    };
    let f = failed(&o);
    assert_eq!(f.code.as_deref(), Some("25P02"));
    assert_eq!(f.state, "Rolled back — nothing changed.");
    assert_eq!(one(&mut c, "SELECT to_regclass('m1') IS NULL").await, "true");
    db.drop(c).await;
}

#[tokio::test]
async fn mysql_rollback_that_leaves_non_transactional_changes_says_so() {
    let Some((db, mut c)) = TestDb::create(my_admin(), "my_m2").await else { return };
    q(&mut c, "CREATE TABLE mi (a int) ENGINE=MyISAM").await;
    let script = "INSERT INTO mi VALUES (1);\nINSERT INTO mi VALUES (2);\nINSERT INTO nope VALUES (3);\n";
    let run = import(&mut c, &write("m2.sql", script), ImportOptions::default()).await;
    let f = failed(&run.outcome);
    assert_eq!(f.state, "Rolled back, but changes to non-transactional tables remain.");
    assert_eq!(f.hint, None, "running the file again would insert the MyISAM rows twice");
    assert_eq!(one(&mut c, "SELECT COUNT(*) FROM mi").await, "2");
    db.drop(c).await;
}

#[tokio::test]
async fn mysql_continue_stops_when_the_server_rolls_back_the_transaction() {
    let Some((db, mut c)) = TestDb::create(my_admin(), "my_l5").await else { return };
    q(&mut c, "CREATE TABLE l5 (a int) ENGINE=InnoDB").await;
    q(&mut c, "CREATE PROCEDURE boom() BEGIN ROLLBACK; SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = 'boom'; END").await;
    let script = "INSERT INTO l5 VALUES (1);\nCALL boom();\nINSERT INTO l5 VALUES (2);\n";
    let run = import(&mut c, &write("l5.sql", script), opts(TxMode::Auto, OnError::Continue)).await;
    let f = failed(&run.outcome);
    assert_eq!(f.statement_line, Some(2));
    assert!(f.message.contains("rolled back the transaction"), "{}", f.message);
    assert_eq!(f.state, "Rolled back — nothing changed.");
    assert_eq!(one(&mut c, "SELECT COUNT(*) FROM l5").await, "0", "the INSERT before the CALL went with the transaction");
    db.drop(c).await;
}

#[test]
fn prepare_transaction_and_commit_prepared_keep_a_script_out_of_the_import_transaction() {
    let path = write("l2-prepare.sql", "INSERT INTO t VALUES (1);\nPREPARE TRANSACTION 'x';\nCOMMIT PREPARED 'x';\n");
    let scan = prescan(|| input::open(&path), Backend::Postgres, ";").unwrap();
    assert_eq!(scan.transaction_control, Some(Found { line: 2, what: "PREPARE".into() }));
    assert_eq!(scan.non_transactional, Some(Found { line: 3, what: "COMMIT PREPARED".into() }));
}

#[tokio::test]
async fn pg_commit_and_chain_leaves_a_transaction_open_and_counts_only_what_it_committed() {
    let Some((db, mut c)) = TestDb::create(pg_admin(), "pg_l2").await else { return };
    let script = "CREATE TABLE ch (a int);\nBEGIN;\nINSERT INTO ch VALUES (1);\nCOMMIT AND CHAIN;\nINSERT INTO ch VALUES (2);\n";
    let run = import(&mut c, &write("l2-open.sql", script), ImportOptions::default()).await;
    let (_, facts) = done(&run.outcome);
    assert!(facts.contains("the script left a transaction open"), "{facts}");
    q(&mut c, "ROLLBACK").await;
    q(&mut c, "DROP TABLE ch").await;
    let failing = format!("{script}INSERT INTO nope VALUES (3);\n");
    let run = import(&mut c, &write("l2-fail.sql", failing), ImportOptions::default()).await;
    let f = failed(&run.outcome);
    assert_eq!(f.state, "Rolled back to line 5; 4 statements before it committed.");
    assert_eq!(f.hint, Some(Hint::ResumeFrom(5)));
    db.drop(c).await;
}
