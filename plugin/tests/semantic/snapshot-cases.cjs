// What `__CONNECTOR_SNAPSHOT__` promises. Runs inside the page: core.test.cjs passes the source
// of this function there, so it can only use its argument and globals.
module.exports = async function snapshotCases({test, eq, ok, fixture}) {
  const sem = window.__CONNECTOR_SEMANTIC__;
  const snapshot = options => window.__CONNECTOR_SNAPSHOT__({mode: 'ai', ...options});
  const repeat = (count, html) => Array.from({length: count}, (_, i) => html(i)).join('');
  // The rows of a snapshot without refs, which depend on what was numbered before.
  const tree = (options, part = 'snapshot') => snapshot(options)[part].replace(/ \[ref=e\d+\]/g, '').replace(/ref=e\d+, /g, '');
  const refsIn = text => (text.match(/ref=e\d+/g) || []).map(ref => ref.slice(4));
  const elementOf = entry => sem.resolveRef(entry.identity);
  const rows = count => `<ul>${repeat(count, i => `<li><button>Row ${i}</button></li>`)}</ul>`;

  await test('without a token budget every similar row is inline', () => {
    fixture(rows(8));
    for (const options of [{}, {maxTokens: 0}]) {
      const {snapshot: text, refs, allRefs, subtrees, meta} = snapshot(options);
      for (let i = 0; i < 8; i++) ok(text.includes(`button "Row ${i}"`), text);
      eq(Object.keys(refs).length, 8);
      eq([allRefs, subtrees, meta.collapsedCount, meta.refCount], [null, [], 0, 8]);
      eq([meta.inlineComplete, meta.split, meta.truncated, meta.truncatedReason], [true, false, false, null]);
    }
  });

  await test('with a token budget similar rows fold into a subtree and keep their refs', () => {
    fixture(rows(8));
    const {snapshot: text, refs, allRefs, subtrees, meta} = snapshot({maxTokens: 4000});
    ok(/- \.\.\. 6 more listitem items \[collapsed-run\] \(\d+ tokens, see subtrees\[0\]\)/.test(text), text);
    eq([meta.collapsedCount, meta.inlineComplete, meta.split, meta.refCount], [6, false, false, 8]);
    eq(Object.keys(refs).length, 2);
    eq(Object.keys(allRefs).length, 8);
    eq(subtrees.length, 1);
    for (const [ref, {name}] of Object.entries(allRefs)) {
      ok((refs[ref] ? text : subtrees[0].content).includes(`button "${name}" [ref=${ref}]`), `${ref} is lost`);
    }
  });

  await test('rows that fold inside a folded row are complete in its subtree', () => {
    fixture(`<table><tbody>${repeat(7, row => `<tr>${repeat(7, cell => `<td><button>r${row}c${cell}</button></td>`)}</tr>`)}</tbody></table>`);
    const {snapshot: text, allRefs, subtrees, meta} = snapshot({maxTokens: 4000});
    ok(!subtrees.some(subtree => subtree.content.includes('collapsed-run')), 'a subtree is folded itself');
    const shown = [text, ...subtrees.map(subtree => subtree.content)].flatMap(refsIn).sort();
    eq(shown, Object.keys(allRefs).sort());
    eq([shown.length, meta.refCount, meta.collapsedCount], [49, 49, 15]);
  });

  await test('a page over the budget still accounts for every ref', () => {
    fixture(`<div id="shell"><nav>${repeat(30, i => `<a href="#${i}" class="n${i}">Link ${i}</a>`)}</nav><main>${rows(40)}${repeat(60, i => `<button class="b${i}">Item ${i}</button>`)}</main></div>`);
    const {snapshot: text, refs, allRefs, subtrees, meta} = snapshot({maxTokens: 400});
    eq([meta.split, meta.inlineComplete, meta.refCount], [true, false, 130]);
    ok(meta.inlineTokens < 600, `${meta.inlineTokens} tokens for a budget of 400`);
    eq(refsIn(text).sort(), Object.keys(refs).sort());
    eq([text, ...subtrees.map(subtree => subtree.content)].flatMap(refsIn).sort(), Object.keys(allRefs).sort());
  });

  await test('rows shorter than the line that would stand for them stay inline', () => {
    fixture(`<main><section aria-label="Orders"><div>${repeat(60, i => `<button class="b${i}">Order number ${i}</button>`)}</div><hr></section><footer><b></b></footer></main>`);
    const {snapshot: text, subtrees} = snapshot({maxTokens: 150});
    ok(/rest of div \(\d+ nodes\)\].*\n {6}- separator\n {4}- footer\n {6}- b$/.test(text), text);
    eq(subtrees.length, 1);
  });

  await test('what a presentation wrapper holds stays below its closest ancestor with a row', () => {
    fixture('<main><section aria-label="Files"><div role="presentation"><div class="bar"><button>Open</button></div><div role="none"><button>Save</button></div></div><button>Close</button></section></main>'
      + '<div role="presentation"><div role="presentation"><div role="dialog" aria-label="Delete"><h2>Delete?</h2><button>Yes</button></div></div></div>');
    eq(tree({maxDepth: 0}), [
      '- body',
      '  - main',
      '    - region "Files"',
      '      - div',
      '        - button "Open"',
      '      - button "Save"',
      '      - button "Close"',
      '  - dialog "Delete" [overlay=o1]',
      '    - heading "Delete?" [level=2]',
      '    - button "Yes"',
    ].join('\n').replace('- body', '# overlays: o1 "Delete" [' + (r => `${Math.round(r.width)}x${Math.round(r.height)}`)(document.querySelector('[role=dialog]').getBoundingClientRect()) + '] -- rescope via meta.overlays[].selector\n- body'));
  });

  await test('a portal is a child of the element that controls it, also through presentation wrappers', () => {
    fixture('<main><button aria-controls="menu">File</button><button>Edit</button></main><div role="presentation" id="menu"><ul role="menu" aria-label="File"><li role="menuitem" tabindex="0" aria-controls="recent">Recent</li></ul></div><div id="recent" role="menu" aria-label="Recent"><li role="menuitem" tabindex="0">notes.txt</li></div>');
    eq(tree(), [
      '- body',
      '  - main',
      '    - button "File"',
      '      - menu "File" [portal]',
      '        - menuitem "Recent"',
      '          - menu "Recent" [portal]',
      '            - menuitem "notes.txt"',
      '    - button "Edit"',
    ].join('\n'));
    // From outside the scope, and in both directions between the same elements.
    fixture('<main id="scope"><button id="a" aria-owns="b">A</button></main><div role="none" id="b" aria-owns="a"><button>B</button></div>');
    eq(tree({selector: '#scope'}), '- main\n  - button "A B"\n    - button "B" [portal]');
  });

  await test('what an element owns comes in the order it says, what it controls stays in place', () => {
    const rows = html => { fixture(html); return tree().match(/"[^"]*"/g).map(name => name.slice(1, -1)); };
    const options = ['a', 'b', 'c'].map(id => `<div role="option" id="${id}">${id}</div>`).join('');
    eq(rows(`<div role="listbox" aria-label="Sorted" aria-owns="c d a">${options}</div><div role="option" id="d">d</div>`), ['Sorted', 'b', 'c', 'd', 'a']);
    eq(rows(`<div role="group" aria-label="City" aria-controls="list"><div role="listbox" id="list" aria-label="Cities">${options}</div><button>Clear</button></div>`), ['City', 'Cities', 'a', 'b', 'c', 'Clear']);
  });

  await test('a cut snapshot names its cause', () => {
    const reason = options => {
      const {snapshot: text, meta} = snapshot(options);
      eq([meta.truncated, meta.inlineComplete], [true, false]);
      ok(text.split('\n').pop().startsWith(`# ... truncated (${meta.truncatedReason}: `), text.slice(-200));
      return meta;
    };
    fixture(`<div><div><div>${rows(3)}</div></div></div>`);
    eq(reason({maxDepth: 2}).truncatedReason, 'maxDepth');
    eq(reason({maxElements: 4}).truncatedReason, 'maxElements');
    eq(snapshot({maxElements: 4}).meta.elementCount, 4);
    for (const options of [{maxDepth: 7}, {maxElements: 11}]) eq(snapshot(options).meta.truncatedReason, null);
    // Too deep where it is, but shown below the button that controls it.
    fixture('<button aria-controls="menu">File</button><div><div><ul id="menu" role="menu"></ul></div></div>');
    const {snapshot: shown, meta: complete} = snapshot({maxDepth: 2});
    ok(shown.includes('- menu [portal]'), shown);
    eq([complete.truncated, complete.truncatedReason], [false, null]);
    fixture(repeat(6000, i => `<div class="c${i}"><button>Row ${i}</button></div>`));
    const slow = reason({timeBudgetMs: 1});
    eq(slow.truncatedReason, 'time');
    ok(slow.elementCount < 12001, 'nothing was left out');
    ok(snapshot({timeBudgetMs: 1}).snapshot.includes('timeBudgetMs'), 'no way out is named');
    eq(snapshot({timeBudgetMs: 10000}).meta.elementCount, 12001);
  });

  await test('0 lifts the depth and element limits, and names and depth have no hidden ones', () => {
    let deepest = fixture('<div></div>');
    for (let i = 0; i < 1500; i++) deepest = deepest.appendChild(document.createElement('div'));
    deepest.innerHTML = '<button>Deepest</button>';
    const {snapshot: text, refs, meta} = snapshot({maxDepth: 0, maxElements: 0, timeBudgetMs: 10000});
    eq([meta.elementCount, meta.truncatedReason], [1503, null]);
    ok(/- button "Deepest" \[ref=e\d+\]$/.test(text), text.slice(-80));
    eq(elementOf(Object.values(refs)[0]).textContent, 'Deepest');
    ok(snapshot({maxTokens: 500, timeBudgetMs: 10000}).meta.split, 'the budget did not split a deep page');
    fixture(`<button>${'word '.repeat(20000)}</button><button>After</button>`);
    const long = snapshot();
    ok(long.snapshot.includes('button "After"'), 'a long name ended the snapshot');
    eq(elementOf(Object.values(long.refs)[0]).textContent.length, 100000);
  });

  await test('a selector without a match is an error', () => {
    fixture('<main>Here</main>');
    const failure = selector => { try { snapshot({selector}); } catch (error) { return error; } };
    eq(failure('#missing').code, 'target_not_found');
    ok(failure('#missing').message.includes('#missing'));
    eq(failure('main[').name, 'SyntaxError');
  });

  await test('an element has the same ref in every read, whatever changes around it', () => {
    fixture('<nav><button>Home</button></nav><ul><li><button>Row 1</button></li><li><button>Row 2</button></li></ul>');
    const refOf = options => Object.fromEntries(Object.entries(snapshot(options).refs).map(([ref, {name}]) => [name, ref]));
    const buttons = read => Array.from(document.querySelectorAll('button'), read);
    const marks = () => buttons(button => button.getAttribute('data-connector-ref'));
    const first = refOf();
    eq(marks(), Object.values(first));
    document.querySelector('ul').insertAdjacentHTML('afterbegin', '<li><button>Row 0</button></li>');
    eq(refOf({selector: 'li:last-child'}), {'Row 2': first['Row 2']});
    const {'Row 0': added, ...others} = refOf();
    eq(others, first);
    ok(!Object.values(first).includes(added), 'the new row has the ref of another one');
    eq(marks(), [first.Home, added, first['Row 1'], first['Row 2']]);
    eq(buttons(button => sem.rememberRef(button).ref), marks());
    document.querySelector('nav').hidden = true;
    refOf();
    eq(marks(), [null, added, first['Row 1'], first['Row 2']]);
    document.querySelector('nav').hidden = false;
    eq(refOf().Home, first.Home);
  });

  await test('new refs go on from the higher of the numbers that the page and the host have reached', () => {
    const next = read => {
      fixture('<button>Save</button>');
      return Number(read().slice(1));
    };
    const refOfSnapshot = refStart => () => Object.keys(snapshot({refStart}).refs)[0];
    const refOfSearch = refStart => () => {
      sem.openScan({until: Infinity, refStart});
      return sem.rememberRef(document.querySelector('button')).ref;
    };
    const first = next(refOfSnapshot());
    eq([next(refOfSnapshot(0)), next(refOfSnapshot(first))], [first + 1, first + 2]);
    eq([next(refOfSnapshot(first + 50)), next(refOfSnapshot(first + 50))], [first + 50, first + 51]);
    eq([next(refOfSearch(first + 70)), next(refOfSearch(first))], [first + 70, first + 71]);
  });

  await test('a scope shows what is in it, even while it is hidden', () => {
    for (const style of ['display:none', 'visibility:hidden']) {
      fixture(`<div style="${style}"><div id="form"><label>Name <input></label><button>Save</button><button hidden>Internal</button></div></div>`);
      const {refs} = snapshot({selector: '#form'});
      eq(Object.values(refs).map(({name}) => name), ['Name', 'Save']);
      const shown = Array.from(document.querySelectorAll('input, button:not([hidden])'));
      ok(shown.every((el, i) => elementOf(Object.values(refs)[i]) === el), 'a ref does not work');
      eq(shown.map(el => sem.rememberRef(el).ref), Object.keys(refs));
    }
  });

  await test('a ref works whatever hides its element, during the snapshot or later', () => {
    const label = '<label for="i">Name <b hidden>x</b></label>';
    for (const [html, selector, later] of [
      [`<div id="s" hidden>${label}<input id="i"></div>`, '#s'],
      [`<div hidden>${label}<div id="s"><input id="i"></div></div>`, '#s'],
      [`<div id="s">${label}<input id="i"></div>`, undefined, () => { document.querySelector('#s').hidden = true; }],
      ['<button id="i">Save <b hidden>x</b></button>', undefined, () => { document.querySelector('#i').style.visibility = 'hidden'; }],
      // Chromium does not render what is in a meter.
      ['<p id="l">Save <b style="visibility:hidden">x</b></p><meter><button id="i" aria-labelledby="l"></button></meter>'],
      // The button is shown although the scope is not.
      ['<div id="s" style="visibility:hidden"><button id="i" style="visibility:visible">Save <b style="visibility:hidden">x</b></button></div>', '#s'],
      ['<div id="s" hidden><p id="l">Save <b hidden>x</b></p><div aria-controls="i"></div></div><button id="i" aria-labelledby="l"></button>', '#s'],
    ]) {
      fixture(html);
      const {refs} = snapshot({selector});
      later?.();
      eq(Object.values(refs).map(ref => elementOf(ref)?.id), ['i'], html);
    }
  });

  await test('what works without a script of the app has a ref, and a field without a role says what it is', () => {
    const types = ['password', 'date', 'time', 'datetime-local', 'month', 'week', 'color', 'file'];
    const others = {
      editor: '<div contenteditable="true" id="editor"><p contenteditable="true">Text</p><p contenteditable="false">Image <i contenteditable id="caption">Caption</i></p></div>',
      title: '<h2 contenteditable id="title">Title</h2>', note: '<div contenteditable role="textbox" id="note">Text</div>', log: '<textarea role="log" id="log"></textarea>', row: '<select role="row" id="row"></select>',
      summary: '<details><summary role="heading" id="summary">More</summary></details>', file: '<button role="treeitem" id="a.txt">a</button><a href="#" role="treeitem" style="cursor:default" id="b.txt">b</a>',
    };
    fixture(types.map(type => `<input type="${type}" id="${type}">`).join('') + Object.values(others).join('') + '<p contenteditable="false">No</p><input type="hidden" id="hidden">');
    const {refs, snapshot: text} = snapshot();
    const rowOf = Object.fromEntries(Object.entries(refs).map(([ref, entry]) => [elementOf(entry)?.id, text.split('\n').find(row => row.includes(`[ref=${ref}`)).trim().replace(`ref=${ref}`, 'ref')]));
    // WebKit shows a text field for a type that it does not have.
    const field = type => document.getElementById(type).type === type ? `- input${type === 'password' ? ' "[redacted]"' : ''} [ref, type=${type}]` : '- textbox [ref]';
    eq(rowOf, {
      ...Object.fromEntries(types.map(type => [type, field(type)])),
      editor: '- div [ref, contenteditable]', caption: '- i [ref, contenteditable]', title: '- heading "Title" [ref, contenteditable, level=2]', note: '- textbox [ref]', log: '- log [ref]', row: '- row [ref]',
      summary: '- heading "More" [ref]', 'a.txt': '- treeitem "a" [ref]', 'b.txt': '- treeitem "b" [ref]',
    });
    const hidden = snapshot({selector: '#hidden'});
    eq([hidden.snapshot, hidden.refs], ['- input [type=hidden]', {}]);
  });

  await test('each ref has a selector for exactly its element and nothing that clicking does not need', () => {
    fixture('<form><input name="id"><input name="className"><input name="parentNode2"><button>A</button></form>'
      + '<button id="twice">B</button><button id="twice">C</button><button id="1 of &quot;2&quot;">D</button><button id="">E</button>'
      + '<p data-testid="t"><button>F</button></p><p data-testid="t"><button>G</button></p><p data-testid="a&quot;]b\\"><button>H</button></p>'
      + '<a href="https://example.com/"><span tabindex="0">I</span></a><svg width="9" height="9"><g tabindex="0"><path d=""/></g><g tabindex="0"/></svg><my-tag tabindex="0">J</my-tag>');
    const {refs, meta} = snapshot();
    eq(meta.refCount, 16);
    for (const {tag, name, selector, identity, role, ...rest} of Object.values(refs)) {
      eq(rest, {});
      const matches = document.querySelectorAll(selector);
      eq([selector, matches.length], [selector, 1]);
      ok(matches[0] === sem.resolveRef(identity), `${selector} finds another element`);
      eq([tag, role], [matches[0].tagName.toLowerCase(), sem.getRole(matches[0]) ?? undefined]);
    }
    const host = fixture('<div><button id="outside">Outside</button></div>').appendChild(document.createElement('div'));
    host.attachShadow({mode: 'open'}).innerHTML = '<p><button id="outside">Inside</button></p>';
    const inside = Object.values(snapshot({shadowDom: true}).refs).find(entry => entry.name === 'Inside');
    let found = 'nothing';
    try { found = document.querySelector(inside.selector); } catch (error) { found = error.name; }
    eq(found, 'SyntaxError', 'a selector that cannot reach into the shadow tree must not find something else');
  });

  await test('an element keeps its ref until it changes, and no other element ever gets it', () => {
    fixture('<button>Save</button><button>Open</button>');
    const [save, open] = document.querySelectorAll('button');
    const first = snapshot().refs, [saveRef, openRef] = Object.keys(first);
    for (let i = 0; i < 3; i++) eq(snapshot().refs, first);
    save.textContent = 'Saved';
    eq(elementOf(first[saveRef]), null, 'the element is not what the ref named');
    const changed = snapshot().refs;
    eq([Object.keys(changed).length, saveRef in changed, changed[openRef]], [2, false, first[openRef]]);
    open.hidden = true;
    ok(elementOf(first[openRef]) === open, 'hiding an element makes it another one');
    open.remove();
    document.body.insertAdjacentHTML('beforeend', '<button>Open</button>');
    eq(elementOf(first[openRef]), null);
    const replaced = snapshot().refs;
    eq([Object.keys(replaced).length, Object.keys(replaced).filter(ref => ref in first)], [2, []]);
    document.body.append(open);
    ok(elementOf(first[openRef]) === open, 'an element that comes back is another one');
  });

  await test('refs work for as long as their elements stay as they are, however many there are', () => {
    const buttons = repeat(10250, i => `<button>${i}</button>`);
    fixture(`<button>Menu</button><div>${buttons}</div><div>${buttons}</div>`);
    const [replaced, renamed] = document.querySelectorAll('div');
    const read = () => {
      const {refs, meta} = snapshot({timeBudgetMs: 10000});
      eq([meta.truncatedReason, meta.refCount], [null, 20501]);
      return refs;
    };
    // Only some, because each check computes a name. The oldest refs would go first.
    const some = refs => Object.values(refs).filter((_, i) => i < 50 || i % 100 === 0);
    const lost = refs => some(refs).filter(entry => !elementOf(entry)).map(entry => entry.name);
    const first = read();
    eq(lost(first), []);
    replaced.replaceWith(replaced.cloneNode(true));
    for (const button of renamed.children) button.textContent += '!';
    const second = read();
    // The next read makes room.
    snapshot({selector: 'button'});
    eq(lost(second), []);
    // Only a ref that is still remembered would work again now.
    document.body.append(replaced);
    for (const button of renamed.children) button.textContent = button.textContent.slice(0, -1);
    eq(lost(first), some(first).slice(1).map(entry => entry.name), 'refs that could not work any more were kept');
  });

  await test('only a snapshot that may mark the page writes into it', () => {
    const html = '<button>Save</button><div style="position:fixed;z-index:5;width:200px;height:90px"><button>Dock</button></div>';
    fixture(html);
    const before = document.body.innerHTML;
    const {meta} = snapshot({stampRefs: false});
    eq(document.body.innerHTML, before);
    ok(document.querySelector(meta.overlays[0].selector) === document.querySelector('div'), meta.overlays[0].selector);
    for (const mode of ['accessibility', 'structure']) window.__CONNECTOR_SNAPSHOT__({mode, stampRefs: false});
    eq(document.body.innerHTML, before);
  });

  await test('overlay selectors find their own overlay after the order changed', () => {
    fixture('<div class="a" style="position:fixed;z-index:1;width:200px;height:90px">First</div><div class="b" style="position:fixed;z-index:2;width:200px;height:90px">Second</div><div role="dialog" id="my dialog" aria-label="Third">Text</div>');
    const [a, b] = document.querySelectorAll('div');
    const check = () => {
      const {overlays} = snapshot().meta;
      eq(overlays.length, 3);
      for (const {title, selector} of overlays) {
        const matches = document.querySelectorAll(selector);
        eq([selector, matches.length], [selector, 1]);
        ok(title === (matches[0].getAttribute('aria-label') || matches[0].textContent), `${selector} is not "${title}"`);
      }
      return overlays.map(overlay => overlay.title);
    };
    eq(check(), ['Second', 'First', 'Third']);
    a.style.zIndex = 3;
    eq(check(), ['First', 'Second', 'Third']);
    b.remove();
    const added = document.body.appendChild(a.cloneNode());
    added.textContent = 'Second';
    added.style.zIndex = 2;
    eq(check(), ['First', 'Second', 'Third']);
  });

  await test('an overlay that belongs to another one is shown before it, and once', () => {
    fixture(`<main>${repeat(40, i => `<button class="b${i}">Background ${i}</button>`)}</main>`
      + `<div role="dialog" aria-label="Edit" style="position:fixed;z-index:10;inset:50px">${repeat(20, i => `<input class="f${i}" aria-label="Field ${i}">`)}<input id="city" role="combobox" aria-label="City" aria-controls="cities"></div>`
      + `<ul id="cities" role="listbox" aria-label="Cities" style="position:fixed;z-index:20;width:200px;height:200px">${repeat(3, i => `<li role="option">City ${i}</li>`)}</ul>`);
    document.querySelector('#city').focus();
    const {snapshot: text, allRefs, subtrees, meta} = snapshot({maxTokens: 200});
    eq(meta.overlays.map(overlay => overlay.title), ['Edit', 'Cities']);
    const list = text.indexOf('- listbox "Cities"');
    ok(list > 0 && text.includes('option "City 2"') && list < text.indexOf('- dialog "Edit"'), text);
    const everywhere = [text, ...subtrees.map(subtree => subtree.content)].join('\n');
    ok(/combobox "City" .*\n +- \[overlay o2: shown above\]/.test(everywhere), 'the dialog does not say where its list is');
    eq(refsIn(everywhere).sort(), Object.keys(allRefs).sort());
  });

  await test('a similar row with an overlay in it does not fold away', () => {
    fixture(`<ul>${repeat(9, i => `<li><button>Row ${i}</button>${i === 6 ? '<div role="dialog" aria-label="Rename">Text</div>' : ''}</li>`)}</ul>`);
    const {snapshot: text, meta} = snapshot({maxTokens: 4000});
    ok(text.includes('dialog "Rename"'), text);
    eq(meta.collapsedCount, 4);
  });

  await test('names of controls are shown, secrets and typed text are not', () => {
    fixture('<div role="tablist" id="auth-tabs"><button role="tab" id="token-list" name="authorization">Tokens</button></div><button data-testid="password-reset">Reset password</button><p id="cookie-note">We use cookies</p>'
      + '<label>API token <input id="api-token" value="typed-secret"></label><div role="textbox" contenteditable="true" id="secret-note" aria-label="Note">typed-secret</div>'
      + '<input type="password" aria-label="hidden-label" value="typed-secret"><button data-sensitive="true">hidden-name</button><button aria-labelledby="private">Copy</button><span id="private" data-connector-sensitive="true">hidden-name</span>');
    const {snapshot: text, refs} = snapshot();
    for (const row of ['tab "Tokens"', 'button "Reset password"', 'textbox "API token"', 'textbox "Note"']) ok(text.includes(row), text);
    eq(Object.values(refs).filter(({name}) => name === '[redacted]').length, 3);
    const both = text + JSON.stringify(refs) + tree({mode: 'accessibility'});
    ok(both.includes('text "We use cookies"'), both);
    ok(!/typed-secret|hidden-/.test(both), both);
    eq([sem.isSensitive(document.querySelector('#token-list')), sem.isSensitive(document.querySelector('#api-token')), sem.isNameSensitive(document.querySelector('#api-token'))], [false, true, false]);
  });

  await test('what an app marks as sensitive is redacted, however it writes the mark', () => {
    const shown = mark => {
      const button = fixture(`<button ${mark}>api-key-0000</button>`);
      const texts = ['ai', 'accessibility'].map(mode => JSON.stringify(snapshot({mode})).includes('api-key-0000'));
      eq([...texts, !sem.isSensitive(button)], [texts[0], texts[0], texts[0]], mark);
      return texts[0];
    };
    const marks = ['data-connector-sensitive', 'data-connector-sensitive=""', 'data-connector-sensitive="true"', 'data-connector-sensitive="key"', 'data-connector-sensitive="false"',
      'data-sensitive="true"', 'data-sensitive', 'data-sensitive="false"'];
    eq(marks.filter(shown), ['data-connector-sensitive="false"', 'data-sensitive', 'data-sensitive="false"']);
  });

  await test('a typed secret shows neither around its field nor below it', () => {
    const editor = html => `<div contenteditable="true" id="api-token">${html}</div>`;
    const everything = mode => JSON.stringify(snapshot({mode}));
    for (const html of [
      '<table><tr><td>Key <textarea name="clientSecret" placeholder="Paste it">typed-secret</textarea></td></tr></table>',
      '<ul role="listbox"><li role="option"><textarea id="api-token">typed-secret</textarea></li></ul>',
      `<ul role="tree"><li role="treeitem">${editor('typed-secret')}</li></ul>`,
      editor('typed-secret<div>typed-secret</div><h2>typed-secret</h2><ul><li><a href="#">typed-secret</a></li></ul>'),
      '<table><tr><td contenteditable="true" id="api-token">typed-secret</td></tr></table>',
      `<button aria-labelledby="api-token"></button><button aria-describedby="api-token">Copy</button>${editor('typed-secret')}`,
      `<div style="position:fixed;z-index:3;width:300px;height:200px">${editor('typed-secret<p>typed-secret</p>')}</div>`,
    ]) {
      fixture(html);
      for (const mode of ['ai', 'accessibility']) ok(!everything(mode).includes('typed-secret'), everything(mode));
    }
    fixture('<table><tr><td>Key <textarea name="clientSecret" placeholder="Paste it">typed-secret</textarea></td></tr></table><div contenteditable="true" id="note"><p>Hello</p><h2>Plan</h2></div>');
    const text = tree({mode: 'accessibility'});
    for (const row of ['cell "Key Paste it"', 'text "Hello"', 'heading "Plan"']) ok(text.includes(row), text);
  });

  await test('a component is named once, where its output starts', async () => {
    const {React, ReactDOM} = window.WorkflowReact, h = React.createElement;
    const Theme = React.createContext('light');
    Theme.displayName = 'Theme';
    const Icon = React.memo(function Icon() { return h('span', {role: 'img', 'aria-label': 'icon'}); });
    const Field = React.forwardRef(function Field(props, ref) { return h('input', {ref, 'aria-label': 'Name'}); });
    const Note = React.memo(React.forwardRef((props, ref) => h('p', {ref})));
    Note.displayName = 'Note';
    const Plain = React.memo(() => h('hr'));
    Plain.displayName = 'Plain';
    const Styled = React.forwardRef((props, ref) => h('div', {ref, role: props.role}, props.children));
    Styled.displayName = 'Styled(div)';
    const Pair = () => h(React.Fragment, null, h('dt'), h('dd'));
    const Card = () => h(Styled, null, h(Field));
    const Quiet = () => h(Styled, {role: 'presentation'}, h('b'), h('i'));
    let update;
    const Form = () => {
      update = React.useState(0)[1];
      return h('form', {'aria-label': 'Edit'}, h('div', null, h(Icon), h(Field)), h(Note), h(Plain), h('dl', null, h(Pair)), h(Card), h(Quiet));
    };
    const App = () => h(Theme.Provider, {value: 'dark'}, h(Form));
    ReactDOM.createRoot(fixture('<div></div>')).render(h(App));
    const settle = async done => { while (!done()) await new Promise(requestAnimationFrame); };
    await settle(() => document.querySelector('form'));
    const expected = [
      '- body',
      '  - div',
      '    - form "Edit" [component=Form]',
      '      - div',
      '        - img "icon" [component=Icon]',
      '        - textbox "Name" [component=Field]',
      '      - p [component=Note]',
      '      - separator [component=Plain]',
      '      - dl',
      '        - dt [component=Pair]',
      '        - dd',
      '      - div [component=Card]',
      '        - textbox "Name" [component=Field]',
      '      - b [component=Quiet]',
      '      - i',
    ].join('\n');
    eq(tree(), expected);
    // React keeps a second copy of what it updated.
    const form = document.querySelector('form');
    for (let n = 1; n < 3; n++) {
      update(n);
      await new Promise(resolve => setTimeout(resolve, 20));
      eq(tree(), expected);
    }
    ok(form.isConnected, 'the form was replaced');
    ok(!snapshot({reactEnrich: false}).snapshot.includes('component='));
  });
};
