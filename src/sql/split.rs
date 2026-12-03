use crate::db::Backend;
use crate::sql::lexer::{Token, TokenKind, is_space, tokenize, tokens};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Terminator {
    /// Input ended without a delimiter.
    None,
    Delimiter,
    /// `\G` — show this result vertically.
    Vertical,
    /// `\g` — plain "go".
    Go,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Statement {
    pub text: String,
    /// Byte range of `text` inside the source.
    pub start: usize,
    pub end: usize,
    pub terminator: Terminator,
}

/// Splits `src` into statements. Semicolons inside strings, comments, dollar quotes,
/// trigger / routine bodies (`BEGIN … END`) and pg `BEGIN ATOMIC` blocks do not split, nor,
/// on Postgres, inside parentheses (as psql). With a custom `delimiter` (MySQL `DELIMITER //`),
/// `;` is ordinary text.
pub fn split(src: &str, backend: Backend, delimiter: &str) -> Vec<Statement> {
    let mut code = tokens(src, backend).filter(|t| !t.is_trivia()).peekable();
    let semicolon = delimiter.is_empty() || delimiter == ";";
    let mut out = Vec::new();
    let mut stmt_start: Option<usize> = None;
    let mut last_end = 0usize;
    let mut routine = RoutineState::default();
    let mut parens = 0usize;
    let mut prev: Option<Token> = None;

    while let Some(t) = code.next() {
        let in_parens = backend == Backend::Postgres && parens > 0;
        let term = (routine.depth == 0).then(|| terminator_at(src, t, code.peek().copied(), semicolon, delimiter, in_parens));
        if let Some(Some((term, stop))) = term {
            if let Some(s) = stmt_start.take() {
                push(&mut out, src, s, last_end, term);
            }
            routine = RoutineState::default();
            parens = 0;
            prev = Some(t);
            while let Some(n) = code.next_if(|n| n.start < stop) {
                prev = Some(n);
            }
            continue;
        }

        if stmt_start.is_none() {
            stmt_start = Some(t.start);
        }
        match t.kind {
            TokenKind::LParen => parens += 1,
            TokenKind::RParen => parens = parens.saturating_sub(1),
            _ => {}
        }
        routine.observe(src, t, prev, code.peek().copied(), backend);
        prev = Some(t);
        last_end = t.end;
    }
    if let Some(s) = stmt_start {
        push(&mut out, src, s, last_end, Terminator::None);
    }
    out
}

/// True when the buffer ends in a statement terminator (outside any string/comment/block),
/// i.e. a multi-line REPL should submit it.
pub fn ends_with_terminator(src: &str, backend: Backend, delimiter: &str) -> bool {
    !has_unterminated(src, backend)
        && split(src, backend, delimiter)
            .last()
            .is_some_and(|s| s.terminator != Terminator::None)
}

pub fn has_unterminated(src: &str, backend: Backend) -> bool {
    tokenize(src, backend).last().is_some_and(|t| t.unterminated)
}

fn push(out: &mut Vec<Statement>, src: &str, start: usize, end: usize, term: Terminator) {
    let text = src[start..end].trim_matches(is_space);
    if text.is_empty() {
        return;
    }
    out.push(Statement { text: text.to_string(), start, end, terminator: term });
}

/// The terminator that starts at code token `t` (`next` is the code token after it), with the
/// offset where it ends. Like psql, `\g` ends a statement inside parentheses and `;` doesn't.
fn terminator_at(
    src: &str,
    t: Token,
    next: Option<Token>,
    semicolon: bool,
    delimiter: &str,
    in_parens: bool,
) -> Option<(Terminator, usize)> {
    if t.kind == TokenKind::Backslash {
        let n = next.filter(|n| n.start == t.end)?;
        return match n.text(src) {
            "G" => Some((Terminator::Vertical, n.end)),
            "g" => Some((Terminator::Go, n.end)),
            _ => None,
        };
    }
    if semicolon {
        return (t.kind == TokenKind::Semicolon && !in_parens).then_some((Terminator::Delimiter, t.end));
    }
    if matches!(t.kind, TokenKind::String | TokenKind::QuotedIdent) {
        return None;
    }
    src[t.start..]
        .starts_with(delimiter)
        .then_some((Terminator::Delimiter, t.start + delimiter.len()))
}

/// Tracks `BEGIN … END` nesting inside CREATE TRIGGER / FUNCTION / PROCEDURE / EVENT bodies.
#[derive(Default)]
struct RoutineState {
    /// Number of significant tokens seen in this statement.
    seen: usize,
    /// Whether the statement's first word is CREATE, once a word was seen.
    create: Option<bool>,
    in_routine: bool,
    depth: usize,
}

impl RoutineState {
    /// `prev` and `next` are the code tokens around `t`.
    fn observe(&mut self, src: &str, t: Token, prev: Option<Token>, next: Option<Token>, backend: Backend) {
        self.seen += 1;
        if !t.is_word() {
            return;
        }
        let is = |t: Option<Token>, words: &[&str]| word_in(src, t, words);
        if !self.in_routine {
            if self.seen <= 12 && is(Some(t), &["TRIGGER", "FUNCTION", "PROCEDURE", "EVENT"]) {
                self.in_routine = self.create == Some(true);
            }
            self.create.get_or_insert_with(|| is(Some(t), &["CREATE"]));
            return;
        }
        if is(Some(t), &["BEGIN"]) {
            let opens = match backend {
                Backend::Postgres => is(next, &["ATOMIC"]),
                _ => !is(next, &["TRANSACTION", "WORK"]),
            };
            if opens {
                self.depth += 1;
            }
        } else if self.depth > 0 && is(Some(t), &["CASE"]) {
            // `END CASE` closes a CASE statement: the CASE after END is not an opener
            if !is(prev, &["END"]) {
                self.depth += 1;
            }
        } else if self.depth > 0 && is(Some(t), &["END"]) && !is(next, &["IF", "LOOP", "WHILE", "REPEAT", "FOR"]) {
            self.depth -= 1;
        }
    }
}

fn word_in(src: &str, t: Option<Token>, words: &[&str]) -> bool {
    t.is_some_and(|t| t.is_word() && words.iter().any(|w| t.text(src).eq_ignore_ascii_case(w)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(src: &str, b: Backend) -> Vec<String> {
        split(src, b, ";").into_iter().map(|s| s.text).collect()
    }

    #[test]
    fn splits_simple() {
        assert_eq!(texts("select 1; select 2;", Backend::Postgres), vec!["select 1", "select 2"]);
    }

    #[test]
    fn ignores_semicolons_in_strings_and_comments() {
        let v = texts("select ';'; -- a;b\nselect /* ; */ 2", Backend::MySql);
        assert_eq!(v.len(), 2);
        assert_eq!(v[1], "select /* ; */ 2", "leading comments are not part of the statement");
    }

    #[test]
    fn mysqldump_conditional_statements_are_kept() {
        let src = "/*!40014 SET @OLD_FOREIGN_KEY_CHECKS=@@FOREIGN_KEY_CHECKS, FOREIGN_KEY_CHECKS=0 */;\n/*!50001 DROP VIEW IF EXISTS `v`*/;\nselect 1;";
        assert_eq!(
            texts(src, Backend::MySql),
            vec![
                "/*!40014 SET @OLD_FOREIGN_KEY_CHECKS=@@FOREIGN_KEY_CHECKS, FOREIGN_KEY_CHECKS=0 */",
                "/*!50001 DROP VIEW IF EXISTS `v`*/",
                "select 1"
            ]
        );
    }

    #[test]
    fn routines_after_other_statements_keep_their_bodies() {
        let src = "select 1;\nCREATE TRIGGER t AFTER UPDATE ON c BEGIN UPDATE c SET n = n + 1 WHERE id = NEW.id; END;\nselect 2;";
        let v = texts(src, Backend::Sqlite);
        assert_eq!(v.len(), 3, "{v:?}");
        assert!(v[1].ends_with("END"), "{}", v[1]);
    }

    #[test]
    fn comment_only_statements_are_dropped() {
        assert_eq!(texts("select 1; -- trailing", Backend::Sqlite), vec!["select 1"]);
    }

    #[test]
    fn sqlite_trigger_body() {
        let src = "CREATE TRIGGER t AFTER INSERT ON a BEGIN UPDATE b SET x = CASE WHEN 1 THEN 2 END; DELETE FROM c; END; select 1";
        let v = texts(src, Backend::Sqlite);
        assert_eq!(v.len(), 2, "{v:?}");
        assert!(v[0].ends_with("END"));
    }

    #[test]
    fn mysql_procedure_without_delimiter() {
        let src = "CREATE PROCEDURE p() BEGIN IF 1 THEN SELECT 1; END IF; SELECT 2; END; CALL p()";
        let v = texts(src, Backend::MySql);
        assert_eq!(v.len(), 2, "{v:?}");
        assert_eq!(v[1], "CALL p()");
    }

    #[test]
    fn pg_begin_is_transaction_outside_routines() {
        assert_eq!(texts("BEGIN; select 1; COMMIT;", Backend::Postgres).len(), 3);
    }

    #[test]
    fn pg_begin_atomic() {
        let src = "CREATE FUNCTION f() RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT 1; SELECT 2; END; select 3";
        assert_eq!(texts(src, Backend::Postgres).len(), 2);
    }

    #[test]
    fn custom_delimiter() {
        let v: Vec<_> = split("select 1; select 2// select 3//", Backend::MySql, "//")
            .into_iter()
            .map(|s| s.text)
            .collect();
        assert_eq!(v, vec!["select 1; select 2", "select 3"]);
    }

    #[test]
    fn vertical_terminator() {
        let v = split("select 1\\G select 2", Backend::MySql, ";");
        assert_eq!(v[0].terminator, Terminator::Vertical);
        assert_eq!(v[0].text, "select 1");
        assert_eq!(v[1].terminator, Terminator::None);
    }

    /// pg_get_ruledef / pg_dump output for a rule with two actions.
    const PG_RULE: &str = "CREATE RULE r2 AS\n    ON INSERT TO public.log DO ( UPDATE public.counters SET n = 0;\n DELETE FROM public.cache;\n);\nselect 1;\n";

    #[test]
    fn pg_semicolon_inside_parentheses_does_not_split() {
        let v = texts(PG_RULE, Backend::Postgres);
        assert_eq!(v.len(), 2, "{v:?}");
        assert!(v[0].starts_with("CREATE RULE") && v[0].ends_with("cache;\n)"), "{}", v[0]);
        assert_eq!(texts("select 1); select 2;", Backend::Postgres), vec!["select 1)", "select 2"], "depth stays at 0");
        assert_eq!(texts("select array[1; 2];", Backend::Postgres).len(), 2, "psql counts parentheses only");
        let v = split("select (1 \\g select 2;", Backend::Postgres, ";");
        assert_eq!(v.iter().map(|s| (s.text.as_str(), s.terminator)).collect::<Vec<_>>(), [
            ("select (1", Terminator::Go),
            ("select 2", Terminator::Delimiter)
        ]);
        assert!(!ends_with_terminator("select (1;", Backend::Postgres, ";"));
    }

    #[test]
    fn mysql_and_sqlite_split_inside_parentheses_like_their_clients() {
        for b in [Backend::MySql, Backend::Sqlite] {
            assert_eq!(texts("select (1; select 2);", b), vec!["select (1", "select 2)"], "{b:?}");
        }
    }

    #[test]
    fn mysql_double_dash_before_a_digit_is_minus_minus() {
        let src = "UPDATE t SET a=a--1;\nINSERT INTO t VALUES (10);\nselect 1 -- c;\n;";
        assert_eq!(texts(src, Backend::MySql), vec!["UPDATE t SET a=a--1", "INSERT INTO t VALUES (10)", "select 1"]);
    }

    #[test]
    fn only_lexer_whitespace_is_trimmed() {
        let v = texts("select 1;\n\u{a0}DELETE FROM nb\u{a0};\u{2003}", Backend::Postgres);
        assert_eq!(v, vec!["select 1", "\u{a0}DELETE FROM nb\u{a0}", "\u{2003}"]);
    }

    #[test]
    fn completeness() {
        assert!(ends_with_terminator("select 1;", Backend::Postgres, ";"));
        assert!(ends_with_terminator("select 1;  -- done\n", Backend::Postgres, ";"));
        assert!(!ends_with_terminator("select ';", Backend::Postgres, ";"));
        assert!(!ends_with_terminator("select 1; select", Backend::Postgres, ";"));
        assert!(!ends_with_terminator("create trigger t after insert on a begin select 1;", Backend::Sqlite, ";"));
    }
}
