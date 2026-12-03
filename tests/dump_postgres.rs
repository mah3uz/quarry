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

/// Partitioned tables (range with a sub-partitioned child and a default, list with a partition whose
/// columns are in a different order), table inheritance, range types and aggregates.
const PARTITIONED: &[&str] = &[
    "CREATE SCHEMA app",
    "CREATE TYPE public.floatrange AS RANGE (subtype = float8, subtype_diff = float8mi)",
    r#"CREATE TYPE public.textrange_c AS RANGE (subtype = text, collation = "C")"#,
    "CREATE FUNCTION public.add_len(integer, text) RETURNS integer LANGUAGE sql IMMUTABLE AS 'SELECT $1 + coalesce(length($2), 0)'",
    "CREATE AGGREGATE public.total_len(text) (sfunc = public.add_len, stype = integer, initcond = '0', parallel = safe)",
    "CREATE AGGREGATE public.cnt(*) (sfunc = int8inc, stype = int8, initcond = '0')",
    "COMMENT ON AGGREGATE public.cnt(*) IS 'counts rows'",
    "CREATE AGGREGATE public.pct(float8 ORDER BY anyelement) (
        sfunc = ordered_set_transition, stype = internal, finalfunc = percentile_disc_final, finalfunc_extra)",
    "CREATE FUNCTION app.tag() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.kind := coalesce(NEW.kind, 'none'); RETURN NEW; END; $$",
    "CREATE TABLE app.events (
        id bigint GENERATED BY DEFAULT AS IDENTITY, at date NOT NULL, kind text, span public.floatrange, PRIMARY KEY (id, at)
     ) PARTITION BY RANGE (at)",
    "CREATE TABLE app.events_2025 PARTITION OF app.events FOR VALUES FROM ('2025-01-01') TO ('2026-01-01')",
    "CREATE TABLE app.events_2026 PARTITION OF app.events FOR VALUES FROM ('2026-01-01') TO ('2027-01-01') PARTITION BY RANGE (id)",
    "CREATE TABLE app.events_2026_low PARTITION OF app.events_2026 FOR VALUES FROM (MINVALUE) TO (100)",
    "CREATE TABLE app.events_2026_high PARTITION OF app.events_2026 DEFAULT",
    "CREATE TABLE app.events_other PARTITION OF app.events DEFAULT",
    "CREATE INDEX events_kind ON app.events (kind)",
    "CREATE TRIGGER events_tag BEFORE INSERT ON app.events FOR EACH ROW EXECUTE FUNCTION app.tag()",
    "CREATE TABLE app.event_refs (id serial PRIMARY KEY, event_id bigint, at date, FOREIGN KEY (event_id, at) REFERENCES app.events)",
    "INSERT INTO app.events (at, kind, span) VALUES
       ('2025-05-01', 'x', '[1.5,2.5)'), ('2026-02-01', 'a', NULL), ('2026-03-01', NULL, 'empty'), ('2030-01-01', 'b', NULL)",
    "INSERT INTO app.events (id, at, kind) VALUES (500, '2026-06-01', 'late')",
    "INSERT INTO app.event_refs (event_id, at) VALUES (1, '2025-05-01'), (500, '2026-06-01')",
    "CREATE TABLE public.regions (code text NOT NULL, n integer CONSTRAINT regions_n_check CHECK (n > 0), label text DEFAULT 'r')
     PARTITION BY LIST (code)",
    "CREATE TABLE public.regions_eu PARTITION OF public.regions FOR VALUES IN ('de', 'fr')",
    "CREATE TABLE public.regions_us (gone integer, label text DEFAULT 'us', n integer CONSTRAINT regions_n_check CHECK (n > 0),
        code text NOT NULL)",
    "ALTER TABLE public.regions_us DROP COLUMN gone",
    "ALTER TABLE public.regions ATTACH PARTITION public.regions_us FOR VALUES IN ('us', 'ca')",
    "INSERT INTO public.regions (code, n) VALUES ('de', 1), ('fr', 2), ('us', 3), ('ca', 4)",
    "CREATE TABLE public.animals (id integer PRIMARY KEY, name text, legs integer DEFAULT 2 CHECK (legs >= 0))",
    "CREATE TABLE public.dogs (name text NOT NULL, breed text) INHERITS (public.animals)",
    "ALTER TABLE public.dogs ALTER COLUMN legs SET DEFAULT 4",
    "ALTER TABLE public.dogs ALTER COLUMN legs SET NOT NULL",
    "ALTER TABLE public.animals ADD CONSTRAINT animals_named CHECK (name <> '') NOT VALID",
    "INSERT INTO public.animals VALUES (1, 'tweety', 2)",
    "INSERT INTO public.dogs (id, name, breed) VALUES (2, 'rex', 'lab'), (3, 'fido', NULL)",
];
const LEAVES: [&str; 9] = [
    "app.events_2025",
    "app.events_2026_low",
    "app.events_2026_high",
    "app.events_other",
    "app.event_refs",
    "public.regions_eu",
    "public.regions_us",
    "ONLY public.animals",
    "public.dogs",
];
const PARENTS: [&str; 4] = ["app.events", "app.events_2026", "public.regions", "public.animals"];

