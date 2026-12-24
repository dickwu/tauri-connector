const {test,after}=require('node:test');
const assert=require('node:assert/strict');
const fs=require('node:fs');
const path=require('node:path');
const connectorEval=eval(fs.readFileSync(path.join(__dirname,'../js/eval.js'),'utf8'));
const run=(source,ms=60_000)=>connectorEval(source,ms,'connector_eval_timeout');
// The delays of the timers that `work` sets, which fire at once. How long real
// ones take depends on the machine.
async function delaysOf(work){
  const real=globalThis.setTimeout; const delays=[];
  globalThis.setTimeout=(fn,ms)=>{delays.push(ms); return real(fn);};
  try{await work();}finally{globalThis.setTimeout=real;}
  return delays;
}

test('expressions keep their historical meaning',async()=>{
  assert.equal(await run('1 + 1'),2);
  assert.deepEqual(await run('{a: 1}'),{a:1});
  assert.equal(await run('(() => { return 3 })()'),3);
  assert.equal(await run('Promise.resolve(4)'),4);
  assert.equal(await run('1 // trailing comment'),1);
});

test('statement lists return the last completion value (R2 item 2)',async()=>{
  assert.equal(await run('const a = 1; a + 1'),2);
  assert.equal(await run('let s = 0\nfor (const n of [1, 2, 3]) s += n\ns'),6);
  assert.equal(await run('if (true) { "yes" } else { "no" }'),'yes');
  // Block scoping: running the same script twice does not redeclare.
  assert.equal(await run('const b = 5; b'),5);
  assert.equal(await run('const b = 6; b'),6);
});

test('async statement bodies with return/await still work',async()=>{
  assert.equal(await run('const v = await Promise.resolve(7); return v * 2'),14);
  assert.equal(await run('return 8'),8);
});

test('a runtime SyntaxError runs the script exactly once',async()=>{
  globalThis.__evalRuns=0;
  await assert.rejects(run('globalThis.__evalRuns++; JSON.parse("{")'),SyntaxError);
  assert.equal(globalThis.__evalRuns,1);
  globalThis.__evalRuns=0;
  await assert.rejects(run('globalThis.__evalRuns++; await 0; JSON.parse("{")'),SyntaxError);
  assert.equal(globalThis.__evalRuns,1);
});

test('genuine syntax errors are reported',async()=>{
  assert.throws(()=>run('const = 1;'),SyntaxError);
  assert.throws(()=>run('} foo(); {'),SyntaxError);
});

test('an effectful pending promise is left to the bridge deadline',async()=>{
  let changed=false;
  globalThis.window={__CONNECTOR_EFFECTS__:{mark:()=>0,unchangedSince:()=>!changed}};
  try{
    changed=true;
    const pending=run('new Promise(r => setTimeout(() => r(11), 120))',30);
    // Past the page deadline the effectful script still resolves normally.
    assert.equal(await pending,11);
    changed=false;
    await assert.rejects(run('new Promise(() => {})',30),/connector_eval_timeout/);
  }finally{globalThis.window=undefined;delete globalThis.window;}
});

test('without an effect monitor the page never claims a clean timeout',async()=>{
  const outcome=await Promise.race([run('new Promise(() => {})',20).then(()=>'settled',()=>'rejected'),new Promise(r=>setTimeout(()=>r('pending'),150))]);
  assert.equal(outcome,'pending');
});

test('a pending promise rejects with the timeout mark at the page deadline',async()=>{
  globalThis.window={__CONNECTOR_EFFECTS__:{mark:()=>0,unchangedSince:()=>true}};
  after(()=>{delete globalThis.window;});
  const delays=await delaysOf(()=>assert.rejects(run('new Promise(() => {})',50),/^Error: connector_eval_timeout: script still pending after 50 ms/));
  assert.deepEqual(delays,[50]);
  assert.equal(await run('new Promise(r => setTimeout(() => r(9), 10))'),9);
});

