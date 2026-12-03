---
title: 'Troubleshooting'
description: 'Fixes for common problems connecting, typing, displaying results and using the TUI.'
---

# Troubleshooting

## Connecting

**`cannot understand '…': expected postgres://, mysql://, sqlite: URL or a SQLite file path`**

quarry didn't recognise the target. Check the scheme (`postgres://`, `mysql://`), or, for a SQLite
file without a usual extension, use `sqlite:path/to/file`.

**`unsupported scheme '…'`**

Only PostgreSQL, MySQL / MariaDB and SQLite URLs are supported.

**It connects to PostgreSQL when I meant MySQL**

With only flags, quarry assumes PostgreSQL unless the port is 3306 or the socket path contains
`mysql`. Add `--backend mysql`, or use a `mysql://` URL.

**The password is wrong, but I set it in `~/.pgpass`**

A `PGPASSWORD` in your environment is used first. Also check the file's permissions: quarry ignores
`~/.pgpass` if it's readable by others (`chmod 600 ~/.pgpass`). For socket connections the host to
match is `localhost`.

**My script hangs**

It's probably waiting for a password. Add `-w` so it fails instead, and provide the password with
`~/.pgpass`, `~/.my.cnf` or an environment variable.

**``cannot run `ssh` (is OpenSSH installed?)``**

SSH tunnels use the system `ssh` binary. Install OpenSSH, and check that `ssh bastion.example.com`
works on its own first.

**TLS certificate errors with `verify-full` through an SSH tunnel**

Through a tunnel quarry connects to `127.0.0.1`, so the host name check fails. Use `verify-ca`
instead. See [TLS and SSH tunnels](/advanced/tls-ssh).

## Typing and running

**<kbd>Enter</kbd> adds a new line instead of running**

In multi-line mode a statement runs only once it ends with `;` (or `\G`). Type the `;`, press
<kbd>Alt</kbd>+<kbd>Enter</kbd> to run it anyway, or press <kbd>F3</kbd> to turn multi-line mode off.

**Completion doesn't suggest my new table**

The list is loaded when you connect and reloaded after `CREATE`, `ALTER` and `DROP` you run
yourself. If someone else changed the schema, run `\refresh`.

**Completion doesn't offer columns after `SELECT`**

Columns come from the tables in the statement. Write the `FROM` part first, or use an alias:
`select * from users u where u.` lists the columns of `users`.

**`Read-only mode: statement refused`**

The connection is read-only (`--readonly`, `readonly = true`, or `\readonly on`). Run
`\readonly off` if you really mean to write.

## Output

**Results open in `less` and I don't want that**

`\nopager` for this session, or `enable_pager = false` in the config.

**Long values end with `…`**

They're cut at `max_field_width` (500). Set `max_field_width = 0` for no limit, or use `\G` or a
machine format such as `\T json`.

**My result turned into one block per row**

