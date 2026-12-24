// Browser contract checks, in Chromium or the browser CONNECTOR_TEST_BROWSER
// names; these are not claimed as native WebView evidence.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const playwright = require('playwright');

const engine = process.env.CONNECTOR_TEST_BROWSER || 'chromium';
if (!['chromium', 'webkit'].includes(engine)) throw new Error(`CONNECTOR_TEST_BROWSER must be chromium or webkit, not ${engine}`);
const SEMANTIC = fs.readFileSync(require.resolve('../semantic/core.js'), 'utf8');
const GEOMETRY = fs.readFileSync(require.resolve('./geometry.js'), 'utf8');
const checks = [];
const check = (name, run) => checks.push([name, run]);

let browser;
async function open(html, { width = 800, height = 600, deviceScaleFactor = 1 } = {}) {
  const page = await browser.newPage({ viewport: { width, height }, deviceScaleFactor });
  await page.route('**/*', route => route.fulfill({ contentType: 'text/html', body: route.request().url().endsWith('/frame')
    ? '<!doctype html><style>body{margin:0}input{position:absolute;left:10px;top:20px;width:50px;height:10px;box-sizing:border-box}</style><input type="password">'
    : '<!doctype html><html><body></body></html>' }));
  await page.goto('http://127.0.0.1/');
  await page.setContent(`<!doctype html><style>body{margin:0}</style>${html}`, { waitUntil: 'load' });
  await page.evaluate(SEMANTIC);
  await page.evaluate(`window.geometryTest=${GEOMETRY}`);
  const invoke = args => page.evaluate(args => window.geometryTest.dispatch(args), { remainingMs: 5000, ...args });
  return { page, invoke, prepare: args => invoke({ cmd: 'prepare', ...args }) };
}

// How `expected` ended up in the picture: [r, g, b, a] at each point.
const pixels = (page, { base64, mimeType }, points) => page.evaluate(async ({ url, points }) => {
  const image = new Image();
  image.src = url;
  await image.decode();
  const canvas = document.createElement('canvas');
  canvas.width = image.width;
  canvas.height = image.height;
  const context = canvas.getContext('2d');
  context.drawImage(image, 0, 0);
  return points.map(([x, y]) => [...context.getImageData(x, y, 1, 1).data]);
}, { url: `data:${mimeType};base64,${base64}`, points });

// A renderer that paints the document red, and green where #marker is. Since
// `clips` it draws only the requested part; before that it draws everything,
// moved by the scroll offset, and leaves the page scrolled to its top. To
// <body> belongs all that the page holds.
const installRenderer = (page, clips) => page.evaluate(clips => {
  window.rendered = [];
  window.snapdom = async (node, options) => {
    const root = document.documentElement, own = node.getBoundingClientRect();
    const whole = { x: 0, y: 0, width: root.scrollWidth, height: root.scrollHeight };
    const [left, top] = [scrollX, scrollY];
    const mark = document.querySelector('#marker')?.getBoundingClientRect();
    const area = node === root ? clips ? options.clip : { ...whole, x: left, y: top }
      : { x: own.x + left, y: own.y + top, width: own.width, height: node === document.body ? whole.height : own.height };
    const leftOut = [...document.querySelectorAll('[id]')].filter(element => !options.filter(element)).map(({ id }) => id);
    window.rendered.push({ area, leftOut, password: options.filter(document.querySelector('[type=password]') || root) });
    if (!clips) scrollTo(0, 0);
    return { meta: clips && options.clip ? { clip: options.clip } : {}, toCanvas: async () => {
      const canvas = document.createElement('canvas');
      canvas.width = Math.round(area.width * options.scale);
      canvas.height = Math.round(area.height * options.scale);
      const context = canvas.getContext('2d');
      context.scale(options.scale, options.scale);
      context.fillStyle = 'rgb(255,0,0)';
      context.fillRect(0, 0, area.width, area.height);
      context.fillStyle = 'rgb(0,255,0)';
      if (mark) context.fillRect(mark.x + left - area.x, mark.y + top - area.y, mark.width, mark.height);
      return canvas;
    } };
  };
}, clips);

const RED = [255, 0, 0, 255], GREEN = [0, 255, 0, 255], BLACK = [0, 0, 0, 255];

const places = regions => regions.map(({ rect }) => [rect.x, rect.y, rect.width, rect.height]);

// Hands out the refs e0, e1, ... to the matches, and asks for their labels.
const labels = async ({ page, prepare }, selector, args = {}) => {
  const refs = await page.evaluate(selector => [...document.querySelectorAll(selector)].map(element => window.__CONNECTOR_SEMANTIC__.rememberRef(element)), selector);
  const { labels, badges, notDrawn, alone } = await prepare({ ...args, labels: refs.map(({ identity }, index) => [`e${index}`, identity]) });
  const some = reasons => Object.fromEntries(Object.entries(reasons).filter(([, refs]) => refs.length));
  return { drawn: labels.map(([ref]) => ref).join(), badges, missing: some(notDrawn), alone: some(alone) };
};

check('a page is ready once its viewport is stable and fits the window', async () => {
  const { prepare, page } = await open('');
  const settled = async windowPx => (await prepare({ windowPx, settleMs: 200 })).settled;
  assert.equal(await settled({ width: 800, height: 600 }), true);
  // A title bar or safe-area inset makes the CSS viewport shorter than the window.
  assert.equal(await settled({ width: 800, height: 628 }), true);
  assert.equal(await settled({ width: 800, height: 500 }), false);
  assert.equal(await settled({ width: 1920, height: 600 }), false);
  // A page zoomed to 150% counts fewer pixels than its window has.
  await page.evaluate(() => Object.defineProperty(window, 'devicePixelRatio', { value: 1.5, configurable: true }));
  assert.equal(await settled({ width: 1201, height: 942 }), true);
  assert.equal(await settled({ width: 800, height: 600 }), false);
  await page.evaluate(() => { window.requestAnimationFrame = () => 0; });
  const still = await prepare();
  assert.equal(still.frame, false);
  assert.equal(still.visibility, 'visible');
  assert.equal(still.viewport.heightCss, 600);
});

check('only sensitive fields and marked elements are covered, and nothing about them leaves the page', async () => {
  const { prepare } = await open(`
    <style>#field{position:absolute;left:100px;top:100px;width:120px;height:30px;box-sizing:border-box}</style>
    <input id="field" name="access-token" value="never-exfiltrate"><input type="search" name="query">
    <canvas width="20" height="20"></canvas><video width="20" height="20"></video>
    <canvas data-connector-sensitive width="20" height="20" style="position:absolute;left:300px;top:0"></canvas>
    <div data-sensitive="true" style="display:none">hidden</div>`);
  const state = await prepare();
  assert.deepEqual(state.regions, [
    { tag: 'input', reason: 'secret_field_name', rect: { x: 98, y: 98, width: 124, height: 34 } },
    { tag: 'canvas', reason: 'marked_sensitive', rect: { x: 298, y: -2, width: 24, height: 24 } },
  ]);
  assert.deepEqual(state.uncoveredReasons, []);
  assert.equal(/never-exfiltrate|access-token/.test(JSON.stringify(state)), false);
});

check('the mark counts with every value but "false"', async () => {
  const secret = ['data-connector-sensitive', 'data-connector-sensitive="true"', 'data-connector-sensitive=""', 'data-sensitive="true"'];
  const marks = [...secret, 'data-connector-sensitive="false"', 'data-sensitive="false"', 'data-sensitive'];
  const { prepare } = await open(marks.map((mark, index) => `<i ${mark} style="position:absolute;left:${index * 100}px;width:10px;height:10px"></i>`).join(''));
  assert.deepEqual((await prepare()).regions.map(({ rect }) => marks[(rect.x + 2) / 100]), secret);
});