/// What a reload must reproduce beyond rows: column order, constraint and trigger copies, index
/// validity and attachment, aggregate results and range type definitions.
const SHAPE: [&str; 6] = [
    "SELECT string_agg(attrelid::regclass || '.' || attname, ',' ORDER BY attrelid::regclass::text, attnum)
     FROM pg_attribute WHERE attrelid IN ('public.regions_us'::regclass, 'public.dogs'::regclass) AND attnum > 0 AND NOT attisdropped",
    "SELECT string_agg(conrelid::regclass || ' ' || conname || ' ' || convalidated || ' ' || conislocal, ',' ORDER BY conrelid::regclass::text, conname)
     FROM pg_constraint WHERE contype IN ('c', 'f', 'p') AND connamespace IN ('app'::regnamespace, 'public'::regnamespace)",
    "SELECT string_agg(tgrelid::regclass || ' ' || tgname, ',' ORDER BY tgrelid::regclass::text) FROM pg_trigger WHERE tgname = 'events_tag'",
    "SELECT string_agg(i.indexrelid::regclass || ' ' || i.indisvalid || ' ' || coalesce(h.inhparent::regclass::text, '-'), ','
         ORDER BY i.indexrelid::regclass::text)
     FROM pg_index i JOIN pg_class c ON c.oid = i.indrelid LEFT JOIN pg_inherits h ON h.inhrelid = i.indexrelid
     WHERE c.relnamespace = 'app'::regnamespace",
    "SELECT public.total_len(kind) || ' ' || public.cnt(*) || ' ' || public.pct(0.5) WITHIN GROUP (ORDER BY id) FROM app.events",
    "SELECT string_agg(rngtypid::regtype || ' ' || rngsubtype::regtype || ' ' || rngcollation::regcollation || ' ' || rngsubdiff,
     ',' ORDER BY rngtypid::regtype::text) FROM pg_range WHERE rngtypid >= 16384",
];

