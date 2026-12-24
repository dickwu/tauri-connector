import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, readdirSync, readFileSync, realpathSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { after, test } from 'node:test';
import { fileURLToPath } from 'node:url';
import { setTimeout as delay } from 'node:timers/promises';
import { assertKnownCommand, startFakeConnector } from './fake-connector.mjs';

const root = fileURLToPath(new URL('../', import.meta.url));
const { Connection, findEndpoint, replyTimeout, send } = await import('../skill/scripts/connector.ts');
const { Session } = await import('../server/src/session.ts');
const { liftImages, toCommand, tools } = await import('../server/src/tools.ts');

// Discovery depends on the working directory and the environment, so neither may leak in.
for (const name of Object.keys(process.env)) if (name.startsWith('TAURI_CONNECTOR_')) delete process.env[name];
const project = realpathSync(mkdtempSync(join(tmpdir(), 'connector-typescript-')));
mkdirSync(join(project, 'src-tauri/target/debug'), { recursive: true });
process.chdir(project);
const apps = [];
after(async () => {
  await Promise.all(apps.map((app) => app.stop()));
  process.chdir(root);
  rmSync(project, { recursive: true, force: true });
});

async function startApp(respond, options) {
  const app = await startFakeConnector(respond, options);
  apps.push(app);
  return app;
}

/** Run `body` with environment variables set. */
async function withEnv(variables, body) {
  Object.assign(process.env, variables);
  try {
    return await body();
  } finally {
    for (const name of Object.keys(variables)) delete process.env[name];
  }
}

/** Run `body` and return what it wrote with console.error. */
async function stderrOf(body) {
  const { error } = console;
  let text = '';
  console.error = (...parts) => { text += `${parts.join(' ')}\n`; };
  try {
    await body();
    return text;
  } finally {
    console.error = error;
  }
}

function run(file, args, env) {
  return new Promise((done, failed) => {
    const child = spawn(process.execPath, [resolve(root, file), ...args], { env: { ...process.env, ...env }, timeout: 30_000 });
    let stdout = '';
    let stderr = '';
    child.stdout.on('data', (data) => { stdout += data; });
    child.stderr.on('data', (data) => { stderr += data; });
    child.once('error', failed);
    child.once('close', (code, signal) => {
      if (signal) failed(new Error(`${file} ${args.join(' ')} was stopped (${signal}) after 30 s: ${stderr}`));
      else done({ code, stdout, stderr });
    });
  });
}

/** Run a client command against a fake app and check the one command it sends. */
async function sends(file, args, expected, result = {}) {
  const app = await startApp(() => ({ result }));
  const outcome = await run(file, args, { TAURI_CONNECTOR_PORT: String(app.port) });
  assert.equal(outcome.code, 0, outcome.stderr);
  assert.equal(app.commands.length, 1, `${file} ${args.join(' ')}`);
  const [{ id, ...command }] = app.commands;
  assertKnownCommand(command);
  assert.deepEqual(command, expected, `${file} ${args.join(' ')}`);
  return outcome;
}

function writePidFile(name, record) {
  const path = join(project, 'src-tauri/target', name);
  writeFileSync(path, JSON.stringify({ app_name: 'Fake', app_id: 'dev.fake', started_at: 1, ...record }));
  return path;
}

const deadPid = spawnSync(process.execPath, ['-e', '']).pid;

test('the three connection helpers are one file', () => {
  const canonical = readFileSync(resolve(root, 'skill/scripts/connector.ts'), 'utf8');
  for (const copy of ['cli/src/connector.ts', 'server/src/connector.ts']) {
    assert.equal(readFileSync(resolve(root, copy), 'utf8'), canonical, `${copy} differs from skill/scripts/connector.ts`);
  }
});

