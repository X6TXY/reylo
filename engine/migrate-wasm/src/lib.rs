//! Reylo Migrate's `deploy` and `status`, built for WebAssembly, run on a connection the host holds:
//! the app's own, in JavaScript `migrate(client)` (src/migrate-host.ts). The module never waits on
//! anything itself. A run is a future the host polls: each time it stops, it has a request for the
//! host (the rows of a statement, a statement to run, a pause), which the host answers before it
//! polls again. Nothing here is JavaScript's, so any host that can call a module's exports drives it.
//!
//! The calls, every text UTF-8 JSON in the module's memory, written where `reylo_alloc` gave room:
//! - `reylo_start(ptr, len) -> handle`: a run, of `{ "command": "deploy" | "status" | "release", "dialect":
//!   "postgres" | "mysql" | "sqlite", "url", "files": [[name, text]], "lock", "schema", "oldLock" }`,
//!   `oldLock` true where the lock's name before 0.8.0 is beside the files, and `exclude` the project
//!   file's `migrate.exclude`. `release` takes no files:
//!   it puts back a session a run that stopped partway left, out of any transaction, without its lock.
//! - `reylo_poll(handle) -> 0 | 1`: 0 where it waits on the request `reylo_request` gives, 1 where it
//!   has finished and `reylo_result` gives its outcome.
//! - `reylo_request(handle) -> u64`: `{ "op": "rows" | "exec", "sql" }`, `{ "op": "execWith", "sql",
//!   "params": [text] }` or `{ "op": "sleep", "ms" }`, as the pointer in the high 32 bits and the
//!   length in the low 32.
//! - `reylo_answer(handle, ptr, len)`: `{ "sets": [{ "columns": [name], "values": [[text | null]] }] }`
//!   for `rows`, a set per statement that returned rows, `{}` for the others, or `{ "error": message,
//!   "code" }` with the server's code where it gave one (a SQLSTATE, a MySQL error number), and on
//!   Postgres the objects the error names, `"constraint"`, `"schema"`, `"table"` and `"column"`.
//! - `reylo_result(handle) -> u64`: `{ "code", "lines", "problems", "result" }`, or `{ "error" }`
//!   where the run couldn't go on.
//! - `reylo_end(handle)`, and `reylo_alloc(len)` and `reylo_free(ptr, len)` for the host's texts.
//! - `reylo_panic() -> u64`: the message of the panic that stopped the module, which a host reads
//!   once a call has trapped, and calls nothing else after.
//! - `reylo_config(ptr, len) -> u64`: a project file's text read as the engine's `config` request
//!   answers it, `{ "status": "config", "config" }` or `{ "status": "configError", "error" }`, for a
//!   host with no engine that has to find the project's migrations.
//!
//! - `reylo_abi() -> u32`: the version of these calls, [`ABI`], which a host checks before any other.
//!
//! The one import is the clock, `reylo.reylo_now_ms() -> f64` (`reylo-migrate`'s `time`).

use reylo_migrate::db::{Answer, Db, Row, Session};
use reylo_migrate::{Dialect, Embedded, Error, Options};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

/// What a run asks of its host and what the host answered, between two polls.
#[derive(Default)]
struct Exchange {
    request: Option<String>,
    answer: Option<String>,
}

/// Holds what isn't `Send` where `reylo-migrate` asks for it: a WebAssembly module has one thread, and
/// a native build of this crate (its tests) polls each run on the thread that made it.
struct OneThread<T>(T);
// SAFETY: see above; nothing of a run leaves the thread that polls it.
unsafe impl<T> Send for OneThread<T> {}

impl<T: Future> Future for OneThread<T> {
    type Output = T::Output;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T::Output> {
        // SAFETY: the inner future is never moved out of the pinned wrapper.
        unsafe { self.map_unchecked_mut(|s| &mut s.0) }.poll(cx)
    }
}

/// A request, made on the first poll, and its answer, read on the poll after the host gave it.
struct Ask {
    exchange: Rc<RefCell<Exchange>>,
    request: Option<String>,
}

