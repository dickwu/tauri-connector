// The page script the plugin injects, assembled the way `bridge_init_script` does it, and a
// stand-in for the webview it runs in.
const {readFileSync} = require('node:fs');
const {join} = require('node:path');
const source = file => readFileSync(join(__dirname, '../..', file), 'utf8');

function pageScript({maxReplyBytes = 64 << 20} = {}) {
  const parts = {
    $BRIDGE_KEY$: '"key"',
    $BRIDGE_PORT$: '9300',
    $WINDOW_ID$: '"main"',
    $EFFECTS$: source('src/effects.js'),
    $CONSOLE_FORMAT$: source('js/console-format.js'),
    $CAPTURE$: source('src/capture/page.js'),
    $SEMANTIC$: source('src/semantic/core.js'),
    $MAX_REPLY_BYTES$: String(maxReplyBytes),
  };
  return source('src/bridge/page.js').replace(/\$[A-Z_]+\$/g, name => {
    if (!(name in parts)) throw new Error(`page.js has a placeholder this helper does not fill: ${name}`);
    return parts[name];
  });
}

// Runs in the page before any other script. `host.calls` holds what reached the plugin over
// IPC, `host.answer` decides how it replies, and `host.sockets` are the bridge connections.
function stubHost() {
  // The host's JSON parser refuses half a character. JSON.stringify writes one as an escape.
  const refused = json => /(?<!\\)(?:\\\\)*\\ud[89a-f]/.test(json);
  class BridgeSocket {
    readyState = 0;
    sent = [];
    waiting = new Map();
    constructor(url) { this.url = url; host.sockets.push(this); }
    send(text) {
      if (refused(text)) throw new Error('the host cannot read this message');
      const message = JSON.parse(text);
      this.sent.push(message);
      this.waiting.get(message.id)?.(message);
    }
    open() { this.readyState = 1; this.onopen({}); }
    close() { this.readyState = 3; this.onclose({}); }
    // Runs a command of the host. Resolves with the reply of the page.
    run(script) {
      const id = 'command-' + this.waiting.size;
      return new Promise(resolve => {
        this.waiting.set(id, resolve);
        this.onmessage({data: JSON.stringify({id, script})});
      });
    }
  }
  const host = window.host = {
    calls: [],
    sockets: [],
    answer: () => Promise.resolve(),
    pushed: command => host.calls.filter(call => call.command === 'plugin:connector|' + command).map(call => call.payload),
  };
  // With the isolation pattern, Tauri takes arguments with only these names for a message of its
  // own and drops the call.
  const ownNames = ['nonce', 'payload', 'contentType'];
  window.__TAURI_INTERNALS__ = {
    invoke(command, args) {
      const names = Object.keys(args || {});
      if (names.length && names.every(name => ownNames.includes(name))) return new Promise(() => {});
      const json = JSON.stringify(args || {});
      if (refused(json)) return Promise.reject('lone leading surrogate in hex escape');
      const {payload} = JSON.parse(json);
      host.calls.push({command, payload});
      return host.answer(command, payload);
    },
  };
  window.WebSocket = BridgeSocket;
}

module.exports = {pageScript, stubHost};