test('every skill script keeps its command line', async () => {
  const main = { window_id: 'main' };
  const rows = [
    [['click.ts', '#save'], { type: 'interact', action: 'click', selector: '#save', strategy: 'css', ...main }],
    [['click.ts', 'Save', 'text'], { type: 'interact', action: 'click', selector: 'Save', strategy: 'text', ...main }],
    [
      ['drag.ts', '#a', '10,20', '--steps', '5', '--duration', '900'],
      { type: 'interact', action: 'drag', selector: '#a', strategy: 'css', steps: 5, duration_ms: 900, drag_strategy: 'auto', target_x: 10, target_y: 20, ...main },
    ],
    [
      ['drag.ts', '#a', '#b', '--strategy', 'pointer'],
      { type: 'interact', action: 'drag', selector: '#a', strategy: 'css', steps: 10, duration_ms: 300, drag_strategy: 'pointer', target_selector: '#b', ...main },
    ],
    [['eval.ts', '1 + 1'], { type: 'execute_js', script: '1 + 1', ...main }],
    [['eval.ts', '1 + 1', '--timeout', '60000'], { type: 'execute_js', script: '1 + 1', timeout_ms: 60_000, ...main }],
    [['events.ts', 'listen', 'saved, closed'], { type: 'ipc_listen', action: 'start', events: ['saved', 'closed'] }],
    [['events.ts', 'captured', '-p', 'sav.*', '--since', '5', '-n', '7'], { type: 'event_get_captured', pattern: 'sav.*', since: 5, limit: 7 }],
    [['events.ts', 'stop'], { type: 'ipc_listen', action: 'stop' }],
    [['fill.ts', '#name', 'Ada'], { type: 'webview_act_and_verify', action: 'fill', selector: '#name', text: 'Ada', ...main }],
    [['fill.ts', '@e3', '', '--window', 'settings'], { type: 'webview_act_and_verify', action: 'fill', selector: '@e3', text: '', window_id: 'settings' }],
    [['find.ts', '//li', 'xpath'], { type: 'find_element', selector: '//li', strategy: 'xpath', ...main }],
    [['hover.ts', '#menu'], { type: 'interact', action: 'hover', selector: '#menu', strategy: 'css', ...main }],
    [['hover.ts', '--off', '#menu'], { type: 'interact', action: 'hover-off', selector: '#menu', strategy: 'css', ...main }],
    [['logs.ts', '5', 'save', '-l', 'error', '--pattern', 'E\\d'], { type: 'console_logs', lines: 5, filter: 'save', level: 'error', pattern: 'E\\d', ...main }],
    [['resources.ts'], { type: 'resources', action: 'list' }],
    [['resources.ts', 'release', 'r1'], { type: 'resources', action: 'release', request_id: 'r1' }],
    [['resources.ts', 'release', '--all'], { type: 'resources', action: 'release', all: true }],
    [['snapshot.ts'], { type: 'dom_snapshot', mode: 'ai', react_enrich: true, follow_portals: true, ...main }],
    [['snapshot.ts', '--max-tokens', '900', '--no-react'], { type: 'dom_snapshot', mode: 'ai', max_tokens: 900, react_enrich: false, follow_portals: true, ...main }],
    [['snapshot.ts', 'structure', '#app', '--no-split'], { type: 'dom_snapshot', mode: 'structure', selector: '#app', no_split: true, react_enrich: true, follow_portals: true, ...main }],
    [['wait.ts', '#done', '2500'], { type: 'wait_for', selector: '#done', strategy: 'css', timeout: 2_500, ...main }],
    [['wait.ts', 'Saved', '--text'], { type: 'wait_for', text: 'Saved', timeout: 10_000, ...main }],
    [['windows.ts'], { type: 'window_list' }],
    [['windows.ts', 'settings'], { type: 'window_info', window_id: 'settings' }],
  ];
  const scripts = readdirSync(resolve(root, 'skill/scripts')).filter((name) => name.endsWith('.ts') && name !== 'connector.ts');
  assert.deepEqual(new Set([...rows.map(([[script]]) => script), 'screenshot.ts', 'state.ts', 'workflow.ts']), new Set(scripts));
  await Promise.all(rows.map(([[script, ...args], expected]) => sends(`skill/scripts/${script}`, args, expected)));

  const image = join(project, 'shot.webp');
  const { stdout } = await sends(
    'skill/scripts/screenshot.ts',
    [image, '640'],
    { type: 'screenshot', format: 'webp', quality: 80, max_width: 640, ...main },
    { base64: Buffer.from('image').toString('base64'), width: 640, height: 400, method: 'test' },
  );
  assert.equal(stdout, `Saved ${image} (5 bytes, 640x400, test)\n`);
  assert.equal(readFileSync(image, 'utf8'), 'image');

  const app = await startApp(({ type }) => ({ result: type === 'bridge_status' ? { workflowProtocolVersion: 1 } : { status: 'failed' } }));
  const env = { TAURI_CONNECTOR_PORT: String(app.port), TAURI_CONNECTOR_WORKFLOW_TOKEN: 't'.repeat(32) };
  const state = await run('skill/scripts/state.ts', [], env);
  assert.equal(JSON.parse(state.stdout).app.identifier, 'dev.fake', state.stderr);
  const workflow = await run('skill/scripts/workflow.ts', ['get', '{"runId":"r1"}'], env);
  assert.deepEqual([workflow.code, JSON.parse(workflow.stdout)], [1, { status: 'failed' }], workflow.stderr);
  app.commands.forEach(assertKnownCommand);
  assert.deepEqual(app.commands.map(({ id, ...command }) => command), [
    { type: 'bridge_status' },
    { type: 'workflow', operation: 'workflow_get', args: { runId: 'r1', authToken: 't'.repeat(32) } },
  ]);
});

