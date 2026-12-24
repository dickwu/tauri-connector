// Installed at document start in the top frame of every document, before
// page scripts run and before the bridge, which waits for a parsed DOM.
// 1. Page state the plugin's dispatch gate reads: a per-document epoch and
//    the time the document began unloading (beforeunload/pagehide). A
//    command delivered to a document that is unloading is refused before it
//    runs, so a reload is never answered by the old page. `navRequestedAt`
//    marks a cross-document navigation a script has requested but that has
//    not reached `beforeunload` yet (git-strata #8: `location.reload()` then
//    an immediate eval was answered by the old page). `navHintAt` is the same
//    from a hint alone, the text of a connector script, a followed link or a
//    step through the history, and counts for less. `navRequestedFrom` is the
//    URL at that time: once it differs, the page changed its URL itself and
//    stays. `lastCommandAt` is the last command.
// 2. An early console buffer: messages logged before the bridge exists
//    (e.g. "[HMR] connected" right after a reload) are formatted here and
//    drained by the bridge, which then sets `logs` to null to stop capture.
(function connectorEarly(formatConsole) {
  'use strict';
  if (typeof window === 'undefined' || window.top !== window) return;
  if (window.__CONNECTOR_PAGE_STATE__) return;
  const MAX_EARLY_LOGS = 500;
  // The marks need the real time. An app can replace `Date.now` later, for
  // example with a clock that stands still.
  const now = Date.now;
  const state = {
    epoch: Date.now().toString(36) + '-' + Math.random().toString(36).slice(2),
    unloadingAt: 0,
    navRequestedAt: 0,
    navHintAt: 0,
    navRequestedFrom: undefined,
    // Whether the engine reports navigations here, so that a mark which no
    // report follows can expire soon.
    navigationEvents: false,
    // How many navigations stayed in this document.
    navStayed: 0,
    lastCommandAt: 0,
    logs: [],
    dropped: 0
  };
  try {
    Object.defineProperty(window, '__CONNECTOR_PAGE_STATE__', { value: state, configurable: true });
  } catch (_) { return; }
  const unloading = function () { state.unloadingAt = now(); };
  window.addEventListener('beforeunload', unloading, true);
  window.addEventListener('pagehide', unloading, true);
  const requested = function () {
    state.navRequestedAt = now();
    state.navRequestedFrom = window.location && window.location.href;
  };
  const hinted = function () {
    state.navHintAt = now();
    state.navRequestedFrom = window.location && window.location.href;
  };
  const stays = function () { state.navRequestedAt = 0; state.navHintAt = 0; };
  window.addEventListener('pageshow', function (e) { if (e && e.persisted) { state.unloadingAt = 0; stays(); } }, true);
  // Navigation API (where available) reports a cross-document navigation
  // before unload, and one that a script starts synchronously; an app that
  // intercepts or cancels it keeps the document, so check after its
  // listeners ran. A download keeps it too, and so does a navigation that
  // was aborted.
  try {
    const nav = window.navigation;
    if (nav && typeof nav.addEventListener === 'function') {
      nav.addEventListener('navigate', function (e) {
        if (!e || typeof e.downloadRequest === 'string') return;
        if (e.destination && e.destination.sameDocument) { state.navStayed++; return; }
        Promise.resolve().then(function () {
          if (e.defaultPrevented || nav.transition || (e.signal && e.signal.aborted)) { state.navStayed++; stays(); }
          else requested();
        });
      });
      nav.addEventListener('navigateerror', stays);
      state.navigationEvents = true;
    }
  } catch (_) {}
  // Form submissions that navigate this document (no API above): a submit
  // event nobody prevented, or a direct form.submit() (fires no event).
  const sameTarget = function (form, submitter) {
    const t = (submitter && submitter.getAttribute && submitter.getAttribute('formtarget')) || (form && form.getAttribute && form.getAttribute('target')) || '';
    return t === '' || t === '_self' || t === '_top' || t === '_parent';
  };
  window.addEventListener('submit', function (e) {
    if (!e.defaultPrevented && sameTarget(e.target, e.submitter)) requested();
  });
  // A followed link: WebKit reports it only once its load starts, and on a
  // custom scheme never. A router prevents it, maybe after this listener.
  window.addEventListener('click', function (e) {
    const link = e.composedPath().find(function (node) { return node.localName === 'a' && node.href; });
    if (!link || e.button || e.metaKey || e.ctrlKey || e.shiftKey || !sameTarget(link, null) || link.hasAttribute('download')) return;
    const here = window.location, page = here.href.split('#')[0];
    if (!/^https?:$/.test(link.protocol) && link.protocol !== here.protocol) return;
    if (link.href.startsWith(page + '#')) return;
    Promise.resolve().then(function () { if (!e.defaultPrevented) hinted(); });
  });
  // A step through the history: engines report it only once it is under way.
  // `popstate` says that it stayed in this document, even at the same URL.
  const history = window.history;
  let steppedAt = 0;
  const watchSteps = function (api, names) {
    names.forEach(function (name) {
      const step = api.prototype[name];
      api.prototype[name] = function (to) {
        // A single entry leaves nowhere to go, but `go()` and `go(0)` reload.
        if (history.length !== 1 || (name === 'go' && !to)) {
          hinted();
          steppedAt = state.navHintAt;
        }
        return step.apply(this, arguments);
      };
    });
  };
  try { watchSteps(window.History, ['back', 'forward', 'go']); } catch (_) {}
  try { watchSteps(window.Navigation, ['back', 'forward', 'traverseTo']); } catch (_) {}
  window.addEventListener('popstate', function () { if (state.navHintAt === steppedAt) state.navHintAt = 0; });
  try {
    const proto = window.HTMLFormElement && window.HTMLFormElement.prototype;
    const submit = proto && proto.submit;
    if (typeof submit === 'function') {
      proto.submit = function () {
        if (sameTarget(this, null)) requested();
        return submit.apply(this, arguments);
      };
    }
  } catch (_) {}
  const c = window.console;
  if (!c) return;
  ['log', 'warn', 'error', 'info', 'debug'].forEach(function (level) {
    const original = c[level];
    if (typeof original !== 'function') return;
    c[level] = function () {
      const logs = state.logs;
      if (logs) {
        let message;
        try { message = formatConsole(arguments); }
        catch (_) { message = '[unserializable]'; }
        logs.push({ level: level, message: message, timestamp: Date.now() });
        if (logs.length > MAX_EARLY_LOGS) { logs.shift(); state.dropped++; }
      }
      return original.apply(this, arguments);
    };
  });
})