#[tokio::test]
async fn pg_dump_reloads_partitioned_and_inherited_tables() {
    let Some(mut admin) = admin_or_skip().await else { return };
    let (src, dst) = ("quarry_test_pgdump_part_src", "quarry_test_pgdump_part_dst");
    recreate(&mut admin, src).await;
    recreate(&mut admin, dst).await;
    let mut s = connect(src).await;
    for sql in PARTITIONED {
        q(&mut s, sql).await;
    }

    let (path, script, summary, _) = dump_to_file(src, &DumpOptions::default(), "quarry_test_pgdump_part").await;
    assert_eq!((summary.tables, summary.rows), (12, 5 + 2 + 4 + 3), "12 tables; each row is copied once, from its leaf");
    assert!(!script.contains("COPY app.events ") && !script.contains("COPY public.regions "), "no data through a parent");
    assert!(script.contains("ALTER INDEX app.events_kind ATTACH PARTITION app.events_2025_kind_idx;"));
    assert!(script.contains("CREATE AGGREGATE public.cnt(*)") && script.contains("AS RANGE"));
    if !load_with_psql(&path, dst) {
        return;
    }
    let mut d = connect(dst).await;
    assert_same(&mut s, &mut d, &LEAVES).await;
    assert_same(&mut s, &mut d, &PARENTS).await;
    for sql in SHAPE {
        assert_eq!(one(&mut d, sql).await, one(&mut s, sql).await, "{sql}");
    }
    assert_eq!(one(&mut d, "SELECT obj_description('public.cnt()'::regprocedure, 'pg_proc')").await, "counts rows");

    for (at, leaf) in [("2025-12-31", "app.events_2025"), ("2026-07-01", "app.events_2026_low"), ("2031-01-01", "app.events_other")] {
        let r = q(&mut d, &format!("INSERT INTO app.events (at) VALUES ('{at}') RETURNING tableoid::regclass, id, kind")).await;
        assert_eq!(r.rows[0][0].display(), leaf, "a new row for {at} routes to its partition");
        assert_eq!(r.rows[0][2].display(), "none", "the trigger on the partitioned table fires");
    }
    assert_eq!(one(&mut d, "SELECT max(id) FROM app.events WHERE id < 100").await, "7", "the identity continues");
    let routed = "INSERT INTO app.events (id, at) VALUES (100, '2026-07-01') RETURNING tableoid::regclass";
    assert_eq!(one(&mut d, routed).await, "app.events_2026_high", "the default sub-partition takes the rest");
    let routed = "INSERT INTO public.regions (code, n) VALUES ('ca', 5) RETURNING tableoid::regclass";
    assert_eq!(one(&mut d, routed).await, "regions_us");
    let own_default = "INSERT INTO public.regions_us (code) VALUES ('us') RETURNING label";
    assert_eq!(one(&mut d, own_default).await, "us", "a partition keeps its own default");
    assert!(d.query("INSERT INTO public.regions (code) VALUES ('xx')").await.is_err(), "no partition for 'xx'");
    assert!(d.query("INSERT INTO app.events (id, at) VALUES (500, '2026-06-01')").await.is_err(), "the partitioned key holds");
    let dangling = "INSERT INTO app.event_refs (event_id, at) VALUES (999, '2025-01-01')";
    assert!(d.query(dangling).await.is_err(), "the FK to the partitioned table holds");
    let child = "INSERT INTO public.dogs (id, name) VALUES (9, 'x') RETURNING legs";
    assert_eq!(one(&mut d, child).await, "4", "a child keeps its own default for an inherited column");
    assert!(d.query("INSERT INTO public.dogs (id, name, legs) VALUES (10, 'y', NULL)").await.is_err(), "and its NOT NULL");
    assert!(d.query("INSERT INTO public.dogs (id, name) VALUES (11, '')").await.is_err(), "the inherited check holds");
    assert_eq!(one(&mut d, "INSERT INTO public.animals (id) VALUES (12) RETURNING legs").await, "2");
    let _ = std::fs::remove_file(&path);

    let named = DumpOptions { tables: vec!["app.events".into()], ..DumpOptions::default() };
    let (path, script, summary, _) = dump_to_file(src, &named, "quarry_test_pgdump_part_parent").await;
    assert_eq!((summary.tables, summary.rows), (6, 5), "naming a partitioned table brings its partitions");
    assert!(!script.contains("event_refs") && !script.contains("regions"));
    recreate(&mut admin, dst).await;
    if load_with_psql(&path, dst) {
        let mut d = connect(dst).await;
        assert_same(&mut s, &mut d, &["app.events", "app.events_2026_low", "app.events_other"]).await;
    }
    let _ = std::fs::remove_file(&path);

    let leaf = DumpOptions { tables: vec!["app.events_2026_low".into()], ..DumpOptions::default() };
    let (path, script, summary, _) = dump_to_file(src, &leaf, "quarry_test_pgdump_part_leaf").await;
    assert_eq!((summary.tables, summary.rows), (3, 2), "a partition brings its ancestors, not its siblings");
    assert!(!script.contains("events_2025") && !script.contains("events_2026_high"));
    recreate(&mut admin, dst).await;
    if load_with_psql(&path, dst) {
        let mut d = connect(dst).await;
        assert_same(&mut s, &mut d, &["app.events_2026_low"]).await;
    }
    let _ = std::fs::remove_file(&path);

    recreate(&mut admin, dst).await;
    let schema = DumpOptions { schema_only: true, ..DumpOptions::default() };
    let (path, _, _, _) = dump_to_file(src, &schema, "quarry_test_pgdump_part_schema").await;
    let loaded = load_with_psql(&path, dst);
    let _ = std::fs::remove_file(&path);
    let data = DumpOptions { data_only: true, ..DumpOptions::default() };
    let (path, _, summary, _) = dump_to_file(src, &data, "quarry_test_pgdump_part_data").await;
    assert_eq!(summary.rows, 14);
    if loaded {
        assert!(load_with_psql(&path, dst), "data loads into the leaves in foreign-key order");
        let mut d = connect(dst).await;
        assert_same(&mut s, &mut d, &LEAVES).await;
        assert_same(&mut s, &mut d, &PARENTS).await;
    }
    let _ = std::fs::remove_file(&path);

    drop(s);
    q(&mut admin, &format!("DROP DATABASE {src} WITH (FORCE)")).await;
    q(&mut admin, &format!("DROP DATABASE {dst} WITH (FORCE)")).await;
}