impl Future for Ask {
    type Output = Result<Value, Error>;
    fn poll(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Self::Output> {
        if let Some(request) = self.request.take() {
            let mut exchange = self.exchange.borrow_mut();
            exchange.answer = None;
            exchange.request = Some(request);
            return Poll::Pending;
        }
        let Some(answer) = self.exchange.borrow_mut().answer.take() else { return Poll::Pending };
        Poll::Ready(match serde_json::from_str::<Value>(&answer) {
            Ok(v) => match v.get("error") {
                Some(e) => {
                    let text = |key: &str| v[key].as_str().map(String::from);
                    let fields = ["constraint", "schema", "table", "column"].iter().any(|k| v[*k].is_string()).then(|| Box::new(reylo_migrate::Fields { constraint: text("constraint"), schema: text("schema"), table: text("table"), column: text("column") }));
                    Err(Error {
                        message: e.as_str().map(String::from).unwrap_or_else(|| e.to_string()),
                        code: text("code").or_else(|| v["code"].as_i64().map(|n| n.to_string())),
                        fields,
                    })
                }
                None => Ok(v),
            },
            Err(e) => Err(Error::new(format!("the host's answer is not JSON: {e}"))),
        })
    }
}

/// The host's connection, as the migrations' code runs statements on it.
struct Hosted {
    dialect: Dialect,
    exchange: Rc<RefCell<Exchange>>,
}

// SAFETY: a WebAssembly module has one thread, and a native build of this crate (its tests) polls each
// run on the thread that made it, so the session's shared exchange never crosses threads.
unsafe impl Send for Hosted {}

impl Hosted {
    fn ask(&self, request: Value) -> OneThread<Ask> {
        OneThread(Ask { exchange: self.exchange.clone(), request: Some(request.to_string()) })
    }
}

/// The rows of a `rows` answer, each value as text, each statement's after the one before's.
fn rows_of(answer: &Value) -> Result<Vec<Row>, Error> {
    let sets = answer["sets"].as_array().ok_or_else(|| Error::new("the host's answer has no sets of rows".into()))?;
    let mut rows = Vec::new();
    for set in sets {
        let columns: Vec<String> = set["columns"].as_array().map(|c| c.iter().map(|n| n.as_str().unwrap_or_default().to_string()).collect()).unwrap_or_default();
        for row in set["values"].as_array().into_iter().flatten() {
            rows.push(Row::new(columns.clone(), row.as_array().map(|r| r.iter().map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default()));
        }
    }
    Ok(rows)
}

impl Session for Hosted {
    fn dialect(&self) -> Dialect {
        self.dialect
    }
    fn rows<'a>(&'a mut self, sql: &'a str) -> Answer<'a, Vec<Row>> {
        let ask = self.ask(json!({ "op": "rows", "sql": sql }));
        Box::pin(OneThread(async move { rows_of(&ask.await?) }))
    }
    fn exec<'a>(&'a mut self, sql: &'a str) -> Answer<'a, ()> {
        let ask = self.ask(json!({ "op": "exec", "sql": sql }));
        Box::pin(OneThread(async move { ask.await.map(drop) }))
    }
    fn exec_with<'a>(&'a mut self, sql: &'a str, params: &'a [&'a str]) -> Answer<'a, ()> {
        let ask = self.ask(json!({ "op": "execWith", "sql": sql, "params": params }));
        Box::pin(OneThread(async move { ask.await.map(drop) }))
    }
    fn sleep<'a>(&'a mut self, ms: u64) -> Answer<'a, ()> {
        let ask = self.ask(json!({ "op": "sleep", "ms": ms }));
        Box::pin(OneThread(async move { ask.await.map(drop) }))
    }
}

/// A run in progress, or its outcome once it has one.
struct Run {
    future: Option<Pin<Box<dyn Future<Output = Result<Value, Error>>>>>,
    exchange: Rc<RefCell<Exchange>>,
    outcome: Option<String>,
    /// The text `reylo_request` or `reylo_result` last gave, kept until the next call.
    given: String,
}

thread_local! {
    static RUNS: RefCell<HashMap<u32, Run>> = RefCell::new(HashMap::new());
    static NEXT: RefCell<u32> = const { RefCell::new(0) };
    /// The message of the panic that stopped the module, which a trap carries none of.
    static PANIC: RefCell<String> = const { RefCell::new(String::new()) };
    /// What `reylo_config` last gave, kept until its next call.
    static CONFIG: RefCell<String> = const { RefCell::new(String::new()) };
}

#[derive(Clone, Copy)]
enum Command {
    Deploy,
    Status,
    Release,
}

/// The run's options and files, read from the host's request.
fn options(request: &Value) -> Result<(Options, Dialect, Command), String> {
    let dialect = match request["dialect"].as_str() {
        Some("postgres") => Dialect::Postgres,
        Some("mysql") => Dialect::Mysql,
        Some("sqlite") => Dialect::Sqlite,
        other => return Err(format!("no database named {other:?}")),
    };
    let command = match request["command"].as_str() {
        Some("deploy") => Command::Deploy,
        Some("status") => Command::Status,
        Some("release") => Command::Release,
        other => return Err(format!("no command named {other:?}")),
    };
    let text = |key: &str| request[key].as_str().map(String::from);
    // The project file's `migrate.exclude`, as the engine read it.
    let exclude = match request.get("exclude") {
        Some(v) if !v.is_null() => serde_json::from_value(v.clone()).map_err(|e| format!("migrate.exclude: {e}"))?,
        _ => Default::default(),
    };
    let files = request["files"].as_array().map(|files| files.iter().filter_map(|f| Some((f[0].as_str()?.to_string(), f[1].as_str().unwrap_or_default().to_string()))).collect()).unwrap_or_default();
    // The files are the host's, so no path is read: each names where the command line would find it.
    let home = PathBuf::from("reylo");
    let options = Options {
        url: text("url").unwrap_or_default(),
        shadow_url: None,
        dir: home.join("migrations"),
        schema: home.join("schema.sql"),
        lock: home.join(reylo_migrate::lock::LOCK),
        cache: home.join(".cache"),
        root: PathBuf::new(),
        exclude,
        embedded: Some(Arc::new(Embedded { files, lock: text("lock"), schema: text("schema"), old_lock: request["oldLock"].as_bool().unwrap_or(false) })),
    };
    Ok((options, dialect, command))
}

fn start(request: &str) -> Run {
    let exchange = Rc::new(RefCell::new(Exchange::default()));
    let parsed = serde_json::from_str::<Value>(request).map_err(|e| e.to_string()).and_then(|r| options(&r));
    let (options, dialect, command) = match parsed {
        Ok(p) => p,
        Err(e) => return Run { future: None, exchange, outcome: Some(json!({ "error": e }).to_string()), given: String::new() },
    };
    // A run holds a session, which a transaction pooler shares out: its lock would stay on whichever
    // session the pooler gave it, and stop the next run.
    if let Some(refusal) = reylo_migrate::db::transaction_pooler(&options.url, "") {
        return Run { future: None, exchange, outcome: Some(json!({ "error": refusal }).to_string()), given: String::new() };
    }
    let session = Hosted { dialect, exchange: exchange.clone() };
    let future = async move {
        let mut db = Db::Host(Box::new(session));
        // A transaction the app has open would be ended by the run's own, its work with it: refused
        // before anything is sent that could end it. On Postgres a statement inside one starts after
        // its transaction did. MySQL says so only in its protocol's status, which the host reads.
        let open = match (dialect, command) {
            (Dialect::Postgres, Command::Deploy | Command::Status) => db.rows("select statement_timestamp() <> transaction_timestamp() as open").await?.first().is_some_and(|r| r.flag("open")),
            _ => false,
        };
        if open {
            return Err(Error::new("the client's session is inside a transaction it opened, which the deploy would end: run the migrations outside it, before the transaction begins".into()));
        }
        if let Command::Release = command {
            reylo_migrate::release_on_host(&mut db).await?;
            return Ok(json!({ "code": 0, "lines": [], "problems": [] }));
        }
        // What the run sets on the session is set back before the app's queries use it again.
        let kept = reylo_migrate::db::keep_session(&mut db).await?;
        let run = match command {
            Command::Deploy => reylo_migrate::deploy_on_host(&mut db, &options).await,
            _ => reylo_migrate::status_on_host(&mut db, &options).await,
        };
        let back = reylo_migrate::db::restore_session(&mut db, kept).await;
        let run = run?;
        back?;
        Ok(json!({ "code": run.code, "lines": run.lines, "problems": run.problems, "result": run.result }))
    };
    Run { future: Some(Box::pin(future)), exchange, outcome: None, given: String::new() }
}

/// Polls a run until it asks the host for something or finishes: 0 or 1, as `reylo_poll` answers.
fn poll(run: &mut Run) -> u32 {
    let Some(future) = run.future.as_mut() else { return 1 };
    let mut cx = Context::from_waker(Waker::noop());
    match future.as_mut().poll(&mut cx) {
        Poll::Ready(outcome) => {
            run.future = None;
            run.outcome = Some(match outcome {
                Ok(v) => v.to_string(),
                Err(e) => json!({ "error": e.to_string() }).to_string(),
            });
            1
        }
        Poll::Pending if run.exchange.borrow().request.is_some() => 0,
        // A future that stops with nothing asked would never be woken: nothing in a run waits but on
        // its host.
        Poll::Pending => {
            run.future = None;
            run.outcome = Some(json!({ "error": "the run stopped without asking its host for anything" }).to_string());
            1
        }
    }
}

/// A text as the host reads it: its pointer in the high 32 bits, its length in the low.
fn give(text: &str) -> u64 {
    ((text.as_ptr() as u64) << 32) | text.len() as u64
}

/// # Safety
/// `ptr` and `len` must be what `reylo_alloc` gave, not yet freed nor handed to another call.
unsafe fn bytes_at(ptr: *mut u8, len: usize) -> Box<[u8]> {
    // SAFETY: the caller's; `reylo_alloc` gave a boxed slice of exactly `len` bytes.
    unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(ptr, len)) }
}

