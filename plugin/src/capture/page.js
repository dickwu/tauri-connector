// Observes this page's Tauri IPC for `ipc_capture` sessions and for the `ipc_monitor` log.
// It runs at document start, before anybody has asked for either: until then it changes no
// call and keeps a bounded record of those the page makes while it starts.
(function installCapture(root, suppliedTransport) {
  'use strict';
  if (root.__CONNECTOR_CAPTURE__) return root.__CONNECTOR_CAPTURE__;
  const OWN = 'plugin:connector|', SELF_TEST = OWN + 'capture_self_test', PUSH = OWN + 'push_capture_events';
  // Of events and of log entries each: the host refuses a message over 256 KiB.
  const BATCH_ITEMS = 50, BATCH_BYTES = 100000;
  const LOG_CALLS = 1000, LOG_ARGS = 4096, LOG_ERROR = 1024;
  const STARTUP_CALLS = 200, STARTUP_MS = 60000;
  // Reports under way at the same time. How a call ended must not wait until the host has answered
  // for its start: in WebKit a page that goes away sends nothing more. The limit is for a busy host,
  // and for an app that makes a call after every request, which is one for each report.
  const REPORTS = 4;
  const encoder = new TextEncoder();
  const invokeObject = root.__TAURI_INTERNALS__ || root.__TAURI__?.core;
  const invokeOwner = invokeObject && typeof invokeObject.invoke === 'function' ? {object:invokeObject,original:invokeObject.invoke} : null;
  const hooks = [], pendingCallbacks = new Map();
  // `transport` is how Tauri sends calls, as far as this page has shown.
  let hookSource = 'frontend_invoke_wrapper', postMessageHook = null, transport = 'unknown';
  const queue = [];
  const drainWaiters = new Set();
  let config = {enabled:false};
  let configurationGeneration = 0, activeProbe = null, probes = Promise.resolve();
  const sessionLeases=new Map(), leaseHistory=new Map();let watchdogTimer=null,localExpired=false;
  let queuedBytes = 0, droppedEvents = 0, sourceSequence = 0, invocationSequence = 0;
  // `unanswered` holds the reports under way. `calling` is set while Tauri is given a call of ours.
  const unanswered = new Set();
  let timer = null, disposed = false, calling = false;
  // `token` names the host's installation of the log. `queue` holds calls the host has to hear
  // about, `lost` why later calls can no longer be seen.
  const log = {recording:false, token:null, queue:new Set(), dropped:0, lost:null, request:0, checking:0};
  // `unlogged` and `uncaptured` are the calls beyond the limit that no log and no session has seen.
  const startup = {open:false, calls:[], unlogged:0, uncaptured:0, timer:null};
  const pageNonce = typeof crypto !== 'undefined' && crypto.randomUUID ? crypto.randomUUID() : String(Date.now()) + '-' + Math.random().toString(36).slice(2);
  const sensitive = /secret|password|passwd|token|cookie|auth|header|credential|session.?key|private.?key/i;
  const byteLength = value => encoder.encode(JSON.stringify(value)).length;
  const clock = () => typeof performance !== 'undefined' ? performance.now() : Date.now();
  // Half a character, left by the cut or by the app, would make the host reject the message.
  // A slice keeps the whole text in memory, so what is cut is copied.
  function clip(text, limit) {
    const cut = text.slice(0, limit).replace(/\p{Surrogate}/gu, '\ufffd');
    return text.length > limit ? JSON.parse(JSON.stringify(cut)) : cut;
  }
  function scheduleWatchdog(){
    if(watchdogTimer!==null)clearTimeout(watchdogTimer);watchdogTimer=null;
    if(disposed||!config.enabled||!sessionLeases.size)return;
    const next=Math.min(...[...sessionLeases.values()].map(lease=>lease.deadline));
    watchdogTimer=setTimeout(()=>{watchdogTimer=null;pruneLeases();scheduleWatchdog();},Math.max(1,next-clock()));
  }
  function updateLeasePolicy(expired=false){
    config={...config,enabled:sessionLeases.size>0,
      resultPolicy:[...sessionLeases.values()].some(s=>s.resultPolicy==='preview')?'preview':'metadata',
      argumentPolicy:[...sessionLeases.values()].some(s=>s.argumentPolicy==='preview')?'preview':'metadata'};
    if(!config.enabled){
      if(expired)localExpired=true;
      if(watchdogTimer!==null)clearTimeout(watchdogTimer);watchdogTimer=null;release();
      if(expired)discardEvents();
    }
  }
  function pruneLeases(){
    const now=clock();let changed=false;
    for(const [id,lease]of sessionLeases){if(lease.deadline<=now){sessionLeases.delete(id);changed=true;}}
    if(changed){configurationGeneration++;updateLeasePolicy(true);scheduleWatchdog();}
  }
  function configureLeases(next){
    const now=clock(),leases=next.enabled?(Array.isArray(next.sessions)?next.sessions:[{captureSessionId:next.sourceId,remainingMs:600000,resultPolicy:next.resultPolicy,argumentPolicy:next.argumentPolicy}]):[];
    sessionLeases.clear();localExpired=false;
    for(const lease of leases.slice(0,8)){
      if(typeof lease.captureSessionId!=='string'||!Number.isFinite(lease.remainingMs))continue;
      const deadline=Math.min(leaseHistory.get(lease.captureSessionId)??Infinity,now+Math.max(0,Math.min(600000,lease.remainingMs)));
      leaseHistory.set(lease.captureSessionId,deadline);
      if(deadline>now)sessionLeases.set(lease.captureSessionId,{deadline,resultPolicy:lease.resultPolicy,argumentPolicy:lease.argumentPolicy});else localExpired=true;
    }
    while(leaseHistory.size>64)leaseHistory.delete(leaseHistory.keys().next().value);
    updateLeasePolicy(localExpired);scheduleWatchdog();
  }
  function expireLeases(ids){
    const allowed=new Set(Array.isArray(ids)?ids:[]);
    let changed=false;
    for(const id of sessionLeases.keys()){if(!allowed.has(id)){sessionLeases.delete(id);changed=true;}}
    if(changed)configurationGeneration++;
    pruneLeases();updateLeasePolicy(true);scheduleWatchdog();return status();
  }
  function preview(value, policy, settings, command) {
    if (policy !== 'preview' || !settings.allowedCommands?.includes(command)) return {value:null,capture:{status:'omitted',truncated:false}};
    let redacted = false, truncated = false, unserializable = false, budget = 3500;
    const seen = new Set();
    const paths = settings.allowedPaths || [];
    function visit(v, depth, path) {
      if (budget <= 32 || depth > 4) {truncated = true; return {type:'truncated'};}
      budget -= 24;
      if (v === null || typeof v === 'boolean') return v;
      if (typeof v === 'number') return Number.isFinite(v) ? v : {type:'number',value:String(v)};
      if (typeof v === 'string') {
        if (!paths.includes(path)) {redacted = true; return {type:'string',length:v.length};}
        const chars=[]; let bytes=0; const limit=Math.max(0,Math.min(1024,budget));
        for (const c of v) {const n=encoder.encode(c).length;if(bytes+n>limit){truncated=true;break;}chars.push(clip(c,2));bytes+=n;}
        budget -= bytes; return chars.join('');
      }
      if (typeof v === 'bigint') return {type:'bigint'};
      if (typeof v === 'undefined' || typeof v === 'symbol' || typeof v === 'function') return {type:typeof v};
      if (seen.has(v)) {unserializable=true;return {type:'circular'};} seen.add(v);
      try {
        if (ArrayBuffer.isView(v)) {
          const typed=Object.getOwnPropertyDescriptor(Object.getPrototypeOf(Uint8Array.prototype),'byteLength').get;
          let size;try{size=typed.call(v);}catch(_){size=Object.getOwnPropertyDescriptor(DataView.prototype,'byteLength').get.call(v);}
          return {type:'binary',byteLength:size};
        }
        if (v instanceof ArrayBuffer) return {type:'ArrayBuffer',byteLength:Object.getOwnPropertyDescriptor(ArrayBuffer.prototype,'byteLength').get.call(v)};
        if (typeof Response !== 'undefined' && v instanceof Response) return {type:'Response',body:'unobserved'};
        if (typeof ReadableStream !== 'undefined' && v instanceof ReadableStream) return {type:'ReadableStream',body:'unobserved'};
      } catch (_) { /* The generic descriptor path never invokes collection getters. */ }
      try {
        if (v instanceof Map) return {type:'Map',size:Object.getOwnPropertyDescriptor(Map.prototype,'size').get.call(v)};
        if (v instanceof Set) return {type:'Set',size:Object.getOwnPropertyDescriptor(Set.prototype,'size').get.call(v)};
      } catch (_) {unserializable=true;return {type:'unserializable'};}
      if (v instanceof Error) {redacted=true;return {type:'Error',message:'[redacted]'};}
      const out=Array.isArray(v)?[]:{};
      // Enumerate at most 50 properties; do not use JSON.stringify/toJSON on business values.
      let count=0;
      for (const key in v) {
        if (!Object.prototype.hasOwnProperty.call(v,key)) continue;
        if (count++ >= 50) {truncated=true;break;}
        if (sensitive.test(key)) {redacted=true;continue;}
        const descriptor=Object.getOwnPropertyDescriptor(v,key);
        if (!descriptor || !Object.prototype.hasOwnProperty.call(descriptor,'value')) {unserializable=true;continue;}
        if (key.length>128 || key==='__proto__' || key==='constructor' || key==='prototype') {redacted=true;continue;}
        const next=path ? path+'.'+key : key;
        out[clip(key,128)]=visit(descriptor.value,depth+1,next);
        if (budget<=32) {truncated=true;break;}
      }
      return out;
    }
    try {
      let result=visit(value,0,'');
      if(byteLength(result)>4096){result={type:'truncated',reason:'preview_byte_limit'};truncated=true;}
      return {value:result,capture:{status:truncated?'truncated':unserializable?'unserializable':redacted?'redacted':'captured',truncated}};
    } catch (_) {return {value:{type:'unserializable'},capture:{status:'unserializable',truncated:false}};}
  }
  // ---- Sending ----
  // With the isolation pattern, Tauri drops a call whose arguments all have names from its own
  // messages: `nonce`, `payload` and `contentType`.
  function callHost(invoke, command, args) {
    calling = true;
    try { return invoke.call(invokeOwner.object, command, {...args, from: 'connector'}); }
    finally { calling = false; }
  }
  const waiting = () => queue.length > 0 || log.queue.size > 0 || log.lost !== null;
  // Without a delay: in WebKit a page that goes away can no longer send what is waiting.
  function schedule() {
    if (timer === null) timer = setTimeout(flush, 0);
  }
  function settleQueue() {
    if (timer !== null && !waiting()) { clearTimeout(timer); timer = null; }
    for (const notify of drainWaiters) notify();
  }
  function discardEvents() {
    droppedEvents += queue.length;
    queue.length = 0;
    queuedBytes = 0;
    settleQueue();
  }
  function send(payload, generation, calls) {
    unanswered.add(payload);
    // Counted for the source and the log that lost them, not for those that came next.
    const undelivered = () => {
      if (payload.events && payload.sourceId === config.sourceId) droppedEvents += payload.events.length;
      if (payload.monitor?.token === log.token) log.dropped += payload.monitor.calls.length;
    };
    const done = ack => {
      if (!disposed && payload.events && generation === configurationGeneration && payload.sourceId === config.sourceId && ack?.continueCapture === false) {
        stop();
        discardEvents();
      }
      if (payload.monitor && payload.monitor.token === log.token && ack?.continueMonitor === false) { endLog(); release(); }
      unanswered.delete(payload);
      settleQueue();
      if (!disposed && waiting()) schedule();
    };
    const delivered = ack => {
      for (const call of calls.keys()) call.args = null;
      done(ack);
    };
    try {
      const promise = suppliedTransport ? suppliedTransport(payload) : invokeOwner && callHost(invokeOwner.original, PUSH, {payload});
      if (promise && typeof promise.then === 'function') promise.then(delivered, () => { undelivered(); done(); });
      else done();
    } catch (_) { undelivered(); done(); }
  }
  // Events of different sources or configurations never share a batch.
  function takeEvents() {
    const first = queue[0], events = [];
    let bytes = 0;
    while (queue.length && events.length < BATCH_ITEMS) {
      const item = queue[0];
      if (item.event.sourceId !== first.event.sourceId || item.generation !== first.generation) break;
      if (events.length && bytes + item.bytes > BATCH_BYTES) break;
      queue.shift();
      queuedBytes -= item.bytes;
      bytes += item.bytes;
      events.push(item.event);
    }
    return {events, sourceId: first?.event.sourceId, generation: first?.generation};
  }
  // By call, what a report says of it. The end repeats the arguments until the host has them: it can
  // arrive before the start.
  function takeCalls() {
    const calls = new Map();
    let bytes = 0;
    for (const call of log.queue) {
      const entry = {id: call.id, command: call.command, timestamp: call.wall, status: call.phase || 'started', ...call.args};
      if (call.phase) Object.assign(entry, {durationMs: call.duration}, call.failure);
      bytes += byteLength(entry);
      if (calls.size === BATCH_ITEMS || calls.size && bytes > BATCH_BYTES) break;
      calls.set(call, entry);
      log.queue.delete(call);
      call.reported = true;
    }
    return calls;
  }
  function flush() {
    timer = null;
    while (!disposed && waiting() && unanswered.size < REPORTS) report();
  }
  function report() {
    const payload = {};
    const {events, sourceId, generation} = takeEvents();
    if (events.length) Object.assign(payload, {sourceId, events, droppedEvents});
    const calls = takeCalls();
    if (calls.size || log.lost) {
      payload.monitor = {token: log.token, calls: [...calls.values()], dropped: log.dropped, ...(log.lost ? {lost: log.lost} : {})};
      log.lost = null;
    }
    // Telemetry is never awaited by a business invocation.
    send(payload, generation, calls);
  }
  // Waits until the host has answered for everything up to `last`, the newest event or call of the
  // log: a page that calls without a pause always has more.
  const newestEvent = () => queue[queue.length - 1], newestCall = () => [...log.queue].pop();
  function drain(last) {
    let reports = null;
    const delivered = () => {
      if (queue.includes(last) || log.queue.has(last)) return false;
      // The answers can come in any order.
      reports ||= [...unanswered];
      return !reports.some(payload => unanswered.has(payload));
    };
    if (delivered()) return Promise.resolve({...status(), drainConfirmed: true});
    if (drainWaiters.size >= 8) return Promise.resolve({...status(), drainConfirmed: false});
    return new Promise(resolve => {
      let deadline = null;
      const finish = confirmed => {
        if (!drainWaiters.delete(check)) return;
        clearTimeout(deadline);
        resolve({...status(), drainConfirmed: confirmed});
      };
      const check = () => { if (delivered()) finish(true); else if (disposed) finish(false); };
      drainWaiters.add(check);
      deadline = setTimeout(() => finish(false), 1500);
      if (timer !== null) clearTimeout(timer);
      flush();
      check();
    });
  }
  function enqueue(event) {
    const bytes = byteLength(event);
    if (bytes > 16384 || queue.length >= 1000 || queuedBytes + bytes > 4 * 1024 * 1024) { droppedEvents++; return; }
    queue.push({event, bytes, generation: configurationGeneration});
    queuedBytes += bytes;
    schedule();
  }
  function enqueueLog(call) {
    if (log.queue.size >= LOG_CALLS && !log.queue.has(call)) { log.dropped++; return; }
    call.log ||= log.token;
    log.queue.add(call);
    schedule();
  }

  // ---- Recording ----
  // Observation may fail, the call it observes may not.
  function observe(action) {
    try { return action(); } catch (_) { droppedEvents++; return null; }
  }
  // `args` reads the arguments only when somebody wants them: `value` for a preview, `text` for the log.
  function begin(command, args) {
    pruneLeases();
    if (disposed || typeof command !== 'string') return null;
    if (command.startsWith(OWN)) {
      if (command !== activeProbe?.command) return null;
      activeProbe.observed = true;
      return {probe: activeProbe};
    }
    // An app's wrapper can make a call for every request. Recorded, one for a report of ours would
    // need the next report.
    if (calling || !(config.enabled || log.recording || startup.open) || evalReply(command, args)) return null;
    const holding = startup.open && startup.calls.length < STARTUP_CALLS;
    if (startup.open && !holding) {
      if (!log.recording) startup.unlogged++;
      if (!config.enabled) startup.uncaptured++;
    }
    if (!(config.enabled || log.recording || holding)) return null;
    const call = {id: pageNonce + ':' + (++invocationSequence), command: clip(command, 256), wall: Date.now(), began: clock(), settings: config.enabled ? config : null, phase: null};
    if (call.settings) record(call, 'started', args.value);
    if (log.recording || holding) call.args = observe(() => argumentText(args.text()));
    if (log.recording) enqueueLog(call);
    // Kept until the page goes, for a log or a session that starts later.
    if (holding) { call.held = true; startup.calls.push(call); }
    return call;
  }
  // Where the bridge cannot use its socket, it sends its replies as events.
  function evalReply(command, args) {
    return command === 'plugin:event|emit' && String(observe(args.text)).startsWith('{"event":"connector-eval-');
  }
  function finish(call, phase, value) {
    if (call.probe) {
      if (phase === 'succeeded') call.probe.completed = true;
      return;
    }
    call.phase = phase;
    call.duration = Math.max(0, clock() - call.began);
    if (call.settings) record(call, phase, () => value);
    if (phase === 'failed' && (call.log || call.held)) call.failure = observe(() => errorText(value));
    if (log.recording && call.log === log.token) enqueueLog(call);
  }
  function record(call, phase, read) {
    pruneLeases();
    if (disposed || !config.enabled || call.settings.sourceId !== config.sourceId) return;
    const policy = phase === 'started' ? config.argumentPolicy : config.resultPolicy;
    const wanted = !call.lateCapture && policy === 'preview' && config.allowedCommands?.includes(call.command);
    const p = wanted ? preview(read(), policy, config, call.command) : {value: null, capture: {status: 'omitted', truncated: false}};
    const event = {schemaVersion:2,sourceId:config.sourceId,invocationId:call.id,sourceSequence:++sourceSequence,context:config.context,phase,command:call.command,wallTimeMs:call.wall,source:hookSource,businessPersistence:'unobserved',correlation:{kind:'none',actionId:null}};
    if (call.lateCapture) event.startup = true;
    if (phase === 'started') { event.argsPreview = p.value; event.argsCapture = p.capture; }
    else { event.durationMs = call.duration; event[phase === 'failed' ? 'errorPreview' : 'resultPreview'] = p.value; event.resultCapture = p.capture; }
    enqueue(event);
  }
  function argumentText(text) {
    if (typeof text !== 'string') return {args: text ?? null};
    return {args: clip(text, LOG_ARGS), ...(text.length > LOG_ARGS ? {argsLength: text.length} : {})};
  }
  function errorText(value) {
    const isError = Object.prototype.toString.call(value) === '[object Error]';
    let text = value;
    if (typeof value !== 'string' && !isError) try { text = JSON.stringify(value); } catch (_) {}
    text = String(text);
    return {error: clip(text, LOG_ERROR), ...(text.length > LOG_ERROR ? {errorLength: text.length} : {})};
  }

  // ---- Startup ----
  function closeStartup() {
    startup.open = false;
    if (startup.timer !== null) clearTimeout(startup.timer);
    startup.timer = null;
    release();
  }
  function captureStartup() {
    // A call has two events.
    droppedEvents += 2 * startup.uncaptured;
    startup.uncaptured = 0;
    for (const call of startup.calls) {
      if (call.settings) continue;
      call.settings = config;
      call.lateCapture = true;
      record(call, 'started');
      if (call.phase) record(call, call.phase);
    }
  }

  // ---- Hooks ----
  // One record per wrapped property. `installed` means that calls reach our wrapper: it is the
  // property, or a later wrapper calls it. Another script's wrapper is never replaced.
  function addHook(object, key, wrap) {
    if (typeof object?.[key] !== 'function') return null;
    const own = Object.getOwnPropertyDescriptor(object, key);
    if (own ? !own.writable && !own.configurable : !Object.isExtensible(object)) return null;
    const hook = {object, key, wrap, original: null, descriptor: null, wrapper: null, installed: false};
    hooks.push(hook);
    return hook;
  }
  function installHook(hook) {
    const {object, key} = hook, original = object[key];
    // Back at the original, the property has lost our wrapper.
    if (typeof original !== 'function' || hook.installed && original !== hook.original) return hook.installed;
    const descriptor = Object.getOwnPropertyDescriptor(object, key);
    let wrapper = hook.wrapper;
    if (!wrapper || original !== hook.original) {
      // An earlier wrapper that a script still calls passes calls on without recording them again.
      const created = hook.wrap(original, () => hook.installed && hook.wrapper === created);
      // What an app stored on the original, such as a mark that it is patched, stays readable.
      Object.setPrototypeOf(created, original);
      Object.defineProperty(created, '__connectorCaptureOwner', {value: pageNonce});
      wrapper = created;
    }
    try {
      if (descriptor?.configurable) Object.defineProperty(object, key, {...descriptor, value: wrapper});
      else object[key] = wrapper;
    } catch (_) {}
    if (object[key] === wrapper) Object.assign(hook, {original, descriptor, wrapper, installed: true});
    return hook.installed;
  }
  function removeHook(hook) {
    const {object, key, original, descriptor, wrapper, installed} = hook;
    if (!installed || object[key] !== wrapper) return;
    if (!descriptor) delete object[key];
    else if (descriptor.configurable) Object.defineProperty(object, key, descriptor);
    else object[key] = original;
    hook.installed = false;
  }
  const ensureInstalled = () => { for (const hook of hooks) installHook(hook); };
  function restoreCall(call) {
    pendingCallbacks.delete(call.key);
    for (const item of call.callbacks.splice(0)) if (Map.prototype.get.call(call.map, item.id) === item.wrapper) Map.prototype.set.call(call.map, item.id, item.original);
  }
  // Takes the hooks out once nobody needs them. A held call is still followed to its end.
  function release() {
    if (config.enabled || log.recording || log.checking || startup.open) return;
    for (const call of [...pendingCallbacks.values()]) if (!call.held) restoreCall(call);
    hooks.forEach(removeHook);
  }
  function wrapInvoke(original, current) {
    return function(command, args) {
      const call = current() ? observe(() => begin(command, {value: () => args, text: () => JSON.stringify(args)})) : null;
      if (!call) return original.apply(this, arguments);
      const settle = (phase, value) => observe(() => finish(call, phase, value));
      let result;
      try { result = original.apply(this, arguments); }
      catch (error) { settle('failed', error); throw error; }
      const success = value => { settle('succeeded', value); return value; };
      const failure = error => { settle('failed', error); throw error; };
      // Native Promise observation returns the derived promise: ignored rejections remain
      // unhandled on that returned promise. The original value/reason is never replaced.
      try { return Promise.prototype.then.call(result, success, failure); } catch (_) { success(result); return result; }
    };
  }
  // Tauri sends a call with the ids of its two callbacks. Taking their place shows how it ends.
  function transportCall(command, okId, errorId, args) {
    const map = root.__TAURI_INTERNALS__?.callbacks, key = okId + ':' + errorId;
    if (!map || !Number.isInteger(okId) || !Number.isInteger(errorId)) return null;
    // A failed fetch is sent again as postMessage, with the same callbacks.
    if (pendingCallbacks.has(key)) return pendingCallbacks.get(key);
    const good = Map.prototype.get.call(map, okId), bad = Map.prototype.get.call(map, errorId);
    if (typeof good !== 'function' || typeof bad !== 'function') return null;
    const call = begin(command, args);
    if (!call) return null;
    if (pendingCallbacks.size >= 1000) {
      const oldest = pendingCallbacks.values().next().value;
      restoreCall(oldest);
      droppedEvents++;
      oldest.phase = 'observation_interrupted';
      if (log.recording && oldest.log === log.token) enqueueLog(oldest);
    }
    Object.assign(call, {key, map, callbacks: []});
    for (const [id, original, phase] of [[okId, good, 'succeeded'], [errorId, bad, 'failed']]) {
      const wrapper = function() {
        restoreCall(call);
        observe(() => finish(call, phase, arguments[0]));
        return original.apply(this, arguments);
      };
      call.callbacks.push({id, original, wrapper});
      Map.prototype.set.call(map, id, wrapper);
    }
    pendingCallbacks.set(key, call);
    return call;
  }
  function dispatch(call, action) {
    try { return action(); }
    catch (error) {
      if (call) { restoreCall(call); observe(() => finish(call, 'failed', error)); }
      throw error;
    }
  }
  // The command of an IPC request. Any other URL, relative ones included, is not ours to judge.
  function ipcCommand(input) {
    try {
      const match = /^(?:ipc:\/\/localhost|https?:\/\/ipc\.localhost)\/([^?#]*)/.exec(String(input?.url ?? input));
      return match && decodeURIComponent(match[1]);
    } catch (_) { return null; }
  }
  const isolated = () => root.__TAURI_INTERNALS__?.__TAURI_PATTERN__?.pattern === 'isolation';
  function fetchCall(command, input, init) {
    const given = init?.headers || input.headers;
    if (!given) return null;
    // A wrapper of the app's may pass them on as a plain object.
    const headers = typeof given.get === 'function' ? given : new Headers(given);
    const ok = headers.get('Tauri-Callback'), bad = headers.get('Tauri-Error'), body = init?.body;
    if (ok === null || bad === null) return null;
    return transportCall(command, Number(ok), Number(bad), {
      value: () => typeof body === 'string' && body.length <= 16384 ? JSON.parse(body) : null,
      text: () => {
        if (!init) return {type: 'unobserved'};
        if (isolated()) return {type: 'encrypted'};
        return typeof body === 'string' || body == null ? body : {type: 'binary', byteLength: body.byteLength ?? body.length};
      }
    });
  }
  function wrapFetch(original, current) {
    return function(input, init) {
      const command = current() ? ipcCommand(input) : null;
      if (command === null) return original.apply(this, arguments);
      const call = observe(() => fetchCall(command, input, init));
      const result = dispatch(call, () => original.apply(this, arguments));
      if (typeof result?.then === 'function') result.then(null, fellBack);
      return result;
    };
  }
  // After one failed request Tauri uses postMessage for the rest of the page's life.
  function fellBack() {
    transport = 'post_message';
    if (!log.recording || !unobservable()) return;
    root.__CONNECTOR_IPC_MONITOR__ = false;
    log.lost = transport;
    schedule();
  }
  function wrapPostMessage(original, current) {
    return function(text) {
      const call = current() ? observe(() => messageCall(text)) : null;
      return dispatch(call, () => original.apply(this, arguments));
    };
  }
  function messageCall(text) {
    if (typeof text !== 'string') return null;
    const own = text.startsWith('{"cmd":"' + OWN);
    if (own && !activeProbe) return null;
    // Bounded before parsing, and never retained or sent.
    if (text.length > 65536) { if (!own) droppedEvents++; return null; }
    const message = JSON.parse(text);
    return transportCall(message.cmd, Number(message.callback), Number(message.error), {value: () => message.payload, text: () => JSON.stringify(message.payload)});
  }
  if (addHook(invokeObject, 'invoke', wrapInvoke)) root.__CONNECTOR_ORIG_INVOKE__ ||= invokeOwner.original;
  else if (root.__TAURI_INTERNALS__?.callbacks) {
    // Tauri defines `invoke` as read-only; its requests are observed instead.
    hookSource = 'frontend_tauri_transport_callbacks';
    addHook(root, 'fetch', wrapFetch);
    postMessageHook = addHook(root.ipc, 'postMessage', wrapPostMessage);
  }

  // ---- Checks ----
  // Sends a command of the connector's along the path the app's calls take now, including wrappers
  // added later. An answer alone does not prove that our hook saw it.
  function probe(limitMs, command, args, accepts) {
    const next = probes.then(() => roundTrip(limitMs, command, args, accepts));
    probes = next.then(() => {}, () => {});
    return next;
  }
  async function roundTrip(limitMs, command, args, accepts) {
    if (!invokeOwner || disposed) return {observed: false, answer: 'unavailable'};
    const test = activeProbe = {command, observed: false, completed: false};
    let fetched = false, failed = false, deadline = null, answer, detail;
    const spy = {object: root, key: 'fetch', installed: false, wrap: original => function(input) {
      const ours = activeProbe === test && ipcCommand(input) === command;
      if (ours) fetched = true;
      const result = original.apply(this, arguments);
      if (ours && typeof result?.then === 'function') result.then(null, () => { failed = true; });
      return result;
    }};
    const spying = hookSource === 'frontend_tauri_transport_callbacks' && installHook(spy);
    try {
      answer = await Promise.race([
        Promise.resolve(callHost(invokeOwner.object.invoke, command, args)).then(reply => accepts(reply) ? 'confirmed' : 'mismatch'),
        new Promise(resolve => { deadline = setTimeout(() => resolve('timeout'), limitMs); })
      ]);
    } catch (error) {
      answer = 'refused';
      detail = errorText(error).error;
    } finally {
      clearTimeout(deadline);
      removeHook(spy);
      activeProbe = null;
      release();
    }
    if (spying && fetched && !failed) transport = 'custom_protocol';
    // Only the isolation frame puts off the request; otherwise a missing one means postMessage.
    else if (spying && (failed || answer !== 'timeout' || !isolated())) transport = 'post_message';
    return {observed: test.observed, completed: test.completed && answer === 'confirmed', answer, detail};
  }
  const unobservable = () => transport === 'post_message' && !postMessageHook;
  // What a probe shows about the app's calls: true if they are observed, false and why if they
  // are missed, null if nobody knows. `enough` says whether the probe got as far as it had to.
  function verdict({observed, answer, detail}, enough) {
    const answered = answer !== 'timeout' && answer !== 'unavailable';
    const missed = unobservable() ? 'post_message' : answered && !observed ? 'hook_bypassed' : answer === 'refused' ? 'self_test_refused' : null;
    if (!missed && enough) return {applied: true, transport};
    return {applied: missed ? false : null, transport, reason: missed || (answer === 'mismatch' ? 'superseded' : 'self_test_timeout'), detail};
  }
  // Whether calls reach the host for the sessions, after handing over those that were recorded.
  // The probe is a report without content, which the host must accept like any other. Somebody who
  // is `reading` has to know as well that the host has them all.
  async function selfTest(reading) {
    const payload = {sourceId: config.sourceId, events: [], droppedEvents};
    const [trip, {drainConfirmed}] = await Promise.all([probe(1500, PUSH, {payload}, ack => ack?.continueCapture === true), drain(newestEvent())]);
    const found = verdict(trip, trip.completed && (drainConfirmed || !reading)), now = status();
    return found.applied ? {...now, selfTest: 'roundtrip_confirmed'} : {...now, ...found, selfTest: 'unobserved'};
  }

  // ---- The ipc_monitor log ----
  const probeLog = (limitMs, token, dropped) => probe(limitMs, PUSH, {payload: {monitor: {token, calls: [], dropped}}}, ack => ack?.continueMonitor === true);
  async function startLog(token) {
    const request = ++log.request;
    log.checking++;
    ensureInstalled();
    const trip = await probeLog(1500, token, 0).finally(() => { log.checking--; });
    // A blocked main thread answers late; that the hook saw the request is enough here.
    const found = verdict(trip, trip.observed && trip.answer !== 'mismatch');
    const current = !disposed && request === log.request;
    if (!current || !found.applied) {
      if (request === log.request) endLog();
      release();
      return {...found, applied: false, ...(current ? {} : {reason: 'superseded'})};
    }
    log.dropped = (log.token === token ? log.dropped : 0) + startup.unlogged;
    startup.unlogged = 0;
    log.token = token;
    log.recording = root.__CONNECTOR_IPC_MONITOR__ = true;
    const earlier = startup.calls.filter(call => !call.log);
    for (const call of earlier) { call.args = {...call.args, startup: true}; enqueueLog(call); }
    return {applied: true, transport, startupCalls: earlier.length, dropped: log.dropped};
  }
  // Whether calls still reach the log, after handing over those that were recorded. It repairs
  // nothing: that would hide that calls are missing.
  async function checkLog(token) {
    if (!log.recording || log.token !== token) return {applied: null, transport};
    const [trip, {drainConfirmed}] = await Promise.all([probeLog(1000, token, log.dropped), drain(newestCall())]);
    return {...verdict(trip, trip.completed && drainConfirmed), dropped: log.dropped};
  }
  async function stopLog() {
    log.request++;
    // Later nothing would show that calls were missed.
    const {reason, detail} = await checkLog(log.token);
    log.recording = false;
    const {drainConfirmed} = await drain(newestCall());
    const dropped = log.dropped + [...log.queue].filter(call => !call.reported).length;
    endLog();
    release();
    return {applied: false, transport, drainConfirmed, dropped, reason, detail};
  }
  function endLog() {
    log.recording = root.__CONNECTOR_IPC_MONITOR__ = false;
    log.token = log.lost = null;
    log.dropped = 0;
    log.queue.clear();
  }

  function status(){pruneLeases();return {status:localExpired&&!config.enabled?'expired':config.enabled?'active':'stopped',activeSessions:sessionLeases.size,applied:config.enabled&&!disposed&&!unobservable(),desired:!!config.enabled,context:config.context||null,sourceId:config.sourceId||null,transport,...(unobservable()?{reason:'post_message'}:{}),monitoring:log.recording&&!unobservable(),startupCalls:startup.calls.length,droppedEvents,queuedEvents:queue.length,queuedBytes,coverage:{frontendInvoke:hookSource,cachedBeforeInstall:'unobserved',rustTrace:'unobserved',businessPersistence:'unobserved',promiseIdentity:hookSource==='frontend_invoke_wrapper'?'derived_promise':'preserved',selfTest:'wrapper_ownership_checked'}};}
  function stop(){configurationGeneration++;sessionLeases.clear();if(watchdogTimer!==null)clearTimeout(watchdogTimer);watchdogTimer=null;config={...config,enabled:false};release();return status();}
  function dispose() {
    if (disposed) return;
    // Nothing is recorded any more, so the loop below ends.
    disposed = true;
    // What happened just before the page goes is worth one more attempt.
    while (waiting()) report();
    stop();
    endLog();
    closeStartup();
    discardEvents();
    for (const call of [...pendingCallbacks.values()]) restoreCall(call);
    startup.calls.length = 0;
    root.removeEventListener?.('pagehide', dispose, true);
    if (root.__CONNECTOR_CAPTURE__ === controller) delete root.__CONNECTOR_CAPTURE__;
  }
  const controller={
    configure(next){
      const actual=root.__TAURI_INTERNALS__?.metadata?.currentWindow?.label;
      const epoch=root.__CONNECTOR_BOOTSTRAP__?.pageEpoch || root.__CONNECTOR_MONITOR_PAGE_EPOCH__;
      if(actual!==next.windowId || (epoch && next.context?.pageEpoch!==epoch))return {code:'target_changed',applied:false};
      if(disposed||!hooks.length)return {code:'runtime_unavailable',applied:false};
      // Losses from before a source began are not its own, unless it gets the calls of the page's start.
      if(next.sourceId!==config.sourceId&&!next.startup)droppedEvents=0;
      configurationGeneration++;config={...next};configureLeases(next);
      if(config.enabled){ensureInstalled();if(next.startup)captureStartup();}else release();
      return status();
    },
    status,stop,dispose,selfTest,drain:()=>drain(newestEvent()),expireLeases,
    // Records every call for the host's log until it is called with null.
    monitor:token=>token===null?stopLog():startLog(token),checkLog,
    async transport(limitMs){const {answer}=await probe(limitMs,SELF_TEST,{nonce:pageNonce},reply=>reply===pageNonce);return {transport,answer};},
    async dispatch(args){if(args.action==='stop')return stop();if(args.action==='status')return status().desired?selfTest(true):status();const reply=controller.configure(args);if(reply.code)return reply;if(args.drain)return drain(newestEvent());if(!reply.desired||!args.selfTest)return reply;return selfTest();}
  };
  root.__CONNECTOR_CAPTURE__=controller;root.addEventListener?.('pagehide',dispose,true);
  if (hooks.length && root.document?.readyState === 'loading') {
    startup.open = true;
    startup.timer = setTimeout(closeStartup, STARTUP_MS);
    ensureInstalled();
  }
  return controller;
})
