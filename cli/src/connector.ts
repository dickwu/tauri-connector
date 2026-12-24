/**
 * Shared connection helper: Bun or Node 22.18+, no packages.
 *
 *   import { send, sendAndPrint } from './connector.ts';
 *   const reply = await send({ type: 'window_list' }); // { id, result } or { id, error, outcome }
 *
 * How the app is found:
 * 1. TAURI_CONNECTOR_PORT (and TAURI_CONNECTOR_HOST)
 * 2. TAURI_CONNECTOR_PID_FILE: that file and nothing else
 * 3. .connector.json or .connector-<pid>.json near cwd; TAURI_CONNECTOR_APP_ID filters, newest wins
 * 4. a scan of ports 9555-9655 (TAURI_CONNECTOR_PORT_RANGE), if it leaves exactly one app. When a
 *    dead .connector.json names an app, only that app counts, unless TAURI_CONNECTOR_ANY_APP=1
 *
 * TAURI_CONNECTOR_TIMEOUT is how long (ms) the app may work on a command that carries no timeout
 * of its own (default 15000). Waiting behind other commands is allowed for on top of it.
 *
 * Canonical copy; cli/src/connector.ts and server/src/connector.ts must stay byte-identical.
 */

import { randomUUID } from 'node:crypto';
import { readdirSync, readFileSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';

/** The plugin queues a command this long behind others before it answers `resource_busy`. */
const QUEUE_WAIT_MS = 15_000;
/** Page and transport overhead on top of a command's own time. */
const MARGIN_MS = 5_000;
const CONNECT_TIMEOUT_MS = 2_000;
const SCAN_TIMEOUT_MS = 1_000;

export type Message = Record<string, unknown>;

export interface Reply extends Message {
  result?: unknown;
  error?: string;
  outcome?: { error?: { code?: string } };
}

export interface Endpoint {
  host: string;
  port: number;
  /** Where the port came from, for error messages. */
  source: string;
}

interface ConnectorInfo {
  pid: number;
  ws_port: number;
  mcp_port: number | null;
  bridge_port: number;
  app_name: string;
  app_id: string;
  exe: string;
  log_dir?: string;
  started_at: number;
  startup_error?: string;
  pid_file?: string;
}

/** `code` is the plugin's error code, or one of `app_not_found`, `connection_failed`, `outcome_unknown`. */
export class ConnectorError extends Error {
  readonly code: string;
  readonly outcome?: Reply['outcome'];

  constructor(code: string, message: string, outcome?: Reply['outcome']) {
    super(message);
    this.code = code;
    this.outcome = outcome;
  }
}

// ---- Finding the app ----

function pidFilePaths(): string[] {
  if (process.env.TAURI_CONNECTOR_PID_FILE) return [process.env.TAURI_CONNECTOR_PID_FILE];
  const paths: string[] = [];
  let root = resolve(process.cwd());
  for (let level = 0; level < 8; level += 1) {
    for (const target of [join(root, 'src-tauri', 'target'), join(root, 'target')]) {
      for (const directory of [target, join(target, 'debug'), join(target, 'release')]) {
        try {
          paths.push(
            ...readdirSync(directory)
              .filter((name) => /^\.connector(-\d+)?\.json$/.test(name))
              .map((name) => join(directory, name)),
          );
        } catch {
          // Most candidate directories do not exist.
        }
      }
    }
    if (dirname(root) === root) break;
    root = dirname(root);
  }
  return paths;
}

function isAlive(pid: number): boolean {
  try {
    return process.kill(pid, 0); // signal 0 = just check existence
  } catch (error) {
    return (error as { code?: string }).code === 'EPERM'; // another user's process
  }
}

/** PID files near cwd, newest first. `problem` says why the app in one cannot be used. */
function readPidFiles(): Array<{ info: ConnectorInfo; problem?: string }> {
  const appId = process.env.TAURI_CONNECTOR_APP_ID;
  const records: Array<{ info: ConnectorInfo; problem?: string }> = [];
  for (const path of pidFilePaths()) {
    let info: ConnectorInfo;
    try {
      info = { ...JSON.parse(readFileSync(path, 'utf-8')), pid_file: path };
    } catch {
      continue; // Missing, malformed or being replaced right now.
    }
    if (appId && info.app_id !== appId) continue;
    let problem: string | undefined;
    if (!isAlive(info.pid)) problem = `process ${info.pid} is not running`;
    else if (info.startup_error) problem = `its connector did not start (${info.startup_error})`;
    records.push({ info, problem });
  }
  return records.sort((a, b) => (b.info.started_at || 0) - (a.info.started_at || 0));
}

/** Get the discovered connection info (or null if no live PID file was found). */
export function getConnectionInfo(): ConnectorInfo | null {
  return readPidFiles().find((record) => !record.problem)?.info ?? null;
}

function parsePort(text: string): number {
  const port = Number(text);
  if (Number.isInteger(port) && port > 0 && port < 65_536) return port;
  throw new ConnectorError('invalid_arguments', `TAURI_CONNECTOR_PORT=${text} is not a port number`);
}

/** The app behind a port, or null when nothing there answers as a connector. */
async function identify(host: string, port: number) {
  try {
    const connection = await Connection.open({ host, port, source: 'port scan' }, SCAN_TIMEOUT_MS);
    try {
      const { result } = await connection.request({ type: 'backend_state' }, SCAN_TIMEOUT_MS);
      const app = (result as { app: { identifier: string; name: string } }).app;
      return { port, id: app.identifier, name: app.name };
    } finally {
      connection.close();
    }
  } catch {
    return null;
  }
}

/** Resolve the app to talk to. Throws `app_not_found` instead of guessing a port. */
export async function findEndpoint(host = process.env.TAURI_CONNECTOR_HOST || '127.0.0.1'): Promise<Endpoint> {
  if (process.env.TAURI_CONNECTOR_PORT) {
    const port = parsePort(process.env.TAURI_CONNECTOR_PORT);
    return { host, port, source: 'TAURI_CONNECTOR_PORT' };
  }

  const records = readPidFiles();
  const live = records.filter((record) => !record.problem).map((record) => record.info);
  if (live.length > 0) {
    const { app_id, pid, ws_port, pid_file } = live[0];
    if (live.some((other) => other.pid !== pid)) {
      console.error(
        `[tauri-connector] ${live.length} apps are running here; using the newest, ${app_id} (pid ${pid}) ` +
        `on port ${ws_port}. Set TAURI_CONNECTOR_PORT or TAURI_CONNECTOR_APP_ID to choose.`,
      );
    }
    return { host, port: ws_port, source: String(pid_file) };
  }

  const reasons = records.map(({ info, problem }) => `${info.pid_file} names ${info.app_id}, but ${problem}`);
  if (process.env.TAURI_CONNECTOR_PID_FILE) {
    const reason = reasons[0] ?? `${process.env.TAURI_CONNECTOR_PID_FILE} is missing or unreadable`;
    throw new ConnectorError('app_not_found', `TAURI_CONNECTOR_PID_FILE: ${reason}`);
  }

  const range = /^\s*(\d+)(?:\s*-\s*(\d+))?\s*$/.exec(process.env.TAURI_CONNECTOR_PORT_RANGE || '');
  const [first, last] = range ? [Number(range[1]), Number(range[2] ?? range[1])] : [9555, 9655];
  const apps: Array<{ port: number; id: string; name: string }> = [];
  for (let start = first; start <= last; start += 25) {
    const ports = Array.from({ length: Math.min(25, last - start + 1) }, (_, index) => start + index);
    for (const app of await Promise.all(ports.map((port) => identify(host, port)))) {
      if (app) apps.push(app);
    }
  }
  let expected: string[] = [];
  if (process.env.TAURI_CONNECTOR_APP_ID) expected = [process.env.TAURI_CONNECTOR_APP_ID];
  else if (process.env.TAURI_CONNECTOR_ANY_APP !== '1') expected = records.map((record) => record.info.app_id);
  const matches = expected.length > 0 ? apps.filter((app) => expected.includes(app.id)) : apps;
  if (matches.length === 1) {
    const [{ port, id, name }] = matches;
    console.error(`[tauri-connector] No live .connector.json near ${process.cwd()}; using ${name} (${id}) on port ${port}`);
    return { host, port, source: 'port scan' };
  }

  reasons.push(
    apps.length > 0
      ? `ports ${first}-${last} have ${apps.map((app) => `${app.name} (${app.id}) on ${app.port}`).join(', ')}`
      : `no app answers on ports ${first}-${last}`,
  );
  throw new ConnectorError(
    'app_not_found',
    `No app to connect to near ${process.cwd()}: ${reasons.join('; ')}. Start the app with the connector built in (bun run tauri:dev), ` +
    'or choose one with TAURI_CONNECTOR_PORT or TAURI_CONNECTOR_APP_ID.',
  );
}

// ---- Talking to it ----

/** How long the app itself may work on a command. */
function operationMs(msg: Message): number {
  const own = (field: string, fallback: number) => (typeof msg[field] === 'number' ? msg[field] : fallback);
  const usual = Number(process.env.TAURI_CONNECTOR_TIMEOUT) || 15_000;
  switch (msg.type) {
    case 'execute_js':
      return own('timeout_ms', 30_000);
    case 'ipc_execute_command':
      return own('timeout_ms', 15_000);
    case 'wait_for':
      return own('timeout', 5_000);
    case 'dom_snapshot':
      return usual + own('time_budget_ms', 0);
    case 'interact':
      return usual + own('duration_ms', 0);
    case 'webview_act_and_verify':
      return Math.max(usual, 40_000) + own('timeout', 5_000);
    case 'screenshot':
      return Math.max(usual, 40_000);
    case 'workflow':
      return Math.max(usual, 45_000);
    default:
      return usual;
  }
}

/** How long to wait for a reply: the queue in the app, the work itself and a margin. */
export function replyTimeout(msg: Message, operation = operationMs(msg)): number {
  return QUEUE_WAIT_MS + operation + MARGIN_MS;
}

export function nextId(): string {
  return randomUUID();
}

interface Waiting {
  resolve(reply: Reply): void;
  reject(error: Error): void;
}

/** One WebSocket to one app. It is not reused once closed: open another. */
export class Connection {
  readonly url: string;
  private readonly socket: WebSocket;
  private readonly waiting = new Map<string, Waiting>();

  private constructor(url: string, socket: WebSocket) {
    this.url = url;
    this.socket = socket;
    socket.onmessage = (event) => this.receive(String(event.data));
    socket.onclose = () => this.abandon('the connection closed');
    socket.onerror = () => this.abandon('the connection failed');
  }

  static open({ host, port, source }: Endpoint, timeout = CONNECT_TIMEOUT_MS): Promise<Connection> {
    const url = `ws://${host}:${port}`;
    return new Promise((resolve, reject) => {
      const socket = new WebSocket(url);
      const fail = () => {
        clearTimeout(timer);
        socket.onopen = null;
        socket.close();
        reject(new ConnectorError('connection_failed', `Cannot connect to ${url} (from ${source}). Is the Tauri app running?`));
      };
      const timer = setTimeout(fail, timeout);
      socket.onerror = fail;
      socket.onclose = fail;
      socket.onopen = () => {
        clearTimeout(timer);
        resolve(new Connection(url, socket));
      };
    });
  }

  get isOpen(): boolean {
    return this.socket.readyState === WebSocket.OPEN;
  }

  /** Send one command and wait up to `timeout` ms for its reply. */
  request(msg: Message, timeout = replyTimeout(msg)): Promise<Reply> {
    const id = typeof msg.id === 'string' ? msg.id : nextId();
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => this.waiting.get(id)?.reject(this.lost(`no reply in ${timeout} ms`)), timeout);
      const settle = <T>(done: (value: T) => void) => (value: T) => {
        clearTimeout(timer);
        this.waiting.delete(id);
        done(value);
      };
      this.waiting.set(id, { resolve: settle(resolve), reject: settle(reject) });
      if (this.isOpen) this.socket.send(JSON.stringify({ ...msg, id }));
      else this.abandon('the connection is closed');
    });
  }

  close(): void {
    this.socket.close();
  }

  private receive(data: string): void {
    let reply: Reply;
    try {
      reply = { ...JSON.parse(data) };
    } catch {
      return; // Some other WebSocket service, met while scanning ports.
    }
    // The plugin answers a message it cannot parse with the id `unknown`.
    const id = reply.id === 'unknown' && this.waiting.size === 1 ? [...this.waiting.keys()][0] : String(reply.id);
    this.waiting.get(id)?.resolve(reply);
  }

  private abandon(reason: string): void {
    for (const { reject } of [...this.waiting.values()]) reject(this.lost(reason));
  }

  private lost(reason: string): ConnectorError {
    return new ConnectorError('outcome_unknown', `${this.url}: ${reason}. The command may have run; check the app before repeating it.`);
  }
}

