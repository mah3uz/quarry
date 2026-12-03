use std::io::{BufReader, Read};
use std::time::{Duration, Instant};

use super::*;
use Backend::{MySql, Postgres, Sqlite};

struct Trickle<'a>(&'a [u8]);

impl Read for Trickle<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let Some((&b, rest)) = self.0.split_first() else { return Ok(0) };
        if out.is_empty() {
            return Ok(0);
        }
        out[0] = b;
        self.0 = rest;
        Ok(1)
    }
}

fn read(src: &[u8], b: Backend) -> Vec<Item> {
    ScriptReader::new(src, b, ";").map(|i| i.unwrap()).collect()
}

/// Reads `src` whole and one byte per read; both must give the same items.
fn items(src: &[u8], b: Backend) -> Vec<Item> {
    let whole = read(src, b);
    let trickled: Vec<Item> =
        ScriptReader::new(BufReader::with_capacity(1, Trickle(src)), b, ";").map(|i| i.unwrap()).collect();
    assert_eq!(whole, trickled, "chunk boundaries changed the result");
    whole
}

fn sql(items: &[Item]) -> Vec<(String, Terminator)> {
    items
        .iter()
        .filter_map(|i| match i {
            Item::Sql { text, terminator, .. } => Some((text.clone(), *terminator)),
            _ => None,
        })
        .collect()
}

fn split_all(src: &str, b: Backend, delimiter: &str) -> Vec<(String, Terminator)> {
    split::split(src, b, delimiter).into_iter().map(|s| (s.text, s.terminator)).collect()
}

/// What `split` gives for the script's SQL: DELIMITER lines change the delimiter for what follows,
/// pg `\` lines and COPY data are left out, invalid UTF-8 bytes read as U+FFFD.
fn expected(src: &[u8], b: Backend) -> Vec<(String, Terminator)> {
    let (text, _) = decode(src.to_vec());
    let mut out = Vec::new();
    let (mut seg, mut delimiter, mut in_copy) = (String::new(), ";".to_string(), false);
    for line in text.split_inclusive('\n') {
        let t = line.trim_matches(crate::sql::lexer::is_space);
        if in_copy {
            in_copy = t != "\\.";
        } else if let Some(d) = delimiter_arg(t) {
            out.extend(split_all(&seg, b, &delimiter));
            seg.clear();
            delimiter = d.to_string();
        } else if !(b == Postgres && t.starts_with('\\')) {
            seg.push_str(line);
            in_copy = b == Postgres && t.ends_with("FROM stdin;");
        }
    }
    out.extend(split_all(&seg, b, &delimiter));
    out.into_iter().map(|(s, t)| (s.replace('\u{1}', "\u{FFFD}"), t)).collect()
}