check('fields inside open shadow roots are found, however large the page is', async () => {
  const { page, prepare } = await open('<app-root></app-root><x-login style="position:absolute;left:10px;top:20px"></x-login>');
  await page.evaluate(() => {
    document.querySelector('app-root').textContent = 'an element without a definition is ordinary markup';
    customElements.define('x-field', class extends HTMLElement {
      connectedCallback() {
        this.attachShadow({ mode: 'open' }).innerHTML = '<input type="password" style="position:absolute;left:30px;top:40px;width:50px;height:10px;box-sizing:border-box">';
      }
    });
    customElements.define('x-login', class extends HTMLElement {
      connectedCallback() { this.attachShadow({ mode: 'open' }).innerHTML = '<p>Sign in</p><x-field></x-field>'; }
    });
    const rows = document.createElement('div');
    rows.innerHTML = '<i></i>'.repeat(30000);
    document.body.prepend(rows);
  });
  const state = await prepare();
  assert.deepEqual(state.uncoveredReasons, []);
  assert.deepEqual(state.regions, [{ tag: 'input', reason: 'password_field', rect: { x: 38, y: 58, width: 54, height: 14 } }]);
});

check('what cannot be looked into is covered and named', async () => {
  const { page, prepare } = await open(`
    <x-closed style="position:absolute;left:0;top:0;width:40px;height:20px"></x-closed><x-plain>text</x-plain>
    <iframe src="http://other.example/" style="position:absolute;left:100px;top:0;width:60px;height:20px;border:0"></iframe>
    <iframe src="http://other.example/" style="visibility:hidden;position:absolute;left:0;top:0;width:600px;height:600px"></iframe>`);
  await page.evaluate(() => {
    customElements.define('x-closed', class extends HTMLElement {
      connectedCallback() { this.attachShadow({ mode: 'closed' }).innerHTML = '<input type="password">'; }
    });
    customElements.define('x-plain', class extends HTMLElement {});
  });
  assert.deepEqual((await prepare()).regions, [
    { tag: 'iframe', reason: 'cross_origin_frame', rect: { x: 98, y: -2, width: 64, height: 24 } },
    { tag: 'x-closed', reason: 'closed_shadow_root', rect: { x: -2, y: -2, width: 44, height: 24 } },
  ]);
});

check('a frame of the same origin is looked into, where it is and as large as it is drawn', async () => {
  const { page, prepare } = await open('<iframe src="/frame" style="position:absolute;left:100px;top:50px;width:200px;height:100px;border:5px solid;padding:3px;transform:scale(2);transform-origin:0 0"></iframe>');
  await page.frames()[1].waitForSelector('input');
  assert.deepEqual((await prepare()).regions, [
    // 100 + 2 * (5 + 3 + 10 - 2) and 50 + 2 * (5 + 3 + 20 - 2), twice the size.
    { tag: 'input', reason: 'password_field', rect: { x: 132, y: 102, width: 108, height: 28 } },
  ]);
});

check('content and effects that leave a marked element are covered too', async () => {
  const { prepare } = await open(`
    <div data-sensitive="true" style="position:absolute;left:10px;top:10px;width:50px;height:20px">
      <b style="position:absolute;left:100px;top:0;width:30px;height:10px"></b></div>
    <div data-sensitive="true" style="position:absolute;left:10px;top:100px;width:50px;height:20px;overflow:hidden">
      <b style="position:absolute;left:100px;top:0;width:30px;height:10px"></b></div>
    <div data-sensitive="true" style="position:absolute;left:300px;top:300px;width:50px;height:20px;filter:blur(5px)"></div>
    <div data-sensitive="true" style="display:contents"><b style="position:absolute;left:400px;top:0;width:30px;height:10px"></b></div>`);
  assert.deepEqual(places((await prepare()).regions), [
    [8, 8, 54, 24], [108, 8, 34, 14], [8, 98, 54, 24], [278, 278, 94, 64], [398, -2, 34, 14],
  ]);
});

check('a marked element that hides, or cuts its content off, is covered where some of it shows', async () => {
  const { page, prepare } = await open(`<style>b{display:block;width:30px;height:10px}</style>
    <div data-sensitive="true" style="overflow:hidden;width:50px;height:20px"><i style="float:left;height:90px">cut off</i>
      <b style="position:absolute;left:100px;top:0"></b><b style="position:fixed;left:200px;top:0"></b></div>
    <div data-sensitive="true" style="visibility:hidden;overflow:hidden;width:50px;height:20px"><b style="visibility:visible"></b></div>
    <div data-sensitive="true" style="width:50px;height:20px"><div style="overflow:auto;height:20px"><b></b><div style="height:900px"></div>
      <div style="position:relative"><b style="position:absolute"></b></div></div></div>
    <span data-sensitive="true" style="overflow:hidden;position:absolute;left:300px;top:0"><x-list><b style="height:200px"></b></x-list></span>
    <table data-sensitive="true" style="position:absolute;left:400px;top:0;table-layout:fixed;width:50px;border-spacing:0">
      <tbody style="overflow:hidden"><tr><td style="padding:0"><b style="width:150px"></b></td></tr></tbody></table>
    <span data-sensitive="true" style="overflow:hidden"><b style="display:inline-block;height:100px"></b></span>`);
  await page.evaluate(() => { document.querySelector('x-list').attachShadow({ mode: 'open' }).innerHTML = '<div style="overflow:auto;height:20px"><slot></slot></div>'; });
  const [clipped, absolute, fixed, visible, list, slotted, table, cell, ...inline] = places((await prepare()).regions);
  assert.deepEqual([clipped, absolute, fixed], [[-2, -2, 54, 24], [98, -2, 34, 14], [198, -2, 34, 14]]);
  assert.deepEqual([visible, list, slotted], [[-2, 18, 34, 14], [-2, 38, 54, 24], [298, -2, 34, 24]]);
  assert.deepEqual([table, cell], [[398, -2, 54, 14], [398, -2, 154, 14]]);
  assert(inline.some(([, , width, height]) => width === 34 && height === 104), JSON.stringify(inline));
});

check('a page that is marked as a whole is covered, whatever its layout cuts off', async () => {
  for (const [css, scroll] of [
    ['body{overflow:hidden}#root{position:absolute;inset:0;overflow:auto}', 0],
    ['html,body{height:100%}body{overflow-x:hidden}', 700],
    ['html{overflow-y:scroll}html,body{height:100%}', 700],
  ]) {
    for (const mark of ['html', 'body']) {
      const { page, prepare } = await open(`<style>${css}</style><div id="root">${'<p style="margin:0;height:100px"></p>'.repeat(20)}</div>`);
      await page.evaluate(([mark, scroll]) => { document.querySelector(mark).dataset.sensitive = 'true'; scrollTo(0, scroll); }, [mark, scroll]);
      const covered = places((await prepare()).regions);
      const readable = [0, 150, 300, 450, 599].filter(row => !covered.some(([x, y, width, height]) => x <= 0 && x + width >= 780 && y <= row && y + height > row));
      assert.deepEqual(readable, [], `${mark} marked, ${css}`);
    }
  }
});

