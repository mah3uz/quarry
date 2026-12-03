//! `dump::dump` on Postgres: the script must reload with the real `psql` (run in the `postgres18`
//! docker container) into an identical database. Skipped when the server or docker is unreachable.

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use quarry::conn::ConnSpec;
use quarry::db::*;
use quarry::dump::{DumpOptions, DumpSummary, dump};

const CONTAINER: &str = "postgres18";

const TABLES: [&str; 4] = ["app.big", r#"app."Odd ""Name""""#, "public.orders", "public.people"];
const VIEWS: [&str; 3] = ["app.order_totals", "public.vip_names", "public.vip_orders"];

fn spec(db: &str) -> ConnSpec {
    let url = std::env::var("QUARRY_TEST_PG").unwrap_or_else(|_| "postgres://postgres@127.0.0.1:5432/postgres".to_string());
    let mut spec = ConnSpec::parse(&url).expect("valid test URL");
    spec.connect_timeout = Some(Duration::from_secs(3));
    spec.database = Some(db.to_string());
    spec
}

async fn admin_or_skip() -> Option<Connection> {
    let spec = spec("postgres");
    match Connection::connect(&spec).await {
        Ok(c) => Some(c),
        Err(e) => {
            eprintln!("SKIP: Postgres not reachable at {} ({e})", spec.display_url());
            None
        }
    }
}

async fn connect(db: &str) -> Connection {
    Connection::connect(&spec(db)).await.expect("connect")
}

async fn q(conn: &mut Connection, sql: &str) -> ResultSet {
    conn.query(sql).await.unwrap_or_else(|e| panic!("{sql}\n  failed: {e:?}"))
}

async fn one(conn: &mut Connection, sql: &str) -> String {
    q(conn, sql).await.rows[0][0].display().into_owned()
}

async fn recreate(admin: &mut Connection, db: &str) {
    q(admin, &format!("DROP DATABASE IF EXISTS {db} WITH (FORCE)")).await;
    q(admin, &format!("CREATE DATABASE {db}")).await;
}

/// Every object kind the dump writes, ordered so that only a dependency sort gets it right (a FK to
/// a table that sorts later, a view on a view that sorts first), with values that break under wrong
/// escaping, rounding or session settings.
const SOURCE: &[&str] = &[
    "CREATE EXTENSION citext",
    "CREATE SCHEMA app",
    "CREATE TYPE app.mood AS ENUM ('sad', 'ok', 'happy')",
    "CREATE DOMAIN app.posint AS integer CHECK (VALUE > 0)",
    "CREATE SEQUENCE app.tickets START 100 INCREMENT 5",
    "SELECT nextval('app.tickets'), nextval('app.tickets'), nextval('app.tickets')",
    "CREATE FUNCTION public.mark() RETURNS trigger LANGUAGE plpgsql
     AS $$ BEGIN NEW.note := coalesce(NEW.note, '') || ' [t]'; RETURN NEW; END; $$",
    r#"CREATE TABLE public.people (
        id integer GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
        name text NOT NULL,
        email citext UNIQUE,
        mood app.mood,
        age app.posint,
        manager_id integer REFERENCES public.people (id),
        note text,
        photo bytea,
        born date,
        created timestamptz DEFAULT now(),
        span interval,
        balance numeric(30,10) CHECK (balance > -1000),
        score float8,
        tags text[],
        meta jsonb,
        "group" text,
        name_len integer GENERATED ALWAYS AS (length(name)) STORED
    )"#,
    "COMMENT ON TABLE public.people IS 'who''s who'",
    "COMMENT ON COLUMN public.people.note IS 'free text'",
    "CREATE TRIGGER people_mark BEFORE INSERT ON public.people FOR EACH ROW EXECUTE FUNCTION public.mark()",
    "CREATE TRIGGER people_off BEFORE UPDATE ON public.people FOR EACH ROW EXECUTE FUNCTION public.mark()",
    "ALTER TABLE public.people DISABLE TRIGGER people_off",
    r#"INSERT INTO public.people (name, email, mood, age, manager_id, note, photo, born, span, balance, score, tags, meta, "group")
       VALUES
       ('Ana', 'Ana@X.org', 'happy', 30, NULL, E'tab\there\nnewline\r back\\slash \\. not end ''q''',
        (SELECT decode(string_agg(lpad(to_hex(g), 2, '0'), ''), 'hex') FROM generate_series(0, 255) g),
        '2026-03-04', '1 year 2 mons 3 days 04:05:06.789', 12345678901234567890.0123456789, 0.1::float8 + 0.2::float8,
        ARRAY['a', 'b c', 'd"e', NULL], '{"k": "v; x", "u": "é\n\\"}', E'end\n\\.\nmore'),
       ('Bo', NULL, 'sad', NULL, 1, E'\\.', '\x', '1999-12-31', '-1 day', 'NaN', '-Infinity', '{}', '[1, 2.50, null]', NULL),
       ('Cy', 'cy@x.org', NULL, 7, 2, NULL, NULL, NULL, NULL, -999.5, 1e-300, ARRAY[['x', 'y'], ['z', 'w']], 'null', 'select'),
       ('Di', NULL, 'ok', 1, 1, '', NULL, NULL, NULL, 0, 0, NULL, NULL, NULL),
       ('Ed', NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL)"#,
    "DELETE FROM public.people WHERE name = 'Ed'",
    "CREATE TABLE public.orders (
        id serial PRIMARY KEY,
        person_id integer REFERENCES public.people (id),
        total numeric(10,2),
        placed timestamptz
    )",
    "INSERT INTO public.orders (person_id, total, placed) VALUES
       (1, 9.99, '2026-01-02 03:04:05.123456+05:30'), (2, 120.50, NULL), (3, 250.00, '2020-02-29 00:00:00+00'),
       (NULL, NULL, NULL)",
    "CREATE INDEX orders_person ON public.orders (person_id)",
    "CREATE RULE orders_keep AS ON DELETE TO public.orders WHERE old.total IS NULL DO INSTEAD NOTHING",
    "CREATE VIEW public.vip_orders AS SELECT id, person_id, total FROM public.orders WHERE total > 100",
    "CREATE VIEW public.vip_names AS
       SELECT o.id, p.name, o.total FROM public.vip_orders o JOIN public.people p ON p.id = o.person_id",
    "CREATE MATERIALIZED VIEW app.order_totals AS
       SELECT person_id, sum(total) AS total, count(*) AS n FROM public.orders GROUP BY person_id",
    "CREATE UNIQUE INDEX order_totals_person ON app.order_totals (person_id)",
    "CREATE TABLE app.big (id bigint PRIMARY KEY, label text, amount numeric(12,3), ticket integer DEFAULT nextval('app.tickets'))",
    "INSERT INTO app.big (id, label, amount, ticket)
       SELECT n, 'row ' || n || E' \\\\ ''q''', n * 1.001, n FROM generate_series(1, 3456) n",
    "ALTER TABLE app.big ENABLE ROW LEVEL SECURITY",
    "CREATE POLICY big_positive ON app.big FOR SELECT USING (amount >= 0)",
    r#"CREATE TABLE app."Odd ""Name""" ("Key" text PRIMARY KEY, "select" integer)"#,
    r#"INSERT INTO app."Odd ""Name""" VALUES ('a', 1), ('B', NULL)"#,
];
const SOURCE_ROWS: u64 = 4 + 4 + 3456 + 2;

