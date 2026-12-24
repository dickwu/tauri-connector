const assert=require('node:assert/strict');
const {test}=require('node:test');
const fs=require('node:fs'); const path=require('node:path'); const vm=require('node:vm');
const read=file=>fs.readFileSync(path.join(__dirname,file),'utf8');
function monitor(window,expected,token,installCapture=()=>{throw Error('installed again')}){
  return vm.runInNewContext(read('../js/ipc-monitor.js'),{window})(expected,token,'page-epoch',installCapture);
}
const page=label=>({__TAURI_INTERNALS__:{metadata:{currentWindow:{label}}}});
// Stands for the capture script, which capture.test.cjs covers.
const capture=(asked,reply)=>({monitor:async token=>{asked.push(token);return reply;}});
test('T14 monitor refuses wrong window before altering flags',async()=>{
 const window=page('other'),before={...window};
 const result=await monitor(window,'main','token');
 assert.equal(result.code,'observation_failed');assert.equal(result.windowId,'other');assert.deepEqual(window,before);
});
test('T14 monitor acknowledges actual window, page epoch and what the page reports',async()=>{
 const asked=[],window={...page('main'),__CONNECTOR_CAPTURE__:capture(asked,{applied:false,reason:'post_message'})};
 const result=await monitor(window,'main','token');
 assert.deepEqual({...result},{windowId:'main',pageEpoch:'page-epoch',applied:false,reason:'post_message'});
 await monitor(window,'main',null);assert.deepEqual(asked,['token',null]);
 window.__CONNECTOR_BOOTSTRAP__={pageEpoch:'document-epoch'};
 assert.equal((await monitor(window,'main','token')).pageEpoch,'document-epoch');
});
test('a page without a capture script gets one',async()=>{
 const asked=[],window=page('main');
 const result=await monitor(window,'main','token',root=>{assert.equal(root,window);return capture(asked,{applied:true});});
 assert.equal(result.applied,true);assert.deepEqual(asked,['token']);
});
test('the script works as the host sends it, with the real capture script',async()=>{
 const requests=[],window=page('main');
 window.__TAURI_INTERNALS__.invoke=async(command,args)=>{requests.push(command);return {continueMonitor:args.payload.monitor.token==='token'};};
 const run=installCapture=>vm.runInNewContext(`(async()=>{return ((${read('../js/ipc-monitor.js')})("main","token","page-epoch",${installCapture}))})()`,{window,TextEncoder,setTimeout,clearTimeout});
 assert.equal((await run('null')).applied,undefined,'a check installs nothing');assert.equal(window.__CONNECTOR_CAPTURE__,undefined);
 const result=await run(`(${read('../src/capture/page.js')})`);
 assert.equal(result.applied,true);assert.equal(window.__CONNECTOR_IPC_MONITOR__,true);assert.deepEqual(requests,['plugin:connector|push_capture_events']);
 assert.deepEqual({...await run('null')},{windowId:'main',pageEpoch:'page-epoch',applied:true,transport:'unknown',dropped:0});
 window.__TAURI_INTERNALS__.invoke=async()=>({continueMonitor:true});
 assert.equal((await run('null')).reason,'hook_bypassed');
});
