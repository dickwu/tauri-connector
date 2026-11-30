// Browser contract checks; these are not claimed as native WebView evidence.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const { chromium } = require('playwright');

(async () => {
  const browser = await chromium.launch({headless:true});
  try {
    const page = await browser.newPage({viewport:{width:800,height:600}});
    await page.route('http://127.0.0.1/**',route=>route.fulfill({contentType:'text/html',body:'<!doctype html><html><body></body></html>'}));
    await page.goto('http://127.0.0.1/');
    await page.setContent('<style>body{margin:0}input{position:absolute;left:100px;top:100px;width:120px;height:30px}</style><button id="target" data-id="a">Save</button><input id="secret-token" type="password" value="never-exfiltrate"><canvas width="20" height="20"></canvas>');
    await page.evaluate(fs.readFileSync(require.resolve('../semantic/core.js'),'utf8'));
    await page.evaluate(`window.geometryTest=${fs.readFileSync(require.resolve('./geometry.js'),'utf8')}`);
    const invoke = args => page.evaluate(args=>window.geometryTest.dispatch(args),args);
    // git-strata #8/#9: frame_ready settles on a stable viewport that matches
    // the native window, and gives up (unsettled) within its budget otherwise.
    const steady=await invoke({cmd:'frame_ready',expectedViewport:{width:800,height:600}});
    assert.equal(steady.settled,true);
    // A title bar or safe-area inset makes the CSS viewport shorter than the window.
    assert.equal((await invoke({cmd:'frame_ready',expectedViewport:{width:800,height:628}})).settled,true);
    assert.equal((await invoke({cmd:'frame_ready',expectedViewport:{width:800,height:500},settleMs:150})).settled,false);
    const stale=await invoke({cmd:'frame_ready',expectedViewport:{width:1920,height:600},settleMs:200});
    assert.equal(stale.settled,false);
    assert(stale.settleFrames>=1);
    const probe=await invoke({cmd:'probe'});
    assert.equal(probe.viewport.widthCss,800);
    assert.equal(probe.sensitiveRects.length,2);
    assert.equal(JSON.stringify(probe).includes('never-exfiltrate'),false);
    assert.equal(JSON.stringify(probe).includes('secret-token'),false);
    assert.deepEqual(probe.uncoveredReasons,[]);
    await page.evaluate(()=>{const node=document.createElement('custom-secret');node.textContent='opaque';document.body.append(node);});
    assert.deepEqual((await invoke({cmd:'probe'})).uncoveredReasons,['shadow_boundary']);
    await page.evaluate(()=>document.querySelector('custom-secret').remove());
    // R2-8: without window.snapdom the error names the remedy.
    await assert.rejects(()=>invoke({cmd:'dom_capture'}),/capture_backend_unavailable: dom_rendering needs a host-bundled snapdom on window\.snapdom.*window\.snapdom = snapdom/);
    // A test renderer paints a known color; verify masks precede toDataURL.
    await page.evaluate(()=>{window.snapdom=async()=>({toCanvas:async()=>{
      const canvas=document.createElement('canvas');canvas.width=document.documentElement.scrollWidth;canvas.height=document.documentElement.scrollHeight;
      const ctx=canvas.getContext('2d');ctx.fillStyle='rgb(255,0,0)';ctx.fillRect(0,0,canvas.width,canvas.height);return canvas;
    }});});
    const captured=await invoke({cmd:'dom_capture'});
    const masked=await page.evaluate(async base64=>{
      const image=new Image();image.src='data:image/png;base64,'+base64;await image.decode();
      const canvas=document.createElement('canvas');canvas.width=image.width;canvas.height=image.height;
      const ctx=canvas.getContext('2d');ctx.drawImage(image,0,0);return [...ctx.getImageData(110,110,1,1).data];
    },captured.base64);
    assert.deepEqual(masked,[0,0,0,255]);
    const held=await invoke({cmd:'target_begin',target:{by:'css',value:'#target'}});
    assert.deepEqual((await invoke({cmd:'target_validate',targetId:held.targetId})).rect,held.rect);
    await page.evaluate(()=>document.querySelector('#target').dataset.id='b');
    await assert.rejects(()=>invoke({cmd:'target_validate',targetId:held.targetId}),/target_changed/);
    assert.deepEqual(await invoke({cmd:'target_release',targetId:held.targetId}),{released:true});
    await page.evaluate(()=>{const ui=document.createElement('div');ui.dataset.connectorPickerUi='';ui.dataset.connectorOwned='picker';ui.textContent='Picker';document.body.append(ui);});
    assert((await invoke({cmd:'probe'})).uncoveredReasons.includes('picker_decoration_visible'));
    await page.evaluate(()=>document.querySelector('[data-connector-picker-ui]').style.visibility='hidden');
    assert(!(await invoke({cmd:'probe'})).uncoveredReasons.includes('picker_decoration_visible'));
    await page.evaluate(()=>window.geometryTest.dispose());
    // Inter, Hub 1.0.294: a maximized 6K Retina window (3008x1692 CSS at
    // devicePixelRatio 2) failed with capture_budget_exceeded. DOM rendering
    // now renders below the device pixel ratio to fit 16M pixels.
    const retina = await browser.newPage({viewport:{width:3008,height:1692},deviceScaleFactor:2});
    await retina.route('http://127.0.0.1/**',route=>route.fulfill({contentType:'text/html',body:'<!doctype html><html><body></body></html>'}));
    await retina.goto('http://127.0.0.1/');
    await retina.setContent('<style>body{margin:0}input{position:absolute;left:100px;top:100px;width:120px;height:30px}</style><input type="password" value="never-exfiltrate">');
    await retina.evaluate(fs.readFileSync(require.resolve('../semantic/core.js'),'utf8'));
    await retina.evaluate(`window.geometryTest=${fs.readFileSync(require.resolve('./geometry.js'),'utf8')}`);
    await retina.evaluate(()=>{window.snapdom=async(_node,options)=>({toCanvas:async()=>{
      const canvas=document.createElement('canvas');
      canvas.width=Math.round(document.documentElement.scrollWidth*options.scale);
      canvas.height=Math.round(document.documentElement.scrollHeight*options.scale);
      const ctx=canvas.getContext('2d');ctx.fillStyle='rgb(255,0,0)';ctx.fillRect(0,0,canvas.width,canvas.height);return canvas;
    }});});
    const retinaInvoke = args => retina.evaluate(args=>window.geometryTest.dispatch(args),args);
    const big=await retinaInvoke({cmd:'dom_capture'});
    const bigImage=await retina.evaluate(async base64=>{
      const image=new Image();image.src='data:image/png;base64,'+base64;await image.decode();
      const canvas=document.createElement('canvas');canvas.width=image.width;canvas.height=image.height;
      const ctx=canvas.getContext('2d');ctx.drawImage(image,0,0);
      return {width:image.width,height:image.height,mask:[...ctx.getImageData(250,200,1,1).data],page:[...ctx.getImageData(2000,1000,1,1).data]};
    },big.base64);
    assert(bigImage.width<6016 && bigImage.width>5000, `downscaled width ${bigImage.width}`);
    assert(bigImage.width*bigImage.height<=16000000);
    assert(Math.abs(bigImage.width/bigImage.height-3008/1692)<0.01);
    assert.deepEqual(bigImage.mask,[0,0,0,255]);
    assert.deepEqual(bigImage.page,[255,0,0,255]);
    // Only a document no reasonable downscale fits still fails.
    await retina.evaluate(()=>{const tall=document.createElement('div');tall.style.height='4000000px';document.body.append(tall);});
    await assert.rejects(()=>retinaInvoke({cmd:'dom_capture'}),/capture_budget_exceeded: DOM canvas extent/);
    await retina.evaluate(()=>window.geometryTest.dispose());
    console.log(JSON.stringify({status:'passed',checks:14,layer:'chromium_contract',native:false}));
  } finally {await browser.close();}
})().catch(error=>{console.error(error);process.exitCode=1;});
