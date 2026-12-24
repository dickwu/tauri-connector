// The tools people use most, against the real app in a real native WebView: the
// same steps over the WebSocket and both MCP servers, and the CLI commands for
// them. Each step reads its effect from the page's own record of events
// (`__TOOL_FIXTURE__` in frontend/index.html), not from the connector's report.
//
// The standalone MCP server and the CLI get no port and no instance: they must
// find the app, also after it was restarted on other ports.
//
// The mouse, the keyboard and their focus are left alone, so this can run beside
// other work. The app's window stays in front meanwhile.
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { closeSync, copyFileSync, existsSync, mkdirSync, mkdtempSync, openSync, readFileSync, realpathSync, rmSync, writeFileSync } from 'node:fs';
import net from 'node:net';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';
import { decodeRgbaPng } from './native-evidence.mjs';

const root = fileURLToPath(new URL('../../../', import.meta.url));
const suffix = process.platform === 'win32' ? '.exe' : '';
const binary = (variable, name) => resolve(process.env[variable] || join(root, `target/debug/${name}${suffix}`));
const fixtureBinary = binary('CONNECTOR_FIXTURE_BINARY', 'connector-workflow-fixture');
const cliBinary = binary('CONNECTOR_FIXTURE_CLI_BINARY', 'tauri-connector');
const mcpBinary = binary('CONNECTOR_FIXTURE_MCP_BINARY', 'tauri-connector-mcp');
const output = resolve(process.env.CONNECTOR_FIXTURE_OUTPUT || mkdtempSync(join(tmpdir(), 'connector-tools-native-')));
mkdirSync(output, { recursive: true, mode: 0o700 });

// Every start takes three ports: WebSocket, MCP server and page bridge.
const FIRST_PORTS = 19610;
const RESTART_PORTS = 19620;
const INSTALLED_PORTS = 19630;
const CALL_TIMEOUT_MS = 45_000;

// A project of its own, so that finding the app cannot pick another one: the
// home folder is empty and the identifier is new.
const sandbox = realpathSync(mkdtempSync(join(tmpdir(), 'connector-tools-')));
const project = join(sandbox, 'project');
const home = join(sandbox, 'home');
const identifier = `dev.connector.workflow-fixture.${randomUUID()}`;
const env = Object.fromEntries(Object.entries(process.env).filter(([name]) => !name.startsWith('TAURI_CONNECTOR_')));
if (process.platform !== 'win32') {
  Object.assign(env, { HOME: home, XDG_DATA_HOME: join(home, 'data'), XDG_CONFIG_HOME: join(home, 'config'), XDG_CACHE_HOME: join(home, 'cache') });
}

const tests = [];
const cleanups = [];
let app;

/** Somebody closed the window or locked the screen: nothing more can be tried. */
class Interrupted extends Error {}

/** Every step stands alone, so the run goes on after a failed one. */
async function test(name, body) {
  const started = performance.now();
  try {
    const details = await body();
    tests.push({ name, passed: true, durationMs: Math.round(performance.now() - started), ...details });
    console.log(`PASS ${name}`);
  } catch (error) {
    tests.push({ name, passed: false, durationMs: Math.round(performance.now() - started), error: String(error.stack || error) });
    process.exitCode = 1;
    if (error instanceof Interrupted) throw error;
    console.error(`FAIL ${name}\n${error.stack || error}`);
  }
}

/** Lists a step that this system cannot run, or its absence would look like an oversight. */
function skip(name, reason) {
  tests.push({ name, skipped: reason });
  console.log(`SKIP ${name}: ${reason}`);
}

/** Repeats `read` until it returns something, for effects that arrive later. The limit leaves room for a busy machine. */
async function eventually(what, read) {
  for (const deadline = Date.now() + 30_000; Date.now() < deadline; await delay(50)) {
    const value = await read();
    if (value) return value;
  }
  throw new Error(`Not seen within 30 s: ${what}`);
}

// ---------------------------------------------------------------- the app

function portInUse(port) {
  return new Promise(done => {
    const socket = net.createConnection({ host: '127.0.0.1', port });
    socket.once('connect', () => { socket.destroy(); done(true); });
    socket.once('error', () => done(false));
  });
}

async function startApp(executable, port) {
  for (const used of [port, port + 1, port + 2]) assert.equal(await portInUse(used), false, `Port ${used} is in use by another program`);
  const log = openSync(join(output, 'app.log'), 'a', 0o600);
  const child = spawn(executable, [], {
    cwd: project,
    env: {
      ...env,
      CONNECTOR_FIXTURE_ID: identifier,
      CONNECTOR_FIXTURE_PORT: String(port),
      CONNECTOR_FIXTURE_BACKGROUND: '1',
      TAURI_CONNECTOR_BRIDGE_PORT: String(port + 2),
    },
    stdio: ['ignore', log, log],
  });
  closeSync(log);
  child.once('error', error => console.error(`The fixture app did not start: ${error.message}`));
  app = { child, port, seenRefs: new Set() };
  for (const deadline = Date.now() + 30_000; !app.socket; await delay(100)) {
    assert.ok(child.exitCode === null && child.signalCode === null, `The fixture app stopped: see ${join(output, 'app.log')}`);
    assert.ok(Date.now() < deadline, 'The fixture app did not open its WebSocket');
    app.socket = await openSocket(port).catch(() => undefined);
  }
  // The port opens before the page is there.
  const script = "typeof window.__TOOL_FIXTURE__ === 'object' && document.readyState === 'complete'";
  for (const deadline = Date.now() + 30_000; ; await delay(100)) {
    const { result, error } = await app.socket.request({ type: 'execute_js', script });
    if (result === true) return;
    // The error names what a person has to do, such as unlock the screen.
    assert.ok(Date.now() < deadline, `The fixture page did not load: ${error ?? 'it is still loading'}`);
  }
}

