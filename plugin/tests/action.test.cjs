// Runs the shipped page actions on real pages, in Chromium or, with
// CONNECTOR_TEST_BROWSER=webkit, in WebKit; not a native WebView test.
const { test, before, after } = require('node:test');
const assert = require('node:assert/strict');
const { readFileSync } = require('node:fs');
const { join } = require('node:path');
const browsers = require('playwright');
const bundleReact = require('./workflow/react-fixture.cjs');

const read = file => readFileSync(join(__dirname, file), 'utf8');
const HELPERS = `window.clickJs = ${read('../js/click.js')};
window.inputJs = ${read('../js/input.js')};
window.actionJs = ${read('../js/action.js')};
window.dragJs = ${read('../js/drag.js')};
window.locateJs = ${read('../js/locator.js')};
window.textJs = ${read('../js/text.js')};
window.$ = selector => document.querySelector(selector);
window.act = (selector, action) => actionJs($(selector), { action }, clickJs);
window.input = (selector, action, text, key) => inputJs($(selector), { action, text, key }, clickJs);
window.locate = query => locateJs(query, inputJs, clickJs, actionJs);
window.drag = (source, target, options) => dragJs($(source), target.x, target.y,
  { steps: 4, durationMs: 0, dragStrategy: 'auto', target: target.x === undefined ? $(target) : null, ...options }, clickJs);
// Records the types of the events that arrive at a selector, or at the window.
window.events = [];
window.record = (types, selector) => {
  for (const type of types.split(' ')) (selector ? $(selector) : window).addEventListener(type, () => events.push(type), !selector);
};`;
const SEMANTIC = read('../src/semantic/core.js');
// localhost is a secure context, which the semantic runtime needs for its ids.
const URL = 'http://localhost/';

let browser;
let page;
before(async () => {
  browser = await browsers[process.env.CONNECTOR_TEST_BROWSER || 'chromium'].launch();
  page = await browser.newPage({ viewport: { width: 800, height: 600 } });
  await page.route(URL, route => route.fulfill({ contentType: 'text/html', body: '<!doctype html><body style="margin:0"></body>' }));
});
after(() => browser?.close());

async function open(html) {
  await page.goto(URL);
  await page.evaluate(body => { document.body.innerHTML = body; }, html);
  await page.evaluate(SEMANTIC);
  await page.evaluate(HELPERS);
}
const run = code => page.evaluate(code);

// A component with `render(state, setState)`, where the state is `window.state`.
async function openReact(render, state) {
  await open('<div id="root"></div>');
  await page.evaluate(bundleReact(join(__dirname, '../..')));
  await page.evaluate(`{
    const { React: { createElement: h, useState }, ReactDOM } = WorkflowReact;
    const render = ${render};
    ReactDOM.createRoot($('#root')).render(h(() => {
      const [state, setState] = useState(${JSON.stringify(state)});
      window.state = state;
      return render(h, state, setState);
    }));
  }`);
  await page.waitForFunction(() => document.querySelector('#root').firstChild);
}

test('a click opens a menu that only listens to pointerdown', async () => {
  await open('<button id="menu">Menu</button><ul id="list" hidden><li>Open</li></ul>');
  await run(`$('#menu').addEventListener('pointerdown', () => { $('#list').hidden = false; })`);
  await run(`$('#menu').click()`);
  assert.equal(await run(`$('#list').hidden`), true, 'a bare click() does not open it');
  const result = await run(`clickJs($('#menu'))`);
  assert.equal(await run(`$('#list').hidden`), false);
  assert.equal(result.dispatched, true);
  assert.equal(result.mismatch, false);
});

test('a double-click is two whole clicks, then dblclick', async () => {
  await open('<button id="b">Row</button>');
  await run(`record('pointerdown mousedown pointerup mouseup click dblclick', '#b')`);
  await run(`window.details = []; $('#b').addEventListener('click', event => details.push(event.detail))`);
  await run(`clickJs($('#b'), { count: 2 })`);
  const click = ['pointerdown', 'mousedown', 'pointerup', 'mouseup', 'click'];
  assert.deepEqual(await run('events'), [...click, ...click, 'dblclick']);
  assert.deepEqual(await run('details'), [1, 2]);

  await run(`$('#b').addEventListener('click', event => event.currentTarget.remove())`);
  await run('events.length = 0');
  const result = await run(`clickJs($('#b'), { count: 2 })`);
  assert.equal(result.code, 'target_changed');
  assert.equal(result.dispatched, true);
  assert.deepEqual(await run('events'), click, 'nothing goes to an element that is gone');
});

test('the page renders between the events of a click, as it does for a real mouse', { timeout: 60_000 }, async () => {
  await openReact(`(h, state, set) => {
    // Each handler counts on the state that the one before it has set.
    const steps = ['onPointerDown', 'onMouseDown', 'onPointerUp', 'onMouseUp', 'onClick'];
    const chain = steps.map((name, i) => [name, () => state.step === i ? set({ ...state, step: i + 1 }) : events.push(name + ' too early')]);
    return h('div', null,
      h('button', { id: 'chain', ...Object.fromEntries(chain) }, 'Chain'),
      h('button', { id: 'later', onPointerDown: async () => { await null; set({ ...state, armed: true }); }, onClick: () => events.push(state.armed ? 'saved' : 'ignored') }, 'Later'),
      h('input', { readOnly: true, onFocus: () => set({ ...state, open: true }), onClick: () => { events.push(state.open ? 'closes' : 'opens'); set({ ...state, open: !state.open }); } }));
  }`, { step: 0 });
  // Frames and timers may never come in a hidden window.
  await run('window.requestAnimationFrame = window.setTimeout = () => 0');
  for (const selector of ['#chain', '#later', 'input']) await run(`clickJs($('${selector}'))`);
  assert.deepEqual(await run('events'), ['saved', 'closes']);
  assert.equal(await run('state.step'), 5);
});

test('a button that the page renders anew on hover is clicked where it is now', async () => {
  for (const [button, clicked] of [
    [`{ onClick }, 'Save'`, 'save true'],
    // Its id says that it is the same one, although it reads differently.
    [`{ onClick, id: 'save' }, 'Hovered: ' + hovered`, 'save true'],
  ]) {
    // A component made during a render is a new one each time.
    await openReact(`(h, hovered, hover) => {
      const onClick = () => events.push('save ' + hovered);
      const Save = () => h('button', ${button});
      return h('div', { onMouseEnter: () => hover(true) }, h(Save));
    }`, false);
    const result = await run(`clickJs($('button'))`);
    assert.deepEqual([result.error, await run('events')], [undefined, [clicked]], button);
  }
});

test('a target that the page renders anew at every move is clicked', async () => {
  for (const [count, expected] of [[1, ['click']], [2, ['click', 'click', 'dblclick']]]) {
    await openReact(`(h, moves, set) => {
      const Save = () => h('button', { id: WorkflowReact.React.useId(), onClick: () => events.push('click'), onDoubleClick: () => events.push('dblclick') }, 'Save');
      return h('div', { onMouseMove: () => set(moves + 1) }, h(Save));
    }`, 0);
    const result = await run(`clickJs($('button'), { count: ${count} })`);
    assert.deepEqual([result.error, await run('events')], [undefined, expected]);
  }
});

test('a click does not go to another button that took the place of the target', async () => {
  for (const [remounted, rows] of [
    // Only the label tells these icons apart.
    ['the buttons', `['Delete']`], ['the rows around them', `['Ann', 'Bob']`],
  ]) {
    await openReact(`(h, hovered, hover) => {
      const icon = (label, row) => h('button', { key: label, 'aria-label': label, style: { width: 40, height: 20 }, onClick: () => events.push(label + ' ' + row) });
      const Row = ({ name }) => h('p', { style: { margin: 0, height: 30 } }, rows.length > 1 && name, hovered && rows.length === 1 && icon('Edit', name), icon('Delete', name));
      const rows = ${rows};
      return h('div', { onMouseEnter: () => hover(true) }, (hovered && rows.length > 1 ? ['New', ...rows] : rows).map(name => h(Row, { key: name, name })));
    }`, false);
    const result = await run(`clickJs($('button'))`);
    assert.deepEqual([result.code, result.dispatched, await run('events')], ['target_changed', true, []], remounted);
  }
});