check('an element is covered where the window does not show it', async () => {
  const { page, prepare, invoke } = await open(`<div data-sensitive="true" style="height:100px;overflow:auto">
    <div style="height:80px"></div><p id="cut" style="margin:0;width:200px;height:40px"></p><p id="gone" style="margin:0;width:200px;height:40px"></p></div>
    <section style="height:700px"><p style="margin:0;height:550px"></p><p data-sensitive="true" style="margin:0;height:50px"></p></section>`);
  await installRenderer(page, true);
  const draw = async selector => invoke({ cmd: 'dom_capture', captureId: (await prepare({ selector })).captureId });
  // The marked list around these cuts them off.
  for (const id of ['cut', 'gone']) {
    assert.deepEqual(await pixels(page, await draw(`#${id}`), [[0, 0], [100, 30], [199, 39]]), [BLACK, BLACK, BLACK], id);
  }
  // The marked part of this one is below the window.
  assert.deepEqual(await pixels(page, await draw('section'), [[100, 540], [100, 575], [100, 610]]), [RED, BLACK, RED]);
});

check('regions the application declares are added, and invalid ones reported', async () => {
  const { page, prepare } = await open('');
  await page.evaluate(() => { window.__CONNECTOR_SENSITIVE_REGIONS__ = [{ x: 1, y: 2, width: 3, height: 4 }, { x: 0, y: 0, width: 0, height: 0 }]; });
  assert.deepEqual((await prepare()).regions, [{ tag: '*', reason: 'declared_region', rect: { x: -1, y: 0, width: 7, height: 8 } }]);
  await page.evaluate(() => { window.__CONNECTOR_SENSITIVE_REGIONS__ = [{ x: 1 }]; });
  assert.deepEqual((await prepare()).uncoveredReasons, ['invalid_declared_regions']);
});

check('a drawn picture is without what a declared region covers or touches, wherever that would be', async () => {
  const { page, prepare, invoke } = await open(`<style>main *{box-sizing:border-box;margin:0}p,canvas,svg{display:block;width:400px;height:20px}</style>
    <main style="height:300px"><section id="partly"><p id="touched">Text</p><p id="next">Text</p></section>
      <header id="sticky" style="position:sticky;top:0"><p id="heading" style="margin:16px 0">Text</p></header>
      <canvas id="canvas"></canvas><svg id="svg"><path id="path" d="M0 0h400v20H0z"/></svg><p id="mixed">Text <b>and more</b></p><p id="beside">Text <b>and more</b></p>
      <div style="height:20px;overflow:auto;display:flex;flex-direction:column-reverse"><p id="new" style="flex:none">Text</p><p id="old" style="flex:none">Text</p></div>
      <p id="away" style="position:absolute;top:2000px">Text</p></main>`);
  await installRenderer(page, true);
  await page.evaluate(() => { document.querySelector('#old').parentElement.scrollTop = -20; });
  const draw = async args => {
    const drawn = await invoke({ cmd: 'dom_capture', captureId: (await prepare(args)).captureId });
    return { drawn, ids: (await page.evaluate(() => window.rendered.pop().leftOut)).join() };
  };
  const plain = await draw({ selector: 'main' });
  assert.deepEqual([plain.ids, plain.drawn.leftOut], ['', []]);
  const boxes = await page.evaluate(() => {
    const at = id => { const { x, y, width, height } = document.getElementById(id).getBoundingClientRect(); return { x, y, width, height }; };
    window.__CONNECTOR_SENSITIVE_REGIONS__ = [
      // A piece of the text, and one pixel of what is below; the header with its heading, but for a pixel;
      { x: 10, y: 5, width: 9, height: 16 }, { ...at('sticky'), height: at('sticky').height - 1 },
      // a piece of both pictures, of a text, and of a paragraph beside its texts; a row; and what is out of sight.
      { x: 2, y: at('canvas').y + 10, width: 9, height: 40 }, { ...at('beside'), x: 200 }, at('old'), at('away'),
    ];
    return ['touched', 'sticky', 'canvas', 'svg', 'mixed', 'old'].map(at);
  });
  for (const args of [{ selector: 'main' }, { selector: 'body' }, {}]) {
    const { drawn, ids } = await draw(args);
    assert.equal(ids, 'touched,sticky,canvas,svg,mixed,old,away', JSON.stringify(args));
    // Only what the picture would have shown is named.
    assert.deepEqual(drawn.leftOut.map(({ rect }) => rect), boxes);
    assert.deepEqual(drawn.leftOut[0], { tag: 'p', reason: 'declared_region', rect: { x: 0, y: 0, width: 400, height: 20 } });
    assert.deepEqual(await pixels(page, drawn, [[15, 10], [300, 10]]), [BLACK, RED]);
  }
  // Nothing of a text is certain to be where the window has it, also not that of the element itself.
  const text = await draw({ selector: '#touched' });
  assert.deepEqual(await pixels(page, text.drawn, [[15, 10], [300, 10]]), [BLACK, BLACK]);
  const picture = await draw({ selector: 'canvas' });
  assert.deepEqual([picture.ids, await pixels(page, picture.drawn, [[5, 15], [100, 15]])], ['', [BLACK, RED]]);
});

check('a declared region takes only the texts and pictures it touches out of a drawn picture', async () => {
  const style = `<style>main{width:600px}table{border-spacing:0}td,th{padding:0;width:100px;height:20px;text-align:left}
    .narrow{width:100px;white-space:nowrap}.cut{overflow:hidden}.card{display:inline-block;width:100px;height:40px}
    .sum::before{content:"12 345"}.clear::after{content:"";display:block}</style>`;
  const spanning = (boxOf, table) => boxOf(table.querySelector('th'));
  const beside = (boxOf, first) => boxOf(first, { x: 120 });
  const piece = (boxOf, first) => boxOf(first, { width: 20 });
  for (const [expected, html, place, selector] of [
    // The title of a group reaches under the column of the amounts.
    ['td', '<table><tr><th colspan="3">Debts</th></tr><tr><td>Rent</td><td>12</td><td>Pay</td></tr></table>', (boxOf, table) => boxOf(table, { x: 100, width: 100 })],
    // Others would move into the place of a cell that spans several.
    ['tr', '<table><tr><td>1</td><td>2</td><td>3</td></tr><tr><th colspan="2">12</th><td>Pay</td></tr><tr><td>4</td></tr></table>', spanning],
    ['tr,tr', '<table><tr><th rowspan="2">12</th><td>1</td></tr><tr><td>2</td></tr><tr><td>3</td><td>4</td></tr></table>', spanning],
    ['tr,tr', '<table><tr><td rowspan="2">Name</td><th colspan="2">12</th></tr><tr><td>1</td><td>2</td></tr><tr><td>Rent</td></tr></table>', spanning],
    // Beside a short text, over a part of a component, and with some space between cards.
    ['', '<h1 class="clear">Accounts</h1>', (boxOf, title) => boxOf(title, { x: 400, width: 200 })],
    ['b', '<x-app shadow="<p>Total <b>12</b></p>" style="display:block;background:linear-gradient(red,blue)"></x-app>', (boxOf, app) => boxOf(app.shadowRoot.querySelector('b'))],
    ['div', '<div class="card">12</div> <div class="card">Rent</div>', (boxOf, card) => boxOf(card, { width: 104, height: 44 })],
    // Beside a column that is too narrow for its texts, but not for one that is positioned further out, nor for a row.
    ['', '<div class="narrow cut">Much longer than its column</div>', beside],
    ['', '<div class="narrow cut"><b>Much longer than its column</b></div>', beside],
    ['b', '<div class="narrow cut"><b style="position:absolute">Much longer than its column</b> </div>', (boxOf, list) => boxOf(list.firstChild, { x: 120 })],
    ['td', '<table style="table-layout:fixed;width:100px"><tbody class="cut"><tr><td class="narrow">Much longer than its column</td></tr></tbody></table>', beside],
    // Alone in the picture, an element also shows what a list around it cuts off.
    ['b', '<div class="narrow cut"><p style="width:300px"><b>Much longer than its column</b></p></div>', (boxOf, list) => boxOf(list.firstChild, { x: 120 }), 'p'],
    // A text that is longer than its element, or in one without a box, or in a component beside what that was given.
    ['div', '<div class="narrow">Much longer than its column</div>', beside],
    ['span', '<span style="display:contents">12 345</span>', (boxOf, span) => boxOf(span.firstChild)],
    ['x-amount', '<x-amount shadow="12 345 <slot></slot>"><b>dollars</b></x-amount>', (boxOf, amount) => boxOf(amount.shadowRoot.firstChild)],
    // A piece of a picture, or of what the style sheet paints.
    ['img', '<img style="width:200px;height:40px">', piece],
    ['progress', '<progress style="width:200px;height:40px"></progress>', piece],
    ['div', '<div style="height:40px;background:linear-gradient(red,blue)"></div>', piece],
    ['p', '<p class="sum"></p>', piece],
    ['', '<div style="height:40px;background:red"></div>', piece],
  ]) {
    const { page, prepare, invoke } = await open(`${style}<main>${html}</main>`);
    await installRenderer(page, true);
    await page.evaluate(`(() => {
      for (const host of document.querySelectorAll('[shadow]')) host.attachShadow({ mode: 'open' }).innerHTML = host.getAttribute('shadow');
      const boxOf = (node, changes) => {
        const range = document.createRange();
        range.selectNode(node);
        const { x, y, width, height } = (node.nodeType === 1 ? node : range).getBoundingClientRect();
        return { x, y, width, height, ...changes };
      };
      window.__CONNECTOR_SENSITIVE_REGIONS__ = [(${place})(boxOf, document.querySelector('main').firstElementChild)];
    })()`);
    const { captureId } = await prepare({ selector });
    const { leftOut } = await invoke({ cmd: 'dom_capture', captureId });
    assert.equal(leftOut.map(({ tag }) => tag).join(), expected, html);
    await page.close();
  }
});