async function stopApp() {
  if (!app) return;
  const { child, socket } = app;
  app = undefined;
  socket?.close();
  if (child.exitCode !== null || child.signalCode !== null) return;
  const stopped = new Promise(done => child.once('exit', done));
  child.kill('SIGTERM');
  if (await Promise.race([stopped.then(() => true), delay(5_000, false)])) return;
  child.kill('SIGKILL');
  await stopped;
}

/** A JavaScript value from the page, over a connection of its own. */
async function page(script) {
  const reply = await app.socket.request({ type: 'execute_js', script });
  if (['window_not_ready', 'screen_locked'].includes(reply.outcome?.error?.code)) {
    throw new Interrupted(`The window of the test app was closed or the screen was locked. Run this again and leave both alone.\n${reply.error}`);
  }
  assert.equal(reply.error, undefined, `${script}: ${JSON.stringify(reply)}`);
  return reply.result;
}
const events = type => page(`window.__TOOL_FIXTURE__.events.filter(event => event.type === '${type}')`);
const targets = async type => (await events(type)).map(event => event.target);
const outputText = () => page("document.querySelector('#tool-output').textContent");

// ---------------------------------------------------------------- ways in

async function openSocket(port) {
  const socket = new WebSocket(`ws://127.0.0.1:${port}`);
  await new Promise((done, failed) => { socket.onopen = done; socket.onerror = () => failed(new Error(`Nothing answers on port ${port}`)); });
  const waiting = new Map();
  socket.onmessage = ({ data }) => { const reply = JSON.parse(data); waiting.get(reply.id)?.(reply); };
  return {
    request: command => withDeadline(command.type, new Promise(done => {
      const id = randomUUID();
      waiting.set(id, reply => { waiting.delete(id); done(reply); });
      socket.send(JSON.stringify({ id, ...command }));
    })),
    close: () => socket.close(),
  };
}

function withDeadline(what, answer) {
  let timer;
  const late = new Promise((_, failed) => { timer = setTimeout(() => failed(new Error(`No answer to ${what} within ${CALL_TIMEOUT_MS / 1000} s`)), CALL_TIMEOUT_MS); });
  return Promise.race([answer, late]).finally(() => clearTimeout(timer));
}

/** The commands behind the MCP tools; every other name is the same in both. */
const COMMANDS = {
  webview_dom_snapshot: 'dom_snapshot',
  webview_execute_js: 'execute_js',
  webview_find_element: 'find_element',
  webview_interact: 'interact',
  webview_keyboard: 'keyboard',
  webview_locator: 'locator',
  webview_screenshot: 'screenshot',
  webview_search_snapshot: 'search_snapshot',
  webview_wait_for: 'wait_for',
};
/** These are operations of one command, which takes the tool's arguments as they are. */
const INSPECTIONS = ['ipc_capture', 'ipc_query', 'runtime_health'];
const snakeCase = args => Object.fromEntries(Object.entries(args).map(([name, value]) => [name.replace(/[A-Z]/gu, letter => `_${letter.toLowerCase()}`), value]));

/** Each `call(tool, args)` resolves to `{ data, image, outcome }`; a failure has `error` too. */
const overSocket = socket => async (tool, args = {}) => {
  const { result, error, outcome } = await socket.request(INSPECTIONS.includes(tool)
    ? { type: 'inspection', operation: tool, args }
    : { type: COMMANDS[tool] ?? tool, ...snakeCase(args) });
  return { data: result, image: result?.base64 && { bytes: Buffer.from(result.base64, 'base64'), mimeType: result.mimeType }, error, outcome };
};
const overMcp = request => async (tool, args = {}) => {
  const { content, structuredContent, isError } = await request('tools/call', { name: tool, arguments: args });
  const image = content.find(block => block.type === 'image');
  // Objects also come as structured content, unless there is a picture. Arrays come only as JSON text, and strings as they are.
  const [{ text }] = content;
  const data = structuredContent ?? (image || text.startsWith('[') ? JSON.parse(text) : text);
  return {
    data,
    image: image && { bytes: Buffer.from(image.data, 'base64'), mimeType: image.mimeType },
    error: isError ? data.error ?? 'failed' : undefined,
    outcome: data?.outcome,
  };
};

const INITIALIZE = { protocolVersion: '2025-06-18', capabilities: {}, clientInfo: { name: 'tools-native-smoke', version: '1' } };

async function embeddedMcp(port) {
  let session;
  const send = (body, signal = AbortSignal.timeout(CALL_TIMEOUT_MS)) => fetch(`http://127.0.0.1:${port}/mcp`, {
    method: 'POST',
    signal,
    headers: {
      'Content-Type': 'application/json',
      Accept: 'application/json, text/event-stream',
      'MCP-Protocol-Version': INITIALIZE.protocolVersion,
      ...(session && { 'Mcp-Session-Id': session }),
    },
    body: JSON.stringify({ jsonrpc: '2.0', ...body }),
  });
  const request = async (method, params) => {
    const response = await send({ id: randomUUID(), method, params });
    assert.equal(response.status, 200, `${method}: HTTP ${response.status}`);
    session ??= response.headers.get('mcp-session-id');
    const { result, error } = await response.json();
    assert.equal(error, undefined, `${method}: ${JSON.stringify(error)}`);
    return result;
  };
  await request('initialize', INITIALIZE);
  await send({ method: 'notifications/initialized' });
  return request;
}

/** The standalone server, started in the project folder like an MCP client does. */
async function standaloneMcp() {
  const child = spawn(mcpBinary, [], { cwd: project, env, stdio: ['pipe', 'pipe', 'pipe'] });
  cleanups.push(() => child.kill('SIGKILL'));
  let buffer = '', stderr = '';
  const waiting = new Map();
  child.stderr.on('data', data => { stderr = (stderr + data).slice(-4_000); });
  child.stdout.on('data', data => {
    buffer += data;
    for (let end; (end = buffer.indexOf('\n')) >= 0; buffer = buffer.slice(end + 1)) {
      const reply = JSON.parse(buffer.slice(0, end));
      waiting.get(reply.id)?.(reply);
    }
  });
  const stopped = new Promise((_, failed) => child.once('close', code => failed(new Error(`The MCP server stopped (${code}): ${stderr}`))));
  stopped.catch(() => {});
  const send = message => child.stdin.write(`${JSON.stringify({ jsonrpc: '2.0', ...message })}\n`);
  const request = async (method, params) => {
    const id = randomUUID();
    const answer = new Promise(done => waiting.set(id, done));
    send({ id, method, params });
    const { result, error } = await withDeadline(method, Promise.race([answer, stopped])).finally(() => waiting.delete(id));
    assert.equal(error, undefined, `${method}: ${JSON.stringify(error)}`);
    return result;
  };
  await request('initialize', INITIALIZE);
  send({ method: 'notifications/initialized' });
  return request;
}

