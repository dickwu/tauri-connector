// git-strata #8 remainder: a navigation requested by the page marks the
// document navigating before beforeunload, so the dispatch gate refuses the
// next command instead of letting the old page answer it.
const assert = require('node:assert/strict');
const { test } = require('node:test');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const early = fs.readFileSync(path.join(__dirname, '../js/early.js'), 'utf8').trim().replace(/;$/, '');
const format = fs.readFileSync(path.join(__dirname, '../js/console-format.js'), 'utf8').trim().replace(/;$/, '');

// An API whose functions only note how they are called.
function recorder(steps, names) {
  class Api {}
  for (const name of names) Api.prototype[name] = function (...args) { steps.push([name, this, ...args]); return name; };
  return Api;
}

function page({ navigation, location, formatter = format, clock = Date, entries = 2 } = {}) {
  const listeners = {};
  class HTMLFormElement { constructor(target) { this.target = target; this.submitted = 0; }
    getAttribute(name) { return name === 'target' ? this.target : null; }
    submit() { this.submitted++; } }
  const steps = [];
  const History = recorder(steps, ['back', 'forward', 'go']);
  const printed = [];
  const window = {
    console: { log(...args) { printed.push(args); }, warn() {}, error() {}, info() {}, debug() {} },
    addEventListener(type, fn) { (listeners[type] = listeners[type] || []).push(fn); },
    HTMLFormElement,
    History,
    history: Object.assign(new History(), { length: entries }),
    Navigation: navigation && recorder(steps, ['back', 'forward', 'traverseTo']),
    navigation,
    location,
  };
  window.top = window;
  vm.runInNewContext(`(${early})(${formatter})`, { window, Promise, Date: clock, Math, Object });
  const fire = (type, event) => (listeners[type] || []).forEach((fn) => fn(event));
  return { window, printed, steps, state: window.__CONNECTOR_PAGE_STATE__, fire, HTMLFormElement };
}

test('page state starts with no navigation request', () => {
  assert.equal(page().state.navRequestedAt, 0);
});

test('a form submit nobody prevented marks the document; a prevented or _blank one does not', () => {
  const p = page();
  p.fire('submit', { defaultPrevented: true, target: new p.HTMLFormElement('') });
  assert.equal(p.state.navRequestedAt, 0);
  p.fire('submit', { defaultPrevented: false, target: new p.HTMLFormElement('_blank') });
  assert.equal(p.state.navRequestedAt, 0);
  p.fire('submit', { defaultPrevented: false, target: new p.HTMLFormElement('') });
  assert.ok(p.state.navRequestedAt > 0);
});

test('form.submit() (no submit event) marks the document and still submits', () => {
  const p = page();
  const form = new p.HTMLFormElement('');
  form.submit();
  assert.equal(form.submitted, 1);
  assert.ok(p.state.navRequestedAt > 0);
});

test('Navigation API: cross-document navigations mark, same-document or intercepted ones do not', async () => {
  const handlers = [];
  const navigation = { transition: null, addEventListener(type, fn) { if (type === 'navigate') handlers.push(fn); } };
  const p = page({ navigation });
  handlers.forEach((fn) => fn({ destination: { sameDocument: true }, defaultPrevented: false }));
  await Promise.resolve(); await Promise.resolve();
  assert.equal(p.state.navRequestedAt, 0);
  assert.equal(p.state.navStayed, 1);
  navigation.transition = {};
  p.state.navHintAt = 1;
  handlers.forEach((fn) => fn({ destination: { sameDocument: false }, defaultPrevented: false }));
  await Promise.resolve(); await Promise.resolve();
  assert.equal(p.state.navRequestedAt, 0, 'an app that intercepted keeps the document');
  assert.equal(p.state.navHintAt, 0, 'and what hinted at it is settled');
  assert.equal(p.state.navStayed, 2);
  navigation.transition = null;
  handlers.forEach((fn) => fn({ destination: { sameDocument: false }, defaultPrevented: false }));
  await Promise.resolve(); await Promise.resolve();
  assert.ok(p.state.navRequestedAt > 0);
});

test('Navigation API: a download keeps the document, and an aborted navigation frees it', async () => {
  const listeners = {};
  const navigation = { transition: null, addEventListener(type, fn) { listeners[type] = fn; } };
  const p = page({ navigation });
  assert.equal(p.state.navigationEvents, true, 'the host may rely on these events');
  assert.equal(page().state.navigationEvents, false, 'without the API it may not');
  listeners.navigate({ destination: { sameDocument: false }, downloadRequest: '', defaultPrevented: false });
  await Promise.resolve(); await Promise.resolve();
  assert.equal(p.state.navRequestedAt, 0);
  listeners.navigate({ destination: { sameDocument: false }, downloadRequest: null, defaultPrevented: false });
  await Promise.resolve(); await Promise.resolve();
  assert.ok(p.state.navRequestedAt > 0);
  p.state.navHintAt = 1;
  listeners.navigateerror({});
  assert.equal(p.state.navRequestedAt, 0);
  assert.equal(p.state.navHintAt, 0);
  // `location.href = '/a'; stop()`: over before anyone could look at it.
  listeners.navigate({ destination: { sameDocument: false }, defaultPrevented: false, signal: { aborted: true } });
  listeners.navigateerror({});
  await Promise.resolve(); await Promise.resolve();
  assert.equal(p.state.navRequestedAt, 0);
});