check('table rows that cells tie together are left out of a drawn picture together', async () => {
  const { page, prepare, invoke } = await open(`<style>table{border-spacing:0}td{padding:0;width:100px;height:20px}</style><table>
    <tr id="row0"><td>0</td><td id="plain">0</td><td>0</td></tr>
    <tr id="row1"><td id="tall" rowspan="2">1</td><td id="wide" colspan="2">1</td></tr>
    <tr style="display:none"><td>hidden</td></tr>
    <tr id="row2"><td id="next" rowspan="2">2</td><td>2</td></tr>
    <tr id="row3"><td>3</td><td>3</td></tr>
    <tr id="row4"><td>4</td><td id="rest" rowspan="0">4</td><td>4</td></tr>
    <tr id="row5"><td>5</td><td>5</td></tr></table>
    <table><thead><tr><td>Head</td></tr></thead><tbody id="section"><tr id="row8"><td>8</td></tr><tr id="row9"><td>9</td></tr></tbody></table>`);
  await installRenderer(page, true);
  const draw = async args => {
    const drawn = await invoke({ cmd: 'dom_capture', captureId: (await prepare(args)).captureId });
    const rows = (await page.evaluate(() => window.rendered.pop().leftOut)).filter(id => id.startsWith('row'));
    return { drawn, rows: rows.join(), reasons: drawn.leftOut.map(({ tag, reason }) => `${tag} ${reason}`) };
  };
  // Hides one part, by its place or by a mark.
  const hide = (id, isMarked, changes) => page.evaluate(([id, isMarked, changes]) => {
    const part = document.getElementById(id), { x, y, width, height } = part.getBoundingClientRect();
    document.querySelector('[id][data-connector-sensitive]')?.removeAttribute('data-connector-sensitive');
    part.toggleAttribute('data-connector-sensitive', isMarked);
    window.__CONNECTOR_SENSITIVE_REGIONS__ = isMarked ? [] : [{ x, y, width, height, ...changes }];
  }, [id, isMarked, changes]);
  const three = 'row1,row2,row3', two = 'row4,row5';
  for (const [id, expected] of Object.entries({
    row0: 'row0', plain: '', row1: three, row2: three, row3: three, tall: three, wide: three, next: three, row4: two, row5: two, rest: two,
  })) {
    const rows = expected.split(',').filter(Boolean);
    await hide(id, false);
    const declared = await draw();
    assert.equal(declared.rows, expected, `${id} declared`);
    assert.deepEqual(declared.reasons, rows.length ? rows.map(() => 'tr declared_region') : ['td declared_region']);
    // What is marked is black, and is not named again.
    await hide(id, true);
    const marked = await draw();
    assert.equal(marked.rows, expected, `${id} marked`);
    assert.deepEqual(marked.reasons, rows.filter(row => row !== id).map(() => 'tr marked_sensitive'));
  }
  // Rows keep their height where a whole section does not.
  for (const [isMarked, reasons] of [[false, ['tbody declared_region']], [true, []]]) {
    await hide('section', isMarked);
    const section = await draw();
    assert.deepEqual([section.rows, section.reasons], ['row8,row9', reasons]);
  }
  // A picture of one of the rows shows nothing, and names no others.
  await hide('next', true);
  const row = await draw({ selector: '#row2' });
  assert.deepEqual([row.reasons, await pixels(page, row.drawn, [[5, 10], [250, 10]])], [['tr marked_sensitive'], [BLACK, BLACK]]);
  // The text of a cell goes with it, not with its rows, when the cell itself is captured.
  await hide('wide', false, { width: 5 });
  const cell = await draw({ selector: '#wide' });
  assert.deepEqual([cell.rows, cell.reasons], ['', ['td declared_region']]);
  assert.deepEqual(await pixels(page, cell.drawn, [[2, 10], [150, 10]]), [BLACK, BLACK]);
});

check('rows outside a drawn picture are left out with a cell that is marked there, but not named', async () => {
  const table = id => `<table><tr id="${id}"><td colspan="3" data-connector-sensitive>Group</td></tr>${'<tr><td>1</td><td>2</td><td>3</td></tr>'.repeat(50)}</table>`;
  const { page, prepare, invoke } = await open(`<style>table{border-spacing:0}td{padding:0;width:100px;height:20px}</style>
    ${table('outer')}<main style="height:100px;overflow:auto">${table('inner')}</main>`);
  await installRenderer(page, true);
  const draw = async (scrolled, selector) => {
    await page.evaluate(top => { for (const each of [document.documentElement, document.querySelector('main')]) each.scrollTop = top; }, scrolled);
    const { leftOut } = await invoke({ cmd: 'dom_capture', captureId: (await prepare({ selector })).captureId });
    return [(await page.evaluate(() => window.rendered.pop().leftOut)).join(), leftOut.length];
  };
  // The first row is half in the picture, then 5px above it, then far away.
  assert.deepEqual([await draw(10), await draw(25), await draw(900)], [['outer,inner', 1], ['outer,inner', 0], ['outer,inner', 0]]);
  assert.deepEqual([await draw(10, 'main'), await draw(25, 'main'), await draw(900, 'main')], [['inner', 1], ['inner', 0], ['inner', 0]]);
});