/** Runs a program in the project folder, or in `cwd`, to its end. */
async function execute(program, args, { cwd = project, extra = {} } = {}) {
  const child = spawn(program, args, { cwd, env: { ...env, ...extra }, stdio: ['ignore', 'pipe', 'pipe'] });
  let stdout = '', stderr = '';
  child.stdout.on('data', data => { stdout += data; });
  child.stderr.on('data', data => { stderr += data; });
  const code = await withDeadline(args.join(' '), new Promise((done, failed) => { child.once('error', failed); child.once('close', done); })).finally(() => child.kill('SIGKILL'));
  return { code, stdout, stderr };
}
async function cli(...args) {
  const { code, stdout, stderr } = await execute(cliBinary, args);
  assert.equal(code, 0, `tauri-connector ${args.join(' ')}\n${stdout}${stderr}`);
  return stdout;
}

// ---------------------------------------------------------------- the steps

/** Calls that must succeed, and calls that must be refused in a certain way. */
function expecting(call) {
  const ok = async (tool, args) => {
    const answer = await call(tool, args);
    assert.equal(answer.error, undefined, `${tool} ${JSON.stringify(args)}: ${JSON.stringify(answer.outcome ?? answer.error)}`);
    return answer.data;
  };
  const fails = async (tool, args, execution, code) => {
    const { error, outcome } = await call(tool, args);
    assert.ok(error, `${tool} ${JSON.stringify(args)} was not refused`);
    assert.deepEqual([outcome?.execution, outcome?.error?.code], [execution, code], JSON.stringify(outcome));
    // A failure that is known must not lock the window.
    assert.deepEqual((await ok('resources')).quarantined, []);
    return outcome;
  };
  return { ok, fails };
}

const ROWS = ['1', '2', '3', '4', '5', '6', '7', '8'];
/** The rows in the text of a snapshot, each with its ref. */
const openRows = text => [...text.matchAll(/button "Open row (\d)".*?ref=(e\d+)/gu)].map(([, row, ref]) => [row, `@${ref}`]);

/** An agent that remembers a ref must never act on another element with it, whatever has changed on the page since. */
async function assertRefsKeepTheirElement({ snapshot, click, refused }) {
  /** The refs of the rows, and which rows have one that this app has not used before. */
  const read = async () => {
    const text = await snapshot();
    const refs = Object.fromEntries(openRows(text));
    const renumbered = Object.keys(refs).filter(row => !app.seenRefs.has(refs[row]));
    for (const [, ref] of text.matchAll(/ref=(e\d+)/gu)) app.seenRefs.add(`@${ref}`);
    return { refs, renumbered };
  };
  const { refs: before, renumbered: made } = await read();
  assert.deepEqual(made, ROWS);
  // As when a list renders again: one row moves up, one goes, one is made anew and looks the same, and one becomes row 9.
  await page(`(() => {
    const row = number => document.querySelector('#tool-row-' + number);
    row(7).closest('ul').prepend(row(7).parentElement);
    row(2).parentElement.remove();
    row(3).outerHTML = row(3).outerHTML;
    row(4).setAttribute('aria-label', 'Open row 9');
  })()`);
  const { refs: after, renumbered } = await read();
  const { 2: removed, 3: replaced, 4: renamed, ...same } = before;
  assert.deepEqual(renumbered, ['3', '9']);
  assert.deepEqual(after, { ...same, 3: after[3], 9: after[9] });
  for (const ref of [removed, replaced, renamed]) await refused(ref);
  for (const ref of Object.values(after)) await click(ref);
  assert.deepEqual(await targets('click'), ['1', '3', '5', '6', '7', '8', '4'].map(row => `tool-row-${row}`));

  await page('location.reload()');
  const reloaded = await read();
  assert.deepEqual(reloaded.renumbered, ROWS);
  for (const ref of Object.values(after)) await refused(ref);
  await click(reloaded.refs[1]);
  assert.deepEqual(await targets('click'), ['tool-row-1']);
}

