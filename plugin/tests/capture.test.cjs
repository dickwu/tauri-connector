const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const v8 = require('node:v8');
const { spawnSync } = require('node:child_process');
const sourceFile = path.join(__dirname, '../src/capture/page.js');
const SELF_TEST = 'plugin:connector|capture_self_test', TELEMETRY = 'plugin:connector|push_capture_events';
// What Tauri 2.13 defines in a page (scripts/core.js, ipc.js, ipc-protocol.js) and wry's frozen
// `ipc`, in front of a backend `answer(command, payload)`. A backend that throws at once stands
// for a request that cannot even be sent, and `{notJson: true}` for `ipc::Response::new` with a text.
function tauriPage(answer, blocked = () => false, pattern = 'brownfield') {
  const root = {}, internals = {}, callbacks = new Map(), requests = [], sealed = [];
  let nextId = 1, protocolFailed = false;
  const define = (key, value) => Object.defineProperty(internals, key, {value});
  const register = callback => {
    const id = nextId++;
    callbacks.set(id, data => { callbacks.delete(id); callback(data); });
    return id;
  };
  const response = (status, value) => {
    const binary = ArrayBuffer.isView(value), copy = binary ? value.slice().buffer : JSON.parse(JSON.stringify(value ?? null));
    const headers = new Headers({'Tauri-Response': status, 'content-type': binary ? 'application/octet-stream' : 'application/json'});
    return {ok: true, status: 200, headers, json: async () => value?.notJson ? JSON.parse('plain text') : copy, arrayBuffer: async () => copy};
  };
  // The isolation frame (tauri-utils, src/pattern/isolation.js) encrypts each call and hands it
  // back. One whose arguments all have names of its own messages it drops, as encrypted already.
  const isolate = message => {
    const names = Object.keys(message.payload || {});
    if (names.length && names.every(name => ['nonce', 'payload', 'contentType'].includes(name))) return;
    setImmediate(() => internals.postMessage({...message, payload: {nonce: [0], payload: [sealed.push(message.payload) - 1], contentType: 'application/json'}}));
  };
  const opened = payload => pattern === 'isolation' ? sealed[payload.payload[0]] : payload;
  function send(message) {
    const {cmd, callback, error, payload, options} = message;
    if (protocolFailed) return root.ipc.postMessage(JSON.stringify({cmd, callback, error, options: {...options, customProtocolIpcBlocked: true}, payload, __TAURI_INVOKE_KEY__: 'invoke-key'}));
    const binary = payload instanceof ArrayBuffer || ArrayBuffer.isView(payload) || Array.isArray(payload);
    const headers = new Headers(options?.headers || {});
    headers.set('Content-Type', binary ? 'application/octet-stream' : 'application/json');
    headers.set('Tauri-Callback', callback);
    headers.set('Tauri-Error', error);
    headers.set('Tauri-Invoke-Key', 'invoke-key');
    root.fetch('ipc://localhost/' + encodeURIComponent(cmd), {method: 'POST', body: binary ? payload : JSON.stringify(payload), headers})
      .then(async reply => [reply.headers.get('Tauri-Response') === 'ok' ? callback : error, await (reply.headers.get('content-type') === 'application/json' ? reply.json() : reply.arrayBuffer())])
      .then(([id, data]) => internals.runCallback(id, data), () => { protocolFailed = true; send(message); });
  }
  define('metadata', {currentWindow: {label: 'main'}, currentWebview: {label: 'main'}});
  define('__TAURI_PATTERN__', Object.freeze({pattern}));
  define('callbacks', callbacks);
  define('runCallback', (id, data) => callbacks.get(id)?.(data));
  define('postMessage', send);
  define('ipc', Object.freeze(message => pattern === 'isolation' ? isolate(message) : internals.postMessage(message)));
  define('invoke', (cmd, payload = {}, options) => new Promise((resolve, reject) => {
    const callback = register(value => { resolve(value); callbacks.delete(error); });
    const error = register(reason => { reject(reason); callbacks.delete(callback); });
    internals.ipc({cmd, callback, error, payload, options});
  }));
  Object.defineProperty(root, '__TAURI_INTERNALS__', {value: internals});
  root.fetch = function(url, init) {
    const command = decodeURIComponent(String(url).split('/').at(-1)), {body, headers} = init || {};
    requests.push({url, command, headers});
    if (blocked(command)) return Promise.reject(new TypeError('Load failed'));
    return Promise.resolve(answer(command, opened(typeof body === 'string' ? JSON.parse(body) : body))).then(value => response('ok', value), reason => response('error', reason));
  };
  root.ipc = Object.freeze({postMessage(text) {
    const {cmd, callback, error, payload} = JSON.parse(text);
    requests.push({command: cmd, posted: true});
    Promise.resolve().then(() => answer(cmd, opened(payload))).then(value => value?.notJson || internals.runCallback(callback, value ?? null), reason => internals.runCallback(error, reason));
  }});
  return {root, requests, callbacks};
}
// The host cannot parse a message with half a character in it, and refuses all of it.
function hasHalfCharacter(message) {
  let found = false;
  JSON.stringify(message, (key, value) => { found ||= /\p{Surrogate}/u.test(key) || typeof value === 'string' && /\p{Surrogate}/u.test(value); return value; });
  return found;
}
// `invoke` is the backend, and with `form: 'writable'` the page's own `invoke` as well: that is
// how a host other than Tauri 2 defines it. `transport` answers the reports.
const accepted = {accepted: true, continueCapture: true, continueMonitor: true};
function load(invoke, {form = 'writable', transport = () => Promise.resolve(accepted), blocked, pattern, readyState} = {}) {
  const packets = [], commands = []; const scheduled = new Map();let timerId=0,clockMs=0;
  const schedule=(fn,ms=0)=>{const id=++timerId;scheduled.set(id,{fn,due:clockMs+ms});return id;};
  // A turn of the event loop settles the promises between two timers.
  const turn=()=>new Promise(resolve=>setImmediate(resolve));
  const flush=async()=>{for(let iterations=0;;iterations++){await turn();const task=[...scheduled].filter(([,v])=>v.due<=clockMs).sort(([,a],[,b])=>a.due-b.due)[0];if(!task)return;if(iterations>5000)throw Error('timer loop');scheduled.delete(task[0]);await task[1].fn();}};
  const receive = payload => {
    if (hasHalfCharacter(payload)) return Promise.reject('lone leading surrogate in hex escape');
    packets.push(payload);
    return transport(payload);
  };
  const backend = function(command, args) {
    if (command === TELEMETRY) return receive(args.payload);
    commands.push(command);
    return invoke.apply(this, arguments);
  };
  const page = form === 'tauri' ? tauriPage(backend, blocked, pattern) : {root: {__TAURI_INTERNALS__: {invoke: backend, metadata:{currentWindow:{label:'main'}}}}};
  const {root} = page, [object, key] = form === 'tauri' ? [root, 'fetch'] : [root.__TAURI_INTERNALS__, 'invoke'], original = object[key];
  Object.assign(root, {__CONNECTOR_BOOTSTRAP__: {pageEpoch:'page-1'}, document: {readyState}, addEventListener(){}, removeEventListener(){}});
  const factory = vm.runInNewContext(fs.readFileSync(sourceFile,'utf8'), {TextEncoder, Headers, Uint8Array, ArrayBuffer, Map, Set, Error, Promise, performance:{now:()=>clockMs}, crypto:require('node:crypto').webcrypto, setTimeout:schedule, clearTimeout(id){scheduled.delete(id)}, console});
  // Tauri's own transport carries the telemetry where there is one.
  const controller = form === 'tauri' ? factory(root) : factory(root, receive);
  return {...page,controller,packets,commands,flush,turn,advance:async ms=>{clockMs+=ms;await flush();},timerCount:()=>scheduled.size,
    invoke:(...args)=>root.__TAURI_INTERNALS__.invoke(...args),
    // The property that the script wraps in this form.
    hook:{object,key,original,installed:()=>object[key]!==original},
    events:()=>packets.flatMap(packet=>packet.events||[]),calls:()=>packets.flatMap(packet=>packet.monitor?.calls||[])};
}
const capturing = {windowId:'main', context:{windowId:'main',pageEpoch:'page-1'},sourceId:'source-1',enabled:true,resultPolicy:'preview',argumentPolicy:'preview',allowedCommands:['business'],allowedPaths:['id','value','nested.safe']};
function setup(invoke, options = {}) {
  const s = load(invoke, options);
  s.controller.configure({...capturing, ...options});
  return s;
}
// Tauri 2 defines `invoke` as read-only, so its transport is observed instead.
function both(name, body) {
  for (const form of ['writable', 'tauri']) test(`${name} (${form} invoke)`, () => body((invoke, options) => setup(invoke, {form, ...options}), form === 'tauri'));
}
test('UP-T081/082/084 one pair preserves this, all arguments and resolved object',async()=>{
 const result={id:7};let called=0;let receiver;let actual;
 const s=setup(function(){called++;receiver=this;actual=[...arguments];return Promise.resolve(result);});
 const own={invoke:s.root.__TAURI_INTERNALS__.invoke};const options={headers:{custom:'yes'}};
 assert.equal(await own.invoke('business',{value:1},options,42),result);assert.equal(called,1);assert.equal(receiver,own);assert.equal(actual[2],options);assert.equal(actual[3],42);
 await s.flush();const events=s.events();assert.deepEqual(events.map(x=>x.phase),['started','succeeded']);assert.equal(events[0].invocationId,events[1].invocationId);
});
test('UP-T081/082/084 a call through Tauri 2 keeps its arguments, headers and result',async()=>{
 let actual;const s=setup((command,args)=>{actual=args;return {id:7};},{form:'tauri'});
 assert.deepEqual(await s.invoke('business',{value:1},{headers:{custom:'yes'}}),{id:7});assert.deepEqual(s.commands,['business']);assert.deepEqual(actual,{value:1});assert.equal(s.requests[0].headers.get('custom'),'yes');assert.equal(s.callbacks.size,0);
 await s.flush();const events=s.events();assert.deepEqual(events.map(x=>x.phase),['started','succeeded']);assert.equal(events[0].invocationId,events[1].invocationId);assert.deepEqual({...events[1].resultPreview},{id:7});assert.ok(!JSON.stringify(s.packets).includes('invoke-key'));
});
// Tauri's `invoke` turns every exception into a rejection.
both('UP-T083 a call that cannot be sent fails with the original exception',async(setup,tauri)=>{
 const failure={code:'original'};const s=setup(()=>{throw failure;});
 if(tauri)await assert.rejects(s.invoke('business'),e=>e===failure);else assert.throws(()=>s.invoke('business'),e=>e===failure);
 await s.flush();assert.deepEqual(s.events().map(e=>e.phase),['started','failed']);
});
both('UP-T084 rejection reason survives telemetry',async(setup,tauri)=>{
 const failure={secret:'never-send'};const s=setup(()=>Promise.reject(failure));await assert.rejects(s.invoke('business'),e=>tauri?(assert.deepEqual(e,failure),true):e===failure);await s.flush();assert.equal(s.events()[1].phase,'failed');assert.ok(!JSON.stringify(s.packets).includes('never-send'));
});
both('UP-T085 ignored rejection remains unhandled',(_setup,tauri)=>{
 const page=tauri?`(${tauriPage})(()=>Promise.reject('expected')).root`:`{__TAURI_INTERNALS__:{invoke:()=>Promise.reject('expected'),metadata:{currentWindow:{label:'main'}}}}`;
 const script=`const fs=require('node:fs');const vm=require('node:vm'); const r=${page};Object.assign(r,{__CONNECTOR_BOOTSTRAP__:{pageEpoch:'p'},addEventListener(){},removeEventListener(){}});const install=vm.runInThisContext(fs.readFileSync(${JSON.stringify(sourceFile)},'utf8'));install(r,()=>{}).configure({windowId:'main',context:{pageEpoch:'p'},enabled:true,sourceId:'s'});process.on('unhandledRejection',r=>{if(r==='expected')process.exit(0);process.exit(2)});r.__TAURI_INTERNALS__.invoke('business');setTimeout(()=>process.exit(3),100);`;
 const child=spawnSync(process.execPath,['-e',script],{encoding:'utf8'});assert.equal(child.status,0,child.stderr);
});
test('UP-T086 serialization never calls getters/toJSON or fails business',async()=>{
 let touched=0;const result={id:1,big:1n};Object.defineProperty(result,'getter',{enumerable:true,get(){touched++;throw Error('no')}});result.toJSON=()=>{touched++;throw Error('no')};result.self=result;
 const s=setup(()=>Promise.resolve(result));assert.equal(await s.invoke('business'),result);await s.flush();assert.equal(touched,0);
});
test('UP-T086 Tauri 2 arguments are serialized once, by Tauri',async()=>{
 let serialized=0;const s=setup(()=>1,{form:'tauri'});await s.invoke('business',{toJSON(){serialized++;return {id:1};}});await s.flush();assert.equal(serialized,1);assert.deepEqual({...s.events()[0].argsPreview},{id:1});
});
both('UP-T087 binary and streams summarized without consuming data',async(setup,tauri)=>{
 if(!tauri){let read=0;const stream={getReader(){read++;throw Error('no')}};const s=setup(()=>Promise.resolve(stream));assert.equal(await s.invoke('business'),stream);await s.flush();assert.equal(read,0);}
 const b=setup(()=>Promise.resolve(new Uint8Array(128)));assert.equal((await b.invoke('business')).byteLength,128);await b.flush();assert.equal(b.events()[1].resultPreview.byteLength,128);
});
both('UP-T088/089 sensitive keys removed before transport and UTF8 bounded',async setup=>{
 const s=setup(()=>Promise.resolve({id:'🙂'.repeat(10000),token:'never-send',nested:{safe:'safe',password:'never-send'},headers:{x:'never-send'}}));await s.invoke('business',{password:'never-send'});await s.flush();const encoded=JSON.stringify(s.packets);assert.ok(!encoded.includes('never-send'));for(const e of s.events()){assert.ok(Buffer.byteLength(JSON.stringify(e))<=16384);if(e.resultPreview)assert.ok(Buffer.byteLength(JSON.stringify(e.resultPreview))<=4096);}assert.equal(s.events().length,2);
});
both('UP-T090 saturated telemetry queue leaves calls successful and counts drops',async setup=>{
 const s=setup(()=>23);const calls=Array.from({length:1200},()=>s.invoke('business'));assert.ok(s.controller.status().droppedEvents>0);assert.ok((await Promise.all(calls)).every(value=>value===23));await s.flush();const delivered=s.events().length,dropped=s.controller.status().droppedEvents;assert.equal(delivered+dropped,2400);
});
both('UP-T096 cleanup never overwrites a later wrapper',setup=>{
 const {controller,hook:{object,key}}=setup(()=>1);const ours=object[key];const later=function(){return ours.apply(this,arguments)};object[key]=later;controller.dispose();assert.equal(object[key],later);
});
both('UP-T081 exact connector namespace excluded, similarly named business retained',async setup=>{
 const s=setup(()=>1,{allowedCommands:[]});await s.invoke('plugin:connector|push_logs',{});await s.invoke('business_connector_report');await s.flush();assert.equal(s.events().length,2);assert.equal(s.events()[0].command,'business_connector_report');
});
both('UP-T097 controlled readiness self-test uses only connector namespace',async setup=>{
 const s=setup(()=>1);
 const r=await s.controller.selfTest();assert.equal(r.selfTest,'roundtrip_confirmed');assert.deepEqual(s.commands,[]);await s.flush();assert.deepEqual(plain(s.packets),[{sourceId:'source-1',events:[],droppedEvents:0}]);
});
both('UP-T096 stopped owned hook is taken out and monitoring puts it back',async setup=>{
 const s=setup(()=>1);assert.ok(s.hook.installed());s.controller.stop();assert.ok(!s.hook.installed());assert.equal((await s.controller.monitor('log')).applied,true);assert.ok(s.hook.installed());assert.equal(s.root.__CONNECTOR_IPC_MONITOR__,true);
 await s.controller.monitor(null);assert.ok(!s.hook.installed());assert.equal(s.root.__CONNECTOR_IPC_MONITOR__,false);
});
both('UP-T081 module and global forwarding paths produce one pair each',async setup=>{
 const s=setup(()=>Promise.resolve(1));const moduleInvoke=(...args)=>s.root.__TAURI_INTERNALS__.invoke(...args);s.root.__TAURI__={core:{invoke:moduleInvoke}};
 await moduleInvoke('business');await s.root.__TAURI__.core.invoke('business');await s.flush();assert.equal(s.events().length,4);
});
both('UP-T087 typed array overridden getter is never touched',async(setup,tauri)=>{
 let read=0;const bytes=new Uint8Array(128);Object.defineProperty(bytes,'byteLength',{get(){read++;throw Error('forbidden')}});
 const s=setup(()=>Promise.resolve(tauri?1:bytes));assert.equal(await s.invoke('business',bytes),tauri?1:bytes);await s.flush();assert.equal(read,0);assert.equal(s.events().length,2);
});
both('UP-T093 stop never cancels the business promise or reports a terminal event',async setup=>{
 let resolve;const original=new Promise(r=>resolve=r);const s=setup(()=>original);
 const observed=s.invoke('business');s.controller.stop();resolve({id:1});assert.deepEqual(await observed,{id:1});await s.flush();assert.deepEqual(s.events().map(e=>e.phase),['started']);
});
both('UP-T091/093 stop barrier delivers already queued evidence before acknowledgement',async setup=>{
 const s=setup(()=>7);await s.invoke('business');s.controller.stop();const result=await s.controller.drain();assert.equal(result.drainConfirmed,true);assert.equal(s.events().length,2);assert.equal(s.controller.status().queuedEvents,0);
});