test('every CLI command forwards one plugin command', async () => {
  const main = { window_id: 'main' };
  await Promise.all([
    ...Object.entries({
      click: 'click', dblclick: 'double-click', hover: 'hover', focus: 'focus', check: 'check', uncheck: 'uncheck', scrollintoview: 'scroll-into-view',
    }).map(([command, action]) => [[command, '@e7'], { type: 'interact', action, selector: '@e7', ...main }]),
    [['fill', '@e5', 'Ada', 'Lovelace'], { type: 'keyboard', action: 'fill', selector: '@e5', text: 'Ada Lovelace', ...main }],
    [['type', '#name', "it's"], { type: 'keyboard', action: 'type', selector: '#name', text: "it's", ...main }],
    [['press', 'Meta+z'], { type: 'keyboard', action: 'press', key: 'Meta+z', ...main }],
    [['select', '#size', 'Large'], { type: 'interact', action: 'select', selector: '#size', value: 'Large', ...main }],
    [['scroll', 'up', '120', '--selector', '#list'], { type: 'interact', action: 'scroll', direction: 'up', distance: 120, selector: '#list', ...main }],
    [['wait', '#done', '--timeout', '900'], { type: 'wait_for', selector: '#done', timeout: 900, ...main }],
    [['wait', '--text', 'Saved'], { type: 'wait_for', text: 'Saved', timeout: 5_000, ...main }],
    [['eval', '1', '+', '1'], { type: 'execute_js', script: '1 + 1', ...main }],
    [['get', 'title'], { type: 'execute_js', script: 'document.title', read_only: true, ...main }],
    [['windows'], { type: 'window_list' }],
  ].map(([args, expected]) => sends('cli/src/index.ts', args, expected)));

  const styles = await sends('cli/src/index.ts', ['get', 'styles', '@e4'], { type: 'get_styles', selector: '@e4', ...main }, { styles: { color: 'red' } });
  assert.deepEqual(JSON.parse(styles.stdout), { color: 'red' });
  const logs = await sends(
    'cli/src/index.ts',
    ['logs', '-n', '2', '-f', 'care'],
    { type: 'console_logs', lines: 2, filter: 'care', ...main },
    { logs: [{ level: 'warn', message: 'careful', timestamp: 0 }] },
  );
  assert.match(logs.stdout, /WARN {2}careful\n$/);

  const app = await startApp();
  const selected = await run('cli/src/index.ts', ['select', '#sizes', 'Large', 'Small'], { TAURI_CONNECTOR_PORT: String(app.port) });
  assert.equal(selected.code, 0, selected.stderr);
  assert.deepEqual(app.commands.map(({ id, ...command }) => command), ['Large', 'Small'].map((value) => (
    { type: 'interact', action: 'select', selector: '#sizes', value, ...main }
  )));
});

