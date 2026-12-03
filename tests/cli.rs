use std::io::Write;
use std::process::{Command, Output, Stdio};

fn quarry(args: &[&str], stdin: Option<&str>) -> Output {
    quarry_bytes(args, stdin.map(str::as_bytes))
}

fn quarry_bytes(args: &[&str], stdin: Option<&[u8]>) -> Output {
    let dir = std::env::temp_dir().join(format!("quarry-cli-test-{}", std::process::id()));
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_quarry"));
    cmd.args(args)
        .env("QUARRY_CONFIG_DIR", dir.join("config"))
        .env("QUARRY_DATA_DIR", dir.join("data"))
        .env("NO_COLOR", "1")
        .env_remove("PAGER")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn quarry");
    if let Some(input) = stdin {
        child.stdin.take().unwrap().write_all(input).unwrap();
    } else {
        drop(child.stdin.take());
    }
    child.wait_with_output().unwrap()
}

/// Like `quarry`, but with its own config and data dirs so tests can write config without colliding.
fn quarry_in(dir: &std::path::Path, args: &[&str], stdin: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_quarry"))
        .args(args)
        .env("QUARRY_CONFIG_DIR", dir.join("config"))
        .env("QUARRY_DATA_DIR", dir.join("data"))
        .env("NO_COLOR", "1")
        .env_remove("PAGER")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn quarry");
    child.stdin.take().unwrap().write_all(stdin.as_bytes()).unwrap();
    child.wait_with_output().unwrap()
}

fn test_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("quarry-cli-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("config")).unwrap();
    dir
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn fixture(name: &str) -> String {
    format!("{}/tests/fixtures/dumps/{name}", env!("CARGO_MANIFEST_DIR"))
}

/// A fresh `quarry_test_*` database on the server at `url`, and its URL.
fn server_db(url: &str, name: &str) -> String {
    let o = quarry(&[url, "-e", &format!("DROP DATABASE IF EXISTS {name}"), "-e", &format!("CREATE DATABASE {name}")], None);
    assert!(o.status.success(), "{}", stderr(&o));
    let base = url.trim_end_matches('/');
    let base = if base.matches('/').count() > 2 { base.rsplit_once('/').unwrap().0 } else { base };
    format!("{base}/{name}")
}

fn temp_db(name: &str) -> String {
    let p = std::env::temp_dir().join(format!("quarry-cli-{}-{name}.db", std::process::id()));
    let _ = std::fs::remove_file(&p);
    p.display().to_string()
}

#[test]
fn batch_execute_prints_tsv_with_header() {
    let o = quarry(&[":memory:", "-e", "select 1 as a, 'x' as b"], None);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(stdout(&o), "a\tb\n1\tx\n");
}

#[test]
fn format_flag_switches_output() {
    let o = quarry(&[":memory:", "-F", "csv", "-e", "select 'a,b' as v"], None);
    assert_eq!(stdout(&o), "v\n\"a,b\"\n");
    let o = quarry(&[":memory:", "-F", "json", "-e", "select 1 as n, null as z"], None);
    let v: serde_json::Value = serde_json::from_str(&stdout(&o)).unwrap();
    assert_eq!(v, serde_json::json!([{"n": 1, "z": null}]), "numbers stay numbers and NULL stays null");
}

#[test]
fn scripts_from_stdin_run_every_statement_and_persist() {
    let db = temp_db("script");
    let script = "create table t (id integer primary key, name text);\ninsert into t (name) values ('a'), ('b');\nselect count(*) as n from t;\n";
    let o = quarry(&[&db], Some(script));
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(stdout(&o).ends_with("n\n2\n"), "{}", stdout(&o));
    let o = quarry(&[&db, "-e", "select name from t order by id"], None);
    assert_eq!(stdout(&o), "name\na\nb\n");
}

#[test]
fn errors_fail_the_process_and_stop_the_script() {
    let db = temp_db("err");
    let o = quarry(&[&db], Some("create table x (a int);\nselect * from missing;\ninsert into x values (1);\n"));
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("missing"));
    let o = quarry(&[&db, "-e", "select count(*) from x"], None);
    assert!(
        stderr(&o).contains("no such table"),
        "piped stdin is spooled and runs in one transaction like -f, so the failure rolled back the create table too: {}",
        stdout(&o)
    );

    let db = temp_db("err-no-tx");
    let o = quarry(&[&db, "--no-transaction"], Some("create table x (a int);\nselect * from missing;\ninsert into x values (1);\n"));
    assert!(!o.status.success());
    let o = quarry(&[&db, "-e", "select count(*) from x"], None);
    assert!(stdout(&o).ends_with("0\n"), "--no-transaction runs each statement as it arrives, and the one after the error must not run: {}", stdout(&o));

    let dir = test_dir("err-file");
    let db = temp_db("err-file");
    let file = dir.join("s.sql");
    std::fs::write(&file, "create table x (a int);\nselect * from missing;\ninsert into x values (1);\n").unwrap();
    let o = quarry(&[&db, "-f", file.to_str().unwrap()], None);
    let err = stderr(&o);
    assert!(!o.status.success() && err.contains("missing") && err.contains("s.sql:2"), "{err}");
    let o = quarry(&[&db, "-e", "select count(*) from x"], None);
    assert!(
        stderr(&o).contains("no such table"),
        "a file runs in one transaction, so the failure rolled back the create table too: {}",
        stdout(&o)
    );
}

#[test]
fn readonly_refuses_writes_but_allows_reads() {
    let db = temp_db("ro");
    quarry(&[&db, "-e", "create table t (a int)"], None);
    let o = quarry(&[&db, "--readonly", "-e", "insert into t values (1)"], None);
    assert!(!o.status.success());
    let o = quarry(&[&db, "--readonly", "-e", "select count(*) from t"], None);
    assert!(o.status.success());
}

#[test]
fn special_commands_work_in_scripts() {
    let db = temp_db("special");
    let o = quarry(&[&db], Some("create table users (id integer primary key);\n.tables\n"));
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(stdout(&o).contains("users"), "{}", stdout(&o));
}

#[test]
fn bad_target_is_a_clear_error() {
    let o = quarry(&["oracle://nope", "-e", "select 1"], None);
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("unsupported scheme"));
}

// macOS included: the README documents `~/.config/quarry` and `~/.local/share/quarry`, not
// `~/Library/Application Support`.
#[cfg(unix)]
#[test]
fn config_and_data_follow_xdg_on_every_unix() {
    let home = std::env::temp_dir().join(format!("quarry-cli-xdg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let run = |xdg: Option<(&std::path::Path, &std::path::Path)>| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_quarry"));
        cmd.args([":memory:", "-e", "select 1"])
            .env("HOME", &home)
            .env_remove("QUARRY_CONFIG_DIR")
            .env_remove("QUARRY_DATA_DIR")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_DATA_HOME");
        if let Some((config, data)) = xdg {
            cmd.env("XDG_CONFIG_HOME", config).env("XDG_DATA_HOME", data);
        }
        assert!(cmd.output().unwrap().status.success());
    };
    let enable_query_log = |config: &std::path::Path| {
        let text = std::fs::read_to_string(config).unwrap();
        std::fs::write(config, text.replace("log_queries = false", "log_queries = true")).unwrap();
    };

    run(None);
    enable_query_log(&home.join(".config/quarry/config.toml"));
    run(None);
    assert!(home.join(".local/share/quarry/quarry.log").exists());

    let (config, data) = (home.join("xdg-config"), home.join("xdg-data"));
    run(Some((&config, &data)));
    enable_query_log(&config.join("quarry/config.toml"));
    run(Some((&config, &data)));
    assert!(data.join("quarry/quarry.log").exists());
    let _ = std::fs::remove_dir_all(&home);
}

fn server(env: &str, default: &str) -> Option<String> {
    let url = std::env::var(env).unwrap_or_else(|_| default.to_string());
    let o = quarry(&[&url, "-e", "select 1"], None);
    if o.status.success() {
        Some(url)
    } else {
        eprintln!("SKIP: {url} unreachable: {}", String::from_utf8_lossy(&o.stderr));
        None
    }
}

