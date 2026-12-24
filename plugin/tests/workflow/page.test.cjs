// Real browser DOM tests using the repository's locked Playwright and React: in
// Chromium, or in the browser CONNECTOR_TEST_BROWSER names.
// Run: node plugin/tests/workflow/page.test.cjs
const { readFileSync } = require('node:fs');
const { createServer } = require('node:http');
const { join } = require('node:path');
const playwright = require('playwright');
const engine = process.env.CONNECTOR_TEST_BROWSER || 'chromium';
if (!['chromium', 'webkit'].includes(engine)) throw new Error(`CONNECTOR_TEST_BROWSER must be chromium or webkit, not ${engine}`);
const source = path => readFileSync(join(__dirname, '../../src/workflow', path), 'utf8');

// What mod.rs ships as `PAGE_JS`.
function pageModule() {
  const [, parts] = source('mod.rs').match(/PAGE_JS: &str = concat!\(\n([\s\S]*?)\n\);/u);
  return parts.split(',\n').map(part => {
    const file = part.match(/include_str!\("(.+)"\)/u);
    return file ? source(file[1]) : JSON.parse(part);
  }).join('');
}

async function browserTests(runtime) {
  const results = [];
  let sequence = 0;
  const context = { appInstanceId: 'isolated-test', windowId: 'main' };
  const target = (value, extra = {}) => ({ by: 'css', value, ...extra });
  const assert = (condition, message) => { if (!condition) throw new Error(message); };
  const equal = (a, b) => assert(JSON.stringify(a) === JSON.stringify(b), `${JSON.stringify(a)} != ${JSON.stringify(b)}`);
  const call = (cmd, args = {}) => runtime({ cmd, ...args });
  const setup = async (html, condition) => {
    document.getElementById('fixture').innerHTML = html;
    const observationId = `test-${++sequence}`;
    const prepared = await call('prepare', { observationId, context, condition, timeoutMs: 2000 });
    assert(prepared.ok && prepared.ready, JSON.stringify(prepared));
    return { observationId, context: prepared.context };
  };
  const test = async (name, fn) => {
    try { await fn(); results.push({ name, passed: true }); }
    catch (e) { results.push({ name, passed: false, error: e.stack || String(e) }); }
  };
  await test('scope, role, name and entity intersect, with normalized exact names', async () => {
    const h = await setup('<section role="dialog" aria-label="Create task"><button data-id="one"> Save </button><button data-id="two">Save</button></section><button data-id="one">Save</button>');
    const result = await call('execute', { ...h, step: { op: 'query', target: {
      scope: { by: 'role', value: { literal: 'dialog' }, name: { literal: 'Create task' } },
      by: 'role', value: 'button', name: 'Save', entity: { attribute: 'data-id', value: { literal: 'two' } }
    }, query: { kind: 'attribute', name: 'data-id' } } });
    equal(result.data.value, 'two');
    await call('cleanup', h);
  });
  await test('ambiguous targets and ambiguous scopes never choose first', async () => {
    const h = await setup('<section><button>A</button></section><section><button>B</button></section>');
    let r = await call('execute', { ...h, step: { op: 'click', target: target('button') } });
    equal(r.error.code, 'ambiguous_target'); equal(r.dispatched, false);
    r = await call('execute', { ...h, step: { op: 'click', target: target('button', { scope: target('section') }) } });
    equal(r.error.code, 'ambiguous_target');
    await call('cleanup', h);
  });
  await test('missing entity cannot degrade to the locator without entity', async () => {
    const h = await setup('<button data-id="one">Save</button>');
    const r = await call('execute', { ...h, step: { op: 'click', target: target('button', { entity: { attribute: 'data-id', value: 'missing' } }) } });
    equal(r.error.code, 'target_not_found'); equal(r.dispatched, false);
    await call('cleanup', h);
  });
  await test('entity is rechecked after virtual-list node reuse', async () => {
    const h = await setup('<button data-id="one">Save</button>');
    document.querySelector('button').setAttribute('data-id', 'two');
    const r = await call('execute', { ...h, step: { op: 'click', target: target('button', { entity: { attribute: 'data-id', value: 'one' } }) } });
    equal(r.error.code, 'target_not_found'); equal(r.dispatched, false);
    await call('cleanup', h);
  });
  await test('associated and nested labels locate inputs exactly', async () => {
    const h = await setup('<label for="title">Task name</label><input id="title"><label>Detail<textarea></textarea></label>');
    for (const name of ['Task name', 'Detail']) {
      const r = await call('execute', { ...h, step: { op: 'fill', target: { by: 'label', value: name }, value: { literal: name } } });
      assert(r.ok, JSON.stringify(r)); equal(r.data.value, name);
    }
    await call('cleanup', h);
  });
  await test('fill replaces and type appends through native setter, with controlled event state', async () => {
    const h = await setup('<textarea>old</textarea><button>Submit</button><output></output>');
    const input = document.querySelector('textarea');
    let applicationValue = 'old';
    let directSetterCalls = 0;
    const descriptor = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value');
    Object.defineProperty(input, 'value', { get() { return descriptor.get.call(this); }, set(v) { directSetterCalls++; descriptor.set.call(this, v); }, configurable: true });
    input.addEventListener('input', event => { applicationValue = event.target.value; });
    document.querySelector('button').onclick = () => { document.querySelector('output').textContent = applicationValue; };
    const value = 'quote\" slash\\ newline\n中文 ${notCode} `tick`';
    let r = await call('execute', { ...h, step: { op: 'fill', target: target('textarea'), value: { literal: value } } });
    assert(r.ok, JSON.stringify(r)); equal(applicationValue, value); equal(directSetterCalls, 0); equal(r.interactionMode, 'synthetic');
    r = await call('execute', { ...h, step: { op: 'type', target: target('textarea'), value: '+' } });
    assert(r.ok, JSON.stringify(r)); equal(applicationValue, value + '+');
    await call('execute', { ...h, step: { op: 'click', target: target('button') } });
    equal(document.querySelector('output').textContent, value + '+');
    await call('cleanup', h);
  });
  if (window.WorkflowReact) await test('React controlled textarea submits application state after fill and type', async () => {
    const h = await setup('<div id="react-root"></div>');
    const { React, ReactDOM } = window.WorkflowReact;
    const submitted = [];
    function App() {
      const [value, setValue] = React.useState('initial');
      return React.createElement('form', { onSubmit(event) { event.preventDefault(); submitted.push(value); } },
        React.createElement('label', { htmlFor: 'react-name' }, 'React name'),
        React.createElement('textarea', { id: 'react-name', value, onChange: event => setValue(event.target.value) }),
        React.createElement('button', { type: 'submit' }, 'Submit React value'),
        React.createElement('output', { 'data-testid': 'react-state' }, value));
    }
    const root = ReactDOM.createRoot(document.getElementById('react-root'));
    try {
      root.render(React.createElement(App));
      for (let n = 0; n < 30 && !document.getElementById('react-name'); n++) await new Promise(resolve => setTimeout(resolve, 10));
      const value = 'React "quoted" \\ text\n中文 ${literal}';
      let r = await call('execute', { ...h, step: { op: 'fill', target: { by: 'label', value: 'React name' }, value } });
      assert(r.ok, JSON.stringify(r));
      r = await call('execute', { ...h, step: { op: 'type', target: target('#react-name'), value: ' appended' } });
      assert(r.ok, JSON.stringify(r));
      r = await call('execute', { ...h, step: { op: 'click', target: { by: 'role', value: 'button', name: 'Submit React value' } } });
      assert(r.ok, JSON.stringify(r));
      equal(submitted, [value + ' appended']);
      equal(document.querySelector('output').textContent, value + ' appended');
    } finally { root.unmount(); await call('cleanup', h); }
  });
  await test('number in a string slot is rejected without mutation', async () => {
    const h = await setup('<input value="keep">');
    const r = await call('execute', { ...h, step: { op: 'fill', target: target('input'), value: { literal: 12 } } });
    equal(r.error.code, 'binding_type_mismatch'); equal(r.dispatched, false); equal(document.querySelector('input').value, 'keep');
    await call('cleanup', h);
  });
  await test('controls that nobody can use fail before dispatch and say why', async () => {
    for (const [html, reason, ops = ['click', 'fill', 'type', 'press']] of [
      ['<input hidden>', 'not_visible'], ['<input disabled>', 'disabled'], ['<div inert><input></div>', 'disabled'],
      ['<input readonly>', 'not_editable', ['fill', 'type']], ['<input type="checkbox">', 'not_editable', ['fill', 'type']],
      ['<input><div id="cover"></div>', 'covered'], ['<input style="position:fixed;left:-500px">', 'outside_viewport']
    ]) for (const op of ops) {
      const h = await setup(html);
      const before = document.activeElement;
      const r = await call('execute', { ...h, step: { id: 'refused', op, target: target('input'), value: 'forbidden', key: 'a' } });
      equal([op, r.error.code, r.error.reason, r.dispatched, r.error.retryableBeforeDispatch], [op, 'not_actionable', reason, false, true]);
      if (reason === 'covered') assert(r.error.message.includes('<div id="cover">'), r.error.message);
      equal(document.querySelector('input').value === 'forbidden', false); assert(document.activeElement === before, `${op} moved the focus`);
      await call('cleanup', h);
    }
  });
  await test('targets below the fold and in scrolled containers are brought into view', async () => {
    const space = '<div style="height:3000px"></div>';
    const h = await setup(`${space}<div id="list" style="height:120px;overflow:auto">${space}<button>Save</button><input>${space}</div>${space}`);
    const shown = element => { const { top, bottom } = element.getBoundingClientRect(), list = document.querySelector('#list').getBoundingClientRect(); return top >= Math.max(0, list.top) && bottom <= Math.min(innerHeight, list.bottom); };
    let clicks = 0; document.querySelector('button').onclick = () => clicks++;
    for (const [op, css] of [['click', 'button'], ['fill', 'input'], ['type', 'input'], ['press', 'input']]) {
      scrollTo(0, 0); document.querySelector('#list').scrollTop = 0;
      const r = await call('execute', { ...h, step: { op, target: target(css), value: 'far', key: 'a' } });
      assert(r.ok, `${op}: ${JSON.stringify(r)}`); assert(shown(document.querySelector(css)), `${op} left its target out of view`);
    }
    equal(clicks, 1); equal(document.querySelector('input').value, 'farfar');
    scrollTo(0, 0);
    await call('cleanup', h);
  });
  await test('a click is the whole gesture of a pointer', async () => {
    const h = await setup('<button>Menu</button><div role="menu" hidden>Open</div>');
    const button = document.querySelector('button'), seen = [];
    for (const type of ['pointerdown', 'mousedown', 'focus', 'pointerup', 'mouseup', 'click']) button.addEventListener(type, () => seen.push(type));
    button.addEventListener('pointerdown', () => { document.querySelector('[role=menu]').hidden = false; });
    const r = await call('execute', { ...h, step: { op: 'click', target: target('button') } });
    assert(r.ok, JSON.stringify(r)); equal(r.data.interactionMode, 'synthetic');
    equal(seen, ['pointerdown', 'mousedown', 'focus', 'pointerup', 'mouseup', 'click']);
    equal(document.querySelector('[role=menu]').hidden, false);
    await call('cleanup', h);
  });
  await test('press targets and reports the actual focused object', async () => {
    const h = await setup('<input id="a"><input id="b">');
    document.querySelector('#a').focus();
    let received = null;
    document.querySelector('#b').addEventListener('keydown', e => { received = e.key; });
    let r = await call('execute', { ...h, step: { op: 'press', target: target('#b'), key: { literal: 'Enter' } } });
    assert(r.ok, JSON.stringify(r)); equal(received, 'Enter'); equal(r.data.target.id, 'b');
    r = await call('execute', { ...h, step: { op: 'press', key: 'Escape' } });
    equal(r.data.target.id, 'b');
    await call('cleanup', h);
  });
  await test('a key has the codes and modifiers that shortcut handlers read', async () => {
    const h = await setup('<input>');
    const seen = [];
    document.querySelector('input').addEventListener('keydown', event => {
      seen.push([event.key, event.code, event.keyCode, event.ctrlKey]);
      if (event.key === 'k') event.preventDefault();
    });
    let r = await call('execute', { ...h, step: { op: 'press', target: target('input'), key: 'Escape' } });
    assert(r.ok, JSON.stringify(r)); equal(r.data.defaultPrevented, false);
    r = await call('execute', { ...h, step: { op: 'press', target: target('input'), key: 'Control+k' } });
    assert(r.ok, JSON.stringify(r)); equal(r.data.defaultPrevented, true);
    equal(seen, [['Escape', 'Escape', 27, false], ['k', 'KeyK', 75, true]]);
    await call('cleanup', h);
  });
  await test('a key without a target goes to the focus and leaves the page where it is', async () => {
    const h = await setup('<input><div style="height:3000px"></div><div id="cover"></div>');
    const input = document.querySelector('input'); let received = 0;
    input.focus(); input.addEventListener('keydown', () => received++);
    scrollTo(0, 1500); const { scrollY } = window;
    const r = await call('execute', { ...h, step: { op: 'press', key: 'Escape' } });
    assert(r.ok, JSON.stringify(r)); equal(received, 1); equal(window.scrollY, scrollY);
    scrollTo(0, 0);
    await call('cleanup', h);
  });
  await test('duplicate in-flight step identity dispatches a click only once', async () => {
    const h = await setup('<button>Save once</button>');
    let clicks = 0;
    document.querySelector('button').onclick = () => clicks++;
    const step = { id: 'save-once', op: 'click', target: target('button') };
    const [first] = await Promise.all([call('execute', { ...h, step }), call('execute', { ...h, step })]);
    assert(first.ok, JSON.stringify(first)); equal(clicks, 1);
    assert((await call('execute', { ...h, step })).ok, 'Completed result is replayable'); equal(clicks, 1);
    const conflict = await call('execute', { ...h, step: { ...step, target: target('button', { name: 'other' }) } });
    equal(conflict.error.code, 'run_key_conflict');
    await call('cleanup', h);
  });
  await test('unsupported key chords fail before focus or keyboard effects', async () => {
    const h = await setup('<input id="before"><input id="after">');
    document.querySelector('#before').focus();
    const r = await call('execute', { ...h, step: { op: 'press', target: target('#after'), key: 'Unknown+Enter' } });
    equal(r.error.code, 'invalid_key'); equal(r.dispatched, false); equal(document.activeElement.id, 'before');
    await call('cleanup', h);
  });
  await test('application prevention and focus-time replacement never become successful fills', async () => {
    const h = await setup('<input id="prevented" value="keep"><input id="replaced">');
    document.querySelector('#prevented').addEventListener('beforeinput', event => event.preventDefault());
    let r = await call('execute', { ...h, step: { op: 'fill', target: target('#prevented'), value: 'changed' } });
    equal(r.error.code, 'execution_failed'); equal(r.dispatched, true); equal(document.querySelector('#prevented').value, 'keep');
    document.querySelector('#replaced').onfocus = event => { event.target.outerHTML = '<input id="replaced">'; };
    r = await call('execute', { ...h, step: { op: 'fill', target: target('#replaced'), value: 'wrong node' } });
    equal(r.error.code, 'target_changed'); equal(document.querySelector('#replaced').value, '');
    await call('cleanup', h);
  });
  await test('input cannot succeed when focus is redirected or the rendered target rejects its value', async () => {
    let h = await setup('<input id="redirected"><input id="other">');
    document.querySelector('#redirected').onfocus = () => document.querySelector('#other').focus();
    let r = await call('execute', { ...h, step: { op: 'fill', target: target('#redirected'), value: 'wrong focus' } });
    // The application saw the focus move, so this step cannot simply be tried again.
    equal(r.error.code, 'execution_failed'); equal(r.dispatched, true); equal(document.querySelector('#redirected').value, '');
    await call('cleanup', h);
    h = await setup('<input id="field">');
    document.querySelector('#field').oninput = event => { event.target.outerHTML = '<input id="field" value="rejected">'; };
    r = await call('execute', { ...h, step: { op: 'fill', target: target('#field'), value: 'requested' } });
    equal(r.error.code, 'target_changed'); equal(r.dispatched, true);
    await call('cleanup', h);
  });
  await test('a field that the application renders anew with the text is filled', async () => {
    const h = await setup('<form><input id="first"></form>');
    document.querySelector('form').addEventListener('input', event => {
      const { value } = event.target; event.currentTarget.innerHTML = '<input id="second">'; document.querySelector('#second').value = value;
    });
    const r = await call('execute', { ...h, step: { op: 'fill', target: target('form input'), value: 'kept' } });
    assert(r.ok, JSON.stringify(r)); equal([r.data.value, r.data.target.id], ['kept', 'second']); equal(document.querySelector('#second').value, 'kept');
    await call('cleanup', h);
  });
  await test('a node that the focus gives to another row gets no input', async () => {
    const row = target('.row', { entity: { attribute: 'data-row', value: '1' } });
    for (const [html, op] of [
      ['<input class="row" data-row="1">', 'fill'], ['<input class="row" data-row="1">', 'type'], ['<input class="row" data-row="1">', 'press'],
      ['<input class="row" data-row="1" type="date">', 'fill'], ['<select class="row" data-row="1"><option></option><option>2026-01-31</option></select>', 'fill']
    ]) {
      const h = await setup(html);
      const field = document.querySelector('.row'); const seen = [];
      field.onfocus = () => field.setAttribute('data-row', '2');
      for (const type of ['keydown', 'beforeinput', 'input', 'change']) field.addEventListener(type, () => seen.push(type));
      const r = await call('execute', { ...h, step: { op, target: row, value: '2026-01-31', key: 'Enter' } });
      equal([html, op, r.error?.code, r.dispatched, field.value, seen], [html, op, 'target_changed', true, '', []]);
      await call('cleanup', h);
    }
  });
  await test('a field that means something else after the input is not a success', async () => {
    const field = target('input', { entity: { attribute: 'data-row', value: '1' } });
    for (const change of [input => input.setAttribute('data-row', '2'), input => input.after(input.cloneNode())]) {
      const h = await setup('<input data-row="1">');
      const input = document.querySelector('input'); input.oninput = () => change(input);
      const r = await call('execute', { ...h, step: { op: 'fill', target: field, value: 'text' } });
      equal([r.ok, r.error.code, r.dispatched], [false, 'target_changed', true]);
      await call('cleanup', h);
    }
  });
  await test('fill takes what the single command takes', async () => {
    const h = await setup('<select><option value="a">First</option><option value="b">Second</option></select><input type="date"><span class="wrapper"><i></i><input id="inner"></span><div contenteditable="true">old</div>');
    for (const [css, value, expected, read] of [
      ['select', 'Second', 'b', () => document.querySelector('select').value],
      ['[type=date]', '2026-01-31', '2026-01-31', () => document.querySelector('[type=date]').value],
      ['.wrapper', 'inside', 'inside', () => document.querySelector('#inner').value],
      ['[contenteditable]', 'new', 'new', () => document.querySelector('[contenteditable]').textContent]
    ]) {
      const r = await call('execute', { ...h, step: { op: 'fill', target: target(css), value } });
      assert(r.ok, `${css}: ${JSON.stringify(r)}`); equal([css, r.data.value, read()], [css, expected, expected]);
    }
    await call('cleanup', h);
  });
  await test('text reaches an editor whose own field is hidden under its lines', async () => {
    const h = await setup('<div class="monaco-editor" style="position:relative;width:300px;height:60px"><textarea class="inputarea" aria-label="Editor" style="position:absolute;margin:0;padding:0;width:1px;height:1px"></textarea><div style="position:absolute;inset:0;background:#fff">line</div></div>');
    const r = await call('execute', { ...h, step: { op: 'type', target: { by: 'label', value: 'Editor' }, value: 'code' } });
    assert(r.ok, JSON.stringify(r)); equal(document.querySelector('textarea').value, 'code');
    await call('cleanup', h);
  });
  await test('a step whose time is up is not sent and can be sent later', async () => {
    const h = await setup('<button>Save</button>');
    let clicks = 0; document.querySelector('button').onclick = () => clicks++;
    const step = { id: 'late', op: 'click', target: target('button') };
    const late = await call('execute', { ...h, dispatchBeforeMs: Date.now() - 1, step });
    equal([late.error.code, late.dispatched, clicks], ['condition_timeout', false, 0]);
    const r = await call('execute', { ...h, dispatchBeforeMs: Date.now() + 60000, step });
    assert(r.ok, JSON.stringify(r)); equal(clicks, 1);
    await call('cleanup', h);
  });
  await test('nothing is typed once the time is up while the field takes the focus', async () => {
    for (const [html, op, expected] of [
      ['<input>', 'type', 'code'], ['<input>', 'fill', 'code'], ['<input>', 'press', ''], ['<select><option></option><option>code</option></select>', 'fill', 'code']
    ]) {
      const h = await setup(html);
      const field = document.querySelector('#fixture > *'); const seen = [];
      for (const type of ['keydown', 'beforeinput', 'input', 'change']) field.addEventListener(type, () => seen.push(type));
      const step = { id: 'late', op, target: target('#fixture > *'), value: 'code', key: 'a' };
      const dispatchBeforeMs = Date.now() + 200;
      field.onfocus = () => { while (Date.now() < dispatchBeforeMs) { /* busy */ } };
      const late = await call('execute', { ...h, dispatchBeforeMs, step });
      equal([html, op, late.error?.code, late.dispatched, field.value, seen], [html, op, 'condition_timeout', false, '', []]);
      const r = await call('execute', { ...h, dispatchBeforeMs: Date.now() + 60000, step });
      assert(r.ok && seen.length, JSON.stringify(r)); equal([html, op, field.value], [html, op, expected]);
      await call('cleanup', h);
    }
  });
  await test('nothing is clicked once the time is up while the pointer arrives', async () => {
    const h = await setup('<button>Save</button>');
    const seen = [];
    for (const type of ['mousemove', 'pointerdown', 'click']) document.querySelector('button').addEventListener(type, () => seen.push(type));
    const step = { id: 'late', op: 'click', target: target('button') };
    const late = await runtime({ cmd: 'execute', ...h, step, get dispatchBeforeMs() { return seen.length ? 0 : Infinity; } });
    equal([late.error?.code, late.dispatched, seen], ['condition_timeout', false, ['mousemove']]);
    const r = await call('execute', { ...h, dispatchBeforeMs: Date.now() + 60000, step });
    assert(r.ok, JSON.stringify(r)); equal(seen.slice(1), ['mousemove', 'pointerdown', 'click']);
    await call('cleanup', h);
  });
  await test('a long text stops with the time of the step and says how far it got', async () => {
    const h = await setup('<div class="monaco-editor focused"><textarea></textarea></div>');
    const field = document.querySelector('textarea');
    const step = { id: 'long', op: 'type', target: target('textarea'), value: 'line\n'.repeat(20) };
    const r = await runtime({ cmd: 'execute', ...h, step, get dispatchBeforeMs() { return field.value.length > 5 ? 0 : Infinity; } });
    equal([r.error?.code, r.dispatched, field.value], ['execution_timeout', true, 'line\nline']);
    assert(r.error.message.includes('9 of 100 characters'), r.error.message);
    // It may not be sent a second time.
    equal(await call('execute', { ...h, step }), r); equal(field.value, 'line\nline');
    await call('cleanup', h);
  });
  await test('a step says when a success is not quite what was asked for', async () => {
    const h = await setup('<form><input maxlength="3"><button type="button">Close</button></form>');
    const form = document.querySelector('form'); form.onsubmit = () => false;
    const button = document.querySelector('button'); button.onpointerdown = () => button.remove();
    const short = await call('execute', { ...h, step: { op: 'fill', target: target('input'), value: 'abcdef' } });
    equal([short.ok, short.data?.value], [true, 'abc']); assert(short.data.warning?.includes('3 of 6'), JSON.stringify(short.data));
    const entered = await call('execute', { ...h, step: { op: 'press', target: target('input'), key: 'Enter' } });
    equal([entered.data?.defaultPrevented, entered.data?.defaultAction], [false, 'submit']);
    const closed = await call('execute', { ...h, step: { op: 'click', target: target('button') } });
    equal(closed.ok, true); assert(closed.data.note?.includes('no click'), JSON.stringify(closed.data));
    await call('cleanup', h);
  });
  await test('a step that the field refused can be tried again under its own ID', async () => {
    const h = await setup('<select></select>');
    const step = { id: 'choose', op: 'fill', target: target('select'), value: 'b' };
    for (let n = 0; n < 2; n++) {
      const r = await call('execute', { ...h, step });
      equal([r.error.code, r.dispatched], ['invalid_arguments', false]);
    }
    document.querySelector('select').innerHTML = '<option>a</option><option>b</option>';
    const r = await call('execute', { ...h, step });
    assert(r.ok, JSON.stringify(r)); equal(document.querySelector('select').value, 'b');
    await call('cleanup', h);
  });
  await test('fresh current-state observation does not latch a vanished element', async () => {
    const condition = { kind: 'element', target: target('#flash'), state: 'visible' };
    const h = await setup('<button id="fire">Fire</button>', condition);
    const p = await call('condition', h); equal(p.satisfied, false);
    document.querySelector('#fire').onclick = () => {
      const flash = document.createElement('div'); flash.id = 'flash'; flash.textContent = 'seen'; document.getElementById('fixture').append(flash); queueMicrotask(() => flash.remove());
    };
    await call('execute', { ...h, step: { op: 'click', target: target('#fire') } });
    const r = await call('condition', h); equal(r.satisfied, false); equal(r.correlation, 'state_only');
    await call('cleanup', h);
  });
  await test('what matches twice for a moment is not true yet, whatever the condition asks', async () => {
    const toast = state => ({ kind: 'element', target: target('.toast'), state });
    const two = '<p class="toast">Old</p><p class="toast">New</p>';
    const h = await setup(two, toast('visible'));
    const ask = async condition => { const r = await call('condition', { ...h, condition }); assert(r.ok, JSON.stringify(r)); return [r.satisfied, r.issue?.code]; };
    for (const state of ['visible', 'hidden', 'detached']) equal(await ask(toast(state)), [false, 'ambiguous_target']);
    const always = { kind: 'element', target: target('main'), state: 'attached' };
    equal(await ask({ kind: 'all', conditions: [always, toast('visible')] }), [false, 'ambiguous_target']);
    equal(await ask({ kind: 'any', conditions: [toast('visible'), always] }), [true, undefined]);
    const { issue } = await call('condition', { ...h, condition: toast('visible') });
    equal(issue, { code: 'ambiguous_target', stage: 'locating', message: 'Strict locator matched more than one element' });
    document.querySelector('.toast').remove();
    equal(await ask(toast('visible')), [true, undefined]);
    await call('cleanup', h);
  });
  await test('a large page is searched as long as the step has time', async () => {
    const h = await setup(`<main>${'<p><b>row</b></p>'.repeat(4000)}<button>Save</button></main>`);
    const save = { by: 'role', value: 'button', name: 'Save' }, shown = { kind: 'element', target: { by: 'label', value: 'Missing' }, state: 'hidden' };
    let r = await call('execute', { ...h, timeoutMs: 5000, step: { op: 'click', target: save } });
    assert(r.ok, JSON.stringify(r));
    r = await call('condition', { ...h, timeoutMs: 5000, condition: shown });
    equal([r.ok, r.satisfied], [true, true]);
    // Without time left nobody can tell, which is no reason to give up.
    document.querySelector('main').insertAdjacentHTML('beforeend', '<button>Row</button>'.repeat(4000));
    r = await call('execute', { ...h, timeoutMs: 1, step: { op: 'click', target: save } });
    equal([r.error.code, r.dispatched, r.error.retryableBeforeDispatch], ['semantic_budget_exceeded', false, true]);
    r = await call('condition', { ...h, timeoutMs: 1, condition: { ...shown, target: save } });
    equal([r.ok, r.satisfied, r.issue.code], [true, false, 'semantic_budget_exceeded']);
    await call('cleanup', h);
  });
  await test('a condition is checked when asked and not with every change of the page', async () => {
    const h = await setup('<p></p>', { kind: 'element', target: target('#never'), state: 'visible' });
    for (let n = 0; n < 200; n++) { document.querySelector('p').append('x'); if (n % 20 === 0) await new Promise(resolve => setTimeout(resolve, 15)); }
    const r = await call('condition', h);
    equal(r.observation.sampleCount, 2); assert(r.observation.mutationCount > 100, JSON.stringify(r.observation));
    await call('cleanup', h);
  });
  await test('conditions use current values, nullable attributes and any branch evidence', async () => {
    const h = await setup('<input value="yes"><div id="text">Hello world</div>');
    const r = await call('condition', { ...h, condition: { kind: 'any', conditions: [
      { kind: 'valueEquals', target: target('input'), expected: { literal: 'no' } },
      { kind: 'all', conditions: [
        { kind: 'textContains', target: target('#text'), expected: 'world' },
        { kind: 'attributeEquals', target: target('#text'), name: 'missing', expected: { literal: null } }
      ] }
    ] } });
    equal(r.satisfied, true); equal(r.lastObserved.matchedBranches, [1]);
    await call('cleanup', h);
  });
  await test('result conditions preserve JSON pointer escapes and legitimate null', async () => {
    const h = await setup('<p>Read only</p>');
    const resultsMap = { read: { 'a/b': { '~x': null } } };
    const r = await call('condition', { ...h, results: resultsMap, condition: { kind: 'result', stepId: 'read', pointer: '/a~1b/~0x', operator: 'exists' } });
    equal(r.satisfied, true);
    await call('cleanup', h);
  });
  await test('negative conditions are state only and unsupported transition semantics fail closed', async () => {
    const h = await setup('<p>Nothing pending</p>');
    let r = await call('condition', { ...h, condition: { kind: 'element', target: target('#missing'), state: 'hidden' } });
    equal(r.satisfied, true); equal(r.correlation, 'state_only');
    r = await call('condition', { ...h, condition: { kind: 'element', target: target('#missing'), state: 'hidden', semantics: 'transition_since_step_start' } });
    equal(r.error.code, 'unsupported_condition');
    await call('cleanup', h);
  });
  await test('stale page identity and unsupported bare refs cannot dispatch', async () => {
    const h = await setup('<button>Save</button>');
    let r = await call('execute', { ...h, expectedPageEpoch: 'another-page', step: { op: 'click', target: target('button') } });
    equal(r.error.code, 'stale_ref'); equal(r.dispatched, false);
    r = await call('execute', { ...h, step: { op: 'click', target: { by: 'ref', value: '@e1' } } });
    equal(r.error.code, 'unsupported_feature');
    await call('cleanup', h);
  });
  await test('observer registration failure blocks subsequent dispatch', async () => {
    const original = window.MutationObserver;
    try {
      window.MutationObserver = class { observe() { throw new Error('fixture observation failure'); } disconnect() {} };
      const r = await call('prepare', { observationId: 'broken', context, timeoutMs: 100 });
      equal(r.error.code, 'observation_failed');
      const e = await call('execute', { observationId: 'broken', context, step: { op: 'click', target: target('button') } });
      equal(e.error.code, 'observation_failed'); equal(e.dispatched, false);
    } finally { window.MutationObserver = original; }
  });
  await test('UP-T020 semantic replacement cannot silently change active workflow meaning', async () => {
    const h = await setup('<button>Save</button>');
    const original = window.__CONNECTOR_SEMANTIC__;
    try {
      Object.defineProperty(window, '__CONNECTOR_SEMANTIC__', { value: { ...original, version: 'changed' }, configurable: true });
      const r = await call('execute', { ...h, step: { op: 'click', target: target('button') } });
      equal(r.error.code, 'semantic_version_changed'); equal(r.dispatched, false);
    } finally { Object.defineProperty(window, '__CONNECTOR_SEMANTIC__', { value: original, configurable: true }); await call('cleanup', h); }
  });
  await test('cleanup is idempotent and prevents action after cancellation', async () => {
    const h = await setup('<button>Save</button>');
    let clicks = 0; document.querySelector('button').onclick = () => clicks++;
    equal((await call('cleanup', h)).cleaned, true);
    equal((await call('cleanup', h)).cleaned, false);
    const r = await call('execute', { ...h, step: { op: 'click', target: target('button') } });
    equal(r.error.code, 'observation_failed'); equal(clicks, 0);
  });
  await test('expired observation cannot dispatch and releases resources', async () => {
    const h = await setup('<button>Save</button>');
    await call('cleanup', h);
    const p = await call('prepare', { observationId: 'expiring', context, timeoutMs: 10 });
    await new Promise(resolve => setTimeout(resolve, 30));
    const r = await call('execute', { observationId: 'expiring', context: p.context, step: { op: 'click', target: target('button') } });
    equal(r.error.code, 'observation_failed'); equal(r.dispatched, false);
  });
  await test('evidence excludes user values and arbitrary data attributes', async () => {
    const secret = 'do-not-log-secret';
    const h = await setup(`<input type="password" value="${secret}" data-token="${secret}"><div>${secret}</div>`);
    const r = await call('evidence', { ...h, maxBytes: 1024 });
    assert(r.ok, JSON.stringify(r)); assert(!JSON.stringify(r).includes(secret), 'Evidence leaked fixture secret');
    assert(new TextEncoder().encode(JSON.stringify(r)).length <= 1024, 'Evidence exceeded budget');
    await call('cleanup', h);
  });
  await test('sensitive field extraction fails closed before values enter result bindings', async () => {
    for (const html of ['<input type="password" value="secret">', '<input name="access_token" value="secret">', '<div data-sensitive="true"><span>secret</span></div>']) {
      const h = await setup(html);
      const r = await call('execute', { ...h, step: { op: 'query', target: target('input,span'), query: { kind: 'value' } } });
      equal(r.error.code, 'capability_unavailable'); equal(r.dispatched, false);
      assert(!JSON.stringify(r).includes('secret'), 'Query leaked a sensitive fixture value');
      await call('cleanup', h);
    }
  });
  await test('scoped evidence stays within the requested dialog', async () => {
    const h = await setup('<input id="outside"><section role="dialog" aria-label="Selected"><button>Inside</button></section>');
    const r = await call('evidence', { ...h, target: { scope: { by: 'role', value: 'dialog', name: 'Selected' }, by: 'role', value: 'button' }, maxBytes: 2048 });
    equal(r.scope, 'locator_scope'); assert(r.elements.every(element => element.tag !== 'input'), 'Evidence included an outside field');
    await call('cleanup', h);
  });
  await test('evidence does not echo unrecognized custom tag or role strings', async () => {
    const h = await setup('<private-secret role="private-secret"></private-secret>');
    const r = await call('evidence', { ...h, target: target('private-secret'), maxBytes: 2048 });
    assert(!JSON.stringify(r).includes('private-secret'), 'Evidence retained an arbitrary role or tag');
    await call('cleanup', h);
  });
  return { tests: results.length, failures: results.filter(r => !r.passed).length, reactCoverage: window.WorkflowReact ? 'verified' : 'not_run_set_WORKFLOW_REACT_MODULES', results };
}