both('UP-T102/107 host revocation acknowledgement releases owned hook and queue',async setup=>{
 const s=setup(()=>1,{transport:()=>Promise.resolve({continueCapture:false})});
 await s.invoke('business');await s.flush();assert.ok(!s.hook.installed());assert.equal(s.controller.status().applied,false);assert.equal(s.controller.status().queuedEvents,0);
});
function nativeSetup(timing={}) {
 const packets=[],requests=[],callbacks=new Map();let nextId=1;
 const root={__CONNECTOR_BOOTSTRAP__:{pageEpoch:'native-page'},addEventListener(){},removeEventListener(){}};
 const internals={callbacks,metadata:{currentWindow:{label:'main'}}};
 const originalFetch=function(url,options){requests.push({url,options});return Promise.resolve(new Response('{}'));};root.fetch=originalFetch;root.ipc={postMessage:data=>{requests.push({postMessage:data});}};
 Object.defineProperty(internals,'invoke',{value:function(command,args,options){return new Promise((resolve,reject)=>{const ok=nextId++,fail=nextId++;callbacks.set(ok,resolve);callbacks.set(fail,reject);const headers=new Headers(options?.headers);headers.set('Tauri-Callback',String(ok));headers.set('Tauri-Error',String(fail));headers.set('Tauri-Invoke-Key','native-secret-key');root.fetch('ipc://localhost/'+encodeURIComponent(command),{method:'POST',headers,body:JSON.stringify(args)});});}});
 Object.defineProperty(root,'__TAURI_INTERNALS__',{value:internals});
 const factory=vm.runInNewContext(fs.readFileSync(sourceFile,'utf8'),{TextEncoder,Uint8Array,ArrayBuffer,Map,Set,Error,Promise,performance:timing.performance||performance,Headers,URL,Response,crypto:require('node:crypto').webcrypto,setTimeout:timing.setTimeout||((fn,ms)=>{const t=setTimeout(fn,ms);t.unref?.();return t;}),clearTimeout:timing.clearTimeout||clearTimeout});
 const c=factory(root,p=>{packets.push(p);return Promise.resolve({continueCapture:true});});
 const ack=c.configure({windowId:'main',context:{pageEpoch:'native-page',windowId:'main'},sourceId:'native-source',enabled:true,resultPolicy:'preview',argumentPolicy:'preview',allowedCommands:['business'],allowedPaths:['id']});
 return {root,c,ack,packets,requests,callbacks,originalFetch};
}
test('UP-T081/082/084 readonly native invoke observed through transport and exact callbacks',async()=>{
 const s=nativeSetup();assert.equal(s.ack.applied,true);const original=s.root.__TAURI_INTERNALS__.invoke;
 const promise=original('business',{password:'never-send'},{headers:{custom:'preserved'}});const request=s.requests[0];assert.equal(request.options.headers.get('custom'),'preserved');const value={id:'result-id'};s.callbacks.get(Number(request.options.headers.get('Tauri-Callback')))(value);assert.equal(await promise,value);
 await s.c.drain();assert.equal(s.root.__TAURI_INTERNALS__.invoke,original);assert.deepEqual(s.packets.flatMap(p=>p.events).map(e=>e.phase),['started','succeeded']);assert.ok(!JSON.stringify(s.packets).includes('native-secret-key'));assert.ok(!JSON.stringify(s.packets).includes('never-send'));s.c.dispose();assert.equal(s.root.fetch,s.originalFetch);
});
test('UP-T084 native rejected callback preserves exact reason',async()=>{
 const s=nativeSetup();const promise=s.root.__TAURI_INTERNALS__.invoke('business',{});const reason={private:'reject-sentinel'};s.callbacks.get(Number(s.requests[0].options.headers.get('Tauri-Error')))(reason);await assert.rejects(promise,e=>e===reason);await s.c.drain();assert.equal(s.packets.flatMap(p=>p.events)[1].phase,'failed');s.c.dispose();
});