/// A throwaway sshd on a loopback port, and an `ssh` on PATH that trusts only its host key.
#[cfg(unix)]
struct TestSshd {
    child: std::process::Child,
    dir: std::path::PathBuf,
    port: u16,
}

#[cfg(unix)]
impl TestSshd {
    fn start(name: &str) -> Option<TestSshd> {
        let tool = |t: &str| which::which(t).map_err(|_| eprintln!("SKIP: {t} not installed")).ok();
        let (sshd, ssh, keygen) = (tool("sshd")?, tool("ssh")?, tool("ssh-keygen")?);
        let dir = test_dir(name);
        let path = |f: &str| dir.join(f).display().to_string();
        for key in ["host_key", "client_key"] {
            let made = Command::new(&keygen).args(["-q", "-t", "ed25519", "-N", "", "-f", &path(key)]).status().unwrap();
            assert!(made.success());
        }
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let host_key = std::fs::read_to_string(dir.join("host_key.pub")).unwrap();
        let host_key: Vec<&str> = host_key.split_whitespace().take(2).collect();
        std::fs::write(dir.join("known_hosts"), format!("[127.0.0.1]:{port} {}\n", host_key.join(" "))).unwrap();
        std::fs::write(
            dir.join("sshd_config"),
            format!(
                "Port {port}\nListenAddress 127.0.0.1\nHostKey {}\nAuthorizedKeysFile {}\nPidFile none\n\
                 StrictModes no\nUsePAM no\nPasswordAuthentication no\nKbdInteractiveAuthentication no\n",
                path("host_key"),
                path("client_key.pub")
            ),
        )
        .unwrap();
        std::fs::write(
            dir.join("ssh_config"),
            format!(
                "Host *\n  UserKnownHostsFile {}\n  GlobalKnownHostsFile /dev/null\n  StrictHostKeyChecking yes\n  \
                 IdentitiesOnly yes\n  IdentityAgent none\n",
                path("known_hosts")
            ),
        )
        .unwrap();
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        let shim = format!("#!/bin/sh\nexec {} -F {} \"$@\"\n", ssh.display(), path("ssh_config"));
        std::fs::write(dir.join("bin/ssh"), shim).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.join("bin/ssh"), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let child = Command::new(sshd)
            .args(["-D", "-e", "-f", &path("sshd_config")])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut server = TestSshd { child, dir, port };
        for _ in 0..50 {
            if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
                return Some(server);
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        server.stop();
        eprintln!("SKIP: sshd did not start");
        None
    }

    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    fn quarry(&self, url: &str, sql: &str) -> Output {
        let user = String::from_utf8(Command::new("id").arg("-un").output().unwrap().stdout).unwrap();
        let path = format!("{}:{}", self.dir.join("bin").display(), std::env::var("PATH").unwrap_or_default());
        Command::new(env!("CARGO_BIN_EXE_quarry"))
            .args([url, "--ssh", &format!("{}@127.0.0.1:{}", user.trim(), self.port)])
            .arg("--ssh-key")
            .arg(self.dir.join("client_key"))
            .args(["-e", sql])
            .env("PATH", path)
            .env("QUARRY_CONFIG_DIR", self.dir.join("config"))
            .env("QUARRY_DATA_DIR", self.dir.join("data"))
            .env("NO_COLOR", "1")
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }
}

#[cfg(unix)]
impl Drop for TestSshd {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(unix)]
#[test]
fn queries_travel_through_an_ssh_tunnel() {
    let servers = [
        server("QUARRY_TEST_PG", "postgres://postgres@127.0.0.1:5432/postgres"),
        server("QUARRY_TEST_MYSQL", "mysql://root@127.0.0.1:3306"),
    ];
    if servers.iter().all(Option::is_none) {
        return;
    }
    let Some(mut sshd) = TestSshd::start("ssh-tunnel") else { return };
    for url in servers.iter().flatten() {
        let o = sshd.quarry(url, "select 42 as answer");
        assert!(o.status.success(), "{url}: {}", String::from_utf8_lossy(&o.stderr));
        assert_eq!(stdout(&o), "answer\n42\n");
    }
    sshd.stop();
    for url in servers.iter().flatten() {
        let o = sshd.quarry(url, "select 42 as answer");
        let err = String::from_utf8_lossy(&o.stderr).into_owned();
        assert!(!o.status.success() && err.contains("SSH tunnel"), "without the SSH server there is no other way in: {err}");
    }
}

#[test]
fn postgres_batch_roundtrip() {
    let Some(url) = server("QUARRY_TEST_PG", "postgres://postgres@127.0.0.1:5432/postgres") else { return };
    let o = quarry(&[&url, "-e", "select 42::int as answer, 'x'::text as t, null::int as n"], None);
    assert_eq!(stdout(&o), "answer\tt\tn\n42\tx\tNULL\n", "TSV prints NULL like mysql -B");
}

#[test]
fn mysql_batch_roundtrip() {
    let Some(url) = server("QUARRY_TEST_MYSQL", "mysql://root@127.0.0.1:3306") else { return };
    let o = quarry(&[&url, "-F", "json", "-e", "select 42 as answer, 'x' as t"], None);
    let v: serde_json::Value = serde_json::from_str(&stdout(&o)).unwrap();
    assert_eq!(v, serde_json::json!([{"answer": 42, "t": "x"}]));
}

#[test]
fn mysqldump_scripts_keep_their_conditional_statements() {
    let Some(url) = server("QUARRY_TEST_MYSQL", "mysql://root@127.0.0.1:3306") else { return };
    let db = "quarry_test_conditional";
    let base = url.trim_end_matches('/');
    quarry(&[&url, "-e", &format!("DROP DATABASE IF EXISTS {db}"), "-e", &format!("CREATE DATABASE {db}")], None);
    let target = format!("{base}/{db}");
    // A table that references one created later loads only if FOREIGN_KEY_CHECKS=0 reached the server.
    let early_fk = "/*!40014 SET FOREIGN_KEY_CHECKS=0 */;\nCREATE TABLE a_child (id int, p int, FOREIGN KEY (p) REFERENCES z_parent(id));\nCREATE TABLE z_parent (id int PRIMARY KEY);\n";
    let o = quarry(&[&target], Some(early_fk));
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let fixture = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/dumps/mysql84.sql")).unwrap();
    let text: String = fixture.split_inclusive(|&b| b == b'\n').filter_map(|l| std::str::from_utf8(l).ok()).collect();
    let o = quarry(&[&target], Some(&text));
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let q = "SELECT (SELECT COUNT(*) FROM information_schema.VIEWS WHERE TABLE_SCHEMA = DATABASE()), \
             (SELECT COUNT(*) FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = DATABASE()), \
             (SELECT COUNT(*) FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA = DATABASE())";
    let o = quarry(&[&target, "-F", "csv", "-e", q], None);
    assert_eq!(stdout(&o).lines().nth(1), Some("1,1,1"), "view, trigger and procedure are created");
    quarry(&[&url, "-e", &format!("DROP DATABASE {db}")], None);
}

#[test]
fn backslash_c_opens_saved_connections_by_name() {
    let dir = test_dir("saved-c");
    let other = dir.join("other.db");
    quarry(&[other.to_str().unwrap(), "-e", "create table t (name text)", "-e", "insert into t values ('from other')"], None);
    std::fs::write(dir.join("config/config.toml"), format!("[connections.other]\nurl = \"{}\"\n", other.display())).unwrap();

    let o = quarry_in(&dir, &[dir.join("main.db").to_str().unwrap()], "\\c other\nselect name from t;\n");
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(stdout(&o).contains("from other"), "\\c should switch to the saved connection: {}", stdout(&o));
}

#[test]
fn include_runs_special_commands_like_a_script_file() {
    let dir = test_dir("include");
    let script = dir.join("inc.sql");
    std::fs::write(&script, "create table included (id integer);\n\\dt\n").unwrap();
    let include = format!("\\i {}", script.display());
    let o = quarry_in(&dir, &[dir.join("a.db").to_str().unwrap(), "-e", &include], "");
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(stdout(&o).contains("included"), "\\dt inside the file should list the new table: {}", stdout(&o));
}

#[test]
fn ir_resolves_beside_the_script_that_contains_it() {
    let dir = test_dir("ir");
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    std::fs::write(dir.join("sub/outer.sql"), "\\ir inner.sql\n").unwrap();
    std::fs::write(dir.join("sub/inner.sql"), "create table beside (id integer);\n").unwrap();
    let db = dir.join("a.db");
    let outer = dir.join("sub/outer.sql");
    let o = quarry_in(&dir, &[db.to_str().unwrap(), "-f", outer.to_str().unwrap()], "");
    assert!(o.status.success(), "{}", stderr(&o));
    let o = quarry_in(&dir, &[db.to_str().unwrap(), "-e", "\\dt"], "");
    assert!(stdout(&o).contains("beside"), "\\ir inner.sql must find sub/inner.sql, not ./inner.sql: {}", stdout(&o));

    std::fs::write(dir.join("sub/outer.sql"), "\\i inner.sql\n").unwrap();
    let o = quarry_in(&dir, &[temp_db("ir-i").as_str(), "-f", outer.to_str().unwrap()], "");
    assert!(!o.status.success(), "\\i stays relative to the current directory");
}

#[test]
fn log_queries_logs_every_statement_of_a_script() {
    let dir = test_dir("log-script");
    std::fs::write(dir.join("config/config.toml"), "[main]\nlog_queries = true\n").unwrap();
    let file = dir.join("s.sql");
    std::fs::write(&file, "create table logged (id integer);\ninsert into logged values (1);\ninsert into logged values (2);\n").unwrap();
    let o = quarry_in(&dir, &[dir.join("a.db").to_str().unwrap(), "-f", file.to_str().unwrap()], "");
    assert!(o.status.success(), "{}", stderr(&o));
    let log = std::fs::read_to_string(dir.join("data/quarry.log")).unwrap();
    for stmt in ["create table logged", "insert into logged values (1)", "insert into logged values (2)"] {
        assert!(log.contains(stmt), "{stmt} missing from the query log:\n{log}");
    }
    assert_eq!(log.lines().count(), 3, "one line per statement: {log}");
}

#[test]
fn log_queries_gives_each_script_statement_its_own_time_and_status() {
    let dir = test_dir("log-script-status");
    std::fs::write(dir.join("config/config.toml"), "[main]\nlog_queries = true\n").unwrap();
    let file = dir.join("s.sql");
    std::fs::write(&file, "create table logged (id integer primary key);\ninsert into logged values (1);\ninsert into logged values (1);\ninsert into logged values (2);\n").unwrap();
    let o = quarry_in(&dir, &[dir.join("a.db").to_str().unwrap(), "-f", file.to_str().unwrap(), "--no-transaction"], "");
    assert!(!o.status.success());
    let log = std::fs::read_to_string(dir.join("data/quarry.log")).unwrap();
    let fields: Vec<Vec<&str>> = log.lines().map(|l| l.splitn(4, '\t').collect()).collect();
    assert_eq!(fields.len(), 3, "the statement after the failure never ran, so it isn't logged: {log}");
    assert!(fields.iter().all(|f| f[1].ends_with('s') && f[1] != "-"), "a real duration on every line: {log}");
    assert_eq!([fields[0][2], fields[1][2]], ["ok", "ok"]);
    assert!(fields[2][2].starts_with("error: ") && fields[2][3].contains("(1)"), "the failed statement carries its error: {log}");
}

#[test]
fn a_script_prints_server_notices_while_it_runs() {
    let Some(url) = server("QUARRY_TEST_PG", "postgres://postgres@127.0.0.1:5432/postgres") else { return };
    let dir = test_dir("script-notice");
    let file = dir.join("s.sql");
    std::fs::write(&file, "DO $$ BEGIN RAISE NOTICE 'hello %', 1; END $$;\nselect 1;\n").unwrap();
    let o = quarry(&[&url, "-f", file.to_str().unwrap()], None);
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(stderr(&o).contains("NOTICE: hello 1"), "{}", stderr(&o));
}

#[test]
fn a_script_prints_mysql_warnings() {
    let Some(url) = server("QUARRY_TEST_MYSQL", "mysql://root@127.0.0.1:3306") else { return };
    let db = server_db(&url, "quarry_test_cli_warn");
    let dir = test_dir("script-warning");
    let file = dir.join("s.sql");
    std::fs::write(&file, "set session sql_mode = '';\ncreate table w (s varchar(3));\ninsert into w values ('abcdef');\n").unwrap();
    let o = quarry(&[&db, "-f", file.to_str().unwrap()], None);
    drop_databases(&with_database(&url, "mysql"), &["quarry_test_cli_warn"]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(stderr(&o).contains("Warning: Data truncated for column 's' at row 1 (1265)"), "{}", stderr(&o));
}

#[test]
fn a_failed_script_statement_shows_the_servers_detail_and_each_surface_names_its_own_flags() {
    let Some(url) = server("QUARRY_TEST_PG", "postgres://postgres@127.0.0.1:5432/postgres") else { return };
    let db = server_db(&url, "quarry_test_cli_detail");
    let dir = test_dir("script-detail");
    let file = dir.join("s.sql");
    let path = file.to_str().unwrap();
    std::fs::write(&file, "create table d (id int primary key);\ninsert into d values (1);\ninsert into d values (1);\n").unwrap();
    let cli = quarry(&[&db, "-f", path], None);
    let repl = quarry(&[&db, "-e", &format!("\\i {path}")], None);
    drop_databases(&with_database(&url, "postgres"), &["quarry_test_cli_detail"]);
    let (cli, repl) = (stderr(&cli), stderr(&repl));
    assert!(cli.contains("detail: Key (id)=(1) already exists."), "{cli}");
    assert!(cli.contains("use --continue-on-error to skip failing statements"), "{cli}");
    assert!(repl.contains("detail: Key (id)=(1) already exists."), "{repl}");
    assert!(repl.contains("start quarry with --continue-on-error"), "{repl}");
}

#[test]
fn spooled_stdin_leaves_nothing_in_the_temp_dir() {
    let dir = test_dir("spool");
    let tmp = dir.join("tmp");
    std::fs::create_dir_all(&tmp).unwrap();
    for (script, ok) in [("create table s (id integer);\n", true), ("select * from missing;\n", false)] {
        let mut child = Command::new(env!("CARGO_BIN_EXE_quarry"))
            .args([dir.join("a.db").to_str().unwrap()])
            .env("QUARRY_CONFIG_DIR", dir.join("config"))
            .env("QUARRY_DATA_DIR", dir.join("data"))
            .env("TMPDIR", &tmp)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(script.as_bytes()).unwrap();
        let o = child.wait_with_output().unwrap();
        assert_eq!(o.status.success(), ok, "{}", stderr(&o));
        let left: Vec<_> = std::fs::read_dir(&tmp).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert!(left.is_empty(), "the spooled copy of stdin must be removed (ok={ok}): {left:?}");
    }
}

#[test]
fn a_failing_command_fails_the_run_like_failing_sql_does() {
    let dir = test_dir("cmd-exit");
    let o = quarry_in(&dir, &[":memory:", "-e", "\\d nosuchtable"], "");
    assert!(!o.status.success(), "a script must be able to tell that the table is missing");
    let o = quarry_in(&dir, &[":memory:", "-e", "\\nosuchcommand"], "");
    assert!(!o.status.success());
    let o = quarry_in(&dir, &[":memory:", "-e", "\\echo fine"], "");
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));