test('the CLI reads the properties of an element', async () => {
  const element = {
    textContent: ' Save ',
    innerHTML: '<b>Save</b>',
    value: 'draft',
    getAttribute: (name) => (name === 'data-id' ? '7' : null),
    getBoundingClientRect: () => ({ x: 1, y: 2, width: 3, height: 4, top: 2 }),
  };
  const document = { querySelector: (selector) => (selector === '#save' ? element : null), querySelectorAll: () => [element, element] };
  const app = await startApp(({ script }) => ({ result: new Function('document', `return (${script})`)(document) }));
  for (const [args, expected] of [
    [['text', '#save'], 'Save'],
    [['html', '#save'], '<b>Save</b>'],
    [['value', '#save'], 'draft'],
    [['attr', '#save', 'data-id'], '7'],
    [['count', '.row'], '2'],
    [['box', '#save'], JSON.stringify({ x: 1, y: 2, width: 3, height: 4 }, null, 2)],
  ]) {
    const { stdout, stderr } = await run('cli/src/index.ts', ['get', ...args], { TAURI_CONNECTOR_PORT: String(app.port) });
    assert.equal(stdout, `${expected}\n`, `get ${args.join(' ')} ${stderr}`);
  }
  assert.ok(app.commands.every((command) => command.type === 'execute_js' && command.read_only));
});

test('what a log or a picture lacks is said on stderr', async () => {
  const main = { window_id: 'main' };
  const log = {
    logs: [{ level: 'warn', message: 'careful', timestamp: 0 }],
    olderDropped: true,
    warnings: [{ code: 'page_not_drained', message: 'The page did not answer', windows: ['main'] }],
  };
  const read = { type: 'console_logs', lines: 20, ...main };
  const script = await sends('skill/scripts/logs.ts', [], read, log);
  assert.equal(script.stdout, '[warn] careful\n--- 1 logs ---\n');
  const command = await sends('cli/src/index.ts', ['logs'], read, log);
  assert.match(command.stdout, /^.* WARN {2}careful\n$/);
  for (const { stderr } of [script, command]) {
    assert.match(stderr, /^warning: page_not_drained: The page did not answer\nOlder entries may be missing: /m);
  }

  const image = join(project, 'masked.png');
  const picture = await sends(
    'skill/scripts/screenshot.ts',
    [image],
    { type: 'screenshot', format: 'png', quality: 80, max_width: 1280, ...main },
    { base64: 'QUJD', width: 3, height: 2, method: 'test', warnings: [{ code: 'regions_blacked_out', message: 'One region is black' }] },
  );
  assert.equal(picture.stdout, `Saved ${image} (3 bytes, 3x2, test)\n`);
  assert.match(picture.stderr, /^warning: regions_blacked_out: One region is black$/m);

  // What a script returns is the app's: nothing in it is a warning of the connector.
  const value = await sends('skill/scripts/eval.ts', ['app.report'], { type: 'execute_js', script: 'app.report', ...main }, { warnings: [{ code: 'low_stock' }] });
  assert.doesNotMatch(value.stderr, /^warning: /m);
});

test('the CLI snapshot filters keep the lines that say what is missing', async () => {
  const snapshot = [
    '# overlays: dialog "Save"',
    '- main',
    '  - heading "Tasks"',
    '  - button "Save" [ref=e1]',
    '  - div [component=List, virtual-scroll, visible=3]',
    '  - ... 5 more listitem items',
    '  - [subtree: table] (900 tokens)',
  ];
  const expected = { type: 'dom_snapshot', mode: 'ai', include_refs: false, window_id: 'main' };
  const result = { snapshot: snapshot.join('\n'), meta: { refCount: 1 } };
  const compact = await sends('cli/src/index.ts', ['snapshot', '-c', '-d', '4'], { ...expected, max_depth: 4 }, result);
  assert.deepEqual(compact.stdout.trimEnd().split('\n'), snapshot.filter((line) => line !== '- main'));
  assert.match(compact.stderr, /1 refs captured/);
  const interactive = await sends('cli/src/index.ts', ['snapshot', '-i', '-s', '#app'], { ...expected, selector: '#app' }, result);
  assert.deepEqual(interactive.stdout.trimEnd().split('\n'), [snapshot[0], ...snapshot.slice(3)]);
});