test('UP-T081/092 native fetch to postMessage fallback deduplicates callback pair',async()=>{
 const s=nativeSetup();const promise=s.root.__TAURI_INTERNALS__.invoke('business',{});const request=s.requests[0];
 const ok=Number(request.options.headers.get('Tauri-Callback')),bad=Number(request.options.headers.get('Tauri-Error'));const payload=JSON.stringify({cmd:'business',callback:ok,error:bad,payload:{password:'secret'},__TAURI_INVOKE_KEY__:'secret'});s.root.ipc.postMessage(payload);assert.equal(s.requests[1].postMessage,payload);s.callbacks.get(ok)(1);assert.equal(await promise,1);await s.c.drain();assert.equal(s.packets.flatMap(p=>p.events).length,2);s.c.dispose();
});
test('UP-T096 later callback wrappers survive capture cleanup',async()=>{
 const s=nativeSetup();const promise=s.root.__TAURI_INTERNALS__.invoke('business',{});const ok=Number(s.requests[0].options.headers.get('Tauri-Callback'));const ours=s.callbacks.get(ok);const later=function(){return ours.apply(this,arguments)};s.callbacks.set(ok,later);s.c.stop();assert.equal(s.callbacks.get(ok),later);s.callbacks.get(ok)(7);assert.equal(await promise,7);s.c.dispose();
});
test('UP-T085 readonly native callback path preserves unhandled rejection',()=>{
 const script=`const fs=require('node:fs'),vm=require('node:vm');const sourceFile=${JSON.stringify(sourceFile)};${nativeSetup.toString()};const s=nativeSetup();process.on('unhandledRejection',reason=>process.exit(reason==='expected'?0:2));s.root.__TAURI_INTERNALS__.invoke('business',{});s.callbacks.get(Number(s.requests[0].options.headers.get('Tauri-Error')))('expected');setTimeout(()=>process.exit(3),100);`;
 const child=spawnSync(process.execPath,['-e',script],{encoding:'utf8'});assert.equal(child.status,0,child.stderr);
});