/** Runs every tool through one way in. */
async function exercise(way, call) {
  const step = (name, body) => test(`${way}: ${name}`, async () => {
    await page('window.__TOOL_FIXTURE__.reset()');
    return body();
  });
  const { ok, fails } = expecting(call);
  const interact = (action, selector, more) => ok('webview_interact', { action, selector, ...more });
  const recordedCalls = since => eventually('the end of the command in ipc_get_captured', async () => {
    const captured = await ok('ipc_get_captured', { filter: 'fixture_echo_later', since });
    return captured.events.at(-1)?.status === 'succeeded' && captured;
  });
  const recordedEvents = since => eventually('the event in event_get_captured', async () => {
    const captured = await ok('event_get_captured', { event: 'fixture-event', since });
    return captured.count > 0 && captured;
  });

  await step('a snapshot lists every row, and the ref of a folded row clicks that row', async () => {
    // Similar rows fold into a file when there is a token budget, as there is by default.
    const { snapshot, meta } = await ok('webview_dom_snapshot', { selector: '#tool-targets' });
    assert.deepEqual(openRows(snapshot).map(([row]) => row), ROWS.slice(0, 2), snapshot);
    const folded = openRows(meta.subtreeFiles.map(({ path }) => readFileSync(path, 'utf8')).join('\n'));
    assert.deepEqual(folded.map(([row]) => row), ROWS.slice(2));
    await interact('click', folded.at(-1)[1]);
    assert.deepEqual(await targets('click'), ['tool-row-8']);
    const whole = await ok('webview_dom_snapshot', { selector: '#tool-targets', maxTokens: 0 });
    assert.deepEqual(openRows(whole.snapshot).map(([row]) => row), ROWS, whole.snapshot);
  });

  await step('a remembered ref acts on its own element or is refused, after a change and after a reload', () => assertRefsKeepTheirElement({
    snapshot: async () => (await ok('webview_dom_snapshot', { maxTokens: 0 })).snapshot,
    click: ref => interact('click', ref),
    refused: ref => fails('webview_interact', { action: 'click', selector: ref }, 'not_dispatched', 'stale_ref'),
  }));

  await step('a selector with several matches acts on the first and says so', async () => {
    const { matchCount, warning } = await interact('click', '#tool-rows button');
    assert.equal(matchCount, 8);
    assert.ok(warning);
    assert.deepEqual(await targets('click'), ['tool-row-1']);
  });

  await step('check and uncheck set an ARIA switch, and leave a set one alone', async () => {
    for (const [action, checked, changed] of [['check', 'true', true], ['check', 'true', false], ['uncheck', 'false', true]]) {
      assert.equal((await interact(action, '#tool-switch')).changed, changed, action);
      assert.equal(await page("document.querySelector('#tool-switch').getAttribute('aria-checked')"), checked);
    }
    assert.deepEqual(await targets('click'), ['tool-switch', 'tool-switch']);
  });

  await step('a click opens a menu that listens for pointerdown, and a locator picks an item', async () => {
    await interact('click', '#tool-menu');
    assert.equal(await page("document.querySelector('#tool-menu-items').hidden"), false);
    await ok('webview_locator', { role: 'menuitem', name: 'Archive row', action: 'click' });
    assert.equal(await outputText(), 'Archive row');
  });

  await step('keyboard input fills, types and presses keys', async () => {
    await ok('webview_keyboard', { action: 'fill', selector: '#tool-name', text: 'Ada' });
    await ok('webview_keyboard', { action: 'type', text: ' Lovelace!' });
    await ok('webview_keyboard', { action: 'press', key: 'Backspace' });
    await ok('webview_keyboard', { action: 'press', key: 'Enter' });
    assert.equal(await page("document.querySelector('#tool-name').value"), 'Ada Lovelace');
    const { key, keyCode } = (await events('keydown')).at(-1);
    assert.deepEqual([key, keyCode], ['Enter', 13]);
    assert.ok((await targets('input')).every(target => target === 'tool-name'));
  });

  await step('select takes the label of an option', async () => {
    await interact('select', '#tool-size', { value: 'Medium' });
    assert.equal(await page("document.querySelector('#tool-size').value"), 'm');
    assert.deepEqual(await targets('change'), ['tool-size']);
  });

  await step('hover, focus, double-click and scrolling reach their element', async () => {
    await interact('hover', '#tool-row-2');
    assert.ok((await targets('mouseover')).includes('tool-row-2'));
    await interact('hover-off', '#tool-row-2');
    assert.ok((await targets('mouseout')).includes('tool-row-2'));
    await interact('focus', '#tool-name');
    assert.equal(await page('document.activeElement.id'), 'tool-name');
    await interact('double-click', '#tool-row-3');
    assert.deepEqual(await targets('click'), ['tool-row-3', 'tool-row-3']);
    assert.deepEqual(await targets('dblclick'), ['tool-row-3']);
    await interact('scroll', '#tool-scroll', { direction: 'down', distance: 120 });
    assert.equal(await page("document.querySelector('#tool-scroll').scrollTop"), 120);
    await page("document.querySelector('#tool-scroll').firstElementChild.innerHTML = '<p style=\"margin-top:500px\" id=\"tool-far\">Far away</p>'");
    await interact('scroll-into-view', '#tool-far');
    assert.ok(await page("document.querySelector('#tool-scroll').scrollTop") > 400);
  });

  await step('a drag drops the element with its data', async () => {
    await interact('drag', '#tool-drag', { targetSelector: '#tool-drop' });
    assert.deepEqual(await targets('drop'), ['tool-drop']);
    assert.equal(await outputText(), 'dropped tool-drag');
  });

  await step('a wait ends with the late text, and one that cannot end times out', async () => {
    await interact('click', '#tool-late');
    assert.equal((await ok('webview_wait_for', { text: 'Late text is here' })).found, true);
    assert.equal(await outputText(), 'Late text is here');
    await fails('webview_wait_for', { text: 'This text never comes', timeout: 200 }, 'completed', 'condition_timeout');
  });

  await step('act_and_verify clicks and waits for the result', async () => {
    const { verdict } = await ok('webview_act_and_verify', { action: 'click', selector: '#tool-late', waitForText: 'Late text is here' });
    assert.equal(verdict, 'passed');
    assert.equal(await outputText(), 'Late text is here');
    assert.deepEqual(await targets('click'), ['tool-late']);
  });

  await step('find_element counts every match and returns as many as asked', async () => {
    const { count, truncated, elements } = await ok('webview_find_element', { selector: '#tool-rows button', limit: 3 });
    assert.deepEqual([count, truncated, elements.map(element => element.id)], [8, true, ['tool-row-1', 'tool-row-2', 'tool-row-3']]);
    const matches = await ok('webview_find_element', { selector: '^Tool row [12]$', strategy: 'regex', target: 'text' });
    assert.ok(matches.count >= 2 && matches.elements.every(element => /^Tool row [12]$/u.test(element.text)), JSON.stringify(matches));
  });

  await step('search_snapshot reuses the last snapshot until something was done to the page', async () => {
    const search = async more => {
      const { cached, total } = await ok('webview_search_snapshot', { pattern: 'menuitem "Archive row"', ...more });
      return [cached, total];
    };
    // The page's word that `reset` has changed it may arrive after a snapshot, which is outdated then.
    await eventually('a search in the last snapshot', async () => {
      await ok('webview_dom_snapshot');
      const [cached, total] = await search();
      assert.equal(total, 0);
      return cached;
    });
    assert.deepEqual(await search({ fresh: true }), [false, 0]);
    await interact('click', '#tool-menu');
    assert.deepEqual(await search(), [false, 1]);
  });

  await step('ipc_monitor records an asynchronous command with its answer', async () => {
    const since = Date.now();
    await ok('ipc_monitor', { action: 'start' });
    await interact('click', '#tool-invoke');
    await ok('webview_wait_for', { text: 'async answer' });
    const { count, events: [entry] } = await recordedCalls(since);
    await ok('ipc_monitor', { action: 'stop' });
    assert.equal(count, 1);
    assert.deepEqual(entry.args, { text: 'async answer', delayMs: 300 });
    assert.ok(entry.duration_ms >= 290, JSON.stringify(entry));
  });

  await step('ipc_listen records an event of the backend', async () => {
    const since = Date.now();
    await ok('ipc_listen', { action: 'start', events: ['fixture-event'] });
    await interact('click', '#tool-emit');
    const { count, entries: [event] } = await recordedEvents(since);
    await ok('ipc_listen', { action: 'stop' });
    assert.equal(count, 1);
    assert.deepEqual([event.event, event.payload], ['fixture-event', { label: 'from the page' }]);
  });

  await step('ipc_monitor, ipc_listen and a capture session go on after a reload', async () => {
    const since = Date.now();
    await ok('ipc_monitor', { action: 'start' });
    await ok('ipc_listen', { action: 'start', events: ['fixture-event'] });
    const { captureSessionId } = await ok('ipc_capture', { action: 'start', options: { followPages: true, commands: ['fixture_echo_later'] } });
    const loadedAt = await page('performance.timeOrigin');
    await ok('webview_execute_js', { script: 'location.reload()' });
    // Sent at once: the click has to wait for the new page.
    await interact('click', '#tool-invoke');
    await interact('click', '#tool-emit');
    assert.notEqual(await page('performance.timeOrigin'), loadedAt);

    const { events: [call], monitors } = await recordedCalls(since);
    assert.deepEqual(call.args, { text: 'async answer', delayMs: 300 });
    assert.deepEqual(monitors.map(({ windowId, applied }) => [windowId, applied]), [['main', true]], JSON.stringify(monitors));
    const { entries: [event] } = await recordedEvents(since);
    assert.deepEqual(event.payload, { label: 'from the page' });
    const { events } = await eventually('the end of the command in ipc_query', async () => {
      const recorded = await ok('ipc_query', { captureSessionId });
      return recorded.events.at(-1)?.phase === 'succeeded' && recorded;
    });
    assert.deepEqual(events.map(({ command, phase }) => [command, phase]), [['fixture_echo_later', 'started'], ['fixture_echo_later', 'succeeded']]);
    const session = await ok('ipc_capture', { action: 'status', captureSessionId });
    assert.deepEqual([session.applied, session.coverage.pageGaps], [true, 1], JSON.stringify(session));

    await ok('ipc_capture', { action: 'stop', captureSessionId });
    await ok('ipc_listen', { action: 'stop' });
    await ok('ipc_monitor', { action: 'stop' });
  });

  await step('runtime_health names the way the page sends its IPC calls', async () => {
    const { ipc } = await eventually('an answer to the IPC check', async () => {
      const { checks } = await ok('runtime_health');
      return checks.ipc.status === 'responsive' && checks;
    });
    // ipc_monitor and ipc_capture see nothing when it is postMessage.
    assert.equal(ipc.transport, 'custom_protocol');
  });

  await step('read_log_file finds a console line once', async () => {
    const marker = `smoke-${randomUUID()}`;
    await page(`console.warn('${marker}')`);
    const { count, entries: [line] } = await eventually('the line in the console log', async () => {
      const log = await ok('read_log_file', { source: 'console', pattern: marker });
      return log.count > 0 && log;
    });
    assert.deepEqual([count, line.level, line.message], [1, 'warn', marker]);
  });

  await step('a disabled button is refused without a click, and the window stays usable', async () => {
    const { error } = await fails('webview_interact', { action: 'click', selector: '#tool-disabled' }, 'not_dispatched', 'not_actionable');
    assert.equal(error.reason, 'disabled');
    assert.deepEqual(await targets('pointerdown'), []);
    await fails('webview_interact', { action: 'click', selector: '#tool-missing' }, 'not_dispatched', 'target_not_found');
    await interact('click', '#tool-row-1');
  });

  await step('ipc_execute_command returns the answer or the error of the command', async () => {
    const command = 'fixture_echo_later';
    assert.deepEqual(await ok('ipc_execute_command', { command, args: { text: 'direct', delayMs: 10 } }), { echo: 'direct' });
    const { error } = await fails('ipc_execute_command', { command, args: { text: '', delayMs: 10 } }, 'failed', 'execution_failed');
    assert.match(error.message, /text must not be empty/u);
  });

  await step('a plain screenshot shows the page', async () => {
    const { data, image, error } = await call('webview_screenshot', { format: 'png' });
    assert.equal(error, undefined, JSON.stringify(error));
    assert.equal(image.mimeType, 'image/png');
    return { method: data.method, ...await assertCorners(image.bytes) };
  });
}