test('the CLI reads elements by ref through the identity the plugin cached', async () => {
  const refs = { e4: { identity: 'node-4', semanticVersion: 'v1', pageEpoch: 'p1' } };
  const app = await startApp((command) => ({ result: command.type === 'get_cached_dom' ? { refs } : 'Save' }));
  const env = { TAURI_CONNECTOR_PORT: String(app.port) };
  const read = await run('cli/src/index.ts', ['get', 'text', '@e4'], env);
  assert.equal(read.stdout, 'Save\n', read.stderr);
  app.commands.forEach(assertKnownCommand);
  assert.match(app.commands[1].script, /resolveRef\("node-4", \{"semanticVersion":"v1","pageEpoch":"p1"\}\)/);
  assert.equal(app.commands[1].read_only, true);
  const unknown = await run('cli/src/index.ts', ['get', 'text', '@e9'], env);
  assert.equal(unknown.code, 1);
  assert.match(unknown.stderr, /Unknown ref: @e9/);
});

test('failures exit 1 with the reason', async () => {
  const replies = {
    '#gone': { error: 'Element not found', outcome: { error: { code: 'target_not_found' } } },
    '#legacy': { result: { error: 'Element not found on an older plugin' } },
    '#new': { error: 'Unknown action: check. Use: click' },
  };
  const app = await startApp((command) => replies[command.selector]);
  const env = { TAURI_CONNECTOR_PORT: String(app.port) };
  for (const [selector, expected] of [
    ['#gone', /^Error: Element not found$/m],
    ['#legacy', /older plugin/],
    ['#new', /needs a tauri-plugin-connector newer than 0\.17\.12/],
  ]) {
    for (const [file, ...args] of [['skill/scripts/click.ts', selector], ['cli/src/index.ts', 'check', selector]]) {
      const { code, stdout, stderr } = await run(file, args, env);
      assert.equal(code, 1, `${file} ${selector}`);
      assert.equal(stdout, '');
      assert.match(stderr, expected);
    }
  }
});

test('a client waits for the queue and for the work, whatever the command', () => {
  // The queue wait is the plugin's: giving up inside it abandons a command that would still run.
  assert.match(readFileSync(resolve(root, 'crates/client/src/lib.rs'), 'utf8'), /LEASE_QUEUE_WAIT_MS: u64 = 15_000;/);
  assert.equal(replyTimeout({ type: 'interact' }), 35_000);
  assert.equal(replyTimeout({ type: 'interact', duration_ms: 20_000 }), 55_000);
  assert.equal(replyTimeout({ type: 'execute_js' }), 50_000);
  assert.equal(replyTimeout({ type: 'execute_js', timeout_ms: 600_000 }), 620_000);
  assert.equal(replyTimeout({ type: 'ipc_execute_command', timeout_ms: 90_000 }), 110_000);
  assert.equal(replyTimeout({ type: 'wait_for', timeout: 60_000 }), 80_000);
  assert.equal(replyTimeout({ type: 'dom_snapshot', time_budget_ms: 10_000 }), 45_000);
  assert.equal(replyTimeout({ type: 'webview_act_and_verify', timeout: 9_000 }), 69_000);
  assert.equal(replyTimeout({ type: 'screenshot' }), 60_000);
  assert.equal(replyTimeout({ type: 'workflow' }), 65_000);
  assert.equal(replyTimeout({ type: 'window_list' }, 1_000), 21_000);
  return withEnv({ TAURI_CONNECTOR_TIMEOUT: '40000' }, () => {
    assert.equal(replyTimeout({ type: 'dom_snapshot' }), 60_000);
    assert.equal(replyTimeout({ type: 'execute_js', timeout_ms: 1_000 }), 21_000);
  });
});

test('a connection that closes ends the command at once, as an unknown outcome', async () => {
  const app = await startApp((_command, socket) => { socket.destroy(); });
  const started = Date.now();
  await withEnv({ TAURI_CONNECTOR_PORT: String(app.port) }, () => assert.rejects(
    send({ type: 'interact', action: 'click', selector: '#save' }),
    { code: 'outcome_unknown', message: /may have run/ },
  ));
  assert.ok(Date.now() - started < 5_000);
  await app.stop();
  await withEnv({ TAURI_CONNECTOR_PORT: String(app.port) }, () => assert.rejects(findEndpoint().then(Connection.open), {
    code: 'connection_failed',
    message: /from TAURI_CONNECTOR_PORT/,
  }));
});