/// # Safety
/// As [`bytes_at`], written with UTF-8 by the host.
unsafe fn text_at(ptr: *mut u8, len: usize) -> String {
    // SAFETY: the caller's.
    String::from_utf8_lossy(&unsafe { bytes_at(ptr, len) }).into_owned()
}

/// The version of the calls above, raised by any change a host must follow.
pub const ABI: u32 = 1;

#[no_mangle]
pub extern "C" fn reylo_abi() -> u32 {
    ABI
}

#[no_mangle]
pub extern "C" fn reylo_alloc(len: usize) -> *mut u8 {
    Box::into_raw(vec![0u8; len].into_boxed_slice()) as *mut u8
}

/// # Safety
/// As [`bytes_at`].
#[no_mangle]
pub unsafe extern "C" fn reylo_free(ptr: *mut u8, len: usize) {
    // SAFETY: the caller's.
    drop(unsafe { bytes_at(ptr, len) });
}

/// # Safety
/// As [`text_at`]; the text is the module's from here on.
#[no_mangle]
pub unsafe extern "C" fn reylo_config(ptr: *mut u8, len: usize) -> u64 {
    // SAFETY: the caller's.
    let text = unsafe { text_at(ptr, len) };
    let response = match reylo_engine_core::config::parse(&text) {
        Ok(config) => reylo_engine_core::api::Response::Config { config },
        Err(error) => reylo_engine_core::api::Response::ConfigError { error },
    };
    CONFIG.with(|c| {
        *c.borrow_mut() = serde_json::to_string(&response).unwrap_or_default();
        give(&c.borrow())
    })
}

