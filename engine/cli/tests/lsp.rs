//! `reylo lsp` over its real protocol, on a SQLite project and once on ClickHouse: what an editor sends, and what it gets back.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

const SCHEMA: &str = "create table users (id integer primary key, name text not null, nick text);\ncreate table posts (id integer primary key, user_id integer not null references users(id), body text);\n";
const QUERY: &str = "select u.id, u.name, p.body\nfrom users u\nleft join posts p on p.user_id = u.id\nwhere u.id = :id\n";

struct Project(PathBuf);

impl Project {
    fn new(name: &str) -> Project {
        Project::with(name, SCHEMA)
    }

    fn with(name: &str, schema: &str) -> Project {
        let dir = std::env::temp_dir().join(format!("reylo-lsp-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("reylo")).unwrap();
        std::fs::write(dir.join("package.json"), "{}").unwrap();
        std::fs::write(dir.join(".env"), "DATABASE_URL=file:./app.db\n").unwrap();
        std::fs::write(dir.join("reylo/schema.sql"), schema).unwrap();
        // An empty file is an empty SQLite database, which `reylo run` writes to.
        std::fs::write(dir.join("app.db"), "").unwrap();
        let made = Command::new(env!("CARGO_BIN_EXE_reylo")).args(["run", schema]).current_dir(&dir).env_remove("DATABASE_URL").output().unwrap();
        assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
        Project(dir)
    }

    fn uri(&self, file: &str) -> String {
        format!("file://{}", self.0.join(file).display())
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Client {
    child: Child,
    input: ChildStdin,
    messages: Receiver<Value>,
    next: i64,
    diagnostics: Vec<(String, Value)>,
}

impl Client {
    fn start(dir: &Path) -> Client {
        Client::start_with(dir, &[])
    }

    fn start_with(dir: &Path, flags: &[&str]) -> Client {
        let mut child = Command::new(env!("CARGO_BIN_EXE_reylo")).arg("lsp").args(flags).current_dir(dir).env_remove("DATABASE_URL").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
        let input = child.stdin.take().unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap());
        let (sender, messages) = mpsc::channel();
        std::thread::spawn(move || loop {
            let mut length = 0;
            loop {
                let mut line = String::new();
                if output.read_line(&mut line).unwrap_or(0) == 0 {
                    return;
                }
                let line = line.trim_end();
                if line.is_empty() {
                    break;
                }
                if let Some(value) = line.strip_prefix("Content-Length: ") {
                    length = value.parse().unwrap();
                }
            }
            let mut body = vec![0; length];
            if output.read_exact(&mut body).is_err() || sender.send(serde_json::from_slice(&body).unwrap()).is_err() {
                return;
            }
        });
        let mut client = Client { child, input, messages, next: 0, diagnostics: Vec::new() };
        let capabilities = client.request("initialize", json!({ "processId": null, "rootUri": null, "capabilities": {} }));
        assert_eq!(capabilities["capabilities"]["hoverProvider"], true);
        client.notify("initialized", json!({}));
        client
    }

    fn write(&mut self, message: Value) {
        let body = message.to_string();
        write!(self.input, "Content-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        self.input.flush().unwrap();
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.write(json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    fn receive(&mut self, until: Instant) -> Option<Value> {
        let message = self.messages.recv_timeout(until.saturating_duration_since(Instant::now())).ok()?;
        if message["method"] == "textDocument/publishDiagnostics" {
            self.diagnostics.push((message["params"]["uri"].as_str().unwrap().to_string(), message["params"]["diagnostics"].clone()));
        }
        Some(message)
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.next += 1;
        let id = self.next;
        self.write(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        let until = Instant::now() + Duration::from_secs(30);
        loop {
            let message = self.receive(until).unwrap_or_else(|| panic!("no answer to {method}"));
            if message["id"] == id {
                assert!(message.get("error").is_none(), "{method}: {message}");
                return message["result"].clone();
            }
        }
    }

    /// Reads until the document's newest diagnostics say `message`.
    fn wait_for(&mut self, uri: &str, message: &str) -> Value {
        let until = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some((_, last)) = self.diagnostics.iter().rev().find(|(u, _)| u == uri) {
                if last.as_array().unwrap().iter().any(|d| d["message"].as_str().unwrap().contains(message)) {
                    return last.clone();
                }
            }
            self.receive(until).unwrap_or_else(|| panic!("no diagnostic saying {message}: {:?}", self.diagnostics.last()));
        }
    }

    fn open(&mut self, uri: &str, text: &str) {
        self.notify("textDocument/didOpen", json!({ "textDocument": { "uri": uri, "languageId": "sql", "version": 1, "text": text } }));
    }

    fn change(&mut self, uri: &str, version: i64, text: &str) {
        self.notify("textDocument/didChange", json!({ "textDocument": { "uri": uri, "version": version }, "contentChanges": [{ "text": text }] }));
    }

    /// Asks `method` at the start of `needle`, or just past it.
    fn at(&mut self, method: &str, uri: &str, text: &str, needle: &str, past: bool) -> Value {
        let at = text.find(needle).unwrap() + if past { needle.len() } else { 0 };
        let line = text[..at].matches('\n').count();
        let character = at - text[..at].rfind('\n').map_or(0, |i| i + 1);
        self.request(method, json!({ "textDocument": { "uri": uri }, "position": { "line": line, "character": character } }))
    }

    /// Completion just past `needle`, once the schema has been read.
    fn complete(&mut self, uri: &str, text: &str, needle: &str) -> Value {
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            let answer = self.at("textDocument/completion", uri, text, needle, true);
            if !answer["items"].as_array().unwrap().is_empty() || Instant::now() > until {
                return answer;
            }
            let _ = self.receive(Instant::now() + Duration::from_millis(50));
        }
    }

    fn hover(&mut self, uri: &str, text: &str, needle: &str) -> String {
        // The analysis runs once the text is still; a hover before it answers from the schema alone.
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            let answer = self.at("textDocument/hover", uri, text, needle, false);
            let value = answer["contents"]["value"].as_str().unwrap_or("").to_string();
            if value.contains("In this result") || !needle.eq("body") || Instant::now() > until {
                return value;
            }
            let _ = self.receive(Instant::now() + Duration::from_millis(100));
        }
    }

    /// Hover at `needle` once what it says passes `ready`, which the analysis and the engine's read of the tables come before.
    fn hover_until(&mut self, uri: &str, text: &str, needle: &str, ready: impl Fn(&str) -> bool) -> String {
        let until = Instant::now() + Duration::from_secs(60);
        loop {
            let answer = self.at("textDocument/hover", uri, text, needle, false);
            let value = answer["contents"]["value"].as_str().unwrap_or("").to_string();
            if ready(&value) || Instant::now() > until {
                return value;
            }
            let _ = self.receive(Instant::now() + Duration::from_millis(100));
        }
    }

    /// Each column of `table` as its hover and the hover of a statement that selects them all read it: the same type, in the same order.
    fn agree(&mut self, uri: &str, table: &str) -> Vec<(String, String)> {
        let text = format!("select * from {table}\n");
        self.change(uri, 100, &text);
        let typed = |v: &str| v.lines().filter(|l| l.starts_with("  ")).count() > 0 && v.lines().filter(|l| l.starts_with("  ")).all(|l| l.trim().contains(' '));
        let listed = self.hover_until(uri, &text, table, typed);
        let from_table: Vec<(String, String)> = listed.lines().filter(|l| l.starts_with("  ")).map(|l| l.trim().trim_end_matches(',').split_once(' ').map(|(n, t)| (n.to_string(), t.to_string())).unwrap_or_else(|| panic!("an untyped column: {listed}"))).collect();
        let summary = self.hover_until(uri, &text, "select", |v| v.contains("-- SELECT"));
        let from_statement: Vec<(String, String)> = sql_lines(&summary).filter(|l| !l.starts_with("--")).map(|l| l.split_once(": ").map(|(n, t)| (n.to_string(), t.to_string())).unwrap()).collect();
        assert_eq!(from_table, from_statement, "{listed}\n{summary}");
        from_table
    }

    fn finish(mut self) {
        self.request("shutdown", Value::Null);
        self.notify("exit", Value::Null);
        drop(self.input);
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "{status}");
                return;
            }
            assert!(Instant::now() < deadline, "the server did not exit");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// The lines of a hover's SQL block.
fn sql_lines(hover: &str) -> impl Iterator<Item = &str> {
    hover.lines().filter(|l| !l.starts_with("```"))
}

/// What a hover's SQL block says, without its fences.
fn sql_of(hover: &str) -> String {
    sql_lines(hover).collect::<Vec<_>>().join("\n")
}

fn labels(answer: &Value) -> Vec<String> {
    answer["items"].as_array().unwrap().iter().map(|i| i["label"].as_str().unwrap().to_string()).collect()
}

#[test]
fn an_editor_gets_types_completion_jumps_and_errors() {
    let project = Project::new("editor");
    let mut client = Client::start(&project.0);
    let uri = project.uri("q.sql");
    client.open(&uri, QUERY);

    let body = client.hover_until(&uri, QUERY, "body", |v| v.contains("posts.body TEXT"));
    assert!(body.contains("posts.body TEXT?") && body.contains("In this result: `body: TEXT?`"), "{body}");
    let summary = client.hover(&uri, QUERY, "select");
    assert_eq!(sql_of(&summary), "-- SELECT (many)\n-- param id: INTEGER\nid: INTEGER\nname: TEXT\nbody: TEXT?", "{summary}");
    assert!(client.hover(&uri, QUERY, ":id").contains(":id: INTEGER"));

    let definition = client.at("textDocument/definition", &uri, QUERY, "users", false);
    assert!(definition["uri"].as_str().unwrap().ends_with("reylo/schema.sql"), "{definition}");
    assert_eq!(definition["range"]["start"], json!({ "line": 0, "character": 13 }));
    let column = client.at("textDocument/definition", &uri, QUERY, "body", false);
    assert_eq!(column["range"]["start"]["line"], 1);
    let alias = client.at("textDocument/definition", &uri, QUERY, "u.name", false);
    assert_eq!(alias["uri"], uri.as_str());
    assert_eq!(alias["range"]["start"], json!({ "line": 1, "character": 11 }));

    client.change(&uri, 2, "selec 1");
    let typo = client.wait_for(&uri, "near \"selec\": syntax error");
    assert_eq!(typo[0]["range"]["start"], json!({ "line": 0, "character": 0 }));
    client.change(&uri, 3, "select nope from users");
    client.wait_for(&uri, "no such column: nope");

    let typing = "select u. from users u";
    client.change(&uri, 4, typing);
    assert_eq!(labels(&client.at("textDocument/completion", &uri, typing, "u.", true)), ["id", "name", "nick"]);
    let from = "select id from ";
    client.change(&uri, 5, from);
    assert_eq!(labels(&client.at("textDocument/completion", &uri, from, "from ", true)), ["posts", "users"]);
    client.change(&uri, 6, "sel");
    assert_eq!(labels(&client.at("textDocument/completion", &uri, "sel", "sel", true)), ["select"]);
    client.finish();
}

#[test]
fn a_completion_in_an_unclosed_quote_keeps_the_rest_of_the_file() {
    let project = Project::new("quote");
    let mut client = Client::start(&project.0);
    let uri = project.uri("q.sql");
    let unclosed = "select *\nfrom \"us\nwhere id = 1\norder by id;\n";
    client.open(&uri, unclosed);
    let answer = client.complete(&uri, unclosed, "\"us");
    let edit = &answer["items"][0]["textEdit"];
    assert_eq!(edit["newText"], "\"users\"");
    assert_eq!(edit["range"], json!({ "start": { "line": 1, "character": 5 }, "end": { "line": 1, "character": 8 } }));
    assert_eq!(labels(&client.at("textDocument/completion", &uri, unclosed, "where", true)), Vec::<String>::new());

    // The quote after the cursor may be another name's: nothing past the cursor goes.
    let beside = "select * from \"us,\"posts\"";
    client.change(&uri, 2, beside);
    let edit = client.complete(&uri, beside, "\"us")["items"][0]["textEdit"].clone();
    assert_eq!(edit["newText"], "\"users");
    assert_eq!(edit["range"]["end"], json!({ "line": 0, "character": 17 }));

    let closed = "select * from \"us\"";
    client.change(&uri, 3, closed);
    let answer = client.complete(&uri, closed, "\"us");
    assert_eq!(answer["items"][0]["textEdit"]["range"]["end"], json!({ "line": 0, "character": 18 }));
    client.finish();
}

#[test]
fn a_with_query_offers_the_columns_it_names() {
    let project = Project::new("with");
    let mut client = Client::start(&project.0);
    let uri = project.uri("q.sql");
    let returning = "with x as (insert into users (name) values ('a') returning id, name) select x. from x";
    client.open(&uri, returning);
    assert_eq!(labels(&client.complete(&uri, returning, "select x.")), ["id", "name"]);
    client.finish();
}

#[test]
fn a_new_database_url_takes_effect_on_the_next_edit() {
    let project = Project::new("moved");
    let mut client = Client::start(&project.0);
    let uri = project.uri("q.sql");
    client.open(&uri, "select nope from users");
    client.wait_for(&uri, "no such column: nope");

    std::fs::write(project.0.join("other.db"), "").unwrap();
    std::fs::write(project.0.join(".env"), "DATABASE_URL=file:./other.db\n").unwrap();
    let made = Command::new(env!("CARGO_BIN_EXE_reylo")).args(["run", "create table other (a integer)"]).current_dir(&project.0).env_remove("DATABASE_URL").output().unwrap();
    assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
    client.change(&uri, 2, "select id from users");
    client.wait_for(&uri, "no such table: users");
    client.finish();
}

#[test]
fn an_inserts_alias_reaches_returning_past_a_set_operation() {
    let project = Project::new("compound");
    let mut client = Client::start(&project.0);
    let uri = project.uri("q.sql");
    let text = "insert into users as u (id) select 1 union all select 2 returning u.id";
    client.open(&uri, text);
    client.complete(&uri, text, "returning u.");
    let definition = client.at("textDocument/definition", &uri, text, "u.id", false);
    assert_eq!(definition["range"]["start"], json!({ "line": 0, "character": 21 }));
    client.finish();
}

#[test]
fn a_project_runs_no_command_unless_the_editor_allows_it() {
    let project = Project::new("command");
    let command = if cfg!(windows) { "(type nul > ran) & echo ./app.db" } else { "touch ran; echo ./app.db" };
    std::fs::write(project.0.join(".reylo.yaml"), format!("direct_url: \"file:$({command})\"\n")).unwrap();
    let uri = project.uri("q.sql");
    let mut client = Client::start(&project.0);
    client.open(&uri, "selec 1");
    client.wait_for(&uri, "syntax error");
    assert!(!project.0.join("ran").exists());
    client.finish();

    let mut client = Client::start_with(&project.0, &["--allow-url-command"]);
    client.open(&uri, "select nope from users");
    client.wait_for(&uri, "no such column: nope");
    assert!(project.0.join("ran").exists());
    client.finish();
}

#[test]
fn a_syntax_error_says_what_would_have_fit() {
    let project = Project::new("expected");
    let mut client = Client::start(&project.0);
    let uri = project.uri("q.sql");
    client.open(&uri, "select id from users order");
    let found = client.wait_for(&uri, "incomplete input");
    assert!(found[0]["message"].as_str().unwrap().ends_with("\nExpected BY"), "{found}");
    client.finish();
}

#[test]
fn a_file_of_many_statements_gets_syntax_errors_alone() {
    let project = Project::new("script");
    let mut client = Client::start(&project.0);
    let uri = project.uri("script.sql");
    let text = "select nope from users;\nselect 1 from;\n";
    client.open(&uri, text);
    let found = client.wait_for(&uri, "near \";\": syntax error");
    // Only the grammar's error: no single analysis describes a script, so `nope` goes unremarked.
    assert_eq!(found.as_array().unwrap().len(), 1, "{found}");
    assert_eq!(found[0]["range"]["start"]["line"], 1);
    client.finish();
}

#[test]
fn a_request_for_nothing_it_knows_is_refused_and_a_notification_ignored() {
    let project = Project::new("protocol");
    let mut client = Client::start(&project.0);
    client.notify("workspace/didChangeConfiguration", json!({ "settings": {} }));
    client.next += 1;
    let id = client.next;
    client.write(json!({ "jsonrpc": "2.0", "id": id, "method": "textDocument/rename", "params": {} }));
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        let message = client.receive(until).expect("an answer");
        if message["id"] == id {
            assert_eq!(message["error"]["code"], -32601);
            break;
        }
    }
    client.finish();
}

/// The editor's ClickHouse path, on the server `REYLO_TEST_CLICKHOUSE` names and skipped without one: a statement analyzed over the server's HTTP interface, and its columns listed for completion.
#[test]
fn an_editor_gets_types_completion_and_errors_on_clickhouse() {
    use reylo_engine::clients::clickhouse::{Outcome, Server};
    let Ok(address) = std::env::var("REYLO_TEST_CLICKHOUSE") else { return };
    let run = |server: &Server, sql: &str| match server.ask(sql).unwrap() {
        Outcome::Refused { message, .. } => panic!("{sql}: {message}"),
        Outcome::Foreign(what) => panic!("{sql}: {what}"),
        _ => {}
    };
    let name = format!("reylo_lsp_{}", std::process::id());
    let admin = Server::of(&address).unwrap();
    run(&admin, &format!("DROP DATABASE IF EXISTS {name}"));
    run(&admin, &format!("CREATE DATABASE {name}"));
    let url = format!("{}/{name}", address.trim_end_matches('/'));
    run(&Server::of(&url).unwrap(), "CREATE TABLE users (id UInt64, name String, nick Nullable(String)) ENGINE = MergeTree ORDER BY id");

    let dir = std::env::temp_dir().join(format!("reylo-lsp-clickhouse-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("package.json"), "{}").unwrap();
    std::fs::write(dir.join(".env"), format!("DATABASE_URL=clickhouse+{url}\n")).unwrap();
    let uri = format!("file://{}", dir.join("q.sql").display());
    let mut client = Client::start(&dir);

    let query = "SELECT id, nick FROM users WHERE id = {id:UInt64} LIMIT 1\n";
    client.open(&uri, query);
    let until = Instant::now() + Duration::from_secs(30);
    let summary = loop {
        let answer = client.at("textDocument/hover", &uri, query, "SELECT", false);
        let value = answer["contents"]["value"].as_str().unwrap_or("").to_string();
        if value.contains("at most one") || Instant::now() > until {
            break value;
        }
        let _ = client.receive(Instant::now() + Duration::from_millis(100));
    };
    assert!(summary.contains("SELECT (at most one)") && summary.contains("id: UInt64"), "{summary}");

    let table = client.hover_until(&uri, query, "users", |v| v.contains("id UInt64"));
    assert_eq!(sql_of(&table), "users (\n  id UInt64,\n  name String,\n  nick String?\n)", "{table}");

    client.change(&uri, 2, "SELECT nope FROM users");
    let found = client.wait_for(&uri, "nope");
    assert!(found[0]["code"].is_string() && !found[0]["message"].as_str().unwrap().ends_with(')'), "{found}");

    let typing = "SELECT u. FROM users u";
    client.change(&uri, 3, typing);
    assert_eq!(labels(&client.complete(&uri, typing, "u.")), ["id", "name", "nick"]);
    let from = "SELECT id FROM ";
    client.change(&uri, 4, from);
    assert_eq!(labels(&client.at("textDocument/completion", &uri, from, "FROM ", true)), ["users"]);
    client.finish();

    run(&admin, &format!("DROP DATABASE IF EXISTS {name}"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// `reylo run` of `sql` in `dir`, its output.
fn run_in(dir: &Path, sql: &str) -> String {
    let ran = Command::new(env!("CARGO_BIN_EXE_reylo")).args(["run", sql]).current_dir(dir).env_remove("DATABASE_URL").output().unwrap();
    assert!(ran.status.success(), "{sql}: {}{}", String::from_utf8_lossy(&ran.stdout), String::from_utf8_lossy(&ran.stderr));
    format!("{}{}", String::from_utf8_lossy(&ran.stdout), String::from_utf8_lossy(&ran.stderr))
}

/// A statement whose describe waits on another session's lock until the editor's `lock_timeout`
/// gets no error over it: the server's log says why, and the statement is analyzed once the lock is
/// gone. On the server `REYLO_TEST_PG` names, skipped without one.
#[test]
fn a_statement_behind_another_sessions_lock_waits_rather_than_shows_an_error() {
    let Ok(url) = std::env::var("REYLO_TEST_PG") else { return };
    let dir = std::env::temp_dir().join(format!("reylo-lsp-locked-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("reylo")).unwrap();
    std::fs::write(dir.join("package.json"), "{}").unwrap();
    std::fs::write(dir.join(".env"), format!("DATABASE_URL={url}\n")).unwrap();
    let project = Project(dir);
    let table = format!("lsp_locked_{}", std::process::id());
    run_in(&project.0, &format!("drop table if exists {table}; create table {table} (id int primary key, name text not null)"));
    // Another session holds the table's lock for longer than the editor waits for one.
    let mut holder = Command::new(env!("CARGO_BIN_EXE_reylo")).args(["run", &format!("begin; lock table {table} in access exclusive mode; select pg_sleep(60)")]).current_dir(&project.0).env_remove("DATABASE_URL").stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    let held = format!("select 'held-' || count(*) as h from pg_locks where relation = '{table}'::regclass and mode = 'AccessExclusiveLock'");
    let until = Instant::now() + Duration::from_secs(30);
    while !run_in(&project.0, &held).contains("held-1") {
        assert!(Instant::now() < until, "the lock was never taken");
        std::thread::sleep(Duration::from_millis(100));
    }

    let mut client = Client::start(&project.0);
    let uri = project.uri("q.sql");
    let text = format!("select id, name from {table}\n");
    client.open(&uri, &text);
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        let message = client.receive(until).expect("no log of the lock");
        if message["method"] == "window/logMessage" && message["params"]["message"].as_str().unwrap().contains("locked by another session") {
            break;
        }
    }
    assert!(client.diagnostics.iter().filter(|(u, _)| *u == uri).all(|(_, d)| d.as_array().unwrap().is_empty()), "{:?}", client.diagnostics);

    // The holding session ends, which a client stopped mid-`pg_sleep` would not end until it woke.
    run_in(&project.0, &format!("select pg_terminate_backend(pid) from pg_locks where relation = '{table}'::regclass and mode = 'AccessExclusiveLock'"));
    let _ = holder.wait();
    let until = Instant::now() + Duration::from_secs(40);
    loop {
        let hover = client.at("textDocument/hover", &uri, &text, "name", false);
        if hover["contents"]["value"].as_str().unwrap_or("").contains("In this result") {
            break;
        }
        assert!(Instant::now() < until, "never analyzed once the lock was gone: {hover}");
        let _ = client.receive(Instant::now() + Duration::from_millis(200));
    }
    assert!(client.diagnostics.iter().filter(|(u, _)| *u == uri).all(|(_, d)| d.as_array().unwrap().is_empty()), "{:?}", client.diagnostics);
    client.finish();
    run_in(&project.0, &format!("drop table {table}"));
}

/// A table's hover and a statement's read each column alike, as its declaration names it, and a JSON value the statement builds keeps its shape.
#[test]
fn a_column_reads_as_declared_in_every_hover_on_sqlite() {
    let schema = "create table items (id integer primary key, name varchar(255) not null, price numeric(10,2), note text, data blob);\n";
    let project = Project::with("declared", schema);
    let mut client = Client::start(&project.0);
    let uri = project.uri("q.sql");
    client.open(&uri, "select 1\n");
    let columns = client.agree(&uri, "items");
    let expected: Vec<(String, String)> = [("id", "INTEGER"), ("name", "varchar(255)"), ("price", "numeric(10,2)?"), ("note", "TEXT?"), ("data", "BLOB?")].iter().map(|(n, t)| (n.to_string(), t.to_string())).collect();
    assert_eq!(columns, expected);

    let built = "select json_object('id', id, 'note', note) as doc, upper(note) as loud from items\n";
    client.change(&uri, 200, built);
    let summary = client.hover_until(&uri, built, "select", |v| v.contains("doc:"));
    let lines: Vec<&str> = sql_lines(&summary).collect();
    assert!(lines.iter().any(|l| l.starts_with("doc: json {") && l.contains("id: INTEGER") && l.contains("note: TEXT?")), "{summary}");
    assert!(lines.contains(&"loud: TEXT?"), "{summary}");
    assert!(!summary.contains("UTF-8") && !summary.contains("ill-formed"), "{summary}");
    client.finish();
}

/// A project whose database is the server at `url`, for a test that skips without one.
fn server_project(name: &str, url: &str) -> Project {
    let dir = std::env::temp_dir().join(format!("reylo-lsp-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("reylo")).unwrap();
    std::fs::write(dir.join("package.json"), "{}").unwrap();
    std::fs::write(dir.join(".env"), format!("DATABASE_URL={url}\n")).unwrap();
    Project(dir)
}

/// On Postgres, the server `REYLO_TEST_PG` names: the hovers read each type as a declaration writes it, alike in a table and a statement, and a database error's message leaves its SQLSTATE to the diagnostic's code. Skipped without one.
#[test]
fn a_column_reads_as_declared_in_every_hover_on_postgres() {
    let Ok(url) = std::env::var("REYLO_TEST_PG") else { return };
    let project = server_project("declared-pg", &url);
    let (users, posts) = (format!("lsp_users_{}", std::process::id()), format!("lsp_posts_{}", std::process::id()));
    run_in(&project.0, &format!("drop table if exists {posts}; drop table if exists {users}; create table {users} (id integer primary key, name text not null); create table {posts} (id integer primary key, author_id integer not null references {users}(id), title text not null, body text, published_at timestamptz, code varchar(255), price numeric(10,2), at timestamp(3), tags text[])"));
    let mut client = Client::start(&project.0);
    let uri = project.uri("q.sql");
    let query = format!("select u.id, u.name, p.title, p.published_at\nfrom {users} u\nleft join {posts} p on p.author_id = u.id\nwhere u.id = :id\n");
    client.open(&uri, &query);
    let summary = client.hover_until(&uri, &query, "select", |v| v.contains("-- SELECT"));
    assert_eq!(sql_of(&summary), "-- SELECT (many)\n-- param id: int4\nid: int4\nname: text\ntitle: text?\npublished_at: timestamptz?", "{summary}");
    let table = client.hover_until(&uri, &query, &posts, |v| v.contains("title text"));
    assert_eq!(sql_of(&table), format!("{posts} (\n  id int4,\n  author_id int4,\n  title text,\n  body text?,\n  published_at timestamptz?,\n  code varchar(255)?,\n  price numeric(10,2)?,\n  at timestamp(3)?,\n  tags text?[]?\n)"), "{table}");
    client.agree(&uri, &posts);

    let built = format!("select u.id, (select json_agg(json_build_object('title', p.title, 'body', p.body)) from {posts} p where p.author_id = u.id) as posts from {users} u\n");
    client.change(&uri, 200, &built);
    let summary = client.hover_until(&uri, &built, "select", |v| v.contains("posts:"));
    // The subquery's aggregate is NULL where there are no rows, and the parentheses keep that `?` off the shape.
    assert!(sql_lines(&summary).any(|l| l == "posts: (json { title: text, body: text? }[])?"), "{summary}");
    assert!(!summary.contains("¬NUL"), "{summary}");

    let typo = format!("select u.nmae from {users} u\n");
    client.change(&uri, 300, &typo);
    let found = client.wait_for(&uri, "column u.nmae does not exist");
    assert_eq!(found[0]["code"], "42703", "{found}");
    assert_eq!(found[0]["message"], "column u.nmae does not exist", "{found}");
    client.finish();
    run_in(&project.0, &format!("drop table {posts}; drop table {users}"));
}

/// On MySQL, the server `REYLO_TEST_MYSQL` names, as on Postgres; a MySQL error's name, which the message gives, is left out as its number is the diagnostic's code. Skipped without one.
#[test]
fn a_column_reads_as_declared_in_every_hover_on_mysql() {
    let Ok(server) = std::env::var("REYLO_TEST_MYSQL") else { return };
    let name = format!("reylo_lsp_{}", std::process::id());
    let project = server_project("declared-mysql", &server);
    run_in(&project.0, &format!("drop database if exists {name}; create database {name}"));
    std::fs::write(project.0.join(".env"), format!("DATABASE_URL={}/{name}\n", server.trim_end_matches('/'))).unwrap();
    run_in(&project.0, "create table items (id int unsigned primary key, name varchar(255) not null, price decimal(10,2), note text, kind enum('a','b'))");
    let mut client = Client::start(&project.0);
    let uri = project.uri("q.sql");
    client.open(&uri, "select 1\n");
    let columns = client.agree(&uri, "items");
    let expected: Vec<(String, String)> = [("id", "int unsigned"), ("name", "varchar(255)"), ("price", "decimal(10,2)?"), ("note", "text?"), ("kind", "enum('a', 'b')?")].iter().map(|(n, t)| (n.to_string(), t.to_string())).collect();
    assert_eq!(columns, expected);

    let typo = "select nmae from items\n";
    client.change(&uri, 300, typo);
    let found = client.wait_for(&uri, "Unknown column 'nmae'");
    assert_eq!(found[0]["code"], "1054", "{found}");
    assert_eq!(found[0]["message"], "Unknown column 'nmae' in 'field list'", "{found}");
    client.finish();
    run_in(&project.0, &format!("drop database {name}"));
}