/// Builds `source` in a fresh database, dumps it and loads the script with psql into another: (source,
/// reloaded, script), or None when docker isn't available.
async fn reload(admin: &mut Connection, name: &str, source: &[&str]) -> Option<(Connection, Connection, String)> {
    let (src, dst) = (format!("quarry_test_pgdump_{name}_src"), format!("quarry_test_pgdump_{name}_dst"));
    recreate(admin, &src).await;
    recreate(admin, &dst).await;
    let mut s = connect(&src).await;
    for sql in source {
        q(&mut s, sql).await;
    }
    let (path, script, _, _) = dump_to_file(&src, &DumpOptions::default(), &format!("quarry_test_pgdump_{name}")).await;
    let loaded = load_with_psql(&path, &dst);
    let _ = std::fs::remove_file(&path);
    if !loaded {
        return None;
    }
    Some((s, connect(&dst).await, script))
}

async fn drop_pair(admin: &mut Connection, name: &str) {
    for side in ["src", "dst"] {
        q(admin, &format!("DROP DATABASE IF EXISTS quarry_test_pgdump_{name}_{side} WITH (FORCE)")).await;
    }
}

async fn assert_same_answers(src: &mut Connection, dst: &mut Connection, queries: &[&str]) {
    for sql in queries {
        assert_eq!(one(dst, sql).await, one(src, sql).await, "{sql}");
    }
}

/// From Postgres 18 a NOT NULL can be NOT VALID (existing NULLs stay) or NO INHERIT (children may hold NULLs):
/// written as a plain NOT NULL, the reload rejects those rows and loses the whole table.
#[tokio::test]
async fn pg_dump_keeps_not_valid_and_no_inherit_not_null_constraints() {
    let Some(mut admin) = admin_or_skip().await else { return };
    if one(&mut admin, "SELECT current_setting('server_version_num')::int >= 180000").await != "true" {
        eprintln!("SKIP: NOT NULL constraints are catalogued from Postgres 18");
        return;
    }
    let source = [
        "CREATE TABLE public.nn (id integer, v text)",
        "INSERT INTO public.nn VALUES (1, NULL), (2, 'x')",
        "ALTER TABLE public.nn ADD CONSTRAINT v_nn NOT NULL v NOT VALID",
        "CREATE TABLE public.p (a integer NOT NULL NO INHERIT, b integer)",
        "CREATE TABLE public.c () INHERITS (public.p)",
        "INSERT INTO public.p VALUES (1, 2)",
        "INSERT INTO public.c VALUES (NULL, 1)",
    ];
    let Some((mut s, mut d, _)) = reload(&mut admin, "notnull", &source).await else { return };
    assert_same(&mut s, &mut d, &["public.nn", "ONLY public.p", "public.c"]).await;
    let constraints = "SELECT string_agg(conrelid::regclass || ' ' || conname || ' ' || convalidated || ' ' || connoinherit
         || ' ' || conislocal, ',' ORDER BY conrelid::regclass::text, conname)
         FROM pg_constraint WHERE contype = 'n' AND connamespace = 'public'::regnamespace";
    assert_same_answers(&mut s, &mut d, &[constraints]).await;
    assert!(d.query("INSERT INTO public.nn VALUES (3, NULL)").await.is_err(), "a NOT VALID NOT NULL still holds for new rows");
    assert!(d.query("INSERT INTO public.c VALUES (NULL, 3)").await.is_ok(), "a NO INHERIT NOT NULL stays off the child");
    drop((s, d));
    drop_pair(&mut admin, "notnull").await;
}

