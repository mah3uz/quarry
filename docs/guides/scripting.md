---
title: 'Scripts, exports and pipes'
description: 'Run SQL non-interactively, choose an output format, use exit codes, and export results.'
---

# Scripts, exports and pipes

quarry works well in scripts and pipelines. It runs **non-interactively** whenever you give it
`-e`, `-f`, or input on stdin.

```sh
quarry app.db -e "select * from users" -F csv > users.csv
quarry postgres://me@localhost/app -f migration.sql
cat report.sql | quarry mysql://root@127.0.0.1/shop
```

## Where the SQL comes from

| Option | Runs |
|---|---|
| `-e "sql"` | That SQL. Repeat `-e` to run several, in order. |
| `-f file.sql` | Every statement in the file, after any `-e`. |
| stdin | Everything piped in. Only read when there is no `-e` or `-f`. |

A single `-e` can hold several statements separated by `;`. It can also be one special command,
such as `-e "\dt"` or `-e "describe users"`.

In a file or on stdin, lines that start with `\` (or `.` on SQLite), and `delimiter` lines, are run
as special commands when they appear between statements. Everything else is sent to the server as
SQL. Word forms such as `use db` are sent as SQL there too. A `\q` stops the script. `\i file` in the
REPL runs a file the same way.

On Postgres, `\set ON_ERROR_STOP on` at the top of a psql script is accepted (quarry stops at the
first error anyway), and `\set ON_ERROR_STOP off` makes the script carry on after a failing
statement from there to its end, like `--continue-on-error`. `\unset ON_ERROR_STOP` does the same
as `off`, as in psql. Other psql variables (`ECHO`, `QUIET`, `VERBOSITY`, and so on) are accepted and
ignored; quarry does not substitute `:name`.

Results of statements that return rows (a `SELECT` in the script) are printed as they are for `-e`.
Other statements run silently, and the script ends with one summary line: statements, rows, how it
was committed. Without a terminal on stderr, a script that succeeds prints no summary.

## Importing dumps

`-f`, stdin and `\i` all load dumps from `pg_dump`, `mysqldump`, `mariadb-dump`, `sqlite3 .dump`
and quarry's own dumps, including Postgres `COPY … FROM stdin` blocks. In the TUI, the
[Import dialog](/guides/tui#import-export-and-dump) does the same with the same options:

```sh
quarry postgres://me@localhost/app -f app.sql.gz
zstd -dc shop.sql.zst | quarry mysql://root@127.0.0.1/shop
```

**Writing a dump.** `quarry --dump shop.sql.gz` writes a SQL script of the database, and `\dump`
does the same in the REPL. A name ending in `.gz` or `.zst` compresses it. `--dump-table`
(repeatable), `--schema-only`, `--data-only` and `--rows-per-insert N` choose what goes in, and an
existing file is replaced only with `--overwrite`. See [Command-line options](/reference/cli) and
the [TUI](/guides/tui#import-export-and-dump) for the Dump dialog.

**Compressed files.** gzip, zstd and tar archives (`.tar`, `.tar.gz`, `.tar.zst`) holding one
`.sql` file are recognised by their content, not their name. A `pg_dump` custom-format archive is
refused with a pointer to `pg_restore`.

**Transactions.** By default a file runs in one transaction on Postgres and SQLite, so a failure
leaves the database as it was. A script that has its own `BEGIN`/`COMMIT`, or a statement that
can't run in a transaction (`VACUUM`, `CREATE INDEX CONCURRENTLY`, `CREATE DATABASE`), runs each
statement on its own instead, and the summary says why. A script piped on stdin is first
copied to a private temporary file in `$TMPDIR` (`/tmp` by default, which is often RAM-backed;
shown as "Reading stdin…" when it takes a moment, and removed when quarry exits, however it
exits), and if that disk is nearly full quarry stops with a message instead of filling it. The
copy is then checked and run exactly like `-f`, so it gets the same
transaction and the same speed: 20,000 piped `INSERT`s into Postgres take about as long as with
`-f`, instead of a disk flush per statement. Pass `--no-transaction` to stream stdin as it arrives
instead, without the copy; `-f FILE` also avoids it, and `TMPDIR` points it at a bigger disk. MySQL can't roll back DDL: quarry turns autocommit
off and commits at each DDL statement and at the end.

| Option | Commits |
|---|---|
| (none) | As above |
| `-1`, `--single-transaction` | Once, at the end. Refused up front when the script can't run in one transaction. |
| `--transaction-size N` | Every `N` statements |
| `--no-transaction` | After every statement |

**Stop or continue.** The first failing statement stops the import and rolls back what isn't
committed. The error shows the file and line, the statement, and what state the database is in.
`--continue-on-error` skips failing statements instead (each one in its own savepoint on Postgres)
and counts them; the exit status is still 1.

**Resuming.** When some of the work was committed before the failure, the message says where to
pick up: fix the problem and run the same file with `--from-line N`, which skips the statements
before line `N`.

**Dry run.** `--dry-run` reads the whole file and prints how many statements of each kind it holds
(`120 INSERT · 14 CREATE · …`) and how it would be committed. Nothing is sent to the server.

In the REPL, `\i` takes the same options before the file name (`\i -1 --dry-run dump.sql.gz`),
shows a progress bar, and asks once before a file with destructive statements, listing the first
few. Ctrl-C cancels the running statement and rolls back.

## Output

| Situation | Format |
|---|---|
| You pass `-F` / `--format` | That format |
| stdout is a pipe or a file | TSV, with a header row |
| stdout is a terminal | Your configured `table_format` (a rounded table by default) |

```sh
quarry app.db -e "select id, email from users limit 2"
```

```
id	email
1	user1@example.com
2	user2@example.com
```

The machine formats, `csv`, `tsv`, `json`, `jsonl`, `html`, `sql-insert` and `sql-update`, print
only the data. The table formats also print a status line such as `3 rows`. See
[Output formats](/reference/output-formats) for all of them.

The machine formats are written as the server sends the rows, so a result of any size uses little
memory and `quarry … | head` stops the query early. The table formats need the whole result first,
to size their columns.

In a script, quarry doesn't page, truncate long values, switch to vertical layout, ask before large
results, or ask for confirmation before destructive statements. Colour is off when stdout isn't a
terminal; `--no-color` or `NO_COLOR=1` turns it off everywhere.

## Errors and exit codes

- A failing statement stops the script and quarry **exits with status 1**. Errors go to stderr.
  In a file run in one transaction (the default), the statements before it are rolled back too.
- A failing special command counts the same: an unknown command, `\d` on a table that doesn't
  exist, `\i` on a file that can't be read.
- `--continue-on-error` keeps going after a failure. The exit status is still 1 if anything failed.
- A connection failure also exits with status 1.
- On success the exit status is 0.

```sh
if ! quarry "$DATABASE_URL" -f migrate.sql; then
  echo "migration failed" >&2
  exit 1