test('async bodies ending in a block keep sync completion values (gfit 0.17.7)',async()=>{
  globalThis.x=Promise.resolve(1);
  try{
    assert.equal(await run('try { await Promise.resolve(1); "inside-try" } catch(e){}'),'inside-try');
    assert.equal(await run('if (true) { await x; "x" }'),'x');
    assert.equal(await run('await x; try { "x" } catch(e){}'),'x');
    assert.equal(await run('await x; try { throw new Error("no") } catch (e) { "caught:" + e.message }'),'caught:no');
    assert.equal(await run('await x; try { "t" } finally { "f" }'),'t');
    assert.equal(await run('await x\nif (false) { "a" } else if (false) { "b" } else { "c" }'),'c');
    assert.equal(await run('await x; { const v = 2; { v * 3 } }'),6);
    assert.equal(await run('try {\n  const r = await x\n  r + 1 // last\n} catch (e) {\n  "err"\n}'),2);
    assert.equal(await run('await x; if (true) { "a"; } else "b";'),'a');
    // Blocks owned by loops are never rewritten into an early return.
    assert.equal(await run('let n = 0\nawait x\nfor (const i of [1, 2, 3])\n{ n += i }\nn'),6);
    assert.equal(await run('let n = 0; await x; for (const i of [1, 2, 3]) { n += i }'),undefined);
    // An empty or declaration-only branch completes like sync code.
    assert.equal(await run('await x; try { await 0 } catch (e) {}'),0);
    assert.equal(await run('await x; try { const q = 1 } catch (e) {}'),undefined);
    assert.equal(await run('await x; if (true) { const z = 1 }'),undefined);
    // Template and string braces are not block boundaries.
    assert.equal(await run('await x; if (true) { `a${"}"}b` }'),'a}b');
    assert.equal(await run('await x; try { "}" } catch (e) {}'),'}');
    // Each statement still runs exactly once.
    globalThis.__evalRuns=0;
    assert.equal(await run('await x; try { globalThis.__evalRuns++; "once" } catch (e) {}'),'once');
    assert.equal(globalThis.__evalRuns,1);
  }finally{delete globalThis.x;}
});

test('the last expression is found behind regular expressions and comments',async()=>{
  for(const [script,value] of [
    ['await 0; "a;b".split(/[;{]/)[1]','b'],
    ['await 0; if (true) { "}".match(/[}]/)[0] }','}'],
    ['await 0; if (/[)]/.test(")")) { "paren" }','paren'],
    ['await 0; if (true) { "a/b".split(/\\//).length }',2],
    ['await 0; const f = () => /"/.test(\'"\'); f()',true],
    ['await 0; 5; // done',5],
    ['await 0; 6; ;\n;; // done\n;',6],
    ['await 0\n/* c; { */ "x" // " ` /\n','x'],
    ['await 0; const o = { return: 4 }; o.return',4],
    // After a value a slash divides.
    ['const a = await 12, b = 3, g = 2; a / b / g',2],
    ['await 0; let n = 8; n++ / 2; (n) / 3',3],
    ['await 0; [6][0] / 2',3],
    ['const t = await `${"}".replace(/}/, "{")}`; t','{'],
  ])assert.equal(await run(script),value,script);
});

// Each script must do what the engine does with the same code, also when an
// `await` makes it a function body.
async function compare(script,values){
  const observe=async call=>{
    globalThis.seen=[];
    const before=new Set(Reflect.ownKeys(globalThis));
    const value=await call();
    // Script code leaves its functions behind, where the next run would find them.
    for(const name of Reflect.ownKeys(globalThis))if(!before.has(name))delete globalThis[name];
    return {value,seen:globalThis.seen};
  };
  const wanted=await observe(()=>(0,eval)('{\n'+script+'\n}'));
  assert.deepEqual(await observe(()=>run(script)),wanted,script);
  const got=await observe(()=>run('const first = await 0;\n'+script));
  if(!values)wanted.value=got.value=undefined;
  assert.deepEqual(got,wanted,'with await: '+script);
}

test('a script with declarations, branches and lines without semicolons keeps its meaning',async()=>{
  globalThis.note=value=>{globalThis.seen.push(value);return value;};
  try{
    for(const script of [
      // Read as one expression, these would index or call the declaration.
      'function twice(v) { return note(v * 2) }\n[1, 2].map(twice)',
      'function half(v) { return v / 2 }\n(half(8))',
      'function half(v) { return v / 2 }\n`${half(8)}`',
      '// first\nasync function later() {}\n[note(1)]',
      'class Box { static size = 3 }\n[Box.size]',
      'let n = 0\nfor (const i of [1, 2]) { n += i }\n[n]',
      'if (note(1)) { note(2) }\n(note(3))',
      // A branch without braces, on its own line or not.
      'if (note(1)) "a"; else "b"',
      'if (note(0))\n  "a"\nelse\n  "b"',
      'if (note(1)) { "a" }\nelse\n  (note("b"))',
      'if (note(1)) if (note(0)) "a"; else "b"',
      'if (note(0)) "a"; else if (note(1)) "b"; else "c"',
      'if (note(0))\n  if (note(1)) "a"\n  else "b"\nelse "c"',
      'if (note(0))\n  if (note(1)) { "a" }\n  else { "b" }\nelse "c"',
      // Functions below the code that uses them.
      'half(8)\nfunction half(v) { return v / 2 }',
      'if (note(1)) { half(8) }\nfunction half(v) { return v / 2 }\nfunction other() {}',
      // Expressions that go on below, and lines that only look like it.
      'note(6)\n  ^ 3','note(6)\n  != 6','note(0)\n  ? "a"\n  : "b"',
      'note(1)\n!note(0)',
      'var of = note\nof(4)',
    ])await compare(script,true);
    // The values of loops are not looked for.
    for(const script of [
      'for (const i of [1, 2, 3])\n  note(i)',
      'for (const i of [1, 2])\n  for (const j of [1, 2])\n    note(i * j)',
      'for (const i of [1, 2, 3])\n  [i].forEach(v => note(v))',
      'for (const i of [1, 2, 3])\n  if (i > 1)\n    note(i)',
      'let n = 0\nwhile (n < 3)\n  note(n++)',
      'for (const i of [1, 2])\n  try { note(i) } catch (e) {}',
      'note(0)\nfunction twice(v) { return v * 2 }\nfor (const i of [1, 2]) note(twice(i))',
      'let\n  a = note(1),\n  b = note(2)',
      // `n++[5]` is no expression, so the last line is a statement of its own.
      'let n = 0\nif (note(0)) n++\n[5].map(v => note(v))',
      'let n = 0\nif (note(1)) note(2); else n++\n[5].map(v => note(v))',
    ])await compare(script,false);
    // An assignment of a function ends like a declaration does.
    await run('function answer() { return 5 }\n(note).handler = () => { return answer() }');
    assert.equal(note.handler(),5);
    // What a script leaves behind can use a class that it declares last.
    await run('await 0\nnote.handler = () => new Late().size\nclass Late { size = 3 }');
    assert.equal(note.handler(),3);
  }finally{delete globalThis.note;delete globalThis.seen;}
});

