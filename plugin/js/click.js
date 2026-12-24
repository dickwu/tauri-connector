// Moves a synthetic mouse to an element and clicks it the way a real cursor
// does: pointer and mouse events on the element actually hit there, then
// `click`. Frameworks that listen to pointerdown/mousedown (menus, custom
// selects, drag handles) ignore a bare `el.click()`.
// A target whose centre cannot be hit is scrolled into view first; one that
// still shows no reachable part is refused before anything is dispatched. When
// something else covers it the events go to the requested element anyway and
// the result reports `mismatch` with the element a real click would have hit.
// The page renders between the events, as it does for a real mouse, so this
// returns a promise once it has sent something.
//
// options:
//   count    0 only moves the pointer there (hover), 1 clicks (the default), 2
//            clicks twice and sends `dblclick`
//   at       {x, y} in the viewport to use instead of the element's centre
//   aim      true returns {x, y, node, hit, mismatch} and dispatches nothing
//   follow   true returns {find, sure}, with which to find the element again
//            after the page has rendered, and dispatches nothing
//   late     returns true once the caller has given up; then no press begins
(function connectorClick(el, options) {
  'use strict';
  const { count = 1, at = null, aim = false, follow = false, late = () => false } = options || {};
  const refuse = (reason, error) => ({ code: 'not_actionable', reason, error, dispatched: false });
  // A real mouse cannot press a control that is disabled, or anything inside it.
  const disabled = () => Boolean(el.disabled || (el.closest && el.closest('button:disabled,input:disabled,select:disabled,textarea:disabled')));
  const up = n => n.parentElement || (n.parentNode && n.parentNode.host) || null;
  // An element and everything around it, from the inside out.
  const outward = n => { const path = []; for (; n; n = up(n)) path.push(n); return path; };
  // A page may render a control anew, move its item to another list, or give
  // its row to the next item. So the element is known by how it read, together
  // with the item around it.
  function follower() {
    const words = n => n.textContent.trim();
    const read = n => [n.tagName, words(n), ...['type', 'name', 'value', 'role', 'title', 'aria-label', 'data-testid'].map(name => n.getAttribute(name))].join('\n');
    const path = outward(el);
    // The item ends where there is text besides that of the element.
    const end = path.findIndex(n => words(n) !== words(el));
    const before = path.slice(0, end < 0 ? path.length : end + 1).map(read);
    const alike = (n, depth) => before.slice(0, depth).every(text => { const same = !!n && read(n) === text; n = n && up(n); return same; });
    const root = el.getRootNode();
    const all = () => Array.from(root.querySelectorAll(CSS.escape(el.tagName)));
    const known = new Set(all());
    const twins = new Set(all().filter(n => n !== el && alike(n)));
    return {
      // The element if it still reads as it did, else the only other one that
      // does now and did not before, else null.
      find() {
        const kept = path.findIndex(n => n.isConnected);
        if (kept === 0 && alike(el)) return el;
        // A new element could also stand for a twin that is gone.
        const lost = [...twins].some(n => !n.isConnected);
        let found = lost ? [] : all().filter(n => !twins.has(n) && alike(n));
        // The text may tell the state as well. Then it is the new element in
        // the part of the item that is still there.
        if (found.length !== 1 && kept > 0 && kept < before.length) found = all().filter(n => !known.has(n) && path[kept].contains(n) && alike(n, kept));
        return found.length === 1 ? found[0] : null;
      },
      // Whether that element is the only one that reads so, and was before.
      sure: () => el.isConnected && !twins.size && all().filter(n => alike(n)).length === 1,
    };
  }
  // What the pointer hits of `owner` at a point.
  function point(owner, x, y) {
    // From inside an open shadow root the document only sees the root's host.
    const root = owner.getRootNode();
    const hit = (root.elementFromPoint ? root : document).elementFromPoint(x, y);
    const inside = !!hit && (hit === owner || owner.contains(hit));
    let node = inside ? hit : owner;
    // A web component listens on the elements in its shadow root.
    while (inside && node.shadowRoot) {
      const inner = node.shadowRoot.elementFromPoint(x, y);
      if (!node.shadowRoot.contains(inner)) break;
      node = inner;
    }
    return { x, y, hit, node, mismatch: !inside };
  }
  let scrolled = false;
  function find() {
    if (at) return point(el, at.x, at.y);
    // An element without a box of its own (`display: contents`, a collapsed
    // wrapper) is reached through its first descendant that has one.
    const hasBox = n => { const r = n.getBoundingClientRect(); return r.width > 0 && r.height > 0; };
    const box = hasBox(el) ? el : Array.from(el.querySelectorAll('*')).find(hasBox);
    if (!box || getComputedStyle(box).visibility !== 'visible') return refuse('not_visible', 'Target has no visible box');
    const before = box.getBoundingClientRect();
    const centre = point(el, before.x + before.width / 2, before.y + before.height / 2);
    if (!centre.mismatch) return centre;
    box.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' });
    const after = box.getBoundingClientRect();
    scrolled = scrolled || after.x !== before.x || after.y !== before.y;
    // What the viewport and the clipping containers leave visible of the box.
    // A positioned box is clipped only from its containing block up.
    let left = 0, top = 0, right = innerWidth, bottom = innerHeight;
    let position = getComputedStyle(box).position;
    for (let n = up(box); n && n !== document.body && position !== 'fixed'; n = up(n)) {
      const style = getComputedStyle(n);
      if (position === 'absolute' && style.position === 'static') continue;
      position = style.position;
      if (style.overflowX === 'visible' && style.overflowY === 'visible') continue;
      const r = n.getBoundingClientRect();
      left = Math.max(left, r.left); top = Math.max(top, r.top);
      right = Math.min(right, r.right); bottom = Math.min(bottom, r.bottom);
    }
    // The fragments of wrapped inline text come after the box around them.
    let covered = null;
    for (const r of [after, ...box.getClientRects()]) {
      const x = Math.max(left, r.left), y = Math.max(top, r.top);
      const width = Math.min(right, r.right) - x, height = Math.min(bottom, r.bottom) - y;
      if (width <= 0 || height <= 0) continue;
      const found = point(el, x + width / 2, y + height / 2);
      if (!found.mismatch) return found;
      covered = covered || found;
    }
    return covered || refuse('outside_viewport', 'Target is outside the viewport and scrolling did not bring it into view');
  }

  if (follow) return follower();
  if (count && !aim && disabled()) return refuse('disabled', 'Click target is disabled');
  let target = find();
  if (aim || target.code) return target;

  const fx = window.__CONNECTOR_EFFECTS__;
  const mark = fx ? fx.mark() : 0;
  const fail = (code, error) => ({ code, error, dispatched: true, effect: fx && fx.unchangedSince(mark) ? 'none' : 'possible' });
  const ptr = { pointerId: 1, pointerType: 'mouse', isPrimary: true };
  const Pointer = typeof PointerEvent === 'function' ? PointerEvent : MouseEvent;
  const init = extra => ({ bubbles: true, cancelable: true, composed: true, view: window, clientX: target.x, clientY: target.y, screenX: target.x, screenY: target.y, button: 0, ...extra });
  const fire = (Type, type, extra) => target.node.dispatchEvent(new Type(type, init(extra)));
  // Enter events do not bubble: each ancestor gets its own, outermost first.
  const enter = (Type, type, extra) => {
    for (const n of outward(target.node).reverse()) n.dispatchEvent(new Type(type, init({ ...extra, bubbles: false, cancelable: false, composed: false })));
  };
  // Lets the page run what it has queued, such as a render. A hidden window
  // holds timers and frames back, but not messages. React sends itself one in a
  // microtask, and this one has to arrive after it.
  const turn = async () => {
    await null;
    await new Promise(resolve => {
      const { port1, port2 } = new MessageChannel();
      port1.onmessage = () => { port1.close(); resolve(); };
      port2.postMessage(null);
    });
  };
  const move = () => {
    fire(Pointer, 'pointerover', { ...ptr, buttons: 0 });
    enter(Pointer, 'pointerenter', { ...ptr, buttons: 0 });
    fire(MouseEvent, 'mouseover', { buttons: 0 });
    enter(MouseEvent, 'mouseenter', { buttons: 0 });
    fire(Pointer, 'pointermove', { ...ptr, buttons: 0 });
    fire(MouseEvent, 'mousemove', { buttons: 0 });
    return turn();
  };
  const focusNearest = () => {
    const field = target.node.closest && target.node.closest('button,a[href],input,select,textarea,summary,[tabindex],[contenteditable]:not([contenteditable="false"])');
    if (!field || typeof field.focus !== 'function' || document.activeElement === field) return;
    // Focused by script, WebKit selects a whole field and Chromium puts the
    // caret first. A click leaves a caret, so text typed next goes to the end.
    const selection = getSelection();
    const placed = field.isContentEditable && field.contains(selection.anchorNode);
    if (field.value && field.selectionStart === 0 && field.selectionEnd === 0) field.setSelectionRange(field.value.length, field.value.length);
    field.focus({ preventScroll: true });
    if (field.isContentEditable && !placed && selection.isCollapsed) { selection.selectAllChildren(field); selection.collapseToEnd(); }
    if (/^(number|email)$/.test(field.type)) selection.modify('move', 'forward', 'documentboundary');
  };
  const lost = () => !el.isConnected || disabled();
  // Goes on with the element that the page rendered in place of the target, as
  // a real pointer does. It must be at the same point and in the same place.
  // Without an id that says it is the same, it must also read like the target,
  // and so must what was replaced around it: another row's button would be a
  // wrong click.
  let path = outward(el);
  // React makes up ids like these anew for each element.
  const lasting = text => text.replace(/(^|\W)(?::[rR]\w+:|«[rR]\w+»|_[rR]_\w+?_)/g, '$1');
  const look = n => lasting(n.innerHTML + Array.from(n.attributes, a => /^(class|style)$/.test(a.name) ? '' : a.name + '=' + a.value).join());
  const renew = () => {
    const kept = path.findIndex(n => n.isConnected);
    if (kept < 1) return false;
    const inner = outward(point(path[kept], target.x, target.y).node);
    const fresh = inner.slice(0, inner.indexOf(path[kept])).slice(-kept);
    const same = (n, i) => n.tagName === path[i].tagName && lasting(n.id) === lasting(path[i].id) && n.textContent === path[i].textContent;
    if (fresh.length < kept) return false;
    if (!(el.id && fresh[0].id === el.id) && !(fresh.every(same) && look(fresh[0]) === look(el))) return false;
    el = fresh[0];
    path = outward(el);
    target = point(el, target.x, target.y);
    return !disabled();
  };
  let receiver = target.node;
  // Presses and releases the button. False when the page took the target away
  // meanwhile: the release goes to what is there then, and no click follows.
  // Each `await` lets the microtasks of a handler run before the next event.
  const press = async detail => {
    receiver = target.node;
    const send = (Type, type, extra) => {
      if (!target.node.isConnected) {
        target = el.isConnected ? point(el, target.x, target.y) : { ...target, node: document.elementFromPoint(target.x, target.y) || document.body };
      }
      return fire(Type, type, extra);
    };
    // A cancelled pointerdown suppresses the compatibility mouse events, as in browsers.
    const mouse = await send(Pointer, 'pointerdown', { ...ptr, buttons: 1 });
    if (mouse && await send(MouseEvent, 'mousedown', { buttons: 1, detail }) && !lost()) focusNearest();
    await turn();
    await send(Pointer, 'pointerup', { ...ptr, buttons: 0 });
    if (mouse) await send(MouseEvent, 'mouseup', { buttons: 0, detail });
    if (lost()) return false;
    await send(MouseEvent, 'click', { buttons: 0, detail });
    return true;
  };
  const describe = n => n ? { tag: n.tagName.toLowerCase(), id: n.id || null, className: typeof n.className === 'string' ? n.className || null : null } : null;
  const report = note => {
    const result = { dispatched: true, x: target.x, y: target.y, receiver: describe(receiver), mismatch: target.mismatch, note };
    if (scrolled) result.scrolled = true;
    if (target.mismatch) {
      result.hit = describe(target.hit);
      result.warning = 'Another element covers the centre of the target; events went to the target directly, but a real pointer would hit the reported element';
    }
    return result;
  };

  return (async () => {
    await move();
    if (!el.isConnected && renew()) {
      await move();
      // Some pages render at every move. The next events need no other one.
      if (!el.isConnected) renew();
    }
    if (!count) return report('Synthetic events run JavaScript hover handlers; they do not apply CSS :hover styles');
    if (lost()) return fail('target_changed', 'The page replaced, removed or disabled the target when the pointer reached it, so it was not clicked; try again');
    if (late()) return fail('execution_timeout', 'The time ran out before the click was sent');
    const clicked = await press(1);
    if (count > 1) {
      // Let the page react to the first click, as it does between real ones.
      await new Promise(resolve => setTimeout(resolve, 30));
      const again = lost() && !renew() ? { code: 'gone' } : find();
      if (again.code) return fail('target_changed', 'The first click removed, hid or disabled the target, so the second one was not sent');
      if (late()) return fail('execution_timeout', 'The time ran out before the second click was sent');
      target = again;
      if (await press(2)) fire(MouseEvent, 'dblclick', { buttons: 0, detail: 2 });
      return report();
    }
    if (clicked) return report();
    // Some menus act on the press itself and close. A target that was only
    // rendered anew has lost its click, for a real mouse as well.
    if (renew()) return fail('target_changed', 'The page replaced the target during the press, so the click was lost, as it would be with a real mouse; try again');
    return report('The page removed or disabled the target during the press, so no click event followed, as with a real mouse');
  })();
})