/** Commands whose page script reported a failure as `result.error` in plugins up to 0.17.12. */
const PAGE_COMMANDS = ['find_element', 'get_styles', 'interact', 'keyboard', 'locator'];

/** The result of a reply. Throws a ConnectorError when the command failed. */
export function unwrap(msg: Message, reply: Reply): unknown {
  let error = reply.error;
  if (error === undefined && PAGE_COMMANDS.includes(String(msg.type))) {
    error = (reply.result as { error?: string } | null | undefined)?.error;
  }
  if (error === undefined) return reply.result;
  const tooOld = /unknown variant|Unknown action/.test(error)
    ? ' (needs a tauri-plugin-connector newer than 0.17.12 in the app)'
    : '';
  throw new ConnectorError(reply.outcome?.error?.code ?? 'execution_failed', error + tooOld, reply.outcome);
}

/**
 * Send one command over its own connection and return the whole reply, errors included.
 * `operation` is how long (ms) the app may work on it, when the command does not say.
 */
export async function send(msg: Message, operation?: number): Promise<Reply> {
  const connection = await Connection.open(await findEndpoint());
  try {
    return await connection.request(msg, replyTimeout(msg, operation));
  } finally {
    connection.close();
  }
}

/** Send one command and return its result. Prints the error and exits 1 when it fails. */
export async function sendOrExit(msg: Message, operation?: number): Promise<unknown> {
  try {
    return unwrap(msg, await send(msg, operation));
  } catch (error) {
    console.error('Error:', error instanceof Error ? error.message : error);
    process.exit(1);
  }
}

export async function sendAndPrint(msg: Message, operation?: number): Promise<void> {
  console.log(JSON.stringify(await sendOrExit(msg, operation), null, 2));
}

/**
 * Say on stderr what a log or a picture lacks, for a command that prints only a part of the result.
 * Not for `execute_js` and `ipc_execute_command`: what they return is the app's own.
 */
export function printWarnings(result: unknown): void {
  const { warnings = [], olderDropped } = (result ?? {}) as {
    warnings?: Array<{ code?: string; message?: string }>;
    olderDropped?: boolean;
  };
  for (const { code = 'warning', message = '' } of warnings) console.error(`warning: ${code}: ${message}`);
  if (olderDropped) console.error('Older entries may be missing: the app logged more than it keeps');
}