/** The other capture path of the default features: the window as the desktop shows it. */
async function exerciseWindowCapture(call) {
  const obstacle = {
    linux: 'xcap gets the list of windows from the window manager, and Xvfb has none',
    win32: 'xcap leaves out the windows of its own process',
  }[process.platform];
  const step = (name, body) => (obstacle ? skip(name, obstacle) : test(name, body));
  await step('a window capture through xcap shows the page', async () => {
    const { data, image, error } = await call('webview_screenshot', { source: 'window_native', format: 'png' });
    assert.equal(error, undefined, JSON.stringify(data));
    assert.equal(data.captureSource, 'window_native');
    return assertCorners(image.bytes);
  });
  await step('a window that was never shown is not taken for the visible one of the same title', async () => {
    await expecting(call).fails('webview_screenshot', { source: 'window_native', windowId: 'secondary' }, 'not_dispatched', 'window_not_visible');
  });
}

/** What a picture must hide, how it is labelled and how it is made smaller. Each step brings a page of its own. */
async function exercisePictures(call) {
  const { ok, fails } = expecting(call);
  const take = async args => {
    const { data, image, error, outcome } = await call('webview_screenshot', args);
    assert.equal(error, undefined, JSON.stringify(outcome ?? error));
    return { data, bytes: image.bytes };
  };
  // Nothing on these pages has this colour except what must be hidden.
  const secret = 'border:0;background:rgb(255,0,255);color:rgb(255,0,255)';
  const field = `<input type="password" value="secret" style="position:absolute;inset:0;margin:0;box-sizing:border-box;width:100%;height:100%;${secret}">`;
  const showing = ({ pixels }, wanted) => {
    let count = 0;
    for (let n = 0; n < pixels.length; n += 4) if (wanted(pixels[n], pixels[n + 1], pixels[n + 2])) count++;
    return count;
  };
  const isSecret = (red, green, blue) => red > 150 && blue > 150 && green < Math.min(red, blue) - 70;
  const isBlack = (red, green, blue) => red + green + blue < 30;

  await test('a picture hides passwords and what is marked as sensitive, wherever they are', async () => {
    await page(`(() => {
      const field = '${field}';
      for (const mode of ['open', 'closed']) {
        customElements.define(mode + '-card', class extends HTMLElement {
          constructor() { super(); this.attachShadow({ mode }).innerHTML = field; }
        });
      }
      document.body.style.cssText = 'margin:0;background:#fff';
      document.body.innerHTML = '<div>' + field + '</div><open-card></open-card><closed-card></closed-card>'
        + '<iframe></iframe><div data-connector-sensitive style="${secret}">secret</div><canvas></canvas>';
      [...document.body.children].forEach((part, n) => {
        part.style.cssText += ';position:absolute;border:0;width:120px;height:60px;left:' + (40 + 160 * (n % 3)) + 'px;top:' + (40 + 100 * Math.floor(n / 3)) + 'px';
      });
      const drawing = document.querySelector('canvas').getContext('2d');
      drawing.fillStyle = 'rgb(240,140,20)';
      drawing.fillRect(0, 0, 300, 150);
      const frame = document.querySelector('iframe');
      return new Promise(done => { frame.onload = () => done(true); frame.srcdoc = '<body>' + field; });
    })()`);
    const { image, at } = await openPicture((await take({ format: 'png' })).bytes);
    const colours = { black: [0, 0, 0], drawing: [240, 140, 20], secret: [255, 0, 255], page: [255, 255, 255] };
    const seen = [0, 1, 2, 3, 4, 5].map(n => nearest(at(100 + 160 * (n % 3), 70 + 100 * Math.floor(n / 3)), colours));
    assert.deepEqual(seen, ['black', 'black', 'black', 'black', 'black', 'drawing']);
    assert.equal(showing(image, isSecret), 0);
  });

  await test('a password field that never stands still is hidden in every picture', async () => {
    for (let n = 0; n < 5; n++) {
      // One way only: a capture covers all between the two places where it saw the field, but not a detour.
      await page(`(() => {
        document.body.innerHTML = '<div style="position:absolute;top:100px;width:120px;height:40px">${field}</div>';
        const box = document.body.firstChild;
        let x = 0;
        const move = () => {
          x = Math.min(x + 3, 900);
          box.style.left = x + 'px';
          if (box.isConnected) requestAnimationFrame(move);
        };
        move();
      })()`);
      const { image } = await openPicture((await take({ format: 'png' })).bytes);
      assert.equal(showing(image, isSecret), 0);
      assert.ok(showing(image, isBlack) > 0, 'The field is not in the picture');
    }
  });

  await test('labels are drawn only on the elements that the refs still mean', async () => {
    await page(`document.body.innerHTML = ['alpha', 'beta', 'gamma', 'delta'].map(name => '<p id="' + name + '"><button>' + name + '</button></p>').join('')`);
    const { snapshot } = await ok('webview_dom_snapshot', { maxTokens: 0 });
    const refs = Object.fromEntries([...snapshot.matchAll(/button "(\w+)".*?ref=(e\d+)/gu)].map(([, name, ref]) => [name, ref]));
    // As when a list renders again: one item moves, one goes, one is made anew and looks the same.
    const tops = await page(`(() => {
      const item = name => document.getElementById(name);
      document.body.prepend(item('gamma'));
      item('beta').remove();
      item('delta').outerHTML = item('delta').outerHTML;
      return Object.fromEntries(['alpha', 'gamma'].map(name => [name, item(name).firstChild.getBoundingClientRect().top]));
    })()`);
    const { data } = await take({ annotate: true });
    assert.deepEqual(
      Object.fromEntries(data.annotations.map(label => [label.ref, Math.round(label.rectCssPx.y)])),
      { [refs.alpha]: Math.round(tops.alpha), [refs.gamma]: Math.round(tops.gamma) },
    );
    assert.deepEqual(data.notAnnotated.stale, [refs.beta, refs.delta]);
    for (const name of ['beta', 'delta']) await fails('webview_interact', { action: 'click', selector: `@${refs[name]}` }, 'not_dispatched', 'stale_ref');
  });

  await test('a picture over the byte limit is made smaller, and the reply says so', async () => {
    await page(`(() => {
      document.body.innerHTML = '<canvas style="position:fixed;inset:0;width:100vw;height:100vh"></canvas>';
      const canvas = document.body.firstChild;
      canvas.width = innerWidth;
      canvas.height = innerHeight;
      const drawing = canvas.getContext('2d'), noise = drawing.createImageData(canvas.width, canvas.height);
      for (let n = 0; n < noise.data.length; n += 65536) crypto.getRandomValues(noise.data.subarray(n, n + 65536));
      for (let n = 3; n < noise.data.length; n += 4) noise.data[n] = 255;
      drawing.putImageData(noise, 0, 0);
    })()`);
    const { data, bytes } = await take({ maxBytes: 300_000 });
    assert.ok(bytes.length <= 300_000, `${bytes.length} bytes`);
    assert.deepEqual([data.downscale.applied, data.downscale.reason], [true, 'byte_budget'], JSON.stringify(data.downscale));
  });

  // Back to the fixture's own page, for the steps that follow.
  await ok('webview_execute_js', { script: 'location.reload()' });
}

