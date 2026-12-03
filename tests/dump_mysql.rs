//! `dump::dump` on MySQL: the script must reload with the real `mysql` client (run in the `mysql8`
//! docker container) into an identical database. Skipped when the server or docker is unreachable.

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use quarry::conn::ConnSpec;
use quarry::db::*;
use quarry::dump::{DumpOptions, DumpSummary, dump};

const CONTAINER: &str = "mysql8";

fn admin_spec() -> ConnSpec {
    let url = std::env::var("QUARRY_TEST_MYSQL").unwrap_or_else(|_| "mysql://root@127.0.0.1:3306".to_string());
    let mut spec = ConnSpec::parse(&url).expect("valid test URL");
    spec.connect_timeout = Some(Duration::from_secs(3));
    spec
}

async fn admin_or_skip() -> Option<Connection> {
    let spec = admin_spec();
    match Connection::connect(&spec).await {
        Ok(c) => Some(c),
        Err(e) => {
            eprintln!("SKIP: MySQL not reachable at {} ({e})", spec.display_url());
            None
        }
    }
}

async fn q(conn: &mut Connection, sql: &str) -> ResultSet {
    conn.query(sql).await.unwrap_or_else(|e| panic!("{sql}\n  failed: {e:?}"))
}

async fn recreate(conn: &mut Connection, db: &str) {
    q(conn, &format!("DROP DATABASE IF EXISTS {db}")).await;
    q(conn, &format!("CREATE DATABASE {db}")).await;
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02X}")).collect()
}

fn text(s: &str) -> String {
    format!("CONVERT(UNHEX('{}') USING utf8mb4)", hex(s.as_bytes()))
}

/// Tables, a view over a function, a trigger, a procedure and an event, with values that break
/// under wrong escaping, rounding, time zones or charsets.
async fn create_source(conn: &mut Connection, db: &str) {
    recreate(conn, db).await;
    let all_bytes: Vec<u8> = (0..=255).collect();
    let tricky = "tab\there\nnewline\r back\\slash 'q' \"dq\" \u{1a} ctrl-z \0 nul; semi */ -- x";
    let unicode = "héllo – 日本 😀";
    let stmts = [
        format!("USE {db}"),
        "SET SESSION cte_max_recursion_depth = 10000".into(),
        "SET SESSION time_zone = '+05:30'".into(),
        "SET SESSION sql_mode = CONCAT(@@sql_mode, ',NO_AUTO_VALUE_ON_ZERO')".into(),
        "CREATE TABLE customers (
            id INT NOT NULL AUTO_INCREMENT PRIMARY KEY,
            name VARCHAR(200) NOT NULL,
            note TEXT,
            avatar VARBINARY(300),
            data LONGBLOB,
            created DATETIME(6),
            seen TIMESTAMP(6) NULL,
            price DECIMAL(30,10),
            flags BIT(10),
            meta JSON,
            f FLOAT,
            d DOUBLE,
            u BIGINT UNSIGNED,
            e ENUM('a','b'),
            name_len INT GENERATED ALWAYS AS (CHAR_LENGTH(name)) STORED
        )"
        .into(),
        format!(
            "INSERT INTO customers (id, name, note, avatar, data, created, seen, price, flags, meta, f, d, u, e) VALUES
             (0, 'zero', 'auto-increment zero', NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL),
             (1, 'Ana', 'likes; semicolons', 0x00FF, 0x{all}, '2026-01-02 03:04:05.123456', '2026-06-30 23:59:59.654321',
              12345678901234567890.0123456789, b'1010101010', {json}, 3.14159, 1.0000000000000002,
              18446744073709551615, 'b'),
             (2, {tricky}, {tricky}, '', '', '1000-01-01 00:00:00', '1970-01-01 05:30:01', -0.0000000001, b'0',
              '[1, 2.50, null]', -1.5e-30, 1e300, 0, 'a'),
             (3, {unicode}, {unicode}, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL)",
            all = hex(&all_bytes),
            json = text(r#"{"k": "v; x", "u": "é\n\\", "q": "'"}"#),
            tricky = text(tricky),
            unicode = text(unicode),
        ),
        "CREATE TABLE orders (
            id BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY,
            customer_id INT,
            total DECIMAL(10,2),
            FOREIGN KEY (customer_id) REFERENCES customers (id)
        )"
        .into(),
        "INSERT INTO orders (customer_id, total) VALUES (1, 9.99), (2, 0.00), (3, 120.50), (NULL, NULL)".into(),
        "CREATE TABLE big (id INT PRIMARY KEY, label VARCHAR(40), amount DECIMAL(12,3))".into(),
        "INSERT INTO big WITH RECURSIVE s(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM s WHERE n < 2345)
         SELECT n, CONCAT('row ', n, ' \\\\ ''q'''), n * 1.001 FROM s"
            .into(),
        "CREATE FUNCTION twice(x DECIMAL(10,2)) RETURNS DECIMAL(12,2) DETERMINISTIC RETURN x * 2".into(),
        "CREATE VIEW big_orders AS SELECT id, customer_id, twice(total) AS doubled FROM orders WHERE total > 100".into(),
        "CREATE TRIGGER customers_mark BEFORE INSERT ON customers FOR EACH ROW
         SET NEW.note = CONCAT(IFNULL(NEW.note, ''), ' [t]')"
            .into(),
        "CREATE PROCEDURE add_order(IN c INT, IN t DECIMAL(10,2))
         BEGIN INSERT INTO orders (customer_id, total) VALUES (c, t); SELECT LAST_INSERT_ID(); END"
            .into(),
        "CREATE EVENT nightly ON SCHEDULE EVERY 1 DAY STARTS '2030-01-01 00:00:00' DISABLE DO DELETE FROM big WHERE 1 = 0"
            .into(),
    ];
    for s in &stmts {
        q(conn, s).await;
    }
}