    let script = "\\d nosuchtable\nselect 'later' as v;\n";
    let o = quarry_in(&dir, &[":memory:"], script);
    assert!(!o.status.success());
    assert!(!stdout(&o).contains("later"), "a failing command stops the script: {}", stdout(&o));
    let o = quarry_in(&dir, &[":memory:", "--continue-on-error"], script);
    assert!(!o.status.success(), "a failure is still reported in the exit status");
    assert!(stdout(&o).contains("later"), "{}", stdout(&o));
}

#[test]
fn a_large_result_is_written_whole_as_it_arrives() {
    let dir = test_dir("stream");
    let sql = "with recursive n(i) as (select 1 union all select i + 1 from n where i < 50000) select i, 'r' || i as label from n";
    for (format, lines) in [("tsv", 50001), ("csv", 50001), ("jsonl", 50000), ("json", 50002)] {
        let o = quarry_in(&dir, &[":memory:", "-F", format, "-e", sql], "");
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let out = stdout(&o);
        assert_eq!(out.lines().count(), lines, "{format}: one header at most, and no row lost between batches");
        assert!(out.lines().rev().take(2).any(|l| l.contains("r50000")), "{format}: {:?}", out.lines().last());
        if format == "json" {
            let rows: Vec<serde_json::Value> = serde_json::from_str(&out).expect("batches joined into one valid array");
            assert_eq!(rows.len(), 50000);
        }
    }
}