#[no_mangle]
pub extern "C" fn reylo_panic() -> u64 {
    PANIC.with(|p| give(&p.borrow()))
}

/// # Safety
/// As [`text_at`]; the text is the module's from here on.
#[no_mangle]
pub unsafe extern "C" fn reylo_start(ptr: *mut u8, len: usize) -> u32 {
    // SAFETY: the caller's.
    let request = unsafe { text_at(ptr, len) };
    static HOOK: std::sync::Once = std::sync::Once::new();
    HOOK.call_once(|| std::panic::set_hook(Box::new(|info| PANIC.with(|p| *p.borrow_mut() = info.to_string()))));
    let handle = NEXT.with(|n| {
        let mut n = n.borrow_mut();
        *n += 1;
        *n
    });
    RUNS.with(|runs| runs.borrow_mut().insert(handle, start(&request)));
    handle
}

#[no_mangle]
pub extern "C" fn reylo_poll(handle: u32) -> u32 {
    // Out of the table while it runs, so that a panic in it leaves the table to the calls after.
    let Some(mut run) = RUNS.with(|runs| runs.borrow_mut().remove(&handle)) else { return 1 };
    let polled = poll(&mut run);
    RUNS.with(|runs| runs.borrow_mut().insert(handle, run));
    polled
}

#[no_mangle]
pub extern "C" fn reylo_request(handle: u32) -> u64 {
    RUNS.with(|runs| {
        let mut runs = runs.borrow_mut();
        let Some(run) = runs.get_mut(&handle) else { return 0 };
        run.given = run.exchange.borrow_mut().request.take().unwrap_or_default();
        give(&run.given)
    })
}

/// # Safety
/// As [`text_at`]; the text is the module's from here on.
#[no_mangle]
pub unsafe extern "C" fn reylo_answer(handle: u32, ptr: *mut u8, len: usize) {
    // SAFETY: the caller's.
    let answer = unsafe { text_at(ptr, len) };
    RUNS.with(|runs| {
        if let Some(run) = runs.borrow_mut().get_mut(&handle) {
            run.exchange.borrow_mut().answer = Some(answer);
        }
    });
}

#[no_mangle]
pub extern "C" fn reylo_result(handle: u32) -> u64 {
    RUNS.with(|runs| {
        let mut runs = runs.borrow_mut();
        let Some(run) = runs.get_mut(&handle) else { return 0 };
        run.given = run.outcome.clone().unwrap_or_default();
        give(&run.given)
    })
}

#[no_mangle]
pub extern "C" fn reylo_end(handle: u32) {
    RUNS.with(|runs| runs.borrow_mut().remove(&handle));
}