/// A dump spec whose session settings would corrupt the output if the dump didn't reset them.
fn hostile_spec(db: &str) -> ConnSpec {
    let mut spec = admin_spec();
    spec.database = Some(db.to_string());
    spec.init_commands = vec![
        "SET time_zone = '-07:00'".into(),
        "SET NAMES latin1".into(),
        "SET sql_mode = 'NO_BACKSLASH_ESCAPES,ANSI_QUOTES'".into(),
    ];
    spec
}

async fn dump_to_file(src: &str, opts: &DumpOptions, file: &str) -> (PathBuf, String, DumpSummary, Vec<(String, u64)>) {
    let path = std::env::temp_dir().join(format!("{file}-{}.sql", std::process::id()));
    let mut out = std::io::BufWriter::new(std::fs::File::create(&path).unwrap());
    let mut calls = Vec::new();
    let mut progress = |obj: &str, rows: u64| calls.push((obj.to_string(), rows));
    let summary = dump(&hostile_spec(src), &mut out, opts, &mut progress).await.expect("dump");
    drop(out);
    let script = String::from_utf8(std::fs::read(&path).unwrap()).expect("the dump is UTF-8");
    (path, script, summary, calls)
}

/// Loads the script with the real `mysql` client; false when docker isn't available.
fn load_with_mysql_client(path: &PathBuf, db: &str) -> bool {
    let file = std::fs::File::open(path).unwrap();
    let out = match Command::new("docker")
        .args(["exec", "-i", CONTAINER, "mysql", "-uroot", db])
        .stdin(Stdio::from(file))
        .output()
    {
        Ok(o) => o,
        Err(e) => {
            eprintln!("SKIP: docker not available ({e})");
            return false;
        }
    };
    assert!(out.status.success(), "mysql client failed to load the dump:\n{}", String::from_utf8_lossy(&out.stderr));
    true
}

async fn rows(conn: &mut Connection, sql: &str) -> Vec<Row> {
    q(conn, sql).await.rows
}

async fn assert_same_table(conn: &mut Connection, src: &str, dst: &str, table: &str) {
    let a = rows(conn, &format!("SELECT * FROM {src}.{table} ORDER BY 1")).await;
    let b = rows(conn, &format!("SELECT * FROM {dst}.{table} ORDER BY 1")).await;
    assert_eq!(a, b, "rows of {table} differ after reload");
    let sum = rows(conn, &format!("CHECKSUM TABLE {src}.{table}, {dst}.{table}")).await;
    assert_eq!(sum[0][1], sum[1][1], "CHECKSUM TABLE of {table} differs after reload");
}