test('an id of the app that resembles one of React tells two buttons apart', async () => {
  for (const [id, other] of [['del_r_1_x', 'del_r_2_x'], ['cell:r1:c2', 'cell:r2:c2']]) {
    await open(`<div onmouseenter="this.onmouseenter = null; this.firstChild.remove()">${[id, other].map(id => `<p><button id="${id}" onclick="events.push(this.id)">x</button></p>`).join('')}</div>`);
    const result = await run(`clickJs($('button'))`);
    assert.deepEqual([result.code, await run('events')], ['target_changed', []], id);
  }
});

test('a click that reached nobody is a failure, one that a menu acted on is not', async () => {
  const same = `$('#box').innerHTML = '<button>Save</button>'`;
  await open('<div id="box"><button>Save</button></div>');
  await run(`record('pointerdown pointerup click', '#box'); $('button').addEventListener('mouseenter', event => event.target.remove())`);
  const gone = await run(`clickJs($('button'))`);
  assert.deepEqual([gone.code, gone.dispatched, await run('events')], ['target_changed', true, []]);

  for (const type of ['pointerdown', 'mousedown', 'focusin', 'pointerup', 'mouseup']) {
    await open('<div id="box"><button>Save</button></div>');
    await run(`$('#box').addEventListener('${type}', () => { ${same}; }, { once: true }); record('pointerup click', '#box')`);
    const replaced = await run(`clickJs($('button'))`);
    assert.deepEqual([replaced.code, replaced.dispatched, await run('events')], ['target_changed', true, ['pointerup']], type);
  }

  await open('<ul id="list" style="position:absolute;margin:0"><li>One</li></ul><button style="width:200px;height:60px">Below</button>');
  await run(`$('li').addEventListener('pointerup', () => { events.push('chosen'); $('#list').remove(); }); record('mouseup click', 'button')`);
  const chosen = await run(`clickJs($('li'))`);
  assert.equal(chosen.error, undefined);
  assert.match(chosen.note, /removed or disabled the target during the press/);
  assert.deepEqual(await run('events'), ['chosen', 'mouseup'], 'what was below gets the release, not a click');
});

test('no click begins once the caller has given up', async () => {
  await open('<button id="b">Pay</button><div role="checkbox" aria-checked="mixed" id="all">All</div>');
  await run(`record('pointerdown click dblclick', '#b'); record('click', '#all')`);
  const late = await run(`clickJs($('#b'), { late: () => true })`);
  assert.deepEqual([late.code, await run('events')], ['execution_timeout', []]);
  const halfway = await run(`clickJs($('#b'), { count: 2, late: () => events.includes('click') })`);
  assert.deepEqual([halfway.code, halfway.dispatched], ['execution_timeout', true]);
  assert.deepEqual(await run('events'), ['pointerdown', 'click']);

  await run(`events.length = 0; $('#all').addEventListener('click', event => event.target.setAttribute('aria-checked', 'false'))`);
  const mixed = await run(`actionJs($('#all'), { action: 'check', late: () => events.includes('click') }, clickJs)`);
  assert.deepEqual([mixed.code, mixed.checked, await run('events')], ['execution_timeout', false, ['click']]);
});

test('hover enters every element around the target, and hover-off leaves them', async () => {
  await open('<div id="card"><button id="b">Edit</button></div>');
  await run(`record('mouseenter mouseleave', '#card'); record('mouseover mousemove mouseout click', '#b')`);
  const result = await run(`clickJs($('#b'), { count: 0 })`);
  assert.deepEqual(await run('events.sort()'), ['mouseenter', 'mousemove', 'mouseover']);
  assert.match(result.note, /do not apply CSS :hover/);
  await run('events.length = 0');
  await run(`act('#b', 'hover-off')`);
  assert.deepEqual(await run('events.sort()'), ['mouseleave', 'mouseout']);
});

test('a target below the fold is scrolled into view before it is used', async () => {
  await open('<style>html{scroll-behavior:smooth}</style><div style="height:3000px"></div>'
    + '<div id="panel" style="height:200px;overflow:auto"><div style="height:900px"></div><button id="far">Far</button></div>');
  await run(`window.clicks = []; $('#far').addEventListener('click', event => clicks.push([event.clientX, event.clientY]))`);
  const result = await run(`clickJs($('#far'))`);
  assert.equal(result.mismatch, false);
  assert.equal(result.scrolled, true);
  const [[x, y]] = await run('clicks');
  assert.ok(x > 0 && x < 800 && y > 0 && y < 600, `clicked at ${x}, ${y}`);
  assert.equal(await run(`document.elementFromPoint(${x}, ${y}).id`), 'far');

  await run('scrollTo({ top: 0, behavior: "instant" })');
  assert.equal((await run(`locate({ role: 'button', name: 'Far', action: 'click' })`)).error, undefined);
  assert.equal((await run('clicks')).length, 2);
  await run('scrollTo({ top: 0, behavior: "instant" })');
  assert.deepEqual(await run(`act('#far', 'scroll-into-view')`), { inViewport: true });
});

test('an unreachable target is outside_viewport, a covered one names its cover', async () => {
  await open('<button id="off" style="position:fixed;left:-500px;top:0">Off</button>'
    + '<div style="width:50px;height:20px;overflow:hidden"><button id="cut" style="position:relative;left:200px">Cut</button></div>'
    + '<button id="gone" style="display:none">Gone</button>'
    + '<button id="under" style="position:absolute;top:100px;left:0;width:80px;height:30px">Under</button>'
    + '<div id="cover" style="position:absolute;top:90px;left:0;width:300px;height:80px"></div>');
  await run(`record('pointerover mouseover pointerdown click')`);
  for (const [selector, reason] of [['#off', 'outside_viewport'], ['#gone', 'not_visible']]) {
    for (const call of [`clickJs($('${selector}'))`, `clickJs($('${selector}'), { count: 0 })`, `act('${selector}', 'scroll-into-view')`]) {
      const refused = await run(call);
      assert.deepEqual([refused.code, refused.reason, refused.dispatched], ['not_actionable', reason, false], call);
      assert.doesNotMatch(refused.error, /cover/);
    }
  }
  const off = await run(`locate({ text: 'Off', action: 'click' })`);
  assert.deepEqual([off.code, off.reason], ['not_actionable', 'outside_viewport']);
  assert.deepEqual(await run('events'), []);

  const covered = await run(`locate({ text: 'Under', action: 'click' })`);
  assert.deepEqual([covered.code, covered.reason], ['not_actionable', 'covered']);
  const under = await run(`clickJs($('#under'))`);
  assert.equal(under.mismatch, true);
  assert.equal(under.hit.id, 'cover');
  assert.match(under.warning, /Another element covers/);
});

test('a locator reaches what shows of a wrapped link or a clipped box', async () => {
  // "link" ends the first line and "text" begins the second, so the middle of
  // the box around both is beside the link.
  await open(`<div style="width:240px;font:20px/30px monospace"><i style="display:inline-block;width:170px">Before</i><a id="link" href="#there">link text</a></div>
    <div style="width:60px;height:40px;overflow:hidden"><button id="wide" style="width:600px;height:40px">Wide</button></div>`);
  const middle = `(({ x, y, width, height }) => document.elementFromPoint(x + width / 2, y + height / 2))($('SELECTOR').getBoundingClientRect())`;
  for (const [selector, query] of [['#link', { role: 'link' }], ['#wide', { role: 'button' }]]) {
    assert.notEqual(await run(`${middle.replace('SELECTOR', selector)}?.id`), selector.slice(1), 'the middle is not the target');
    await run(`events.length = 0; record('click', '${selector}')`);
    const clicked = await run(`locate(${JSON.stringify({ ...query, action: 'click' })})`);
    assert.deepEqual([clicked.error, clicked.warning, await run('events')], [undefined, undefined, ['click']], selector);
  }
});