/**
 * The plugin's hooks for page loads, which no unit test reaches: every page gets the bridge at once, IPC capture follows
 * it there, and a navigation is known before the page goes. An image that never arrives keeps a page loading for ever, so
 * none of this may wait until a page has finished.
 */
async function exercisePageLoads(call) {
  const { ok } = expecting(call);
  const interact = (action, selector) => ok('webview_interact', { action, selector });
  const reload = () => ok('webview_execute_js', { script: 'location.reload()' });
  const finished = () => eventually('a page that has finished loading', () => page("document.readyState === 'complete'"));
  const state = () => page("({ loadedAt: performance.timeOrigin, readyState: document.readyState, arrived: document.querySelector('#tool-pending-image').complete })");

  await test('a page is usable while one of its images never arrives, also after a reload', async () => {
    await finished();
    await page('window.__TOOL_FIXTURE__.addPendingImage()');
    await interact('click', '#tool-row-1');
    assert.deepEqual(await targets('click'), ['tool-row-1']);
    const { loadedAt, ...before } = await state();
    assert.deepEqual(before, { readyState: 'complete', arrived: false });

    await ok('ipc_monitor', { action: 'start' });
    const since = Date.now();
    await reload();
    // The page has to connect by itself. A command would connect it, so nothing is sent to it until then.
    const connectedAfterMs = await eventually('the connection of the new page', async () => {
      const elapsed = Date.now() - since;
      const { clients } = await ok('bridge_status');
      return clients.some(({ windowId, ageMs }) => windowId === 'main' && ageMs < elapsed) && elapsed;
    });
    await interact('click', '#tool-row-2');
    await interact('click', '#tool-invoke');
    assert.deepEqual(await targets('click'), ['tool-row-2', 'tool-invoke']);
    await eventually('the command in ipc_get_captured', async () => (await ok('ipc_get_captured', { filter: 'fixture_echo_later', since })).count > 0);
    await ok('ipc_monitor', { action: 'stop' });
    const { data, image, error } = await call('webview_screenshot', { format: 'png' });
    assert.equal(error, undefined, JSON.stringify(data));
    await assertCorners(image.bytes);
    const { loadedAt: reloadedAt, ...after } = await state();
    assert.notEqual(reloadedAt, loadedAt);
    assert.deepEqual(after, { readyState: 'interactive', arrived: false });
    return { connectedAfterMs };
  });

  await test('a command sent right after a reload runs on the new page, although the old one was still loading', async () => {
    const { loadedAt } = await state();
    await reload();
    await interact('click', '#tool-row-3');
    assert.deepEqual(await targets('click'), ['tool-row-3']);
    const { loadedAt: reloadedAt, ...after } = await state();
    assert.notEqual(reloadedAt, loadedAt);
    assert.deepEqual(after, { readyState: 'interactive', arrived: false });
  });

  // Back to a page that finishes, for all steps that follow.
  await page("(sessionStorage.removeItem('tool-pending-image'), location.reload())");

  await test('a command sent while the page is busy leaving is not lost with it', async () => {
    await finished();
    const loadedAt = await page('performance.timeOrigin');
    await page('window.__TOOL_FIXTURE__.reloadSlowly()');
    await eventually('an answer of the next page', async () => {
      // By then the page is busy. A lost read locks nothing, so the steps that follow can still run.
      await delay(500);
      const { result, error, outcome } = await app.socket.request({ type: 'execute_js', script: 'performance.timeOrigin', read_only: true });
      // On a slow machine it is refused while there is no new page yet.
      assert.ok(!error || outcome.execution === 'not_dispatched', JSON.stringify(outcome));
      return !error && result !== loadedAt;
    });
  });
}

