// How the CLI marks the element of a stored ref, on real pages in Chromium or,
// with CONNECTOR_TEST_BROWSER=webkit, in WebKit. The CLI's own tests have no page.
const { test, before, after } = require('node:test');
const assert = require('node:assert/strict');
const { readFileSync } = require('node:fs');
const { join } = require('node:path');
const browsers = require('playwright');

const FILE = 'crates/cli/src/commands/interact.rs';
const source = readFileSync(join(__dirname, '../..', FILE), 'utf8');
const MARK = source.match(/const MARK_JS: &str = r#"([\s\S]*?)"#;/)?.[1];
assert.ok(MARK, `${FILE} has no \`const MARK_JS: &str = r#"..."#;\`. If the script has a new name or form, change this test as well.`);

let browser;
before(async () => { browser = await browsers[process.env.CONNECTOR_TEST_BROWSER || 'chromium'].launch(); });
after(() => browser?.close());

// `mark` returns the selector for an element, `at` the id of what one leads to.
async function run(body) {
  const page = await browser.newPage();
  await page.setContent('<button id="a">A</button><button id="b">B</button><div id="host"></div>');
  const result = await page.evaluate(`(() => {
    const mark = el => { ${MARK} };
    const at = selector => document.querySelector(selector)?.id;
    const $ = id => document.getElementById(id);
    ${body}
  })()`);
  await page.close();
  return result;
}

test('commands that use one element at the same time do not lose it', async () => {
  assert.deepEqual(await run(`return [mark($('a')), mark($('a'))].map(at);`), ['a', 'a']);
});

test('every element has a mark of its own, also where Math.random is fixed', async () => {
  const marks = await run(`Math.random = () => 0.5; return [mark($('b')), mark($('a'))].map(at);`);
  assert.deepEqual(marks, ['b', 'a']);
});

test('marking again after the page has copied the element leads no command to the wrong one', async () => {
  for (const place of ['before', 'after']) for (const marked of ['original', 'copy']) {
    const [first, second] = await run(`
      const original = $('a'), first = mark(original), copy = original.cloneNode(true);
      copy.id = 'copy';
      original.${place}(copy);
      return [first, mark(${marked})].map(at);`);
    const what = `copy ${place} the original, ${marked} marked again`;
    assert.notEqual(first, 'copy', what);
    assert.equal(second, marked === 'copy' ? 'copy' : 'a', what);
  }
});

test('there is no selector for an element in a shadow tree', async () => {
  const selector = await run(`
    mark($('a'));
    const copy = $('a').cloneNode(true);
    $('host').attachShadow({ mode: 'open' }).append(copy);
    return mark(copy);`);
  assert.equal(selector, null);
});