fn assert_parity(src: &str, b: Backend) {
    let got = sql(&items(src.as_bytes(), b));
    assert_eq!(got, split_all(src, b, ";"), "{b:?}: {src}");
}

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(format!("{}/tests/fixtures/dumps/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

#[test]
fn parity_with_split_on_postgres_snippets() {
    for src in [
        "select 1; select 2;\nselect 3",
        "select $a$ x; y $a$; select $$\nmulti; line\n$$;\nselect 1;\n",
        "select $tag$\n$other$ ; $$ ;\n $tag$ || 'x';\nselect 2;\n",
        "/* a /* ; */ ; */ select 1; select /* x\n ; /* y */ ; */ 2;\n",
        "CREATE FUNCTION f() RETURNS int LANGUAGE sql\nBEGIN ATOMIC\n  SELECT 1;\n  SELECT CASE WHEN true THEN 1 END;\nEND;\nselect 3;\n",
        "BEGIN; select 1; COMMIT;\n",
        "select 1 \\g select 2 \\G\nselect 3;",
        "select E'a\\';b', 'it''s;\n;still';\nselect \"we;ird\" from t;\n",
        "select 1; select 'unterminated\n; more",
        "select 1; /* open comment\n;",
        "select 1;;; ; select 2;\n-- trailing; comment\n",
        "select 1;\r\nselect 2;\r\n",
        PG_RULE,
        "select (1 \\g select 2;\nselect (3\n\\g\n",
        "select 1); select (2;\n3);\nselect (';' ||\n ')' ); select 4;\n",
        "select 1;\n\u{a0}DELETE FROM nb\u{a0};\n\u{2003};\n",
    ] {
        assert_parity(src, Postgres);
    }
}

#[test]
fn parity_with_split_on_mysql_snippets() {
    for src in [
        "select 'a\\';b'; select \"x;y\"; # c;\nselect `a;b`;\n",
        "select 1\\G\nselect 2\\g select 3;\n",
        "CREATE PROCEDURE p() BEGIN\n  IF 1 THEN SELECT 1; END IF;\n  lbl: LOOP SELECT 2; END LOOP lbl;\n  SELECT CASE WHEN 1 THEN 2 END;\nEND;\nCALL p();\n",
        "CREATE TRIGGER t BEFORE INSERT ON a FOR EACH ROW SET NEW.x = 1;\nselect 1;\n",
        "/*!40014 SET FOREIGN_KEY_CHECKS=0 */;\n/*!50001 CREATE VIEW v AS\nSELECT 1; */;\nselect 1;\n",
        "select '\n;\n' ; select @'a;\nb';\n",
        "UPDATE t SET a=a--1;\nINSERT INTO t VALUES (10);\nselect 1 --\tc;\n;\nselect 2--\n;\nselect 3--",
        "select (1; select 2);\n",
    ] {
        assert_parity(src, MySql);
    }
}

#[test]
fn parity_with_split_on_sqlite_snippets() {
    for src in [
        "CREATE TRIGGER t AFTER INSERT ON a BEGIN\n  UPDATE b SET x = CASE WHEN 1 THEN 2 END;\n  DELETE FROM c;\nEND;\nselect [a;b] from t;\n",
        "select [open\n;bracket]; select 2;\n",
        "insert into t values ('a;b'), (x'00ff');\nselect 1",
        "select (1; select 2);\n",
    ] {
        assert_parity(src, Sqlite);
    }
}

/// pg_get_ruledef / pg_dump output for a rule with two actions.
const PG_RULE: &str = "CREATE RULE r2 AS\n    ON INSERT TO public.log DO ( UPDATE public.counters SET n = 0;\n DELETE FROM public.cache;\n);\nselect 1;\n";

#[test]
fn pg_rule_with_several_actions_is_one_statement() {
    let all = items(format!("{PG_RULE}\\echo after\n").as_bytes(), Postgres);
    let got = sql(&all);
    assert_eq!(got.len(), 2, "{got:?}");
    assert_eq!(got[0].0, PG_RULE[..PG_RULE.find(";\nselect").unwrap()]);
    assert_eq!(all[2], Item::Meta { text: "\\echo after".into(), line: 6 }, "the statement ended at its `;`");
}

#[test]
fn a_no_break_space_at_a_statement_edge_is_sent() {
    let got = items(b"select 1;\n\xc2\xa0DELETE FROM nb WHERE x = '\xff';\n", MySql);
    let Item::Sql { text, raw: Some(raw), .. } = &got[1] else { panic!("{got:?}") };
    assert!(text.starts_with("\u{a0}DELETE"), "{text}");
    assert_eq!(raw, b"\xc2\xa0DELETE FROM nb WHERE x = '\xff'");
}

#[test]
fn mysql_minus_minus_digit_is_not_a_comment() {
    let got = sql(&items(b"UPDATE t SET a=a--1;\nINSERT INTO t VALUES (10);\n", MySql));
    assert_eq!(got.iter().map(|s| s.0.as_str()).collect::<Vec<_>>(), ["UPDATE t SET a=a--1", "INSERT INTO t VALUES (10)"]);
}

#[test]
fn mysql_conditional_comment_is_a_statement() {
    let got = sql(&items(b"/*!40014 SET FOREIGN_KEY_CHECKS=0 */;\nselect 1;\n", MySql));
    assert_eq!(got[0], ("/*!40014 SET FOREIGN_KEY_CHECKS=0 */".to_string(), Terminator::Delimiter));
    assert_eq!(got.len(), 2);
}

#[test]
fn conditional_comment_is_not_a_boundary_for_commands() {
    assert!(crate::special::submits_immediately("\\T csv", MySql));
    let got = items(b"/*!40014 SET x=1 */\n\\T csv\n;\n", MySql);
    assert_eq!(got.len(), 1, "the command line belongs to the pending statement: {got:?}");
    let got = items(b"/* plain */\n\\T csv\nselect 1;\n", MySql);
    assert_eq!(got[0], Item::Meta { text: "\\T csv".into(), line: 2 });
}

fn assert_fixture_parity(name: &str, b: Backend) {
    let src = fixture(name);
    let got = sql(&items(&src, b));
    let want = expected(&src, b);
    assert!(want.len() > 10, "{name}");
    assert_eq!(got, want, "{name}");
}

#[test]
fn parity_with_split_on_pg_fixtures() {
    assert_fixture_parity("pg18_inserts.sql", Postgres);
    assert_fixture_parity("pg18_plain.sql", Postgres);
}

#[test]
fn parity_with_split_on_sqlite_fixture() {
    assert_fixture_parity("sqlite.sql", Sqlite);
}

#[test]
fn parity_with_split_on_mysql_fixture() {
    assert_fixture_parity("mysql84.sql", MySql);
    let src = fixture("mysql84.sql");
    let mut r = ScriptReader::new(&src[..], MySql, ";");
    let procedure = r.by_ref().filter_map(|i| match i.unwrap() {
        Item::Sql { text, line: 116, .. } => Some(text),
        _ => None,
    });
    assert!(procedure.last().is_some_and(|t| t.ends_with("END")));
    assert_eq!(r.delimiter(), ";");
}

#[test]
fn sqlite_trigger_after_other_statements_stays_whole() {
    let got = sql(&items(&fixture("sqlite.sql"), Sqlite));
    let trigger = got.iter().find(|(t, _)| t.starts_with("CREATE TRIGGER")).unwrap();
    assert!(trigger.0.ends_with("WHERE id = NEW.id; END"), "{trigger:?}");
    assert_eq!(got.len(), 19);
}

#[test]
fn pg_dump_plain_restrict_and_copy() {
    let src = fixture("pg18_plain.sql");
    let lines: Vec<&[u8]> = src.split_inclusive(|&b| b == b'\n').collect();
    let got = items(&src, Postgres);
    let metas: Vec<_> = got.iter().filter(|i| matches!(i, Item::Meta { .. })).collect();
    assert_eq!(metas.len(), 2);
    assert!(matches!(metas[0], Item::Meta { text, line: 5 } if text.starts_with("\\restrict ")));
    assert!(matches!(metas[1], Item::Meta { text, line: 218 } if text.starts_with("\\unrestrict ")));

    for (copy_line, end_line) in [(144u64, 148u64), (155, 159)] {
        let at = got
            .iter()
            .position(|i| matches!(i, Item::Sql { line, .. } if *line == copy_line))
            .expect("COPY statement");
        assert!(matches!(&got[at], Item::Sql { text, .. } if text.starts_with("COPY ")));
        let Item::CopyData(data) = &got[at + 1] else { panic!("{:?}", got[at + 1]) };
        assert_eq!(data, &lines[copy_line as usize..end_line as usize - 1].concat());
        assert_eq!(got[at + 2], Item::CopyEnd { line: end_line });
    }
}

#[test]
fn mysqldump_delimiter_blocks_and_raw_bytes() {
    let src = fixture("mysql84.sql");
    let mut r = ScriptReader::new(&src[..], MySql, ";");
    let mut triggers = Vec::new();
    let mut insert = None;
    while let Some(item) = r.next() {
        match item.unwrap() {
            Item::Sql { text, terminator, .. } if text.contains("TRIGGER") => {
                assert_eq!(r.delimiter(), ";;");
                triggers.push((text, terminator));
            }
            Item::Sql { line: 70, .. } => assert_eq!(r.delimiter(), ";", "DELIMITER ; on line 69"),
            Item::Sql { line: 56, raw, text, .. } => insert = Some((raw, text)),
            _ => {}
        }
    }
    assert_eq!(triggers.len(), 1);
    for (text, terminator) in &triggers {
        assert!(text.starts_with("/*!50003 CREATE*/") && text.ends_with("END */"), "{text}");
        assert_eq!(*terminator, Terminator::Delimiter);
    }
    let (raw, text) = insert.expect("INSERT on line 56");
    let line56 = src.split(|&b| b == b'\n').nth(55).unwrap();
    assert_eq!(raw.as_deref(), Some(line56.strip_suffix(b";").unwrap()));
    assert!(text.contains("'\\0\u{FFFD}'"), "{text}");
}

#[test]
fn invalid_utf8_in_a_string_splits_and_keeps_bytes() {
    let src = b"INSERT INTO t VALUES ('a;\xff\xfe;b');\nselect 'ok';\n";
    let got = items(src, MySql);
    assert_eq!(
        got[0],
        Item::Sql {
            text: "INSERT INTO t VALUES ('a;\u{FFFD}\u{FFFD};b')".into(),
            raw: Some(b"INSERT INTO t VALUES ('a;\xff\xfe;b')".to_vec()),
            line: 1,
            terminator: Terminator::Delimiter,
        }
    );
    assert_eq!(got[1], Item::Sql { text: "select 'ok'".into(), raw: None, line: 2, terminator: Terminator::Delimiter });
}

#[test]
fn command_line_that_is_not_utf8_is_an_error() {
    let mut r = ScriptReader::new(&b"select 1;\n\\echo caf\xe9\n"[..], Postgres, ";");
    assert!(matches!(r.next(), Some(Ok(Item::Sql { .. }))));
    let e = r.next().unwrap().unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::InvalidData);
    assert!(e.to_string().contains("line 2") && e.to_string().contains("iconv"), "{e}");
    assert!(r.next().is_none());
}

#[test]
fn copy_data_is_raw_and_ends_only_at_backslash_dot() {
    let data = "1\tsemi; colon\t'quote\n2\ta\\.b\t\"x\n3\t\\.\\.\tend\\.\n";
    let src = format!("COPY t FROM stdin;\n{data}\\.\nselect 1;\n");
    let got = items(src.as_bytes(), Postgres);
    assert_eq!(got[1], Item::CopyData(data.as_bytes().to_vec()));
    assert_eq!(got[2], Item::CopyEnd { line: 5 });
    assert_eq!(got[3], Item::Sql { text: "select 1".into(), raw: None, line: 6, terminator: Terminator::Delimiter });
}

#[test]
fn copy_keeps_crlf_and_accepts_crlf_end_marker() {
    let got = items(b"COPY t FROM STDIN;\r\na\tb\r\n\\.\r\nselect 1;\r\n", Postgres);
    assert_eq!(got[1], Item::CopyData(b"a\tb\r\n".to_vec()), "data bytes are passed through unchanged");
    assert_eq!(got[2], Item::CopyEnd { line: 3 });
    assert_eq!(sql(&got).len(), 2);
}

#[test]
fn copy_data_comes_in_whole_line_batches() {
    let row = format!("{}\n", "x".repeat(999));
    let data = row.repeat(200);
    let src = format!("-- c\nCOPY t (a) FROM stdin; -- rows\n{data}\\.\n");
    let got = items(src.as_bytes(), Postgres);
    let batches: Vec<&[u8]> = got.iter().filter_map(|i| if let Item::CopyData(d) = i { Some(&d[..]) } else { None }).collect();
    assert!(batches.len() >= 3, "{}", batches.len());
    assert!(batches.iter().all(|b| b.len() <= COPY_BATCH + row.len() && b.len() % row.len() == 0));
    assert_eq!(batches.concat(), data.as_bytes());
    assert_eq!(got.last(), Some(&Item::CopyEnd { line: 203 }));
}

#[test]
fn copy_is_postgres_only_and_needs_from_stdin() {
    let got = items(b"COPY t TO stdout;\nselect 1;\n", Postgres);
    assert_eq!(sql(&got).len(), 2);
    let got = items(b"COPY t FROM stdin;\nselect 1;\n", Sqlite);
    assert_eq!(sql(&got).len(), 2);
}

#[test]
fn input_ending_inside_copy_names_the_copy_line() {
    let mut r = ScriptReader::new(&b"select 1;\nCOPY t FROM stdin;\n1\n2\n"[..], Postgres, ";");
    let all: Vec<_> = r.by_ref().collect();
    let e = all.last().unwrap().as_ref().unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof);
    assert!(e.to_string().contains("line 2"), "{e}");
}