/** The pixels of a picture of the whole page, by their place in the page. */
async function openPicture(png) {
  const image = decodeRgbaPng(png);
  const viewport = await page('({ width: innerWidth, height: innerHeight })');
  const scale = image.width / viewport.width;
  assert.ok(Math.abs(image.height / viewport.height - scale) < 0.02, `The image is ${image.width}x${image.height} of a page of ${viewport.width}x${viewport.height}`);
  return { image, viewport, at: (x, y) => image.pixel(Math.floor(x * scale), Math.floor(y * scale)).slice(0, 3) };
}

/** The name of the closest colour, because a capture can be in the colours of the display. */
function nearest(colour, named) {
  const distance = other => Math.hypot(...colour.map((channel, n) => channel - other[n]));
  return Object.keys(named).toSorted((a, b) => distance(named[a]) - distance(named[b]))[0];
}

/** The page has a marker of its own colour in each corner. */
async function assertCorners(png) {
  const { image, viewport, at } = await openPicture(png);
  const [right, bottom] = [viewport.width - 24, viewport.height - 24];
  const markers = { 'top left': [17, 231, 59], 'top right': [221, 31, 211], 'bottom left': [51, 97, 227], 'bottom right': [239, 173, 41] };
  const seen = { 'top left': at(24, 24), 'top right': at(right, 24), 'bottom left': at(24, bottom), 'bottom right': at(right, bottom) };
  for (const [corner, colour] of Object.entries(seen)) assert.equal(nearest(colour, markers), corner, `The corners are ${JSON.stringify(seen)}`);
  return { imageSize: [image.width, image.height], viewport, corners: seen };
}

