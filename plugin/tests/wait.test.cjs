const assert = require('node:assert/strict');
const {test} = require('node:test');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
function setup() {
  const listeners = new Map(); const timers = new Set();
  const context = {Date, Promise,
    setTimeout(fn, ms) { const timer = setTimeout(()=>{timers.delete(timer); fn();}, ms); timers.add(timer); return timer; },
    clearTimeout(timer) { timers.delete(timer); clearTimeout(timer); },
    window:{addEventListener(name, fn) { listeners.set(name,fn); }, removeEventListener(name,fn) { if(listeners.get(name)===fn) listeners.delete(name); }} };
  function run(check, timeout) {
    const file = path.join(__dirname, '../js/wait.js');
    return vm.runInNewContext(fs.readFileSync(file,'utf8'),context)(check,timeout);
  }
  return {run,listeners,timers};
}
test('wait condition timeout records final observation and releases timers',async()=>{
  const f=setup(); const result=await f.run(()=>false,5);
  assert.equal(result.timeout,true); assert.equal(result.found,false); assert.equal(f.timers.size,0);
});
test('navigation stops polling and removes listeners',async()=>{
  const f=setup(); const pending=f.run(()=>false,10);
  f.listeners.get('pagehide')?.();
  const result=await pending;
  assert.equal(result.code,'observation_failed'); assert.equal(f.timers.size,0); assert.equal(f.listeners.size,0);
});
test('a hanging async predicate cannot outlive the wait deadline',async()=>{
  const f=setup(); const result=await Promise.race([f.run(()=>new Promise(()=>{}),5),new Promise(resolve=>setTimeout(()=>resolve({hung:true}),30))]);
  assert.equal(result.timeout,true); assert.equal(f.timers.size,0); assert.equal(f.listeners.size,0);
});
test('a promise of a false value keeps waiting, with one run per poll',async()=>{
  const f=setup(); const values=[false,0,'yes']; let runs=0;
  const result=await f.run(async()=>values[runs++],60_000);
  assert.equal(result.found,true); assert.equal(runs,3); assert.equal(f.timers.size,0);
});
test('a timeout that no timer can hold does not end the wait at once',async()=>{
  const f=setup(); let runs=0;
  const result=await f.run(()=>++runs>1,2**31);
  assert.equal(result.found,true); assert.equal(runs,2); assert.equal(f.timers.size,0);
});
test('a condition that throws ends the wait at once, and a CSP that blocks eval has its own code',async()=>{
  const f=setup();
  const blocked=await f.run(()=>{throw new EvalError('Refused to evaluate a string');},5000);
  assert.equal(blocked.code,'csp_blocks_eval'); assert.match(blocked.error,/Refused/); assert.equal(blocked.timeout,undefined);
  const broken=await f.run(async()=>{throw new TypeError('no such thing');},5000);
  assert.equal(broken.code,'observation_failed'); assert.equal(f.timers.size,0);
});