#[test]
fn quit_stops_a_script() {
    let dir = test_dir("quit");
    let o = quarry_in(&dir, &[":memory:"], "select 'before' as v;\n\\q\nselect 'after' as v;\n");
    assert!(o.status.success());
    assert!(stdout(&o).contains("before") && !stdout(&o).contains("after"), "{}", stdout(&o));
}

#[test]
fn a_failure_stops_the_rest_of_the_script_unless_asked_to_continue() {
    let dir = test_dir("stop");
    let script = "select * from missing;\n\\echo still running\nselect 'later' as v;\n";
    let o = quarry_in(&dir, &[":memory:"], script);
    assert!(!o.status.success());
    assert!(!stdout(&o).contains("still running") && !stdout(&o).contains("later"), "{}", stdout(&o));

    let o = quarry_in(&dir, &[":memory:", "--continue-on-error"], script);
    assert!(!o.status.success(), "a failure is still reported in the exit status");
    assert!(stdout(&o).contains("still running") && stdout(&o).contains("later"), "{}", stdout(&o));
}

#[cfg(unix)]
#[test]
fn config_warnings_are_shown_not_swallowed() {
    use std::os::unix::fs::PermissionsExt;
    let dir = test_dir("warn");
    let config = dir.join("config/config.toml");
    std::fs::write(&config, "[connections.leaky]\nurl = \"postgres://me:secret@db/app\"\n").unwrap();
    std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o644)).unwrap();
    let o = quarry_in(&dir, &[":memory:", "-e", "select 1"], "");
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("readable by other users") && err.contains("leaky"), "{err}");
}

#[test]
fn save_never_writes_a_password_to_the_config() {
    let dir = test_dir("save");
    let o = quarry_in(&dir, &["postgres://me:s3cret@127.0.0.1:1/app?sslmode=disable", "--save", "leaky", "-w", "-e", "select 1"], "");
    let config = std::fs::read_to_string(dir.join("config/config.toml")).unwrap();
    assert!(config.contains("[connections.leaky]") && config.contains("sslmode=disable"), "{config}");
    assert!(!config.contains("s3cret"), "the password must not be saved: {config}");
    assert!(String::from_utf8_lossy(&o.stderr).contains("password was not saved"));
}

#[test]
fn tab_completion_offers_saved_connections_without_passwords_or_side_effects() {
    let dir = test_dir("complete");
    let config = dir.join("config/config.toml");
    std::fs::write(&config, "[connections.prod]\nurl = \"postgres://deploy:s3cret@db.internal/app\"\nreadonly = true\n").unwrap();
    let complete = |words: &[&str]| {
        let o = Command::new(env!("CARGO_BIN_EXE_quarry"))
            .args(["--", "quarry"])
            .args(words)
            .env("COMPLETE", "fish")
            .env("QUARRY_CONFIG_DIR", dir.join("config"))
            .env("QUARRY_DATA_DIR", dir.join("data"))
            .current_dir(&dir)
            .output()
            .unwrap();
        String::from_utf8_lossy(&o.stdout).into_owned()
    };
    assert_eq!(complete(&["pr"]), "prod\tpostgres://deploy@db.internal/app (read-only)\n");
    let urls = complete(&["postgres://"]);
    assert!(urls.contains("postgres://deploy@db.internal/app") && !urls.contains("s3cret"), "{urls}");
    assert!(complete(&["--format", "mark"]).starts_with("markdown\t"));
    assert!(!dir.join("data").exists(), "completing must not create the data directory");
    assert_eq!(std::fs::read_dir(dir.join("config")).unwrap().count(), 1, "nor write anything next to the config");
}

/// `--default-config` is meant to be saved as the config file as-is, so it must parse to exactly
/// the built-in defaults and must not depend on (or read) an existing config.
#[test]
fn default_config_prints_a_file_that_parses_to_the_defaults() {
    let out = quarry(&["--default-config", "--config", "/nonexistent/quarry.toml"], None);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("[main]") && text.contains("# [keys]"));
    assert_eq!(quarry::config::Config::parse(&text).unwrap(), quarry::config::Config::default());
}

fn export_db(name: &str, rows: u32) -> String {
    let db = temp_db(name);
    let sql = format!(
        "create table t (id integer primary key, name text);\ninsert into t with recursive s(n) as (select 1 union all select n + 1 from s where n < {rows}) select n, 'row ' || n from s;\n"
    );
    let o = quarry(&[&db], Some(&sql));
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    db
}

fn export_to(db: &str, format: &str, file: &std::path::Path, query: &str) -> Output {
    let script = format!("\\export {format} {} {query}\n", file.display());
    quarry(&[db], Some(&script))
}

#[test]
fn export_writes_every_row_not_just_the_row_limit() {
    let db = export_db("export-all", 5000);
    let dir = test_dir("export-all");
    let file = dir.join("t.csv");
    let o = export_to(&db, "csv", &file, "select * from t");
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let text = std::fs::read_to_string(&file).unwrap();
    assert_eq!(text.lines().count(), 5001);
    assert_eq!(text.lines().next(), Some("id,name"));
    assert!(stdout(&o).contains("Exported"), "{}", stdout(&o));
}

#[test]
fn export_compresses_by_extension() {
    use std::io::Read;
    let db = export_db("export-comp", 5000);
    let dir = test_dir("export-comp");
    let plain = dir.join("t.csv");
    assert!(export_to(&db, "csv", &plain, "select * from t").status.success());
    let want = std::fs::read(&plain).unwrap();
    assert!(want.len() > 40_000);

    let gz = dir.join("t.csv.gz");
    assert!(export_to(&db, "csv", &gz, "select * from t").status.success());
    let mut got = Vec::new();
    flate2::read::GzDecoder::new(std::fs::File::open(&gz).unwrap()).read_to_end(&mut got).unwrap();
    assert_eq!(got, want);

    let zst = dir.join("t.csv.zst");
    assert!(export_to(&db, "csv", &zst, "select * from t").status.success());
    let got = zstd::decode_all(std::fs::File::open(&zst).unwrap()).unwrap();
    assert_eq!(got, want);
}

#[test]
fn export_of_a_failing_query_leaves_no_file_and_keeps_an_existing_one() {
    let db = export_db("export-fail", 10);
    let dir = test_dir("export-fail");
    let file = dir.join("t.csv");
    let o = export_to(&db, "csv", &file, "select * from nope");
    assert!(String::from_utf8_lossy(&o.stderr).contains("nope"), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(!file.exists(), "a failed export must not create the file");
    let leftovers: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name()).filter(|n| n != "config").collect();
    assert!(leftovers.is_empty(), "no partial file left: {leftovers:?}");

    std::fs::write(&file, "keep me").unwrap();
    export_to(&db, "csv", &file, "select * from nope");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "keep me");
}

#[test]
fn export_jsonl_is_one_object_per_row() {
    let db = export_db("export-jsonl", 50);
    let dir = test_dir("export-jsonl");
    let file = dir.join("t.jsonl");
    assert!(export_to(&db, "jsonl", &file, "select * from t").status.success());
    let text = std::fs::read_to_string(&file).unwrap();
    let rows: Vec<serde_json::Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(rows.len(), 50);
    assert_eq!(rows[6], serde_json::json!({"id": 7, "name": "row 7"}));
}

fn gunzip(path: &std::path::Path) -> String {
    use std::io::Read;
    let mut text = String::new();
    flate2::read::GzDecoder::new(std::fs::File::open(path).unwrap()).read_to_string(&mut text).unwrap();
    text
}

fn tsv(target: &str, query: &str) -> String {
    let o = quarry(&[target, "-e", query], None);
    assert!(o.status.success(), "{query}: {}", String::from_utf8_lossy(&o.stderr));
    stdout(&o)
}

