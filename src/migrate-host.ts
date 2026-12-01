// `migrate(client)` on Postgres and MySQL (src/migrate.ts): Reylo Migrate's own deploy, the Rust of
// engine/migrate built to WebAssembly (engine/migrate-wasm), run on one connection of the app's own
// client, so that a server migrates as it starts with no native binary in its install. The module
// waits on nothing itself: each time a run stops, it asks for the rows of a statement, a statement
// run, or a pause, and the connection here answers before it is polled again. What it runs, and
// what it refuses, is what `reylo migrate deploy` runs and refuses, from the same code.
import { buildTime } from "./build-time.ts";
import { DEPLOY_MODULE } from "#deploy-module";

/** One result set of a statement: its columns, and each row's values as text, NULL as null. */
export type RowSet = { columns: string[]; values: (string | null)[][] };

/** A connection a deploy runs on: one session for the whole run, since the run's lock is the session's. */
export interface HostConnection {
  readonly dialect: "postgres" | "mysql";
  /** The database's URL as a message shows it, with no password, and as the pooler check reads it. */
  readonly url: string;
  /** The result sets of the statements in `sql`, every value as text. */
  rows(sql: string): Promise<RowSet[]>;
  /** Runs `sql`: one statement, or on Postgres several. */
  exec(sql: string): Promise<void>;
  /** Runs one statement with text parameters, `$1` on Postgres and `?` on MySQL. */
  execWith(sql: string, params: readonly string[]): Promise<void>;
}

/** A failure the connection gives the deploy, with the server's code where it gave one (a SQLSTATE, a MySQL error number). */
export class HostFailure extends Error {
  readonly code: string | undefined;
  /** On Postgres, the objects the error names, by which the deploy tells which constraint a row broke. */
  readonly fields: ErrorFields | undefined;
  constructor(message: string, code?: string, fields?: ErrorFields) {
    super(message);
    this.code = code;
    this.fields = fields;
  }
}

/** The objects a Postgres error names, as the server gave them. */
export type ErrorFields = { constraint?: string | undefined; schema?: string | undefined; table?: string | undefined; column?: string | undefined };

/** The project's files a deploy reads: each entry of its migrations directory with its text, its lock and its schema.sql, and whether the lock's name before 0.8.0 is beside them, which the deploy refuses. */
export type DeployFiles = { files: [name: string, text: string][]; lock?: string | undefined; schema?: string | undefined; oldLock?: boolean | undefined; exclude?: unknown };

/** What a run answered: the command's exit code, what it printed, each problem it found, and its result. */
export type DeployRun = {
  code: number;
  lines: string[];
  problems: { code: string; title: string; detail?: string[]; notes?: string[]; fixes?: { what: string; commands: string[] }[] }[];
  result?: { migrations?: { name: string; state: string; error?: string }[] } | null;
};

// WebAssembly's global, which every runtime `migrate` runs on has, typed as far as this uses it: the
// project's TypeScript lib leaves it out.
type Wasm = {
  compile(bytes: Uint8Array): Promise<object>;
  instantiate(module: object, imports: object): Promise<{ exports: unknown }>;
};
const wasm = (): Wasm => (globalThis as unknown as { WebAssembly: Wasm }).WebAssembly;

// The rest of what this reads of every runtime `migrate` runs on (Node, Bun, Deno, Workers), typed as
// far as it uses each, since a project's own TypeScript lib may have none of them: the root module
// is type-checked with the project.
type Globals = {
  atob(base64: string): string;
  Blob: new (parts: Uint8Array[]) => { stream(): { pipeThrough(transform: object): object } };
  DecompressionStream: new (format: "gzip") => object;
  Response: new (body: object) => { arrayBuffer(): Promise<ArrayBuffer> };
  TextEncoder: new () => { encode(text: string): Uint8Array };
  TextDecoder: new () => { decode(bytes: Uint8Array): string };
  setTimeout(done: () => void, ms: number): unknown;
};
const runtime = (): Globals => globalThis as unknown as Globals;

type Exports = {
  memory: { buffer: ArrayBuffer };
  reylo_abi(): number;
  reylo_alloc(len: number): number;
  reylo_start(ptr: number, len: number): number;
  reylo_poll(handle: number): number;
  reylo_request(handle: number): bigint;
  reylo_answer(handle: number, ptr: number, len: number): void;
  reylo_result(handle: number): bigint;
  reylo_end(handle: number): void;
  reylo_panic(): bigint;
  reylo_config(ptr: number, len: number): bigint;
};

/** The version of the module's calls this host makes. */
const ABI = 1;

let compiled: Promise<object> | undefined;

/** The deploy's module, compiled once a process: from the bytes the package holds, else the one a checkout built. */
export function deployModule(): Promise<object> {
  compiled ??= (async () => {
    if (DEPLOY_MODULE === null) throw new TypeError("reylo: migrate(client) runs on Node, Bun and Deno, and a Worker can't compile its WebAssembly: run the migrations as the app deploys, with reylo migrate deploy");
    return wasm().compile(DEPLOY_MODULE !== undefined ? await inflate(DEPLOY_MODULE) : await buildTime().migrateModule());
  })();
  compiled.catch(() => (compiled = undefined));
  return compiled;
}