/// A view may select columns that only its GROUP BY of a primary key makes legal; the key has to exist before it.
#[tokio::test]
async fn pg_dump_creates_a_key_before_a_view_that_groups_by_it() {
    let Some(mut admin) = admin_or_skip().await else { return };
    let source = [
        "CREATE TABLE public.cust (id integer PRIMARY KEY, name text)",
        "CREATE TABLE public.ord (id integer, cust_id integer, total numeric)",
        "CREATE VIEW public.cust_totals AS
           SELECT c.id, c.name, sum(o.total) AS total FROM public.cust c JOIN public.ord o ON o.cust_id = c.id GROUP BY c.id",
        "CREATE VIEW public.top_cust AS SELECT name FROM public.cust_totals WHERE total > 10",
        "INSERT INTO public.cust VALUES (1, 'a'), (2, 'b')",
        "INSERT INTO public.ord VALUES (1, 1, 5), (2, 1, 7.5), (3, 2, 1)",
    ];
    let Some((mut s, mut d, script)) = reload(&mut admin, "pkview", &source).await else { return };
    assert_eq!(script.matches("ADD CONSTRAINT cust_pkey").count(), 1, "the key is written once");
    assert_same(&mut s, &mut d, &["public.cust", "public.ord", "public.cust_totals", "public.top_cust"]).await;
    assert!(d.query("INSERT INTO public.cust VALUES (1, 'dup')").await.is_err(), "the key holds");
    drop((s, d));
    drop_pair(&mut admin, "pkview").await;
}

/// A default or CHECK calling a function that reads the table itself is a dependency cycle; the dump splits the
/// default and the CHECK out of CREATE TABLE and adds them after the function, as pg_dump does.
#[tokio::test]
async fn pg_dump_breaks_a_cycle_through_a_default_or_check() {
    let Some(mut admin) = admin_or_skip().await else { return };
    let source = [
        "CREATE TABLE public.cyc (id integer, note text)",
        "CREATE FUNCTION public.nextid() RETURNS integer LANGUAGE sql BEGIN ATOMIC SELECT coalesce(max(id), 0) + 1 FROM public.cyc; END",
        "ALTER TABLE public.cyc ALTER id SET DEFAULT public.nextid()",
        "INSERT INTO public.cyc (note) VALUES ('a')",
        "INSERT INTO public.cyc (note) VALUES ('b')",
        "CREATE TABLE public.capped (n integer)",
        "CREATE FUNCTION public.small(integer) RETURNS boolean LANGUAGE sql
         BEGIN ATOMIC SELECT $1 < 1000 OR NOT EXISTS (SELECT 1 FROM public.capped); END",
        "ALTER TABLE public.capped ADD CONSTRAINT capped_small CHECK (public.small(n))",
        "COMMENT ON CONSTRAINT capped_small ON public.capped IS 'kept'",
        "INSERT INTO public.capped VALUES (5)",
    ];
    let Some((mut s, mut d, script)) = reload(&mut admin, "cycle", &source).await else { return };
    assert!(script.contains("ALTER TABLE ONLY public.cyc ALTER COLUMN id SET DEFAULT public.nextid();"), "{script}");
    assert_same(&mut s, &mut d, &["public.cyc", "public.capped"]).await;
    assert_eq!(one(&mut d, "INSERT INTO public.cyc (note) VALUES ('c') RETURNING id").await, "3", "the default is back");
    assert!(d.query("INSERT INTO public.capped VALUES (5000)").await.is_err(), "the check is back");
    let comment = "SELECT obj_description(oid, 'pg_constraint') FROM pg_constraint WHERE conname = 'capped_small'";
    assert_same_answers(&mut s, &mut d, &[comment]).await;
    drop((s, d));
    drop_pair(&mut admin, "cycle").await;
}