const DUMP_SEED: &str = "create table t (id integer primary key, name text, note text);\n\
    insert into t values (1, 'plain', null), (2, 'it''s, \"quoted\"', 'line1' || char(10) || 'line2'), (3, 'héllo ✓', '');\n\
    create table u (k text primary key, v real);\ninsert into u values ('a', 1.5);\n\
    create view tv as select id from t where id > 1;\n";

#[test]
fn dump_to_a_gzip_file_reloads_into_a_new_database() {
    let db = temp_db("dump-src");
    assert!(quarry(&[&db], Some(DUMP_SEED)).status.success());
    let dir = test_dir("dump-gz");
    let file = dir.join("out.sql.gz");
    let o = quarry(&[&db, "--dump", file.to_str().unwrap()], None);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(o.stdout.is_empty() && o.stderr.is_empty(), "a successful batch dump is silent");
    assert!(std::fs::read(&file).unwrap().starts_with(&[0x1f, 0x8b]), "the .gz name compresses");

    let copy = temp_db("dump-copy");
    let o = quarry(&[&copy], Some(&gunzip(&file)));
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    for q in ["select * from t order by id", "select * from u", "select * from tv order by id"] {
        assert_eq!(tsv(&copy, q), tsv(&db, q), "{q}");
    }
    assert!(tsv(&db, "select count(*) from t").contains('3'));
}

#[test]
fn dump_options_choose_tables_and_parts() {
    let db = temp_db("dump-opts");
    assert!(quarry(&[&db], Some(DUMP_SEED)).status.success());
    let dump = |args: &[&str]| {
        let mut a = vec![db.as_str(), "--dump", "-"];
        a.extend_from_slice(args);
        let o = quarry(&a, None);
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        stdout(&o)
    };
    let schema = dump(&["--schema-only"]);
    assert!(schema.contains("CREATE TABLE") && !schema.contains("INSERT INTO"), "{schema}");
    let data = dump(&["--data-only"]);
    assert!(data.contains("INSERT INTO") && !data.contains("CREATE TABLE"), "{data}");
    let one = dump(&["--dump-table", "u"]);
    assert!(one.contains("CREATE TABLE u") && !one.contains("plain"), "only the named table: {one}");
    let batched = dump(&["--data-only", "--dump-table", "t", "--rows-per-insert", "1"]);
    assert_eq!(batched.matches("INSERT INTO").count(), 3, "{batched}");
}

#[test]
fn dump_refuses_an_existing_file_unless_told_to_overwrite() {
    let db = temp_db("dump-exists");
    assert!(quarry(&[&db], Some(DUMP_SEED)).status.success());
    let dir = test_dir("dump-exists");
    let file = dir.join("out.sql");
    std::fs::write(&file, "keep me").unwrap();
    let o = quarry(&[&db, "--dump", file.to_str().unwrap()], None);
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("already exists"), "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "keep me");

    let script = format!("\\dump -o {}\n", file.display());
    assert!(quarry(&[&db], Some(&script)).status.success());
    assert!(std::fs::read_to_string(&file).unwrap().contains("CREATE TABLE"));

    std::fs::write(&file, "keep me").unwrap();
    let o = quarry(&[&db, "--dump", file.to_str().unwrap(), "--overwrite"], None);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(std::fs::read_to_string(&file).unwrap().contains("CREATE TABLE"), "--overwrite replaces the file");
    assert!(!quarry(&[&db, "--overwrite"], None).status.success(), "--overwrite needs --dump");
}

#[test]
fn dump_of_a_missing_table_fails_and_leaves_no_file() {
    let db = temp_db("dump-missing");
    assert!(quarry(&[&db], Some(DUMP_SEED)).status.success());
    let dir = test_dir("dump-missing");
    let file = dir.join("out.sql");
    let o = quarry(&[&db, "--dump", file.to_str().unwrap(), "--dump-table", "nope"], None);
    assert!(!o.status.success());
    assert!(!file.exists());
    let leftovers: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name()).filter(|n| n != "config").collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

#[test]
fn dump_to_stdout_that_fails_part_way_ends_with_a_failure_marker() {
    use std::io::{Seek, SeekFrom};
    let db = temp_db("dump-corrupt");
    let seed = "create table a (x);\ninsert into a values (1), (2);\ncreate table b (y);\ninsert into b values (3);\n";
    assert!(quarry(&[&db], Some(seed)).status.success());
    let last = |q: &str| tsv(&db, q).lines().last().unwrap().trim().parse::<u64>().unwrap();
    let (root, page) = (last("select rootpage from sqlite_master where name = 'b'"), last("pragma page_size"));
    let mut f = std::fs::OpenOptions::new().write(true).open(&db).unwrap();
    f.seek(SeekFrom::Start((root - 1) * page)).unwrap();
    f.write_all(&vec![0xff; page as usize]).unwrap();
    drop(f);

    let o = quarry(&[&db, "--dump", "-"], None);
    assert!(!o.status.success());
    let out = stdout(&o);
    assert!(out.contains("INSERT INTO \"a\""), "the part before the failure is there: {out}");
    assert!(out.ends_with("\n-- quarry dump FAILED: database disk image is malformed\n"), "{out}");
}

#[test]
fn dump_into_a_directory_fails_before_dumping() {
    let db = temp_db("dump-dir");
    assert!(quarry(&[&db], Some(DUMP_SEED)).status.success());
    let dir = test_dir("dump-dir");
    let o = quarry(&[&db], Some(&format!("\\dump -o {} nope\n", dir.display())));
    let err = stderr(&o);
    assert!(err.to_lowercase().contains("is a directory") && !err.contains("no such table"), "refused before the dump ran: {err}");
    let o = quarry(&[&db, "--dump", dir.to_str().unwrap()], None);
    assert!(!o.status.success());
    assert!(stderr(&o).to_lowercase().contains("is a directory"), "{}", stderr(&o));
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "only the config dir");
}

#[cfg(unix)]
#[test]
fn dump_to_dev_stdout_writes_through_the_pipe() {
    let db = temp_db("dump-devstdout");
    assert!(quarry(&[&db], Some(DUMP_SEED)).status.success());
    let o = quarry(&[&db, "--dump", "/dev/stdout"], None);
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(stdout(&o).contains("CREATE TABLE t"), "{}", stdout(&o));
}

