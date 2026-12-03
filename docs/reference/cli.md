---
title: 'Command-line options'
description: 'Every quarry command-line flag.'
---

# Command-line options

```
quarry [OPTIONS] [TARGET] [EXTRA]
```

`TARGET` is a URL, a saved connection name, a SQLite file, or a database name. See
[Connecting](/guides/connecting) for how it's interpreted. `EXTRA` is a database name when `TARGET`
is a URL without one, or the user in the pgcli-style `quarry dbname user`.

## Connection

| Option | Short | Meaning |
|---|---|---|
| `--host HOST` | `-h` | Host |
| `--port PORT` | `-p`, `-P` | Port |
| `--user USER` | `-u`, `-U` | User. Also `--username`. |
| `--database DB` | `-d`, `-D` | Database. Also `--dbname`. |
| `--socket PATH` | `-S` | Unix socket |
| `--backend NAME` | | `postgres` (`pg`, `postgresql`), `mysql` (`mariadb`, `my`) or `sqlite` (`sqlite3`, `lite`), for connecting with flags only |
| `--password` | `-W` | Always ask for a password before connecting |
| `--no-password` | `-w` | Never ask for a password |
| `--readonly` | `-r` | Refuse statements that change data or schema. See [read-only mode](/guides/safety#read-only-mode). |
| `--init-command SQL` | | Run SQL right after connecting. Repeatable. |

## TLS and SSH

| Option | Meaning |
|---|---|
| `--ssl-mode MODE` | `disable`, `prefer` (default), `require`, `verify-ca`, `verify-full` |
| `--ssl-ca FILE` | CA certificate to trust (PEM) |
| `--ssl-cert FILE` | Client certificate (PEM) |
| `--ssl-key FILE` | Client key (PEM) |
| `--ssh [USER@]HOST[:PORT]` | Tunnel through SSH |
| `--ssh-key FILE` | SSH private key |

See [TLS and SSH tunnels](/advanced/tls-ssh).

## Running SQL

| Option | Short | Meaning |
|---|---|---|
| `--execute SQL` | `-e` | Run SQL (or one special command) and exit. Repeatable. |
| `--file FILE` | `-f` | Run the SQL in a file and exit. The file can be gzip or zstd compressed, or a tar archive holding one `.sql` file. |
| `--format FORMAT` | `-F` | Output format: `rounded`, `psql`, `csv`, `tsv`, `json`, `markdown`, … See [Output formats](/reference/output-formats). |
| `--continue-on-error` | | Keep going after a failing statement |
| `--dump FILE` | | Write a SQL script of the database to `FILE` and exit; `-` is stdout (never compressed), `.gz` and `.zst` compress. Refuses to replace an existing file unless `--overwrite` is given. Silent on success unless stderr is a terminal; exits non-zero on failure |
| `--overwrite` | | With `--dump`, replace `FILE` if it exists |
| `--dump-table TABLE` | | With `--dump`, dump only this table. Repeatable |
| `--schema-only` | | With `--dump`, write no rows |
| `--data-only` | | With `--dump`, write no schema |
| `--rows-per-insert N` | | With `--dump`, rows per `INSERT` statement (default 500) |
| `--single-transaction` | `-1` | Run the `-f` or stdin script in one transaction (piped stdin is spooled to a temporary file first, so it is checked and run like `-f`). quarry refuses to start when the script can't run in one: it has its own `BEGIN`/`COMMIT`, or, on MySQL, DDL. |
| `--transaction-size N` | | Commit the `-f` or stdin script every `N` statements |
| `--no-transaction` | | Let each statement of the `-f` or stdin script commit on its own. Stdin is then streamed as it arrives, not copied to a temporary file first |
| `--dry-run` | | Read the `-f` or stdin script and count its statements by type, without running any |
| `--from-line N` | | Skip the script's statements before input line `N`, to resume where a failed run stopped |

The five import options apply only to a script given with `-f` or piped on stdin; quarry refuses them
otherwise. The three transaction options exclude each other. See
[Importing dumps](/guides/scripting#importing-dumps).

See [Scripts, exports and pipes](/guides/scripting).

## Interface

| Option | Short | Meaning |
|---|---|---|
| `--tui` | `-T` | Open the full-screen TUI. Ignored in scripts. |
| `--theme NAME` | | Colour theme for this run |
| `--prompt FORMAT` | | Prompt format for this session. See [the prompt](/advanced/customising#the-prompt). |
| `--icons SET` | | `auto`, `nerd`, `unicode` or `ascii` for this run. See [icons](/advanced/customising#icons). |
| `--no-color` | | No colour |
| `--less-chatty` | | Skip the banner and the goodbye message |
| `--row-limit N` | | Ask before showing more than `N` rows. `0` never asks. |

## Configuration and connections

| Option | Short | Meaning |
|---|---|---|
| `--config FILE` | | Use this config file instead of `~/.config/quarry/config.toml`. Favourites and themes are then read from next to it. |
| `--list` | `-l` | List saved connections and exit |
| `--save NAME` | | Save this connection under `NAME`. See [Saved connections](/advanced/saved-connections). |
| `--default-config` | | Print the default config file, every option commented, to start customizing from. See [Configuration file](/reference/config). |
| `--setup-llm` | | Choose how `\llm` reaches a model, test it and save it. See [Asking a model for SQL](/guides/ai). |
| `--completions SHELL` | | Print the tab-completion script for `bash`, `zsh`, `fish`, `elvish` or `powershell`. See [Shell completion](/start/installation#shell-completion). |

## Help

| Option | Short | Meaning |
|---|---|---|
| `--help` | | Show help. (`-h` is the host.) |
| `--version` | `-V` | Show the version |

## Exit status

| Status | When |
|---|---|
| `0` | Everything ran |
| `1` | A statement or a special command failed, or quarry couldn't connect |
| `2` | The command-line options were invalid |