test('parallel requests get their own replies, in whatever order these come', async () => {
  let answerFirst;
  const app = await startApp(({ script }) => {
    if (script === 'first') return new Promise((answer) => { answerFirst = () => answer({ result: script }); });
    setImmediate(answerFirst); // The reply to this one is out by then.
    return { result: script };
  });
  const connection = await Connection.open({ host: '127.0.0.1', port: app.port, source: 'the test' });
  const arrived = [];
  await Promise.all(['first', 'second'].map(async (script) => {
    const { result } = await connection.request({ type: 'execute_js', script });
    assert.equal(result, script);
    arrived.push(script);
  }));
  connection.close();
  assert.deepEqual(arrived, ['second', 'first']);
});

test('a reply without a usable id still ends the command it answers', async () => {
  const app = await startApp(() => ({ id: 'unknown', error: 'Invalid request: unknown variant `later`' }));
  await withEnv({ TAURI_CONNECTOR_PORT: String(app.port) }, async () => {
    assert.match((await send({ type: 'window_list' })).error, /unknown variant/);
  });
});

/** Two fake apps on neighbouring ports, so that one port range covers exactly both. */
async function startNeighbours(first, second) {
  for (;;) {
    const one = await startApp(undefined, first);
    try {
      return [one, await startApp(undefined, { ...second, port: one.port + 1 })];
    } catch (error) {
      await one.stop();
      // Taken by another program, or beyond the last port there is.
      if (!['EADDRINUSE', 'ERR_SOCKET_BAD_PORT'].includes(error.code)) throw error;
    }
  }
}

test('without a PID file the only app is used and named; otherwise nothing is guessed', async () => {
  const [one, two] = await startNeighbours({ appId: 'dev.one', name: 'One' }, { appId: 'dev.two', name: 'Two' });
  const range = { TAURI_CONNECTOR_PORT_RANGE: `${one.port}-${two.port}` };
  const onlyOne = { TAURI_CONNECTOR_PORT_RANGE: String(one.port) };
  const finds = async (port) => assert.equal((await findEndpoint()).port, port);
  await withEnv(range, () => assert.rejects(findEndpoint(), {
    code: 'app_not_found',
    message: new RegExp(`One \\(dev\\.one\\) on ${one.port}, Two \\(dev\\.two\\) on ${two.port}`),
  }));
  await stderrOf(() => withEnv({ ...range, TAURI_CONNECTOR_APP_ID: 'dev.two' }, () => finds(two.port)));
  const note = await stderrOf(() => withEnv(onlyOne, () => finds(one.port)));
  assert.match(note, new RegExp(`using One \\(dev\\.one\\) on port ${one.port}`));

  // A dead app's record must not hand the session to whatever else is running.
  const stale = writePidFile('.connector.json', { pid: deadPid, ws_port: 9555, app_id: 'dev.gone' });
  await withEnv(onlyOne, () => assert.rejects(findEndpoint(), {
    message: new RegExp(`dev\\.gone, but process ${deadPid} is not running`),
  }));
  await stderrOf(() => withEnv({ ...onlyOne, TAURI_CONNECTOR_ANY_APP: '1' }, () => finds(one.port)));
  rmSync(stale);

  await Promise.all([one.stop(), two.stop()]);
  await withEnv(range, () => assert.rejects(findEndpoint(), { code: 'app_not_found', message: /no app answers on ports/ }));
});

test('PID files: the newest live app, every instance, and an explicit file alone', async () => {
  const files = [
    writePidFile('.connector.json', { pid: process.pid, ws_port: 7001, app_id: 'dev.first', started_at: 10 }),
    writePidFile(`.connector-${process.ppid}.json`, { pid: process.ppid, ws_port: 7002, started_at: 20 }),
    writePidFile(`.connector-${deadPid}.json`, { pid: deadPid, ws_port: 7003, started_at: 30 }),
    writePidFile('debug/.connector.json', { pid: process.pid, ws_port: 7004, started_at: 40, startup_error: 'port in use' }),
  ];
  const note = await stderrOf(async () => assert.equal((await findEndpoint()).port, 7002));
  assert.match(note, /2 apps are running here/);
  const chosen = { TAURI_CONNECTOR_APP_ID: 'dev.first', TAURI_CONNECTOR_HOST: 'devbox' };
  assert.deepEqual(await withEnv(chosen, findEndpoint), { host: 'devbox', port: 7001, source: files[0] });
  await withEnv({ TAURI_CONNECTOR_PID_FILE: files[0] }, async () => assert.equal((await findEndpoint()).port, 7001));
  await withEnv({ TAURI_CONNECTOR_PID_FILE: files[2] }, () => assert.rejects(findEndpoint(), { code: 'app_not_found', message: /is not running/ }));
  await withEnv({ TAURI_CONNECTOR_PID_FILE: files[3] }, () => assert.rejects(findEndpoint(), { message: /did not start \(port in use\)/ }));
  await withEnv({ TAURI_CONNECTOR_PORT: 'nine' }, () => assert.rejects(findEndpoint(), { code: 'invalid_arguments' }));
  files.forEach((file) => rmSync(file));
});

