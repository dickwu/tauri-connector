const {test}=require('node:test');
const assert=require('node:assert/strict');
const fs=require('node:fs');
const vm=require('node:vm');
const crypto=require('node:crypto');
const bootstrap=()=>fs.readFileSync(require('node:path').join(__dirname,'../src/runtime/bootstrap.js'),'utf8');
// The page's time stands still until a test moves it on. With real timers a busy
// machine ends a quiet interval before the test has looked at it.
function page(subframe=false){
 const listeners=new Map(); const window={};window.top=subframe?{}:window;
 const document={readyState:'loading',visibilityState:'visible'};
 const timers=new Map();let now=0,last=0;
 const setTimeout=(fn,ms)=>{timers.set(++last,{fn,at:now+ms});return last};
 const context=vm.createContext({window,crypto,document,setTimeout,clearTimeout:id=>{timers.delete(id)},performance:{now:()=>now},console});
 const wait=async ms=>{
  const until=now+ms;
  for(;;) {
   const [id,timer]=[...timers].sort((a,b)=>a[1].at-b[1].at)[0]||[];
   if(!timer||timer.at>until)break;
   timers.delete(id);now=timer.at;timer.fn();await new Promise(setImmediate);
  }
  now=until;await new Promise(setImmediate);
 };
 window.addEventListener=(type,fn)=>{const list=listeners.get(type)||[];list.push(fn);listeners.set(type,list)};
 document.addEventListener=window.addEventListener;
 window.removeEventListener=(type,fn)=>listeners.set(type,(listeners.get(type)||[]).filter(x=>x!==fn));
 const run=()=>vm.runInContext(bootstrap(),context); const fire=(type,extra={})=>{const event={type,defaultPrevented:false,preventDefault(){this.defaultPrevented=true},stopImmediatePropagation(){this.stopped=true},...extra}; for(const fn of listeners.get(type)||[]){fn(event); if(event.stopped)break}return event};
 const hide=()=>{document.visibilityState='hidden';fire('visibilitychange')};
 const blur=()=>fire('blur',{target:window});
 return {window,run,fire,hide,blur,wait,listeners,context};
}
test('UP-T021 bootstrap rejects child frames',()=>{const p=page(true);p.run();assert.equal(p.window.__CONNECTOR_BOOTSTRAP__,undefined)});
test('UP-T012 UP-T013 same document bootstrap once, new document new epoch',()=>{const p=page();p.run();const first=p.window.__CONNECTOR_BOOTSTRAP__;p.run();assert.equal(first,p.window.__CONNECTOR_BOOTSTRAP__);const q=page();q.run();assert.notEqual(first.pageEpoch,q.window.__CONNECTOR_BOOTSTRAP__.pageEpoch)});
test('a page over plain HTTP has no crypto.randomUUID and gets its epochs all the same',()=>{
 const epochs=[1,2].flatMap(()=>{
  const p=page();p.context.crypto={};p.run();const b=p.window.__CONNECTOR_BOOTSTRAP__;const first=b.pageEpoch;
  p.fire('pagehide',{persisted:true});p.fire('pageshow',{persisted:true});return [first,b.pageEpoch];
 });
 for(const epoch of epochs)assert.ok(typeof epoch==='string'&&epoch);
 assert.equal(new Set(epochs).size,4,epochs.join(' '));
});
test('UP-PK008 early idle guard has no effects; active guard suppresses before handlers',()=>{const p=page();p.run();assert.equal(p.fire('click').defaultPrevented,false);const guard=p.window.__CONNECTOR_INPUT_GUARD__;let seen=false;guard.activate(e=>{seen=e.defaultPrevented});const event=p.fire('pointerdown');assert.equal(seen,true);assert.equal(event.stopped,true);assert.equal(guard.state().early,true)});
test('UP-PK011 UP-PK022 cleanup drains delayed click and then returns to idle',async()=>{const p=page();p.run();const guard=p.window.__CONNECTOR_INPUT_GUARD__;guard.activate(()=>{});const cleanup=guard.deactivate({drainMs:30});assert.equal(p.fire('dblclick').defaultPrevented,true);await p.wait(30);await cleanup;assert.equal(p.fire('click').defaultPrevented,false);assert.equal(guard.state().active,false)});
test('UP-T022 pagehide invalidates modules and bfcache restores a fresh epoch without sessions',()=>{const p=page();p.run();const b=p.window.__CONNECTOR_BOOTSTRAP__;const first=b.pageEpoch;let disposed=0;b.registerLifecycle(()=>disposed++);b.guard.activate(()=>{});p.fire('pagehide',{persisted:true});assert.equal(disposed,1);assert.equal(b.suspended,true);p.fire('pageshow',{persisted:true});assert.notEqual(first,b.pageEpoch);assert.equal(b.guard.state().active,false);assert.equal(b.suspended,false)});
test('UP-PK018 start refuses a held gesture, drain waits for release and a quiet interval',async()=>{
 const p=page();p.run();const g=p.window.__CONNECTOR_INPUT_GUARD__;
 p.fire('pointerdown',{pointerId:7});assert.throws(()=>g.activate(()=>{}),/gesture_in_progress/);
 p.fire('pointerup',{pointerId:7});g.activate(()=>{});p.fire('keydown',{key:'Escape'});
 let result;g.deactivate({drainMs:20}).then(value=>{result=value});
 await p.wait(30);assert.equal(result,undefined,'Escape is still down');
 p.fire('keyup',{key:'Escape'});await p.wait(10);p.fire('dblclick');
 await p.wait(19);assert.equal(result,undefined,'the click started the quiet interval again');
 await p.wait(1);assert.equal(result.confirmed,true);
});
test('UP-PK029 hover without a held gesture cannot starve cleanup',async()=>{
 const p=page();p.run();const g=p.window.__CONNECTOR_INPUT_GUARD__;g.activate(()=>{});
 let result;g.deactivate({drainMs:30}).then(value=>{result=value});
 for(let at=0;at<30;at+=5) {assert.equal(result,undefined);p.fire('pointermove',{buttons:0});await p.wait(5);}
 assert.equal(result.confirmed,true);
});
const installer=()=>fs.readFileSync(require('node:path').join(__dirname,'../src/runtime/installer.js'),'utf8');
function install(p,modules={workflow:async args=>({ok:true,data:args})}) {p.run();const b=p.window.__CONNECTOR_BOOTSTRAP__;const context={appId:'fixture',appInstanceId:'app',windowId:'main',windowInstanceId:'window',pageEpoch:b.pageEpoch,runtimeId:'runtime',runtimeVersion:'1',semanticVersion:'1',bundleHash:'hash'};const config={context,runtimeVersion:'1',semanticVersion:'1',bundleHash:'hash'};vm.runInContext(installer(),p.context)(config,modules);return p.window.__CONNECTOR_INSPECTION_RUNTIME__;}
const packet=(runtime,args={})=>({runtimeProtocolVersion:1,requestId:'request',expectedContext:runtime.context,module:'workflow',remainingMs:100,args});
test('UP-T015 ready-to-dispatch context race is rejected before handler',async()=>{const p=page();let calls=0;const r=install(p,{workflow:()=>{calls++}});const request=packet(r);request.expectedContext={...request.expectedContext,pageEpoch:'reloaded'};const result=await r.dispatch(request);assert.equal(result.dispatched,false);assert.equal(result.error.code,'stale_context');assert.equal(calls,0)});
test('UP-T016 helper name in business exception does not replay',async()=>{const p=page();let calls=0;const r=install(p,{workflow:()=>{calls++;throw new Error('runtime_missing helper broken')}});await assert.rejects(r.dispatch(packet(r)),/runtime_missing/);assert.equal(calls,1)});
test('UP-T023 dangerous strings and prototype keys remain data',async()=>{const p=page();const r=install(p);const args=JSON.parse('{"value":"` ${danger} \\n 中文 \\u2028 \\u2029", "__proto__":{"polluted":true}}');const result=await r.dispatch(packet(r,args));assert.equal(result.data.value,args.value);assert.equal(Object.prototype.polluted,undefined);assert.deepEqual(result.data.__proto__,args.__proto__)});
test('UP-T019 UP-T020 disposal prevents further dispatch and clears module resources',async()=>{const p=page();let active=1;const workflow=()=>{};workflow.dispose=()=>{active=0};workflow.activeObservers=()=>active;const r=install(p,{workflow});assert.equal(r.status().activeObservers,1);r.dispose();assert.equal(r.status().activeObservers,0);assert.equal((await r.dispatch(packet(r))).error.code,'stale_context')});
test('UP-T024 expired deadline and unknown module never enter handler',async()=>{const p=page();let calls=0;const r=install(p,{workflow:()=>calls++});const expired=packet(r);expired.remainingMs=0;assert.equal((await r.dispatch(expired)).error.code,'deadline_expired');const unknown=packet(r);unknown.module='__proto__';assert.equal((await r.dispatch(unknown)).error.code,'unsupported_module');assert.equal(calls,0)});
test('what outlived its caller is not begun any more but can still be ended, whatever clock the page fakes',async()=>{
 const p=page();const ran=[];const module=name=>({cmd})=>{ran.push(`${name} ${cmd}`)};
 const r=install(p,{workflow:module('workflow'),picker:module('picker')});
 const send=(command,expiresAtMs)=>{const [module,cmd]=command.split(' ');return r.dispatch({...packet(r,{cmd}),module,expiresAtMs})};
 const begins=['workflow prepare','workflow execute','workflow condition','workflow evidence','picker start'];
 const ends=['workflow cleanup','picker status','picker cancel','picker geometry','picker release'];
 for(const fake of ['0','1e15']) {
  vm.runInContext(`Date.now=()=>${fake}`,p.context);
  for(const command of begins)assert.equal((await send(command,Date.now()-1)).error.code,'deadline_expired',command);
  assert.deepEqual(ran.splice(0),[]);
  for(const command of begins)await send(command,Date.now()+60000);
  assert.deepEqual(ran.splice(0),begins);
  for(const command of ends)await send(command,Date.now()-1);
  assert.deepEqual(ran.splice(0),ends);
 }
});
test('UP-PK031 old operation context is not rebound to a new runtime',async()=>{const p=page();let calls=0;const r=install(p,{workflow:()=>calls++});const request=packet(r,{context:{...r.context,runtimeId:'old-runtime'}});assert.equal((await r.dispatch(request)).error.code,'stale_context');assert.equal(calls,0)});
test('UP-T001 legacy frontend runtime event array cannot collide with inspection dispatcher',()=>{const p=page();const events=[{kind:'fixture-existing-runtime-event'}];p.window.__CONNECTOR_RUNTIME__=events;const runtime=install(p);assert.equal(p.window.__CONNECTOR_RUNTIME__,events);assert.equal(runtime.status().ready,true);assert.notEqual(p.window.__CONNECTOR_INSPECTION_RUNTIME__,events)});
test('UP-PK018 pressed pointer entering drain remains held until actual release',async()=>{
 const p=page();p.run();const g=p.window.__CONNECTOR_INPUT_GUARD__;g.activate(()=>{});
 let result;g.deactivate({drainMs:20}).then(value=>{result=value});
 p.fire('pointermove',{pointerId:99,pointerType:'mouse',buttons:1});
 await p.wait(35);assert.equal(result,undefined,'pressed buttons observed without pointerdown must prevent confirmation');
 p.fire('pointerup',{pointerId:99,pointerType:'mouse',buttons:0});await p.wait(20);assert.equal(result.confirmed,true);
});
test('UP-PK018 losing pointer capture while pressed is not a release',async()=>{
 const p=page();p.run();const g=p.window.__CONNECTOR_INPUT_GUARD__;g.activate(()=>{});
 p.fire('pointerdown',{pointerId:7,pointerType:'mouse',buttons:1});
 p.fire('gotpointercapture',{pointerId:7,pointerType:'mouse',buttons:1});
 let result;g.deactivate({drainMs:20}).then(value=>{result=value});
 p.fire('lostpointercapture',{pointerId:7,pointerType:'mouse',buttons:1});
 await p.wait(35);assert.equal(result,undefined,'capture loss cannot confirm while buttons remain pressed');
 p.fire('pointermove',{pointerId:7,pointerType:'mouse',buttons:0});await p.wait(20);assert.equal(result.confirmed,true);
});
test('UP-PK008 idle pressed-buttons observations reject activation until released',async()=>{
 for(const type of ['pointermove','mousemove']) {
  const p=page();p.run();const g=p.window.__CONNECTOR_INPUT_GUARD__;
  p.fire(type,{pointerId:3,pointerType:'mouse',buttons:1});
  assert.throws(()=>g.activate(()=>{}),/gesture_in_progress/);
  p.fire(type,{pointerId:3,pointerType:'mouse',buttons:0});
  g.activate(()=>{});assert.equal((await g.deactivate({drainMs:0})).confirmed,true);
 }
});
test('UP-PK018 mouse buttons zero cannot release touch contacts or held keys',async()=>{
 const p=page();p.run();const g=p.window.__CONNECTOR_INPUT_GUARD__;g.activate(()=>{});
 p.fire('keydown',{code:'Escape',key:'Escape'});
 p.fire('pointermove',{pointerId:4,pointerType:'touch',buttons:1});
 let result;g.deactivate({drainMs:20}).then(value=>{result=value});
 p.fire('mousemove',{buttons:0});p.fire('pointermove',{pointerId:5,pointerType:'mouse',buttons:0});
 await p.wait(30);assert.equal(result,undefined);
 p.fire('keyup',{code:'Escape',key:'Escape'});
 await p.wait(30);assert.equal(result,undefined,'mouse release must not erase touch state after the key is released');
 p.fire('pointerup',{pointerId:4,pointerType:'touch',buttons:0});await p.wait(20);assert.equal(result.confirmed,true);
});
test('UP-PK029 only explicit zero-buttons hover skips quiet timer extension',async()=>{
 const p=page();p.run();const g=p.window.__CONNECTOR_INPUT_GUARD__;g.activate(()=>{});
 let result;g.deactivate({drainMs:20}).then(value=>{result=value});
 for(let at=0;at<50;at+=5) {p.fire('pointermove',{pointerId:1});await p.wait(5);}
 assert.equal(result,undefined,'missing buttons does not prove passive hover');
 p.fire('pointermove',{pointerId:1,buttons:0});await p.wait(15);assert.equal(result.confirmed,true,'20 ms after the last other event');
});
test('UP-PK022 pressed buttons retain the hard cleanup deadline and unconfirmed result',async()=>{
 const p=page();const timers=new Map();let next=0;
 p.context.setTimeout=(fn,ms)=>{const id=++next;timers.set(id,{fn,ms});return id};p.context.clearTimeout=id=>timers.delete(id);
 p.run();const g=p.window.__CONNECTOR_INPUT_GUARD__;g.activate(()=>{});p.fire('pointermove',{pointerId:8,pointerType:'pen',buttons:1});
 const cleanup=g.deactivate({drainMs:20});const hard=[...timers.values()].find(timer=>timer.ms===2000);
 assert.ok(hard);hard.fn();assert.equal((await cleanup).confirmed,false);assert.equal(g.state().draining,false);
 assert.throws(()=>g.activate(()=>{}),/gesture_in_progress/);
 p.fire('pointerup',{pointerId:8,pointerType:'pen',buttons:0});g.activate(()=>{});await g.deactivate({drainMs:0});
});
test('UP-PK018 mouse zero does not clear legacy touch-event contacts',async()=>{
 const p=page();p.run();const g=p.window.__CONNECTOR_INPUT_GUARD__;g.activate(()=>{});p.fire('touchstart',{touches:[{identifier:2}]});
 let result;g.deactivate({drainMs:20}).then(value=>{result=value});
 p.fire('mousemove',{buttons:0});await p.wait(30);assert.equal(result,undefined);
 p.fire('touchend',{touches:[]});await p.wait(20);assert.equal(result.confirmed,true);
});
test('input whose release goes to another window is not held for ever',()=>{
 for(const leave of ['blur','hide']) {
  const p=page();p.run();const g=p.window.__CONNECTOR_INPUT_GUARD__;
  p.fire('keydown',{code:'MetaLeft',key:'Meta'});p.fire('pointerdown',{pointerId:1,pointerType:'mouse',buttons:1});p.fire('touchstart',{touches:[{identifier:2}]});
  assert.throws(()=>g.activate(()=>{}),/gesture_in_progress/);
  p.fire('blur',{target:{}});assert.notEqual(g.state().heldInputs,0,'an element losing focus says nothing about held keys');
  p[leave]();assert.equal(g.state().heldInputs,0,leave);
  p.fire('pointermove',{pointerId:1,pointerType:'mouse',buttons:1});
  assert.throws(()=>g.activate(()=>{}),/gesture_in_progress/,'a button still down is seen again');
  p.fire('pointermove',{pointerId:1,pointerType:'mouse',buttons:0});g.activate(()=>{});
 }
});
test('releasing Meta releases the keys macOS never reports, and nothing else',()=>{
 const p=page();p.run();const g=p.window.__CONNECTOR_INPUT_GUARD__;
 p.fire('keydown',{code:'MetaLeft',key:'Meta'});p.fire('keydown',{code:'KeyS',key:'s'});
 p.fire('pointerdown',{pointerId:1,pointerType:'pen',buttons:1});assert.equal(g.state().heldInputs,3);
 p.fire('keyup',{code:'MetaLeft',key:'Meta'});assert.equal(g.state().heldInputs,1);
 assert.throws(()=>g.activate(()=>{}),/gesture_in_progress/,'the pen is still down');
 p.fire('pointerup',{pointerId:1,pointerType:'pen',buttons:0});g.activate(()=>{});
});
test('Caps Lock is switched on, not held down',async()=>{
 const p=page();p.run();const g=p.window.__CONNECTOR_INPUT_GUARD__;
 p.fire('keydown',{code:'CapsLock',key:'CapsLock'});assert.equal(g.state().heldInputs,0);
 g.activate(()=>{});p.fire('keydown',{code:'CapsLock',key:'CapsLock'});
 let result;g.deactivate({drainMs:30}).then(value=>{result=value});
 await p.wait(30);assert.equal(result.confirmed,true);
});
test('cleanup of a guard with a held key confirms in the normal time once the window loses focus',async()=>{
 for(const order of ['before','during']) for(const leave of ['blur','hide']) {
  const p=page();p.run();const g=p.window.__CONNECTOR_INPUT_GUARD__;g.activate(()=>{});
  p.fire('keydown',{code:'Tab',key:'Tab'});
  if(order==='before')p[leave]();
  let result;g.deactivate({drainMs:30}).then(value=>{result=value});
  if(order==='during'){await p.wait(500);assert.equal(g.state().draining,true);p[leave]();}
  await p.wait(29);assert.equal(result,undefined);
  await p.wait(1);assert.equal(result.confirmed,true,`${leave} ${order}`);
 }
});
test('an overdue drain ends when the host asks, without waiting for a throttled timer',async()=>{
 for(const heldKey of [false,true]) {
  const p=page();let now=0;p.context.performance={now:()=>now};p.context.setTimeout=()=>1;p.context.clearTimeout=()=>{};
  p.run();const g=p.window.__CONNECTOR_INPUT_GUARD__;g.activate(()=>{});
  if(heldKey)p.fire('keydown',{code:'KeyA',key:'a'});
  const cleanup=g.deactivate({drainMs:450});
  now=449;assert.equal(g.state().draining,true);
  now=heldKey?1999:450;assert.equal(g.state().draining,heldKey);
  now=2000;assert.equal(g.state().draining,false);
  assert.equal((await cleanup).confirmed,!heldKey);
 }
});