(async () => {
  const semantic = source('../semantic/core.js');
  const html = readFileSync(join(__dirname, 'fixture.html'));
  const reactBundle = require('./react-fixture.cjs')(process.env.WORKFLOW_REACT_MODULES || join(__dirname, '../../..'));
  const server = createServer((req, res) => {
    if (req.url === '/react-fixture.js' && reactBundle) { res.setHeader('Content-Type', 'text/javascript'); res.end(reactBundle); }
    else { res.setHeader('Content-Type', 'text/html'); res.end(Buffer.concat([html, Buffer.from(reactBundle ? '<script src="/react-fixture.js"></script>' : '')])); }
  });
  await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
  let browser;
  try {
    browser = await playwright[engine].launch({ headless: true });
    const page = await browser.newPage();
    await page.goto(`http://127.0.0.1:${server.address().port}`);
    const result = await page.evaluate(`(async () => { ${semantic}; return (${browserTests.toString()})(${pageModule()}); })()`);
    console.log(JSON.stringify({ layer: 'browser', engine, browser: browser.version(), ...result }, null, 2));
    if (result.failures) process.exitCode = 1;
  } finally {
    await browser?.close();
    await new Promise(resolve => server.close(resolve));
  }
})().catch(error => { console.error(error); process.exitCode = 1; });