/// Properties a plain CREATE leaves at their defaults: storage parameters, replica identity, comments on
/// sub-objects, a partition's own trigger state and per-column settings. A reloaded copy that lost them behaves
/// differently (a disabled trigger fires again; logical replication sends less).
#[tokio::test]
async fn pg_dump_keeps_table_properties_and_reports_unreadable_schemas() {
    let Some(mut admin) = admin_or_skip().await else { return };
    let source = [
        "CREATE TABLE public.ff (id integer PRIMARY KEY, body text, t text)
           WITH (fillfactor = 50, autovacuum_enabled = false, toast.autovacuum_enabled = false)",
        "ALTER TABLE public.ff REPLICA IDENTITY FULL",
        "ALTER TABLE public.ff ALTER body SET STATISTICS 500",
        "ALTER TABLE public.ff ALTER body SET STORAGE MAIN",
        "ALTER TABLE public.ff ALTER t SET COMPRESSION pglz",
        "CREATE INDEX ff_t ON public.ff (t)",
        "COMMENT ON INDEX public.ff_t IS 'index'",
        "ALTER TABLE public.ff ADD CONSTRAINT ff_body CHECK (body <> '')",
        "COMMENT ON CONSTRAINT ff_body ON public.ff IS 'check'",
        "COMMENT ON CONSTRAINT ff_pkey ON public.ff IS 'key'",
        "CREATE FUNCTION public.trg() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.id := NEW.id + 1000; RETURN NEW; END $$",
        "CREATE TRIGGER ff_t BEFORE INSERT ON public.ff FOR EACH ROW EXECUTE FUNCTION public.trg()",
        "COMMENT ON TRIGGER ff_t ON public.ff IS 'trigger'",
        "CREATE POLICY ff_p ON public.ff USING (true)",
        "COMMENT ON POLICY ff_p ON public.ff IS 'policy'",
        "CREATE RULE ff_r AS ON DELETE TO public.ff WHERE false DO INSTEAD NOTHING",
        "COMMENT ON RULE ff_r ON public.ff IS 'rule'",
        "CREATE TABLE public.ri (k integer NOT NULL, v text)",
        "CREATE UNIQUE INDEX ri_k ON public.ri (k)",
        "ALTER TABLE public.ri REPLICA IDENTITY USING INDEX ri_k",
        "CREATE TABLE public.ev (id integer, at integer) PARTITION BY RANGE (at)",
        "CREATE TABLE public.ev_low PARTITION OF public.ev FOR VALUES FROM (0) TO (10)",
        "CREATE TABLE public.ev_def PARTITION OF public.ev DEFAULT",
        "CREATE TRIGGER ev_t BEFORE INSERT ON public.ev FOR EACH ROW EXECUTE FUNCTION public.trg()",
        "ALTER TABLE public.ev_def DISABLE TRIGGER ev_t",
        "CREATE TRIGGER ev_u BEFORE UPDATE ON public.ev FOR EACH ROW EXECUTE FUNCTION public.trg()",
        "ALTER TABLE public.ev DISABLE TRIGGER ev_u",
        "ALTER TABLE public.ev_low ENABLE TRIGGER ev_u",
        "INSERT INTO public.ff VALUES (1, 'x', 'y')",
        "INSERT INTO public.ev VALUES (1, 5), (2, 50)",
        "CREATE SCHEMA hidden",
        "CREATE TABLE hidden.h (x integer)",
    ];
    let Some((mut s, mut d, _)) = reload(&mut admin, "props", &source).await else { return };
    assert_same(&mut s, &mut d, &["public.ff", "public.ev_low", "public.ev_def"]).await;
    let properties = [
        "SELECT string_agg(relname || ' ' || coalesce(array_to_string(reloptions, ','), '-') || ' ' || relreplident::text, ';' ORDER BY relname)
         FROM pg_class WHERE relname IN ('ff', 'ri', 'ev', 'ev_low')",
        "SELECT array_to_string(t.reloptions, ',') FROM pg_class c JOIN pg_class t ON t.oid = c.reltoastrelid
         WHERE c.oid = 'public.ff'::regclass",
        "SELECT string_agg(description, ',' ORDER BY description) FROM pg_description WHERE objoid >= 16384",
        "SELECT string_agg(tgrelid::regclass || ' ' || tgname || ' ' || tgenabled::text, ',' ORDER BY tgrelid::regclass::text, tgname)
         FROM pg_trigger WHERE NOT tgisinternal",
        "SELECT string_agg(attname || ' ' || coalesce(attstattarget::text, '-') || ' ' || attstorage::text || ' ' || attcompression::text, ','
         ORDER BY attnum) FROM pg_attribute WHERE attrelid = 'public.ff'::regclass AND attnum > 0",
    ];
    assert_same_answers(&mut s, &mut d, &properties).await;
    assert_eq!(one(&mut d, "INSERT INTO public.ev VALUES (3, 60) RETURNING id").await, "3", "the partition's trigger stays off");
    drop((s, d));

    let (src, role) = ("quarry_test_pgdump_props_src", "quarry_test_pgdump_reader");
    q(&mut admin, &format!("DROP ROLE IF EXISTS {role}")).await;
    q(&mut admin, &format!("CREATE ROLE {role} LOGIN")).await;
    let mut s = connect(src).await;
    q(&mut s, &format!("GRANT SELECT ON ALL TABLES IN SCHEMA public TO {role}")).await;
    drop(s);
    let mut reader = spec(src);
    reader.user = Some(role.into());
    let mut out = Vec::new();
    let schema = DumpOptions { schema_only: true, ..DumpOptions::default() };
    let result = dump(&reader, &mut out, &schema, &mut |_: &str, _: u64| {}).await;
    drop_pair(&mut admin, "props").await;
    q(&mut admin, &format!("DROP ROLE {role}")).await;
    result.expect("a role without USAGE on a schema can dump the rest");
    let script = String::from_utf8(out).unwrap();
    let header: Vec<&str> = script.lines().take_while(|l| l.starts_with("-- ")).collect();
    assert!(header.contains(&"-- Skipped: schemas hidden (no USAGE privilege)"), "{header:?}");
}