test('elements in an open shadow root are hit there', async () => {
  await open('<x-field id="host"></x-field>');
  await run(`$('#host').attachShadow({ mode: 'open' }).innerHTML = '<button>Go</button><input value="ab">';
    window.root = $('#host').shadowRoot;
    root.querySelector('button').addEventListener('click', () => events.push('clicked'))`);
  assert.equal((await run(`clickJs(root.querySelector('button'))`)).mismatch, false);
  assert.deepEqual(await run('events'), ['clicked']);
  assert.equal((await run(`inputJs(root.querySelector('input'), { action: 'type', text: 'c' })`)).value, 'abc');
  assert.equal((await run(`input('#host', 'fill', 'new')`)).value, 'new', 'a host stands for the field in it');
  assert.equal((await run(`inputJs(document.activeElement, { action: 'press', key: 'Backspace' })`)).defaultAction, 'delete');
  assert.equal(await run(`root.querySelector('input').value`), 'ne');
});

const ARIA = role => `<div id="t" role="${role}" aria-checked="true" tabindex="0">Wi-Fi</div>`;
const TOGGLE = `window.clicks = 0; $('#t').addEventListener('click', ({ currentTarget: t }) => {
  clicks++; t.setAttribute('aria-checked', t.getAttribute('aria-checked') !== 'true');
})`;

for (const role of ['checkbox', 'switch']) {
  test(`check and uncheck read and verify the state of an ARIA ${role}`, async () => {
    await open(ARIA(role));
    await run(TOGGLE);
    for (const act of [action => `act('#t', '${action}')`, action => `locate({ role: '${role}', action: '${action}' })`]) {
      const state = async action => {
        const { checked, changed, error } = await run(act(action));
        return [error, checked, changed, await run('clicks')];
      };
      await run(`$('#t').setAttribute('aria-checked', 'true'); clicks = 0`);
      assert.deepEqual(await state('check'), [undefined, true, false, 0]);
      assert.deepEqual(await state('uncheck'), [undefined, false, true, 1]);
      assert.deepEqual(await state('uncheck'), [undefined, false, false, 1]);
      assert.deepEqual(await state('check'), [undefined, true, true, 2]);
    }
  });
}

test('a mixed checkbox gets the state that was asked for', async () => {
  // The first click of this one leads from mixed to checked.
  await open(ARIA('checkbox').replace('"true"', '"mixed"'));
  await run(TOGGLE);
  assert.equal((await run(`act('#t', 'uncheck')`)).checked, false);
  assert.equal(await run('clicks'), 2);
  await open('<input type="checkbox" id="t">');
  await run(`$('#t').indeterminate = true`);
  assert.equal((await run(`act('#t', 'check')`)).checked, true);
  assert.equal(await run(`$('#t').indeterminate`), false);
});

test('from mixed, a second click goes only to the element that got the first one', async () => {
  const controls = {
    native: `h('input', { type: 'checkbox', checked: on === true, ref: n => { if (n) n.indeterminate = on === 'mixed'; }, onChange: change })`,
    aria: `h('button', { role: 'checkbox', 'aria-checked': on, style: { width: 30, height: 20 }, onClick: change })`,
  };
  const unsure = ['postcondition_failed', false, true];
  for (const [kind, control] of Object.entries(controls)) for (const [then, key, clicked, expected] of [
    ['the element stays', `'kept'`, [1, 1], [undefined, true, false]],
    // The finished item is hidden, and the next one has the same label.
    ['the next item comes', 'item', [1], unsure],
    // On the page, this looks like the next item.
    ['the element is rendered anew', 'on', [1], unsure],
  ]) {
    await openReact(`(h, { item, on }, set) => {
      const change = () => {
        events.push(item);
        set(${then === 'the next item comes'} ? { item: item + 1, on: false } : { item, on: on !== 'mixed' });
      };
      return h('p', { key: String(${key}) }, ${control}, 'Water plants');
    }`, { item: 1, on: 'mixed' });
    const { code, checked, error } = await run(`act('input, button', 'check')`);
    assert.deepEqual([await run('events'), code, checked, /another item/.test(error)], [clicked, ...expected], `${kind}, ${then}: ${error}`);
  }
});

test('a toggle that does not change is a failure that says its state', async () => {
  await open(ARIA('switch'));
  const kept = await run(`act('#t', 'uncheck')`);
  assert.equal(kept.code, 'postcondition_failed');
  assert.equal(kept.checked, true);
  assert.equal(kept.dispatched, true);

  // The effect monitor knows whether the page called its backend meanwhile.
  await run(`window.calls = 0; window.__CONNECTOR_EFFECTS__ = { mark: () => calls, unchangedSince: mark => calls === mark }`);
  assert.equal((await run(`act('#t', 'uncheck')`)).effect, 'none');
  await run(`$('#t').addEventListener('click', () => calls++)`);
  assert.equal((await run(`act('#t', 'uncheck')`)).effect, 'possible');

  // One that is gone has no state, and it was only pressed.
  await open('<button role="switch" onpointerdown="this.remove()">Wi-Fi</button>');
  await run(`Date.now = () => performance.now() * 20`);
  const gone = await run(`act('button', 'check')`);
  assert.equal(gone.code, 'target_changed');
  assert.match(gone.error, /no click event followed/);
});

test('check finds the control behind a label, a wrapper or a hidden input', async () => {
  await open(`<label id="label"><input type="checkbox" id="native" style="position:absolute;opacity:0;width:0;height:0"><span>Accept</span></label>
    <div id="row"><span id="caption">Notify</span><button role="switch" id="switch" aria-checked="false"></button></div>
    <div id="two"><input type="checkbox"><input type="checkbox"></div>
    <label><input type="radio" name="r" id="r1" checked>1</label><label><input type="radio" name="r" id="r2">2</label>
    <input type="checkbox" id="off" disabled><p id="text">Text</p>`);
  await run(`$('#switch').addEventListener('click', event => event.currentTarget.setAttribute('aria-checked', 'true'))`);
  assert.equal((await run(`act('#label', 'check')`)).checked, true);
  assert.equal(await run(`$('#native').checked`), true);
  assert.equal((await run(`act('#native', 'uncheck')`)).checked, false);
  assert.equal((await run(`act('#row', 'check')`)).checked, true);
  assert.equal((await run(`act('#r2', 'check')`)).checked, true);
  assert.equal(await run(`$('#r1').checked`), false);
  for (const [selector, action, code] of [
    ['#two', 'check', 'invalid_arguments'], ['#text', 'check', 'invalid_arguments'],
    ['#r2', 'uncheck', 'invalid_arguments'], ['#off', 'check', 'not_actionable'],
  ]) {
    const refused = await run(`act('${selector}', '${action}')`);
    assert.deepEqual([refused.code, refused.dispatched], [code, false], `${action} ${selector}`);
  }
});

test('a switch that changes a little later is read when it has', async () => {
  await open('<div role="switch" id="t" aria-checked="false">Wi-Fi</div>');
  await run(`$('#t').addEventListener('click', () => {
    $('#t').innerHTML += '<div>Saving</div>';
    setTimeout(() => $('#t').setAttribute('aria-checked', 'true'), 150);
  })`);
  // On a busy machine its limit could come first, so that never comes here.
  await run('Date.now = () => 0');
  const { error, checked, changed } = await run(`act('#t', 'check')`);
  assert.deepEqual({ error, checked, changed }, { error: undefined, checked: true, changed: true });
});

test('changing a checkbox that no user can see gives a warning', async () => {
  await open(`<section style="display:none"><label><input type="checkbox" id="gone">Gone</label></section>
    <label><input type="checkbox" id="styled" style="display:none">Styled</label>
    <div id="wrapper"><input type="checkbox" id="inner" style="display:none">Toggle</div>`);
  for (const [selector, warning] of [['#gone', 'string'], ['#inner', 'string'], ['#styled', 'undefined'], ['#wrapper', 'undefined']]) {
    const result = await run(`act('${selector}', ${selector === '#wrapper' ? "'uncheck'" : "'check'"})`);
    assert.deepEqual([result.error, result.changed, typeof result.warning], [undefined, true, warning], selector);
  }
  assert.match((await run(`act('#gone', 'uncheck')`)).warning, /a user could not have changed it/);
});