test('a followed link hints at a navigation, unless the document stays', async () => {
  const location = { href: 'http://localhost/list#/a', protocol: 'http:' };
  const link = (href, attributes = {}) => ({ localName: 'a', href, protocol: new URL(href).protocol,
    getAttribute: (name) => attributes[name] ?? null, hasAttribute: (name) => name in attributes });
  const hints = async (target, event = {}, then = () => {}) => {
    const p = page({ location });
    const click = { composedPath: () => [{ localName: 'span' }, target, p.window], defaultPrevented: false, button: 0, ...event };
    p.fire('click', click);
    then(click);
    await Promise.resolve(); await Promise.resolve();
    assert.equal(p.state.navRequestedAt, 0);
    return p.state.navHintAt > 0;
  };
  for (const href of ['http://localhost/next', 'http://localhost/list', 'http://localhost/next#/a', 'https://other.test/'])
    assert.equal(await hints(link(href)), true, href);
  for (const href of ['http://localhost/list#/b', 'http://localhost/list#', 'mailto:someone@app.test', 'javascript:void 0'])
    assert.equal(await hints(link(href)), false, href);
  const next = 'http://localhost/next';
  assert.equal(await hints(link(next, { target: '_blank' })), false);
  assert.equal(await hints(link(next, { download: '' })), false);
  assert.equal(await hints(link(next), { metaKey: true }), false);
  assert.equal(await hints(link(next), {}, (click) => { click.defaultPrevented = true; }), false, 'a router took it');
  assert.equal(await hints({ localName: 'button' }), false);
});

test('a step through the history hints at a navigation until the document says that it stays', () => {
  const location = { href: 'http://localhost/#/a' };
  for (const [api, name, ...args] of [
    ['History', 'back'], ['History', 'forward'], ['History', 'go', -1], ['History', 'go'],
    ['Navigation', 'back'], ['Navigation', 'forward'], ['Navigation', 'traverseTo', 'key'],
  ]) {
    const p = page({ location, navigation: { addEventListener() {} } });
    const target = new p.window[api]();
    assert.equal(target[name](...args), name, 'the app gets what the browser returns');
    assert.deepEqual(p.steps, [[name, target, ...args]]);
    assert.equal(p.steps[0][1], target);
    assert.ok(p.state.navHintAt > 0, `${api}.${name}`);
    assert.equal(p.state.navRequestedFrom, location.href);
    assert.equal(p.state.navRequestedAt, 0);
    p.fire('popstate', {});
    assert.equal(p.state.navHintAt, 0, 'a sheet that closes this way keeps the URL');
  }
  const p = page({ location });
  p.window.history.back();
  p.state.navHintAt += 5;
  p.fire('popstate', {});
  assert.ok(p.state.navHintAt > 0, 'a link followed since is not settled by it');
});

test('with a single history entry only a reload hints at a navigation', () => {
  for (const [hints, api, name, ...args] of [
    [false, 'History', 'back'], [false, 'History', 'forward'], [false, 'History', 'go', -1],
    [true, 'History', 'go'], [true, 'History', 'go', 0],
    [false, 'Navigation', 'back'], [false, 'Navigation', 'forward'], [false, 'Navigation', 'traverseTo', 'key'],
  ]) {
    const p = page({ navigation: { addEventListener() {} }, entries: 1 });
    p.window.history = null; // an app may replace it
    new p.window[api]()[name](...args);
    assert.equal(p.steps.length, 1);
    assert.equal(p.state.navHintAt > 0, hints, `${api}.${name}(${args})`);
  }
});

test('a clock that the app has stopped does not stop the marks', () => {
  let time = 1000;
  const clock = { now: () => time };
  const p = page({ clock });
  clock.now = () => 1;
  p.window.history.back();
  assert.equal(p.state.navHintAt, 1000);
  time = 2000;
  new p.HTMLFormElement('').submit();
  assert.equal(p.state.navRequestedAt, 2000);
  p.fire('pagehide', {});
  assert.equal(p.state.unloadingAt, 2000);
});

test('a requested navigation remembers the URL it leaves', () => {
  const location = { href: 'http://localhost/#/a' };
  const p = page({ location });
  new p.HTMLFormElement('').submit();
  location.href = 'http://localhost/#/b';
  assert.equal(p.state.navRequestedFrom, 'http://localhost/#/a');
});

test('a restored (bfcache) page clears every mark', () => {
  const p = page();
  p.state.unloadingAt = 1; p.state.navRequestedAt = 1; p.state.navHintAt = 1;
  p.fire('pageshow', { persisted: true });
  assert.equal(p.state.unloadingAt, 0);
  assert.equal(p.state.navRequestedAt, 0);
  assert.equal(p.state.navHintAt, 0);
});

test('a value that nobody can print still reaches the console', () => {
  const { proxy, revoke } = Proxy.revocable({}, {});
  revoke();
  for (const formatter of [format, "() => { throw new Error('unprintable'); }"]) {
    const p = page({ formatter });
    p.window.console.log(proxy);
    assert.equal(p.printed.length, 1);
    assert.equal(p.printed[0][0], proxy);
    assert.equal(p.state.logs.length, 1);
  }
});