/// TRUNCATE isn't MVCC-safe: committed between the dump's snapshot and its LOCK TABLE, the table would be
/// dumped empty. And a dump queued behind an exclusive lock gives up rather than wait forever.
#[tokio::test]
async fn pg_dump_detects_a_truncate_before_its_lock_and_does_not_wait_forever() {
    let Some(mut admin) = admin_or_skip().await else { return };
    let src = "quarry_test_pgdump_lock_src";
    recreate(&mut admin, src).await;
    let mut b = connect(src).await;
    q(&mut b, "CREATE TABLE public.t (id integer)").await;
    q(&mut b, "INSERT INTO public.t VALUES (1), (2), (3)").await;
    let oid = one(&mut b, "SELECT 'public.t'::regclass::oid").await;
    let waiting = format!(
        "SELECT count(*) FROM pg_locks WHERE NOT granted AND relation = {oid}
           AND database = (SELECT oid FROM pg_database WHERE datname = '{src}')"
    );

    q(&mut b, "BEGIN").await;
    q(&mut b, "TRUNCATE public.t").await;
    let (source, opts, mut out, mut progress) = (spec(src), DumpOptions::default(), Vec::new(), |_: &str, _: u64| {});
    let dumping = dump(&source, &mut out, &opts, &mut progress);
    let commit = async {
        while one(&mut admin, &waiting).await == "0" {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        q(&mut b, "COMMIT").await;
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(30), async { tokio::join!(dumping, commit) })
        .await
        .expect("the dump finishes once the TRUNCATE commits");
    let err = result.expect_err("a table truncated after the snapshot must fail the dump, not dump empty");
    assert!(err.message.contains("public.t was truncated or rewritten"), "{}", err.message);

    q(&mut b, "BEGIN").await;
    q(&mut b, "LOCK TABLE public.t IN ACCESS EXCLUSIVE MODE").await;
    let started = std::time::Instant::now();
    let result = tokio::time::timeout(
        Duration::from_secs(30),
        dump(&spec(src), &mut Vec::new(), &DumpOptions::default(), &mut |_: &str, _: u64| {}),
    )
    .await
    .expect("the dump gives up on the lock instead of waiting forever");
    let err = result.expect_err("the lock is held");
    assert!(err.message.contains("conflicting lock"), "{}", err.message);
    assert!(started.elapsed() >= Duration::from_secs(9), "it waits the lock timeout first");
    q(&mut b, "ROLLBACK").await;

    drop(b);
    q(&mut admin, &format!("DROP DATABASE {src} WITH (FORCE)")).await;
}