test('React keeps what check and select set, or the result says that it did not', async () => {
  const form = `(h, state, setState) => h('form', null,
    h('input', { type: 'checkbox', id: 'c', checked: state.on, onChange: e => setState({ ...state, on: e.target.checked }) }),
    h('input', { type: 'checkbox', id: 'locked', checked: false, onChange: () => {} }),
    h('select', { id: 's', value: state.size, onChange: e => setState({ ...state, size: e.target.value }) }, ['s', 'm', 'l'].map(v => h('option', { key: v }, v))),
    h('select', { id: 'fixed', value: 's', onChange: () => {} }, ['s', 'm'].map(v => h('option', { key: v }, v))))`;
  await openReact(form, { on: false, size: 's' });
  assert.equal((await run(`act('#c', 'check')`)).checked, true);
  assert.equal(await run('state.on'), true);
  assert.equal((await run(`act('#locked', 'check')`)).code, 'postcondition_failed');
  assert.deepEqual((await run(`input('#s', 'select', 'l')`)).selected, ['l']);
  assert.equal(await run('state.size'), 'l');
  const kept = await run(`input('#fixed', 'select', 'm')`);
  assert.equal(kept.code, 'postcondition_failed');
  assert.deepEqual(kept.selected, ['s']);
});

test('check and select read what the page shows for the item after the change', { timeout: 60_000 }, async () => {
  const controls = {
    checkbox: `h('input', { id, type: 'checkbox', checked: on, onChange })`,
    switch: `h('button', { id, role: 'switch', 'aria-checked': on, style: { width: 30, height: 20 }, onClick: onChange })`,
    select: `h('select', { id, value: on ? 'b' : 'a', onChange }, h('option', null, 'a'), h('option', null, 'b'))`,
  };
  for (const [kind, control] of Object.entries(controls)) for (const [then, expected] of [
    ['replaced', 'on'], ['replaced, moved', 'on'], ['reused, moved', 'on'], ['replaced, refused', 'postcondition_failed'],
    // An element of the browser's own keeps the state it was given.
    ['replaced, gone', kind === 'switch' ? 'target_changed' : 'on, with a note'],
    ['reused, gone', 'postcondition_failed'],
  ]) {
    // A component made during a render is a new one each time, so every change
    // replaces the rows, and so does every move of the pointer. Without names
    // for keys, a row is given to the item that is at its place then.
    await openReact(`(h, { turn, done }, set) => {
      const row = (name, key, id = key) => {
        const on = done === name, onChange = () => set({ turn: turn + 1, done: ${then.includes('refused')} ? '' : name });
        return h('li', { key }, ${control}, name);
      };
      const Row = ({ name }) => row(name, undefined, WorkflowReact.React.useId());
      const list = names => h('ul', null, names.map((name, i) => ${then.includes('reused')} ? row(name, i) : h(Row, { key: name, name })));
      const names = ['Milk', 'Bread'], open = names.filter(name => name !== done);
      return h('div', { onMouseMove: () => set({ turn: turn + 1, done }) }, turn, ' turns',
        list('${then}' === 'replaced' || !done ? names : '${then}' === 'reused, moved' ? [...open, done] : open),
        '${then}' === 'replaced, moved' && done && list([done]));
    }`, { turn: 0, done: '' });
    // Only where nothing is to come may the time run out, and there at once.
    await run(`Date.now = () => ${expected === 'on' ? 0 : 'performance.now() * 20'}`);
    const { error, code, checked, selected, note } = await run(kind === 'select' ? `input('select', 'select', 'b')` : `act('ul ${kind === 'switch' ? 'button' : 'input'}', 'check')`);
    const on = checked === true || selected?.[0] === 'b';
    assert.equal(code ?? `${on ? 'on' : 'off'}${note ? ', with a note' : ''}`, expected, `${kind} ${then}: ${error}`);
    if (note) assert.match(note, /replaced or removed/);
    if (code === 'target_changed') assert.match(error, /^The click was sent, but/);
    if (code === 'postcondition_failed') assert.match(error, /another item/);
  }
});

test('an element that only resembles the target is not taken for it', async () => {
  const milk = '<p><input type="checkbox" onchange="update(this)">Milk</p>';
  for (const [html, action, update, expected] of [
    [milk.replace('type', 'checked type'), 'uncheck', 'n => n.parentNode.remove()', 'off, with a note'],
    // The other row was there before, or it is new as well.
    [milk + milk, 'check', 'n => n.parentNode.remove()', 'on, with a note'],
    [milk + milk, 'check', '() => { document.body.innerHTML = document.body.lastChild.outerHTML; }', 'on, with a note'],
    // Either of the two new rows could be the one.
    [milk, 'check', '() => { document.body.innerHTML = document.body.innerHTML.repeat(2); }', 'on, with a note'],
    // The row is still there, but it could show the other item now.
    [milk + milk, 'check', 'n => { n.checked = false; document.body.lastChild.remove(); }', 'maybe another item'],
    [milk, 'check', 'n => { n.checked = false; document.body.append(n.parentNode.cloneNode(true)); }', 'maybe another item'],
    // The row is gone, and a new one reads like it: the next item, or the same one again.
    [milk, 'check', '() => { document.body.innerHTML += ""; }', 'maybe another item'],
    [milk, 'check', 'n => { n.checked = false; }', 'postcondition_failed'],
  ]) {
    await open(html);
    await run(`window.update = ${update}; Date.now = () => performance.now() * 20`);
    const { error, code, checked, note } = await run(`act('input', '${action}')`);
    assert.equal(/another item/.test(error) ? 'maybe another item' : code ?? `${checked ? 'on' : 'off'}${note ? ', with a note' : ''}`, expected, `${html}: ${error}`);
  }
});

test('one of several alike is found again in its own place', async () => {
  for (const control of [
    `h('button', { role: 'switch', 'aria-checked': on === name, style: { width: 30, height: 20 }, onClick: () => set(name) })`,
    `h('select', { value: on === name ? 'b' : 'a', onChange: () => set(name) }, h('option', null, 'a'), h('option', null, 'b'))`,
  ]) {
    await openReact(`(h, on, set) => {
      const Control = ({ name }) => ${control};
      return h('div', null, ['Wi-Fi', 'Bluetooth'].map(name => h('p', { key: name }, name, on === name ? ' is on' : ' is off', h(Control, { name }))));
    }`, '');
    const { error, checked, selected } = await run(control.includes('switch') ? `act('p + p button', 'check')` : `input('p + p select', 'select', 'b')`);
    assert.deepEqual([error, checked ?? selected[0] === 'b', await run('state')], [undefined, true, 'Bluetooth']);
  }
});

test('select goes on with the element that the page shows when it has the focus', async () => {
  const page = shown => `(h, state, set) => {
    const Size = () => h('select', { value: state.size, onChange: e => set({ ...state, size: e.target.value }) }, ['s', 'm'].map(v => h('option', { key: v }, v)));
    return h('div', { onFocus: () => set({ ...state, focused: true }) }, ${shown});
  }`;
  await openReact(page(`h(Size)`), { size: 's' });
  const { error, selected } = await run(`locate({ role: 'combobox', action: 'select', value: 'm' })`);
  assert.deepEqual([error, selected, await run('state.size')], [undefined, ['m'], 'm']);
  await openReact(page(`state.focused ? 'Closed' : h(Size)`), { size: 's' });
  const gone = await run(`input('select', 'select', 'm')`);
  assert.deepEqual([gone.code, await run('state.size')], ['target_changed', 's']);
  assert.match(gone.error, /nothing was chosen/);
  for (const [options, expected] of [['<option>s<option>m', ['m']], ['<option>s', undefined]]) {
    await open(`<select onfocus="this.innerHTML = '${options}'"><option>s<option>m</select>`);
    const { code, selected } = await run(`input('select', 'select', 'm')`);
    assert.deepEqual([code, selected], [expected ? undefined : 'target_changed', expected]);
  }
});