#[test]
fn text_after_copy_on_its_line_is_an_error() {
    let e = ScriptReader::new(&b"COPY t FROM stdin; select 1;\n\\.\n"[..], Postgres, ";")
        .find_map(|i| i.err())
        .expect("error");
    assert!(e.to_string().contains("line 1"), "{e}");
}

#[test]
fn commands_only_at_a_statement_boundary() {
    let got = items(b".tables\nselect\n.tables\n1;\n  .tables  \n", Sqlite);
    assert_eq!(
        got,
        vec![
            Item::Meta { text: ".tables".into(), line: 1 },
            Item::Sql { text: "select\n.tables\n1".into(), raw: None, line: 2, terminator: Terminator::Delimiter },
            Item::Meta { text: ".tables".into(), line: 5 },
        ]
    );
    let got = items(b"\\unknown_thing x\nselect 1;\n", Postgres);
    assert_eq!(got[0], Item::Meta { text: "\\unknown_thing x".into(), line: 1 }, "any pg backslash line");
    let got = items(b"\\unknown_thing x\nselect 1;\n", MySql);
    assert_eq!(sql(&got).len(), 1, "unknown on MySQL is SQL text");
}

#[test]
fn delimiter_lines_change_the_delimiter() {
    let src = b"delimiter //\nCREATE PROCEDURE p()\nBEGIN\n  SELECT 1;\nEND//\nDeLiMiTeR ;\nCALL p();\n";
    let mut r = ScriptReader::new(&src[..], MySql, ";");
    let first = r.next().unwrap().unwrap();
    assert_eq!(r.delimiter(), "//");
    assert_eq!(
        first,
        Item::Sql {
            text: "CREATE PROCEDURE p()\nBEGIN\n  SELECT 1;\nEND".into(),
            raw: None,
            line: 2,
            terminator: Terminator::Delimiter
        }
    );
    assert_eq!(r.next().unwrap().unwrap(), Item::Sql { text: "CALL p()".into(), raw: None, line: 7, terminator: Terminator::Delimiter });
    assert_eq!(r.delimiter(), ";");
    assert!(r.next().is_none());
}

