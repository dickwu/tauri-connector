// What the page script does besides snapshots: it talks to the host, reports what goes wrong in
// the app, and otherwise stays out of the app's way. Every case gets a page of its own.
const assert = require('node:assert/strict');
const {readFileSync} = require('node:fs');
const {join} = require('node:path');
const {pageScript, stubHost} = require('./page-script.cjs');

module.exports = async function bridgeCases(browser, url) {
  const results = [];
  // `open` loads the page. `before` stands for app code that runs ahead of the page script, and
  // with `clock` time only passes when the case says so.
  async function test(name, run) {
    const page = await browser.newPage();
    async function open({before = () => {}, clock = false, ...options} = {}) {
      if (clock) {
        await page.clock.install({time: '2026-01-01T00:00:00Z'});
        await page.clock.pauseAt('2026-01-01T00:01:00Z');
      }
      await page.addInitScript(stubHost);
      await page.goto(url);
      await page.evaluate(before);
      await page.evaluate(pageScript(options));
      return page;
    }
    let timer;
    const tooLong = new Promise((_, reject) => { timer = setTimeout(reject, 30000, new Error('the case takes too long')); });
    try {
      await Promise.race([run(open), tooLong]);
      results.push({name, passed: true});
    } catch (error) {
      results.push({name, passed: false, error: error.stack});
    } finally {
      clearTimeout(timer);
      await page.close();
    }
  }
  const pushes = (page, command) => page.evaluate(command => host.pushed(command), command);
  const networkReports = async page => (await pushes(page, 'push_runtime'))
    .filter(entry => entry.kind === 'network')
    .map(({level, message, data}) => [data.url.split('/').pop(), level, message]);

  await test('XMLHttpRequest and fetch stay what the browser and the app made them', async open => {
    const page = await open({before() {
      window.app = {XMLHttpRequest, calls: []};
      const {send} = XMLHttpRequest.prototype;
      XMLHttpRequest.prototype.send = Object.assign(function() { app.calls.push('early send'); return send.apply(this, arguments); }, {patchedBy: 'app'});
      const {fetch} = window;
      window.fetch = Object.assign(function() { app.calls.push('early fetch'); return fetch.apply(this, arguments).then(response => app.response = response); }, {patchedBy: 'app'});
    }});
    assert.deepEqual(await page.evaluate(async () => {
      const {send} = XMLHttpRequest.prototype;
      XMLHttpRequest.prototype.send = function() { app.calls.push('late send'); return send.apply(this, arguments); };
      class AppRequest extends XMLHttpRequest {}
      const request = new AppRequest();
      request.open('GET', '/ok');
      await new Promise(done => { request.onloadend = done; request.send(); });
      return {
        same: XMLHttpRequest === app.XMLHttpRequest,
        constants: [XMLHttpRequest.UNSENT, XMLHttpRequest.DONE, request.DONE],
        instance: request instanceof AppRequest && request instanceof XMLHttpRequest,
        added: Object.keys(request).filter(key => key !== 'onloadend'),
        status: request.status,
        marks: [send.patchedBy, fetch.patchedBy],
        response: await fetch('/ok') === app.response,
        calls: app.calls,
      };
    }), {
      same: true, constants: [0, 4, 4], instance: true, added: [], status: 200,
      marks: ['app', 'app'], response: true, calls: ['late send', 'early send', 'early fetch'],
    });
    assert.deepEqual(await networkReports(page), []);
  });

  await test('a failed request is reported once and fails for the app as before', async open => {
    const page = await open();
    const failed = await page.evaluate(async () => {
      const unhandled = [];
      addEventListener('unhandledrejection', event => { event.preventDefault(); unhandled.push(event.reason.name); });
      // The next request starts in a later task: WebKit loses one that starts inside `loadend`.
      const send = (request, path, afterwards = () => {}) => new Promise(done => {
        request.onloadend = () => setTimeout(done);
        request.open('GET', path);
        request.send();
        afterwards();
      });
      // One object for several requests, as some apps do.
      const request = new XMLHttpRequest();
      for (const path of ['/ok', '/missing', '/missing', '/broken']) await send(request, path);
      await send(request, '/slow', () => request.abort());
      request.timeout = 20;
      await send(request, '/slow');

      const abort = new AbortController();
      const aborted = fetch('/slow', {signal: abort.signal}).catch(error => error.name);
      abort.abort();
      const names = [(await fetch('/missing')).status, await aborted, await fetch('/broken').catch(error => error.name)];
      fetch('/broken');
      while (!unhandled.length) await new Promise(done => setTimeout(done, 10));
      await new Promise(done => setTimeout(done, 50));
      return {names, unhandled};
    });
    assert.deepEqual(failed, {names: [404, 'AbortError', 'TypeError'], unhandled: ['TypeError']});
    const reports = await networkReports(page);
    assert.deepEqual(reports.slice(0, 5), [
      ['missing', 'warn', 'xhr completed with status 404'],
      ['missing', 'warn', 'xhr completed with status 404'],
      ['broken', 'error', 'xhr network error'],
      ['slow', 'info', 'xhr aborted'],
      ['slow', 'error', 'xhr timed out'],
    ]);
    // The text of a network error is the browser's.
    assert.deepEqual(reports.slice(5).map(([path, level, message]) => [path, level, level === 'error' || message]).sort(), [
      ['broken', 'error', true],
      ['broken', 'error', true],
      ['missing', 'warn', 'fetch returned HTTP 404'],
      ['slow', 'info', 'fetch aborted'],
    ]);
  });

  await test('a report that cannot be sent is not reported again', async open => {
    const page = await open({before() {
      host.answer = command => fetch('ipc://localhost/' + encodeURIComponent(command));
    }});
    await page.evaluate(() => fetch('ipc://localhost/save_order').catch(() => {}));
    await page.waitForTimeout(100);
    assert.deepEqual((await networkReports(page)).map(([path]) => path), ['save_order']);
  });

  await test('an app without fetch or with a mocked XMLHttpRequest still works and gets its bridge', async open => {
    const mocks = [
      () => { delete window.fetch; window.XMLHttpRequest = function() { this.open = () => {}; this.send = () => 'mocked'; }; },
      () => { window.XMLHttpRequest = class { open() {} send() { return 'mocked'; } }; },
    ];
    for (const before of mocks) {
      const page = await open({before});
      assert.deepEqual(await page.evaluate(() => {
        const request = new XMLHttpRequest();
        request.open('GET', '/ok');
        return [request.send(), host.sockets.length];
      }), ['mocked', 1]);
    }
  });

  await test('route changes are reported and the app can patch history before and after', async open => {
    const page = await open({before() {
      window.app = [];
      history.replaceState = function(state, title, url) { app.push('own replaceState'); return History.prototype.replaceState.call(this, state, title, url); };
    }});
    assert.deepEqual(await page.evaluate(() => {
      const {pushState} = History.prototype;
      History.prototype.pushState = function() { app.push('later pushState'); return pushState.apply(this, arguments); };
      history.pushState({}, '', '/a');
      history.replaceState({}, '', '/b');
      return [app, location.pathname, host.pushed('push_runtime').map(entry => [entry.message, new URL(entry.data.url).pathname])];
    }), [['later pushState', 'own replaceState'], '/b', [['pushState', '/a'], ['replaceState', '/b']]]);
  });

  await test('Tauri passes every call on, in an app with its isolation pattern too', async open => {
    const page = await open({clock: true});
    await page.evaluate(() => {
      console.log('one');
      dispatchEvent(new HashChangeEvent('hashchange'));
      document.body.dispatchEvent(new MouseEvent('click', {altKey: true, shiftKey: true}));
    });
    await page.clock.runFor(3000);
    const arrived = await page.evaluate(() => host.calls.map(call => call.command.split('|')[1]));
    assert.deepEqual([...new Set(arrived)].sort(), ['push_dom', 'push_logs', 'push_runtime', 'set_pointed_element']);
  });

  await test('a failed log push loses nothing, repeats nothing and is tried less and less often', async open => {
    const page = await open({clock: true});
    await page.evaluate(() => {
      window.app = {attempts: [], received: [], failures: 2};
      host.answer = (command, payload) => {
        if (command !== 'plugin:connector|push_logs') return Promise.resolve();
        app.attempts.push(Date.now() - app.start);
        if (app.failures-- > 0) {
          console.info('meanwhile');
          return Promise.reject(new Error('the host is busy'));
        }
        app.received.push(...payload.entries.map(entry => entry.message));
        return Promise.resolve();
      };
      app.start = Date.now();
      console.log('one');
    });
    for (const message of ['two', 'three']) {
      await page.clock.runFor(3000);
      await page.evaluate(message => console.warn(message), message);
    }
    await page.clock.runFor(30000);
    await page.evaluate(() => console.log('four'));
    await page.clock.runFor(3000);
    const {attempts, received} = await page.evaluate(() => app);
    assert.deepEqual(attempts, [3000, 6000, 12000, 39000]);
    assert.deepEqual(received, ['one', 'meanwhile', 'two', 'meanwhile', 'three', 'four']);
  });

  await test('lines the host refuses again and again do not hold up later ones', async open => {
    const page = await open({clock: true});
    const take = () => page.evaluate(() => __CONNECTOR_TAKE_LOGS__().map(entry => entry.message));
    await page.evaluate(() => {
      window.app = {attempts: 0, received: []};
      host.answer = (command, payload) => {
        if (command !== 'plugin:connector|push_logs') return Promise.resolve();
        app.attempts++;
        const messages = payload.entries.map(entry => entry.message);
        if (app.refuses(messages)) return Promise.reject(new Error('the host cannot read this'));
        app.received.push(...messages);
        return Promise.resolve();
      };
      app.refuses = messages => messages.includes('odd');
      console.log('odd');
    });
    await page.clock.runFor(15000);
    await page.evaluate(() => console.error('later'));
    await page.clock.runFor(15000);
    assert.deepEqual(await page.evaluate(() => [app.attempts, app.received]), [4, ['later']]);
    assert.deepEqual(await take(), ['odd'], 'a read has to bring it');
    // The host may refuse every push, for example because the app does not allow them.
    await page.evaluate(() => { app.refuses = () => true; });
    const lines = Array.from({length: 8}, (_, i) => `line ${i}`);
    for (const line of lines) {
      await page.evaluate(line => console.log(line), line);
      await page.clock.runFor(20000);
    }
    assert.deepEqual(await take(), lines);
    assert.deepEqual(await take(), []);
  });

  await test('the host never gets a log entry twice when it asks for the latest ones', async open => {
    const page = await open({clock: true});
    const take = () => page.evaluate(() => __CONNECTOR_TAKE_LOGS__().map(entry => entry.message));
    await page.evaluate(() => {
      host.answer = command => command === 'plugin:connector|push_logs' ? new Promise((_, reject) => { window.fail = reject; }) : Promise.resolve();
      console.log('one');
    });
    await page.clock.runFor(3000);
    await page.evaluate(() => console.log('two'));
    assert.deepEqual(await take(), ['two'], 'the first entry is on its way');
    await page.evaluate(() => fail(new Error('the host is busy')));
    assert.deepEqual(await take(), ['one']);
    assert.deepEqual(await take(), []);
    // A push that is never answered stops the later ones only for a while.
    const batches = async () => (await pushes(page, 'push_logs')).map(push => push.entries.map(entry => entry.message));
    await page.evaluate(() => console.log('three'));
    await page.clock.runFor(6000);
    await page.evaluate(() => console.log('four'));
    await page.clock.runFor(20000);
    assert.deepEqual(await batches(), [['one'], ['three']], 'two pushes at once');
    await page.clock.runFor(13000);
    assert.deepEqual(await batches(), [['one'], ['three'], ['four']]);
    assert.deepEqual(await page.evaluate(() => __CONNECTOR_LOGS__.map(entry => entry.message)), ['one', 'two', 'three', 'four']);
  });

  await test('log entries a busy page would hand over too late go with the next push', async open => {
    const page = await open({clock: true});
    const take = ms => page.evaluate(ms => __CONNECTOR_TAKE_LOGS__(Date.now() + ms).map(entry => entry.message), ms);
    const pushed = async () => (await pushes(page, 'push_logs')).flatMap(({entries}) => entries.map(entry => entry.message));
    await page.evaluate(() => console.log('one'));
    assert.deepEqual(await take(-1), [], 'the host has stopped waiting');
    await page.clock.runFor(3000);
    assert.deepEqual(await pushed(), ['one']);
    await page.evaluate(() => console.log('two'));
    assert.deepEqual(await take(0), ['two']);
    await page.clock.runFor(3000);
    assert.deepEqual(await pushed(), ['one']);
  });

  await test('a lost connection comes back quickly, one that keeps failing is retried less often', async open => {
    const page = await open({clock: true});
    const sockets = () => page.evaluate(() => host.sockets.length);
    async function reconnectsAfter(ms) {
      const before = await sockets();
      await page.evaluate(() => host.sockets.at(-1).close());
      await page.clock.runFor(ms - 1);
      assert.equal(await sockets(), before, `connected again before ${ms} ms`);
      await page.clock.runFor(1);
      assert.equal(await sockets(), before + 1, `not connected again after ${ms} ms`);
    }
    for (const ms of [100, 200, 400, 800, 1600, 3200, 5000]) await reconnectsAfter(ms);
    await page.evaluate(() => host.sockets.at(-1).open());
    // The host turned this one away at once.
    await reconnectsAfter(5000);
    await page.evaluate(() => host.sockets.at(-1).open());
    await page.clock.runFor(6000);
    await reconnectsAfter(100);
  });

  await test('replies go out over the socket the bridge opened, whatever the app does to WebSocket', async open => {
    const page = await open({before() {
      host.sent = () => host.sockets[0].sent;
    }});
    assert.deepEqual(await page.evaluate(async () => {
      window.WebSocket = class {};
      const [socket] = host.sockets;
      socket.open();
      const {type, windowId, bridgeKey} = socket.sent[0];
      return [type, windowId, bridgeKey, (await socket.run('1 + 1')).result];
    }), ['hello', 'main', 'key', 2]);
  });

  await test('a page answers whether it is alive without compiling the question', async open => {
    const [, question] = readFileSync(join(__dirname, '../../src/bridge.rs'), 'utf8').match(/"(\/\*__CONNECTOR_LIVENESS__\*\/[^"]*)"/);
    const answer = Function(`return (${question})`)();
    const ask = (page, scripts) => page.evaluate(async scripts => {
      // Compiling is always allowed as long as the browser is still in the call that runs this.
      await new Promise(done => setTimeout(done));
      const [socket] = host.sockets;
      if (socket.readyState !== 1) socket.open();
      const replies = [];
      for (const script of scripts) replies.push(await socket.run(script));
      // The browser tells the page of a violation in a later task.
      await new Promise(done => setTimeout(done, 50));
      return replies.map(reply => 'error' in reply ? 'failed' : reply.result);
    }, scripts);
    assert.deepEqual(await ask(await open(), [question, `${question} + 1`]), [answer, answer + 1]);
    const strict = await open({before() {
      document.head.innerHTML = '<meta http-equiv="Content-Security-Policy" content="script-src \'unsafe-inline\'">';
      window.app = 0;
      addEventListener('securitypolicyviolation', () => app++);
    }});
    assert.deepEqual(await ask(strict, []), []);
    const reports = () => strict.evaluate(() => app);
    const before = await reports();
    assert.deepEqual(await ask(strict, [question, question]), [answer, answer]);
    assert.equal(await reports(), before);
    assert.deepEqual(await ask(strict, ['1']), ['failed'], 'this page can compile scripts');
    assert.ok(await reports() > before, 'violations are not counted');
  });

  await test('a reply is serialised once and one over the limit costs only itself', async open => {
    const page = await open({maxReplyBytes: 2000});
    const replies = await page.evaluate(async () => {
      const [socket] = host.sockets;
      socket.open();
      const run = async script => { const {id, ...reply} = await socket.run(script); return reply; };
      return {
        counted: await run('({toJSON() { window.serialised = (window.serialised || 0) + 1; return "small"; }})'),
        serialised,
        long: await run('"x".repeat(1900)'),
        tooLong: await run('"x".repeat(2000)'),
        next: await run('Promise.resolve([1, null])'),
        cyclic: await run('window'),
        nothing: await run('undefined'),
        thrown: await run('(() => { throw new TypeError("no such thing"); })()'),
        thrownAfterWrite: await run('(() => { fetch("/ok", {method: "POST"}); throw new Error("too late"); })()'),
      };
    });
    assert.deepEqual([replies.counted, replies.serialised], [{result: 'small'}, 1]);
    assert.equal(replies.long.result.length, 1900);
    assert.match(replies.tooLong.error, /^response_too_large: /);
    assert.equal(replies.tooLong.effect, 'possible');
    assert.deepEqual([replies.next, replies.nothing], [{result: [1, null]}, {}]);
    assert.match(replies.cyclic.result, /^\[object /);
    assert.deepEqual(replies.thrown, {error: 'no such thing', effect: 'none'});
    assert.deepEqual(replies.thrownAfterWrite, {error: 'too late', effect: 'possible'});
  });

  await test('whatever the app throws, the host hears of it in words', async open => {
    const page = await open({before() {
      const fails = () => { throw new Error('not readable'); };
      const cyclic = {code: 7};
      cyclic.self = cyclic;
      const {proxy: revoked, revoke} = Proxy.revocable({}, {});
      revoke();
      const frame = document.body.appendChild(document.createElement('iframe'));
      frame.sandbox = '';
      window.app = {thrown: {
        error: new TypeError('boom'),
        withoutMessage: new TypeError(),
        listOfMessages: {statusCode: 400, message: ['name must be a string']},
        text: '100%% sure',
        nothing: null,
        missing: undefined,
        big: 10n,
        cyclic,
        unreadable: Object.defineProperties({code: 5}, {message: {get: fails, enumerable: true}, stack: {get: fails}}),
        bare: Object.create(null),
        response: new Response(''),
        revoked,
        foreign: frame.contentWindow,
      }};
      window.fetch = () => Promise.reject(app.reason);
    }});
    const words = {
      error: 'boom',
      withoutMessage: 'TypeError',
      listOfMessages: '{"statusCode":400,"message":["name must be a string"]}',
      text: '100%% sure',
      nothing: 'null',
      missing: 'undefined',
      big: '10',
      cyclic: '{"code":7,"self":"[Circular]"}',
      unreadable: '{"code":5}',
      bare: '{}',
      response: '[object Response]',
      revoked: '"[unserializable]"',
      foreign: '[Window]',
    };
    const heard = await page.evaluate(async () => {
      const [socket] = host.sockets, names = Object.keys(app.thrown);
      socket.open();
      const native = (id, fn) => new Promise(resolve => { socket.waiting.set(id, resolve); __CONNECTOR_RUN__(id, fn); });
      const each = async run => Object.fromEntries(await Promise.all(names.map(async name => [name, (await run(name)).error])));
      const rejections = new Promise(done => {
        let left = names.length;
        addEventListener('unhandledrejection', () => { if (!--left) done(); });
      });
      for (const name of names) Promise.reject(app.thrown[name]);
      await rejections;
      const unhandled = host.pushed('push_runtime');
      const passedOn = {};
      for (const name of names) {
        app.reason = app.thrown[name];
        passedOn[name] = await fetch('/').then(null, reason => reason === app.reason);
        console.log(app.reason);
      }
      // A result that is neither JSON nor text is a failure, not silence.
      app.result = Object.create(null);
      app.result.self = app.result;
      const answers = await Promise.all([socket.run('app.result'), native('result', () => app.result)]);
      return {
        socket: await each(name => socket.run(`(() => { throw app.thrown.${name}; })()`)),
        native: await each(name => native(name, () => { throw app.thrown[name]; })),
        kinds: [...new Set(unhandled.map(entry => entry.kind))],
        unhandled: Object.fromEntries(unhandled.map((entry, i) => [names[i], entry.message])),
        reasons: unhandled.slice(0, 3).map(entry => entry.data.reason),
        fetched: Object.fromEntries(host.pushed('push_runtime').slice(names.length).map((entry, i) => [names[i], entry.message])),
        passedOn: Object.values(passedOn).every(Boolean),
        answers: answers.map(answer => ['result' in answer, typeof answer.error]),
      };
    });
    assert.deepEqual(heard, {
      socket: words,
      native: words,
      kinds: ['unhandledrejection'],
      unhandled: words,
      reasons: ['TypeError: boom', 'TypeError', words.listOfMessages],
      fetched: words,
      passedOn: true,
      answers: [[false, 'string'], [false, 'string']],
    });
  });

  await test('the host can read every message, wherever a text was cut', async open => {
    const page = await open({clock: true});
    await page.evaluate(() => {
      const party = '\u{1F389}', [first, second] = party.split('');
      window.app = {
        value: () => ({[second + 'key']: [first, party, second + first, '\\ud83c']}),
        fail() { throw new Error('cut ' + first); },
      };
      document.body.innerHTML = `<a href="#">${'x'.repeat(99)}${party}</a><p id="long">${'y'.repeat(199)}${party}</p>`;
      host.sockets[0].open();
      console.log('cut ' + first);
      console.log('next');
      dispatchEvent(new ErrorEvent('error', {message: 'cut ' + first}));
      document.querySelector('#long').dispatchEvent(new MouseEvent('click', {bubbles: true, altKey: true, shiftKey: true}));
    });
    await page.clock.runFor(3000);
    const replies = await page.evaluate(async () => {
      const [socket] = host.sockets;
      const native = new Promise(resolve => { socket.waiting.set('native', resolve); __CONNECTOR_RUN__('native', app.value); });
      return [await socket.run('app.value()'), await native, await socket.run('app.fail()'), await socket.run('Object.values(__CONNECTOR_SNAPSHOT__({}).refs)[0].name')]
        .map(reply => reply.error || reply.result);
    });
    const value = {'\ufffdkey': ['\ufffd', '\u{1F389}', '\ufffd\ufffd', '\\ud83c']};
    assert.deepEqual(replies, [value, value, 'cut \ufffd', 'x'.repeat(99) + '\ufffd']);
    const [[logs], [report], [{element}]] = await Promise.all(['push_logs', 'push_runtime', 'set_pointed_element'].map(command => pushes(page, command)));
    assert.deepEqual(logs.entries.map(entry => entry.message), ['cut \ufffd', 'next']);
    assert.deepEqual([report.message, element.text], ['cut \ufffd', 'y'.repeat(199) + '\ufffd']);
  });

  await test('a removed part of the page does not stay in memory because it had refs', async open => {
    const page = await open();
    await page.evaluate(() => {
      window.views = [];
      for (let i = 0; i < 20; i++) {
        document.body.innerHTML = `<section>${'<button>Open</button>'.repeat(50)}</section>`;
        views.push(new WeakRef(document.body.firstChild));
        __CONNECTOR_SNAPSHOT__({});
      }
    });
    for (let i = 0; i < 3; i++) await page.requestGC();
    // The last one is still shown, and WebKit can miss some.
    const left = await page.evaluate(() => views.filter(view => view.deref()).length);
    assert.ok(left < 10, `${left} of 20 views are still in memory`);
  });

  // Only Chromium tells how much memory a page uses.
  if (browser.browserType().name() === 'chromium') await test('a short text that the script keeps does not hold the long one it was cut from', async open => {
    const page = await open({before() {
      // The browser's own console would keep what it is given.
      console.log = () => {};
      window.fetch = reason => Promise.reject(reason);
    }});
    const devtools = await page.context().newCDPSession(page);
    const megabytes = async () => {
      await devtools.send('HeapProfiler.collectGarbage');
      const {usedSize, backingStorageSize} = await devtools.send('Runtime.getHeapUsage');
      return (usedSize + backingStorageSize) / 1e6;
    };
    const before = await megabytes();
    assert.deepEqual(await page.evaluate(async () => {
      for (let i = 0; i < 20; i++) {
        const start = `${i},`.repeat(500000).slice(0, 200);
        console.log(start);
        await fetch(new Error(start)).catch(() => {});
      }
      return [__CONNECTOR_LOGS__.length, __CONNECTOR_RUNTIME__.length];
    }), [20, 20]);
    const more = await megabytes() - before;
    assert.ok(more < 5, `40 short texts take ${more.toFixed(1)} MB`);
  });

  await test('a reply says so when the page is about to go', async open => {
    const page = await open({clock: true});
    await page.evaluate(() => host.sockets[0].open());
    const flags = () => page.evaluate(async () => {
      const replies = [];
      for (const script of ['1', 'window', '(() => { throw new Error("no"); })()']) replies.push(await host.sockets[0].run(script));
      return replies.map(reply => 'navigating' in reply ? reply.navigating : 'left out');
    });
    assert.deepEqual(await flags(), ['left out', 'left out', 'left out']);
    for (const mark of ['navRequestedAt', 'navHintAt']) {
      await page.evaluate(mark => { __CONNECTOR_PAGE_STATE__[mark] = Date.now(); }, mark);
      assert.deepEqual(await flags(), [true, true, true], mark);
      await page.clock.runFor(1100);
      assert.deepEqual(await flags(), ['left out', 'left out', 'left out'], `${mark} counts for too long`);
    }
    await page.evaluate(() => {
      window.__CONNECTOR_BOOTSTRAP__ = {now: Date.now};
      Date.now = () => 0;
    });
    assert.deepEqual(await flags(), ['left out', 'left out', 'left out'], 'the clock of the app counts');
  });

  await test('no page gives out a ref number that another page of the window has used', async open => {
    const page = await open();
    const read = refStart => page.evaluate(refStart => __CONNECTOR_SNAPSHOT__({refStart}).refs, refStart);
    const working = refs => page.evaluate(refs => Object.keys(refs).filter(ref => __CONNECTOR_SEMANTIC__.resolveRef(refs[ref].identity)), refs);
    const show = () => page.evaluate(() => { document.body.innerHTML = '<button>Save</button><button>Open</button>'; });
    await show();
    // An app that takes snapshots itself does not know which numbers are free.
    const own = await read();
    const first = await read(0);
    assert.deepEqual(first, own);
    assert.deepEqual(Object.entries(first).map(([ref, {identity}]) => [ref, identity.split('.')[1]]), [['e0', '0'], ['e1', '1']]);
    await page.reload();
    await page.evaluate(pageScript());
    await show();
    assert.deepEqual(Object.keys(await read()), ['e0', 'e1']);
    const second = await read(2);
    assert.deepEqual(Object.keys(second), ['e2', 'e3']);
    assert.deepEqual([await read(4), await read()], [second, second]);
    assert.deepEqual([await working(first), await working(second)], [[], ['e2', 'e3']]);
    // Another page is shown and gives out e4 to e9. Then this one comes back as it was.
    await page.evaluate(() => { for (const type of ['pagehide', 'pageshow']) dispatchEvent(new PageTransitionEvent(type, {persisted: true})); });
    assert.deepEqual(Object.keys(await read()), ['e4', 'e5']);
    const third = await read(10);
    assert.deepEqual(Object.keys(third), ['e10', 'e11']);
    assert.deepEqual([await working(second), await working(third)], [[], ['e10', 'e11']]);
  });

  await test('Alt+Shift+Click always records the element but takes the click only while in use', async open => {
    const page = await open({clock: true});
    await page.evaluate(() => {
      document.body.innerHTML = '<form id="order"><input name="id"><button type="button" class="primary large" id="save">Save</button></form>';
      window.app = 0;
      document.querySelector('#save').addEventListener('click', () => app++);
      // What the app sees of a click, and what the host hears of it.
      window.click = (target, keys = {altKey: true, shiftKey: true}) => {
        app = 0;
        const before = host.pushed('set_pointed_element').length;
        const allowed = document.querySelector(target).dispatchEvent(new MouseEvent('click', {bubbles: true, cancelable: true, ...keys}));
        return {allowed, app, recorded: host.pushed('set_pointed_element').slice(before).map(({element}) => [element.tag, element.id, element.className])};
      };
      host.sockets[0].open();
    });
    const click = (...args) => page.evaluate(args => window.click(...args), args);
    const recorded = [['button', 'save', 'primary large']];
    assert.deepEqual(await click('#save'), {allowed: true, app: 1, recorded});
    assert.deepEqual(await click('#save', {altKey: true}), {allowed: true, app: 1, recorded: []});
    for (const command of [() => host.sockets[0].run('1'), () => __CONNECTOR_RUN__('native', () => 1)]) {
      await page.evaluate(command);
      assert.deepEqual(await click('#save'), {allowed: false, app: 0, recorded});
      await page.clock.runFor(5 * 60 * 1000 - 1);
      assert.deepEqual(await click('#save'), {allowed: false, app: 0, recorded});
      await page.clock.runFor(1);
      assert.deepEqual(await click('#save'), {allowed: true, app: 1, recorded});
    }
    // The field named "id" must not stand in for the id of its form.
    assert.deepEqual(await click('#order'), {allowed: true, app: 0, recorded: [['form', 'order', null]]});
  });

  await test('in the background the page only says that it changed, and only while in use', async open => {
    const page = await open({clock: true});
    const notices = async () => (await pushes(page, 'push_dom')).length;
    assert.deepEqual(await pushes(page, 'push_dom'), [{windowId: 'main', html: '', textContent: '', snapshot: '', snapshotMode: 'ai', refs: '{}', meta: '{}'}],
      'the host may still hold the document that was here before');
    await page.evaluate(() => { document.body.innerHTML = '<main>private text</main><input type="checkbox"><p role="dialog">Saved</p>'; host.sockets[0].open(); });
    await page.clock.runFor(60000);
    assert.equal(await notices(), 1, 'no snapshot to compare with');

    const snapshot = (options = '{}') => page.evaluate(async options =>
      (await host.sockets[0].run(`window.__CONNECTOR_SNAPSHOT__(${options})`)).result.meta.refCount, options);
    const change = () => page.evaluate(() => document.querySelector('main').append('!'));
    await snapshot('{stampRefs: false}');
    assert.equal(await snapshot(), 1);
    assert.deepEqual(await page.evaluate(() => ['ref', 'overlay'].map(mark => document.querySelectorAll(`[data-connector-${mark}]`).length)), [1, 1]);
    await page.clock.runFor(60000);
    assert.equal(await notices(), 1, 'the marks of a snapshot are no change');
    await change();
    assert.equal(await notices(), 2);
    await change();
    await page.clock.runFor(60000);
    assert.equal(await notices(), 2, 'the host knows already');
    await snapshot();
    await page.evaluate(() => document.querySelector('input').click());
    assert.equal(await notices(), 3, 'a box somebody ticks is a change without a changed node');
    await snapshot();
    await page.evaluate(() => document.querySelector('main').toggleAttribute('data-connector-sensitive'));
    assert.equal(await notices(), 4, 'a copy may show what the app has marked as sensitive since then');
    await snapshot();
    await page.clock.runFor(5 * 60 * 1000);
    await change();
    await page.clock.runFor(60000);
    assert.equal(await notices(), 4, 'nobody has used the page for a while');
  });

  await test('the end of a transition or an animation and a popover are changes too', async open => {
    const page = await open();
    assert.deepEqual(await page.evaluate(async () => {
      document.body.innerHTML = '<p>Menu</p>';
      const [socket] = host.sockets, reported = {};
      socket.open();
      // The test sends the events itself: on a locked Mac, WebKit may get no frames, and then no transition ends.
      for (const type of ['transitionend', 'animationend', 'toggle']) {
        await socket.run('window.__CONNECTOR_SNAPSHOT__({})');
        const before = host.pushed('push_dom').length;
        for (let i = 0; i < 2; i++) document.querySelector('p').dispatchEvent(new Event(type));
        reported[type] = host.pushed('push_dom').length - before;
      }
      return reported;
    }), {transitionend: 1, animationend: 1, toggle: 1}, 'after the first change the host knows');
  });

  return results;
};