test('an MCP session survives the late close of its old connection and an app restart', async () => {
  const [one, two, restarted] = await Promise.all([startApp(), startApp(), startApp()]);
  const session = new Session();
  const status = () => session.control({ action: 'status' });
  await session.control({ action: 'start', port: one.port });
  await session.control({ action: 'start', port: two.port });
  await one.stop();
  await delay(50); // The first connection's close event arrives while the second is in use.
  assert.equal(await status(), `Connected to ws://127.0.0.1:${two.port}`);
  await session.call({ type: 'window_list' });
  assert.equal(two.commands.length, 1);
  await session.control({ action: 'stop' });
  assert.equal(await status(), 'Not connected');

  const path = writePidFile('.connector.json', { pid: process.pid, ws_port: two.port });
  await session.control({ action: 'start' });
  await two.stop();
  for (let tries = 0; tries < 200 && await status() !== 'Not connected'; tries += 1) await delay(5);
  writePidFile('.connector.json', { pid: process.pid, ws_port: restarted.port });
  await Promise.all([session.call({ type: 'window_list' }), session.call({ type: 'bridge_status' })]);
  assert.deepEqual(restarted.commands.map(({ type }) => type).sort(), ['bridge_status', 'window_list']);
  rmSync(path);
});

test('driver_session start and stop also count while a call is connecting', async () => {
  const [one, two] = await Promise.all([startApp(), startApp()]);
  const click = { type: 'interact', action: 'click', selector: '#save' };
  const replaced = (call) => assert.rejects(call, { code: 'connection_failed', message: /Nothing was sent/ });
  await withEnv({ TAURI_CONNECTOR_PORT: String(one.port) }, async () => {
    const session = new Session();
    const connecting = replaced(session.call(click));
    assert.equal(await session.control({ action: 'start', port: two.port }), `Connected to ws://127.0.0.1:${two.port}`);
    await connecting;
    await session.call(click);
    assert.deepEqual([one.commands.length, two.commands.length], [0, 1]);

    await session.control({ action: 'stop' });
    const late = replaced(session.call(click));
    assert.equal(await session.control({ action: 'stop' }), 'Disconnected');
    await late;
    assert.equal(await session.control({ action: 'status' }), 'Not connected');
    assert.equal(two.commands.length, 1);
  });
});

test('driver_session start uses a host without a port, and refuses what it does not know', async () => {
  const app = await startApp();
  const session = new Session();
  await withEnv({ TAURI_CONNECTOR_PORT: String(app.port) }, async () => {
    assert.equal(await session.control({ action: 'start', host: 'localhost' }), `Connected to ws://localhost:${app.port}`);
    assert.equal(await session.control({ action: 'start' }), `Connected to ws://127.0.0.1:${app.port}`);
  });
  await assert.rejects(session.control({ action: 'start', appInstanceId: 'other' }), { code: 'invalid_arguments', message: /no argument appInstanceId/ });
  await session.control({ action: 'stop' });
});