test('UP-T093/107 page watchdog expires only its lease without polling or cancelling invoke',async()=>{
 let resolve;const business=new Promise(r=>resolve=r);const s=setup(()=>business,{sessions:[{captureSessionId:'a',remainingMs:10,resultPolicy:'preview',argumentPolicy:'preview'}]});
 const originalPromise=s.root.__TAURI_INTERNALS__.invoke('business');await s.flush();await s.advance(11);assert.equal(s.controller.status().applied,false);assert.equal(s.controller.status().status,'expired');assert.equal(s.timerCount(),0);resolve(9);assert.equal(await originalPromise,9);await s.flush();assert.equal(s.packets.flatMap(p=>p.events).length,1);
});
test('UP-T091/107 shared watchdog leaves later lease active and configure cannot refresh deadline',async()=>{
 const s=setup(()=>1,{sessions:[{captureSessionId:'a',remainingMs:10,resultPolicy:'preview',argumentPolicy:'preview'},{captureSessionId:'b',remainingMs:30,resultPolicy:'metadata',argumentPolicy:'metadata'}]});
 await s.advance(11);assert.equal(s.controller.status().applied,true);assert.equal(s.controller.status().activeSessions,1);
 s.controller.configure({windowId:'main',context:{pageEpoch:'page-1'},sourceId:'source-1',enabled:true,sessions:[{captureSessionId:'b',remainingMs:30000,resultPolicy:'metadata',argumentPolicy:'metadata'}]});
 await s.advance(20);assert.equal(s.controller.status().applied,false);assert.equal(s.timerCount(),0);
});
test('UP-T081/093/107 immutable transport watchdog restores callbacks and original business promise',async()=>{
 let now=0,id=0;const timers=new Map();const s=nativeSetup({performance:{now:()=>now},setTimeout:(fn,ms=0)=>{timers.set(++id,{fn,due:now+ms});return id;},clearTimeout:id=>timers.delete(id)});
 s.c.configure({windowId:'main',context:{pageEpoch:'native-page'},sourceId:'native-source',enabled:true,sessions:[{captureSessionId:'native',remainingMs:5,resultPolicy:'metadata',argumentPolicy:'metadata'}]});
 const original=s.root.__TAURI_INTERNALS__.invoke('business',{});const request=s.requests[0];now=6;for(const [id,t]of [...timers]){if(t.due<=now){timers.delete(id);t.fn();}}
 assert.equal(s.root.fetch,s.originalFetch);assert.equal(s.c.status().applied,false);s.callbacks.get(Number(request.options.headers.get('Tauri-Callback')))(7);assert.equal(await original,7);s.c.dispose();assert.equal(timers.size,0);
});

for (const nextSource of ['new-source', 'source-1']) {
  test(`UP-T091/107 late rejected batch cannot stop a newer session (${nextSource === 'source-1' ? 'same source' : 'new source'})`, async () => {
    let acknowledgeOldBatch;
    const s = setup(() => 1, {
      sessions: [{captureSessionId:'old-session',remainingMs:600000,resultPolicy:'metadata',argumentPolicy:'metadata'}],
      transport: () => new Promise(resolve => { acknowledgeOldBatch = resolve; })
    });
    try {
      s.root.__TAURI_INTERNALS__.invoke('business');
      await s.flush();
      assert.equal(s.packets.length,1);
      assert.equal(s.packets[0].sourceId,'source-1');
      s.controller.stop();
      s.controller.configure({
        windowId:'main',context:{windowId:'main',pageEpoch:'page-1'},sourceId:nextSource,enabled:true,
        sessions:[{captureSessionId:'new-session',remainingMs:600000,resultPolicy:'metadata',argumentPolicy:'metadata'}]
      });
      assert.equal(s.controller.status().applied,true);
      acknowledgeOldBatch({continueCapture:false});
      await Promise.resolve();await Promise.resolve();
      const state=s.controller.status();
      assert.equal(state.sourceId,nextSource);
      assert.equal(state.applied,true,'An old negative acknowledgement disabled the new session');
      assert.equal(state.activeSessions,1);
      assert.notEqual(s.root.__TAURI_INTERNALS__.invoke,s.root.__CONNECTOR_ORIG_INVOKE__,'New session lost its owned hook');
    } finally {s.controller.dispose();}
  });
}

for (const delegatesOurs of [false,true]) {
  test(`UP-T096/097 readiness observes current writable invoke path (${delegatesOurs?'peer delegates connector hook':'peer bypasses connector hook'})`,async()=>{
    const calls=[];
    const original=function(command){calls.push(command);return Promise.resolve(command===TELEMETRY?accepted:7);};
    const s=setup(original);
    const delegate=delegatesOurs?s.root.__TAURI_INTERNALS__.invoke:original;
    const later=function(){return delegate.apply(this,arguments);};
    s.root.__TAURI_INTERNALS__.invoke=later;
    s.controller.stop();
    try {
      const reply=await s.controller.dispatch({
        action:'configure',selfTest:true,windowId:'main',context:{windowId:'main',pageEpoch:'page-1'},
        sourceId:'current-path',enabled:true,
        sessions:[{captureSessionId:'current-path',remainingMs:600000,resultPolicy:'metadata',argumentPolicy:'metadata'}]
      });
      assert.equal(delegatesOurs?s.packets.length:calls.filter(command=>command===TELEMETRY).length,1,'Fixture must accept the report on the actual path');
      assert.equal(reply.applied,delegatesOurs,'Readiness must distinguish an observed connector hook from a mere answer');
      if(delegatesOurs)assert.equal(reply.selfTest,'roundtrip_confirmed');
      else assert.notEqual(reply.selfTest,'roundtrip_confirmed');
      assert.equal(s.root.__TAURI_INTERNALS__.invoke,later,'Readiness must not replace a later peer wrapper');
      assert.equal(await s.root.__TAURI_INTERNALS__.invoke('business'),7);
      await s.flush();
      const events=s.packets.flatMap(packet=>packet.events);
      assert.equal(events.length,delegatesOurs?2:0);
      assert.ok(events.every(event=>event.command==='business'),'Self-test namespace must remain absent from telemetry');
    }finally{s.controller.dispose();}
  });
}

for (const delegatesOurs of [false,true]) {
  test(`UP-T096/097 readiness observes immutable invoke current fetch path (${delegatesOurs?'peer delegates connector hook':'peer bypasses connector hook'})`,async()=>{
    const s=nativeSetup();
    const delegate=delegatesOurs?s.root.fetch:s.originalFetch;
    const later=function(url,options){
      const result=delegate.apply(this,arguments);
      if(decodeURIComponent(new URL(url).pathname.slice(1))===TELEMETRY) {
        queueMicrotask(()=>s.callbacks.get(Number(options.headers.get('Tauri-Callback')))(accepted));
      }
      return result;
    };
    s.root.fetch=later;
    s.c.stop();
    try {
      const reply=await s.c.dispatch({
        action:'configure',selfTest:true,windowId:'main',context:{windowId:'main',pageEpoch:'native-page'},
        sourceId:'current-native-path',enabled:true,
        sessions:[{captureSessionId:'current-native-path',remainingMs:600000,resultPolicy:'metadata',argumentPolicy:'metadata'}]
      });
      assert.equal(s.requests.length,1,'Fixture must answer the controlled native self-test');
      assert.equal(reply.applied,delegatesOurs,'Native readiness must prove the current fetch/callback path passed through the connector hook');
      if(delegatesOurs)assert.equal(reply.selfTest,'roundtrip_confirmed');
      else assert.notEqual(reply.selfTest,'roundtrip_confirmed');
      assert.equal(s.root.fetch,later,'Readiness must preserve the later fetch wrapper');
      const business=s.root.__TAURI_INTERNALS__.invoke('business',{});
      const request=s.requests.at(-1),value={id:'retained'};
      s.callbacks.get(Number(request.options.headers.get('Tauri-Callback')))(value);
      assert.equal(await business,value);
      await s.c.drain();
      const events=s.packets.flatMap(packet=>packet.events);
      assert.equal(events.length,delegatesOurs?2:0);
      assert.ok(events.every(event=>event.command==='business'),'Native self-test must not become invocation evidence');
    }finally{s.c.dispose();}
  });
}

for (const nextSource of ['new-source','source-1']) {
  test(`UP-T091/107 queued-before-reconfigure batches retain their old generation (${nextSource === 'source-1'?'same source':'new source'})`,async()=>{
    let sent=0;
    const s=setup(()=>1,{transport:()=>Promise.resolve({continueCapture:++sent>1})});
    try {
      s.root.__TAURI_INTERNALS__.invoke('old_business');
      assert.equal(s.packets.length,0,'Old events must still be queued when the configuration changes');
      s.controller.stop();
      s.controller.configure({
        windowId:'main',context:{windowId:'main',pageEpoch:'page-1'},sourceId:nextSource,enabled:true,
        sessions:[{captureSessionId:'new-session',remainingMs:600000,resultPolicy:'metadata',argumentPolicy:'metadata'}]
      });
      s.root.__TAURI_INTERNALS__.invoke('new_business');
      await s.flush();
      assert.equal(s.controller.status().applied,true);
      assert.equal(s.controller.status().activeSessions,1);
      assert.equal(s.packets.length,2,'Different enqueue generations must not share one batch');
      assert.deepEqual(s.packets.map(packet=>Array.from(packet.events,event=>event.command)),[
        ['old_business','old_business'],['new_business','new_business']
      ]);
      assert.deepEqual(s.packets.map(packet=>packet.sourceId),['source-1',nextSource]);
    }finally{s.controller.dispose();}
  });
}

