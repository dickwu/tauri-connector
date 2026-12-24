// Runs the shipped element lookup in Chromium; not a native WebView test.
const { test, before, after } = require('node:test');
const assert = require('node:assert/strict');
const { readFileSync } = require('node:fs');
const { join } = require('node:path');
const { chromium } = require('playwright');
const { pageScript, stubHost } = require('./semantic/page-script.cjs');

const read = file => readFileSync(join(__dirname, file), 'utf8');
const FIND = read('../js/find.js');
const TEXT = read('../js/text.js');
// localhost is a secure context, which the semantic runtime needs for its ids.
const URL = 'http://localhost/';

let browser;
let page;
before(async () => {
  browser = await chromium.launch();
  page = await browser.newPage();
  await page.addInitScript(stubHost);
  await page.route(URL, route => route.fulfill({ contentType: 'text/html', body: '<!doctype html><body></body>' }));
});
after(() => browser?.close());

const run = query => page.evaluate(`(${FIND})(${JSON.stringify({ strategy: 'css', target: 'text', limit: 20, ...query })}, (${TEXT}))`);
async function find(html, query) {
  await page.goto(URL);
  await page.evaluate(body => { document.body.innerHTML = body; }, html);
  await page.evaluate(pageScript());
  return run(query);
}
const ids = result => result.elements.map(element => element.id);

test('text finds the innermost elements, however their whitespace is written', async () => {
  const html = '<main id="main"><section id="section"><button id="save">Save&nbsp;all\n  files</button>'
    + '<p id="split">Save <b>all</b> files</p></section><script id="code">"Save all files"</script>'
    + '<p id="gone" style="display:none">Save all files</p></main>';
  const result = await find(html, { strategy: 'text', selector: 'Save  all files' });
  assert.deepEqual(ids(result), ['save', 'split', 'gone']);
  assert.equal(result.count, 3);
  assert.equal(result.truncated, false);
  assert.equal(result.elements[0].text, 'Save all files');
  assert.deepEqual(result.elements.map(element => element.visible), [true, true, false]);
});

test('regex on text or markup finds the innermost elements, on attributes every element', async () => {
  const html = '<div id="list" class="panel"><div id="row" class="row panel"><button id="save" data-kind="Primary">Save</button>'
    + '<button id="cancel">Cancel</button></div></div>';
  assert.deepEqual(ids(await find(html, { strategy: 'regex', selector: '^(save|cancel)$' })), ['save', 'cancel']);
  assert.deepEqual(ids(await run({ strategy: 'regex', selector: 'Save ?Cancel' })), ['row'], 'text split over two children');
  assert.deepEqual(ids(await run({ strategy: 'regex', target: 'all', selector: 'data-kind="primary"' })), ['save']);
  assert.deepEqual(ids(await run({ strategy: 'regex', target: 'attr', selector: 'data-kind=primary' })), ['save']);
  assert.deepEqual(ids(await run({ strategy: 'regex', target: 'class', selector: '\\bpanel\\b' })), ['list', 'row']);
  assert.deepEqual(ids(await run({ strategy: 'regex', target: 'id', selector: '^(row|save)$' })), ['row', 'save']);
  // The pattern of a snapshot search says so when it ignores case.
  assert.deepEqual(ids(await run({ strategy: 'regex', selector: '(?i)^SAVE$|^cancel' })), ['save', 'cancel']);
  assert.deepEqual(ids(await run({ strategy: 'regex', target: 'class', selector: '(?i)^PANEL' })), ['list']);
});

test('css and xpath list elements in document order, and xpath nodes stand for their element', async () => {
  const html = '<form id="form"><input name="id"><svg id="icon" class="big"><path d="M0 0"/></svg><a id="link" href="/x">Go<i></i>on</a></form>';
  const css = await find(html, { selector: 'form, svg' });
  assert.deepEqual(css.elements.map(({ tag, id, className }) => ({ tag, id, className })), [
    { tag: 'form', id: 'form', className: null },
    { tag: 'svg', id: 'icon', className: 'big' }
  ]);
  assert.deepEqual(ids(await run({ strategy: 'xpath', selector: '//a/text() | //a/@href | //a' })), ['link']);
});

test('a limit bounds the list but not the count', async () => {
  const html = Array.from({ length: 30 }, (_, i) => `<li id="li${i}">Row</li>`).join('');
  const result = await find(html, { selector: 'li', limit: 2 });
  assert.deepEqual(ids(result), ['li0', 'li1']);
  assert.equal(result.count, 30);
  assert.equal(result.truncated, true);
  const none = await run({ selector: 'li', limit: 0 });
  assert.deepEqual([none.count, none.truncated, none.elements], [30, true, []]);
  assert.deepEqual(await run({ selector: 'table' }), { count: 0, truncated: false, elements: [] });
});

