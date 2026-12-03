use crate::conn::url::expand_tilde;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DumpArgs {
    pub path: Option<String>,
    pub tables: Vec<String>,
    pub schema_only: bool,
    pub data_only: bool,
    pub rows_per_insert: Option<usize>,
    pub overwrite: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyDirection {
    From,
    To,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CopyFile {
    Stdin,
    Stdout,
    Path(String),
}

/// `\copy table [(cols)] from|to 'file' [options]` or `\copy (query) to 'file' [options]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyArgs {
    /// The table with its column list, or the parenthesised query, as typed.
    pub target: String,
    pub direction: CopyDirection,
    pub file: CopyFile,
    /// Everything after the file, passed to COPY as typed.
    pub options: String,
}

const DUMP_USAGE: &str = "usage: \\dump [file] [table …] [--schema-only|--data-only] [--rows-per-insert N] [-o]";
const COPY_USAGE: &str = "usage: \\copy table [(columns)] from|to 'file' [with (options)]";

pub fn parse_dump(args: &str) -> Result<DumpArgs, String> {
    let words = shell_words::split(args).map_err(|e| format!("cannot parse arguments: {e}"))?;
    let mut out = DumpArgs::default();
    let mut positional = Vec::new();
    let mut it = words.into_iter();
    while let Some(w) = it.next() {
        match w.as_str() {
            "--schema-only" => out.schema_only = true,
            "--data-only" => out.data_only = true,
            "-o" | "--overwrite" => out.overwrite = true,
            "--rows-per-insert" => {
                let n = it.next().ok_or_else(|| format!("--rows-per-insert needs a number ({DUMP_USAGE})"))?;
                out.rows_per_insert = Some(rows_per_insert(&n)?);
            }
            _ if w.starts_with("--rows-per-insert=") => {
                out.rows_per_insert = Some(rows_per_insert(&w["--rows-per-insert=".len()..])?)
            }
            _ if w.starts_with('-') && w.len() > 1 => return Err(format!("unknown option {w} ({DUMP_USAGE})")),
            _ => positional.push(w),
        }
    }
    if out.schema_only && out.data_only {
        return Err("--schema-only and --data-only exclude each other".into());
    }
    let mut positional = positional.into_iter();
    out.path = positional.next().map(|p| expand_tilde(&p).to_string_lossy().into_owned());
    out.tables = positional.collect();
    Ok(out)
}

fn rows_per_insert(s: &str) -> Result<usize, String> {
    match s.parse::<usize>() {
        Ok(n) if n > 0 => Ok(n),
        _ => Err(format!("--rows-per-insert needs a positive number, not '{s}'")),
    }
}

pub fn parse_copy(args: &str) -> Result<CopyArgs, String> {
    let args = args.trim().trim_end_matches(';').trim_end();
    let (split, direction, after_keyword) =
        find_direction(args).ok_or_else(|| format!("expected FROM or TO ({COPY_USAGE})"))?;
    let target = args[..split].trim();
    if target.is_empty() {
        return Err(format!("missing table or (query) ({COPY_USAGE})"));
    }
    let rest = args[after_keyword..].trim_start();
    let (word, options) = file_word(rest).ok_or_else(|| format!("missing file ({COPY_USAGE})"))?;
    let file = match (word.quoted, word.text.to_ascii_lowercase().as_str()) {
        (false, "stdin" | "pstdin") if direction == CopyDirection::From => CopyFile::Stdin,
        (false, "stdout" | "pstdout") if direction == CopyDirection::To => CopyFile::Stdout,
        (false, "stdin" | "pstdin" | "stdout" | "pstdout") => {
            return Err("stdin goes with FROM and stdout with TO".into());
        }
        (false, "program") => return Err("\\copy … program is not supported".into()),
        _ => CopyFile::Path(expand_tilde(&word.text).to_string_lossy().into_owned()),
    };
    Ok(CopyArgs { target: target.to_string(), direction, file, options: options.trim().to_string() })
}

struct FileWord {
    text: String,
    quoted: bool,
}

fn file_word(s: &str) -> Option<(FileWord, &str)> {
    let first = s.chars().next()?;
    if first == '\'' {
        let mut text = String::new();
        let mut chars = s[1..].char_indices().peekable();
        while let Some((i, c)) = chars.next() {
            if c == '\'' {
                if chars.next_if(|(_, n)| *n == '\'').is_some() {
                    text.push('\'');
                    continue;
                }
                return Some((FileWord { text, quoted: true }, &s[1 + i + 1..]));
            }
            text.push(c);
        }
        return None;
    }
    let end = s.find(char::is_whitespace).unwrap_or(s.len());
    Some((FileWord { text: s[..end].to_string(), quoted: false }, &s[end..]))
}

/// The first top-level `from` / `to` word: (where the target ends, direction, where the file starts).
fn find_direction(s: &str) -> Option<(usize, CopyDirection, usize)> {
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    let bytes = s.as_bytes();
    for (i, c) in s.char_indices() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '\'' | '"') => quote = Some(c),
            (None, '(') => depth += 1,
            (None, ')') => depth = depth.saturating_sub(1),
            (None, _) if depth == 0 && (i == 0 || bytes[i - 1].is_ascii_whitespace() || matches!(bytes[i - 1], b')' | b'"')) => {
                for (word, direction) in [("from", CopyDirection::From), ("to", CopyDirection::To)] {
                    let end = i + word.len();
                    if s.get(i..end).is_some_and(|w| w.eq_ignore_ascii_case(word))
                        && s[end..].starts_with(|c: char| c.is_whitespace() || c == '\'')
                    {
                        return Some((i, direction, end));
                    }
                }
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn copy(s: &str) -> CopyArgs {
        parse_copy(s).unwrap()
    }

    #[test]
    fn copy_from_a_file_with_columns_and_options() {
        let c = copy("public.t (a, b) from 'in file.csv' with (format csv, header);");
        assert_eq!(c.target, "public.t (a, b)");
        assert_eq!(c.direction, CopyDirection::From);
        assert_eq!(c.file, CopyFile::Path("in file.csv".into()));
        assert_eq!(c.options, "with (format csv, header)");
    }

    #[test]
    fn copy_of_a_query_to_stdout() {
        let c = copy("(select 'x from y' as a, 1 from t) TO stdout with csv header");
        assert_eq!(c.target, "(select 'x from y' as a, 1 from t)");
        assert_eq!(c.direction, CopyDirection::To);
        assert_eq!(c.file, CopyFile::Stdout);
        assert_eq!(c.options, "with csv header");
    }

    #[test]
    fn a_quoted_stdin_is_a_file_and_a_misplaced_one_is_an_error() {
        assert_eq!(copy("t from 'stdin'").file, CopyFile::Path("stdin".into()));
        assert!(parse_copy("t from stdout").is_err());
        assert!(parse_copy("t to stdin").is_err());
        assert!(parse_copy("t 'x'").is_err());
        assert!(parse_copy("from 'x'").is_err());
        assert!(parse_copy("t from").is_err());
    }

    #[test]
    fn a_word_that_only_starts_with_to_is_not_split() {
        assert_eq!(copy("\"to\" from 'f'").target, "\"to\"");
        assert_eq!(copy("tofu from 'f'").target, "tofu");
    }

    #[test]
    fn copy_reads_file_names_and_keywords_as_psql_does() {
        assert_eq!(copy("t from 'it''s a file.csv'").file, CopyFile::Path("it's a file.csv".into()));
        assert_eq!(copy("t from 'a;b' with (format csv);").options, "with (format csv)");
        let c = copy("\"a (b)\"(x, \"y z\")from'f' csv header");
        assert_eq!((c.target.as_str(), c.file, c.options.as_str()), ("\"a (b)\"(x, \"y z\")", CopyFile::Path("f".into()), "csv header"));
        assert_eq!(copy("(select 1)to stdout").direction, CopyDirection::To);
        assert_eq!(copy("\"t\"from 'f'").target, "\"t\"");
        assert_eq!(copy("t from 'program'").file, CopyFile::Path("program".into()));
        let e = parse_copy("t from program 'gunzip < x.gz'").unwrap_err();
        assert!(e.contains("program is not supported"), "{e}");
        assert!(parse_copy("t to PROGRAM 'cat'").is_err());
    }

    #[test]
    fn dump_takes_a_file_then_tables_and_flags_anywhere() {
        let d = parse_dump("out.sql.gz --data-only a public.b --rows-per-insert 10 -o").unwrap();
        assert_eq!(d.path.as_deref(), Some("out.sql.gz"));
        assert_eq!(d.tables, ["a", "public.b"]);
        assert!(d.data_only && !d.schema_only && d.overwrite);
        assert_eq!(d.rows_per_insert, Some(10));
        assert_eq!(parse_dump("").unwrap(), DumpArgs::default());
    }

    #[test]
    fn dump_rejects_contradictions() {
        assert!(parse_dump("--schema-only --data-only").is_err());
        assert!(parse_dump("--rows-per-insert 0").is_err());
        assert!(parse_dump("--rows-per-insert").is_err());
        assert!(parse_dump("--bogus").is_err());
    }
}