test('select does not wait for a new element that it could not find', { timeout: 30_000 }, async () => {
  const choose = async change => {
    await open(`<select onchange="${change}"><option>s<option>m</select>`);
    await run('Date.now = () => 0');
    return run(`inputJs($('select'), { action: 'select', text: 'm' })`);
  };
  const { selected, note } = await choose('this.remove()');
  assert.deepEqual(selected, ['m']);
  assert.match(note, /replaced or removed/);
  const reset = await choose('this.selectedIndex = 0; this.remove()');
  assert.equal(reset.code, 'target_changed');
  assert.match(reset.error, /^The choice was sent, but/);
});

const SELECT = '<select id="s"><option value="">Pick</option><option value="ca">Canada</option><option value="us" disabled>United States</option></select>';

test('select takes a value or a label and lists the options when neither exists', async () => {
  await open(SELECT);
  await run(`record('input change', '#s')`);
  for (const call of [`input('#s', 'select', 'fr')`, `locate({ role: 'combobox', action: 'select', value: 'fr' })`]) {
    const missing = await run(call);
    assert.deepEqual([missing.code, missing.dispatched], ['invalid_arguments', false]);
    assert.match(missing.error, /"fr".*"ca" \(Canada\)/);
    assert.deepEqual(missing.options[1], { value: 'ca', label: 'Canada' });
  }
  assert.equal((await run(`input('#s', 'select', 'us')`)).reason, 'disabled');
  assert.deepEqual(await run(`[events, $('#s').value]`), [[], '']);

  const { value, label, selected, changed } = await run(`input('#s', 'select', ' Canada ')`);
  assert.deepEqual({ value, label, selected, changed }, { value: 'ca', label: 'Canada', selected: ['ca'], changed: true });
  assert.deepEqual(await run('events'), ['input', 'change']);
  assert.equal((await run(`input('#s', 'select', 'ca')`)).changed, false);
  assert.equal((await run('events')).length, 2, 'nothing is sent when it is selected already');
});

test('select adds to a multiple select, fill replaces its options', async () => {
  await open('<select id="s" multiple><option selected>a</option><option>b</option><option>c</option></select>');
  assert.deepEqual((await run(`input('#s', 'select', 'c')`)).selected, ['a', 'c']);
  assert.deepEqual((await run(`input('#s', 'fill', 'b')`)).selected, ['b']);
});

test('type inserts at the caret or over the selection, fill replaces everything', async () => {
  await open('<input id="i" value="hello world"><textarea id="t">one\ntwo</textarea>');
  assert.equal((await run(`input('#i', 'type', '!')`)).value, 'hello world!', 'without a caret text goes to the end');
  await run(`$('#i').setSelectionRange(5, 5)`);
  assert.equal((await run(`input('#i', 'type', ', new')`)).value, 'hello, new world!');
  assert.equal(await run(`$('#i').selectionStart`), 10);
  await run(`$('#i').setSelectionRange(0, 10)`);
  assert.equal((await run(`input('#i', 'type', 'Big')`)).value, 'Big world!');
  assert.equal((await run(`input('#i', 'fill', 'new')`)).value, 'new');
  await run(`$('#t').setSelectionRange(3, 3)`);
  assert.equal((await run(`input('#t', 'type', '\\nand')`)).value, 'one\nand\ntwo');
});

test('a caller can look at its target again when it has the focus, before anything is written', async () => {
  // Each element stands for another row as soon as it has the focus.
  await open(`<input id="text"><input id="date" type="date"><select id="list"><option>a</option><option>b</option></select>
    <div id="rich" contenteditable="true">hello</div>`);
  await run(`for (const el of document.body.children) { el.dataset.row = 1; el.onfocus = () => { el.dataset.row = 2; }; }
    record('beforeinput input change keydown keyup');
    window.confirmed = (selector, options, row) => inputJs($(selector), { ...options, confirm: () => $(selector).dataset.row === row })`);
  const before = await run('document.body.innerHTML.replaceAll(\'"1"\', \'"2"\')');
  for (const [selector, options] of [
    ['#text', { action: 'fill', text: 'x' }], ['#text', { action: 'type', text: 'x' }], ['#text', { action: 'press', key: 'a' }],
    ['#date', { action: 'fill', text: '2026-02-03' }], ['#list', { action: 'fill', text: 'b' }], ['#rich', { action: 'type', text: 'x' }],
  ]) {
    await run(`document.activeElement.blur(); $('${selector}').dataset.row = 1`);
    const refused = await run(`confirmed('${selector}', ${JSON.stringify(options)}, '1')`);
    assert.deepEqual([refused.code, refused.dispatched], ['target_changed', true], `${options.action} ${selector}`);
  }
  assert.deepEqual(await run('[events, $("#text").value, $("#date").value, $("#list").value]'), [[], '', '', 'a']);
  assert.equal(await run('document.body.innerHTML'), before);
  // The focus did not move this time, so nothing at all was sent.
  assert.equal((await run(`confirmed('#rich', { action: 'type', text: 'x' }, '1')`)).dispatched, false);
  assert.equal((await run(`confirmed('#text', { action: 'fill', text: 'x' }, '2')`)).value, 'x');
});

test('type copes with fields that hide their caret or are cleared on Enter', async () => {
  await open('<input id="n" type="number" value="1"><input id="mail" type="email" value="a@"><input id="chat">');
  assert.equal((await run(`input('#n', 'type', '2.5')`)).value, '12.5');
  assert.equal((await run(`input('#mail', 'type', 'b.c')`)).value, 'a@b.c');
  await run(`$('#chat').addEventListener('keydown', e => { if (e.key === 'Enter') { events.push(e.target.value); e.target.value = ''; } })`);
  assert.equal((await run(`input('#chat', 'type', 'hi\\nyou\\n')`)).value, '');
  assert.deepEqual(await run('events'), ['hi', 'you']);
});

test('Enter and Space do what the real keys do, once', async () => {
  const form = inner => `<form>${inner}</form>`;
  const button = '<button id="ok">OK</button>';
  for (const [html, key = 'Enter', defaultAction = 'submit'] of [
    [form(`<input id="t">${button}`)],
    [form(`<input id="t" readonly><input type="image" id="ok">`)],
    [form(`<input id="t" form="other">${button}`) + '<form id="other"></form><button form="other" id="outside">Outside</button>'],
    [form(`<input id="t"><button id="off" disabled>Off</button>${button}`), 'Enter', null],
    [form(`<input id="t"><input type="date"><button type="button">Not this</button>`)],
    [form('<input id="t"><input type="password">'), 'Enter', null],
    [form(`<input id="t"><input id="must" required>${button}`), 'Enter', 'click'],
    [form(`<input id="t" type="checkbox">${button}`)],
    [form('<input id="t" type="checkbox"><input>'), 'Enter', null],
    // Enter on a <select> submits its form on macOS only.
    [form(`<select id="t"><option>a</option></select>${button}`), 'Enter', process.platform === 'darwin' ? 'submit' : null],
    [form(`<input id="t" onkeydown="return false">${button}`), 'Enter', null],
    [form(`<input id="t" onkeypress="return false">${button}`), 'Enter', null],
    ['<input id="t">', 'Enter', null],
    ['<button id="t">Go</button>', 'Enter', 'click'],
    ['<button id="t">Go</button>', 'Alt+Enter', null],
    ['<a id="t" href="#there">Go</a>', 'Enter', 'click'],
    ['<details><summary id="t">More</summary>text</details>', 'Enter', 'click'],
    ['<textarea id="t">one</textarea>', 'Enter', 'insertLineBreak'],
    ['<textarea id="t" readonly>one</textarea>', 'Enter', null],
    ['<div id="t" contenteditable="true">one</div>', 'Enter', 'insertParagraph'],
    ['<div id="t" contenteditable="plaintext-only">one</div>', 'Enter', 'insertLineBreak'],
    ['<button id="t">Go</button>', ' ', 'click'],
    ['<button id="t" onkeydown="return false">Go</button>', ' ', null],
    ['<button id="t" onkeypress="return false">Go</button>', ' ', 'click'],
    ['<button id="t" onkeyup="return false">Go</button>', ' ', null],
    ['<input id="t" type="checkbox">', ' ', 'click'],
    ['<details><summary id="t">More</summary>text</details>', ' ', 'click'],
    ['<a id="t" href="#there">Go</a>', ' ', null],
    // A handler clicks another element, or this one, which then is not clicked again.
    ...['onkeypress="other.click()"', 'onkeyup="other.click()"', 'onkeyup="this.click()"'].map(handler => [`<button id="other">Other</button><button id="t" ${handler}>Go</button>`, ' ', 'click']),
    ['<button id="other">Other</button><button id="t" onkeypress="other.click()">Go</button>', 'Enter', 'click'],
    [form(`<input id="t" onkeypress="other.click()">${button}`) + '<button id="other">Other</button>'],
    // The first key of the button closes the dialog around it.
    ['<div id="dialog"><button id="t" onclick="document.querySelector(\'#dialog\').remove()">Close</button></div>', 'Enter', 'click'],
  ]) {
    const seen = [];
    for (const real of [true, false]) {
      await open(html);
      await run(`{
        for (const type of ['keydown', 'keypress', 'keyup', 'click', 'input', 'change', 'invalid', 'submit']) {
          addEventListener(type, event => {
            if (event.key === 'Alt') return;
            events.push([type, event.target.id || event.target.tagName, event.charCode || event.inputType || ''].join(' '));
            if (type === 'submit') event.preventDefault();
          }, true);
        }
        const field = $('#t');
        field.focus();
        getSelection().collapse(field, field.isContentEditable ? 1 : 0);
        if (field.setSelectionRange && field.type !== 'checkbox') field.setSelectionRange(3, 3);
      }`);
      if (real) await page.keyboard.press(key.replace(/ $/, 'Space'));
      else assert.equal((await run(`input('#t', 'press', undefined, '${key}')`)).defaultAction, defaultAction, `${key} on ${html}`);
      seen.push(await run(`({ events, page: document.body.innerHTML, state: $('#t') && [$('#t').value, $('#t').checked], hash: location.hash })`));
    }
    assert.deepEqual(seen[1], seen[0], `${key} on ${html}`);
  }
});