test('each entry is the one a snapshot makes, and leads to its own element only', async () => {
  const html = '<ul><li><button id="open">Open</button></li><li><button id="open">Open</button></li></ul>'
    + '<svg><foreignObject><button>In a drawing</button></foreignObject></svg>'
    + `<button>${'x'.repeat(70000)}</button><button data-sensitive="true">4111</button>`
    + '<input id="api-token" aria-label="API token"><a tabindex="0">No role</a>';
  const targets = 'button, input, a';
  const { elements } = await find(html, { selector: targets });
  const entries = elements.map(element => element.entry);
  assert.equal(await page.evaluate(() => document.querySelector('[data-connector-ref]')), null, 'nothing is written into the page');
  const check = () => page.evaluate(([entries, targets]) => entries.map((entry, i) => {
    const own = document.querySelectorAll(targets)[i], selected = document.querySelectorAll(entry.selector);
    return {
      byIdentity: window.__CONNECTOR_SEMANTIC__.resolveRef(entry.identity, {}) === own,
      bySelector: selected.length === 1 && selected[0] === own
    };
  }), [entries, targets]);
  assert.deepEqual(await check(), Array(7).fill({ byIdentity: true, bySelector: true }));
  const { refs } = await page.evaluate(() => window.__CONNECTOR_SNAPSHOT__({ mode: 'ai' }));
  const withoutSelector = ({ selector, ...entry }) => entry;
  assert.deepEqual(entries.map(withoutSelector), Object.values(refs).map(withoutSelector));
  await page.evaluate(() => { document.querySelector('button').textContent = 'Delete'; });
  assert.equal((await check())[0].byIdentity, false, 'a button that now does something else is stale');
});

test('an element has the same ref here and in a snapshot, whichever comes first', async () => {
  const snapshot = () => page.evaluate(() => Object.entries(window.__CONNECTOR_SNAPSHOT__({ mode: 'ai' }).refs).map(([ref, { name }]) => [name, ref]));
  const found = result => result.elements.map(({ text, ref }) => [text, ref]);
  assert.deepEqual(found(await find('<button>Save</button><p>Text</p>', { selector: 'body > *', refStart: 40 })), [['Save', 'e40'], ['Text', 'e41']]);
  await page.evaluate(() => { document.body.insertAdjacentHTML('afterbegin', '<button>Open</button>'); });
  assert.deepEqual(await snapshot(), [['Open', 'e42'], ['Save', 'e40']]);
  assert.deepEqual(found(await run({ selector: 'body > *', refStart: 0 })), [['Open', 'e42'], ['Save', 'e40'], ['Text', 'e41']]);
});

test('a hidden element gets a ref that finds it, shown or not', async () => {
  const { elements: [{ entry, visible }] } = await find('<div style="display:none"><button>Undo</button></div>', { selector: 'button' });
  assert.equal(visible, false);
  const resolves = () => page.evaluate(id => Boolean(window.__CONNECTOR_SEMANTIC__.resolveRef(id, {})), entry.identity);
  assert.equal(await resolves(), true);
  await page.evaluate(() => { document.querySelector('div').style.display = ''; });
  assert.equal(await resolves(), true);
});

test('malformed queries are rejected as arguments', async () => {
  await find('<p>Text</p>', { selector: 'p' });
  for (const query of [
    { selector: 'p[' },
    { strategy: 'xpath', selector: '//p[' },
    { strategy: 'xpath', selector: 'count(//p)' },
    { strategy: 'regex', selector: '(' },
    { strategy: 'regex', selector: 'Save|(?i)cancel' }
  ]) {
    const result = await run(query);
    assert.equal(result.code, 'invalid_arguments', JSON.stringify(query));
    assert.equal(result.dispatched, false);
    assert.ok(result.error.includes(JSON.stringify(query.selector)), result.error);
  }
});

test('connector UI is never listed, and a page without the runtime says so', async () => {
  const html = '<button id="app">Pick</button><div data-connector-picker-ui data-connector-owned="picker"><button id="own">Pick</button></div>';
  assert.deepEqual(ids(await find(html, { selector: 'button' })), ['app']);
  assert.deepEqual(ids(await run({ strategy: 'text', selector: 'Pick' })), ['app']);
  await page.goto(URL);
  assert.equal((await run({ selector: 'body' })).code, 'runtime_missing');
});