check('all that a table section shows is left out of a drawn picture with it', async () => {
  // A renderer moves what is below a marked <summary>. What it still draws of
  // the section is then not under the black box.
  const { page, prepare, invoke } = await open(`<style>.text::after{content:"2"}.block{display:block}
      .background,.image::before{background:linear-gradient(red,red)}.image::before{content:""}
      .content{content:url("data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg'/>")}</style>
    <details open><summary data-connector-sensitive>Name</summary><table><thead><tr><td>Head</td></tr></thead><tbody id="section"></tbody></table></details>`);
  await installRenderer(page, true);
  const row = '<tr id="row"><td>1</td></tr>';
  for (const [content, look, expected] of [
    [`<!-- rows --> ${row}`, '', 'row'], [`${row}<app-row id="other">2</app-row>`, '', 'row,other'],
    [`${row}2`, '', 'section'], [row, 'text', 'section'], [row, 'block', 'section'],
    [row, 'background', 'section'], [row, 'image', 'section'], [row, 'content', 'section'],
  ]) {
    for (const isMarked of [true, false]) {
      await page.evaluate(([content, look, isMarked]) => {
        const section = document.querySelector('#section');
        section.innerHTML = content;
        section.className = look;
        section.toggleAttribute('data-connector-sensitive', isMarked);
        const { x, y, width, height } = section.getBoundingClientRect();
        window.__CONNECTOR_SENSITIVE_REGIONS__ = isMarked ? [] : [{ x, y, width, height }];
      }, [content, look, isMarked]);
      const { leftOut } = await invoke({ cmd: 'dom_capture', captureId: (await prepare()).captureId });
      const ids = await page.evaluate(() => window.rendered.pop().leftOut);
      assert.deepEqual([ids.join(), leftOut.map(({ tag }) => tag).join()], [expected, isMarked ? '' : 'tbody'], `${content} ${look} ${isMarked}`);
    }
  }
});

check('the picker overlay is reported while it is visible', async () => {
  const { page, prepare } = await open('<div data-connector-picker-ui data-connector-owned="picker">Picker</div>');
  assert.equal((await prepare()).pickerVisible, true);
  await page.evaluate(() => { document.querySelector('[data-connector-picker-ui]').style.visibility = 'hidden'; });
  assert.equal((await prepare()).pickerVisible, false);
});

check('a selector takes the first visible match, a structured target exactly one', async () => {
  const { prepare } = await open(`<style>button{position:absolute;left:0;width:40px;height:20px;padding:0;border:0}</style>
    <button style="display:none">A</button><button style="top:30px">B</button><button style="top:60px">B</button>
    <button id="off" style="opacity:0;top:90px">C</button><button id="far" style="top:2000px">D</button>`);
  const found = await prepare({ selector: 'button' });
  assert.deepEqual([found.target, found.matchCount], [{ x: 0, y: 30, width: 40, height: 20 }, 5]);
  assert.equal((await prepare({ target: { by: 'css', value: '#far' } })).target.y, 2000);
  const refused = async args => { const { error } = await prepare(args); return [error.code, error.reason]; };
  assert.deepEqual(await refused({ selector: '#none' }), ['target_not_found', undefined]);
  assert.deepEqual(await refused({ selector: '##' }), ['invalid_arguments', undefined]);
  assert.deepEqual(await refused({ selector: '#off' }), ['not_actionable', 'not_visible']);
  assert.deepEqual(await refused({ target: { by: 'role', value: 'button', name: 'B' } }), ['ambiguous_target', undefined]);
  assert.deepEqual(await refused({ target: { by: 'role' } }), ['invalid_arguments', undefined]);
  assert.deepEqual(await refused({ ref: { id: 'e1', identity: 'gone' } }), ['stale_ref', undefined]);
});

check('what is seen of an element ends where the window or a list around it ends', async () => {
  const { page, prepare, invoke } = await open(`<style>button{display:block;box-sizing:border-box;width:100px;height:30px;margin:0}</style>
    <div id="list" style="height:100px;overflow:auto"><button id="first"></button><div style="height:55px"></div><button id="cut"></button><button id="gone"></button>
      <button id="free" style="position:absolute;top:300px;left:0"></button></div>
    <button id="low" style="position:absolute;top:580px;left:750px"></button>
    <svg style="position:absolute;top:400px;left:0" width="100" height="50"><text id="text" x="10" y="20">Text</text></svg>`);
  const seen = async id => {
    const { target, shown, captureId } = await prepare({ selector: `#${id}` });
    return { captureId, target: Object.values(target), shown: shown && Object.values(shown) };
  };
  for (const [id, shown] of [['first', [0, 0, 100, 30]], ['cut', [0, 85, 100, 15]], ['gone', null], ['free', [0, 300, 100, 30]], ['low', [750, 580, 50, 20]]]) {
    assert.deepEqual((await seen(id)).shown, shown, id);
  }
  // An observer places SVG text elsewhere in WebKit.
  const text = await seen('text');
  assert.deepEqual(text.shown, text.target);

  // The list shrinks, and nothing in it moves.
  const { captureId, target } = await seen('first');
  await page.evaluate(() => { document.querySelector('#list').style.height = '10px'; });
  const after = await invoke({ cmd: 'verify', captureId });
  assert.deepEqual([Object.values(after.target), Object.values(after.shown)], [target, [0, 0, 100, 10]]);
  // A page that draws no more frames shows what it did, and is not waited for.
  const last = await seen('first');
  await page.evaluate(() => { window.requestAnimationFrame = () => 0; });
  assert.deepEqual(Object.values((await invoke({ cmd: 'verify', captureId: last.captureId })).shown), last.shown);
});

check('a label goes only on what can be seen of its element, and not on what covers it', async () => {
  const list = await open(`<style>button{display:block;box-sizing:border-box;width:100px;height:40px;margin:0}</style>
    <header style="position:fixed;inset:0 0 auto;height:25px;z-index:1"></header>
    <div id="list" style="height:200px;overflow:auto">${'<button></button>'.repeat(9)}</div><footer style="height:300px"></footer>`);
  await list.page.evaluate(() => { document.querySelector('#list').scrollTop = 50; });
  // e1 begins 10 px above the list, and the header covers more than half of it.
  // Of e2 nothing is covered, e6 is cut in half, e7 is below the list.
  assert.deepEqual(await labels(list, 'button'), { drawn: 'e2,e3,e4,e5,e6', badges: {}, missing: { outsideImage: ['e0', 'e7', 'e8'], covered: ['e1'] }, alone: {} });
  await list.page.evaluate(() => { document.querySelector('header').style.height = '12px'; });
  const { drawn, badges } = await labels(list, 'button');
  assert.deepEqual([drawn, badges], ['e1,e2,e3,e4,e5,e6', { e1: { x: 0, y: 15, width: 100, height: 15 } }]);

  const dialog = await open(`<style>button,a{position:absolute;box-sizing:border-box;width:60px;height:60px;border:0}</style>
    <main style="height:500px"><button style="left:0;top:0"></button><button style="left:300px;top:200px"></button>
    <button style="left:100px;top:0;pointer-events:none"></button></main><button style="left:200px;top:0;border-radius:50%"></button><x-card></x-card>
    <dialog style="width:500px;height:400px"><button>OK</button></dialog>`);
  await dialog.page.evaluate(() => { document.querySelector('x-card').attachShadow({ mode: 'open' }).innerHTML = '<button style="position:absolute;left:300px;top:0;width:60px;height:60px">In</button>'; });
  assert.deepEqual(await labels(dialog, 'button'), { drawn: 'e0,e1,e2,e3', badges: {}, missing: { notVisible: ['e4'] }, alone: {} });
  const { identity } = await dialog.page.evaluate(() => window.__CONNECTOR_SEMANTIC__.rememberRef(document.querySelector('x-card').shadowRoot.firstChild));
  const card = async () => (await dialog.prepare({ labels: [['e9', identity]] })).notDrawn.covered;
  assert.deepEqual(await card(), []);
  await dialog.page.evaluate(() => document.querySelector('dialog').showModal());
  assert.deepEqual(await labels(dialog, 'button'), { drawn: 'e4', badges: {}, missing: { covered: ['e0', 'e1', 'e2', 'e3'] }, alone: {} });
  assert.deepEqual(await card(), ['e9']);
  // An open picker covers all of the page, and nothing in it for a caller.
  await dialog.page.evaluate(() => {
    document.querySelector('dialog').close();
    document.body.insertAdjacentHTML('beforeend', '<div data-connector-picker-ui data-connector-owned="picker" style="position:fixed;inset:0;z-index:9"></div>');
  });
  assert.equal((await labels(dialog, 'button')).drawn, 'e0,e1,e2,e3');
});