/// Runs `cmd` in a docker container; `None` when docker or the container isn't there.
fn in_container(container: &str, cmd: &[&str], stdin: &str) -> Option<Output> {
    let mut child = Command::new("docker")
        .args(["exec", "-i", container])
        .args(cmd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    child.stdin.take().unwrap().write_all(stdin.as_bytes()).unwrap();
    let o = child.wait_with_output().ok()?;
    (!String::from_utf8_lossy(&o.stderr).contains("No such container")).then_some(o)
}

/// `url` with its database replaced by `name`.
fn with_database(url: &str, name: &str) -> String {
    let base = url.split_once("://").map_or(url, |(_, rest)| rest);
    let scheme = &url[..url.len() - base.len()];
    let host = base.split('/').next().unwrap();
    format!("{scheme}{host}/{name}")
}

fn fresh_databases(admin: &str, names: &[&str]) {
    for n in names {
        let o = quarry(&[admin, "-e", &format!("drop database if exists {n}"), "-e", &format!("create database {n}")], None);
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    }
}

fn drop_databases(admin: &str, names: &[&str]) {
    for n in names {
        quarry(&[admin, "-e", &format!("drop database if exists {n}")], None);
    }
}

#[test]
fn postgres_dump_reloads_with_psql() {
    let Some(url) = server("QUARRY_TEST_PG", "postgres://postgres@127.0.0.1:5432/postgres") else { return };
    let admin = with_database(&url, "postgres");
    let (src, dst) = (format!("quarry_test_dump_a{}", std::process::id()), format!("quarry_test_dump_b{}", std::process::id()));
    fresh_databases(&admin, &[&src, &dst]);
    let (src_url, dst_url) = (with_database(&url, &src), with_database(&url, &dst));
    let seed = "create table t (id int primary key, name text, tags text[]);\n\
        insert into t values (1, 'plain', '{a,b}'), (2, 'it''s \"q\"', null), (3, E'tab\\there\\nline', '{}');\n\
        create view tv as select id from t where id > 1;\n";
    assert!(quarry(&[&src_url], Some(seed)).status.success());
    let dir = test_dir("dump-pg");
    let file = dir.join("pg.sql.zst");
    let o = quarry(&[&src_url, "--dump", file.to_str().unwrap()], None);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let sql = String::from_utf8(zstd::decode_all(std::fs::File::open(&file).unwrap()).unwrap()).unwrap();

    let loaded = in_container("postgres18", &["psql", "-U", "postgres", "-d", &dst, "-v", "ON_ERROR_STOP=1", "-q"], &sql);
    let same = ["select * from t order by id", "select * from tv order by id"].iter().all(|q| tsv(&src_url, q) == tsv(&dst_url, q));
    drop_databases(&admin, &[&src, &dst]);
    match loaded {
        None => eprintln!("SKIP: no postgres18 container"),
        Some(o) => {
            assert!(o.status.success(), "psql: {}", String::from_utf8_lossy(&o.stderr));
            assert!(same, "reloaded rows differ");
        }
    }
}

#[test]
fn mysql_dump_reloads_with_the_mysql_client() {
    let Some(url) = server("QUARRY_TEST_MYSQL", "mysql://root@127.0.0.1:3306") else { return };
    let admin = with_database(&url, "mysql");
    let (src, dst) = (format!("quarry_test_dump_a{}", std::process::id()), format!("quarry_test_dump_b{}", std::process::id()));
    fresh_databases(&admin, &[&src, &dst]);
    let (src_url, dst_url) = (with_database(&url, &src), with_database(&url, &dst));
    let seed = "create table t (id int primary key, name varchar(40), note text);\n\
        insert into t values (1, 'plain', null), (2, 'it\\'s \"q\"', 'a\\nb'), (3, 'héllo ✓', '');\n\
        create view tv as select id from t where id > 1;\n";
    assert!(quarry(&[&src_url], Some(seed)).status.success());
    let dir = test_dir("dump-mysql");
    let file = dir.join("my.sql.gz");
    let o = quarry(&[&src_url, "--dump", file.to_str().unwrap()], None);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));

    let loaded = in_container("mysql8", &["mysql", "-uroot", "--default-character-set=utf8mb4", &dst], &gunzip(&file));
    let same = ["select * from t order by id", "select * from tv order by id"].iter().all(|q| tsv(&src_url, q) == tsv(&dst_url, q));
    drop_databases(&admin, &[&src, &dst]);
    match loaded {
        None => eprintln!("SKIP: no mysql8 container"),
        Some(o) => {
            assert!(o.status.success(), "mysql: {}", String::from_utf8_lossy(&o.stderr));
            assert!(same, "reloaded rows differ");
        }
    }
}

#[test]
fn copy_loads_a_csv_gz_and_writes_it_back_out() {
    let Some(url) = server("QUARRY_TEST_PG", "postgres://postgres@127.0.0.1:5432/postgres") else { return };
    let admin = with_database(&url, "postgres");
    let name = format!("quarry_test_copy_rt{}", std::process::id());
    fresh_databases(&admin, &[&name]);
    let db = with_database(&url, &name);
    let dir = test_dir("copy-rt");
    let csv = "id,name,note\n1,plain,\n2,\"with, comma\",\"multi\nline\"\n3,\"say \"\"hi\"\"\",x\n";
    let input = dir.join("in.csv.gz");
    let mut gz = flate2::write::GzEncoder::new(std::fs::File::create(&input).unwrap(), flate2::Compression::default());
    gz.write_all(csv.as_bytes()).unwrap();
    gz.finish().unwrap();
    let output = dir.join("out.csv");

    let setup = quarry(&[&db, "-e", "create table t (id int primary key, name text, note text)"], None);
    assert!(setup.status.success(), "{}", String::from_utf8_lossy(&setup.stderr));
    let from = format!("\\copy t from '{}' with (format csv, header)", input.display());
    let to = format!("\\copy t to '{}' with (format csv, header)", output.display());
    let o = quarry(&[&db, "-e", &from, "-e", &to], None);
    let rows = tsv(&db, "select count(*) from t");
    let written = std::fs::read_to_string(&output);
    drop_databases(&admin, &[&name]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(rows, "count\n3\n");
    assert_eq!(written.unwrap(), csv, "the file written back equals the one read");
}

#[test]
fn copy_to_a_missing_table_fails_and_the_session_carries_on() {
    let Some(url) = server("QUARRY_TEST_PG", "postgres://postgres@127.0.0.1:5432/postgres") else { return };
    let admin = with_database(&url, "postgres");
    let name = format!("quarry_test_copy_miss{}", std::process::id());
    fresh_databases(&admin, &[&name]);
    let db = with_database(&url, &name);
    let dir = test_dir("copy-miss");
    std::fs::write(dir.join("in.csv"), "1\n").unwrap();
    let script = format!("\\copy nope from '{}'\nselect 7 as after;\n\\copy nope to stdout\nselect 8 as later;\n", dir.join("in.csv").display());
    let o = quarry(&[&db, "--continue-on-error"], Some(&script));
    drop_databases(&admin, &[&name]);
    let (out, err) = (stdout(&o), String::from_utf8_lossy(&o.stderr).into_owned());
    assert!(!o.status.success(), "a failed command fails the run");
    assert!(err.contains("nope") && err.contains("does not exist"), "{err}");
    assert!(out.contains('7') && out.contains('8'), "the connection survives: {out} {err}");
    assert!(!err.contains("connection was closed"), "{err}");
}

#[test]
fn copy_is_for_postgres_only() {
    let db = temp_db("copy-sqlite");
    let o = quarry(&[&db, "-e", "\\copy t from 'x'"], None);
    assert!(!o.status.success());
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("Postgres") && err.contains("\\i"), "{err}");
}

#[test]
fn a_gzipped_dump_loads_with_dash_f() {
    use std::io::Write;
    let dir = test_dir("gz");
    let dump = dir.join("dump.sql.gz");
    let mut gz = flate2::write::GzEncoder::new(std::fs::File::create(&dump).unwrap(), flate2::Compression::default());
    gz.write_all(&std::fs::read(fixture("sqlite.sql")).unwrap()).unwrap();
    gz.finish().unwrap();
    let db = temp_db("gz");
    let o = quarry(&[&db, "-f", dump.to_str().unwrap()], None);
    assert!(o.status.success(), "{}", stderr(&o));
    assert_eq!((stdout(&o), stderr(&o)), (String::new(), String::new()), "a script that succeeds prints nothing extra when nobody watches");
    let o = quarry(&[&db, "-F", "csv", "-e", "select hex(avatar) as a, (select count(*) from orders) as n from customers where id = 1"], None);
    assert_eq!(stdout(&o), "a,n\n00FF,3\n", "{}", stderr(&o));
}

#[test]
fn a_pg_dump_with_copy_blocks_loads_with_dash_f() {
    let Some(url) = server("QUARRY_TEST_PG", "postgres://postgres@127.0.0.1:5432/postgres") else { return };
    let target = server_db(&url, "quarry_test_cli_pgdump");
    let o = quarry(&[&target, "-f", &fixture("pg18_plain.sql")], None);
    assert!(o.status.success(), "{}", stderr(&o));
    let q = "select encode(avatar, 'hex') as a, note, (select count(*) from orders) as n from customers where id = 1";
    let o = quarry(&[&target, "-F", "csv", "-e", q], None);
    assert_eq!(stdout(&o), "a,note,n\n00ff,likes; semicolons,3\n", "rows that came in COPY blocks: {}", stderr(&o));
    quarry(&[&url, "-e", "DROP DATABASE quarry_test_cli_pgdump"], None);
}