// A backend that also answers the transport check.
const answering = answer => (command, args) => command === SELF_TEST ? args.nonce : answer(command, args);
const never = () => new Promise(() => {});
const later = () => new Promise(resolve => setImmediate(() => setImmediate(resolve)));
// Lets a check that gets no answer run into its time limit.
const soon = async (s, promise) => { await s.turn(); await s.advance(1500); return promise; };
const configure = {...capturing, action: 'configure', selfTest: true};
// Has the app replace the function that the hook wraps.
const bypass = ({hook: {object, key, original}}) => { object[key] = function() { return original.apply(this, arguments); }; };
// The same tests with the log of `ipc_monitor` running and no capture session.
// A test can set `s.answer` to have the host answer the reports in another way.
function bothLogged(name, answer, body, {transport = () => Promise.resolve(accepted)} = {}) {
  for (const form of ['writable', 'tauri']) test(`${name} (${form} invoke)`, async () => {
    const s = load(answering(answer), {form, transport: payload => (s.answer || transport)(payload)});
    s.reply = await s.controller.monitor('log-1');
    await body(s, form === 'tauri');
  });
}
const plain = value => JSON.parse(JSON.stringify(value));

bothLogged('the log gets the arguments, the outcome and the error text of each call', command => command === 'read_file' ? Promise.reject({code: 'ENOENT', path: '/tmp/a'}) : {private: 'result'}, async s => {
  assert.deepEqual(plain(s.reply), {applied: true, transport: s.reply.transport, startupCalls: 0, dropped: 0});
  await s.invoke('save_settings', {theme: 'dark', token: 'abc'});
  await assert.rejects(s.invoke('read_file', {path: '/tmp/a'}));
  await s.flush();
  const [saved, read] = plain(s.calls());
  assert.equal(s.calls().length, 2, 'a call that returns at once is one entry');
  assert.deepEqual([saved.command, saved.status, saved.args], ['save_settings', 'succeeded', '{"theme":"dark","token":"abc"}']);
  assert.ok(Number.isFinite(saved.durationMs) && Number.isFinite(saved.timestamp));
  assert.deepEqual([read.command, read.status, read.error], ['read_file', 'failed', '{"code":"ENOENT","path":"/tmp/a"}']);
  assert.ok(!JSON.stringify(s.packets).includes('"result"'), 'results are not part of the log');
  assert.ok(s.packets.every(packet => packet.monitor.token === 'log-1' && !packet.events));
});

bothLogged('a call that has not returned is reported as started, and completed later', command => command === 'slow' ? later() : never(), async s => {
  const slow = s.invoke('slow', {id: 1});
  s.invoke('stuck', {id: 2});
  // Without a delay, for a page that is about to go away.
  await s.flush();
  await slow;
  await s.flush();
  const calls = plain(s.calls());
  assert.deepEqual(calls.map(call => [call.command, call.status, call.args]), [['slow', 'started', '{"id":1}'], ['stuck', 'started', '{"id":2}'], ['slow', 'succeeded', undefined]]);
  assert.equal(calls[0].id, calls[2].id);
});

bothLogged('long arguments and errors are cut and say so', () => Promise.reject('e'.repeat(5000)), async s => {
  await assert.rejects(s.invoke('import', {text: 'a'.repeat(9000)}));
  await s.flush();
  const [call] = s.calls();
  assert.equal(call.args.length, 4096);
  assert.equal(call.argsLength, 9011);
  assert.equal(call.error.length, 1024);
  assert.equal(call.errorLength, 5000);
});

bothLogged('a cut through a character leaves a message the host can parse', () => Promise.reject('🙂'.repeat(1000)), async s => {
  await assert.rejects(s.invoke('import', {text: 'a'.repeat(4086) + '🙂'}));
  await assert.rejects(s.invoke('c'.repeat(255) + '🙂', {}));
  await s.flush();
  const [call, long] = s.calls();
  assert.equal(call.args.length, 4096);
  assert.ok(call.args.endsWith('\ufffd') && !/\p{Surrogate}/u.test(call.args + call.error));
  assert.equal(long.command, 'c'.repeat(255) + '\ufffd');
});

both('half a character in one call costs no other call its events', async setup => {
  const half = '\ud83d', s = setup(() => Promise.resolve({value: half + 'b'}));
  // In a value, in a name, and left by the cut of a long command.
  await Promise.all([s.invoke('business', {id: 'a' + half}), s.invoke('business', {[half]: 7}), s.invoke('c'.repeat(255) + '🙂', {}), s.invoke('business', {id: 'whole 🙂'})]);
  await s.flush();
  assert.equal(s.packets.length, 1, 'they share a message');
  const events = plain(s.events());
  assert.deepEqual(events.filter(event => event.phase === 'started').map(event => event.argsPreview), [{id: 'a\ufffd'}, {'\ufffd': 7}, null, {id: 'whole 🙂'}]);
  assert.deepEqual(events.filter(event => event.phase === 'succeeded').map(event => event.resultPreview), [{value: '\ufffdb'}, {value: '\ufffdb'}, null, {value: '\ufffdb'}]);
  assert.equal(s.controller.status().droppedEvents, 0);
});

bothLogged("the bridge's own replies are not the app's calls", () => null, async s => {
  s.controller.configure(capturing);
  for (const event of ['connector-eval-1', 'connector-evaluated', 'saved']) await s.invoke('plugin:event|emit', {event, payload: '{}'});
  await s.flush();
  assert.deepEqual(s.calls().map(call => JSON.parse(call.args).event), ['connector-evaluated', 'saved']);
  assert.equal(s.events().length, 4);
});

test('binary arguments are described, not copied', async () => {
  const s = load(answering(() => 1), {form: 'tauri'});
  await s.controller.monitor('log-1');
  await s.invoke('upload', new Uint8Array(4096));
  await s.flush();
  assert.deepEqual(plain(s.calls()[0].args), {type: 'binary', byteLength: 4096});
});

bothLogged('stopping delivers what was recorded and then takes the hook out', () => 1, async s => {
  await s.invoke('last', {});
  const reply = await s.controller.monitor(null);
  assert.deepEqual([reply.applied, reply.drainConfirmed], [false, true]);
  assert.deepEqual(s.calls().map(call => [call.command, call.status]), [['last', 'succeeded']]);
  assert.ok(!s.hook.installed());
  await s.invoke('later', {});
  await s.flush();
  assert.equal(s.calls().length, 1);
});

bothLogged('the host can end the log with its answer', () => 1, async s => {
  await s.invoke('refused', {});
  await s.flush();
  assert.ok(!s.hook.installed());
  assert.equal(s.root.__CONNECTOR_IPC_MONITOR__, false);
}, {transport: () => Promise.resolve({accepted: false, continueMonitor: false})});

bothLogged('a call of the stopped log is not reported to the next one', () => new Promise(resolve => setImmediate(resolve)), async s => {
  // A capture session keeps the call observed while no log is running.
  s.controller.configure(capturing);
  const pending = s.invoke('slow', {});
  await s.controller.monitor(null);
  await s.controller.monitor('log-2');
  await pending;
  await s.flush();
  assert.deepEqual(plain(s.packets).filter(packet => packet.monitor?.calls.length).map(packet => [packet.monitor.token, packet.monitor.calls.map(call => call.status)]), [['log-1', ['started']]]);
  assert.deepEqual(s.events().map(event => event.phase), ['started', 'succeeded']);
});

bothLogged('events and log entries share a message and neither holds back the other', () => 1, async s => {
  s.controller.configure({...capturing, resultPolicy: 'metadata', argumentPolicy: 'metadata'});
  await Promise.all(Array.from({length: 200}, () => s.invoke('business', {text: '\u0001'.repeat(5000)})));
  await s.flush();
  assert.equal(s.events().length, 400);
  assert.equal(s.calls().length, 200);
  assert.ok(s.packets.some(packet => packet.events && packet.monitor));
  for (const packet of s.packets) assert.ok(Buffer.byteLength(JSON.stringify(packet)) < 262144);
});