check('an element drawn by the page can have labels where the window does not show it', async () => {
  const view = await open(`<style>button{display:block;box-sizing:border-box;width:60px;height:30px;margin:0}</style>
    <main style="position:absolute;top:500px;height:50px;overflow:auto"><section style="width:200px;height:300px">
      <button></button><button style="margin-top:40px"></button><div style="height:50px;overflow:auto"><button></button><button></button><button></button></div>
    </section><div style="height:400px"></div></main><button style="position:absolute;top:720px"></button>`);
  const { drawn, badges, missing } = await labels(view, 'section,button', { selector: 'section' });
  assert.deepEqual([drawn, badges, missing], ['e0,e1,e2,e3,e4', {}, { outsideImage: ['e5', 'e6'] }]);
  for (const change of [main => { main.scrollTop = 350; }, main => { main.style = 'contain:paint;height:0'; }]) {
    await view.page.evaluate(`(${change})(document.querySelector('main'))`);
    assert.equal((await labels(view, 'section,button', { selector: 'section' })).drawn, 'e0,e1,e2,e3,e4', String(change));
  }
});

check('a row that a list has scrolled away has no label, wherever the list is positioned', async () => {
  const style = '<style>button{display:block;box-sizing:border-box;width:60px;height:20px;margin:0;border:0}</style>';
  // These lists are positioned against the page, not the captured element.
  for (const position of ['absolute', 'fixed']) for (const around of ['', 'height:100px;overflow:auto']) {
    const popup = await open(`${style}<div style="${around}"><main style="height:300px">
      <div style="position:${position};left:100px;top:20px;height:40px;overflow:auto">${'<button></button>'.repeat(5)}</div></main></div>`);
    const { drawn, missing } = await labels(popup, 'button', { selector: 'main' });
    assert.deepEqual([drawn, missing], ['e0,e1', { outsideImage: ['e2', 'e3', 'e4'] }], `${position} ${around}`);
    // The page removes the first one while it is looked at.
    await popup.page.evaluate(() => {
      const { takeRecords } = IntersectionObserver.prototype, first = document.querySelector('button');
      IntersectionObserver.prototype.takeRecords = function () {
        first.remove();
        return takeRecords.call(this);
      };
    });
    assert.deepEqual((await labels(popup, 'button', { selector: 'main' })).missing.stale, ['e0'], `${position} ${around}`);
  }
  // Of the first button only a part under the border of the list is left.
  const list = await open(`${style}<main><div style="border:10px solid;height:40px;overflow:auto">${'<button></button>'.repeat(5)}</div></main>`);
  await list.page.evaluate(() => { document.querySelector('main>div').scrollTop = 25; });
  assert.equal((await labels(list, 'button', { selector: 'main' })).drawn, 'e1,e2,e3');
  // Only the list around the element cuts this button off, which a picture of the element is without.
  const row = await open(`${style}<div style="position:relative;height:100px;overflow:auto"><div style="height:200px"></div>
    <main style="height:40px"><button style="position:absolute;left:100px"></button></main></div>`);
  assert.equal((await labels(row, 'button', { selector: 'main' })).drawn, 'e0');
});

check('a picture of one element does not have the numbers of others', async () => {
  const style = '<style>button{display:block;box-sizing:border-box;width:60px;height:20px;margin:0;border:0}</style>';
  // The row is scrolled out of its list, and the footer lies where it would be.
  const list = await open(`${style}<main tabindex="-1"><div style="height:100px;overflow:auto"><div style="height:200px"></div>
    <div id="row" tabindex="0" style="height:40px"><button></button></div></div><footer style="position:absolute;top:200px"><button></button></footer></main>`);
  assert.deepEqual(await labels(list, '[tabindex],button', { selector: '#row' }), {
    drawn: 'e1,e2,e3', badges: {}, missing: { outsideImage: ['e0'] }, alone: { outsideImage: ['e3'] },
  });
  // A picture of the window has what lies on the element: the bar, but not from its start. It
  // has no number for what is around the element, or for the row that ends before it.
  for (const held of ['fixed;top:150px', 'sticky;bottom:430px']) {
    const bar = await open(`${style}<main tabindex="-1" style="height:300px"><div style="height:110px;overflow:hidden"><p tabindex="0" style="height:200px"></p></div>
      <button style="position:absolute;left:100px;top:120px;height:50px"></button></main><button style="position:${held};left:0;width:500px"></button>`);
    assert.deepEqual(await labels(bar, '[tabindex],button', { selector: 'button' }), {
      drawn: 'e2,e3', badges: { e3: { x: 100, y: 150, width: 60, height: 20 } }, missing: { outsideImage: ['e0', 'e1'] }, alone: { outsideImage: ['e3'] },
    }, held);
  }
});

check('a label stays on what leaves its parent, but not on what the window holds in its place', async () => {
  const view = await open(`<style>button{box-sizing:border-box;width:60px;height:20px;margin:0;border:0}.box{width:60px;height:20px}</style>
    <main style="width:300px;height:900px"><div class="box"><button style="position:absolute;left:200px;top:300px"></button></div>
      <div class="box"><button style="transform:translate(100px,400px)"></button></div>
      <div style="position:fixed;left:0;top:200px"><button></button></div><div style="overflow:clip"><div class="box" style="position:sticky;top:0"><button></button></div></div>
      <div style="overflow:auto;height:100px"><button style="display:block;position:sticky;top:0"></button><div style="height:500px"></div></div></main>
    <div style="height:2000px"></div>`);
  const main = () => labels(view, 'button', { selector: 'main' });
  assert.deepEqual(await main(), { drawn: 'e0,e1,e2,e3,e4', badges: {}, missing: {}, alone: {} });
  await view.page.evaluate(() => scrollTo(0, 10));
  assert.deepEqual((await main()).alone, { moved: ['e2', 'e3'] });
  // The page itself is drawn with all of them where they are.
  assert.deepEqual((await labels(view, 'button', { selector: 'body' })).alone, {});
  // The window shows only a part of e0 that sticks out of the element.
  await view.page.evaluate(() => { scrollTo(0, 950); document.querySelector('button').style.height = '800px'; });
  assert.deepEqual(await main(), { drawn: 'e0,e1,e3,e4', badges: {}, missing: { outsideImage: ['e2'] }, alone: { moved: ['e3'] } });
});

check('a sticky part keeps its label where a picture of the element has it in the same place', async () => {
  const moved = async ({ list = '', main = '', held = 'top:0', scroll = [0, 0], deviceScaleFactor }) => {
    const view = await open(`<style>button{display:block;box-sizing:border-box;width:60px;height:20px;margin:0;border:0}</style>
      <section style="height:500px;margin-top:50px;${list}"><main style="width:2000px;${main}"><nav style="position:sticky;width:60px;${held}"><button></button></nav>
        <div style="height:900px"></div></main></section>`, { deviceScaleFactor });
    await view.page.evaluate(scroll => document.querySelector('section').scrollTo(...scroll), scroll);
    return Boolean((await labels(view, 'button', { selector: 'main' })).alone.moved);
  };
  const list = 'overflow:auto', padded = `${list};padding:20px`, framed = `${list};border:5px solid`;
  for (const place of [
    {}, { list: 'margin-left:50px', main: 'margin-left:-10px' }, { list: padded }, { list, main: 'margin-top:100px', scroll: [0, 50] },
    // Two thirds of a pixel wide, which the page reads as a whole one.
    { list: `${list};border:1px solid`, deviceScaleFactor: 1.5 },
  ]) assert.equal(await moved(place), false, JSON.stringify(place));
  // Held away from the edge, or because the element begins before the window or the list.
  for (const place of [
    { list, held: 'top:30px' }, { list, held: 'left:30px' }, { list, held: 'bottom:0' }, { list, held: 'right:0' },
    { main: 'margin-top:-60px' }, { main: 'margin-left:-10px' }, { list, scroll: [0, 10] }, { list, scroll: [10, 0] },
    { list: padded, main: 'margin-top:-10px' }, { list: padded, main: 'margin-left:-10px' },
    { list: framed, main: 'margin-top:-3px' }, { list: framed, main: 'margin-left:-3px' },
    { list: `${list};display:flex;flex-direction:column-reverse` },
  ]) assert.equal(await moved(place), true, JSON.stringify(place));
});