async function exerciseCli() {
  const step = (name, body) => test(`CLI: ${name}`, async () => {
    await page('window.__TOOL_FIXTURE__.reset()');
    return body();
  });
  const fails = async (error, ...args) => {
    const { code, stdout, stderr } = await execute(cliBinary, args);
    assert.notEqual(code, 0, stdout);
    assert.match(stdout + stderr, error);
  };
  await step('status names the app that was found', async () => {
    const status = await cli('status', '--json');
    assert.ok(status.includes(identifier) && status.includes(String(app.port)), status);
  });
  await step('doctor finds nothing wrong with the running app', async () => {
    // It misses the source code in this project, so its exit code says nothing here.
    const { stdout } = await execute(cliBinary, ['doctor', '--json']);
    const { app: found, sections } = JSON.parse(stdout);
    assert.deepEqual([found.id, found.port, found.mcp_port], [identifier, app.port, app.port + 1]);
    const { checks } = sections.find(({ name }) => name === 'Runtime');
    assert.ok(checks.some(({ label }) => label.startsWith('MCP Streamable HTTP')), stdout);
    assert.deepEqual(checks.filter(({ status }) => status !== 'ok'), []);
  });
  await step('a ref printed by one command works in the next', async () => {
    const refs = Object.fromEntries(openRows(await cli('snapshot', '-i', '--no-split')));
    await cli('click', refs[8]);
    assert.deepEqual(await targets('click'), ['tool-row-8']);
  });
  await step('a ref printed earlier acts on its own element or is refused, after a change and after a reload', () => assertRefsKeepTheirElement({
    snapshot: () => cli('snapshot', '-i', '--no-split'),
    click: ref => cli('click', ref),
    refused: ref => fails(/stale_ref/u, 'click', ref),
  }));
  await step('fill, press and get value', async () => {
    await cli('fill', '#tool-name', 'Ada!');
    await cli('press', 'Backspace');
    assert.equal((await cli('get', 'value', '#tool-name')).trim(), 'Ada');
  });
  await step('act, wait and locator', async () => {
    await cli('act', 'click', '#tool-late', '--wait-text', 'Late text is here');
    await cli('wait', '--text', 'Late text is here');
    await cli('click', '#tool-menu');
    await cli('locator', '--role', 'menuitem', '--name', 'Copy row', '--action', 'click');
    assert.equal(await outputText(), 'Copy row');
  });
  await step('ipc exec and logs', async () => {
    const marker = `smoke-${randomUUID()}`;
    assert.match(await cli('ipc', 'exec', 'fixture_echo_later', '-a', JSON.stringify({ text: marker, delayMs: 10 })), new RegExp(marker, 'u'));
    await page(`console.error('${marker}')`);
    await eventually('the line in logs', async () => (await cli('logs', '-p', marker)).includes(marker));
  });
  await step('a refused click ends with a failure', () => fails(/not_actionable/u, 'click', '#tool-disabled'));
  await step('a screenshot is written as a file', async () => {
    const file = join(sandbox, 'cli.png');
    await cli('screenshot', file);
    return assertCorners(readFileSync(file));
  });
}

// ---------------------------------------------------------------- the run

/** Both programs that look for the app must reach the one running now. */
async function assertFound(standalone, options) {
  const marker = randomUUID();
  await page(`window.__TOOL_FIXTURE__.marker = '${marker}'`);
  const script = 'window.__TOOL_FIXTURE__.marker';
  if (standalone) {
    const { data, error } = await standalone('webview_execute_js', { script });
    assert.deepEqual([data, error], [marker, undefined]);
  }
  const { code, stdout, stderr } = await execute(cliBinary, ['eval', script], options);
  assert.equal(code, 0, stdout + stderr);
  assert.ok(stdout.includes(marker), stdout);
}

async function run() {
  for (const program of [fixtureBinary, cliBinary, mcpBinary]) assert.ok(existsSync(program), `Build ${program} first`);
  // `cargo tauri dev` runs the app from target/, where it leaves its record.
  const built = join(project, 'src-tauri/target/debug', `connector-workflow-fixture${suffix}`);
  const installed = join(sandbox, 'installed', `connector-workflow-fixture${suffix}`);
  for (const executable of [built, installed]) {
    mkdirSync(resolve(executable, '..'), { recursive: true });
    copyFileSync(fixtureBinary, executable);
  }
  mkdirSync(home, { recursive: true });
  writeFileSync(join(project, 'src-tauri/tauri.conf.json'), JSON.stringify({ productName: 'Tools fixture', identifier }));

  await startApp(built, FIRST_PORTS);
  await exercise('WebSocket', overSocket(app.socket));
  const embedded = overMcp(await embeddedMcp(app.port + 1));
  await exercise('embedded MCP', embedded);
  await exerciseWindowCapture(embedded);
  await exercisePictures(embedded);
  await exercisePageLoads(embedded);
  const standalone = overMcp(await standaloneMcp());
  await exercise('standalone MCP', standalone);
  await exerciseCli();

  await stopApp();
  await startApp(built, RESTART_PORTS);
  await test('the running MCP server and the CLI find the app after a restart on other ports', () => assertFound(standalone));

  await stopApp();
  await startApp(installed, INSTALLED_PORTS);
  await test('both find an app that runs outside its project', () => assertFound(standalone));
  await test('the CLI finds the app by its port from an unrelated folder', () => assertFound(undefined, {
    cwd: home,
    extra: { TAURI_CONNECTOR_PORT_RANGE: `${INSTALLED_PORTS}-${INSTALLED_PORTS + 2}` },
  }));
}

try {
  await run();
} catch (error) {
  console.error(String(error.stack || error));
  process.exitCode = 1;
} finally {
  for (const cleanup of cleanups) cleanup();
  await stopApp();
  const resultPath = join(output, 'result.json');
  writeFileSync(resultPath, JSON.stringify({
    platform: process.platform,
    layer: 'native-webview',
    tests,
    passed: tests.length > 0 && !process.exitCode,
  }, null, 2));
  console.log(`Native tool evidence: ${resultPath}`);
  try {
    rmSync(sandbox, { recursive: true, force: true, maxRetries: 5 });
  } catch (error) {
    // Windows can keep a file of a stopped program open for a while.
    console.warn(`Left behind: ${error.message}`);
  }
}