test('press Enter says why a form was not submitted', async () => {
  await open('<form><input id="t"><input name="email" type="email" value="x"><button>Send</button></form>');
  const { warning } = await run(`input('#t', 'press', undefined, 'Enter')`);
  assert.match(warning, /^The form was not submitted, because input\[name="email"\] is invalid: \S/);
});

test('press Enter breaks the line in an editor that reads an EditContext', async () => {
  await open('<div id="e" tabindex="0"></div>');
  // WebKit has none; there such an editor uses a textarea.
  if (await run('typeof EditContext') === 'undefined') return;
  await run(`{
    const context = $('#e').editContext = new EditContext({ text: 'ab', selectionStart: 1, selectionEnd: 1 });
    context.addEventListener('textupdate', event => events.push([event.text, event.updateRangeStart, event.updateRangeEnd]));
  }`);
  assert.equal((await run(`input('#e', 'press', undefined, 'Enter')`)).defaultAction, 'insertLineBreak');
  assert.deepEqual(await run('events'), [['\n', 1, 1]]);
});

test('text that ends with Enter is submitted once, after its change event', async () => {
  await open('<form id="f"><input id="q"><button>Search</button></form>');
  await run(`record('input change click', '#f');
    $('#f').addEventListener('submit', event => { event.preventDefault(); events.push('submit ' + $('#q').value); if ($('#q').value === 'bye') $('#f').remove(); else $('#q').value = ''; })`);
  const sent = await run(`input('#q', 'type', 'a\\nb\\r\\n')`);
  assert.deepEqual([sent.error, sent.value, sent.defaultAction], [undefined, '', 'submit']);
  assert.deepEqual(await run('events'), ['input', 'change', 'click', 'submit a', 'input', 'change', 'click', 'submit b']);
  const closed = await run(`input('#q', 'type', 'bye\\n')`);
  assert.deepEqual([closed.error, closed.value], [undefined, 'bye'], 'Enter closed the form, which is what it is for');
});

test('text stops at maxlength, as it does for a user, and the result says so', async () => {
  await open('<input id="i" maxlength="5"><textarea id="t" maxlength="4"></textarea><input id="free" type="number" maxlength="2">');
  await run(`record('keydown input', '#i')`);
  const typed = await run(`input('#i', 'type', 'abcdefg')`);
  assert.deepEqual([typed.value, typed.warning], ['abcde', 'maxlength="5" left no room for 2 of 7 characters']);
  assert.deepEqual(await run('[events.filter(type => type === "keydown").length, events.filter(type => type === "input").length]'), [7, 5]);
  await run(`$('#i').setSelectionRange(1, 3)`);
  assert.deepEqual(await run(`input('#i', 'type', 'XYZ').then(({ value, warning }) => [value, warning])`), ['aXYde', 'maxlength="5" left no room for 1 of 3 characters']);
  // The last place is too small for a character of two code units.
  const filled = await run(`input('#t', 'fill', 'abc\u{1F600}d')`);
  assert.deepEqual([filled.value, filled.warning], ['abc', 'maxlength="4" left no room for 2 of 5 characters']);
  assert.deepEqual(await run(`input('#t', 'fill', 'abcd').then(({ value, warning }) => [value, warning])`), ['abcd', undefined]);
  assert.equal((await run(`input('#free', 'type', '1234')`)).value, '1234', 'a number field has no maxlength');
});

test('typing replaces a number or an email that is selected', async () => {
  for (const [type, value, text] of [['number', '125', '7.5'], ['email', 'a@b.c', 'd@e.f']]) {
    await open(`<input id="i" type="${type}" value="${value}">`);
    assert.equal((await run(`input('#i', 'press', undefined, 'Meta+a')`)).defaultAction, 'selectAll');
    assert.equal((await run(`input('#i', 'type', '${text}')`)).value, text, type);
    await run(`$('#i').blur()`);
    assert.equal((await run(`input('#i', 'type', '1')`)).value, text + '1', `${type}: a field that only gets the focus is not selected`);
  }
});

