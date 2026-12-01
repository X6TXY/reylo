import { test } from "node:test";
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { appendFileSync, existsSync, mkdirSync, mkdtempSync, readdirSync, realpathSync, renameSync, rmdirSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { createRequire } from "node:module";
import { pathToFileURL } from "node:url";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { nativeBinary } from "../src/native.ts";
import { migrate as migrateAny, type ServerClient } from "../src/migrate.ts";
import { driver, mysqlDatabase, mysqlLive, pgLive, postgresDatabase, ROOT } from "./helpers.ts";

// `migrate(client)` runs Reylo Migrate's own deploy, built to WebAssembly (REYLO_MIGRATE_WASM, which
// a checkout's cargo build or CI's names), on the app's own client. The migrations are made and
// locked by the command line in a project of the test's own, as a developer makes them, and the
// command line's `status` reads what the deploy recorded.

/** `migrate` on a client the tests make untyped. */
const migrate = (client: unknown) => migrateAny(client as ServerClient);

/** A project whose `reylo migrate dev` ran on `dev`: one locked migration, the users table. */
function project(dev: string): { root: string; migration: string } {
  const root = realpathSync(mkdtempSync(join(tmpdir(), "reylo-migrate-client-")));
  writeFileSync(join(root, "package.json"), `{ "type": "module" }`);
  writeFileSync(join(root, ".reylo.yaml"), `direct_url: ${dev}\n`);
  mkdirSync(join(root, "reylo"));
  mkdirSync(join(root, "node_modules"));
  symlinkSync(ROOT, join(root, "node_modules", "reylo"));
  writeFileSync(join(root, "reylo", "schema.sql"), "create table users (id integer primary key, name text not null);\n");
  const env = { ...process.env };
  delete env.CI;
  for (const args of [["new", "users"], ["dev"], ["lock"]]) {
    const r = spawnSync(nativeBinary(), ["migrate", ...args], { cwd: root, encoding: "utf8", env });
    assert.equal(r.status, 0, r.stdout + r.stderr);
  }
  const [migration] = readdirSync(join(root, "reylo", "migrations"));
  return { root, migration: migration! };
}

/**
 * Ends a client of the test's, before its database is dropped. pg's Pool resolves `end()` while its
 * clients' sockets are still closing, and the drop's `force` then ends them, which the pool raises
 * as an error of its own: from here on, the test is done with it, so that error is no failure.
 */
async function closed(client: { end(): Promise<unknown>; on?(event: string, listener: () => void): unknown }) {
  client.on?.("error", () => {});
  await client.end();
}

/** `reylo migrate status` on `url` in the project: 0 where every migration ran as locked. */
function status(root: string, url: string) {
  const r = spawnSync(nativeBinary(), ["migrate", "status", "--url", url], { cwd: root, encoding: "utf8" });
  return { code: r.status, out: r.stdout + r.stderr };
}

// The directory is the process's, so the tests that change it take turns, wherever a runner runs them at once.
let turn: Promise<unknown> = Promise.resolve();

/** Runs `work` in `root`, as an app that starts in its project's directory. */
function inProject<T>(root: string, work: () => Promise<T>): Promise<T> {
  const run = turn.catch(() => undefined).then(async () => {
    const was = process.cwd();
    process.chdir(root);
    try {
      return await work();
    } finally {
      process.chdir(was);
    }
  });
  turn = run;
  return run;
}

test("migrate(client) runs the locked migrations on pg's Pool and Client and on postgres.js, each once, as reylo migrate status reads them", { skip: pgLive }, async () => {
  const dev = await postgresDatabase("mclient_dev");
  const { root, migration } = project(dev.url);
  const pg = driver("pg");
  const postgres = driver("postgres");
  try {
    for (const kind of ["pool", "client", "postgres.js"] as const) {
      const db = await postgresDatabase(`mclient_${kind.replace(".", "")}`);
      const client = kind === "pool" ? new pg.Pool({ connectionString: db.url }) : kind === "client" ? new pg.Client({ connectionString: db.url }) : postgres(db.url, { max: 2, onnotice: () => {} });
      if (kind === "client") await client.connect();
      try {
        assert.deepEqual(await inProject(root, () => migrate(client)), [migration], kind);
        assert.deepEqual(await inProject(root, () => migrate(client)), [], kind);
        assert.deepEqual(await db.sql`select name from __reylo_migrations`.then((rows: { name: string }[]) => rows.map((r) => r.name)), [migration]);
        const s = status(root, db.url);
        assert.equal(s.code, 0, s.out);
        // The app's own queries go on on the same client.
        await (kind === "postgres.js" ? client`select 1` : client.query("select 1"));
      } finally {
        await closed(client);
        await db.drop();
      }
    }
  } finally {
    await dev.drop();
  }
});

test("migrate(client): two instances that start at once run each migration once", { skip: pgLive }, async () => {
  const dev = await postgresDatabase("mclient_dev2");
  const { root, migration } = project(dev.url);
  const db = await postgresDatabase("mclient_race");
  const pg = driver("pg");
  const pools = [new pg.Pool({ connectionString: db.url }), new pg.Pool({ connectionString: db.url })];
  try {
    const ran = await inProject(root, () => Promise.all(pools.map((p) => migrate(p))));
    assert.deepEqual(ran.flat(), [migration]);
  } finally {
    await Promise.all(pools.map((p) => closed(p)));
    await db.drop();
    await dev.drop();
  }
});

test("migrate(client) runs one deploy at a time on one connection of the app's, and hands it back as the app had it, out of any transaction and without the run's lock", { skip: pgLive }, async () => {
  const dev = await postgresDatabase("mclient_dev4");
  const { root, migration } = project(dev.url);
  const db = await postgresDatabase("mclient_one");
  const pg = driver("pg");
  const client = new pg.Client({ connectionString: db.url });
  await client.connect();
  try {
    // The app's own lock and setting, which the run leaves alone.
    await client.query("select pg_advisory_lock(12345)");
    await client.query("set application_name = 'the-app'");
    // A Postgres session takes its advisory lock again while it holds it, so only the order keeps two runs apart.
    const ran = await inProject(root, () => Promise.all([migrate(client), migrate(client)]));
    assert.deepEqual(ran.flat(), [migration]);
    const held = await client.query("select objid::int as id from pg_locks where locktype = 'advisory' and pid = pg_backend_pid()");
    assert.deepEqual(held.rows.map((r: { id: number }) => r.id), [12345]);
    assert.equal((await client.query("show application_name")).rows[0].application_name, "the-app");
    const open = await client.query("select now() = statement_timestamp() as fresh");
    assert.equal(open.rows[0].fresh, true);
  } finally {
    await client.end();
    await db.drop();
    await dev.drop();
  }
});

test("migrate(client) refuses the lock under its name before 0.8.0, a migration it can't read, postgres.js 3, and a postgres.js client whose transform renames columns, running nothing", { skip: pgLive }, async () => {
  const dev = await postgresDatabase("mclient_dev5");
  const { root } = project(dev.url);
  const db = await postgresDatabase("mclient_refused");
  const pg = driver("pg");
  const postgres = driver("postgres");
  const pool = new pg.Pool({ connectionString: db.url });
  const camel = postgres(db.url, { max: 1, transform: postgres.camel });
  try {
    await assert.rejects(inProject(root, () => migrate(camel)), /transform/);
    // postgres.js 3's `sql`, which has no `stats`.
    const three = Object.assign(() => {}, { unsafe() {}, reserve() {}, begin() {}, options: {} });
    await assert.rejects(inProject(root, () => migrate(three)), /postgres\.js 4 or later/);
    // A migration's name the command line can't read as a file.
    const unreadable = join(root, "reylo", "migrations", "20990101000000_later.sql");
    mkdirSync(unreadable);
    await assert.rejects(inProject(root, () => migrate(pool)), /Cannot read reylo\/migrations\/20990101000000_later\.sql/);
    rmdirSync(unreadable);
    renameSync(join(root, "reylo", "reylo.lock"), join(root, "reylo", "reylo-lock.yaml"));
    await assert.rejects(inProject(root, () => migrate(pool)), /reylo-lock\.yaml/);
    assert.deepEqual(await db.sql`select to_regclass('users') as t`.then((rows: { t: unknown }[]) => rows[0]!.t), null);
  } finally {
    await closed(pool);
    await camel.end();
    await db.drop();
    await dev.drop();
  }
});

test("migrate(client) refuses a migration edited after the database ran it, running nothing, with the deploy's problem", { skip: pgLive }, async () => {
  const dev = await postgresDatabase("mclient_dev3");
  const { root, migration } = project(dev.url);
  const db = await postgresDatabase("mclient_edited");
  const pg = driver("pg");
  const pool = new pg.Pool({ connectionString: db.url });
  try {
    await inProject(root, () => migrate(pool));
    appendFileSync(join(root, "reylo", "migrations", migration), "\ncreate table extra (id int);\n");
    await assert.rejects(
      inProject(root, () => migrate(pool)),
      (e: Error & { problems?: { code: string }[] }) => /refused/.test(e.message) && (e.problems ?? []).length > 0,
    );
    assert.deepEqual(await db.sql`select to_regclass('extra') as t`.then((rows: { t: unknown }[]) => rows[0]!.t), null);
  } finally {
    await closed(pool);
    await db.drop();
    await dev.drop();
  }
});

test("migrate(client) refuses a transaction pooler before it connects, saying which connection to use", async () => {
  const root = realpathSync(mkdtempSync(join(tmpdir(), "reylo-migrate-client-")));
  mkdirSync(join(root, "reylo", "migrations"), { recursive: true });
  writeFileSync(join(root, "package.json"), "{}");
  mkdirSync(join(root, "node_modules"));
  symlinkSync(ROOT, join(root, "node_modules", "reylo"));
  // A pool whose host answers no connection: the refusal comes first.
  const pg = (() => {
    try {
      return driver("pg");
    } catch {
      return undefined;
    }
  })();
  if (!pg) return;
  // Named by its fields, and by a connection string, which pg's Pool keeps as given.
  const host = "ep-late-darkness-bb241gty-pooler.c-15.us-east-1.aws.neon.tech";
  for (const pool of [new pg.Pool({ host, database: "neondb", user: "u", connectionTimeoutMillis: 1 }), new pg.Pool({ connectionString: `postgres://u:secret@${host}/neondb`, connectionTimeoutMillis: 1 })]) {
    try {
      await assert.rejects(inProject(root, () => migrate(pool)), (e: Error) => /Neon's pooled connection/.test(e.message) && !e.message.includes("secret"));
    } finally {
      await pool.end();
    }
  }
});

test("migrate(client) runs the locked migrations on a mysql2 pool and connection, each once, as reylo migrate status reads them", { skip: mysqlLive }, async () => {
  const dev = await mysqlDatabase("mclient_dev");
  const { root, migration } = project(dev.url);
  // A comment is no edit to the lock, and its `:id` no placeholder.
  appendFileSync(join(root, "reylo", "migrations", migration), "-- see :id\n");
  const mysql = driver("mysql2/promise");
  try {
    for (const kind of ["pool", "connection"] as const) {
      const db = await mysqlDatabase(`mclient_${kind}`);
      const u = new URL(db.url);
      // The app's own nestTables and namedPlaceholders, past which the run reads its rows and sends
      // each statement as written.
      const options = { host: u.hostname, port: Number(u.port), user: decodeURIComponent(u.username) || "root", password: decodeURIComponent(u.password), database: u.pathname.slice(1), nestTables: true, namedPlaceholders: true };
      const client = kind === "pool" ? mysql.createPool(options) : await mysql.createConnection(options);
      try {
        // The app's own lock wait, which the run sets back on a connection the app holds.
        if (kind === "connection") await client.query("set session lock_wait_timeout = 37");
        assert.deepEqual(await inProject(root, () => migrate(client)), [migration], kind);
        assert.deepEqual(await inProject(root, () => migrate(client)), [], kind);
        if (kind === "connection") assert.equal((await client.query({ sql: "select @@session.lock_wait_timeout as w", nestTables: false }))[0][0].w, 37);
        assert.deepEqual((await db.rows("select name from __reylo_migrations")).map((r) => (r as { name: string }).name), [migration]);
        const s = status(root, db.url);
        assert.equal(s.code, 0, s.out);
        await client.query("select 1");
      } finally {
        await client.end();
        await db.drop();
      }
    }
  } finally {
    await dev.drop();
  }
});

// A Worker can't compile WebAssembly from bytes, so its bundle takes no deploy module, by package.json's
// `#deploy-module` conditions, and `migrate(client)` refuses there; every other bundle takes the module.
test("a Worker's bundle of migrate takes no deploy module and refuses a client, and a server's takes it", async () => {
  const { build } = await import("esbuild");
  const held = async (conditions: string[]) => {
    const { metafile, outputFiles } = await build({ stdin: { contents: `import { migrate } from "./src/index.ts";\nexport default (s) => migrate(s);\n`, resolveDir: ROOT, loader: "ts" }, bundle: true, platform: "neutral", format: "esm", conditions, write: false, metafile: true, logLevel: "silent", external: ["node:*"], absWorkingDir: ROOT });
    // What the bundle does with a client, run here: no module to compile is refused on any runtime.
    const { default: run } = (await import(`data:text/javascript;base64,${Buffer.from(outputFiles![0]!.text).toString("base64")}`)) as { default: (client: unknown) => Promise<unknown> };
    if (conditions.length) await assert.rejects(run({ query() {}, connect() {}, connectionParameters: { host: "h", database: "d" } }), /runs on Node, Bun and Deno, and a Worker can't compile its WebAssembly/);
    return Object.keys(Object.values(metafile.outputs)[0]!.inputs).filter((path) => /^src\/migrate-module/.test(path));
  };
  assert.deepEqual(await held(["workerd", "worker"]), ["src/migrate-module-worker.ts"]);
  assert.deepEqual(await held(["edge-light"]), ["src/migrate-module-worker.ts"]);
  assert.deepEqual(await held([]), ["src/migrate-module.ts"]);
});

// An install with no engine binary reads the project file through the deploy's own module, so a
// project whose migrations live elsewhere deploys those.
test("migrate(client) with no engine installed deploys the migrations of the directory the project file names", { skip: pgLive }, async () => {
  const dev = await postgresDatabase("mclient_dev6");
  const { root, migration } = project(dev.url);
  renameSync(join(root, "reylo"), join(root, "db"));
  // A connection the deploy never reads, since it runs on the app's: its command never runs.
  writeFileSync(join(root, ".reylo.yaml"), `direct_url: $(touch ${join(root, "ran")} && echo ${dev.url})\ndir: db\n`);
  // A different migration where the default directory would be.
  mkdirSync(join(root, "reylo", "migrations"), { recursive: true });
  writeFileSync(join(root, "reylo", "migrations", "init.sql"), "create table wrong (id int);\n");
  const db = await postgresDatabase("mclient_dir");
  const pg = createRequire(join(ROOT, "lab", "drivers", "package.json")).resolve("pg");
  // As a URL, which Node's import takes on Windows too, where an absolute path has a drive letter.
  const app = `import pg from ${JSON.stringify(pathToFileURL(pg).href)};\nimport { migrate } from "reylo";\nconst pool = new pg.Pool({ connectionString: process.env.APP_URL });\nconsole.log(JSON.stringify(await migrate(pool)));\nawait pool.end();\n`;
  writeFileSync(join(root, "app.mjs"), app);
  try {
    const r = spawnSync(process.execPath, ["app.mjs"], { cwd: root, encoding: "utf8", env: { ...process.env, APP_URL: db.url, REYLO_ENGINE_PATH: join(root, "no-engine") } });
    assert.equal(r.status, 0, r.stdout + r.stderr);
    assert.deepEqual(JSON.parse(r.stdout), [migration]);
    assert.deepEqual(await db.sql`select to_regclass('users') is not null as users, to_regclass('wrong') is not null as wrong`.then((rows: { users: boolean; wrong: boolean }[]) => rows[0]), { users: true, wrong: false });
    assert.equal(existsSync(join(root, "ran")), false);
  } finally {
    await db.drop();
    await dev.drop();
  }
});

// A session postgres.js gets back holds no lock a migration took.
test("migrate(client) gives postgres.js its session back without a migration's own lock", { skip: pgLive }, async () => {
  const dev = await postgresDatabase("mclient_dev7");
  const { root, migration } = project(dev.url);
  // No lock: the migrations run in name order.
  rmSync(join(root, "reylo", "reylo.lock"));
  writeFileSync(join(root, "reylo", "migrations", "20990101000000_hold.sql"), "select pg_advisory_lock(44226);\n");
  const db = await postgresDatabase("mclient_entries");
  const postgres = driver("postgres");
  const sql = postgres(db.url, { max: 1, onnotice: () => {} });
  try {
    assert.deepEqual(await inProject(root, () => migrate(sql)), [migration, "20990101000000_hold.sql"]);
    // The pool's one connection, the one the deploy ran on.
    assert.deepEqual(await sql`select count(*)::int as n from pg_locks where locktype = 'advisory' and objid = 44226`.then((rows: { n: number }[]) => rows[0]!.n), 0);
  } finally {
    await sql.end();
    await db.drop();
    await dev.drop();
  }
});

/** Waits until `ready` holds, as a test waits on another session's state. */
async function until(ready: () => Promise<boolean>, what: string) {
  for (let i = 0; i < 200; i++) {
    if (await ready()) return;
    await new Promise((r) => setTimeout(r, 50));
  }
  throw new Error(`never: ${what}`);
}

// A connection lost mid-run rejects the call, and the app goes on: postgres.js stops the process if a
// statement is sent on a reserved connection that has closed, so none is.
test("migrate(client) rejects when its session is ended mid-migration, and the app's client goes on", { skip: pgLive }, async () => {
  const dev = await postgresDatabase("mclient_dev8");
  const { root } = project(dev.url);
  rmSync(join(root, "reylo", "reylo.lock"));
  writeFileSync(join(root, "reylo", "migrations", "20990101000000_slow.sql"), "select pg_sleep(30);\n");
  const pg = driver("pg");
  const postgres = driver("postgres");
  try {
    for (const kind of ["postgres.js", "pool"] as const) {
      const db = await postgresDatabase(`mclient_lost_${kind.replace(".", "")}`);
      const client = kind === "pool" ? new pg.Pool({ connectionString: db.url }) : postgres(db.url, { max: 1, onnotice: () => {} });
      try {
        const ran = inProject(root, () => migrate(client));
        const slow = async () => (await db.sql`select pid from pg_stat_activity where datname = current_database() and query like '%pg_sleep(30)%' and pid <> pg_backend_pid()`) as { pid: number }[];
        await until(async () => (await slow()).length > 0, "the slow migration runs");
        await db.sql`select pg_terminate_backend(${(await slow())[0]!.pid})`;
        await assert.rejects(ran, kind);
        // A new connection of the client's own.
        assert.deepEqual(kind === "pool" ? (await client.query("select 1 as one")).rows : [...(await client`select 1 as one`)], [{ one: 1 }], kind);
      } finally {
        await closed(client);
        await db.drop();
      }
    }
  } finally {
    await dev.drop();
  }
});

// A migration that waits past its lock limit runs again after a pause, on the app's client as on
// the command line's.
test("migrate(client) runs a migration again once the lock it waited for is free", { skip: pgLive }, async () => {
  const dev = await postgresDatabase("mclient_dev9");
  const { root, migration } = project(dev.url);
  rmSync(join(root, "reylo", "reylo.lock"));
  const db = await postgresDatabase("mclient_retry");
  const pg = driver("pg");
  const pool = new pg.Pool({ connectionString: db.url });
  const holder = new pg.Client({ connectionString: db.url });
  await holder.connect();
  try {
    assert.deepEqual(await inProject(root, () => migrate(pool)), [migration]);
    writeFileSync(join(root, "reylo", "migrations", "20990101000000_note.sql"), "alter table users add column note text;\n");
    await holder.query("begin");
    await holder.query("lock table users in access exclusive mode");
    const ran = inProject(root, () => migrate(pool));
    // Past the first try's limit, then the lock is let go.
    await new Promise((r) => setTimeout(r, 1500));
    await holder.query("commit");
    assert.deepEqual(await ran, ["20990101000000_note.sql"]);
    assert.equal((await pool.query("select count(*)::int as n from information_schema.columns where table_name = 'users' and column_name = 'note'")).rows[0].n, 1);
  } finally {
    await holder.end();
    await closed(pool);
    await db.drop();
    await dev.drop();
  }
});

// What the project file's `migrate.exclude` leaves out, the deploy leaves out too, on the app's client.
test("migrate(client) leaves out what the project file's migrate.exclude names", { skip: pgLive }, async () => {
  const dev = await postgresDatabase("mclient_dev10");
  const { root, migration } = project(dev.url);
  rmSync(join(root, "reylo", "reylo.lock"));
  const db = await postgresDatabase("mclient_exclude");
  const pg = driver("pg");
  const pool = new pg.Pool({ connectionString: db.url });
  try {
    assert.deepEqual(await inProject(root, () => migrate(pool)), [migration]);
    // A table another tool keeps, made outside the migrations.
    await pool.query("create table cron_runs (id int)");
    writeFileSync(join(root, "reylo", "migrations", "20990101000000_more.sql"), "create table more (id int);\n");
    await assert.rejects(inProject(root, () => migrate(pool)), /changed outside its migrations/);
    appendFileSync(join(root, ".reylo.yaml"), "migrate:\n  exclude:\n    tables: [public.cron_*]\n");
    assert.deepEqual(await inProject(root, () => migrate(pool)), ["20990101000000_more.sql"]);
  } finally {
    await closed(pool);
    await db.drop();
    await dev.drop();
  }
});

// A transaction the app has open on its own connection would be ended by the run's: the run refuses
// it before sending anything that could, and the app's work stays its own to commit.
test("migrate(client) refuses a session inside a transaction the app opened, and leaves the transaction as it was", { skip: pgLive }, async () => {
  const dev = await postgresDatabase("mclient_dev11");
  const { root } = project(dev.url);
  const db = await postgresDatabase("mclient_open", "create table notes (id int)");
  const pg = driver("pg");
  const client = new pg.Client({ connectionString: db.url });
  await client.connect();
  try {
    await client.query("begin");
    await client.query("insert into notes values (1)");
    await assert.rejects(inProject(root, () => migrate(client)), /inside a transaction/);
    await client.query("commit");
    assert.equal((await client.query("select count(*)::int as n from notes")).rows[0].n, 1);
    assert.equal((await client.query("select to_regclass('users') is null as none")).rows[0].none, true);
  } finally {
    await closed(client);
    await db.drop();
    await dev.drop();
  }
});

// On MySQL a migration's DDL would commit a transaction the app has open: refused too.
test("migrate(client) refuses a mysql2 connection inside a transaction the app opened, and leaves the transaction as it was", { skip: mysqlLive }, async () => {
  const dev = await mysqlDatabase("mclient_dev12");
  const { root } = project(dev.url);
  const db = await mysqlDatabase("mclient_open");
  const mysql = driver("mysql2/promise");
  const u = new URL(db.url);
  const conn = await mysql.createConnection({ host: u.hostname, port: Number(u.port), user: decodeURIComponent(u.username) || "root", password: decodeURIComponent(u.password), database: u.pathname.slice(1) });
  try {
    await conn.query("create table notes (id int) engine=InnoDB");
    // Open, though it has touched no table yet, so InnoDB lists no transaction for it.
    await conn.query("start transaction");
    await assert.rejects(inProject(root, () => migrate(conn)), /inside a transaction/);
    await conn.query("insert into notes values (1)");
    await assert.rejects(inProject(root, () => migrate(conn)), /inside a transaction/);
    await conn.query("rollback");
    assert.equal((await conn.query("select count(*) as n from notes"))[0][0].n, 0);
    assert.equal((await conn.query("select count(*) as n from information_schema.tables where table_schema = database() and table_name = 'users'"))[0][0].n, 0);
  } finally {
    await conn.end();
    await db.drop();
    await dev.drop();
  }
});

// A migration that fails on rows the table already holds says which constraint they break, with the
// query that lists them, on the app's client as on the command line's.
test("migrate(client) reports a migration's constraint broken by rows the table holds, as reylo migrate deploy does", { skip: pgLive || mysqlLive }, async () => {
  const pg = driver("pg");
  const postgres = driver("postgres");
  const mysql = driver("mysql2/promise");
  for (const kind of ["pool", "postgres.js", "mysql2"] as const) {
    const make = kind === "mysql2" ? mysqlDatabase : postgresDatabase;
    const dev = await make(`mclient_dev13_${kind.replace(".", "")}`);
    const { root, migration } = project(dev.url);
    rmSync(join(root, "reylo", "reylo.lock"));
    const db = await make(`mclient_broke_${kind.replace(".", "")}`);
    const client = kind === "pool" ? new pg.Pool({ connectionString: db.url }) : kind === "postgres.js" ? postgres(db.url, { max: 1, onnotice: () => {} }) : mysql.createPool(db.url);
    try {
      assert.deepEqual(await inProject(root, () => migrate(client)), [migration], kind);
      await (kind === "postgres.js" ? client.unsafe("insert into users values (1, 'a long name')") : client.query("insert into users values (1, 'a long name')"));
      writeFileSync(join(root, "reylo", "migrations", "20990101000000_short.sql"), "alter table users add constraint name_short check (char_length(name) < 3);\n");
      await assert.rejects(inProject(root, () => migrate(client)), (e: Error & { problems?: { code: string }[] }) => {
        assert.deepEqual((e.problems ?? []).map((p) => p.code), ["rows-break-constraint"], `${kind}: ${e.message}`);
        return true;
      });
    } finally {
      await closed(client);
      await db.drop();
      await dev.drop();
    }
  }
});

// A NOT NULL set over rows that hold nulls fails naming its column alone, which the app's client
// gives as postgres.js's `column_name` and pg's `column`.
test("migrate(client) reports a NOT NULL broken by rows the table holds, by its column", { skip: pgLive }, async () => {
  const pg = driver("pg");
  const postgres = driver("postgres");
  for (const kind of ["pool", "postgres.js"] as const) {
    const dev = await postgresDatabase(`mclient_dev14_${kind.replace(".", "")}`);
    const { root, migration } = project(dev.url);
    rmSync(join(root, "reylo", "reylo.lock"));
    writeFileSync(join(root, "reylo", "migrations", "20990101000000_bio.sql"), "alter table users add column bio text;\n");
    const db = await postgresDatabase(`mclient_nulls_${kind.replace(".", "")}`);
    const client = kind === "pool" ? new pg.Pool({ connectionString: db.url }) : postgres(db.url, { max: 1, onnotice: () => {} });
    try {
      assert.deepEqual(await inProject(root, () => migrate(client)), [migration, "20990101000000_bio.sql"], kind);
      await (kind === "postgres.js" ? client.unsafe("insert into users (id, name) values (1, 'ada')") : client.query("insert into users (id, name) values (1, 'ada')"));
      writeFileSync(join(root, "reylo", "migrations", "20990102000000_bio_required.sql"), "alter table users alter column bio set not null;\n");
      await assert.rejects(inProject(root, () => migrate(client)), (e: Error & { problems?: { code: string; title: string }[] }) => {
        const [problem] = e.problems ?? [];
        assert.equal(problem?.code, "rows-break-constraint", `${kind}: ${e.message}`);
        assert.match(problem!.title, /with nulls in .*users\.bio/, kind);
        return true;
      });
    } finally {
      await closed(client);
      await db.drop();
      await dev.drop();
    }
  }
});