async fn table_names(conn: &mut Connection, db: &str) -> Vec<String> {
    rows(
        conn,
        &format!("SELECT TABLE_NAME FROM information_schema.TABLES WHERE TABLE_SCHEMA = '{db}' ORDER BY TABLE_NAME"),
    )
    .await
    .into_iter()
    .map(|r| r[0].display().into_owned())
    .collect()
}

#[tokio::test]
async fn mysql_dump_reloads_into_an_identical_database_with_the_mysql_client() {
    let Some(mut c) = admin_or_skip().await else { return };
    let (src, dst) = ("quarry_test_dump_src", "quarry_test_dump_dst");
    create_source(&mut c, src).await;
    recreate(&mut c, dst).await;

    let (path, script, summary, calls) = dump_to_file(src, &DumpOptions::default(), "quarry_test_dump").await;
    assert!(script.starts_with(&format!("-- quarry dump of {src} (MySQL ")), "{}", &script[..80]);
    assert_eq!(
        summary,
        DumpSummary { tables: 3, views: 1, other_objects: 4, rows: 4 + 4 + 2345 },
        "tables, the view, trigger + function + procedure + event, every row"
    );
    // 2,345 rows at the default 500 per statement.
    assert_eq!(script.matches("INSERT INTO `big` VALUES ").count(), 5);
    assert!(calls.iter().any(|(o, _)| o == "big"), "progress names each object: {calls:?}");
    assert_eq!(calls.iter().map(|(_, n)| *n).max(), Some(2345 + 4 + 4), "progress counts rows: {calls:?}");

    if !load_with_mysql_client(&path, dst) {
        return;
    }
    for t in ["customers", "orders", "big"] {
        assert_same_table(&mut c, src, dst, t).await;
    }
    // Blob bytes, exact decimals and microseconds, checked directly as well as by checksum.
    let r = rows(&mut c, &format!("SELECT HEX(data), price, created, HEX(flags), u FROM {dst}.customers WHERE id = 1")).await;
    assert_eq!(r[0][0].display(), hex(&(0..=255).collect::<Vec<u8>>()));
    assert_eq!(r[0][1].display(), "12345678901234567890.0123456789");
    assert_eq!(r[0][2].display(), "2026-01-02 03:04:05.123456");
    assert_eq!(r[0][3].display(), "2AA");
    assert_eq!(r[0][4].display(), "18446744073709551615");

    assert_eq!(table_names(&mut c, dst).await, ["big", "big_orders", "customers", "orders"]);
    let view = rows(&mut c, &format!("SELECT id, doubled FROM {dst}.big_orders")).await;
    assert_eq!(view.len(), 1);
    assert_eq!(view[0][1].display(), "241.00", "the view calls the dumped function");

    q(&mut c, &format!("CALL {dst}.add_order(1, 5.25)")).await;
    let n = rows(&mut c, &format!("SELECT COUNT(*) FROM {dst}.orders WHERE total = 5.25")).await;
    assert_eq!(n[0][0].display(), "1", "the procedure inserts");

    q(&mut c, &format!("INSERT INTO {dst}.customers (name, note) VALUES ('new', 'x')")).await;
    let note = rows(&mut c, &format!("SELECT note FROM {dst}.customers WHERE name = 'new'")).await;
    assert_eq!(note[0][0].display(), "x [t]", "the trigger fires on new rows (and not on the reloaded ones)");

    let ev = rows(&mut c, &format!("SELECT COUNT(*) FROM information_schema.EVENTS WHERE EVENT_SCHEMA = '{dst}'")).await;
    assert_eq!(ev[0][0].display(), "1", "the event is restored");

    let _ = std::fs::remove_file(&path);
    q(&mut c, &format!("DROP DATABASE {src}")).await;
    q(&mut c, &format!("DROP DATABASE {dst}")).await;
}