That's vertical output: the table was wider than the terminal. `\x off` (or `expanded = "off"` in
the config) keeps the table; the pager then scrolls it sideways. See
[Vertical output](/reference/output-formats#vertical-output).

**`The result has more than 1000 rows. Fetch and show all of them?`**

That's `row_limit`. Answer `y`, raise it in the config, pass `--row-limit 0`, or add a `LIMIT`.

**The output in my script has no colours, or looks like TSV**

When stdout isn't a terminal quarry prints TSV without colour. Pass `-F` to choose a format.

**I see boxes or question marks where icons should be**

quarry uses Nerd Font icons unless it can tell they aren't there, which it can't always: a Nerd Font
may be installed but not the one your terminal uses, or you may be connected over SSH. Set your
terminal to a [Nerd Font](https://www.nerdfonts.com), or set `icons = "unicode"` in the config (or
`"ascii"` if symbols are missing too). `--icons unicode`
tries it for one run.

**Characters look broken or boxes don't line up**

Use a terminal font with box-drawing characters (most monospace fonts have them), or do without
them: `icons = "ascii"` for everything quarry draws, and `table_format = "ascii"` (or `\T ascii`)
for result tables.

**Colours look wrong**

Your terminal may not report 24-bit colour. Try `COLORTERM=truecolor quarry …`, or the `ansi`
theme, which uses your terminal's own palette.

## Importing and dumping

**`is a pg_dump custom-format archive; restore it with pg_restore`**

`pg_dump -Fc` writes a binary archive, not SQL. Load it with `pg_restore -d dbname file`, or make a
SQL file with `pg_restore -f out.sql file` and import that.

**`line N is not valid UTF-8; convert the file first`**

quarry reads SQL files as UTF-8. Convert the file, for example
`iconv -f latin1 -t utf-8 old.sql > new.sql`, and import that.

**A MySQL import failed, but some tables are there**

MySQL can't roll back `CREATE`, `ALTER` or `DROP`. quarry lists what was created; drop it, or fix the
statement and resume with `--from-line N`. See [Importing dumps](/guides/scripting#importing-dumps).

**`is nearly full after copying …` when piping a script**

quarry first copies piped input to a temporary file in `$TMPDIR`, which is often RAM-backed. Run the
file with `-f FILE`, point `TMPDIR` at a bigger disk, or pass `--no-transaction` to stream it without
the copy.

## The TUI

**<kbd>Ctrl</kbd>+<kbd>Y</kbd> undoes my undo instead of opening themes**

In the editor <kbd>Ctrl</kbd>+<kbd>Y</kbd> is redo. Press <kbd>Esc</kbd> to leave the editor
first, or use *Switch theme…* in the palette.

**A key I set under `[keys]` does nothing**

Look at the notices when the TUI starts: a misspelt action or key, or a key already taken by another
of your bindings, is reported there. Two keys are also limited on purpose: a plain character (like
`?`) doesn't fire while you're typing in a text field, and the editor keeps its own shortcuts
(<kbd>Ctrl</kbd>+<kbd>C</kbd>, <kbd>V</kbd>, <kbd>Z</kbd>, …) while it has focus. <kbd>F1</kbd>
shows the keys that are actually in effect. See
[When keys collide](/advanced/keybindings#when-keys-collide).

**An action lost its key after I changed `[keys]`**

You bound its key to another action, which wins. Give it a new key under `[keys]`; the start-up
notice names it.

**Completion doesn't know the tables of another MySQL database**

Databases other than the current one load when you open them in the explorer, or when you type
`thatdb.` in the editor. A [query console](/guides/tui#query-consoles-for-a-database) for that
database (<kbd>c</kbd> in the explorer) completes its names without the prefix.

**I opened a saved connection again and it went to the open one**

That's on purpose: one saved connection is open once. Open a
[query console](/guides/tui#query-consoles-for-a-database) or a new tab (<kbd>Ctrl</kbd>+<kbd>T</kbd>)
to work on it in parallel.

**My theme setting in the config is ignored in the TUI**

A theme you picked in the TUI is remembered in `~/.local/share/quarry/ui-state.toml` and wins.
Delete that file, or pick the theme again in the TUI.

**The query stopped at 200,000 rows**

That's the TUI's limit. Use a `LIMIT` or `WHERE`, or export with `\export` in the REPL or with
`-e … -F csv` in a script.

**"Editing needs a primary key on this table"**

Table editing identifies rows by primary key. Use an `UPDATE` in a query tab instead.

**`\theme` in the editor says it's only available in the CLI**

Commands that change the REPL session (`\theme`, `\x`, `\T`, …) don't apply in the TUI. The
database-describing ones (`\dt`, `\d`, `\l`, …) do.

## Still stuck?

Run with a fresh configuration to rule out a setting:

```sh
QUARRY_CONFIG_DIR=$(mktemp -d) QUARRY_DATA_DIR=$(mktemp -d) quarry …
```