async fn create_source(admin: &mut Connection, db: &str) {
    recreate(admin, db).await;
    let mut c = connect(db).await;
    for s in SOURCE {
        q(&mut c, s).await;
    }
}

/// A dump spec whose session settings would corrupt the output if the dump didn't reset them.
fn hostile_spec(db: &str) -> ConnSpec {
    let mut spec = spec(db);
    spec.init_commands = vec![
        "SET DateStyle = 'SQL, DMY'".into(),
        "SET IntervalStyle = 'sql_standard'".into(),
        "SET extra_float_digits = -3".into(),
        "SET search_path = app, public".into(),
        "SET bytea_output = 'escape'".into(),
        "SET TimeZone = 'Asia/Kathmandu'".into(),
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

/// Loads the script with the real `psql`, stopping at the first error; false when docker isn't available.
fn load_with_psql(path: &PathBuf, db: &str) -> bool {
    let file = std::fs::File::open(path).unwrap();
    let out = match Command::new("docker")
        .args(["exec", "-i", CONTAINER, "psql", "-X", "-q", "-U", "postgres", "-d", db, "-v", "ON_ERROR_STOP=1"])
        .stdin(Stdio::from(file))
        .output()
    {
        Ok(o) => o,
        Err(e) => {
            eprintln!("SKIP: docker not available ({e})");
            return false;
        }
    };
    assert!(out.status.success(), "psql failed to load the dump:\n{}", String::from_utf8_lossy(&out.stderr));
    true
}

async fn fingerprint(conn: &mut Connection, rel: &str) -> String {
    one(conn, &format!("SELECT count(*) || ' ' || md5(coalesce(string_agg(t::text, ',' ORDER BY t::text), '')) FROM {rel} t"))
        .await
}

async fn assert_same(src: &mut Connection, dst: &mut Connection, rels: &[&str]) {
    for rel in rels {
        assert_eq!(fingerprint(src, rel).await, fingerprint(dst, rel).await, "rows of {rel} differ after reload");
    }
}

async fn tables_in(conn: &mut Connection) -> Vec<String> {
    q(
        conn,
        "SELECT n.nspname || '.' || c.relname FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE c.relkind IN ('r', 'v', 'm') AND n.nspname IN ('public', 'app') ORDER BY 1",
    )
    .await
    .rows
    .iter()
    .map(|r| r[0].display().into_owned())
    .collect()
}

#[tokio::test]
async fn pg_dump_reloads_into_an_identical_database_with_psql() {
    let Some(mut admin) = admin_or_skip().await else { return };
    let (src, dst) = ("quarry_test_pgdump_src", "quarry_test_pgdump_dst");
    create_source(&mut admin, src).await;
    recreate(&mut admin, dst).await;

    let (path, script, summary, calls) = dump_to_file(src, &DumpOptions::default(), "quarry_test_pgdump").await;
    assert!(script.starts_with(&format!("-- quarry dump of {src} (PostgreSQL ")), "{}", &script[..80]);
    assert!(!script.contains("\\restrict"));
    assert_eq!(
        summary,
        DumpSummary { tables: 4, views: 3, other_objects: 7 + 13, rows: SOURCE_ROWS },
        "schema, extension, 2 types, function, 2 sequences; 5 keys, 2 FKs, 2 indexes, a rule, 2 triggers, a policy"
    );
    assert!(calls.iter().any(|(o, _)| o == "app.big"), "progress names each object: {calls:?}");
    assert_eq!(calls.iter().map(|(_, n)| *n).max(), Some(SOURCE_ROWS), "progress counts rows: {calls:?}");
    let pos = |s: &str| script.find(s).unwrap_or_else(|| panic!("{s} missing from the dump"));
    assert!(pos("CREATE VIEW public.vip_orders") < pos("CREATE VIEW public.vip_names"), "a view follows the view it reads");
    assert!(pos("COPY public.people ") < pos("ADD CONSTRAINT orders_person_id_fkey"), "keys come after the data");
    assert!(pos("COPY public.people ") < pos("CREATE TRIGGER people_mark"), "triggers come after the data");

    if !load_with_psql(&path, dst) {
        return;
    }
    let (mut s, mut d) = (connect(src).await, connect(dst).await);
    assert_eq!(tables_in(&mut d).await, tables_in(&mut s).await);
    assert_same(&mut s, &mut d, &TABLES).await;
    assert_same(&mut s, &mut d, &VIEWS).await;

    assert_eq!(one(&mut s, "SELECT last_value FROM public.orders_id_seq").await, "4");
    assert_eq!(one(&mut d, "SELECT nextval('public.orders_id_seq')").await, "5", "a serial continues after the last id");
    assert_eq!(one(&mut d, "SELECT nextval('app.tickets')").await, "115", "a sequence keeps its position and step");
    let r = q(&mut d, "INSERT INTO public.people (name) VALUES ('new') RETURNING id, note").await;
    assert_eq!(r.rows[0][0].display(), "6", "the identity continues past the deleted row");
    assert_eq!(r.rows[0][1].display(), " [t]", "the trigger fires on new rows");
    assert_eq!(one(&mut d, "SELECT tgenabled FROM pg_trigger WHERE tgname = 'people_off'").await, "D");
    assert!(d.query("INSERT INTO public.people (name, age) VALUES ('x', 0)").await.is_err(), "the domain check holds");
    assert!(d.query("INSERT INTO public.orders (person_id) VALUES (999)").await.is_err(), "the foreign key holds");
    assert!(d.query("INSERT INTO public.people (name, balance) VALUES ('x', -1000)").await.is_err(), "the check holds");
    assert_eq!(one(&mut d, "SELECT obj_description('public.people'::regclass, 'pg_class')").await, "who's who");
    assert_eq!(one(&mut d, "SELECT col_description('public.people'::regclass, 7)").await, "free text");
    assert_eq!(one(&mut d, "SELECT count(*) FROM pg_rules WHERE rulename = 'orders_keep'").await, "1");
    assert_eq!(one(&mut d, "SELECT count(*) FROM pg_policies WHERE policyname = 'big_positive'").await, "1");
    assert_eq!(one(&mut d, "SELECT relrowsecurity FROM pg_class WHERE oid = 'app.big'::regclass").await, "true");
    assert_eq!(one(&mut d, "SELECT count(*) FROM pg_indexes WHERE indexname = 'orders_person'").await, "1");

    drop((s, d));
    let _ = std::fs::remove_file(&path);
    q(&mut admin, &format!("DROP DATABASE {src} WITH (FORCE)")).await;
    q(&mut admin, &format!("DROP DATABASE {dst} WITH (FORCE)")).await;
}

#[tokio::test]
async fn pg_dump_honours_the_table_filter_and_schema_or_data_only() {
    let Some(mut admin) = admin_or_skip().await else { return };
    let (src, dst) = ("quarry_test_pgdump_opts_src", "quarry_test_pgdump_opts_dst");
    create_source(&mut admin, src).await;
    recreate(&mut admin, dst).await;
    let mut s = connect(src).await;

    let opts = DumpOptions { tables: vec!["people".into(), "app.big".into()], ..DumpOptions::default() };
    let (path, script, summary, _) = dump_to_file(src, &opts, "quarry_test_pgdump_filter").await;
    assert_eq!((summary.tables, summary.views, summary.rows), (2, 0, 4 + 3456));
    assert!(!script.contains("public.orders") && !script.contains("vip_"), "only the named tables");
    for needed in ["citext", "CREATE TYPE app.mood", "CREATE DOMAIN app.posint", "public.mark()", "CREATE SEQUENCE app.tickets"] {
        assert!(script.contains(needed), "{needed}: what the tables need comes along");
    }
    let missing = DumpOptions { tables: vec!["nope".into()], ..DumpOptions::default() };
    let err = dump(&hostile_spec(src), &mut Vec::new(), &missing, &mut |_: &str, _: u64| {}).await.expect_err("unknown");
    assert!(err.message.contains("nope"), "{}", err.message);
    if load_with_psql(&path, dst) {
        let mut d = connect(dst).await;
        assert_eq!(tables_in(&mut d).await, ["app.big", "public.people"]);
        assert_same(&mut s, &mut d, &["app.big", "public.people"]).await;
        let r = q(&mut d, "INSERT INTO public.people (name) VALUES ('new') RETURNING note").await;
        assert_eq!(r.rows[0][0].display(), " [t]", "the trigger and its function came along");
    }
    let _ = std::fs::remove_file(&path);

    recreate(&mut admin, dst).await;
    let schema = DumpOptions { schema_only: true, ..DumpOptions::default() };
    let (path, script, summary, _) = dump_to_file(src, &schema, "quarry_test_pgdump_schema").await;
    assert!(script.contains("CREATE TABLE app.big") && !script.contains("FROM stdin;"), "schema only");
    assert!(!script.contains("setval") && !script.contains("REFRESH"), "no data in a schema-only dump");
    assert_eq!(summary.rows, 0);
    let loaded = load_with_psql(&path, dst);
    let _ = std::fs::remove_file(&path);

    let data = DumpOptions { data_only: true, ..DumpOptions::default() };
    let (path, script, summary, _) = dump_to_file(src, &data, "quarry_test_pgdump_data").await;
    assert!(!script.contains("CREATE ") && !script.contains("ALTER TABLE"), "data only");
    assert_eq!((summary.rows, summary.views, summary.other_objects), (SOURCE_ROWS, 0, 0));
    if loaded {
        let mut d = connect(dst).await;
        // Like pg_dump without --disable-triggers, a data-only load fires the target's triggers.
        q(&mut d, "ALTER TABLE public.people DISABLE TRIGGER people_mark").await;
        assert!(load_with_psql(&path, dst), "data loads in foreign-key order into the restored schema");
        assert_same(&mut s, &mut d, &TABLES).await;
        assert_same(&mut s, &mut d, &VIEWS).await;
        assert_eq!(one(&mut d, "SELECT nextval('public.orders_id_seq')").await, "5");
    }
    let _ = std::fs::remove_file(&path);

    drop(s);
    q(&mut admin, &format!("DROP DATABASE {src} WITH (FORCE)")).await;
    q(&mut admin, &format!("DROP DATABASE {dst} WITH (FORCE)")).await;
}