check('a list that grows upwards has labels until it is scrolled up', async () => {
  const chat = await open(`<style>button{flex:none;box-sizing:border-box;width:60px;height:20px;margin:0;border:0}</style>
    <ul>${'<button></button>'.repeat(9)}</ul>`);
  const moved = async (css, scrolled) => {
    await chat.page.evaluate(([css, scrolled]) => {
      const list = document.querySelector('ul');
      list.style = `display:flex;height:60px;margin:0;padding:0;overflow:auto;${css}`;
      list.scrollTo(...scrolled);
      if (Math.abs(list.scrollLeft - scrolled[0]) + Math.abs(list.scrollTop - scrolled[1]) > 1) throw new Error(`cannot be scrolled to ${scrolled}`);
    }, [css, scrolled]);
    const [page, list] = [await labels(chat, 'button'), await labels(chat, 'button', { selector: 'ul' })].map(({ drawn, alone }) => (alone.moved || []).join() === drawn);
    assert.equal(page, list);
    return page;
  };
  assert.equal(await moved('flex-direction:column', [0, 20]), false);
  for (const [css, scrolled] of [['flex-direction:column-reverse', [0, -20]], ['flex-wrap:wrap-reverse;width:60px', [0, -20]], ['flex-flow:column wrap-reverse;width:100px', [-20, 0]]]) {
    assert.equal(await moved(css, [0, 0]), false, css);
    assert.equal(await moved(css, scrolled), true, css);
  }
  // The first button sticks out below. WebKit scrolls down to that.
  await chat.page.evaluate(() => { document.querySelector('button').style.marginBottom = '-15px'; });
  if (engine === 'webkit') assert.equal(await moved('flex-direction:column-reverse', [0, 10]), true);
});

check('refs are found by the identity of their element, never by their selector', async () => {
  const { page, prepare } = await open(`<style>button{position:absolute;left:0;width:40px;height:20px;padding:0;border:0}</style>
    <button class="a" style="top:0">One</button><button class="b" style="top:30px">Two</button>
    <button class="c" style="top:60px">Three</button><button class="d" style="top:2000px">Four</button>`);
  const remembered = await page.evaluate(() => [...document.querySelectorAll('button')].map(element => window.__CONNECTOR_SEMANTIC__.rememberRef(element)));
  const refs = remembered.map(({ identity }, index) => [`e${index}`, identity]);
  const again = await page.evaluate(() => {
    // The list was rendered again: another element now matches `.a`.
    document.querySelector('.a').outerHTML = '<button class="a" style="top:0">Other</button>';
    document.querySelector('.c').style.opacity = '0';
    // This one was read while it had another name.
    const { rememberRef } = window.__CONNECTOR_SEMANTIC__, two = document.querySelector('.b');
    two.textContent = 'Busy';
    rememberRef(two);
    two.textContent = 'Two';
    return rememberRef(two).identity;
  });
  assert.notEqual(again, refs[1][1]);
  const state = await prepare({ labels: [...refs, ['e8', again], ['e9', null]] });
  assert.deepEqual(state.labels, [['e8', { x: 0, y: 30, width: 40, height: 20 }]]);
  assert.deepEqual(state.notDrawn, { stale: ['e0', 'e9'], notVisible: ['e2'], outsideImage: ['e3'], covered: [], sameElement: ['e1'] });
  const [id, identity] = refs[1];
  assert.deepEqual((await prepare({ ref: { id, identity } })).target, { x: 0, y: 30, width: 40, height: 20 });
});

check('verify reports what the page looks like now, once', async () => {
  const { page, prepare, invoke } = await open('<button id="t" style="position:absolute;left:0;top:0;width:40px;height:20px">A</button><input type="password">');
  const { captureId, viewport, regions } = await prepare({ selector: '#t' });
  await page.evaluate(() => {
    document.querySelector('#t').style.left = '50px';
    // Streaming output: the document changes and grows, the picture does not.
    document.body.append(Object.assign(document.createElement('p'), { style: 'height:5000px' }));
  });
  const after = await invoke({ cmd: 'verify', captureId });
  assert.deepEqual([after.viewport.widthCss, after.target], [viewport.widthCss, { x: 50, y: 0, width: 40, height: 20 }]);
  assert.deepEqual(after.regions.map(region => region.reason), regions.map(region => region.reason));
  assert.equal((await invoke({ cmd: 'verify', captureId })).error.code, 'capture_context_changed');
  const second = await prepare({ selector: '#t' });
  await page.evaluate(() => document.querySelector('#t').remove());
  assert.equal((await invoke({ cmd: 'verify', captureId: second.captureId })).target, null);
});

check('drawing the page needs a renderer the application brings along', async () => {
  const { prepare, invoke } = await open('');
  const { captureId, renderer } = await prepare();
  assert.equal(renderer, false);
  const { error } = await invoke({ cmd: 'dom_capture', captureId });
  assert.equal(error.code, 'capture_backend_unavailable');
  assert.match(error.message, /host-bundled snapdom on window\.snapdom.*window\.snapdom = snapdom/);
});

check('a capture that could not be drawn can still be verified for a native frame', async () => {
  const { page, prepare, invoke } = await open('<div id="t" style="position:absolute;top:560px;width:200px;height:300px"></div>');
  await page.evaluate(() => { window.snapdom = async () => { throw new Error('it broke'); }; });
  const { captureId, shown } = await prepare({ selector: '#t' });
  assert.equal((await invoke({ cmd: 'dom_capture', captureId })).error.message, 'it broke');
  assert.deepEqual((await invoke({ cmd: 'verify', captureId })).shown, shown);
  await installRenderer(page, true);
  const second = await prepare({ selector: '#t' });
  assert.equal((await invoke({ cmd: 'dom_capture', captureId: second.captureId })).error, undefined);
  assert.equal((await invoke({ cmd: 'verify', captureId: second.captureId })).error.code, 'capture_context_changed');
});

check('a field that moves while the page is drawn is covered where it was and where it is', async () => {
  const { page, prepare, invoke } = await open('<input type="password" style="position:absolute;left:100px;top:100px;width:50px;height:50px">');
  await installRenderer(page, true);
  await page.evaluate(() => {
    const draw = window.snapdom;
    window.snapdom = async (...args) => {
      const drawn = await draw(...args);
      document.querySelector('input').style.left = '300px';
      return drawn;
    };
  });
  const drawn = await invoke({ cmd: 'dom_capture', captureId: (await prepare()).captureId });
  assert.deepEqual(await pixels(page, drawn, [[125, 125], [225, 125], [325, 125]]), [BLACK, RED, BLACK]);
});

