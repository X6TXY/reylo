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

    /// Each column of `table`: its type as the table's hover reads it, and as the hover of `select <column> from <table>` reads it.
    fn both_hovers(&mut self, uri: &str, table: &str, columns: &[&str]) -> Vec<(String, String, String)> {
        let mut out = Vec::new();
        let mut version = 1000;
        let mut listed = String::new();
        for column in columns {
            version += 1;
            let text = format!("select {column} from {table}\n");
            self.change(uri, version, &text);
            if listed.is_empty() {
                listed = self.hover_until(uri, &text, table, |v| v.contains(&format!("{table} (")));
            }
            let declared = listed.lines().filter_map(|l| l.strip_prefix("  ")).map(|l| l.trim_end_matches(',')).find_map(|l| l.strip_prefix(&format!("{column} "))).unwrap_or_else(|| panic!("no column {column}: {listed}")).to_string();
            let wanted = format!("\n{column}: ");
            let summary = self.hover_until(uri, &text, "select", |v| v.contains(&wanted));
            let inferred = sql_lines(&summary).find_map(|l| l.strip_prefix(&format!("{column}: "))).unwrap_or_else(|| panic!("no analysis of {column}: {summary}")).to_string();
            out.push((column.to_string(), declared, inferred));
        }
        out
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

/// Holds each column's two hovers to each other: equal, but for the columns `differ` names, each with why the engine reads it otherwise than the catalog declares it, whose hovers must still differ, so that a list that no longer holds fails.
fn agree(rows: &[(String, String, String)], differ: &[(&str, &str)]) {
    let wrong: Vec<String> = rows
        .iter()
        .filter(|(column, declared, inferred)| differ.iter().any(|(c, _)| c == column) == (declared == inferred))
        .map(|(column, declared, inferred)| format!("{column}: the table says {declared}, the statement {inferred}{}", if differ.iter().any(|(c, _)| c == column) { " (listed as differing)" } else { "" }))
        .collect();
    assert!(wrong.is_empty(), "{}\n\nevery column:\n{}", wrong.join("\n"), rows.iter().map(|(c, d, i)| format!("{c}: {d} | {i}")).collect::<Vec<_>>().join("\n"));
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

    let body = client.hover_until(&uri, QUERY, "body", |v| v.contains("posts.body TEXT") && v.contains("In this result"));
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
    run(&Server::of(&url).unwrap(), "CREATE TABLE kinds (u8 UInt8, i64 Int64, f64 Float64, d Decimal(10, 2), dw Decimal(76, 6), s String, fs FixedString(4), lc LowCardinality(String), ns Nullable(String), lcn LowCardinality(Nullable(String)), e8 Enum8('a' = 1, 'b' = 2), e16 Enum16('a' = -300, 'b' = 300), dd Date, dt DateTime, dtu DateTime('UTC'), dt64 DateTime64(3, 'UTC'), uid UUID, ip IPv4, arr Array(String), arrn Array(Nullable(Int32)), m Map(String, UInt32), tup Tuple(x Float64, y String), b Bool) ENGINE = MergeTree ORDER BY u8");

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
    let rows = client.both_hovers(&uri, "kinds", &["u8", "i64", "f64", "d", "dw", "s", "fs", "lc", "ns", "lcn", "e8", "e16", "dd", "dt", "dtu", "dt64", "uid", "ip", "arr", "arrn", "m", "tup", "b"]);
    agree(&rows, &[]);
    let declared: Vec<String> = rows.iter().map(|(c, d, _)| format!("{c} {d}")).collect();
    for want in ["d Decimal(10, 2)", "dw Decimal(76, 6)", "lcn LowCardinality(String)?", "e16 Enum16('a' = -300, 'b' = 300)", "dt64 DateTime64(3, 'UTC')", "arrn Array(Nullable(Int32))"] {
        assert!(declared.iter().any(|d| d == want), "{want}: {declared:?}");
    }

    client.change(&uri, 2, "SELECT nope FROM users");
    let found = client.wait_for(&uri, "nope");
    assert!(found[0]["code"].is_string() && !found[0]["message"].as_str().unwrap().ends_with(')'), "{found}");

    let typing = "SELECT u. FROM users u";
    client.change(&uri, 3, typing);
    assert_eq!(labels(&client.complete(&uri, typing, "u.")), ["id", "name", "nick"]);
    let from = "SELECT id FROM ";
    client.change(&uri, 4, from);
    assert_eq!(labels(&client.at("textDocument/completion", &uri, from, "FROM ", true)), ["kinds", "users"]);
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


/// `reylo run` of `sql` in `dir`, whether it ran: for what a server may not have, as an extension.
fn try_run(dir: &Path, sql: &str) -> bool {
    Command::new(env!("CARGO_BIN_EXE_reylo")).args(["run", sql]).current_dir(dir).env_remove("DATABASE_URL").output().is_ok_and(|o| o.status.success())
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

/// On SQLite, a table's hover and a statement's read each declared type alike, and a JSON value the statement builds keeps its shape.
#[test]
fn a_column_reads_as_declared_in_every_hover_on_sqlite() {
    // A key declared DESC is no rowid, and holds NULL, however a comment splits its declaration.
    let schema = "create table kinds (id integer primary key, n int not null, name varchar(255) not null, price numeric(10,2), note text, data blob, flag boolean, at datetime, doc json, ratio real, anything);\ncreate table descending (id INTEGER PRIMARY KEY /* note */ DESC, n int);\n";
    let project = Project::with("declared", schema);
    let mut client = Client::start(&project.0);
    let uri = project.uri("q.sql");
    client.open(&uri, "select 1\n");
    let rows = client.both_hovers(&uri, "kinds", &["id", "n", "name", "price", "note", "data", "flag", "at", "doc", "ratio", "anything"]);
    agree(&rows, &[]);
    assert_eq!(rows.iter().map(|(c, d, _)| format!("{c} {d}")).collect::<Vec<_>>(), ["id INTEGER", "n INT", "name varchar(255)", "price numeric(10,2)?", "note TEXT?", "data BLOB?", "flag boolean?", "at datetime?", "doc json?", "ratio REAL?", "anything ANY?"]);
    let rows = client.both_hovers(&uri, "descending", &["id", "n"]);
    agree(&rows, &[]);
    assert_eq!(rows[0].1, "INTEGER?");

    let built = "select json_object('id', id, 'odd key', note) as doc, upper(note) as loud from kinds\n";
    client.change(&uri, 2, built);
    let summary = client.hover_until(&uri, built, "select", |v| v.contains("doc:"));
    let lines: Vec<&str> = sql_lines(&summary).collect();
    assert!(lines.contains(&"doc: json { id: INTEGER, \"odd key\": TEXT? }"), "{summary}");
    assert!(lines.contains(&"loud: TEXT?"), "{summary}");
    client.finish();
}

/// On Postgres, the server `REYLO_TEST_PG` names: a table's hover and a statement's read each declared type alike, the example of the editor's guide reads as declared, a JSON value the statement builds keeps its shape, and a database error's message leaves its SQLSTATE to the diagnostic's code. Skipped without one.
#[test]
fn a_column_reads_as_declared_in_every_hover_on_postgres() {
    let Ok(url) = std::env::var("REYLO_TEST_PG") else { return };
    let project = server_project("declared-pg", &url);
    let id = std::process::id();
    let (users, posts, kinds) = (format!("lsp_users_{id}"), format!("lsp_posts_{id}"), format!("lsp_kinds_{id}"));
    let (mood, role, email, address) = (format!("lsp_mood_{id}"), format!("\"LspRole{id}\""), format!("lsp_email_{id}"), format!("lsp_address_{id}"));
    let hstore = try_run(&project.0, "create extension if not exists hstore");
    run_in(&project.0, &format!("drop table if exists {posts}, {users}, {kinds}; drop type if exists {mood}, {role}, {address}; drop domain if exists {email}; create type {mood} as enum ('sad', 'ok'); create type {role} as enum ('ADMIN', 'USER'); create domain {email} as varchar(255) check (value like '%@%'); create type {address} as (street text, zip varchar(10))"));
    run_in(&project.0, &format!("create table {users} (id integer primary key, name text not null); create table {posts} (id integer primary key, author_id integer not null references {users}(id), title text not null, body text, published_at timestamptz)"));
    let mut columns = vec![
        ("i2", "int2".to_string()), ("i4", "int4 not null".into()), ("i8", "int8".into()), ("t", "text".into()), ("v", "varchar(255)".into()), ("vv", "varchar".into()), ("c", "char(5)".into()),
        ("n", "numeric(10,2)".into()), ("nn", "numeric".into()), ("f8", "float8".into()), ("f4", "float4".into()), ("b", "bool".into()), ("d", "date".into()), ("tm", "time(3)".into()), ("tz", "timetz".into()),
        ("ts", "timestamp".into()), ("ts3", "timestamp(3)".into()), ("tstz", "timestamptz".into()), ("tstz0", "timestamptz(0)".into()), ("iv", "interval".into()), ("ivs", "interval second(1)".into()),
        ("u", "uuid".into()), ("jb", "jsonb".into()), ("j", "json".into()), ("by", "bytea".into()), ("ta", "text[]".into()), ("va", "varchar(8)[]".into()), ("ia", "int4[]".into()),
        ("mood", mood.clone()), ("role", role.clone()), ("roles", format!("{role}[]")), ("mail", email.clone()), ("mails", format!("{email}[]")), ("addr", address.clone()),
        ("ip", "inet".into()), ("mac", "macaddr".into()), ("bits", "bit(7)".into()), ("vbits", "varbit(5)".into()), ("r", "int4range".into()), ("tv", "tsvector".into()), ("x", "xml".into()), ("m", "money".into()),
        ("checked", "text check (checked in ('a', 'b'))".into()), ("ov", "oidvector".into()), ("i2v", "int2vector".into()), ("ova", "oidvector[]".into()),
    ];
    if hstore {
        columns.push(("h", "hstore".into()));
    }
    let postgis = try_run(&project.0, "create extension if not exists postgis");
    if postgis {
        columns.push(("geo", "geometry(Point, 4326)".into()));
        columns.push(("geoz", "geometry(LineStringZ)".into()));
    }
    let vector = try_run(&project.0, "create extension if not exists vector");
    if vector {
        columns.push(("vec", "vector(3)".into()));
    }
    run_in(&project.0, &format!("create table {kinds} ({})", columns.iter().map(|(c, t)| format!("{c} {t}")).collect::<Vec<_>>().join(", ")));
    let mut client = Client::start(&project.0);
    let uri = project.uri("q.sql");
    client.open(&uri, "select 1\n");

    let names: Vec<&str> = columns.iter().map(|(c, _)| *c).collect();
    let rows = client.both_hovers(&uri, &kinds, &names);
    agree(&rows, &[("checked", "a CHECK's list of values narrows a column's text, which the table declares as text"), ("mail", "the engine reads a column of a domain as the domain's base type, which keeps its length")]);

    let query = format!("select u.id, u.name, p.title, p.published_at\nfrom {users} u\nleft join {posts} p on p.author_id = u.id\nwhere u.id = :id\n");
    client.change(&uri, 2, &query);
    let summary = client.hover_until(&uri, &query, "select", |v| v.contains("published_at"));
    assert_eq!(sql_of(&summary), "-- SELECT (many)\n-- param id: int4\nid: int4\nname: text\ntitle: text?\npublished_at: timestamptz?", "{summary}");
    let table = client.hover_until(&uri, &query, &posts, |v| v.contains("title text"));
    assert_eq!(sql_of(&table), format!("{posts} (\n  id int4,\n  author_id int4,\n  title text,\n  body text?,\n  published_at timestamptz?\n)"), "{table}");

    let built = format!("select u.id, (select json_agg(json_build_object('title', p.title, 'body', p.body)) from {posts} p where p.author_id = u.id) as posts from {users} u\n");
    client.change(&uri, 3, &built);
    let summary = client.hover_until(&uri, &built, "select", |v| v.contains("posts:"));
    // The subquery's aggregate is NULL where there are no rows, and the parentheses keep that `?` off the shape.
    assert!(sql_lines(&summary).any(|l| l == "posts: (json { title: text, body: text? }[])?"), "{summary}");

    let typo = format!("select u.nmae from {users} u\n");
    client.change(&uri, 4, &typo);
    let found = client.wait_for(&uri, "column u.nmae does not exist");
    assert_eq!(found[0]["code"], "42703", "{found}");
    assert_eq!(found[0]["message"], "column u.nmae does not exist", "{found}");
    client.finish();
    run_in(&project.0, &format!("drop table {posts}, {users}, {kinds}; drop type {mood}, {role}, {address}; drop domain {email}"));
}

/// On MySQL, the server `REYLO_TEST_MYSQL` names: a table's hover and a statement's read each declared type alike, and a MySQL error's name, which the message gives, is left out as its number is the diagnostic's code. Skipped without one.
#[test]
fn a_column_reads_as_declared_in_every_hover_on_mysql() {
    let Ok(server) = std::env::var("REYLO_TEST_MYSQL") else { return };
    let name = format!("reylo_lsp_{}", std::process::id());
    let project = server_project("declared-mysql", &server);
    run_in(&project.0, &format!("drop database if exists {name}; create database {name}"));
    std::fs::write(project.0.join(".env"), format!("DATABASE_URL={}/{name}\n", server.trim_end_matches('/'))).unwrap();
    let columns = [
        ("ti", "tinyint"), ("si", "smallint"), ("mi", "mediumint"), ("i", "int not null"), ("bi", "bigint"), ("iu", "int unsigned"), ("biu", "bigint unsigned"), ("flag", "tinyint(1)"),
        ("amount", "decimal(10,2)"), ("f", "float"), ("d", "double"), ("c", "char(5)"), ("v", "varchar(255)"), ("tt", "tinytext"), ("tx", "text"), ("mt", "mediumtext"), ("lt", "longtext"),
        ("tb", "tinyblob"), ("bl", "blob"), ("mb", "mediumblob"), ("lb", "longblob"), ("bn", "binary(3)"), ("vb", "varbinary(8)"), ("e", "enum('a','b')"), ("st", "set('x','y')"),
        ("dt", "date"), ("dtt", "datetime"), ("dt3", "datetime(3)"), ("ts4", "timestamp(4) null"), ("tm", "time"), ("tm5", "time(5)"), ("y", "year"), ("j", "json"), ("bt", "bit(8)"), ("pt", "point"),
    ];
    run_in(&project.0, &format!("create table items ({})", columns.iter().map(|(c, t)| format!("{c} {t}")).collect::<Vec<_>>().join(", ")));
    let mut client = Client::start(&project.0);
    let uri = project.uri("q.sql");
    client.open(&uri, "select 1\n");
    let names: Vec<&str> = columns.iter().map(|(c, _)| *c).collect();
    let rows = client.both_hovers(&uri, "items", &names);
    agree(&rows, &[("pt", "the prepare names every spatial type GEOMETRY")]);

    let typo = "select nmae from items\n";
    client.change(&uri, 300, typo);
    let found = client.wait_for(&uri, "Unknown column 'nmae'");
    assert_eq!(found[0]["code"], "1054", "{found}");
    assert_eq!(found[0]["message"], "Unknown column 'nmae' in 'field list'", "{found}");
    client.finish();
    run_in(&project.0, &format!("drop database {name}"));
}