for (const peer of ['bypasses', 'refuses', 'blocks']) {
  const reason = {bypasses: 'hook_bypassed', refuses: 'self_test_refused', blocks: 'self_test_timeout'}[peer];
  both(`an app that ${peer} the check is reported as such by both`, async setup => {
    const s = setup(() => 1, {transport: () => peer === 'refuses' ? Promise.reject('connector.push_capture_events not allowed') : peer === 'blocks' ? never() : Promise.resolve(accepted)});
    if (peer === 'bypasses') bypass(s);
    const captured = await soon(s, s.controller.dispatch(configure));
    assert.deepEqual([captured.applied, captured.reason], [peer === 'blocks' ? null : false, reason]);
    if (peer === 'refuses') assert.match(captured.detail, /not allowed/);
    s.controller.stop();
    const logged = await soon(s, s.controller.monitor('log-1'));
    // A busy main thread answers late. The log only needs to know that its hook sees the calls.
    assert.deepEqual([logged.applied, logged.reason], peer === 'blocks' ? [true, undefined] : [false, reason]);
    assert.equal(s.root.__CONNECTOR_IPC_MONITOR__, peer === 'blocks');
  });
}

both('a start that the host does not accept has not worked', async setup => {
  const s = setup(() => 1, {transport: () => Promise.resolve({continueCapture: false, continueMonitor: false})});
  assert.equal((await s.controller.dispatch(configure)).applied, null);
  assert.deepEqual(plain(await s.controller.monitor('log-1')), {applied: false, transport: s.controller.status().transport, reason: 'superseded'});
  assert.equal(s.root.__CONNECTOR_IPC_MONITOR__, false);
});

test('calls sent with postMessage cannot be observed, and both say so', async () => {
  const s = load(answering(() => 1), {form: 'tauri', blocked: () => true});
  const logged = plain(await s.controller.monitor('log-1'));
  assert.deepEqual(logged, {applied: false, transport: 'post_message', reason: 'post_message'});
  assert.equal(s.root.__CONNECTOR_IPC_MONITOR__, false);
  assert.ok(!s.hook.installed());
  const captured = await s.controller.dispatch(configure);
  assert.deepEqual([captured.applied, captured.reason], [false, 'post_message']);
  const status = s.controller.status();
  assert.deepEqual([status.applied, status.reason, status.transport], [false, 'post_message', 'post_message']);
  assert.equal(await s.invoke('business', {}), 1);
  assert.deepEqual(plain(await s.controller.transport(500)), {transport: 'post_message', answer: 'confirmed'});
});

test('a page that falls back to postMessage while it is logged reports the loss', async () => {
  let blocked = false;
  const s = load(answering(() => 1), {form: 'tauri', blocked: () => blocked});
  assert.equal((await s.controller.monitor('log-1')).transport, 'custom_protocol');
  blocked = true;
  assert.equal(await s.invoke('business', {id: 1}), 1);
  await s.flush();
  assert.deepEqual(s.packets.map(packet => packet.monitor.lost).filter(Boolean), ['post_message']);
  assert.equal((await s.controller.checkLog('log-1')).reason, 'post_message');
  assert.deepEqual(s.calls().map(call => [call.command, call.status]), [['business', 'succeeded']], 'the call that was sent twice is one call');
  assert.equal(s.controller.status().monitoring, false);
  assert.equal(s.root.__CONNECTOR_IPC_MONITOR__, false);
});

bothLogged('what stops the observation later is found out by a check, which repairs nothing', () => 1, async s => {
  s.controller.configure(capturing);
  const ask = async () => {
    const replies = [];
    for (const check of [() => s.controller.checkLog('log-1'), () => s.controller.dispatch({action: 'status'})]) replies.push(await soon(s, check()));
    return replies.map(({applied, reason}) => [applied, reason]);
  };
  const both = reply => [reply, reply];
  assert.deepEqual(await ask(), both([true, undefined]));
  assert.equal((await s.controller.checkLog('log-0')).applied, null, 'this page keeps another log');
  s.answer = () => Promise.resolve({continueCapture: false, continueMonitor: false});
  assert.deepEqual(await ask(), both([null, 'superseded']), 'the host knows of neither');
  s.answer = never;
  assert.deepEqual(await ask(), both([null, 'self_test_timeout']), 'nobody knows');
  s.answer = () => Promise.reject('connector.push_capture_events not allowed');
  assert.deepEqual(await ask(), both([false, 'self_test_refused']));
  s.answer = null;
  bypass(s);
  const {object, key} = s.hook, replaced = object[key];
  await s.invoke('business', {});
  assert.deepEqual(await ask(), both([false, 'hook_bypassed']));
  assert.equal(object[key], replaced);
  assert.equal(s.calls().length + s.events().length, 0);
  assert.equal((await soon(s, s.controller.monitor(null))).reason, 'hook_bypassed', 'the last chance to say so');
  assert.deepEqual(plain(await s.controller.checkLog('log-1')), {applied: null, transport: s.controller.status().transport});
});

test('an answer that is not JSON hides all later calls, which a check finds out', async () => {
  const s = load(command => command === 'text' ? {notJson: true} : 1, {form: 'tauri'});
  s.controller.configure(capturing);
  assert.equal((await s.controller.monitor('log-1')).applied, true);
  s.invoke('text', {});
  await s.turn();
  assert.equal(await s.invoke('business', {}), 1);
  await s.flush();
  assert.deepEqual(s.calls().map(call => call.command), ['text']);
  for (const reply of [await s.controller.checkLog('log-1'), await s.controller.dispatch({action: 'status'})]) assert.deepEqual([reply.applied, reply.reason], [false, 'post_message']);
});

bothLogged('a check hands over what was recorded before it answers', never, async s => {
  s.controller.configure(capturing);
  s.invoke('business', {id: 1});
  await s.controller.checkLog('log-1');
  assert.deepEqual(s.calls().map(call => call.status), ['started']);
  s.invoke('business', {id: 2});
  await s.controller.dispatch({action: 'status'});
  assert.equal(s.events().length, 2);
  s.invoke('business', {id: 3});
  const {drainConfirmed} = await s.controller.dispatch({...configure, enabled: false, drain: true});
  assert.deepEqual([drainConfirmed, s.events().length], [true, 3]);
});

bothLogged('a check waits only for what was recorded before it', never, async s => {
  s.controller.configure(capturing);
  // A page that calls without a pause: whenever the host has taken a call, there is another.
  s.answer = async () => { await null; s.invoke('business', {}); return accepted; };
  s.invoke('business', {});
  const drain = {...capturing, action: 'configure', drain: true};
  for (const check of [() => s.controller.checkLog('log-1'), () => s.controller.dispatch({action: 'status'}), () => s.controller.dispatch(drain)]) {
    let reply = null;
    check().then(answer => { reply = answer; });
    for (let i = 0; i < 5; i++) await s.turn();
    assert.equal(reply?.applied, true, `${check} still waits`);
    assert.notEqual(reply.drainConfirmed, false);
  }
});

for (const [host, answer] of [['has not answered', never], ['refused', () => Promise.reject('busy')]]) {
  bothLogged(`how a call ended is told in full, although the host ${host} the report of its start`, later, async s => {
    s.controller.configure(capturing);
    s.answer = answer;
    const call = s.invoke('business', {id: 1});
    await s.flush();
    await call;
    // In WebKit, a page that goes away now sends nothing more.
    await s.flush();
    assert.deepEqual(plain(s.calls()).map(({status, args}) => [status, args]), [['started', '{"id":1}'], ['succeeded', '{"id":1}']]);
    assert.deepEqual(s.events().map(event => event.phase), ['started', 'succeeded']);
  });
}