#[test]
fn a_mysqldump_with_raw_binary_bytes_loads_from_stdin_unmodified() {
    let Some(url) = server("QUARRY_TEST_MYSQL", "mysql://root@127.0.0.1:3306") else { return };
    let target = server_db(&url, "quarry_test_cli_mybinary");
    let dump = std::fs::read(fixture("mysql84.sql")).unwrap();
    assert!(std::str::from_utf8(&dump).is_err(), "the fixture must hold a raw 0xFF byte");
    let o = quarry_bytes(&[&target], Some(&dump));
    assert!(o.status.success(), "{}", stderr(&o));
    let o = quarry(&[&target, "-F", "csv", "-e", "SELECT HEX(avatar) AS a FROM customers WHERE id = 1"], None);
    assert_eq!(stdout(&o), "a\n00FF\n", "the byte that isn't UTF-8 reached the server as is: {}", stderr(&o));
    quarry(&[&url, "-e", "DROP DATABASE quarry_test_cli_mybinary"], None);
}

#[test]
fn dry_run_counts_the_statements_and_changes_nothing() {
    let dir = test_dir("dry");
    let file = dir.join("s.sql");
    std::fs::write(&file, "create table t (a int);\ninsert into t values (1);\ninsert into t values (2);\n").unwrap();
    let db = temp_db("dry");
    let o = quarry(&[&db, "--dry-run", "-f", file.to_str().unwrap()], None);
    assert!(o.status.success(), "{}", stderr(&o));
    let err = stderr(&o);
    assert!(err.contains("2 INSERT") && err.contains("1 CREATE") && err.contains("dry run"), "{err}");
    let o = quarry(&[&db, "-e", "select count(*) from sqlite_master"], None);
    assert!(stdout(&o).ends_with("0\n"), "nothing was created: {}", stdout(&o));
}

#[test]
fn from_line_resumes_where_a_script_stopped() {
    let dir = test_dir("resume");
    let file = dir.join("s.sql");
    let path = file.to_str().unwrap();
    std::fs::write(&file, "create table t (a int primary key);\ninsert into t values (1);\ninsert into t values (1);\ninsert into t values (2);\n").unwrap();
    let db = temp_db("resume");
    let o = quarry(&[&db, "--no-transaction", "-f", path], None);
    assert!(!o.status.success());
    assert!(stderr(&o).contains("--from-line 3"), "{}", stderr(&o));
    std::fs::write(&file, "create table t (a int primary key);\ninsert into t values (1);\ninsert into t values (3);\ninsert into t values (2);\n").unwrap();
    let o = quarry(&[&db, "--from-line", "3", "-f", path], None);
    assert!(o.status.success(), "the create table and first insert ran already and must be skipped: {}", stderr(&o));
    let o = quarry(&[&db, "-e", "select group_concat(a) from (select a from t order by a)"], None);
    assert!(stdout(&o).ends_with("1,2,3\n"), "{}", stdout(&o));
}

#[test]
fn readonly_refuses_a_write_in_a_script_but_shows_its_selects() {
    let dir = test_dir("ro-script");
    let file = dir.join("s.sql");
    std::fs::write(&file, "select 'seen' as v;\ninsert into t values (1);\nselect 'later' as v;\n").unwrap();
    let db = temp_db("ro-script");
    quarry(&[&db, "-e", "create table t (a int)"], None);
    let o = quarry(&[&db, "--readonly", "-f", file.to_str().unwrap()], None);
    assert!(!o.status.success());
    assert!(stderr(&o).contains("Read-only mode: statement refused"), "{}", stderr(&o));
    assert_eq!(stdout(&o), "v\nseen\n", "the SELECT before the write printed, the one after didn't run");
    let o = quarry(&[&db, "-e", "select count(*) from t"], None);
    assert!(stdout(&o).ends_with("0\n"), "{}", stdout(&o));
}

#[test]
fn a_piped_script_can_include_a_file() {
    let dir = test_dir("nested");
    let inc = dir.join("inc.sql");
    std::fs::write(&inc, "insert into t values (2);\nselect count(*) as n from t;\n").unwrap();
    let script = format!("create table t (a int);\ninsert into t values (1);\n\\i {}\nselect 'after' as v;\n", inc.display());
    let o = quarry_in(&dir, &[dir.join("n.db").to_str().unwrap()], &script);
    assert!(o.status.success(), "{}", stderr(&o));
    assert_eq!(stdout(&o), "n\n2\nv\nafter\n", "the included file's rows, then the rest of the script");
}

#[test]
fn import_flags_complete_and_contradicting_ones_are_refused() {
    let o = Command::new(env!("CARGO_BIN_EXE_quarry")).args(["--", "quarry", "--tra"]).env("COMPLETE", "fish").output().unwrap();
    assert!(stdout(&o).starts_with("--transaction-size\t"), "{}", stdout(&o));
    let o = quarry(&[":memory:", "-1", "--no-transaction", "-e", "select 1"], None);
    assert!(!o.status.success() && stderr(&o).contains("cannot be used with"), "{}", stderr(&o));
    let o = quarry(&[":memory:", "--dry-run", "-e", "select 1"], None);
    assert!(!o.status.success() && stderr(&o).contains("apply to a script"), "a flag that would do nothing is an error: {}", stderr(&o));
}

#[test]
fn psql_on_error_stop_at_the_top_of_a_script_runs_and_off_continues_past_an_error() {
    let Some(url) = server("QUARRY_TEST_PG", "postgres://postgres@127.0.0.1:5432/postgres") else { return };
    let db = server_db(&url, "quarry_test_cli_set");
    let dir = test_dir("psql-set");
    let on = dir.join("on.sql");
    let off = dir.join("off.sql");
    std::fs::write(&on, "\\set ON_ERROR_STOP on\n\\set ECHO all\nselect 1 as one;\n").unwrap();
    std::fs::write(&off, "\\set ON_ERROR_STOP off\nselect * from missing_table;\nselect 2 as two;\n").unwrap();
    let on = quarry(&[&db, "-f", on.to_str().unwrap()], None);
    let off = quarry(&[&db, "-f", off.to_str().unwrap()], None);
    drop_databases(&with_database(&url, "postgres"), &["quarry_test_cli_set"]);
    assert!(on.status.success() && stdout(&on).contains("one"), "{}{}", stdout(&on), stderr(&on));
    assert!(stdout(&off).contains("two"), "the script went on after the error: {}{}", stdout(&off), stderr(&off));
}

#[test]
fn an_included_script_that_commits_is_not_reported_as_nothing_changed() {
    let Some(url) = server("QUARRY_TEST_PG", "postgres://postgres@127.0.0.1:5432/postgres") else { return };
    let db = server_db(&url, "quarry_test_cli_nested_commit");
    let dir = test_dir("nested-commit");
    let inner = dir.join("inner.sql");
    std::fs::write(&inner, "BEGIN;\nINSERT INTO nest VALUES (2);\nCOMMIT;\n").unwrap();
    let outer = dir.join("outer.sql");
    let script = format!("CREATE TABLE nest (a int);\nINSERT INTO nest VALUES (1);\n\\i {}\nINSERT INTO nope VALUES (3);\n", inner.display());
    std::fs::write(&outer, script).unwrap();
    let o = quarry(&[&db, "-f", outer.to_str().unwrap()], None);
    assert!(!o.status.success());
    assert!(stderr(&o).contains("2 statements before line 4 committed."), "{}", stderr(&o));
    assert!(!stderr(&o).contains("nothing changed"), "{}", stderr(&o));
    let o = quarry(&[&db, "-e", "select string_agg(a::text, ',' order by a) as v from nest"], None);
    assert_eq!(stdout(&o), "v\n1,2\n");
}