#[test]
fn delimiter_inside_a_statement_is_text() {
    let got = sql(&items(b"select 1\ndelimiter //\n;\n", MySql));
    assert_eq!(got, vec![("select 1\ndelimiter //".to_string(), Terminator::Delimiter)]);
}

#[test]
fn line_numbers() {
    // with nothing pending, line() is the first line not yet read: the next item starts there or later
    let src = b"-- head\n\n  select 1; select\n 2;\n/* c */\nselect 'a\nb'\n;\nselect 4";
    let mut r = ScriptReader::new(&src[..], Postgres, ";");
    assert_eq!(r.line(), 1);
    let mut lines = Vec::new();
    while let Some(item) = r.next() {
        if let Item::Sql { line, .. } = item.unwrap() {
            lines.push((line, r.line()));
        }
    }
    assert_eq!(lines, vec![(3, 3), (3, 5), (6, 9), (9, 10)]);
}

#[test]
fn reading_is_linear() {
    fn script(n: usize) -> String {
        let mut s = String::new();
        for i in 0..n {
            s.push_str(&format!("INSERT INTO t VALUES ({i}, 'a;b', $$x\ny; $$);\n/* c */ select {i}; select\n  {i};\n"));
        }
        let one_line: String = (0..n).map(|i| format!("select {i}; ")).collect();
        s + &one_line + "\n"
    }
    fn time(src: &str) -> Duration {
        (0..3)
            .map(|_| {
                let t = Instant::now();
                let n = ScriptReader::new(src.as_bytes(), Postgres, ";").count();
                assert!(n > 0);
                t.elapsed()
            })
            .min()
            .unwrap()
    }
    let (small, large) = (script(2000), script(8000));
    let (t1, t4) = (time(&small), time(&large));
    assert!(t4 < t1 * 8, "4x input took {t4:?} vs {t1:?}");
}