/** Bytes from their gzipped base64, with what every runtime `migrate` runs on has: Node, Bun, Deno, Workers. */
async function inflate(base64: string): Promise<Uint8Array> {
  const { atob, Blob, DecompressionStream, Response } = runtime();
  const text = atob(base64);
  const zipped = new Uint8Array(text.length);
  for (let i = 0; i < text.length; i++) zipped[i] = text.charCodeAt(i);
  const stream = new Blob([zipped]).stream().pipeThrough(new DecompressionStream("gzip"));
  return new Uint8Array(await new Response(stream).arrayBuffer());
}

/** An instance of the deploy's module, its exports, and texts into and out of its memory. */
async function instance() {
  const made = await wasm().instantiate(await deployModule(), { reylo: { reylo_now_ms: () => Date.now() } });
  const x = made.exports as unknown as Exports;
  // The calls this host makes, as the module numbers them (`ABI` in engine/migrate-wasm/src/lib.rs).
  if (x.reylo_abi() !== ABI) throw new Error(`reylo: the deploy's module speaks version ${x.reylo_abi()} of its calls, and this reylo speaks ${ABI}: install reylo again`);
  const { TextEncoder, TextDecoder } = runtime();
  const encoder = new TextEncoder();
  const decoder = new TextDecoder();
  // A text into the module's memory, which it owns from then on.
  const put = (text: string): [number, number] => {
    const bytes = encoder.encode(text);
    const at = x.reylo_alloc(bytes.length);
    new Uint8Array(x.memory.buffer, at, bytes.length).set(bytes);
    return [at, bytes.length];
  };
  // A text the module gave: its pointer in the high 32 bits, its length in the low.
  const read = (given: bigint): string => {
    const at = BigInt.asUintN(64, given);
    return decoder.decode(new Uint8Array(x.memory.buffer, Number(at >> 32n), Number(at & 0xffffffffn)));
  };
  return { x, put, read };
}

/**
 * The project file's reader where no engine is installed: the deploy's module answers the engine's
 * `config` request with the same code (`reylo_engine_core::config`), so that the migrations are read
 * from the directory the file names.
 */
export async function projectFileReader(): Promise<{ call(request: object): unknown }> {
  const { x, put, read } = await instance();
  return {
    call: (request: object) => {
      const { op, text } = request as { op?: string; text?: string };
      if (op !== "config" || typeof text !== "string") return { status: "error", message: `the deploy's module answers no ${op} request` };
      return JSON.parse(read(x.reylo_config(...put(text)))) as unknown;
    },
  };
}

/** Runs `reylo migrate deploy`, or `status`, on `connection` with the project's `files`, and answers as the command does; `release` puts back a session a run that stopped partway left, out of any transaction, without the run's lock. */
export async function runOnHost(connection: HostConnection, files: DeployFiles, command: "deploy" | "status" | "release" = "deploy"): Promise<DeployRun> {
  const { x, put, read } = await instance();
  const { setTimeout } = runtime();
  // A call that traps has stopped the module, whose message it kept: nothing else of it is called after.
  let trapped = false;
  const call = <T>(f: () => T): T => {
    try {
      return f();
    } catch (e) {
      trapped = true;
      let message = "";
      try {
        message = read(x.reylo_panic());
      } catch {}
      throw new Error(`reylo: the deploy stopped${message ? `: ${message}` : ""}`);
    }
  };
  const handle = call(() => x.reylo_start(...put(JSON.stringify({ command, dialect: connection.dialect, url: connection.url, ...files }))));
  try {
    while (call(() => x.reylo_poll(handle)) === 0) {
      const request = JSON.parse(read(call(() => x.reylo_request(handle)))) as { op: string; sql: string; params: string[]; ms: number };
      let answer: object;
      try {
        if (request.op === "rows") answer = { sets: await connection.rows(request.sql) };
        else if (request.op === "exec") answer = (await connection.exec(request.sql), {});
        else if (request.op === "execWith") answer = (await connection.execWith(request.sql, request.params), {});
        else if (request.op === "sleep") answer = (await new Promise<void>((done) => setTimeout(done, request.ms)), {});
        else answer = { error: `reylo: the deploy asked for ${request.op}, which this reylo doesn't answer` };
      } catch (e) {
        answer = { error: e instanceof Error ? e.message : String(e), ...(e instanceof HostFailure && { ...(e.code !== undefined && { code: e.code }), ...e.fields }) };
      }
      call(() => x.reylo_answer(handle, ...put(JSON.stringify(answer))));
    }
    const outcome = JSON.parse(read(call(() => x.reylo_result(handle)))) as DeployRun | { error: string };
    if ("error" in outcome) throw new Error(`reylo: ${outcome.error}`);
    return outcome;
  } finally {
    if (!trapped) x.reylo_end(handle);
    // A module that stopped partway may have left the session in the run's transaction, holding
    // its lock: a fresh one puts it back. The run had refused a session in the app's own
    // transaction before it began, so the transaction ended is the run's.
    else if (command !== "release") await runOnHost(connection, { files: [] }, "release").catch(() => undefined);
  }
}