// Every way to branch in the last statement, with `x`, `y` and `z` in its branches.
function branching(x,y,z){
  const block=text=>`{ ${text} }`, line=text=>/[;}]$/.test(text)?text:text+';';
  const shapes=[block(x),`try ${block(x)} catch (e) ${block(y)}`,`try ${block(x)}\nfinally ${block(y)}`,
    `try ${block(x)} catch ${block(y)} finally ${block(z)}`,`try { throw note('up') }\ncatch (e) ${block(y)}\nfinally ${block(z)}`];
  for(const a of [0,1]){
    const first=`if (note(${a})) `;
    shapes.push(first+block(x),first+line(x),`${first}${block(x)} else ${block(y)}`,`${first}${line(x)}\nelse ${line(y)}`);
    for(const b of [0,1]){
      const second=`if (note(${b})) `;
      shapes.push(`${first}${block(x)} else ${second}${block(y)}`,`${first}${line(x)} else ${second}${line(y)}`,
        `${first}${block(x)}\nelse ${second}${block(y)}\nelse ${block(z)}`,`${first}${line(x)}\nelse ${second}${line(y)}\nelse ${line(z)}`);
    }
  }
  return shapes;
}

test('a last statement keeps its value, however it branches',{timeout:300_000},async()=>{
  globalThis.note=value=>{globalThis.seen.push(value);return value;};
  try{
    for(const inner of branching('note("a")','note("b")','note("c")'))
      for(const script of [inner,...branching(inner,inner,inner)])await compare(script,true);
  }finally{delete globalThis.note;delete globalThis.seen;}
});

test('a function alone is a value, so that a wait can call it',async()=>{
  for(const script of ['function ready() { return true }','// c\nasync function ready({ a } = {}) {}\n','() => true'])
    assert.equal(typeof await run(script),'function',script);
});

test('a script that the page gets to after its time does not run',async()=>{
  const at=(script,endsAt)=>connectorEval(script,1000,'connector_eval_timeout',endsAt);
  globalThis.__evalRuns=0;
  await assert.rejects(at('++globalThis.__evalRuns',Date.now()-1),/^Error: connector_eval_timeout: the page got to the script only when its time was up, so it did not run$/);
  assert.equal(globalThis.__evalRuns,0);
  assert.equal(await at('++globalThis.__evalRuns',Date.now()+60_000),1);
  // The clock is the page's own, which an app may have replaced since.
  globalThis.window={__CONNECTOR_BOOTSTRAP__:{now:()=>5000}};
  try{
    await assert.rejects(at('++globalThis.__evalRuns',4000),/connector_eval_timeout/);
    assert.equal(await at('++globalThis.__evalRuns',6000),2);
  }finally{delete globalThis.window;}
});

test('a script that starts late has only the rest of its time',{timeout:60_000},async()=>{
  globalThis.window={__CONNECTOR_BOOTSTRAP__:{now:()=>5000},__CONNECTOR_EFFECTS__:{mark:()=>0,unchangedSince:()=>true}};
  try{
    const delays=await delaysOf(()=>assert.rejects(connectorEval('new Promise(() => {})',30_000,'connector_eval_timeout',5050),/connector_eval_timeout: script still pending after 30000 ms/));
    assert.deepEqual(delays,[50]);
  }finally{delete globalThis.window;}
});

test('without a deadline the script is compiled once and runs on each call',async()=>{
  globalThis.__evalRuns=0;
  const script=connectorEval('await 0; ++globalThis.__evalRuns');
  assert.equal(globalThis.__evalRuns,0);
  assert.equal(await script(),1);
  assert.equal(await script(),2);
  assert.throws(()=>connectorEval(')('),SyntaxError);
});