// Whether a report has anything in it, unlike a check.
const filled = ({events, monitor}) => events?.length || monitor?.calls.length;
bothLogged('a check waits for all reports under way, whichever is answered first, and tells which failed', never, async s => {
  s.controller.configure(capturing);
  const drain = {...capturing, action: 'configure', drain: true};
  let failed = 0;
  for (const check of [() => s.controller.checkLog('log-1'), () => s.controller.dispatch({action: 'status'}), () => s.controller.dispatch(drain)]) for (const [first, second] of [[0, 1], [1, 0]]) {
    const reports = [];
    s.answer = payload => filled(payload) ? new Promise((resolve, reject) => reports.push({resolve, reject})) : Promise.resolve(accepted);
    const send = async id => { s.invoke('business', {id}); await s.flush(); };
    await send(1);
    await send(2);
    let reply = null;
    check().then(answer => { reply = answer; });
    await send(3);
    reports[first].resolve(accepted);
    await s.turn();
    assert.equal(reply, null, 'the other one is still under way');
    reports[second].reject('busy');
    await s.turn();
    assert.equal(reply?.applied, true, 'the newest one came after the check');
    assert.equal(reply.dropped ?? reply.droppedEvents, ++failed);
    reports[2].resolve(accepted);
    await s.turn();
  }
});

bothLogged('a report that is never answered leaves a reader in doubt and holds back nothing', never, async s => {
  s.controller.configure(capturing);
  s.answer = payload => filled(payload) ? never() : Promise.resolve(accepted);
  s.invoke('business', {id: 1});
  await s.flush();
  s.answer = null;
  s.invoke('business', {id: 2});
  await s.flush();
  assert.deepEqual([s.calls().length, s.events().length], [2, 2]);
  for (const check of [() => s.controller.checkLog('log-1'), () => s.controller.dispatch({action: 'status'})]) {
    const {applied, reason} = await soon(s, check());
    assert.deepEqual([applied, reason], [null, 'self_test_timeout']);
  }
  assert.equal((await soon(s, s.controller.dispatch(configure))).applied, true, 'one more session gets its calls');
});

test('checks at the same time wait for each other', async () => {
  // The isolation frame puts off both requests, so that each could be taken for the other's.
  const s = load(answering(() => 1), {form: 'tauri', pattern: 'isolation'});
  await s.controller.monitor('log-1');
  s.controller.configure(capturing);
  const {fetch} = s.root;
  const replies = await Promise.all([s.controller.checkLog('log-1'), s.controller.dispatch({action: 'status'}), s.controller.transport(500)]);
  assert.deepEqual(replies.map(({applied, answer, reason}) => applied ?? answer ?? reason), [true, true, 'confirmed']);
  assert.equal(s.root.fetch, fetch);
});

test("Tauri's isolation pattern lets the connector's calls through", async () => {
  const s = load(answering(() => 7), {form: 'tauri', pattern: 'isolation'});
  assert.equal((await soon(s, s.controller.monitor('log-1'))).applied, true);
  assert.equal((await soon(s, s.controller.dispatch(configure))).selfTest, 'roundtrip_confirmed');
  assert.equal(await s.invoke('business', {id: 1}), 7);
  await s.flush();
  assert.deepEqual(plain(s.calls()).map(({command, status, args}) => [command, status, args]), [['business', 'succeeded', {type: 'encrypted'}]]);
  assert.equal(s.events().length, 2);
  assert.equal((await soon(s, s.controller.transport(500))).answer, 'confirmed');
});

bothLogged('calls in a report that the host refuses are counted', () => 1, async s => {
  s.controller.configure(capturing);
  s.answer = () => Promise.reject('busy');
  await Promise.all([s.invoke('business', {}), s.invoke('business', {})]);
  await s.flush();
  s.answer = null;
  await s.invoke('business', {});
  await s.flush();
  assert.equal(s.packets.at(-1).monitor.dropped, 2);
  assert.equal(s.packets.at(-1).droppedEvents, 4);
  assert.equal((await s.controller.monitor('log-1')).dropped, 2, 'the same log goes on');
  assert.equal((await s.controller.monitor(null)).dropped, 2);
  assert.equal((await s.controller.monitor(null)).dropped, 0, 'they were counted');
});

bothLogged('what was lost before is not charged to the next session or log', () => 1, async s => {
  s.controller.configure(capturing);
  const lost = () => [s.controller.status().droppedEvents, s.packets.at(-1).monitor.dropped];
  s.answer = () => Promise.reject('busy');
  await s.invoke('business', {});
  await s.flush();
  s.answer = null;
  await s.controller.checkLog('log-1');
  assert.deepEqual(lost(), [2, 1]);
  // The next message is still on its way when they begin, and is refused then.
  let refuse;
  s.answer = ({events}) => events ? new Promise((_, reject) => { refuse = reject; }) : Promise.resolve(accepted);
  await s.invoke('business', {});
  await s.flush();
  s.controller.configure({...capturing, sourceId: 'source-2'});
  assert.equal((await s.controller.monitor('log-2')).dropped, 0);
  refuse('busy');
  await s.turn();
  await s.controller.checkLog('log-2');
  assert.deepEqual(lost(), [0, 0]);
});

test("a session that gets the calls of the page's start is told what was lost of them", async () => {
  const s = load(() => 1, {readyState: 'loading'});
  await s.invoke('business', {cannotBeSerialized: 1n});
  s.controller.configure({...capturing, startup: true});
  assert.equal(s.controller.status().droppedEvents, 1);
  s.controller.configure({...capturing, sourceId: 'source-2'});
  assert.equal(s.controller.status().droppedEvents, 0);
});

// So many reports can be under way.
for (const waiting of [0, 2]) {
  let end;
  bothLogged(`stopping tells that a slow host did not take four messages and ${waiting} calls after them`, command => command === 'slow' ? new Promise(resolve => { end = resolve; }) : 1, async s => {
    s.answer = payload => filled(payload) ? never() : Promise.resolve(accepted);
    const slow = s.invoke('slow', {});
    await s.flush();
    for (let i = 0; i < 3; i++) {
      await s.invoke('sent', {});
      await s.flush();
    }
    end();
    await Promise.all([slow, ...Array.from({length: waiting}, () => s.invoke('waiting', {}))]);
    const stopping = s.controller.monitor(null);
    await soon(s, null);
    const reply = await soon(s, stopping);
    assert.equal(s.calls().length, 4);
    assert.deepEqual([reply.drainConfirmed, reply.dropped, reply.reason], [false, waiting, 'self_test_timeout'], 'the slow call is there, without its end');
  });
}

test("an app's wrapper may pass the headers on as a plain object", async () => {
  const s = load(() => 1, {form: 'tauri'});
  assert.equal((await s.controller.monitor('log-1')).applied, true);
  const {fetch} = s.root;
  s.root.fetch = (url, init) => fetch(url, {...init, headers: Object.fromEntries(init.headers)});
  await s.invoke('business', {id: 1});
  await s.flush();
  assert.deepEqual(s.calls().map(call => [call.command, call.args]), [['business', '{"id":1}']]);
  assert.equal((await s.controller.checkLog('log-1')).applied, true);
});

test('an app that makes a call for every request causes no report by our own', async () => {
  const s = load(answering(() => 1), {form: 'tauri'});
  await s.controller.monitor('log-1');
  s.controller.configure(capturing);
  // It leaves out only the call it makes, or it would never end.
  const {fetch} = s.root;
  let audits = 0;
  s.root.fetch = (url, init) => {
    if (!url.endsWith('audit') && audits++ < 1000) s.invoke('audit', {url});
    return fetch(url, init);
  };
  await s.invoke('business', {});
  await s.flush();
  assert.equal((await s.controller.checkLog('log-1')).applied, true);
  assert.deepEqual(s.calls().map(call => call.command), ['audit', 'business'], 'what it makes for its own call is recorded');
  assert.equal(s.events().length, 4);
  assert.ok(audits < 10, `${audits} calls`);
});

test('a page that has something new to tell with each report can be left', async () => {
  let more = 0;
  const s = load(() => 1, {transport: ({monitor}) => { if (monitor.calls.length && more++ < 1000) s.invoke('business', {}); return Promise.resolve(accepted); }});
  await s.controller.monitor('log-1');
  s.invoke('business', {});
  s.controller.dispose();
  assert.equal(s.calls().length, 1);
  assert.equal(more, 1);
});