for (const clips of [true, false]) {
  check(`the visible part of a scrolled page is drawn and covered (${clips ? 'viewport' : 'whole document'})`, async () => {
    const { page, prepare, invoke } = await open(`<div style="height:3000px"></div>
      <div id="marker" style="position:absolute;left:200px;top:1100px;width:50px;height:50px"></div>
      <input type="password" style="position:absolute;left:100px;top:1100px;width:50px;height:50px;box-sizing:border-box;border:0">`);
    await installRenderer(page, clips);
    await page.evaluate(() => scrollTo(0, 1000));
    const { captureId, renderer } = await prepare();
    assert.equal(renderer, true);
    const drawn = await invoke({ cmd: 'dom_capture', captureId });
    assert.deepEqual([drawn.width, drawn.height, drawn.mimeType, drawn.wholeDocument], [800, 600, 'image/png', !clips]);
    assert.deepEqual(await pixels(page, drawn, [[10, 10], [125, 125], [225, 125]]), [RED, BLACK, GREEN]);
    assert.equal(await page.evaluate(() => scrollY), 1000);
    // The renderer does not even draw the field.
    assert.equal(await page.evaluate(() => window.rendered[0].password), false);
    assert.deepEqual(drawn.after.regions[0].rect, { x: 98, y: 98, width: 54, height: 54 });
  });
}

check('<body> is drawn as the part of the page it takes up, without what sticks out of it', async () => {
  const { page, prepare, invoke } = await open(`<style>html,body{height:100%}</style><div style="height:3000px"></div>
    <div id="marker" style="position:absolute;left:200px;top:100px;width:50px;height:50px"></div>`);
  await page.evaluate(() => scrollTo(0, 1000));
  const draw = async () => invoke({ cmd: 'dom_capture', captureId: (await prepare({ selector: 'body' })).captureId });
  await installRenderer(page, true);
  const drawn = await draw();
  assert.deepEqual([drawn.width, drawn.height, drawn.area], [800, 600, { x: 0, y: -1000, width: 800, height: 600 }]);
  assert.deepEqual(await pixels(page, drawn, [[225, 125], [225, 160]]), [GREEN, RED]);
  // Older versions have nothing of what the page is scrolled past.
  await installRenderer(page, false);
  const { error } = await draw();
  assert.equal(error.code, 'capture_failed');
  assert.match(error.message, /2\.24\.18/);
  assert.equal(await page.evaluate(() => scrollY), 1000);
});

check('a long page costs no more than its visible part', async () => {
  const { page, prepare, invoke } = await open('<div style="height:4000000px"></div>', { deviceScaleFactor: 2 });
  await installRenderer(page, true);
  const drawn = await invoke({ cmd: 'dom_capture', captureId: (await prepare()).captureId });
  assert.deepEqual([drawn.width, drawn.height], [1600, 1200]);
  assert.deepEqual(await page.evaluate(() => window.rendered.map(({ area }) => area.height)), [600]);
  // A renderer that can only draw the whole document cannot draw this one.
  await installRenderer(page, false);
  const { error } = await invoke({ cmd: 'dom_capture', captureId: (await prepare()).captureId });
  assert.equal(error.code, 'capture_budget_exceeded');
  assert.match(error.message, /2\.24\.18/);
});

check('a window beyond the pixel budget is drawn smaller', async () => {
  // 6016x3384 device pixels.
  const { page, prepare, invoke } = await open('<input type="password" style="position:absolute;left:100px;top:100px;width:120px;height:30px">', { width: 3008, height: 1692, deviceScaleFactor: 2 });
  await installRenderer(page, true);
  const drawn = await invoke({ cmd: 'dom_capture', captureId: (await prepare()).captureId });
  assert(drawn.width > 5000 && drawn.width * drawn.height <= 16000000, `${drawn.width}x${drawn.height}`);
  assert(Math.abs(drawn.width / drawn.height - 3008 / 1692) < 0.01);
  assert.deepEqual(await pixels(page, drawn, [[250, 200], [2000, 1000]]), [BLACK, RED]);
  const small = await invoke({ cmd: 'dom_capture', captureId: (await prepare()).captureId, maxWidth: 300 });
  assert.equal(small.width, 300);
});

check('an element is drawn whole, in front of what is behind it', async () => {
  const { page, prepare, invoke } = await open(`<div style="background:rgb(0,0,255);height:3000px">
    <div id="t" style="position:absolute;left:0;top:2000px;width:100px;height:40px"></div></div>`);
  await page.evaluate(() => {
    window.snapdom = { snapdom: async (node, { scale }) => ({ toCanvas: async () => {
      const canvas = document.createElement('canvas');
      canvas.width = 100 * scale + 4;
      canvas.height = 40 * scale + 4;
      const context = canvas.getContext('2d');
      context.fillStyle = 'rgb(255,0,0)';
      context.fillRect(2, 2, 10, 10);
      return canvas;
    } }) };
  });
  const drawn = await invoke({ cmd: 'dom_capture', captureId: (await prepare({ selector: '#t' })).captureId });
  assert.deepEqual([drawn.width, drawn.height, drawn.area], [100, 40, { x: 0, y: 2000, width: 100, height: 40 }]);
  assert.deepEqual(await pixels(page, drawn, [[0, 0], [9, 9], [10, 10]]), [RED, RED, [0, 0, 255, 255]]);
});

check('an image over its byte budget becomes a JPEG and then shrinks', async () => {
  const { page, prepare, invoke } = await open('');
  await page.evaluate(() => {
    window.snapdom = async (_node, options) => ({ meta: { clip: options.clip }, toCanvas: async () => {
      const canvas = document.createElement('canvas');
      canvas.width = 800;
      canvas.height = 600;
      const context = canvas.getContext('2d'), noise = context.createImageData(800, 600);
      for (let index = 0; index < noise.data.length; index++) noise.data[index] = index % 4 === 3 ? 255 : Math.random() * 256;
      context.putImageData(noise, 0, 0);
      return canvas;
    } });
  });
  const draw = async args => invoke({ cmd: 'dom_capture', captureId: (await prepare()).captureId, ...args });
  const size = drawn => Buffer.from(drawn.base64, 'base64').length;
  const png = await draw();
  assert.deepEqual([png.mimeType, png.width, png.converted], ['image/png', 800, false]);
  // Browsers write JPEGs of different sizes.
  const jpeg = await draw({ maxBytes: (size(png) + size(await draw({ format: 'jpeg' }))) / 2 });
  assert.deepEqual([jpeg.mimeType, jpeg.width, jpeg.converted], ['image/jpeg', 800, true]);
  const small = await draw({ maxBytes: 50000 });
  assert(small.converted && small.width < 800 && size(small) <= 50000, `${small.width} px, ${size(small)} bytes`);
  const named = await draw({ format: 'png', maxBytes: 500000 });
  assert(!named.converted && named.mimeType === 'image/png' && named.width < 800 && size(named) <= 500000);
  // A JPEG has hundreds of bytes before its first pixel.
  for (const maxBytes of [100, 300, 500, 700, 900]) {
    const late = new Promise((_, reject) => { setTimeout(reject, 10000, new Error(`${maxBytes} bytes: no answer`)).unref(); });
    const tiny = await Promise.race([draw({ format: 'jpeg', maxBytes }), late]);
    assert(tiny.error ? tiny.error.code === 'capture_budget_exceeded' : size(tiny) <= maxBytes, `${maxBytes} bytes: ${JSON.stringify(tiny)}`);
  }
});

(async () => {
  browser = await playwright[engine].launch({ headless: true });
  try {
    for (const [name, run] of checks) {
      try {
        await run();
      } catch (error) {
        error.message = `${name}: ${error.message}`;
        throw error;
      }
    }
    console.log(JSON.stringify({ status: 'passed', checks: checks.length, layer: `${engine}_contract`, native: false }));
  } finally {
    await browser.close();
  }
})().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