#[tokio::test]
async fn mysql_dump_honours_the_table_filter_and_schema_or_data_only() {
    let Some(mut c) = admin_or_skip().await else { return };
    let (src, dst) = ("quarry_test_dump_filter_src", "quarry_test_dump_filter_dst");
    create_source(&mut c, src).await;
    recreate(&mut c, dst).await;

    let opts = DumpOptions { tables: vec!["orders".into(), format!("{src}.customers")], ..DumpOptions::default() };
    let (path, script, summary, _) = dump_to_file(src, &opts, "quarry_test_dump_filter").await;
    assert_eq!(summary, DumpSummary { tables: 2, views: 0, other_objects: 1, rows: 8 }, "two tables and the trigger");
    assert!(!script.contains("`big`") && !script.contains("PROCEDURE") && !script.contains("EVENT"), "{script}");

    let missing = DumpOptions { tables: vec!["nope".into()], ..DumpOptions::default() };
    let mut sink = Vec::new();
    let err = dump(&hostile_spec(src), &mut sink, &missing, &mut |_: &str, _: u64| {}).await.expect_err("unknown table");
    assert!(err.message.contains("nope"), "{}", err.message);

    if load_with_mysql_client(&path, dst) {
        assert_eq!(table_names(&mut c, dst).await, ["customers", "orders"]);
        assert_same_table(&mut c, src, dst, "customers").await;
        assert_same_table(&mut c, src, dst, "orders").await;
    }
    let _ = std::fs::remove_file(&path);

    let schema = DumpOptions { schema_only: true, ..DumpOptions::default() };
    let (path, script, summary, _) = dump_to_file(src, &schema, "quarry_test_dump_schema").await;
    assert!(script.contains("CREATE TABLE `big`") && !script.contains("INSERT INTO `"), "schema only");
    assert_eq!(summary.rows, 0);
    let _ = std::fs::remove_file(&path);

    let data = DumpOptions { data_only: true, ..DumpOptions::default() };
    let (path, script, summary, _) = dump_to_file(src, &data, "quarry_test_dump_data").await;
    assert!(!script.contains("CREATE ") && !script.contains("DROP "), "data only");
    assert_eq!((summary.rows, summary.views, summary.other_objects), (2353, 0, 0));
    let _ = std::fs::remove_file(&path);

    q(&mut c, &format!("DROP DATABASE {src}")).await;
    q(&mut c, &format!("DROP DATABASE {dst}")).await;
}

#[tokio::test]
async fn mysql_dump_reloads_float_and_double_bit_for_bit() {
    let Some(mut c) = admin_or_skip().await else { return };
    let (src, dst) = ("quarry_test_dump_float_src", "quarry_test_dump_float_dst");
    recreate(&mut c, src).await;
    recreate(&mut c, dst).await;
    q(&mut c, &format!("USE {src}")).await;
    q(&mut c, "CREATE TABLE t (id INT PRIMARY KEY, f FLOAT, fu FLOAT UNSIGNED, fp FLOAT(10,2), d DOUBLE, n DECIMAL(40,20))").await;
    q(
        &mut c,
        "INSERT INTO t VALUES
         (1, 123456789, 16777217, 12345678.9, 1.7976931348623157e308, 12345678901234567890.12345678901234567891),
         (2, 0.1, 0.1, -1234.56, -2.2250738585072014e-308, -0.00000000000000000001),
         (3, 3.40282346e38, 3.40282346e38, 0, 0.1, 0),
         (4, -1.17549435e-38, 1.17549435e-38, 1.5, 1.0000000000000002, 1),
         (5, 1e-45, 1e-45, NULL, 1e-300, NULL),
         (6, -3.40282346e38, 1.2345678, 99999999.99, 123456789.12345678, 0.5)",
    )
    .await;

    let (path, _, _, _) = dump_to_file(src, &DumpOptions::default(), "quarry_test_dump_float").await;
    if load_with_mysql_client(&path, dst) {
        let cols = "id, f + 0e0, d + 0e0, n, fu + 0e0, fp + 0e0";
        let a = rows(&mut c, &format!("SELECT {cols} FROM {src}.t ORDER BY id")).await;
        let b = rows(&mut c, &format!("SELECT {cols} FROM {dst}.t ORDER BY id")).await;
        assert_eq!(a, b, "FLOAT and DOUBLE values change on reload");
        let first = rows(&mut c, &format!("SELECT f + 0e0, fu + 0e0 FROM {dst}.t WHERE id = 1")).await;
        assert_eq!(first[0][0].display(), "123456792.0");
        assert_eq!(first[0][1].display(), "16777216.0");
        assert_same_table(&mut c, src, dst, "t").await;
    }
    let _ = std::fs::remove_file(&path);
    q(&mut c, &format!("DROP DATABASE {src}")).await;
    q(&mut c, &format!("DROP DATABASE {dst}")).await;
}