#[test]
fn a_multi_line_token_closes_on_the_line_that_closes_it() {
    for src in ["select 'a\nb'\n;\n\\echo x\n", "select $q$a\nb$q$\n;\n\\echo x\n", "select E'a\\\nb'\n;\n\\echo x\n"] {
        let got = items(src.as_bytes(), Postgres);
        assert_eq!(got.len(), 2, "{src:?}: {got:?}");
        assert_eq!(got[1], Item::Meta { text: "\\echo x".into(), line: 4 });
    }
    let got = items(b"/* a\nb */\n\\echo x\n", Postgres);
    assert_eq!(got, vec![Item::Meta { text: "\\echo x".into(), line: 3 }]);
}

#[test]
fn a_routine_body_ends_at_its_end_not_at_end_of_input() {
    let src = b"CREATE FUNCTION f() RETURNS int LANGUAGE sql\nBEGIN ATOMIC\n  SELECT 1;\n  SELECT 2;\nEND;\n\\echo after\nCOPY t FROM stdin;\nx;y\n\\.\n";
    let got = items(src, Postgres);
    assert!(matches!(&got[0], Item::Sql { text, .. } if text.ends_with("END")), "{got:?}");
    assert_eq!(got[1], Item::Meta { text: "\\echo after".into(), line: 6 }, "the line after END; is at a boundary");
    assert_eq!(got[3], Item::CopyData(b"x;y\n".to_vec()));
}
