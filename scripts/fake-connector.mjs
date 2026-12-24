// A stand-in for the plugin's WebSocket server, for testing clients without a Tauri app.
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { createServer } from 'node:http';

const snakeCase = (name) => name.replace(/[A-Z]/g, (letter, index) => `${index ? '_' : ''}${letter.toLowerCase()}`);

/** The fields, aliases included, of every command in the plugin's protocol. */
const protocol = (() => {
  const source = readFileSync(new URL('../plugin/src/protocol.rs', import.meta.url), 'utf8');
  const body = source.split('pub enum Command {\n')[1].split('\n}\n')[0];
  const commands = new Map();
  for (const [, name, fields = ''] of body.matchAll(/^ {4}([A-Z]\w+)(?: \{\n([\s\S]*?)^ {4}\})?,$/gm)) {
    commands.set(snakeCase(name), new Set([
      ...[...fields.matchAll(/^ {8}(\w+): /gm)].map((match) => match[1]),
      ...[...fields.matchAll(/alias = "(\w+)"/g)].map((match) => match[1]),
    ]));
  }
  return commands;
})();

/** Fails for a command or a field the plugin does not know: serde would drop such a field silently. */
export function assertKnownCommand({ id, type, ...fields }) {
  assert.ok(protocol.has(type), `the plugin has no command ${type}`);
  for (const field of Object.keys(fields)) assert.ok(protocol.get(type).has(field), `${type} has no field ${field}`);
}

function encodeFrame(opcode, payload) {
  const extended = payload.length < 126 ? 0 : payload.length < 65_536 ? 2 : 8;
  const header = Buffer.alloc(2 + extended);
  header[0] = 0x80 | opcode;
  header[1] = extended === 0 ? payload.length : extended === 2 ? 126 : 127;
  if (extended === 2) header.writeUInt16BE(payload.length, 2);
  if (extended === 8) header.writeBigUInt64BE(BigInt(payload.length), 2);
  return Buffer.concat([header, payload]);
}

/** The first frame in `buffer` (always masked, from a client), or null while it is incomplete. */
function decodeFrame(buffer) {
  if (buffer.length < 2) return null;
  const short = buffer[1] & 0x7f;
  const start = short < 126 ? 2 : short === 126 ? 4 : 10;
  if (buffer.length < start + 4) return null;
  const length = short < 126 ? short : short === 126 ? buffer.readUInt16BE(2) : Number(buffer.readBigUInt64BE(2));
  const end = start + 4 + length;
  if (buffer.length < end) return null;
  const mask = buffer.subarray(start, start + 4);
  const payload = Buffer.from(buffer.subarray(start + 4, end), (byte) => byte);
  payload.forEach((byte, index) => { payload[index] = byte ^ mask[index % 4]; });
  return { opcode: buffer[0] & 0x0f, payload, rest: buffer.subarray(end) };
}

/**
 * Start one. `respond(command, socket)` returns the reply without its id, or a promise of it, or undefined for silence.
 * `commands` collects everything received except the `backend_state` a port scan asks for.
 */
export async function startFakeConnector(respond = () => ({ result: {} }), { port = 0, appId = 'dev.fake', name = 'Fake' } = {}) {
  const commands = [];
  const sockets = new Set();
  const server = createServer((_request, response) => response.writeHead(426).end());
  server.on('upgrade', (request, socket) => {
    sockets.add(socket);
    socket.on('close', () => sockets.delete(socket));
    socket.on('error', () => {});
    const accept = createHash('sha1').update(`${request.headers['sec-websocket-key']}258EAFA5-E914-47DA-95CA-C5AB0DC85B11`).digest('base64');
    socket.write(`HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ${accept}\r\n\r\n`);
    let received = Buffer.alloc(0);
    socket.on('data', (chunk) => {
      received = Buffer.concat([received, chunk]);
      for (let frame = decodeFrame(received); frame; frame = decodeFrame(received)) {
        received = frame.rest;
        if (frame.opcode === 8) socket.end(encodeFrame(8, frame.payload));
        if (frame.opcode !== 1) continue;
        const command = JSON.parse(frame.payload);
        const identity = command.type === 'backend_state' && { result: { app: { name, identifier: appId, version: '1.0.0' } } };
        if (!identity) commands.push(command);
        // Not awaited: the app reads the next command while it works on this one.
        Promise.resolve(identity || respond(command, socket)).then((reply) => {
          if (reply) socket.write(encodeFrame(1, Buffer.from(JSON.stringify({ id: command.id, ...reply }))));
        });
      }
    });
  });
  await new Promise((resolve, reject) => {
    server.once('error', reject);
    server.listen(port, '127.0.0.1', resolve);
  });
  return {
    port: server.address().port,
    commands,
    stop: () => new Promise((resolve) => {
      server.close(resolve);
      for (const socket of sockets) socket.destroy();
    }),
  };
}