test('typing into a field that hands the focus on says so', async () => {
  const digit = (id, limit) => `<input id="${id}" ${limit} oninput="this.value = this.value.slice(-1); this.nextElementSibling?.focus()">`;
  await open(digit('one', 'maxlength="1"') + digit('two', 'maxlength="1"'));
  const { value, warning } = await run(`input('#one', 'type', '123')`);
  assert.equal(value, '1');
  assert.match(warning, /no room for 2 of 3 characters; the page moved the focus to input#two after 1 of 3 characters/);
  await open(digit('one', '') + digit('two', ''));
  const lost = await run(`input('#one', 'type', '123')`);
  assert.equal(lost.code, 'postcondition_failed');
  assert.match(lost.error, /moved the focus to input#two after 1 of 3 characters/);
});

test('no input is sent once the caller has given up', async () => {
  await open('<input id="i"><select id="s"><option>a</option><option>b</option></select><div id="e" contenteditable="true">x</div>');
  await run(`record('keydown beforeinput input change')`);
  for (const [selector, options] of [
    ['#i', { action: 'fill', text: 'x' }], ['#i', { action: 'type', text: 'x' }], ['#i', { action: 'press', key: 'Enter' }],
    ['#s', { action: 'select', text: 'b' }], ['#e', { action: 'type', text: 'y' }],
  ]) {
    const { code } = await run(`inputJs($('${selector}'), { ...${JSON.stringify(options)}, late: () => true })`);
    assert.equal(code, 'execution_timeout', `${options.action} ${selector}`);
  }
  assert.deepEqual(await run('events'), []);

  const cut = await run(`inputJs($('#i'), { action: 'type', text: 'abcde', late: () => $('#i').value.length > 2 })`);
  assert.deepEqual([cut.code, cut.dispatched, await run(`$('#i').value`)], ['execution_timeout', true, 'abc']);
  assert.match(cut.error, /after 3 of 5 characters/);
});

test('type and fill edit rich text at the caret', async () => {
  await open('<div id="e" contenteditable="true">hello world</div>');
  assert.equal((await run(`input('#e', 'type', '!')`)).error, undefined);
  assert.equal(await run(`$('#e').textContent`), 'hello world!');
  await run(`getSelection().collapse($('#e').firstChild, 5)`);
  await run(`input('#e', 'type', ', new')`);
  assert.equal(await run(`$('#e').textContent`), 'hello, new world!');
  await run(`input('#e', 'fill', 'fresh')`);
  assert.equal(await run(`$('#e').textContent`), 'fresh');
});

test('a plain text editor gets line breaks where the real keys make them', async () => {
  for (const style of ['', 'white-space:pre-wrap']) for (const [action, start] of [['type', 'one'], ['fill', '']]) {
    const seen = [];
    for (const real of [true, false]) {
      await open(`<div id="e" contenteditable="plaintext-only" style="${style}">${real ? start : 'one'}</div>`);
      await run(`$('#e').focus(); getSelection().selectAllChildren($('#e')); getSelection().collapseToEnd()`);
      if (real) for (const key of ['a', 'Enter', 'Enter', 'b']) await page.keyboard.press(key);
      else assert.equal((await run(`input('#e', '${action}', 'a\\r\\n\\nb')`)).error, undefined);
      seen.push(await run(`$('#e').innerHTML`));
    }
    assert.equal(seen[1], seen[0], `${action} ${style}`);
  }
  // An element of the editor may have the focus itself.
  await open('<div contenteditable="plaintext-only"><span tabindex="0">one</span></div>');
  await run(`getSelection().collapse($('span'), 1)`);
  assert.equal((await run(`input('span', 'press')`)).defaultAction, 'insertLineBreak');
});

test('typing into a field that reformats its value builds on what it shows', async () => {
  await openReact(`(h, state, setState) => h('input', { id: 'i', value: state, onChange: e => setState(e.target.value.toUpperCase()) })`, '');
  assert.equal((await run(`input('#i', 'type', 'ab')`)).error, 'Input value did not persist after event processing');
  assert.equal(await run('state'), 'AB');
});

test('typed characters are the keys of a US keyboard', async () => {
  await open('<input id="i">');
  await run(`window.keys = [];
    $('#i').addEventListener('keydown', e => keys.push([e.key, e.code, e.keyCode, e.shiftKey]));
    $('#i').addEventListener('keypress', e => keys.push(e.charCode))`);
  await run(`input('#i', 'type', 'aA1!é')`);
  assert.deepEqual(await run('keys'), [
    ['a', 'KeyA', 65, false], 97, ['A', 'KeyA', 65, true], 65,
    ['1', 'Digit1', 49, false], 49, ['!', 'Digit1', 49, true], 33, ['é', '', 0, false], 233,
  ]);
});

test('fill sets pickers to a value they can hold and names the format otherwise', async () => {
  for (const [type, value, wrong, format] of [
    ['date', '2026-02-03', '03/02/2026', /YYYY-MM-DD/],
    ['time', '08:30', '8.30', /HH:MM/],
    ['datetime-local', '2026-02-03T08:30', '2026-02-03', /YYYY-MM-DDTHH:MM/],
    ['color', '#ff8800', 'orangeish', /#rrggbb/],
    ['range', '40', '400', /a number from 0 to 100/],
    ['number', '-1.5', 'abc', /a number/],
  ]) {
    await open(`<input id="i" type="${type}">`);
    // Not every engine has every type; it shows a text field instead.
    if (await run(`$('#i').type`) !== type) continue;
    await run(`record('input change', '#i')`);
    const refused = await run(`input('#i', 'fill', '${wrong}')`);
    assert.deepEqual([refused.code, refused.dispatched], ['invalid_arguments', false], type);
    assert.match(refused.error, format);
    assert.deepEqual(await run('events'), [], type);
    assert.equal((await run(`input('#i', 'fill', '${value}')`)).value, value, type);
    assert.deepEqual(await run('events'), ['input', 'change'], type);
    if (type !== 'number') assert.match((await run(`input('#i', 'type', '1')`)).error, /use fill with/, type);
  }
});

test('a field that takes no text says what to use instead', async () => {
  await open('<input id="check" type="checkbox"><input id="file" type="file"><button id="b">B</button><select id="s"></select>');
  for (const [selector, action, hint] of [
    ['#check', 'fill', /use check or uncheck/], ['#file', 'fill', /cannot choose files/], ['#b', 'type', /not a text field/],
    ['#s', 'type', /use select or fill/],
  ]) {
    const refused = await run(`input('${selector}', '${action}', 'x')`);
    assert.deepEqual([refused.code, refused.reason, refused.dispatched], ['not_actionable', 'not_editable', false], selector);
    assert.match(refused.error, hint);
  }
});

const BOARD = '<style>div{width:60px;height:40px}</style><div id="card" draggable="true">Card</div><div id="zone" style="margin-top:60px">Zone</div>';
const DND = 'pointerdown pointerup pointercancel dragstart dragenter dragleave dragover drop dragend';
const once = list => list.filter((type, i) => type !== list[i - 1]);

test('an HTML5 drag drops only where dragover was accepted, and always ends', async () => {
  await open(BOARD);
  await run(`record('${DND}')`);
  const rejected = await run(`drag('#card', '#zone')`);
  assert.deepEqual([rejected.code, rejected.dropped, rejected.dispatched], ['postcondition_failed', false, true]);
  let events = await run('events');
  assert.equal(events.includes('drop'), false);
  assert.deepEqual(events.slice(0, 3), ['pointerdown', 'dragstart', 'pointercancel']);
  assert.equal(events.at(-1), 'dragend');

  await run(`events.length = 0; window.dropped = null;
    $('#card').addEventListener('dragstart', e => e.dataTransfer.setData('text/plain', 'card'));
    $('#zone').addEventListener('dragover', e => e.preventDefault());
    $('#zone').addEventListener('drop', e => { dropped = e.dataTransfer.getData('text/plain'); })`);
  const { strategy, dropped, sourceTag, targetTag, error } = await run(`drag('#card', '#zone')`);
  assert.deepEqual({ strategy, dropped, sourceTag, targetTag, error }, { strategy: 'html5dnd', dropped: true, sourceTag: 'div', targetTag: 'div', error: undefined });
  assert.equal(await run('dropped'), 'card');
  events = await run('events');
  assert.deepEqual(events.slice(-3), ['dragover', 'drop', 'dragend']);
});

test('drop and dragend get the effect that a real drag has', async () => {
  // [set in dragstart, set in dragover, effect that dragend sees], as a real
  // mouse has it in Chromium and WebKit.
  for (const [allowed, chosen, effect] of [
    [null, null, 'copy'], ['all', 'move', 'move'], ['move', null, 'move'], ['copyMove', null, 'move'], ['copyLink', 'link', 'link'],
    ['link', null, 'link'], [null, 'copyMove', 'copy'], ['grab', null, 'copy'],
    [null, 'none', 'none'], ['none', null, 'none'], ['move', 'copy', 'none'], ['copy', 'link', 'none'],
  ]) {
    await open(BOARD);
    await run(`{
      const [allowed, chosen] = ${JSON.stringify([allowed, chosen])};
      const note = event => events.push([event.type, event.dataTransfer.effectAllowed, event.dataTransfer.dropEffect].join(' '));
      $('#card').addEventListener('dragstart', event => { note(event); if (allowed) event.dataTransfer.effectAllowed = allowed; });
      $('#zone').addEventListener('dragover', event => { event.preventDefault(); if (chosen) event.dataTransfer.dropEffect = chosen; });
      $('#zone').addEventListener('drop', event => { note(event); event.dataTransfer.dropEffect = 'link'; event.dataTransfer.effectAllowed = 'none'; });
      $('#card').addEventListener('dragend', note);
    }`);
    const { dropped, code, error } = await run(`drag('#card', '#zone')`);
    const [start, ...rest] = await run('events');
    const what = `effectAllowed ${allowed}, dropEffect ${chosen}`;
    const kept = allowed === 'grab' ? 'all' : allowed || 'all';
    assert.equal(start, 'dragstart uninitialized none');
    assert.deepEqual(rest, effect === 'none' ? [`dragend ${kept} none`] : [`drop ${kept} ${effect}`, `dragend ${kept} ${effect}`], what);
    assert.deepEqual([dropped, code], effect === 'none' ? [false, 'postcondition_failed'] : [true, undefined], what);
    if (effect === 'none') assert.match(error, new RegExp(`dropEffect is "${chosen || 'none'}" and effectAllowed "${kept}"`), what);
  }
});

test('a drag that is refused at its end says when the page may have changed on the way', async () => {
  await open(BOARD);
  const past = `drag('#card', { x: 30, y: 400 })`;
  const untouched = await run(past);
  assert.match(untouched.error, /no dragover handler called preventDefault\)$/);
  await run(`$('#zone').addEventListener('dragover', event => { event.preventDefault(); $('#zone').after($('#card')); })`);
  const sorted = await run(past);
  assert.deepEqual([sorted.code, sorted.dropped], ['postcondition_failed', false]);
  assert.match(sorted.error, /accepted the drag on the way there.*take a new snapshot/);
});

test('a drag ends without a drop once the caller has given up', async () => {
  await open(BOARD);
  await run(`record('${DND}'); $('#zone').addEventListener('dragover', event => event.preventDefault())`);
  for (const [first, last] of [['dragover', ['dragover', 'dragleave', 'dragend']], ['pointercancel', ['pointercancel', 'dragend']]]) {
    await run('events.length = 0');
    const late = await run(`drag('#card', '#zone', { late: () => events.includes('${first}') })`);
    assert.deepEqual([late.code, late.dropped, late.dispatched], ['execution_timeout', false, true]);
    assert.deepEqual((await run('events')).slice(-last.length), last);
  }
  // The time may also run out while the drag rests at its end.
  await run('events.length = 0');
  const arrived = await run(`drag('#card', '#zone', { late: () => events.filter(type => type === 'dragover').length === 4 })`);
  assert.deepEqual([arrived.code, (await run('events')).includes('drop')], ['execution_timeout', false]);

  await run(`events.length = 0; addEventListener('pointerup', event => events.push(event.target.id))`);
  const back = await run(`(moves => drag('#card', '#zone', { dragStrategy: 'pointer', late: () => moves++ > 2 }))(0)`);
  assert.deepEqual([back.code, back.dropped], ['execution_timeout', false]);
  assert.deepEqual(await run('events'), ['pointerdown', 'pointerup', 'card'], 'the button is released where it was pressed');
});

test('a pointer drag is released only after the page has rendered the last move', async () => {
  await openReact(`(h, x, setX) => h('div', { id: 'slider', style: { height: 40 }, onPointerMove: event => setX(event.clientX), onPointerUp: () => events.push(x) })`, 0);
  // As on a busy machine, each timer is due before the page can render.
  await run(`{
    const set = setTimeout;
    window.setTimeout = (fn, ms) => { set(fn, ms); for (const due = Date.now() + ms; Date.now() <= due;); };
  }`);
  await run(`drag('#slider', { x: 700, y: 20 }, { steps: 1 })`);
  assert.deepEqual(await run('events'), [700]);
});

test('a page that shows its drop area during the drag gets the drop', async () => {
  await open(BOARD);
  await run(`document.addEventListener('dragenter', () => setTimeout(() => {
    if ($('#area')) return;
    document.body.insertAdjacentHTML('beforeend', '<div id="area" style="position:fixed;inset:0;width:auto;height:auto"></div>');
    $('#area').addEventListener('dragover', e => e.preventDefault());
    $('#area').addEventListener('drop', () => events.push('dropped'));
  }))`);
  assert.equal((await run(`drag('#card', '#zone', { steps: 1 })`)).dropped, true);
  assert.deepEqual(await run('events'), ['dropped']);
});

test('a cancelled dragstart goes on as a pointer drag, unless HTML5 was asked for', async () => {
  await open(BOARD);
  await run(`$('#card').addEventListener('dragstart', e => e.preventDefault()); record('${DND} pointermove')`);
  assert.equal((await run(`drag('#card', '#zone')`)).strategy, 'pointer');
  assert.deepEqual(once(await run('events')), ['pointerdown', 'dragstart', 'pointermove', 'pointerup']);
  await run('events.length = 0');
  const refused = await run(`drag('#card', '#zone', { dragStrategy: 'html5dnd' })`);
  assert.equal(refused.code, 'postcondition_failed');
  assert.match(refused.error, /cancelled dragstart/);
  assert.deepEqual(await run('events'), ['pointerdown', 'dragstart', 'pointerup']);
});

test('a drag reaches a target that does not fit into the viewport with its source', async () => {
  await open('<div id="a" style="width:60px;height:40px">A</div><div style="height:2500px"></div><div id="z" style="width:60px;height:40px">Z</div>');
  await run(`window.at = {}; for (const type of ['pointerdown', 'pointerup']) addEventListener(type, e => { at[type] = e.target.id; })`);
  assert.equal((await run(`drag('#a', '#z')`)).error, undefined);
  assert.deepEqual(await run('at'), { pointerdown: 'a', pointerup: 'z' });
  await run('scrollTo(0, 0)');
  assert.deepEqual(await run(`drag('#a', { x: 30, y: 300 }).then(({ from, to }) => ({ from, to }))`), { from: { x: 30, y: 20 }, to: { x: 30, y: 300 } });
});

test('a drag that cannot start sends nothing and names the end that failed', async () => {
  await open('<div id="a">A</div><div id="gone" style="display:none">G</div>');
  await run(`record('pointerdown')`);
  for (const [call, reason, what] of [
    [`drag('#gone', '#a')`, 'not_visible', /^Drag source has no visible box/],
    [`drag('#a', '#gone')`, 'not_visible', /^Drop target has no visible box/],
    [`drag('#a', { x: 5000, y: 5 })`, 'outside_viewport', /^Drop point is outside the viewport/],
  ]) {
    const refused = await run(call);
    assert.deepEqual([refused.code, refused.reason, refused.dispatched], ['not_actionable', reason, false], call);
    assert.match(refused.error, what);
  }
  assert.deepEqual(await run('events'), []);
});

test('a locator names a field for a secret but does not repeat a marked secret', async () => {
  await open('<input id="api-token" aria-label="API token" title="From your account"><button><i data-sensitive="true">s3cret</i></button>');
  const field = (await run(`locate({ label: 'API token' })`)).matched;
  assert.deepEqual([field.name, field.description, field.text], ['API token', 'From your account', '[redacted]']);
  const missed = await run(`locate({ role: 'textbox', name: 'Token of the API' })`);
  assert.deepEqual(missed.candidates.map(candidate => candidate.name), ['API token']);
  const button = (await run(`locate({ role: 'button' })`)).matched;
  assert.deepEqual([button.name, button.text], ['[redacted]', '[redacted]']);
});

test('of several matches the first visible one is meant, and the choice is reported', async () => {
  await open('<button id="hidden" style="display:none">Save</button><button id="b1">Save</button><button id="b2">Save</button><p id="p">Text</p>');
  const pick = async (selector, strategy) => JSON.parse(await run(
    `(({ el, ...rest }) => JSON.stringify({ id: el && el.id, ...rest }))(textJs.pick(${JSON.stringify(selector)}, '${strategy}'))`));
  for (const [selector, strategy] of [['button', 'css'], ['//button', 'xpath'], ['Save', 'text']]) {
    const picked = await pick(selector, strategy);
    assert.deepEqual([picked.id, picked.count, picked.only], ['b1', 3, false], strategy);
    assert.match(picked.warning, /3 elements match; used the first visible one/);
  }
  assert.deepEqual(await pick('#hidden, #b1', 'css').then(({ id, only }) => ({ id, only })), { id: 'b1', only: true });
  assert.equal((await pick('//p/text()', 'xpath')).id, 'p', 'a text node means its element');
  assert.deepEqual(await pick('#hidden', 'css'), { id: 'hidden', count: 1, only: false });
  assert.deepEqual(await pick('#none', 'css'), { id: null, count: 0, only: false });
  for (const [selector, strategy] of [['div[', 'css'], ['//p[', 'xpath'], ['count(//p)', 'xpath']]) {
    const refused = await run(`textJs.pick(${JSON.stringify(selector)}, '${strategy}')`);
    assert.deepEqual([refused.code, refused.dispatched], ['invalid_arguments', false], selector);
  }
});