#[test]
fn dump_inside_a_transaction_says_it_sees_committed_data_only() {
    let Some(url) = server("QUARRY_TEST_PG", "postgres://postgres@127.0.0.1:5432/postgres") else { return };
    let admin = with_database(&url, "postgres");
    let name = format!("quarry_test_copy_dumptx{}", std::process::id());
    fresh_databases(&admin, &[&name]);
    let db = with_database(&url, &name);
    let file = test_dir("copy-dumptx").join("d.sql");
    let dump = format!("\\dump {} -o", file.display());
    let o = quarry(&[&db, "-e", "create table t (a int)", "-e", "begin", "-e", "insert into t values (1)", "-e", &dump], None);
    let outside = quarry(&[&db, "-e", &dump], None);
    drop_databases(&admin, &[&name]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(stderr(&o).contains("committed data only"), "the uncommitted row is missing from the dump: {}", stderr(&o));
    assert!(!stderr(&outside).contains("committed data only"), "{}", stderr(&outside));
}

/// COPY FROM refusals that come after the server asked for data cost the connection, so they are caught
/// first; an INSERT-only role, common for ingest, must not be refused for lacking SELECT.
#[test]
fn copy_from_is_checked_as_the_server_checks_it_and_the_session_survives() {
    let Some(url) = server("QUARRY_TEST_PG", "postgres://postgres@127.0.0.1:5432/postgres") else { return };
    let admin = with_database(&url, "postgres");
    let pid = std::process::id();
    let (name, role) = (format!("quarry_test_copy_check{pid}"), format!("quarry_test_ingest{pid}"));
    fresh_databases(&admin, &[&name]);
    quarry(&[&admin, "-e", &format!("drop role if exists {role}"), "-e", &format!("create role {role} login")], None);
    let db = with_database(&url, &name);
    let dir = test_dir("copy-check");
    let input = dir.join("in.tsv");
    std::fs::write(&input, "1\tx\n2\ty\n").unwrap();
    let f = input.display();
    let setup = [
        "create table t (a int, b text, g int generated always as (a * 2) stored)".to_string(),
        "create view v as select a, b from t".into(),
        "create table r (a int, b text)".into(),
        "alter table r enable row level security".into(),
        format!("grant insert on t, r to {role}"),
    ];
    let setup: Vec<&str> = setup.iter().flat_map(|s| ["-e", s.as_str()]).collect();
    let o = quarry(&[&[db.as_str()][..], &setup].concat(), None);
    assert!(o.status.success(), "{}", stderr(&o));

    let script = format!(
        "begin;\ninsert into t (a) values (100);\n\\copy v from '{f}'\n\\copy t (a, \"nope\") from '{f}'\n\\copy t (g) from '{f}'\n\
         \\copy t (a, A) from '{f}'\nselect count(*) as kept from t;\ncommit;\n"
    );
    let o = quarry(&[&db, "--continue-on-error"], Some(&script));
    let (out, err) = (stdout(&o), stderr(&o));
    let ingest = db.replacen("postgres@", &format!("{role}@"), 1);
    let as_ingest = quarry(&[&ingest, "-e", &format!("\\copy t (a, b) from '{f}'"), "-e", &format!("\\copy r from '{f}'")], None);
    let rows = tsv(&db, "select count(*) from t");

    let failed = quarry(
        &[&db, "--continue-on-error"],
        Some(&format!(
            "begin;\ninsert into t (a) values (5);\n\\copy t (a, b) from '{f}' with (format bogus)\ninsert into t (a) values (6);\nrollback;\nselect 'alive' as s;\n"
        )),
    );
    let lost = tsv(&db, "select count(*) from t where a in (5, 6)");
    drop_databases(&admin, &[&name]);
    quarry(&[&admin, "-e", &format!("drop role if exists {role}")], None);

    for refusal in ["cannot copy to view \"v\"", "column \"nope\" of relation \"t\" does not exist", "column \"g\" is a generated column", "column \"a\" specified more than once"] {
        assert!(err.contains(refusal), "{refusal}: {err}");
    }
    assert!(!err.contains("reconnected"), "refused before COPY started: {err}");
    assert!(out.contains("kept\n1\n"), "the transaction went on: {out} {err}");
    let ingest_err = stderr(&as_ingest);
    assert!(!ingest_err.contains("permission denied"), "INSERT is all COPY FROM needs: {ingest_err}");
    assert!(ingest_err.contains("row-level security"), "{ingest_err}");
    assert_eq!(rows, "count\n3\n", "the transaction's row and the ingest role's two: {ingest_err}");

    let (out, err) = (stdout(&failed), stderr(&failed));
    assert!(err.contains("bogus") && err.contains("reconnected") && err.contains("ROLLBACK"), "{err}");
    assert!(err.contains("current transaction is aborted"), "the insert meant for the lost transaction must not commit alone: {err}");
    assert!(!out.contains("alive") && err.contains("every statement after it would fail"), "an aborted transaction stops a --continue-on-error import: {out} {err}");
    assert_eq!(lost, "count\n0\n");
}

/// A reader that stops early (here a closed pipe) must not leave the server streaming the rest of the
/// result ahead of the next command.
#[test]
fn copy_to_a_reader_that_goes_away_frees_the_session_at_once() {
    let Some(url) = server("QUARRY_TEST_PG", "postgres://postgres@127.0.0.1:5432/postgres") else { return };
    let after = test_dir("copy-gone").join("after.txt");
    let next = format!("\\copy (select 'after') to '{}'", after.display());
    let started = std::time::Instant::now();
    let mut child = Command::new(env!("CARGO_BIN_EXE_quarry"))
        .args([url.as_str(), "--continue-on-error", "-e", "\\copy (select generate_series(1, 200000000)) to stdout", "-e", &next])
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut first = [0u8; 2];
    std::io::Read::read_exact(child.stdout.as_mut().unwrap(), &mut first).unwrap();
    drop(child.stdout.take());
    let o = child.wait_with_output().unwrap();
    assert!(started.elapsed() < std::time::Duration::from_secs(5), "the next command waited {:?}", started.elapsed());
    assert_eq!(std::fs::read_to_string(&after).unwrap_or_default(), "after\n", "{}", stderr(&o));
}

/// After Ctrl-C, nothing may go on reading the terminal for the cancelled copy: the next line typed
/// belongs to the prompt.
#[cfg(unix)]
#[test]
fn copy_from_a_terminal_cancelled_leaves_the_next_line_to_the_prompt() {
    let Some(url) = server("QUARRY_TEST_PG", "postgres://postgres@127.0.0.1:5432/postgres") else { return };
    if Command::new("tmux").arg("-V").output().is_err() {
        eprintln!("SKIP: no tmux");
        return;
    }
    let admin = with_database(&url, "postgres");
    let name = format!("quarry_test_copy_tty{}", std::process::id());
    fresh_databases(&admin, &[&name]);
    let db = with_database(&url, &name);
    assert!(quarry(&[&db, "-e", "create table t (a int)"], None).status.success());
    let dir = test_dir("copy-tty");
    let after = dir.join("after.txt");
    let socket = format!("quarry-test-{}", std::process::id());
    let tmux = |args: &[&str]| Command::new("tmux").args(["-L", &socket]).args(args).output().unwrap();
    let run = format!(
        "env QUARRY_CONFIG_DIR={} QUARRY_DATA_DIR={} NO_COLOR=1 TERM=xterm {} {db}",
        dir.join("config").display(),
        dir.join("data").display(),
        env!("CARGO_BIN_EXE_quarry")
    );
    tmux(&["new-session", "-d", "-s", "q", "-x", "150", "-y", "40", &run]);
    let pause = |ms| std::thread::sleep(std::time::Duration::from_millis(ms));
    pause(2000);
    for line in ["\\copy t from stdin", "5", "6", "\\."] {
        tmux(&["send-keys", "-t", "q", "-l", line]);
        tmux(&["send-keys", "-t", "q", "Enter"]);
        pause(500);
    }
    tmux(&["send-keys", "-t", "q", "-l", "\\copy t from stdin"]);
    tmux(&["send-keys", "-t", "q", "Enter"]);
    pause(1000);
    tmux(&["send-keys", "-t", "q", "-l", "1"]);
    tmux(&["send-keys", "-t", "q", "Enter"]);
    pause(500);
    tmux(&["send-keys", "-t", "q", "C-c"]);
    pause(1000);
    tmux(&["send-keys", "-t", "q", "-l", &format!("\\copy (select 40 + 2) to '{}'", after.display())]);
    tmux(&["send-keys", "-t", "q", "Enter"]);
    for _ in 0..50 {
        if after.exists() {
            break;
        }
        pause(100);
    }
    let screen = String::from_utf8_lossy(&tmux(&["capture-pane", "-p", "-t", "q"]).stdout).into_owned();
    tmux(&["kill-server"]);
    let rows = tsv(&db, "select count(*) from t");
    drop_databases(&admin, &[&name]);
    assert_eq!(std::fs::read_to_string(&after).unwrap_or_default(), "42\n", "the prompt never got the line:\n{screen}");
    assert_eq!(rows, "count\n2\n", "the typed rows up to \\. and none of the cancelled copy");
}