test('requests that are not IPC pass through untouched', async () => {
  const s = load(answering(() => 1), {form: 'tauri'}), seen = [];
  s.controller.stop();
  s.root.fetch = function(...args) { seen.push(args); return Promise.resolve('reply'); };
  s.controller.configure(capturing);
  const init = {method: 'POST'}, throwing = {get url() { throw Error('no'); }};
  for (const input of ['/api/data', 'data.json?x=ipc://localhost/business', 'https://example.test/ipc', new URL('https://example.test/'), undefined, throwing]) {
    assert.equal(await s.root.fetch(input, init), 'reply');
    assert.equal(seen.at(-1)[0], input);
    assert.equal(seen.at(-1)[1], init);
  }
  await s.root.fetch('ipc://localhost/business');
  await s.root.fetch('http://ipc.localhost/%E0%A4%A', init);
  await s.flush();
  assert.deepEqual([s.controller.status().droppedEvents, s.packets.length], [0, 0]);
});

test('Windows and Android address the same commands over http', async () => {
  const s = load(answering(() => 1), {form: 'tauri'}), {fetch} = s.root;
  s.controller.stop();
  s.root.fetch = (url, init) => fetch(url.replace('http://ipc.localhost/', 'ipc://localhost/'), init);
  s.controller.configure(capturing);
  const page = s.root.fetch;
  s.root.fetch = (url, init) => page(url.replace('ipc://localhost/', 'http://ipc.localhost/'), init);
  await s.invoke('plugin:store|get', {});
  await s.flush();
  assert.deepEqual(s.events().map(event => event.command), ['plugin:store|get', 'plugin:store|get']);
});

bothLogged('marks that an app left on the function it patched stay readable', () => 1, async s => {
  await s.controller.monitor(null);
  const {object, key, original} = s.hook;
  object[key] = Object.assign(function() { return original.apply(this, arguments); }, {patchedBy: 'app'});
  await s.controller.monitor('log-2');
  assert.ok(Object.hasOwn(object[key], '__connectorCaptureOwner'));
  assert.equal(object[key].patchedBy, 'app');
  await s.invoke('save', {});
  await s.flush();
  assert.equal(s.calls().length, 1);
});

bothLogged('a hook that the page threw away is put back by the next start', () => 1, async s => {
  const {object, key, original} = s.hook;
  object[key] = original;
  assert.equal((await s.controller.monitor('log-1')).applied, true);
  await s.invoke('business', {});
  await s.flush();
  assert.deepEqual(s.calls().map(call => call.command), ['business']);
});

const starting = {readyState: 'loading'};
for (const form of ['writable', 'tauri']) {
  test(`calls made while the page starts reach a log that starts later (${form} invoke)`, async () => {
    const s = load(answering(command => command === 'open' ? never() : command === 'bad' ? Promise.reject('no') : 1), {form, ...starting});
    await s.invoke('first', {id: 1});
    await assert.rejects(s.invoke('bad', {}));
    s.invoke('open', {id: 3});
    await s.flush();
    assert.equal(s.packets.length, 0, 'nothing is sent before anybody asks');
    const reply = await s.controller.monitor('log-1');
    assert.equal(reply.startupCalls, 3);
    await s.invoke('live', {});
    await s.flush();
    assert.deepEqual(plain(s.calls()).map(({command, status, args, error, startup}) => [command, status, args, error, startup]), [
      ['first', 'succeeded', '{"id":1}', undefined, true], ['bad', 'failed', '{}', 'no', true], ['open', 'started', '{"id":3}', undefined, true], ['live', 'succeeded', '{}', undefined, undefined]
    ]);
    await s.controller.monitor(null);
    assert.equal((await s.controller.monitor('log-2')).startupCalls, 0, 'the log on disk has them already');
  });

  test(`a session gets the calls of the page's start only when asked (${form} invoke)`, async () => {
    for (const startup of [false, true]) {
      const s = load(answering(() => 1), {form, ...starting});
      await s.invoke('business', {id: 'early'});
      s.controller.configure({...capturing, startup});
      await s.invoke('business', {id: 'live'});
      await s.flush();
      const events = plain(s.events());
      assert.deepEqual(events.map(event => [event.phase, event.startup]), [...startup ? [['started', true], ['succeeded', true]] : [], ['started', undefined], ['succeeded', undefined]]);
      if (startup) assert.equal(events[0].argsPreview, null, 'no policy allowed a preview when the call was made');
      assert.deepEqual(events.map(event => event.sourceSequence), events.map((_, index) => index + 1));
    }
  });

  test(`what is kept while the page starts is bounded (${form} invoke)`, async () => {
    const many = load(() => 1, {form, ...starting});
    for (let i = 0; i < 250; i++) await many.invoke('business', {i, text: 'x'.repeat(10000)});
    const status = () => plain(many.controller.status());
    assert.deepEqual([status().startupCalls, status().droppedEvents], [200, 0]);
    assert.deepEqual(plain(await many.controller.monitor('log-1')), {applied: true, transport: status().transport, startupCalls: 200, dropped: 50});
    await many.flush();
    assert.equal(many.calls().length, 200);
    assert.equal(many.packets.at(-1).monitor.dropped, 50, 'the host is told how many are missing');
    await many.invoke('live', {});
    many.controller.configure({...capturing, startup: true});
    assert.equal(status().droppedEvents, 102, 'the start and the end of each call that no session saw');
    await many.controller.monitor(null);
    assert.equal((await many.controller.monitor('log-2')).dropped, 0, 'each is reported once');
    many.controller.configure({...capturing, startup: true});
    assert.equal(status().droppedEvents, 102);

    let finish;
    const quiet = load(answering(() => new Promise(resolve => { finish = resolve; })), {form, ...starting});
    const open = quiet.invoke('open', {});
    await quiet.advance(60000);
    assert.ok(!quiet.hook.installed());
    finish(5);
    assert.equal(await open, 5);
    assert.equal(quiet.timerCount(), 0);
    await quiet.controller.monitor('log-1');
    await quiet.flush();
    assert.deepEqual(quiet.calls().map(call => call.status), ['succeeded'], 'an open call is followed to its end');
  });

  test(`large arguments and errors are not kept in memory (${form} invoke)`, async () => {
    v8.setFlagsFromString('--expose-gc');
    const gc = vm.runInNewContext('gc'), size = 1 << 20;
    const used = () => { gc(); return process.memoryUsage().heapUsed; };
    const s = load(async (command, {i}) => { if (i % 2) throw String(i).padEnd(size, 'e'); }, {form, ...starting});
    const before = used();
    for (let i = 0; i < 60; i++) await s.invoke('import', {i, text: String(i).padEnd(size, 'x')}).catch(() => {});
    assert.equal(s.controller.status().startupCalls, 60);
    assert.ok(used() - before < 10 * size, `${used() - before} bytes`);
  });

  test(`a page that was already loaded is not observed until asked (${form} invoke)`, async () => {
    const s = load(answering(() => 1), {form, readyState: 'interactive'});
    assert.ok(!s.hook.installed());
    await s.invoke('unseen', {});
    assert.equal((await s.controller.monitor('log-1')).startupCalls, 0);
  });
}

bothLogged('what happened just before the page goes is still sent', never, async s => {
  s.controller.configure(capturing);
  // One message is still on its way, and the rest is more than another one holds.
  s.answer = never;
  s.invoke('navigate', {i: 0});
  await s.flush();
  for (let i = 1; i < 120; i++) s.invoke('navigate', {i});
  s.controller.dispose();
  assert.deepEqual(plain(s.calls()).map(call => [call.status, call.args]), Array.from({length: 120}, (_, i) => ['started', `{"i":${i}}`]));
  assert.equal(s.events().length, 120);
  assert.ok(!s.hook.installed());
  assert.equal(s.root.__CONNECTOR_CAPTURE__, undefined);
  assert.equal(s.root.__CONNECTOR_IPC_MONITOR__, false);
});

test('the transport check answers without leaving a hook behind', async () => {
  const s = load(answering(() => 1), {form: 'tauri'});
  assert.deepEqual(plain(await s.controller.transport(500)), {transport: 'custom_protocol', answer: 'confirmed'});
  assert.ok(!s.hook.installed());
  const busy = load(never, {form: 'tauri'}), check = busy.controller.transport(500);
  await busy.turn();
  await busy.advance(500);
  assert.deepEqual(plain(await check), {transport: 'custom_protocol', answer: 'timeout'});
});
