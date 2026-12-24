// Focus, keyboard input and form values for one element.
//
// options.action:
//   focus   focuses the element or the one field inside it
//   fill    replaces the value with `text`; date, time, colour, range and
//           <select> fields take a value they can hold
//   type    types `text` at the caret or over the selection
//   press   sends `key`, one key or a combo such as Meta+z
//   select  picks the <option> whose value, or else label, is `text`; a
//           multiple select keeps its other options
// `modifiers` holds flags such as {ctrlKey: true} for type and press.
// `confirm` is called once when the element has the focus, before any input.
// Focusing runs the app's handlers, and a virtual list may give the element to
// another row; if `confirm` returns false, nothing is written.
// `late` returns true once the caller has given up; then no more input is sent.
// `connectorClick` is the helper in click.js; select needs it to find a control
// that the page renders anew.
(async function connectorInput(el, options, connectorClick) {
  const interactionMode = 'synthetic';
  // `dispatched: false` tells the host that nothing ran. Afterwards the page
  // effect monitor says whether a backend-capable call happened meanwhile.
  const fx = (typeof window !== 'undefined' && window && window.__CONNECTOR_EFFECTS__) || null;
  const mark = fx ? fx.mark() : 0;
  let dispatched = false;
  const fail = (code, error, details) => {
    const failure = { code, error, ...details, interactionMode, dispatched };
    if (dispatched) failure.effect = fx && fx.unchangedSince(mark) ? 'none' : 'possible';
    return failure;
  };
  // The focused element, also inside open shadow roots.
  const active = () => {
    let node = document.activeElement;
    while (node && node.shadowRoot && node.shadowRoot.activeElement) node = node.shadowRoot.activeElement;
    return node;
  };
  if (el && el === document.activeElement) el = active();
  if (!el) return fail('target_not_found', 'No unique input target');
  if (!el.isConnected) return fail('target_changed', 'Input target was detached');
  const { late = () => false } = options;
  // The last look before the first event: null, or why nothing is sent.
  const stopped = () => {
    if (options.confirm && !options.confirm()) return fail('target_changed', 'Input target changed while it took the focus');
    return late() ? fail('execution_timeout', 'The time ran out before any input was sent') : null;
  };
  const nameOf = node => node.tagName.toLowerCase() + (node.id ? '#' + node.id : node.name ? '[name="' + node.name + '"]' : '');
  const isDisabled = node => Boolean(node.disabled || node.matches?.(':disabled') || node.getAttribute('aria-disabled') === 'true');
  if (isDisabled(el)) return fail('not_actionable', 'Input target is disabled', { reason: 'disabled' });
  const action = options.action;
  const TEXT_TYPES = ['text', 'search', 'url', 'tel', 'email', 'password', 'number'];
  // Named keys with the legacy keyCode/which and code values that many
  // handlers still read (Monaco keybindings, rc-dialog's Escape, rc-util).
  const NAMED_KEYS = {
    Enter: ['Enter', 13], Tab: ['Tab', 9], Escape: ['Escape', 27], Backspace: ['Backspace', 8],
    Delete: ['Delete', 46], Insert: ['Insert', 45], Home: ['Home', 36], End: ['End', 35],
    PageUp: ['PageUp', 33], PageDown: ['PageDown', 34], ArrowLeft: ['ArrowLeft', 37],
    ArrowUp: ['ArrowUp', 38], ArrowRight: ['ArrowRight', 39], ArrowDown: ['ArrowDown', 40],
    ' ': ['Space', 32], Shift: ['ShiftLeft', 16], Control: ['ControlLeft', 17], Alt: ['AltLeft', 18],
    Meta: ['MetaLeft', 91], CapsLock: ['CapsLock', 20], ContextMenu: ['ContextMenu', 93],
    Pause: ['Pause', 19], PrintScreen: ['PrintScreen', 44], ScrollLock: ['ScrollLock', 145], NumLock: ['NumLock', 144],
  };
  for (let n = 1; n <= 24; n++) NAMED_KEYS['F' + n] = ['F' + n, 111 + n];
  const KEY_ALIASES = { esc: 'Escape', return: 'Enter', space: ' ', spacebar: ' ', del: 'Delete', up: 'ArrowUp', down: 'ArrowDown', left: 'ArrowLeft', right: 'ArrowRight', pgup: 'PageUp', pgdn: 'PageDown' };
  const MODIFIER_NAMES = { ctrl: 'ctrlKey', control: 'ctrlKey', shift: 'shiftKey', alt: 'altKey', option: 'altKey', meta: 'metaKey', cmd: 'metaKey', command: 'metaKey' };
  const PUNCTUATION_CODES = { ';': ['Semicolon', 186], '=': ['Equal', 187], ',': ['Comma', 188], '-': ['Minus', 189], '.': ['Period', 190], '/': ['Slash', 191], '`': ['Backquote', 192], '[': ['BracketLeft', 219], '\\': ['Backslash', 220], ']': ['BracketRight', 221], "'": ['Quote', 222] };
  // Characters a US keyboard types with Shift, by the key they are on.
  const SHIFTED = { '~': '`', '!': '1', '@': '2', '#': '3', '$': '4', '%': '5', '^': '6', '&': '7', '*': '8', '(': '9', ')': '0', '_': '-', '+': '=', '{': '[', '}': ']', '|': '\\', ':': ';', '"': "'", '<': ',', '>': '.', '?': '/' };
  // Resolves "Enter", "a", "Meta+z" or "Control+Shift+Z" to a key, its
  // modifiers and legacy codes; null for anything a keyboard cannot produce.
  function parseKey(spec) {
    const raw = String(spec ?? '');
    let parts = raw.length > 1 && raw.includes('+') ? raw.split('+') : [raw];
    if (parts.length > 1 && parts[parts.length - 1] === '' && parts[parts.length - 2] === '') parts = parts.slice(0, -2).concat('+');
    const mods = {};
    for (const part of parts.slice(0, -1)) {
      const name = MODIFIER_NAMES[part.trim().toLowerCase()];
      if (!name) return null;
      mods[name] = true;
    }
    let key = parts[parts.length - 1];
    if (key.length > 1) key = key.trim();
    if (!key) return null;
    const named = Object.keys(NAMED_KEYS).find(name => name.toLowerCase() === key.toLowerCase()) || KEY_ALIASES[key.toLowerCase()];
    if (named) return { key: named, code: NAMED_KEYS[named][0], keyCode: NAMED_KEYS[named][1], mods };
    if ([...key].length !== 1) return null;
    if (mods.shiftKey && /^[a-z]$/.test(key)) key = key.toUpperCase();
    const upper = key.toUpperCase();
    if (/^[A-Z]$/.test(upper)) return { key, code: 'Key' + upper, keyCode: upper.charCodeAt(0), mods };
    if (/^[0-9]$/.test(key)) return { key, code: 'Digit' + key, keyCode: key.charCodeAt(0), mods };
    const punctuation = PUNCTUATION_CODES[key];
    return { key, code: punctuation ? punctuation[0] : '', keyCode: punctuation ? punctuation[1] : 0, mods };
  }
  function keyEvent(type, parsed, extra) {
    const init = { key: parsed.key, code: parsed.code, keyCode: parsed.keyCode, which: parsed.keyCode, bubbles: true, cancelable: true, composed: true, ...extra, ...parsed.mods };
    const event = new KeyboardEvent(type, init);
    // Engines that ignore the legacy init members still expose them to handlers.
    for (const name of ['keyCode', 'which']) {
      if (event[name] !== parsed.keyCode) {
        try { Object.defineProperty(event, name, { get: () => parsed.keyCode }); } catch (_) {}
      }
    }
    return event;
  }
  // The key press that types one character. A character without a key of its
  // own, such as an ideograph, has no code.
  function typedKey(ch) {
    const parsed = parseKey(SHIFTED[ch] || ch);
    if (SHIFTED[ch] || /^[A-Z]$/.test(ch)) parsed.mods.shiftKey = true;
    return { ...parsed, key: ch };
  }
  // A hidden window gets no frames, and its timers come a second late or, once
  // it is suspended, never. Messages arrive as long as the page runs.
  const pause = ms => new Promise(resolve => {
    if (!document.hidden) return void setTimeout(resolve, ms);
    const began = performance.now();
    const { port1, port2 } = new MessageChannel();
    port1.onmessage = () => {
      if (performance.now() - began < ms) return void port2.postMessage(null);
      port1.close();
      resolve();
    };
    port2.postMessage(null);
  });
  // Focused by script, WebKit selects a whole field and Chromium puts the caret
  // first. Unless the user or the app placed a caret, input goes on after the
  // text that is there. Monaco keeps its own caret and only mirrors it into
  // the surface that has the focus. False when something else has the focus.
  function takeFocus(node) {
    const before = active();
    if (before !== node) {
      const monaco = typeof node.closest === 'function' && node.closest('.monaco-editor');
      const selection = !monaco && node.isContentEditable && typeof getSelection === 'function' ? getSelection() : null;
      const placed = selection && node.contains(selection.anchorNode);
      if (!monaco && node.value && node.selectionStart === 0 && node.selectionEnd === 0) node.setSelectionRange(node.value.length, node.value.length);
      node.focus();
      if (selection && !placed && selection.isCollapsed) { selection.selectAllChildren(node); selection.collapseToEnd(); }
      if (/^(number|email)$/.test(node.type) && typeof getSelection === 'function') getSelection().modify('move', 'forward', 'documentboundary');
      if (active() !== before) dispatched = true;
    }
    return active() === node || Boolean(node.contains && node.contains(active()));
  }
  // Monaco on engines with the EditContext API (Chromium) reads text from
  // textupdate events instead of a textarea; execCommand cannot reach it.
  const editContextOf = node => (typeof TextUpdateEvent === 'function' && node && node.editContext) || null;
  function insertText(node, text) {
    const context = editContextOf(node);
    if (!context) return document.execCommand('insertText', false, text);
    const start = Math.min(context.selectionStart, context.selectionEnd);
    const end = Math.max(context.selectionStart, context.selectionEnd);
    const caret = start + text.length;
    context.updateText(start, end, text);
    context.updateSelection(caret, caret);
    context.dispatchEvent(new TextUpdateEvent('textupdate', { text, updateRangeStart: start, updateRangeEnd: end, selectionStart: caret, selectionEnd: caret }));
    return true;
  }
  // An editor for plain text breaks lines and has no paragraphs.
  const isPlain = node => node.closest('[contenteditable]')?.contentEditable === 'plaintext-only';
  // contenteditable hosts and Monaco do not read a value property; the only
  // generic path is the browser's own editing pipeline. When it is refused the
  // honest answer is not_actionable, never a fake success.
  async function editorInput(target, monacoRoot) {
    const text = String(options.text ?? '');
    if (monacoRoot && action === 'fill') return fail('not_actionable', 'fill on a Monaco editor needs a component adapter; clear it through the app, then use type');
    if (typeof document.execCommand !== 'function') return fail('not_actionable', 'This editor needs a component adapter: document.execCommand is unavailable');
    const inside = node => !!node && (node === focusTarget || (focusTarget.contains && focusTarget.contains(node)) || (monacoRoot && monacoRoot.contains && monacoRoot.contains(node)));
    // Monaco's input surface is a hidden textarea (or an EditContext div);
    // when it already has focus keep it, otherwise focus the surface.
    let focusTarget = target;
    if (monacoRoot) {
      const focused = active();
      focusTarget = (focused && monacoRoot.contains && monacoRoot.contains(focused) && focused !== monacoRoot ? focused : null)
        || monacoRoot.querySelector('textarea.inputarea, .native-edit-context, textarea') || target;
    }
    const hadFocus = active() === focusTarget;
    takeFocus(focusTarget);
    if (!inside(active())) return fail('not_actionable', 'Editor could not receive focus');
    if (monacoRoot && !hadFocus) {
      // Monaco syncs its textarea state on focus over the next frames; text
      // inserted before then is diffed against stale state and garbles.
      const started = Date.now();
      while (Date.now() - started < 300 && !(monacoRoot.classList && monacoRoot.classList.contains('focused'))) await pause(16);
      await pause(16);
      if (!inside(active())) return fail('not_actionable', 'Editor lost focus while settling');
    }
    const stop = stopped();
    if (stop) return stop;
    dispatched = true;
    if (action === 'fill') {
      document.execCommand('selectAll', false);
      if (!text) document.execCommand('delete', false);
    }
    const plain = !monacoRoot && isPlain(target);
    // Monaco re-syncs its textarea after each input event, so long text goes
    // in line-sized chunks with the time of a frame in between.
    const chunks = monacoRoot ? (text.match(/[^\n]{1,64}|\n/g) || []) : (plain ? text.split(/(\r\n?|\n)/) : [text]).filter(Boolean);
    const surface = active();
    const useEditContext = !!monacoRoot && !!editContextOf(surface);
    let sent = 0;
    for (const chunk of chunks) {
      if (sent && monacoRoot) {
        await pause(16);
        if (late()) return fail('execution_timeout', 'The time ran out after ' + sent + ' of ' + text.length + ' characters');
      }
      const done = plain && /^[\r\n]/.test(chunk) ? document.execCommand('insertLineBreak', false) : insertText(useEditContext ? surface : null, chunk);
      if (!done) return fail('not_actionable', 'The editor refused execCommand insertText; it needs a component adapter');
      sent += chunk.length;
    }
    await pause(0);
    const result = { action, [action === 'type' ? 'typed' : 'filled']: text, target: target.tagName.toLowerCase(), targetId: target.id || null, interactionMode, editor: monacoRoot ? 'monaco' : 'contenteditable', method: useEditContext ? 'editContext' : 'execCommand' };
    if (monacoRoot) {
      // When the page exposes the Monaco API, report what the model holds.
      const api = typeof window !== 'undefined' && window && window.monaco && window.monaco.editor;
      const editors = api && typeof api.getEditors === 'function' ? api.getEditors() : [];
      const owner = editors.find(e => { try { const node = e.getContainerDomNode(); return node === monacoRoot || (node.contains && node.contains(monacoRoot)) || (monacoRoot.contains && monacoRoot.contains(node)); } catch (_) { return false; } });
      if (owner) {
        const contains = String(owner.getValue()).includes(text);
        return { ...result, verified: contains, modelContainsText: contains, note: contains ? undefined : 'The Monaco model does not contain the typed text verbatim (auto-closing or formatting may change it); confirm with wait/expect' };
      }
      return { ...result, verified: false, note: 'Monaco moves input into its model asynchronously; confirm with wait/expect' };
    }
    if (!target.isConnected) return fail('target_changed', 'Editor was replaced during input');
    // Line breaks become elements and spaces may become NBSP.
    const solid = value => String(value).replace(/\s+/g, '');
    const kept = solid(target.textContent);
    if (!kept.includes(solid(text)) || (action === 'fill' && !solid(text) && kept)) return fail('postcondition_failed', 'Editor text does not contain the typed text after event processing');
    return result;
  }
  // Does what a browser does when Enter or Space reaches `node`, unless `seen`
  // tells that this has happened.
  function activate(node, key, seen) {
    const click = n => { if (!seen.clicks.has(n)) n.click(); };
    const clicked = 'button, summary, input:is([type="button"], [type="submit"], [type="reset"], [type="image"], [type="file"], [type="color"])';
    if (node.matches(clicked + (key === 'Enter' ? ', a[href], area[href]' : ', input:is([type="checkbox"], [type="radio"])'))) return click(node);
    // On Linux and Windows, Enter on a <select> opens its list and leaves the form
    // alone; on macOS it submits the form, as Enter in a text field does.
    const selects = node.matches('select') && /^Mac/.test(navigator.platform) ? ', select' : '';
    const form = key === 'Enter' && node.matches('input' + selects) && node.form;
    if (!form || seen.submit || seen.invalid) return;
    // The first submit button acts for the form, also from outside of it, and
    // a disabled one blocks it. A form without one submits by itself if it has
    // no second text field.
    const button = Array.from(form.getRootNode().querySelectorAll('button, input')).find(n => n.form === form && /^(submit|image)$/.test(n.type));
    const holdsText = n => n.matches('input') && TEXT_TYPES.includes(n.type);
    if (button) { if (!button.matches(':disabled')) click(button); }
    else if (holdsText(node) && Array.from(form.elements).filter(holdsText).length === 1) form.requestSubmit();
  }
  // Presses and releases one key the way a browser does. Synthetic key events
  // carry nothing out by themselves, so when no handler took the key this does:
  // editing commands, a line break, a click or a submit. The page gets to react
  // to each event, and the next one goes to what `at` returns then.
  async function stroke(parsed, at) {
    const { key, mods } = parsed;
    const mod = mods.metaKey || mods.ctrlKey;
    const lower = key.toLowerCase();
    const enter = key === 'Enter' && !mod && !mods.altKey;
    const space = key === ' ' && !mod && !mods.altKey;
    const node = at();
    const result = { defaultPrevented: false, defaultAction: null };
    const send = async (type, as, extra) => {
      const kept = at().dispatchEvent(keyEvent(type, as, extra));
      if (!kept) result.defaultPrevented = true;
      await null;
      return kept;
    };
    const down = await send('keydown', parsed);
    // WebKit submits and clicks on a synthetic keypress, and a handler may do
    // so too. Nothing may happen twice, so see what came of the events.
    const seen = { clicks: new Set() };
    const see = event => {
      if (event.type === 'click') seen.clicks.add(event.target);
      else seen[event.type] = seen[event.type] || event.target;
    };
    const root = enter || space ? node.getRootNode() : null;
    if (root) for (const type of ['click', 'submit', 'invalid']) root.addEventListener(type, see, true);
    let taken = !down;
    // A link acts on the keydown of Enter and gets no keypress.
    if (down && !mod && !mods.altKey && (enter || [...key].length === 1) && !(enter && node.matches('a[href], area[href]'))) {
      const charCode = enter ? 13 : key.codePointAt(0);
      taken = !await send('keypress', { ...parsed, keyCode: charCode }, { charCode });
    }
    if (!taken) {
      const target = at();
      const editable = target.isContentEditable || editContextOf(target) || ((target instanceof HTMLTextAreaElement || target instanceof HTMLInputElement) && !target.readOnly && !target.disabled);
      const command = key === 'Backspace' && !mod ? 'delete'
        : key === 'Delete' && !mod ? 'forwardDelete'
        : mod && lower === 'z' ? (mods.shiftKey ? 'redo' : 'undo')
        : mod && lower === 'y' && mods.ctrlKey ? 'redo'
        : mod && lower === 'a' ? 'selectAll'
        : enter && !(target instanceof HTMLInputElement) ? (target.isContentEditable && !mods.shiftKey && !isPlain(target) ? 'insertParagraph' : 'insertLineBreak')
        : null;
      if (command && editable && typeof document.execCommand === 'function') {
        const done = enter && editContextOf(target) ? insertText(target, '\n') : document.execCommand(command, false);
        if (done) result.defaultAction = command;
      } else if (enter) activate(target, key, seen);
      await null;
    }
    // Space clicks when it is released, whatever became of its keypress.
    // Chromium outside macOS opens a <select> list on Enter and keeps the keyup
    // until that list closes, so the page does not get the keyup now.
    const heldKeyup = enter && node.matches('select') && !/^Mac/.test(navigator.platform) && /Chrome\//.test(navigator.userAgent);
    const up = heldKeyup ? down : await send('keyup', parsed);
    if (up && space && down && at() === node) activate(node, key, seen);
    if (root) for (const type of ['click', 'submit', 'invalid']) root.removeEventListener(type, see, true);
    if (seen.submit || seen.clicks.size) result.defaultAction = seen.submit ? 'submit' : 'click';
    if (seen.invalid && !seen.submit) result.warning = 'The form was not submitted, because ' + nameOf(seen.invalid) + ' is invalid: ' + seen.invalid.validationMessage;
    return result;
  }
  const modifiers = options.modifiers || {};
  if (action === 'press') {
    const parsed = parseKey(options.key || 'Enter');
    if (!parsed) return fail('invalid_key', 'Unknown key ' + JSON.stringify(String(options.key)) + '; use a single character or a named key such as Enter, Tab, Escape, Backspace, Delete, ArrowDown, Home, F5, optionally with modifiers like Meta+z or Control+Shift+Z');
    parsed.mods = { ...modifiers, ...parsed.mods };
    if (!takeFocus(el)) return fail('not_actionable', 'Input target could not receive focus');
    const stop = stopped();
    if (stop) return stop;
    dispatched = true;
    const focused = () => active() || document.body || el;
    const receiver = focused();
    const sent = await stroke(parsed, focused);
    return { pressed: parsed.key, keyboardCode: parsed.code, modifiers: Object.keys(parsed.mods).filter(name => parsed.mods[name]), ...sent, target: receiver.tagName.toLowerCase(), targetId: receiver.id || null, interactionMode };
  }
  if (!['focus', 'fill', 'type', 'select'].includes(action)) return fail('unsupported_feature', 'Unsupported input action');
  // A Monaco editor is addressed through its own node, any node inside it
  // (its hidden textarea) or a container wrapping exactly one editor.
  let monaco = typeof el.closest === 'function' ? el.closest('.monaco-editor') : null;
  if (!monaco && typeof el.querySelectorAll === 'function') {
    const nested = el.querySelectorAll('.monaco-editor');
    if (nested.length === 1) monaco = nested[0];
  }
  // Fields a user sets with a picker, and the value they hold.
  const PICKERS = { date: 'YYYY-MM-DD', time: 'HH:MM', 'datetime-local': 'YYYY-MM-DDTHH:MM', month: 'YYYY-MM', week: 'YYYY-Www, such as 2026-W05', color: '#rrggbb', range: 'a number' };
  const isSelect = node => node.tagName === 'SELECT';
  const isField = node => isSelect(node) || node instanceof HTMLTextAreaElement || node instanceof HTMLInputElement;
  // Component libraries (AntD Input's affix wrapper, MUI TextField) put the
  // real field inside a wrapper; a wrapper with exactly one text field, or
  // else one picker or <select>, means it. A label means its control.
  let retargeted = null;
  let fields = [];
  if (!monaco && !el.isContentEditable && !isField(el) && el !== document.body && typeof el.querySelectorAll === 'function') {
    const scope = el.shadowRoot || el;
    const inner = el.control ? [el.control] : [...scope.querySelectorAll('input, textarea'), ...scope.querySelectorAll('select')];
    if (action !== 'select') fields = inner.filter(node => node instanceof HTMLTextAreaElement || (node instanceof HTMLInputElement && TEXT_TYPES.includes(node.type)));
    if (!fields.length) fields = inner.filter(node => isSelect(node) || (action !== 'select' && node.type in PICKERS));
    if (fields.length === 1 && !(action === 'focus' && takeFocus(el))) { retargeted = { from: el.tagName.toLowerCase(), to: fields[0].tagName.toLowerCase() }; el = fields[0]; }
  }
  // What was actually written, so a caller can tell a wrong element apart
  // from a field the framework did not observe.
  const describe = node => {
    const semantic = typeof window !== 'undefined' && window ? window.__CONNECTOR_SEMANTIC__ : null;
    let name = '', role = null;
    try { name = semantic ? semantic.getAccessibleName(node) : (node.getAttribute('aria-label') || node.getAttribute('placeholder') || ''); role = semantic ? semantic.getRole(node) : null; } catch (_) {}
    const visible = !!(node.getClientRects && node.getClientRects().length);
    return { tag: node.tagName.toLowerCase(), role, name: String(name).slice(0, 100), visible };
  };
  const resolved = result => {
    if (options.resolvedVia) result.resolvedVia = options.resolvedVia;
    if (retargeted) result.retargeted = retargeted;
    return result;
  };
  if (action === 'focus') {
    const surface = monaco ? monaco.querySelector('textarea.inputarea, .native-edit-context, textarea') || el : el;
    if (!takeFocus(surface)) return fail('not_actionable', 'Target cannot take focus; target the field, button or link itself');
    const focused = active();
    return resolved({ focused: true, target: focused.tagName.toLowerCase(), targetId: focused.id || null, interactionMode });
  }
  if (action !== 'select' && (monaco || el.isContentEditable)) return editorInput(el, monaco);
  if (retargeted && isDisabled(el)) return fail('not_actionable', 'Input target is disabled', { reason: 'disabled' });

  if (isSelect(el) && action !== 'type') {
    const wanted = String(options.text ?? '');
    const label = option => String(option.label).replace(/\s+/g, ' ').trim();
    const all = () => Array.from(el.options);
    const find = () => all().find(o => o.value === wanted) || all().find(o => label(o) === wanted.replace(/\s+/g, ' ').trim());
    let option = find();
    if (!option) {
      const listed = all().slice(0, 50).map(o => ({ value: o.value, label: label(o) }));
      const names = listed.map(o => JSON.stringify(o.value) + (o.label === o.value ? '' : ' (' + o.label + ')')).join(', ');
      return fail('invalid_arguments', 'No option has the value or label ' + JSON.stringify(wanted) + '; ' + (listed.length ? 'options: ' + names + (all().length > listed.length ? ', and ' + (all().length - listed.length) + ' more' : '') : 'the select has no options'), { options: listed });
    }
    if (option.matches(':disabled')) return fail('not_actionable', 'Option ' + JSON.stringify(option.value) + ' is disabled', { reason: 'disabled' });
    const selected = () => Array.from(el.options).filter(o => o.selected).map(o => o.value);
    const replace = action === 'fill' || !el.multiple;
    const changed = !option.selected || (replace && selected().length > 1);
    let note;
    if (changed) {
      const trail = connectorClick ? connectorClick(el, { follow: true }) : { find: () => null, sure: () => true };
      // A hidden native select behind a styled one cannot take focus.
      takeFocus(el);
      // For that the page may render the select or its options anew.
      await pause(0);
      el = trail.find() || el;
      option = find();
      if (!el.isConnected || !option) return fail('target_changed', 'The page replaced the select or its options when it took the focus, so nothing was chosen; try again');
      const stop = stopped();
      if (stop) return stop;
      dispatched = true;
      if (replace) el.selectedIndex = option.index; else option.selected = true;
      el.dispatchEvent(new Event('input', { bubbles: true, composed: true }));
      el.dispatchEvent(new Event('change', { bubbles: true }));
      // A controlled component may commit or take back the choice in a later
      // task, and the item may be shown by another element then.
      const { value } = option;
      const holds = () => selected().includes(value);
      const started = Date.now();
      do {
        await pause(20);
        if (!el.isConnected || !holds()) el = trail.find() || el;
      } while (!(el.isConnected && holds()) && (connectorClick || el.isConnected) && Date.now() - started < 1000);
      if (!holds()) {
        if (!el.isConnected) return fail('target_changed', 'The choice was sent, but the page replaced or removed the select; take a new snapshot to read it');
        const other = trail.sure() ? '' : '. It may stand for another item now: take a new snapshot before you try again';
        return fail('postcondition_failed', 'The app did not keep option ' + JSON.stringify(value) + ' selected' + other, { selected: selected() });
      }
      if (!el.isConnected) note = 'After the change the page replaced or removed the select; this is the option it had last';
    }
    const result = { action, value: option.value, label: label(option), selected: selected(), changed, note, target: 'select', targetId: el.id || null, interactionMode, element: describe(el) };
    if (action === 'fill') result.filled = wanted;
    return resolved(result);
  }
  if (action === 'select') {
    return fail('invalid_arguments', fields.length > 1 ? 'Target contains ' + fields.length + ' <select> elements; target one of them' : 'Target is not a <select>; click a custom list to open it, then click the option');
  }

  const isInput = el instanceof HTMLInputElement;
  const isTextarea = el instanceof HTMLTextAreaElement;
  const picker = isInput && el.type in PICKERS;
  const notEditable = message => fail('not_actionable', message, { reason: 'not_editable' });
  if (isInput && !picker && !TEXT_TYPES.includes(el.type)) {
    const instead = { checkbox: 'use check or uncheck', radio: 'use check', file: 'a script cannot choose files', hidden: 'users cannot change it' }[el.type] || 'use click';
    return notEditable('<input type="' + el.type + '"> takes no text; ' + instead);
  }
  if (!isInput && !isTextarea) {
    return notEditable(isSelect(el) ? 'type does not work on a <select>; use select or fill' : fields.length > 1 ? 'Target contains ' + fields.length + ' fields; target one of them' : 'Target is not a text field or editor; this component may need a click first');
  }
  if (el.readOnly || el.getAttribute('aria-readonly') === 'true') return notEditable('Input target is readonly');
  if (picker && action === 'type') return notEditable('type does not work on <input type="' + el.type + '">; use fill with ' + PICKERS[el.type]);
  let text = String(options.text ?? '');
  if (isTextarea || action === 'type') text = text.replace(/\r\n?/g, '\n');
  if (action === 'fill' && isInput && typeof el.cloneNode === 'function') {
    // Browsers silently drop or adjust a value the field cannot hold. A
    // detached copy shows that before the page sees any event.
    const probe = el.cloneNode(false);
    probe.value = text;
    const refused = el.type === 'color' ? probe.value.toLowerCase() !== text.toLowerCase()
      : el.type === 'range' ? !text.trim() || Number(probe.value) !== Number(text)
      : text !== '' && (probe.value === '' || (/[\r\n]/.test(text) && !/[\r\n]/.test(probe.value)));
    if (refused) {
      const takes = el.type === 'range' ? 'a number from ' + (el.min || 0) + ' to ' + (el.max || 100) + ' in steps of ' + (el.step || 1) : el.type === 'number' ? 'a number' : PICKERS[el.type] || 'one line of text';
      return fail('invalid_arguments', '<input type="' + el.type + '"> takes ' + takes + (el.type === 'password' ? '' : ', not ' + JSON.stringify(text.slice(0, 100))));
    }
    text = probe.value;
  }
  const proto = isInput ? HTMLInputElement.prototype : HTMLTextAreaElement.prototype;
  const setter = Object.getOwnPropertyDescriptor(proto, 'value')?.set;
  if (!setter) return fail('capability_unavailable', 'Native input setter is unavailable');
  if (!takeFocus(el) && !picker) return fail('not_actionable', 'Input target could not receive focus');
  const stop = stopped();
  if (stop) return stop;
  dispatched = true;
  let expected = String(el.value);
  // `maxlength` binds users, not scripts; what it leaves no room for is not
  // written, and the result says so.
  const limit = /^(text|search|url|tel|email|password|textarea)$/.test(el.type) && el.maxLength >= 0 ? el.maxLength : Infinity;
  const count = [...text].length;
  let left = 0;
  let moved = '';
  // What became of an Enter that ended the text of a one-line field.
  let entered = null;
  const write = (value, data, inputType, caret) => {
    // Browsers send plain events for fields without text editing.
    if (!picker && !el.dispatchEvent(new InputEvent('beforeinput', { data, inputType, bubbles: true, cancelable: true, composed: true }))) return false;
    setter.call(el, value);
    // Setting a value moves the caret to its end.
    if (caret !== undefined) el.setSelectionRange(caret, caret);
    el.dispatchEvent(picker ? new Event('input', { bubbles: true, composed: true }) : new InputEvent('input', { data, inputType, bubbles: true, composed: true }));
    return true;
  };
  if (action === 'fill') {
    if (text.length > limit) {
      // Half of a surrogate pair is no character.
      text = text.slice(0, limit).replace(/[\ud800-\udbff]$/, '');
      left = count - [...text].length;
    }
    expected = text;
    if (!write(expected, text, 'insertReplacementText')) return fail('not_actionable', 'Input was cancelled by beforeinput');
  } else {
    const hasCaret = typeof el.selectionStart === 'number';
    // Number and email fields expose no caret. Text goes to their end unless
    // all of it is selected, which only the selected text tells.
    let replace = !hasCaret && typeof getSelection === 'function' && String(getSelection()).length >= expected.length;
    let sent = 0;
    let changed = false;
    for (const ch of text) {
      if (sent && late()) return fail('execution_timeout', 'The time ran out after ' + sent + ' of ' + count + ' characters');
      const enter = ch === '\n';
      const parsed = enter ? parseKey('Enter') : typedKey(ch);
      parsed.mods = { ...modifiers, ...parsed.mods };
      const next = active();
      if (sent && !moved && next && next !== el && (isField(next) || next.isContentEditable)) {
        moved = 'the page moved the focus to ' + nameOf(next) + ' after ' + sent + ' of ' + count + ' characters, and the rest did not follow it; type into each field by itself';
      }
      sent++;
      entered = null;
      if (enter && isInput) {
        // A browser reports the changed value before Enter submits it.
        if (changed) el.dispatchEvent(new Event('change', { bubbles: true }));
        changed = false;
        entered = await stroke(parsed, () => el);
        // Enter may also have cleared the field.
        expected = String(el.value);
        continue;
      }
      const charCode = enter ? 13 : ch.codePointAt(0);
      const accepted = el.dispatchEvent(keyEvent('keydown', parsed)) && el.dispatchEvent(keyEvent('keypress', { ...parsed, keyCode: charCode }, { charCode }));
      let written = true;
      if (accepted) {
        // Read the caret and value back each time: an input mask may have
        // reformatted the field. A number field hides partial input like "1.".
        let start = expected.length, end = start;
        if (hasCaret) { expected = String(el.value); start = el.selectionStart; end = el.selectionEnd; }
        else if (replace) start = 0;
        replace = false;
        if (expected.length - (end - start) + ch.length > limit) left++;
        else {
          expected = expected.slice(0, start) + ch + expected.slice(end);
          changed = true;
          written = write(expected, enter ? null : ch, enter ? 'insertLineBreak' : 'insertText', hasCaret ? start + ch.length : undefined);
        }
      }
      el.dispatchEvent(keyEvent('keyup', parsed));
      if (!accepted && !enter) return fail('not_actionable', 'Typing was cancelled by a keyboard handler');
      if (!written) return fail('not_actionable', 'Input was cancelled by beforeinput');
      // Frameworks commit in a microtask.
      await null;
      if (enter) expected = String(el.value);
    }
  }
  if (!entered) el.dispatchEvent(new Event('change', { bubbles: true }));
  // Let framework event handlers and their pending render commit run. This
  // proves the retained DOM value; business persistence still needs an expect.
  await pause(0);
  // An Enter that ended the text may have closed the form or cleared the field.
  if (!entered && !el.isConnected) return fail('target_changed', 'Input target was replaced during input');
  if (!entered && String(el.value) !== expected) {
    const semantic = window.__CONNECTOR_SEMANTIC__;
    return fail('postcondition_failed', 'Input value did not persist after event processing' + (moved && '; ' + moved), semantic && !semantic.isSensitive(el) ? { value: String(el.value) } : undefined);
  }
  const room = left ? 'maxlength="' + limit + '" left no room for ' + left + ' of ' + count + ' characters' : '';
  const warning = [room, moved, entered && entered.warning].filter(Boolean).join('; ') || undefined;
  const defaultAction = (entered && entered.defaultAction) || undefined;
  return resolved({ action, [action === 'type' ? 'typed' : 'filled']: String(options.text ?? ''), value: expected, defaultAction, warning, target: el.tagName.toLowerCase(), targetId: el.id || null, interactionMode, element: describe(el) });
})
