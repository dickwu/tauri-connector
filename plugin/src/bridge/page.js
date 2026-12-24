(function() {
  if (window.top !== window) return;
  if (window.__CONNECTOR_BRIDGE__) {
    window.__CONNECTOR_BRIDGE_REBIND__?.($BRIDGE_KEY$);
    return;
  }
  window.__CONNECTOR_BRIDGE__ = true;

  // Capture native WebSocket before frameworks (Next.js/Turbopack HMR) can patch it
  const NativeWebSocket = window.WebSocket;

  const BRIDGE_PORT = $BRIDGE_PORT$;
  const WINDOW_ID = $WINDOW_ID$;
  // UTF-16 units, so the encoded reply can be up to three times as long.
  const MAX_REPLY_LENGTH = $MAX_REPLY_BYTES$;
  // A CSP without 'unsafe-eval' blocks string compilation; the plugin then
  // delivers commands as native eval code that calls __CONNECTOR_RUN__.
  const EVAL_BLOCKED = (function() {
    try { return Function('return 1')() !== 1; } catch (_) { return true; }
  })();
  try {
    Object.defineProperty(window, '__CONNECTOR_EVAL_BLOCKED__', { value: EVAL_BLOCKED, configurable: true });
  } catch (_) {}
  let BRIDGE_KEY = $BRIDGE_KEY$;
  let ws = null;
  const consoleLogs = [];
  // Entries the host has not received yet, and those it refused too often.
  let pendingLogs = [], refusedLogs = [];
  const MAX_LOGS = 500;

  // Rejected scripts release their lease only with this page evidence.
  const effectMonitor = ($EFFECTS$)(window, NativeWebSocket, function(socket) { return socket === ws; });
  try {
    Object.defineProperty(window, '__CONNECTOR_EFFECTS__', { value: effectMonitor });
  } catch (_) {}

  function recordLog(level, message, timestamp) {
    const entry = copyOf({ level: level, message: message, timestamp: timestamp, windowId: WINDOW_ID });
    for (const list of [consoleLogs, pendingLogs]) {
      list.push(entry);
      if (list.length > MAX_LOGS) list.shift();
    }
  }

  // Intercept console methods for log capture
  const formatConsole = $CONSOLE_FORMAT$;
  const origConsole = {};
  ['log', 'warn', 'error', 'info', 'debug'].forEach(function(level) {
    origConsole[level] = console[level];
    console[level] = function() {
      let message;
      try { message = formatConsole(arguments); }
      catch (_) { message = '[unserializable]'; }
      recordLog(level, message, Date.now());
      origConsole[level].apply(console, arguments);
    };
  });

  // Expose logs for retrieval
  window.__CONNECTOR_LOGS__ = consoleLogs;

  // What a thrown value says: its message if that is text, otherwise the value
  // itself. An app can throw anything, even something that fails when it is read.
  function errorText(error) {
    try {
      const message = typeof error === 'string' ? error : error.message;
      if (message && typeof message === 'string') return message;
      // JSON shows nothing of these.
      if (error instanceof Error || !Object.keys(error).length) return String(error);
    } catch (_) {}
    return formatConsole([error]);
  }
  function stackOf(error) {
    try { return String(error.stack || ''); } catch (_) { return ''; }
  }

  // Adopt what the document-start script buffered, then stop its capture
  // (the wrappers above now record every message).
  let pageState = window.__CONNECTOR_PAGE_STATE__;
  if (pageState && pageState.logs) {
    const early = pageState.logs;
    pageState.logs = null;
    if (pageState.dropped) {
      recordLog('warn', '[connector] ' + pageState.dropped + ' early console messages were dropped', Date.now());
    }
    early.forEach(function(entry) { recordLog(entry.level, entry.message, entry.timestamp); });
  }
  if (!pageState) {
    // Documents created before the plugin registered its init script.
    pageState = { epoch: Date.now().toString(36), unloadingAt: 0, navRequestedAt: 0, navHintAt: 0, navigationEvents: false, lastCommandAt: 0, logs: null, dropped: 0 };
    try {
      Object.defineProperty(window, '__CONNECTOR_PAGE_STATE__', { value: pageState, configurable: true });
      const unloading = function() { pageState.unloadingAt = Date.now(); };
      window.addEventListener('beforeunload', unloading, true);
      window.addEventListener('pagehide', unloading, true);
      window.addEventListener('pageshow', function(e) { if (e && e.persisted) pageState.unloadingAt = pageState.navRequestedAt = pageState.navHintAt = 0; }, true);
    } catch (_) {}
  }
  // Whether somebody works with this page through the connector right now.
  function inUse() {
    return Date.now() - pageState.lastCommandAt < 5 * 60 * 1000;
  }

  // JSON the host can read. It refuses a message with half an emoji in it, which
  // is what a text cut in the wrong place ends with, in the app or in here.
  function toJson(value) {
    return JSON.stringify(value).replace(/\\(?:\\|ud[89a-f]..)/g, function(part) { return part === '\\\\' ? part : '\\ufffd'; });
  }
  // A copy that the host can read. It is also what to keep for long: a part cut
  // out of a text holds all of that text in memory, its copy does not.
  function copyOf(value) { return JSON.parse(toJson(value)); }

  // Sends something to the plugin over Tauri's IPC. Rejects if that fails.
  function callPlugin(command, payload) {
    try {
      const invoke = window.__CONNECTOR_ORIG_INVOKE__ ||
        (window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke) ||
        (window.__TAURI__ && window.__TAURI__.core && window.__TAURI__.core.invoke);
      // With the isolation pattern, Tauri drops a call whose arguments all have
      // names from its own messages: `nonce`, `payload` and `contentType`.
      return Promise.resolve(invoke('plugin:connector|' + command, { payload: copyOf(payload), from: 'connector' }));
    } catch (error) {
      return Promise.reject(error);
    }
  }

  // === Runtime Capture ===
  window.__CONNECTOR_RUNTIME__ = window.__CONNECTOR_RUNTIME__ || [];
  const runtimeEntries = window.__CONNECTOR_RUNTIME__;
  function captureRuntime(kind, level, message, data) {
    const entry = copyOf({
      kind: kind,
      level: level || 'info',
      message: String(message || ''),
      timestamp: Date.now(),
      windowId: WINDOW_ID,
      data: data || {}
    });
    runtimeEntries.push(entry);
    if (runtimeEntries.length > 1000) runtimeEntries.shift();
    callPlugin('push_runtime', entry).catch(function(){});
  }
  if (!window.__CONNECTOR_RUNTIME_LISTENERS__) {
    window.__CONNECTOR_RUNTIME_LISTENERS__ = true;
    window.addEventListener('error', function(e) {
      const target = e.target;
      if (target && target !== window && (target.tagName || target.src || target.href)) {
        captureRuntime('resource_error', 'error', 'Resource failed to load', {
          tag: target.tagName || '',
          src: target.src || target.href || '',
          outerHTML: target.outerHTML ? target.outerHTML.substring(0, 500) : ''
        });
        return;
      }
      captureRuntime('window_error', 'error', e.message || 'window error', {
        filename: e.filename || '',
        lineno: e.lineno || 0,
        colno: e.colno || 0,
        stack: stackOf(e.error)
      });
    }, true);
    window.addEventListener('unhandledrejection', function(e) {
      const message = errorText(e.reason);
      let reason = message;
      // With the type of an error, which its message does not name.
      try { if (e.reason instanceof Error) reason = String(e.reason); } catch (_) {}
      captureRuntime('unhandledrejection', 'error', message, { stack: stackOf(e.reason), reason: reason });
    });
    window.addEventListener('popstate', function() {
      captureRuntime('navigation', 'info', 'popstate', { url: String(location.href || '') });
    });
    window.addEventListener('hashchange', function() {
      captureRuntime('navigation', 'info', 'hashchange', { url: String(location.href || '') });
    });
  }
  // The wrappers below stand in for the originals: `this`, arguments and results
  // pass through, and what an app stored on a replaced function stays reachable.
  function wrapMethod(owner, name, wrap) {
    const original = owner && owner[name];
    if (typeof original === 'function') owner[name] = Object.setPrototypeOf(wrap(original), original);
  }
  wrapMethod(window, 'fetch', function(original) {
    return function(input) {
      const startedAt = Date.now();
      const response = original.apply(this, arguments);
      let url = '';
      try { url = String((input && input.url) || input); } catch (_) {}
      // Reporting that a report could not be sent would never end.
      if (!response || typeof response.then !== 'function' || /\/plugin(%3A|:)connector(%7C|\|)/i.test(url)) return response;
      const details = function(more) { return Object.assign({ url: url, durationMs: Date.now() - startedAt }, more); };
      // The app gets this promise instead of the one before it, so a failure it
      // does not handle still counts as unhandled.
      return response.then(function(res) {
        if (res && res.status >= 400) {
          captureRuntime('network', 'warn', 'fetch returned HTTP ' + res.status, details({ status: res.status, ok: res.ok }));
        }
        return res;
      }, function(error) {
        let aborted = false;
        try { aborted = error.name === 'AbortError'; } catch (_) {}
        captureRuntime('network', aborted ? 'info' : 'error', aborted ? 'fetch aborted' : errorText(error), details());
        throw error;
      });
    };
  });
  const xhrMethods = window.XMLHttpRequest && window.XMLHttpRequest.prototype;
  const xhrRequests = new WeakMap();
  function reportXhr(event) {
    const request = xhrRequests.get(this);
    const details = { method: request.method, url: request.url, durationMs: Date.now() - request.startedAt };
    if (event.type === 'error') captureRuntime('network', 'error', 'xhr network error', details);
    else if (event.type === 'timeout') captureRuntime('network', 'error', 'xhr timed out', details);
    else if (event.type === 'abort') captureRuntime('network', 'info', 'xhr aborted', details);
    else if (this.status >= 400) {
      captureRuntime('network', 'warn', 'xhr completed with status ' + this.status, Object.assign(details, { status: this.status }));
    }
  }
  wrapMethod(xhrMethods, 'open', function(original) {
    return function(method, url) {
      const result = original.apply(this, arguments);
      xhrRequests.set(this, { method: String(method), url: String(url), startedAt: 0 });
      return result;
    };
  });
  wrapMethod(xhrMethods, 'send', function(original) {
    return function() {
      const request = xhrRequests.get(this);
      // An app may have put a mock without events in the browser's place.
      if (request && this.addEventListener) {
        request.startedAt = Date.now();
        // Adding a listener that is already there has no effect.
        for (const type of ['load', 'error', 'timeout', 'abort']) this.addEventListener(type, reportXhr);
      }
      return original.apply(this, arguments);
    };
  });
  ['pushState', 'replaceState'].forEach(function(name) {
    // An app may have put its own version on the object.
    const owner = Object.prototype.hasOwnProperty.call(history, name) ? history : window.History && History.prototype;
    wrapMethod(owner, name, function(original) {
      return function() {
        const result = original.apply(this, arguments);
        captureRuntime('navigation', 'info', name, { url: String(location.href || '') });
        return result;
      };
    });
  });
  // One shared transparent hook feeds protected v2 sessions and the legacy projection.
  ($CAPTURE$)(window);

  const MIN_RETRY_MS = 100, MAX_RETRY_MS = 5000;
  let retryMs = MIN_RETRY_MS;
  function connect() {
    let socket;
    try {
      socket = new NativeWebSocket('ws://127.0.0.1:' + BRIDGE_PORT);
    } catch (e) {
      scheduleReconnect();
      return;
    }
    ws = socket;
    let openedAt = 0;

    socket.onopen = function() {
      openedAt = Date.now();
      origConsole.log('[connector] Bridge connected on port ' + BRIDGE_PORT);
      sendHello();
    };

    socket.onmessage = function(event) {
      let cmd;
      try {
        cmd = JSON.parse(typeof event.data === 'string' ? event.data : '');
      } catch (e) {
        return;
      }

      executeCommand(cmd);
    };

    // Also follows an error, so there is no need for `onerror`.
    socket.onclose = function() {
      if (openedAt) origConsole.log('[connector] Bridge disconnected, reconnecting...');
      // Only a connection that worked for a while starts over with short waits:
      // one that is closed right after it opened would be retried without end.
      if (openedAt && Date.now() - openedAt > MAX_RETRY_MS) retryMs = MIN_RETRY_MS;
      scheduleReconnect();
    };
  }

  function sendHello() {
    try {
      ws.send(JSON.stringify({type:'hello',bridgeKey:BRIDGE_KEY,id:'__bridge_hello__',windowId:WINDOW_ID,evalBlocked:EVAL_BLOCKED,navigationEvents:pageState.navigationEvents===true}));
    } catch (_) {}
  }
  window.__CONNECTOR_BRIDGE_REBIND__ = function(key) {
    BRIDGE_KEY = key;
    if (ws && ws.readyState === 1) sendHello();
  };

  function scheduleReconnect() {
    setTimeout(connect, retryMs);
    retryMs = Math.min(MAX_RETRY_MS, retryMs * 2);
  }

  async function executeCommand(cmd) {
    const id = cmd.id;
    const script = cmd.script;
    pageState.lastCommandAt = Date.now();
    // The host asks whether this page still answers. Compiling that would cause a
    // report each time in an app whose CSP forbids it.
    if (script === '/*__CONNECTOR_LIVENESS__*/1') { sendResult(id, 1, null); return; }

    const effectMark = effectMonitor.mark();
    try {
      const AsyncFunction = Object.getPrototypeOf(async function(){}).constructor;
      const fn = new AsyncFunction('return (' + script + ')');
      const result = await fn();
      sendResult(id, result, null);
    } catch (e) {
      const effect = effectMonitor.unchangedSince(effectMark) ? 'none' : 'possible';
      sendResult(id, null, errorText(e), effect);
    }
  }

  // Runner for natively delivered commands; `fn` is already compiled code.
  function runNative(id, fn, effectOverride) {
    pageState.lastCommandAt = Date.now();
    const effectMark = effectMonitor.mark();
    Promise.resolve().then(fn).then(function(result) {
      sendResult(id, result, null);
    }).catch(function(e) {
      const effect = effectOverride || (effectMonitor.unchangedSince(effectMark) ? 'none' : 'possible');
      sendResult(id, null, errorText(e), effect);
    });
  }
  try {
    Object.defineProperty(window, '__CONNECTOR_RUN__', { value: runNative, configurable: true });
  } catch (_) {}

  function sendResult(id, result, error, effect) {
    // Not `WebSocket.OPEN`: the app may have replaced the global.
    if (!ws || ws.readyState !== 1) {
      origConsole.error('[connector] Cannot send result: bridge not connected');
      return;
    }

    // Left out unless the page is about to go. The next command could be lost with
    // it, so the host then asks first. The marks are in real time, while an app can
    // replace `Date.now`.
    const navigating = (window.__CONNECTOR_BOOTSTRAP__ || Date).now() - Math.max(pageState.navRequestedAt, pageState.navHintAt) < 1000 || undefined;
    const failure = function(message) { return toJson({ id: id, error: message, effect: effect || 'possible', navigating: navigating }); };
    let reply;
    if (error !== null && error !== undefined) {
      reply = failure(error);
    } else {
      try {
        reply = toJson({ id: id, result: result, navigating: navigating });
      } catch (_) {
        reply = toJson({ id: id, result: String(result), navigating: navigating });
      }
    }
    // A frame over the limit would cost the connection every reply under way.
    if (reply.length > MAX_REPLY_LENGTH) {
      reply = failure("response_too_large: the page's reply is over the limit of " + (MAX_REPLY_LENGTH >> 20) + ' MiB. The script ran, but its result was dropped; return less data');
    }

    ws.send(reply);
  }

  // === Unified Snapshot Engine ===
  // Installs window.__CONNECTOR_SEMANTIC__.
  $SEMANTIC$;

  const GENERIC_WRAPPERS = new Set([
    'App', 'Layout', 'ConfigProvider', 'ThemeProvider',
    'Fragment', 'Suspense', 'ErrorBoundary', 'StrictMode'
  ]);

  // React keeps an element's fiber in a property whose name ends in random text,
  // which differs between copies of React on one page.
  let fiberKey = '';
  function fiberOf(el) {
    if (!el[fiberKey]) fiberKey = Object.keys(el).find(function(key) { return key.startsWith('__reactFiber$'); }) || '';
    return el[fiberKey];
  }

  // The name of the component behind a fiber, or '' if it stands for something
  // else, such as an element, a fragment or a context.
  function componentName(fiber) {
    let name = '';
    // forwardRef and memo wrap a component in objects, possibly in each other.
    for (let type = fiber.type; type && !name; type = type.render || type.type) {
      if (typeof type === 'function' || type.render || type.type) name = type.displayName || type.name;
    }
    if (!name && typeof fiber.type === 'function') name = fiber.elementType && fiber.elementType.displayName;
    return !name || GENERIC_WRAPPERS.has(name) ? '' : name;
  }

  function nearestComponent(el) {
    for (let fiber = fiberOf(el); fiber; fiber = fiber.return) {
      const name = typeof fiber.type === 'function' && componentName(fiber);
      if (name) return name;
    }
    return '';
  }

  // Interactive roles that get ref= attributes in ai mode
  const INTERACTIVE_ROLES = new Set([
    'button', 'link', 'textbox', 'checkbox', 'radio', 'combobox',
    'listbox', 'option', 'menuitem', 'tab', 'switch', 'slider',
    'spinbutton', 'searchbox', 'menuitemcheckbox', 'menuitemradio'
  ]);
  // What works without a script of the app gets one too, whatever its role says:
  // password, date, color and file fields have no role.
  function isOperable(el, tag) {
    if (tag === 'input') return el.type !== 'hidden';
    return tag === 'a' ? el.hasAttribute('href') : /^(?:button|select|summary|textarea)$/.test(tag);
  }
  // The outermost element of an editable region, which is the one that takes the focus.
  function isEditor(el) {
    return el.hasAttribute('contenteditable') && el.isContentEditable && !(el.parentElement && el.parentElement.isContentEditable);
  }

  function quoteCss(value) {
    return '"' + value.replace(/["\\]/g, '\\$&').replace(/[\n\r\f]/g, function(c) { return '\\' + c.charCodeAt(0).toString(16) + ' '; }) + '"';
  }

  // A form control named "id" or "className" hides that property of its form, so
  // both are read as attributes everywhere.
  function classesOf(el, max) {
    return (el.getAttribute('class') || '').split(/\s+/).filter(Boolean).slice(0, max);
  }

  // Returns a function that builds a selector matching one element only: its id
  // or test id if no other element has the same, else the way down from the
  // closest ancestor with such a selector.
  function selectorBuilder() {
    const uniqueBy = {};
    function isUnique(el, attribute, value) {
      if (!uniqueBy[attribute]) {
        const owners = uniqueBy[attribute] = new Map();
        document.querySelectorAll('[' + attribute + ']').forEach(function(owner) {
          const shared = owner.getAttribute(attribute);
          owners.set(shared, owners.has(shared) ? null : owner);
        });
      }
      return uniqueBy[attribute].get(value) === el;
    }
    const known = new Map([[document.documentElement, 'html'], [document.body, 'body']]);
    const families = new Map();
    function step(el, parent) {
      let family = families.get(parent);
      if (!family) {
        families.set(parent, family = { positions: new Map(), tags: new Map() });
        for (let child = parent.firstElementChild; child; child = child.nextElementSibling) {
          family.positions.set(child, family.positions.size + 1);
          family.tags.set(child.localName, (family.tags.get(child.localName) || 0) + 1);
        }
      }
      const tag = CSS.escape(el.localName);
      return family.tags.get(el.localName) > 1 ? tag + ':nth-child(' + family.positions.get(el) + ')' : tag;
    }
    function direct(el) {
      if (known.has(el)) return known.get(el);
      const id = el.getAttribute('id'), testId = el.getAttribute('data-testid');
      if (id && isUnique(el, 'id', id)) return '#' + CSS.escape(id);
      if (testId && isUnique(el, 'data-testid', testId)) return CSS.escape(el.localName) + '[data-testid=' + quoteCss(testId) + ']';
      return '';
    }
    return function selectorOf(el) {
      const steps = [];
      let current = el, selector = direct(el);
      while (!selector) {
        const parent = current.parentNode;
        steps.push([current, step(current, parent)]);
        // No selector reaches into a shadow tree. This one is not valid CSS, so
        // it fails instead of matching some other element.
        if (parent.nodeType === 11) { selector = selectorOf(parent.host) + ' >>>'; break; }
        current = parent;
        selector = direct(current);
      }
      while (steps.length) {
        const [next, text] = steps.pop();
        selector += (selector.endsWith('>>>') ? ' ' : ' > ') + text;
        known.set(next, selector);
      }
      return selector;
    };
  }

  // ~3.5 chars per token for indented tree format (conservative estimate)
  const CHARS_PER_TOKEN = 3.5;
  function estimateTokens(chars) { return Math.ceil(chars / CHARS_PER_TOKEN); }
  // A node is opened up inline only while this much budget is left for its rows.
  const MIN_OPEN_CHARS = 48 * CHARS_PER_TOKEN;
  // From this many on, similar siblings fold when there is a budget.
  const MIN_RUN = 5;
  // About the length of a line that says where rows went. Shorter rows stay.
  const MARKER_CHARS = 60;

  window.__CONNECTOR_SNAPSHOT__ = function(options) {
    const semantic = window.__CONNECTOR_SEMANTIC__;
    if (!semantic) throw new Error('Trusted semantic runtime is missing');
    const opts = options || {};
    const mode = opts.mode || 'ai';
    // 0 means no limit but the time budget.
    const limit = function(value) { return value > 0 ? value : Infinity; };
    const maxDepth = limit(opts.maxDepth);
    const maxElements = limit(opts.maxElements);
    const budgetChars = limit(opts.maxTokens) * CHARS_PER_TOKEN;
    const timeBudgetMs = Math.min(10000, opts.timeBudgetMs > 0 ? opts.timeBudgetMs : 1000);
    const deadline = performance.now() + timeBudgetMs;
    const reactEnrich = opts.reactEnrich !== false;
    const followPortals = opts.followPortals !== false;
    const writesToPage = opts.stampRefs !== false;

    const rootEl = opts.selector ? document.querySelector(opts.selector) : document.body;
    if (!rootEl) {
      const missing = new Error(opts.selector ? 'No element matches ' + opts.selector : 'The document has no body');
      missing.code = 'target_not_found';
      throw missing;
    }

    // A row: `label`, `name` and `attrs` make up its line, `el` is null for text.
    const root = { depth: -1, children: [] };
    const nodes = new Map();
    // Elements without a row; what is below them moves up to the closest ancestor
    // that has one.
    const skipped = new Set();
    const refs = {};
    let portalCount = 0;
    let virtualScrollCount = 0;
    let stoppedBy = null;
    const tooDeep = [];
    const portalLinks = [];
    const startedComponents = new Set();
    // Overlay detection runs only on full-document ai/accessibility snapshots;
    // a scoped snapshot means the caller already chose its focus.
    const detectOverlays = mode !== 'structure' && !opts.selector;
    const overlayCandidates = [];
    const scan = semantic.openScan({ scope: opts.selector ? rootEl : null, until: deadline, refStart: opts.refStart });
    const selectorOf = selectorBuilder();

    // === Pass 1: Main DOM walk ===
    function accepts(el) {
      const tag = el.localName;
      if (tag === 'script' || tag === 'style' || tag === 'noscript' || tag === 'template') return false;
      if (el.hasAttribute('data-connector-picker-ui') && semantic.isConnectorOwned(el)) return false;
      if (mode !== 'structure') return scan.exposed(el);
      const style = getComputedStyle(el);
      return style.display !== 'none' && style.visibility !== 'hidden';
    }

    // The component whose output starts at this element, or ''. The components
    // between an element and the next one above rendered it; each is named only
    // once. The innermost one contains the element in its source. memo and
    // forwardRef mostly wrap library components, so they count only without any
    // other, and then the outermost is the one the app used.
    function componentOf(el) {
      const own = fiberOf(el);
      let component = '', wrapper = '';
      for (let fiber = own; fiber; fiber = fiber.return) {
        if (typeof fiber.type === 'string') {
          if (fiber === own || skipped.has(fiber.stateNode)) continue;
          break;
        }
        // React keeps two copies of a fiber and swaps them.
        if (startedComponents.has(fiber) || startedComponents.has(fiber.alternate)) break;
        startedComponents.add(fiber);
        const name = componentName(fiber);
        if (typeof fiber.type === 'function') component = component || name;
        else wrapper = name || wrapper;
      }
      return component || wrapper;
    }

    function directTextOf(el) {
      const tag = el.localName;
      if (tag === 'textarea' || tag === 'select' || tag === 'option') return '';
      const parts = [];
      for (let child = el.firstChild; child; child = child.nextSibling) {
        if (child.nodeType === 3) parts.push(child.data);
      }
      return parts.join(' ').replace(/[\s\u00a0\u2000-\u200b\u202f\u205f\u3000]+/g, ' ').trim();
    }

    function noteOverlay(el, role, style, node) {
      const viaRole = role === 'dialog' || role === 'alertdialog' || (el.localName === 'dialog' && el.hasAttribute('open'));
      let isOverlay = viaRole || el.hasAttribute('data-connector-overlay');
      if (!isOverlay && el.hasAttribute('popover')) {
        try { isOverlay = el.matches(':popover-open'); } catch (_) {}
      }
      if (!isOverlay && style.position === 'fixed' && style.zIndex !== 'auto') {
        // Size gate skips tooltips and small floating buttons but keeps
        // dock bars and every real window/panel.
        const rect = el.getBoundingClientRect();
        isOverlay = rect.width >= 96 && rect.height >= 40;
      }
      if (isOverlay) overlayCandidates.push({ el: el, node: node, viaRole: viaRole });
    }

    // Adds the row of an element, or returns null when the time ran out on it.
    function addRow(el, role, parent) {
      const tag = el.tagName.toLowerCase();
      const attrs = [];
      const node = { label: role || tag, name: '', attrs: attrs, children: [], parent: parent, depth: parent.depth + 1, el: el, ref: null, redacted: false };
      if (mode === 'structure') {
        // Structure mode: tag, id, classes, data-testid
        const id = el.getAttribute('id'), classes = classesOf(el, 5), testId = el.getAttribute('data-testid');
        node.label = tag;
        if (id) attrs.push('id=' + id);
        if (classes.length) attrs.push('class=' + classes.join('.'));
        if (testId) attrs.push('data-testid=' + testId);
      } else {
        const read = scan.read(el);
        if (!read) return null;
        const style = getComputedStyle(el);
        const editor = isEditor(el);
        node.name = read.name;
        node.redacted = read.redacted;
        if (mode === 'ai') {
          // Assign ref to interactive elements
          if (INTERACTIVE_ROLES.has(role) || isOperable(el, tag) || editor || el.hasAttribute('onclick') || el.hasAttribute('tabindex') || style.cursor === 'pointer') {
            const { ref, identity } = scan.remember(el, role, read.text);
            node.ref = ref;
            attrs.push('ref=' + ref);
            refs[ref] = { tag: tag, name: read.name.substring(0, 100), selector: selectorOf(el), identity: identity };
            if (role) refs[ref].role = role;
          }
          const component = reactEnrich && componentOf(el);
          if (component) attrs.push('component=' + component);
        }
        // Where the role does not say what kind of field this is, the row does.
        if (!role && tag === 'input') attrs.push('type=' + el.type);
        if (editor && !INTERACTIVE_ROLES.has(role)) attrs.push('contenteditable');

        // Shared states preserve false and mixed; description never becomes name.
        for (const [key, value] of Object.entries(semantic.getAriaStates(el))) {
          attrs.push(value === true ? key : key + '=' + String(value));
        }
        const level = el.getAttribute('aria-level') || (/^h([1-6])$/.test(tag) ? tag.charAt(1) : null);
        if (level) attrs.push('level=' + level);
        if (read.description) attrs.push('description=' + JSON.stringify(read.description.slice(0, 512)));

        // Virtual scroll detection
        if (el.classList.contains('rc-virtual-list-holder')) {
          virtualScrollCount++;
          const inner = el.querySelector('.rc-virtual-list-holder-inner');
          attrs.push('virtual-scroll', 'visible=' + (inner ? inner.children.length : 0));
        }

        // Accessibility mode shows text that sits directly in an element whose
        // accessible name does not already carry it (a generic div holding a
        // total, a paragraph between links). AI mode (-i) stays ref-focused.
        const text = mode === 'accessibility' && !read.redacted ? directTextOf(el) : '';
        if (text && !read.name.includes(text) && !scan.holdsTypedSecret(el)) {
          node.children.push({ label: 'text', name: text.substring(0, 200), attrs: [], children: [], parent: node, depth: node.depth + 1, el: null, ref: null });
        }
        if (detectOverlays) noteOverlay(el, role, style, node);
      }
      if (followPortals) {
        for (const relation of ['aria-controls', 'aria-owns']) {
          for (const id of (el.getAttribute(relation) || '').split(/\s+/)) if (id) portalLinks.push({ node: node, id: id, owns: relation === 'aria-owns' });
        }
      }
      nodes.set(el, node);
      parent.children.push(node);
      return node;
    }

    // Visits `top` and what is below it in document order. The stack holds what
    // is left of each sibling list and the node its rows go to. Recursion would
    // overflow the call stack on a deep page.
    function walk(top, parent) {
      const stack = [{ next: top, only: true, parent: parent }];
      while (stack.length) {
        const list = stack[stack.length - 1];
        const el = list.next;
        if (!el) { stack.pop(); continue; }
        list.next = list.only ? null : el.nextElementSibling;
        if (performance.now() > deadline) { stoppedBy = 'time'; return; }
        // The caller asked for the root, so it has a row whatever it is.
        const isRoot = el === rootEl;
        if (nodes.has(el) || (!isRoot && !accepts(el))) continue;
        const role = semantic.getRole(el);
        let owner = list.parent;
        if (!isRoot && (role === 'presentation' || role === 'none')) {
          skipped.add(el);
        } else {
          if (owner.depth >= maxDepth) { tooDeep.push(el); continue; }
          if (nodes.size >= maxElements) { stoppedBy = 'maxElements'; return; }
          owner = addRow(el, role, owner);
          if (!owner) { stoppedBy = 'time'; return; }
        }
        stack.push({ next: el.firstElementChild, only: false, parent: owner });
        // Shadow DOM opt-in
        if (opts.shadowDom === true && el.shadowRoot) {
          scan.enterShadow(el.shadowRoot);
          stack.push({ next: el.shadowRoot.firstElementChild, only: false, parent: owner });
        }
      }
    }
    walk(rootEl, root);

    // === Pass 2: Portal stitching ===
    // Moves what an element controls or owns below it, wherever it is mounted.
    const stitched = new Set();
    // Walking a target outside the scope can add links to the end of the list.
    for (const link of portalLinks) {
      const target = document.getElementById(link.id);
      if (!target || stitched.has(target) || target.contains(link.node.el)) continue;
      let rows = [];
      if (nodes.has(target)) {
        rows = [nodes.get(target)];
      } else if (skipped.has(target)) {
        let owner = target.parentElement;
        while (skipped.has(owner)) owner = owner.parentElement;
        if (nodes.has(owner)) rows = nodes.get(owner).children.filter(function(row) { return row.el && target.contains(row.el); });
      } else {
        const before = link.node.children.length;
        walk(target, link.node);
        rows = link.node.children.slice(before);
      }
      // Two elements can own each other; a row must not end up below itself.
      for (let above = link.node; above; above = above.parent) {
        if (rows.includes(above)) rows.splice(rows.indexOf(above), 1);
      }
      if (!rows.length) continue;
      stitched.add(target);
      portalCount++;
      for (const row of rows) {
        row.attrs.push('portal');
        // `aria-owns` also says in which order its elements come.
        if (row.parent === link.node && !link.owns) continue;
        row.parent.children.splice(row.parent.children.indexOf(row), 1);
        row.parent = link.node;
        link.node.children.push(row);
      }
    }

    // === Overlay post-pass: pick roots, rank, annotate ===
    function coversViewport(el) {
      const rect = el.getBoundingClientRect();
      return rect.width >= window.innerWidth * 0.9 && rect.height >= window.innerHeight * 0.9;
    }

    function isModal(el, top) {
      if (el.getAttribute('aria-modal') === 'true' || top.getAttribute('aria-modal') === 'true' || coversViewport(top)) return true;
      // A backdrop renders immediately BEFORE the layer it masks (antd:
      // .ant-modal-mask then .ant-modal-wrap) and is element-childless.
      const before = top.previousElementSibling;
      return Boolean(before && !before.firstElementChild && getComputedStyle(before).position === 'fixed' && coversViewport(before));
    }

    function zIndexOf(el) {
      return parseInt(getComputedStyle(el).zIndex, 10) || 0;
    }

    function overlayTitle(overlay, top) {
      const el = overlay.el;
      const nameOfFirst = function(selector) {
        const row = nodes.get(el.querySelector(selector));
        return row ? row.name : '';
      };
      let title = overlay.node.name || top.node.name || nameOfFirst('[role="dialog"], [role="alertdialog"]') ||
        nameOfFirst('h1, h2, h3, h4, h5, h6, [role="heading"]') || nearestComponent(el);
      if (!title) {
        const texts = document.createTreeWalker(el, NodeFilter.SHOW_TEXT);
        while (title.length < 40 && texts.nextNode()) {
          const row = nodes.get(texts.currentNode.parentElement);
          if (row && !row.redacted && !scan.holdsTypedSecret(row.el)) title = semantic.normalize(title + ' ' + texts.currentNode.data);
        }
        title = title.substring(0, 40);
      }
      return title.substring(0, 60);
    }

    function overlaySelector(el, id) {
      const unique = function(selector) { return document.querySelectorAll(selector).length === 1 ? selector : ''; };
      const byAttribute = function(name) {
        const value = el.getAttribute(name);
        return value ? unique('[' + name + '=' + quoteCss(value) + ']') : '';
      };
      const ownId = el.getAttribute('id');
      const named = (ownId && unique('#' + CSS.escape(ownId))) || byAttribute('data-modal-key') ||
        byAttribute('data-testid') || byAttribute('data-connector-overlay');
      if (named) return named;
      if (!writesToPage || el.getAttribute('data-connector-overlay')) return selectorOf(el);
      // A stamp stays on its element while the ids are ranked anew for every
      // snapshot, so another overlay may carry this one from earlier.
      let stamp = id;
      for (let n = 2; document.querySelector('[data-connector-overlay=' + quoteCss(stamp) + ']'); n++) stamp = id + '-' + n;
      el.setAttribute('data-connector-overlay', stamp);
      return '[data-connector-overlay=' + quoteCss(stamp) + ']';
    }

    function rankOverlays() {
      const elements = new Set(overlayCandidates.map(function(candidate) { return candidate.el; }));
      let entries = [];
      for (const top of overlayCandidates) {
        let around = top.el.parentElement;
        while (around && !elements.has(around)) around = around.parentElement;
        if (around) continue;
        // Root = first role-bearing candidate in this chain (antd: the
        // .ant-modal panel, not the full-viewport wrap), else the top itself.
        const overlay = overlayCandidates.find(function(candidate) { return candidate.viaRole && top.el.contains(candidate.el); }) || top;
        const el = overlay.el;
        // Skip bare backdrops: a role-less fixed layer with no children and no
        // text (e.g. .ant-modal-mask) is a mask, not an overlay of its own.
        if (!overlay.viaRole && !el.firstElementChild && !el.textContent.trim()) continue;
        const rect = el.getBoundingClientRect();
        entries.push({
          node: overlay.node,
          title: overlayTitle(overlay, top),
          zIndex: zIndexOf(top.el) || zIndexOf(el),
          rect: { x: Math.round(rect.x), y: Math.round(rect.y), width: Math.round(rect.width), height: Math.round(rect.height) },
          focused: el.contains(document.activeElement),
          modal: isModal(el, top.el)
        });
      }
      entries.sort(function(a, b) { return b.focused - a.focused || b.zIndex - a.zIndex; });
      entries = entries.slice(0, 8);
      entries.forEach(function(entry, index) {
        entry.id = 'o' + (index + 1);
        entry.selector = overlaySelector(entry.node.el, entry.id);
        entry.node.attrs.push('overlay=' + entry.id);
        if (entry.zIndex) entry.node.attrs.push('z=' + entry.zIndex);
        if (entry.focused) entry.node.attrs.push('focused');
        if (entry.modal && !entry.node.attrs.includes('modal')) entry.node.attrs.push('modal');
        // A row with an overlay in it must not fold away with similar rows.
        for (let node = entry.node; node; node = node.parent) node.holdsOverlay = true;
      });
      return entries;
    }
    const overlays = rankOverlays();

    // === Render ===
    // Calls `visit(node, depth)` for the rows in `list` and all rows below them.
    // `rowsOf` says what is below a row.
    function eachRow(list, depth, rowsOf, visit) {
      const stack = [{ rows: list, next: 0 }];
      while (stack.length) {
        const level = stack[stack.length - 1];
        if (level.next === level.rows.length) { stack.pop(); continue; }
        const node = level.rows[level.next++];
        visit(node, depth + stack.length - 1);
        const below = rowsOf(node);
        if (below.length) stack.push({ rows: below, next: 0 });
      }
    }

    // Overlays that are inline already, with the line that points to each from
    // its place in the page.
    const shownAbove = new Map();
    const lines = [];
    const subtrees = [];
    const inlineRefs = {};
    let usedChars = 0;
    let split = false;
    let collapsedCount = 0;

    function textOf(node) {
      if (shownAbove.has(node)) return shownAbove.get(node);
      if (!node.text) {
        node.text = '- ' + node.label;
        if (node.name) node.text += ' "' + node.name.replace(/"/g, '\\"') + '"';
        if (node.attrs.length) node.text += ' [' + node.attrs.join(', ') + ']';
      }
      return node.text;
    }

    function put(text, depth) {
      const line = '  '.repeat(depth) + text;
      lines.push(line);
      usedChars += line.length + 1;
    }

    // Moves rows out of the inline text and returns where they are. A subtree
    // is complete: nothing in it is folded.
    function putAside(label, list) {
      const rows = [];
      eachRow(list, 0, function(node) { return shownAbove.has(node) ? [] : node.children; }, function(node, depth) {
        rows.push('  '.repeat(depth) + textOf(node));
      });
      const content = rows.join('\n');
      subtrees.push({ label: label, content: content });
      return '(' + estimateTokens(content.length) + ' tokens, see subtrees[' + (subtrees.length - 1) + '])';
    }

    function putRow(node, depth) {
      if (node.folded) {
        collapsedCount += node.folded.length;
        put(textOf(node) + ' ' + putAside(node.label, node.folded), depth);
        return;
      }
      if (node.ref && !shownAbove.has(node)) inlineRefs[node.ref] = refs[node.ref];
      put(textOf(node), depth);
    }

    // What siblings must share to fold. Names and refs differ from row to row.
    function shapeOf(node) {
      if (node.holdsOverlay) return node;
      if (!node.shape) {
        const attrs = node.attrs.filter(function(attr) { return !attr.startsWith('ref=') && !attr.startsWith('component='); });
        node.shape = JSON.stringify([node.label, node.el ? classesOf(node.el, 5) : [], attrs]);
      }
      return node.shape;
    }

    // Keeps the first two rows of a run of similar siblings and puts one row in
    // the place of the others.
    function foldRuns(children) {
      if (children.length < MIN_RUN) return children;
      const rows = [];
      for (let start = 0, end; start < children.length; start = end) {
        end = start + 1;
        while (end < children.length && shapeOf(children[end]) === shapeOf(children[start])) end++;
        const folded = end - start < MIN_RUN ? [] : children.slice(start + 2, end);
        for (let i = start; i < end - folded.length; i++) rows.push(children[i]);
        if (folded.length) {
          rows.push({ label: '... ' + folded.length + ' more ' + children[start].label + ' items', name: '', attrs: ['collapsed-run'], children: [], folded: folded });
        }
      }
      return rows;
    }

    // Folds what is below `top` and adds up its size from the bottom, so that
    // nothing is rendered just to find out whether it fits.
    function measure(top) {
      const all = [top];
      for (const node of all) {
        node.rows = shownAbove.has(node) ? [] : foldRuns(node.children);
        for (const row of node.rows) all.push(row);
      }
      while (all.length) {
        const node = all.pop();
        node.lineCount = 1;
        // A folded run also says where its rows went.
        node.chars = textOf(node).length + (node.folded ? 36 : 1);
        for (const row of node.rows) {
          node.lineCount += row.lineCount;
          node.chars += row.chars + 2 * row.lineCount;
        }
      }
    }

    function sectionLabelOf(node) {
      let label = node.label;
      if (node.el) {
        const id = node.el.getAttribute('id');
        label += id ? '#' + id : classesOf(node.el, 2).map(function(name) { return '.' + name; }).join('');
      }
      return node.name ? label + ' "' + node.name.substring(0, 30) + '"' : label;
    }

    function spill(label, list, depth) {
      split = true;
      put('- [subtree: ' + label + '] ' + putAside(label, list), depth);
    }

    // Writes a node within the budget. One that does not fit keeps its own line
    // inline and opens up into its rows, so one oversized wrapper (an app root,
    // a layout shell) does not spill the entire page into a single subtree.
    function emit(top) {
      const open = [{ node: null, rows: [top], next: 0, unfinished: 0 }];
      while (open.length) {
        const level = open[open.length - 1], depth = open.length - 1;
        const left = level.rows.length - level.next;
        if (!left) { open.pop(); continue; }
        // With little budget left, the other rows of a level go together.
        const last = left > 1 && budgetChars - usedChars < MIN_OPEN_CHARS / 2;
        const rows = level.rows.slice(level.next, last ? undefined : level.next + 1);
        level.next += rows.length;
        const node = rows[0];
        const size = rows.reduce(function(sum, row) { return sum + row.chars + 2 * depth * row.lineCount; }, 0);
        if (size <= Math.max(budgetChars - usedChars, MARKER_CHARS + 2 * depth) || (!last && (node.folded || shownAbove.has(node)))) {
          eachRow(rows, depth, function(row) { return row.rows; }, putRow);
          continue;
        }
        if (last) {
          const rest = rows.flatMap(function(row) { return row.folded || [row]; });
          spill('rest of ' + sectionLabelOf(level.node) + ' (' + rest.length + ' nodes)', rest, depth);
          continue;
        }
        // Each open level with rows left can add another "rest of" line.
        const unfinished = level.unfinished + (left > 1 ? 1 : 0);
        const room = budgetChars - usedChars - 2 * depth - textOf(node).length;
        if (!node.rows.length || unfinished > 24 || room < MIN_OPEN_CHARS) {
          spill(sectionLabelOf(node), [node], depth);
          continue;
        }
        putRow(node, depth);
        open.push({ node: node, rows: node.rows, next: 0, unfinished: unfinished });
      }
    }

    // Overlay header: one line of situational awareness before the tree.
    if (overlays.length) {
      put('# overlays: ' + overlays.map(function(entry) {
        const flags = [];
        if (entry.focused) flags.push('focused');
        if (entry.modal) flags.push('modal');
        if (entry.zIndex) flags.push('z=' + entry.zIndex);
        flags.push(entry.rect.width + 'x' + entry.rect.height);
        return entry.id + ' "' + entry.title.replace(/"/g, '\\"') + '" [' + flags.join(', ') + ']';
      }).join(' | ') + ' -- rescope via meta.overlays[].selector', 0);
    }

    if (budgetChars === Infinity) {
      eachRow(root.children, 0, function(node) { return node.children; }, putRow);
    } else {
      root.children.forEach(measure);
      // With a page over the budget, overlays render first (focused, then
      // z-desc) so an open modal stays inline and the background page spills
      // instead; the overlay's place in the page tree keeps a one-line pointer.
      // Output that fits keeps pure DOM order.
      if (overlays.length && root.children.some(function(node) { return usedChars + node.chars > budgetChars; })) {
        const isBelow = function(node, other) {
          while (node && node !== other) node = node.parent;
          return Boolean(node);
        };
        const show = function(entry) {
          if (shownAbove.has(entry.node)) return;
          // The open list of a select in a dialog is an overlay below another
          // one. It goes first, so that the dialog can point to it.
          for (const other of overlays) if (other !== entry && isBelow(other.node, entry.node)) show(other);
          measure(entry.node);
          emit(entry.node);
          shownAbove.set(entry.node, '- [overlay ' + entry.id + ': shown above]');
        };
        for (const entry of overlays) show(entry);
        root.children.forEach(measure);
      }
      root.children.forEach(emit);
    }

    let snapshot = lines.join('\n');
    const inlineTokens = estimateTokens(snapshot.length);
    // What is too deep in its own place can still be shown as a portal.
    const cutByDepth = tooDeep.some(function(el) { return !nodes.has(el); });
    const truncatedReason = stoppedBy || (cutByDepth ? 'maxDepth' : null);
    if (truncatedReason) {
      snapshot += '\n# ... truncated (' + {
        time: 'time: stopped after ' + timeBudgetMs + ' ms and ' + nodes.size + ' elements; raise timeBudgetMs, at most 10000,',
        maxElements: 'maxElements: stopped after ' + nodes.size + ' elements; raise maxElements',
        maxDepth: 'maxDepth: elements more than ' + maxDepth + ' levels deep are left out; raise maxDepth'
      }[truncatedReason] + ' or pass a selector)';
    }

    if (mode === 'ai' && writesToPage) {
      // An element without a ref here may be a copy the app made of another one,
      // with that one's mark.
      if (!opts.selector) {
        document.querySelectorAll('[data-connector-ref]').forEach(function(el) {
          if (!nodes.has(el) || !nodes.get(el).ref) el.removeAttribute('data-connector-ref');
        });
      }
      nodes.forEach(function(node, el) {
        if (node.ref && el.getAttribute('data-connector-ref') !== node.ref) el.setAttribute('data-connector-ref', node.ref);
      });
    }
    watchForChanges();

    const refCount = Object.keys(refs).length;
    return {
      snapshot: snapshot,
      // Refs of the inline rows; all of them when some rows are elsewhere.
      refs: inlineRefs,
      allRefs: Object.keys(inlineRefs).length < refCount ? refs : null,
      subtrees: subtrees,
      meta: {
        semanticVersion: semantic.version,
        semanticCoverage: semantic.coverage,
        elementCount: nodes.size,
        refCount: refCount,
        truncated: truncatedReason !== null,
        truncatedReason: truncatedReason,
        split: split,
        collapsedCount: collapsedCount,
        inlineComplete: !split && !collapsedCount && !truncatedReason,
        portalCount: portalCount,
        virtualScrollContainers: virtualScrollCount,
        inlineTokens: inlineTokens,
        overlays: overlays.map(function(entry) {
          return { id: entry.id, title: entry.title, selector: entry.selector, zIndex: entry.zIndex, rect: entry.rect, focused: entry.focused, modal: entry.modal };
        })
      }
    };
  };

  // === Tell the host when its copy of the DOM is out of date ===
  // The page does not send its DOM by itself: reading it can stall the app. The
  // host keeps the last snapshot, and reads the page again when somebody asks
  // for the DOM after one of these empty pushes.
  function reportChange() {
    callPlugin('push_dom', { windowId: WINDOW_ID, html: '', textContent: '', snapshot: '', snapshotMode: 'ai', refs: '{}', meta: '{}' }).catch(function() {});
  }
  // What changes the page without changing a node: ticking a box or choosing an
  // option, the end of a transition or an animation, a popover that opens.
  const CHANGE_EVENTS = ['change', 'transitionend', 'animationend', 'toggle'];
  // Looks for the first change after a snapshot, then stops looking.
  const changes = new MutationObserver(function(records) {
    // The marks that snapshots write are no change.
    if (!records.every(function(record) { return /^data-connector-(?:ref|overlay)$/.test(record.attributeName); })) noteChange();
  });
  function noteChange() {
    changes.disconnect();
    for (const type of CHANGE_EVENTS) window.removeEventListener(type, noteChange, true);
    if (inUse()) reportChange();
  }
  function watchForChanges() {
    changes.observe(document, { subtree: true, childList: true, characterData: true, attributes: true });
    for (const type of CHANGE_EVENTS) window.addEventListener(type, noteChange, true);
  }
  // The copy may be of the document that was here before.
  reportChange();
  window.addEventListener('pageshow', function(e) { if (e.persisted) reportChange(); });

  // === Auto-push console logs via Tauri IPC ===
  // The host calls this before reading console.log so a read right after
  // logging sees the entries without waiting for the next periodic push. Each
  // entry goes to the host once: what is taken here is never pushed. A page that
  // was busy until the host gave up waiting keeps its entries for that push.
  function takePendingLogs(deadlineMs) {
    if (Date.now() > (deadlineMs ?? Infinity)) return [];
    const taken = refusedLogs.concat(pendingLogs);
    refusedLogs = [];
    pendingLogs = [];
    return taken;
  }
  try {
    Object.defineProperty(window, '__CONNECTOR_TAKE_LOGS__', { value: takePendingLogs, configurable: true });
  } catch (_) {}

  const LOG_PUSH_MS = 3000;
  const LOG_PUSH_TRIES = 3;
  let logPushDue = 0;
  let failedLogPushes = 0;
  function autoPushLogs() {
    if (!pendingLogs.length || Date.now() < logPushDue) return;
    const batch = pendingLogs;
    pendingLogs = [];
    // One push at a time keeps the entries in order. If the host never answers,
    // later ones go out anyway.
    logPushDue = Date.now() + 30000;
    callPlugin('push_logs', { entries: batch }).then(function() {
      logPushDue = failedLogPushes = 0;
    }, function() {
      logPushDue = Date.now() + Math.min(60000, LOG_PUSH_MS * 2 ** failedLogPushes++);
      if (failedLogPushes % LOG_PUSH_TRIES) pendingLogs = batch.concat(pendingLogs).slice(-MAX_LOGS);
      // Something in the batch may be the reason. Later lines go on without it, and
      // the host gets it when it asks for the latest entries.
      else refusedLogs = refusedLogs.concat(batch).slice(-MAX_LOGS);
    });
  }
  setInterval(autoPushLogs, LOG_PUSH_MS);

  // === Alt+Shift+Click element picker ===
  document.addEventListener('click', function(e) {
    const el = e.target;
    if (!e.altKey || !e.shiftKey || !el || el.nodeType !== 1) return;
    // The app may use this combination itself; it only loses the click while
    // somebody works with the connector.
    if (inUse()) {
      e.preventDefault();
      e.stopPropagation();
    }

    const rect = el.getBoundingClientRect();
    const info = {
      tag: el.tagName.toLowerCase(),
      id: el.getAttribute('id') || null,
      className: el.getAttribute('class') || null,
      text: el.textContent ? el.textContent.trim().substring(0, 200) : null,
      rect: { x: rect.x, y: rect.y, width: rect.width, height: rect.height },
      attributes: {},
    };

    Array.from(el.attributes).forEach(function(attr) {
      info.attributes[attr.name] = attr.value;
    });

    callPlugin('set_pointed_element', { element: info }).catch(function() {});

    origConsole.log('[connector] Element picked:', info.tag, info.id || '', info.className || '');
  }, true);

  // Start connection
  connect();
})();
