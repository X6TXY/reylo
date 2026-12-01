// The app's own Postgres and MySQL clients as the connection `migrate(client)` runs its deploy on
// (src/migrate-host.ts): one session of theirs for the whole run, every value read as text, as Rust's
// `reylo::migrate!()` reads them through sqlx (rust/reylo/src/migrate.rs). A pooled session the run
// changed is closed rather than handed back, as there: a migration's `SET` would outlive the run.
// postgres.js closes no reserved session, so its settings are reset and its session locks released
// before it goes back to the pool.
// A connection the app holds itself is left as the run leaves it: its own locks and settings stay,
// the deploy sets back what it sets itself, a migration's own `SET` stays too, and a run that stops
// partway is released (src/migrate.ts).
import { HostFailure, type HostConnection, type RowSet } from "./migrate-host.ts";

/** A connection taken from the app's client, and what gives it back once the run is done. */
export type Taken = { connection: HostConnection; done(): Promise<void> };

type Any = Record<string, any>;
const has = (c: unknown, ...names: string[]): c is Any => (typeof c === "object" || typeof c === "function") && c !== null && names.every((n) => typeof (c as Any)[n] === "function");

/** Whether `c` is a client `migrate(client)` takes: `pg`'s Pool or Client, postgres.js's `sql`, or a `mysql2` pool or connection. */
export function isServerClient(c: unknown): c is object {
  return isPgPool(c) || isPgClient(c) || isPostgresJs(c) || mysql2Promise(c) !== undefined;
}

const isPgPool = (c: unknown): c is Any => has(c, "connect", "query") && typeof (c as Any).totalCount === "number";
const isPgClient = (c: unknown): c is Any => has(c, "connect", "query") && typeof (c as Any).connectionParameters === "object";
// Bun.sql has `unsafe` and `reserve` too; `commitDistributed` tells it apart.
const isPostgresJs = (c: unknown): c is Any => has(c, "unsafe", "reserve", "begin") && typeof (c as Any).commitDistributed !== "function";

/**
 * A `mysql2` pool or connection, through its promise API, as src/decode-mysql.ts reads one: the
 * callback API's objects have `promise()`, the promise API's don't. mariadb's have `batch`.
 */
function mysql2Promise(c: unknown): Any | undefined {
  if (!has(c, "query", "execute") || has(c, "batch")) return undefined;
  const client: Any = has(c, "promise") ? (c as Any).promise() : (c as Any);
  const config = client.pool?.config?.connectionConfig ?? client.connection?.config ?? client.config;
  return typeof config === "object" && config !== null && ("host" in config || "socketPath" in config) ? client : undefined;
}

/** A URL for messages and the pooler check: the user, the host, the port and the database, never the password. */
function shown(scheme: string, o: { user?: unknown; username?: unknown; host?: unknown; port?: unknown; database?: unknown; db?: unknown }): string {
  const first = (v: unknown) => (Array.isArray(v) ? v[0] : v);
  const user = first(o.user ?? o.username) ?? "";
  const host = first(o.host) ?? "localhost";
  const port = first(o.port);
  return `${scheme}://${user ? `${encodeURIComponent(String(user))}@` : ""}${host}${port !== undefined && port !== null && port !== "" ? `:${port}` : ""}/${encodeURIComponent(String(o.database ?? o.db ?? ""))}`;
}

// TextDecoder, URL and timers, which every runtime has, typed here since a project's TypeScript lib may not have them.
const globals = globalThis as unknown as {
  TextDecoder: new () => { decode(bytes: Uint8Array): string };
  URL: new (url: string) => { username: string; hostname: string; port: string; pathname: string };
  setTimeout(done: () => void, ms: number): unknown;
  clearTimeout(timer: unknown): void;
};
const decoder = new globals.TextDecoder();

/** The URL of a connection string, for `shown`, with no password; undefined where it isn't one. */
function parsed(url: unknown): { user: string; host: string; port: string; database: string } | undefined {
  if (typeof url !== "string") return undefined;
  try {
    const u = new globals.URL(url);
    return { user: decodeURIComponent(u.username), host: u.hostname, port: u.port, database: decodeURIComponent(u.pathname.slice(1)) };
  } catch {
    return undefined;
  }
}

/** pg's message, with its detail and hint after it, as the command line writes Postgres's errors. */
function pgFailure(e: unknown): HostFailure {
  const err = e as Record<string, unknown> & { message?: string; detail?: string; hint?: string; code?: string };
  let message = String(err.message ?? e);
  if (err.detail) message = `${message} (${err.detail})`;
  // The server's hint is often the way out, which a platform's own refusals give too.
  if (err.hint) message = `${message}. ${err.hint}`;
  // The objects it names: pg's error calls them `constraint` and the rest, postgres.js's `constraint_name`.
  const field = (name: string) => {
    const v = err[name] ?? err[`${name}_name`];
    return typeof v === "string" && v !== "" ? v : undefined;
  };
  const fields = { constraint: field("constraint"), schema: field("schema"), table: field("table"), column: field("column") };
  return new HostFailure(message, typeof err.code === "string" ? err.code : undefined, Object.values(fields).some((v) => v !== undefined) ? fields : undefined);
}