test('every MCP tool forwards to a command and to fields the plugin has', () => {
  const sample = { string: 'x', number: 1, boolean: true, array: [], object: {} };
  for (const { name, inputSchema: { properties } } of tools) {
    if (name === 'manage_window') continue; // Its action selects the command; checked below.
    const args = Object.fromEntries(Object.entries(properties).map(([key, { type, enum: choices }]) => [key, choices?.at(-1) ?? sample[type]]));
    assertKnownCommand(toCommand(name, args));
  }
  for (const [args, command] of [
    [{ action: 'list' }, { type: 'window_list' }],
    [{ action: 'info', windowId: 'settings' }, { type: 'window_info', window_id: 'settings' }],
    [{ action: 'focus' }, { type: 'window_focus' }],
    [{ action: 'resize', width: 800, height: 600 }, { type: 'window_resize', width: 800, height: 600 }],
  ]) {
    assertKnownCommand(command);
    assert.deepEqual(toCommand('manage_window', args), command);
  }
  assert.deepEqual(toCommand('ipc_execute_command', { command: 'save', args: { userId: 1 } }), { type: 'ipc_execute_command', command: 'save', args: { userId: 1 } });
  assert.deepEqual(toCommand('webview_screenshot', { maxWidth: 640, windowId: null }), { type: 'screenshot', max_bytes: 3_145_728, max_width: 640 });
  assert.throws(() => toCommand('webview_interact', { action: 'click', selektor: '#a' }), /no argument selektor.*selector/);
  assert.throws(() => toCommand('webview_interact', { action: 'poke' }), /action must be one of click/);
  assert.throws(() => toCommand('webview_find_element', {}), /needs selector/);
  assert.throws(() => toCommand('constructor', {}), /Unknown tool/);
});

test('every MCP tool offers arguments and choices of the Rust tool of that name', () => {
  const schema = readFileSync(resolve(root, 'plugin/src/mcp_tool_schema.rs'), 'utf8');
  const definitions = new Map(schema.split('tool_def("').map((text) => [text.slice(0, text.indexOf('"')), text]));
  definitions.set('webview_screenshot', schema.slice(schema.indexOf('fn screenshot_schema()')));
  for (const { name, inputSchema: { properties } } of tools) {
    assert.ok(definitions.has(name), `the plugin has no tool ${name}`);
    for (const [key, { enum: choices, items }] of Object.entries(properties)) {
      if (name === 'webview_dom_snapshot' && key === 'type') continue; // The Rust tools take this older name of mode, but do not list it.
      const [, theirs] = new RegExp(`"${key}": (.*)`).exec(definitions.get(name)) ?? [];
      assert.ok(theirs, `the plugin's ${name} does not list ${key}`);
      const [, list = '[]'] = /"enum": (\[.*?\])/.exec(theirs) ?? [];
      assert.deepEqual(new Set(choices ?? items?.enum), new Set(JSON.parse(list)), `${name} ${key}`);
    }
  }
});

test('every MCP tool sends the command that the Rust servers send', () => {
  const calls = JSON.parse(readFileSync(resolve(root, 'crates/mcp-server/tests/tool-commands.json'), 'utf8'))
    // Captures with a source or a structured target are inspection calls, which only the Rust servers offer.
    .filter(({ tool, command }) => command?.type !== 'inspection' && tools.some(({ name }) => name === tool));
  assert.deepEqual(new Set(calls.map(({ tool }) => tool)), new Set(tools.map(({ name }) => name)));
  // The Rust servers spell out what the plugin assumes anyway.
  const assumed = { window_id: 'main', strategy: 'css', mode: 'ai', timeout: 5000, limit: 100, lines: 50 };
  const essential = (command) => Object.fromEntries(Object.entries(command).filter(([field, value]) => assumed[field] !== value));
  for (const { tool, args, command } of calls) {
    // The Rust servers take `overwrite` only for older callers: it has no effect.
    for (const fields of [args, command]) delete fields.overwrite;
    assert.deepEqual(essential(toCommand(tool, args)), essential(command), `${tool} ${JSON.stringify(args)}`);
  }
});

test('screenshots leave a tool result as image blocks, not as base64 text', () => {
  const picture = () => ({ base64: 'QUJD', mimeType: 'image/png' });
  const block = { type: 'image', data: 'QUJD', mimeType: 'image/png' };
  const plain = { ...picture(), width: 3 };
  assert.deepEqual(liftImages(plain), [block]);
  assert.deepEqual(plain, { width: 3 });
  const nested = { verdict: 'passed', screenshot: { ...picture(), width: 3 } };
  assert.deepEqual(liftImages(nested), [block]);
  assert.deepEqual(nested, { verdict: 'passed', screenshot: { width: 3 } });
  for (const other of [null, 'text', 3, { base64: 'QUJD' }]) assert.deepEqual(liftImages(other), []);
});