fi
```

Add `-w` (`--no-password`) in automation so quarry never waits for a password prompt.

## From the REPL

You don't need a separate command to save results from an interactive session:

| Command | Does |
|---|---|
| `\export csv out.csv.gz select …` | Writes the complete result of the query to a file, in any format. A name ending in `.gz` or `.zst` is compressed |
| `\dump [file] [table …]` | Writes a SQL script of the database; `.gz` and `.zst` compress |
| `\copy orders to 'orders.csv.gz' with (format csv, header)` | Postgres only: psql's client-side `COPY` between a table (or a `(query)`) and a file; `from` reads gzip and zstd too |
| `\o out.txt` | Sends the **next** result to a file instead of the screen |
| `tee out.txt` | Copies **every** result to a file until `notee`. Appends by default; `tee -o` overwrites. |
| `\| wc -l` | Pipes the next result into a shell command |

Files written by quarry are readable only by you (mode 600).

::: warning
In an interactive session, `\export` still asks before fetching more than `row_limit` rows, and
answering no truncates the export. For very large exports, run the query from a script with `-F`,
or set `row_limit = 0` to turn the question off.
:::

In the TUI, <kbd>Ctrl</kbd>+<kbd>X</kbd>, <kbd>Alt</kbd>+<kbd>D</kbd> and <kbd>Alt</kbd>+<kbd>I</kbd> open dialogs for export, dump and import that run in the
background: see [Import, export and dump](/guides/tui#import-export-and-dump).

## Logging every statement

Set `log_queries = true` in the config and quarry appends one line per statement to
`~/.local/share/quarry/quarry.log`:

```
2026-09-30 12:04:11	0.8 ms	ok	select * from users where id = 1
2026-09-30 12:04:15	1.2 ms	error: no such column: nmae	select nmae from users
```

The fields are tab-separated: time, duration, outcome, and the statement with newlines flattened.
It covers the REPL, `-e` and scripts run with `-f`, stdin or `\i`, but not the TUI. A statement of
a script is logged with `-` for the duration and `script` for the outcome, since the script's
summary has the totals and failures. Statements that look like they contain passwords are left out.

## Related

- [Command-line options](/reference/cli)
- [Output formats](/reference/output-formats)
