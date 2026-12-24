// Runs the TypeScript MCP server over stdio. Needs its packages: `bun install` in server/.
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createInterface } from 'node:readline';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';
import { assertKnownCommand, startFakeConnector } from './fake-connector.mjs';

test('the stdio server lists its tools, forwards calls and returns images as images', { timeout: 30_000 }, async (t) => {
  const replies = {
    screenshot: { result: { base64: 'QUJD', mimeType: 'image/png', width: 3, height: 2 } },
    find_element: { result: { count: 1, elements: [{ tag: 'button', ref: 'e5' }], refs: { e5: { selector: '#save' } } } },
    interact: { error: 'Element not found', outcome: { execution: 'not_dispatched', error: { code: 'target_not_found' } } },
  };
  const app = await startFakeConnector((command) => replies[command.type]);
  t.after(() => app.stop());
  const server = spawn(process.execPath, [fileURLToPath(new URL('../server/src/index.ts', import.meta.url))], {
    env: { ...process.env, TAURI_CONNECTOR_PORT: String(app.port) },
    stdio: ['pipe', 'pipe', 'inherit'],
  });
  t.after(() => server.kill());
  const lines = createInterface({ input: server.stdout })[Symbol.asyncIterator]();
  let id = 0;
  const call = async (method, params) => {
    server.stdin.write(`${JSON.stringify({ jsonrpc: '2.0', id: ++id, method, params })}\n`);
    const { value, done } = await lines.next();
    assert.ok(!done, 'the server exited');
    const reply = JSON.parse(value);
    assert.equal(reply.id, id);
    assert.equal(reply.error, undefined, JSON.stringify(reply.error));
    return reply.result;
  };

  await call('initialize', { protocolVersion: '2025-06-18', capabilities: {}, clientInfo: { name: 'test', version: '0' } });
  server.stdin.write(`${JSON.stringify({ jsonrpc: '2.0', method: 'notifications/initialized' })}\n`);
  const { tools } = await call('tools/list', {});
  assert.ok(['driver_session', 'webview_interact', 'webview_screenshot'].every((name) => tools.some((tool) => tool.name === name)));

  const shot = await call('tools/call', { name: 'webview_screenshot', arguments: { maxWidth: 640 } });
  assert.deepEqual(shot.content, [
    { type: 'text', text: '{"width":3,"height":2}' },
    { type: 'image', data: 'QUJD', mimeType: 'image/png' },
  ]);

  const found = await call('tools/call', { name: 'webview_find_element', arguments: { selector: 'Save', strategy: 'text' } });
  assert.deepEqual(found.content, [{ type: 'text', text: '{"count":1,"elements":[{"tag":"button","ref":"e5"}]}' }]);

  const failed = await call('tools/call', { name: 'webview_interact', arguments: { action: 'click', selector: '#gone' } });
  assert.equal(failed.isError, true);
  assert.deepEqual(JSON.parse(failed.content[0].text), {
    error: 'Element not found',
    code: 'target_not_found',
    outcome: { execution: 'not_dispatched', error: { code: 'target_not_found' } },
  });
  const rejected = await call('tools/call', { name: 'webview_interact', arguments: { action: 'click', selektor: '#gone' } });
  assert.match(rejected.content[0].text, /no argument selektor/);

  assert.deepEqual(app.commands.map(({ type }) => type), ['screenshot', 'find_element', 'interact']);
  app.commands.forEach(assertKnownCommand);
});