const text = (v: unknown): string | null => (v === null || v === undefined ? null : typeof v === "string" ? v : v instanceof Uint8Array ? decoder.decode(v) : String(v));

/** One value, made the first time it is asked for: a session, taken from the pool once the deploy first needs it, so that a URL it refuses (a pooler's) is refused before anything connects. */
function once<T>(make: () => Promise<T>): { get(): Promise<T>; made(): Promise<T> | undefined } {
  let made: Promise<T> | undefined;
  return { get: () => (made ??= make()), made: () => made };
}

/** The session `migrate(client)` runs on, from the app's client; undefined where it isn't one. */
export async function take(c: unknown): Promise<Taken | undefined> {
  if (isPgPool(c) || isPgClient(c)) {
    const pooled = isPgPool(c);
    // A pooled client the pool has lent emits a lost connection as an error, which with no listener
    // stops the process; the run's own query gives it instead.
    const quiet = () => {};
    const session = once<Any>(async () => {
      const client: Any = pooled ? await c.connect() : (c as Any);
      if (pooled) client.on("error", quiet);
      // The deploy hasn't been run on pg-native's client, which reads results in code of its own.
      if (client.native) {
        if (pooled) client.release();
        throw new TypeError("reylo: migrate can't run on pg's native client: pass it a client of pg's own, as new pg.Pool()");
      }
      return client;
    });
    // Every value as the server sent it: the simple protocol sends text, a boolean as `t` or `f`.
    const types = { getTypeParser: () => (v: string) => v };
    const sets = (result: Any | Any[]): RowSet[] => (Array.isArray(result) ? result : [result]).filter((r) => Array.isArray(r.fields) && r.fields.length).map((r) => ({ columns: r.fields.map((f: Any) => f.name), values: r.rows.map((row: unknown[]) => row.map(text)) }));
    // pg's Pool keeps its options as given: a client of its own, which connects to nothing until asked,
    // reads them as pg does, the environment's PGHOST and a connection string included.
    const options: Any = pooled ? (typeof (c as Any).Client === "function" ? new (c as Any).Client((c as Any).options).connectionParameters : undefined) ?? { ...((c as Any).options ?? {}), ...parsed((c as Any).options?.connectionString) } : (c as Any).connectionParameters ?? {};
    return {
      connection: {
        dialect: "postgres",
        url: shown("postgres", options),
        rows: async (sql) => sets(await (await session.get()).query({ text: sql, rowMode: "array", types }).catch((e: unknown) => Promise.reject(pgFailure(e)))),
        exec: async (sql) => void (await (await session.get()).query({ text: sql, types }).catch((e: unknown) => Promise.reject(pgFailure(e)))),
        execWith: async (sql, params) => void (await (await session.get()).query({ text: sql, values: [...params], types }).catch((e: unknown) => Promise.reject(pgFailure(e)))),
      },
      done: async () => {
        const client: Any | undefined = await session.made()?.catch(() => undefined);
        if (!client) return;
        if (!pooled) return;
        // Closed rather than handed back, and only once it has closed does the run end: a session
        // still closing when the app's next step ends it would raise its error on the pool.
        const pool = c as Any;
        await new Promise<void>((done) => {
          // At most a few seconds, whatever the pool does.
          const timer = globals.setTimeout(() => finish(), 5000);
          const finish = () => {
            globals.clearTimeout(timer);
            pool.removeListener("remove", on);
            done();
          };
          const on = (gone: unknown) => gone === client && finish();
          pool.on("remove", on);
          client.release(true);
        });
      },
    };
  }
  if (isPostgresJs(c)) {
    // postgres.js 3 throws outside any promise, which stops the process, when a statement is sent on
    // a reserved connection the server has closed, and it gets no more fixes; 4 has `stats`.
    if (!("stats" in (c as Any))) throw new TypeError("reylo: migrate runs on postgres.js 4 or later: postgres.js 3 stops the app's process when a connection closes under a reserved session, so upgrade it to run the migrations on it");
    const transform: Any = (c as Any).options?.transform ?? {};
    if (transform.column?.from || transform.row?.from) throw new TypeError("reylo: migrate can't run on a postgres.js client whose transform renames columns or changes rows, since the deploy reads its own columns by name: pass it one made without transform, as postgres(url)");
    const session = once<Any>(() => (c as Any).reserve());
    const sets = (result: Any): RowSet[] => {
      const all: Any[] = Array.isArray(result) && result.length && Array.isArray(result[0]) && "columns" in (result[0] as object) ? result : [result];
      return all.filter((r) => Array.isArray(r.columns) && r.columns.length).map((r) => ({ columns: r.columns.map((col: Any) => col.name), values: Array.from(r as unknown as ArrayLike<unknown[]>, (row) => row.map(text)) }));
    };
    const options: Any = (c as Any).options ?? {};
    // The failure that ended the session, after which nothing is sent on it again: the socket's own
    // failure, postgres.js's word that the connection closed, or an error the server ends the
    // session with, by its severity (FATAL, PANIC) and not its code.
    let lost: unknown;
    const ends = (e: unknown) => {
      const { code, errno, severity } = (e ?? {}) as { code?: unknown; errno?: unknown; severity?: unknown };
      return errno !== undefined || severity === "FATAL" || severity === "PANIC" || (typeof code === "string" && ["CONNECTION_CLOSED", "CONNECTION_ENDED", "CONNECTION_DESTROYED"].includes(code));
    };
    const use = async <T>(statement: (reserved: Any) => Promise<T>): Promise<T> => {
      if (lost !== undefined) throw pgFailure(lost);
      const reserved = await session.get();
      try {
        return await statement(reserved);
      } catch (e) {
        if (ends(e)) lost = e;
        throw pgFailure(e);
      }
    };
    return {
      connection: {
        dialect: "postgres",
        url: shown("postgres", { user: options.user, host: options.host, port: options.port, database: options.database }),
        // The simple protocol, as the command line's client sends a script: several statements in
        // one, each value as the server's text (`raw`).
        rows: (sql) => use(async (reserved) => sets(await (reserved.unsafe(sql) as Any).simple().raw())),
        exec: (sql) => use(async (reserved) => void (await (reserved.unsafe(sql) as Any).simple())),
        execWith: (sql, params) => use(async (reserved) => void (await reserved.unsafe(sql, [...params]))),
      },
      done: async () => {
        const reserved: Any | undefined = await session.made()?.catch(() => undefined);
        if (!reserved) return;
        if (lost !== undefined) return reserved.release();
        // Back to the pool as another of the app's queries would find it: no setting, and no session
        // lock a migration took, which would stop the sessions that wait for it.
        await (reserved.unsafe("reset all; select pg_advisory_unlock_all()") as Any).simple().catch(() => undefined);
        reserved.release();
      },
    };
  }
  const mysql = mysql2Promise(c);
  if (mysql) {
    const pooled = typeof mysql.getConnection === "function";
    const session = once<Any>(async () => {
      const conn: Any = pooled ? await mysql.getConnection() : mysql;
      // A transaction the app has open, which a migration's DDL would commit with its work: MySQL
      // says so in the status of its reply to any statement (SERVER_STATUS_IN_TRANS), as no table
      // of its says reliably. Refused before anything else is sent.
      // A pooled session the check refuses, or fails on, is closed here, as every pooled session the
      // run took is: the run holds no other hold on it.
      try {
        const [reply] = (await conn.query({ sql: "do 0", ...asWritten }).catch(fail)) as [{ serverStatus?: number }];
        if (((reply?.serverStatus ?? 0) & 1) !== 0) throw new HostFailure("the client's session is inside a transaction it opened, which the deploy would end: run the migrations outside it, before the transaction begins");
      } catch (e) {
        if (pooled) conn.destroy();
        throw e;
      }
      return conn;
    });
    const config: Any = mysql.pool?.config?.connectionConfig ?? mysql.connection?.config ?? mysql.config ?? {};
    // A `queryFormat` of the app's would be handed each migration's text to rewrite.
    if (typeof config.queryFormat === "function") throw new TypeError("reylo: migrate can't run on a mysql2 client with a queryFormat of its own, which would rewrite each migration's SQL: pass it one made without queryFormat");
    const fail = (e: unknown) => {
      const err = e as { sqlMessage?: string; message?: string; errno?: number };
      return Promise.reject(new HostFailure(err.sqlMessage ?? String(err.message ?? e), typeof err.errno === "number" ? String(err.errno) : undefined));
    };
    // Each value as the server's text, as mysql_async and sqlx read MySQL's text protocol. Every
    // statement goes as written, whatever the app's `namedPlaceholders`: a migration's `:name`,
    // in a comment or a string, is no placeholder of mysql2's.
    const typeCast = (field: { string(): string | null }) => field.string();
    const asWritten = { namedPlaceholders: false };
    return {
      connection: {
        dialect: "mysql",
        url: shown("mysql", config),
        rows: async (sql) => {
          // Positionally, whatever the app's own `nestTables`.
          const [rows, fields] = (await (await session.get()).query({ sql, rowsAsArray: true, nestTables: false, typeCast, ...asWritten }).catch(fail)) as [unknown[][], Any[] | undefined];
          return Array.isArray(fields) && fields.length ? [{ columns: fields.map((f) => f.name), values: rows.map((row) => row.map(text)) }] : [];
        },
        exec: async (sql) => void (await (await session.get()).query({ sql, ...asWritten }).catch(fail)),
        // Bound by the server, as the command line binds them: mysql2's own escaping doesn't follow
        // the session's sql_mode (NO_BACKSLASH_ESCAPES), which the run sets to the server's.
        execWith: async (sql, params) => {
          const conn = await session.get();
          await conn.execute({ sql, ...asWritten }, [...params]).catch((e: { errno?: number }) => (e?.errno === 1295 ? conn.query({ sql, ...asWritten }, [...params]) : Promise.reject(e))).catch(fail);
        },
      },
      done: async () => {
        const conn: Any | undefined = await session.made()?.catch(() => undefined);
        if (!conn) return;
        if (pooled) conn.destroy();
      },
    };
  }
  return undefined;
}
