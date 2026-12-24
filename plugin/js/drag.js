// Drags an element to another one or to a point in the viewport, as pointer and
// mouse events or, for a draggable source, as HTML5 drag events.
//
// options:
//   steps, durationMs  moves on the way and the time they take together
//   dragStrategy       pointer, html5dnd, or auto: html5dnd for a draggable source
//   from               {x, y} in the viewport to grab the element at instead of
//                      its centre
//   target             element to drop on instead of (endX, endY)
//   late               returns true once the caller has given up; then the drag
//                      ends without a drop
// `connectorClick` is the helper in click.js: it scrolls an element into view
// and finds a point of it that a pointer can hit.
(async function connectorDrag(el, endX, endY, options, connectorClick) {
  'use strict';
  const { from = null, target = null, dragStrategy, late = () => false } = options;
  const steps = Math.max(1, options.steps | 0);
  const refuse = (what, { error, ...rest }) => ({ ...rest, error: error.replace('Target', what), dispatched: false });
  const outside = { code: 'not_actionable', reason: 'outside_viewport', error: 'Target is outside the viewport' };
  const onScreen = p => p.x >= 0 && p.y >= 0 && p.x < innerWidth && p.y < innerHeight;
  const aim = (node, at) => connectorClick(node, { aim: true, at });
  const first = el.getBoundingClientRect();
  // The grabbed point moves with the element when the page scrolls.
  const grabbed = () => {
    const r = el.getBoundingClientRect();
    return { x: from.x + r.x - first.x, y: from.y + r.y - first.y };
  };
  const grab = () => {
    if (!from) return aim(el);
    if (!onScreen(grabbed())) aim(el);
    return aim(el, grabbed());
  };

  let end = { x: endX, y: endY };
  if (target) end = aim(target);
  else if (!onScreen(end)) return refuse('Drop point', outside);
  if (end.code) return refuse('Drop target', end);
  const start = grab();
  if (start.code) return refuse('Drag source', start);
  if (!onScreen(start)) return refuse('Drag source', outside);

  const fx = window.__CONNECTOR_EFFECTS__;
  const mark = fx ? fx.mark() : 0;
  const Pointer = typeof PointerEvent === 'function' ? PointerEvent : MouseEvent;
  const ptr = { pointerId: 1, pointerType: 'mouse', isPrimary: true };
  const init = (p, extra) => ({ bubbles: true, cancelable: true, composed: true, view: window, clientX: p.x, clientY: p.y, screenX: p.x, screenY: p.y, button: 0, ...extra });
  const under = p => document.elementFromPoint(p.x, p.y) || document.body;
  const tag = n => n.tagName.toLowerCase();
  // Timers of a window in the background fire once a second at most. Moves
  // that are late only yield to the page, which a message does without delay.
  // React sends itself one in a microtask to render. This one has to follow it,
  // also after a timer, which can come before it on a busy machine.
  const pause = async ms => {
    await null;
    if (ms > 0) await new Promise(resolve => setTimeout(resolve, ms));
    await new Promise(resolve => {
      const { port1, port2 } = new MessageChannel();
      port1.onmessage = () => { port1.close(); resolve(); };
      port2.postMessage(null);
    });
  };

  // The primary button is held from down to up: buttons=1 on down and move, 0
  // after release, as a real mouse reports it.
  const down = start.node;
  const pressed = down.dispatchEvent(new Pointer('pointerdown', init(start, { ...ptr, buttons: 1 })));
  const mouse = pressed && down.dispatchEvent(new MouseEvent('mousedown', init(start, { buttons: 1, detail: 1 })));
  // Source and target may not fit into the viewport together. Then the page
  // scrolls while the button is held, as at the edge of a scrolling list.
  if (target) {
    const seen = aim(target);
    if (!seen.code) end = seen;
  }
  const report = { action: 'drag', strategy: 'pointer', from: { x: start.x, y: start.y }, to: { x: end.x, y: end.y }, steps, sourceTag: tag(el) };
  if (start.mismatch) report.warning = 'Another element covers the drag source; events went to the source directly';
  else if (end.mismatch) report.warning = 'Another element covers the drop target and got the events';
  const began = Date.now();
  // Calls `visit` for each point on the way to the end and rests there, as a
  // user does before letting go. False when the caller gave up meanwhile.
  const travel = async visit => {
    for (let step = 1; step <= steps; step++) {
      await pause(began + options.durationMs * step / steps - Date.now());
      if (late()) return false;
      const t = step / steps;
      visit({ x: start.x + (end.x - start.x) * t, y: start.y + (end.y - start.y) * t });
    }
    await pause(16);
    return !late();
  };
  const release = p => {
    const node = under(p);
    node.dispatchEvent(new Pointer('pointerup', init(p, { ...ptr, buttons: 0 })));
    if (pressed) node.dispatchEvent(new MouseEvent('mouseup', init(p, { buttons: 0, detail: 1 })));
    return node;
  };
  const fail = (error, details) => ({ ...report, code: 'postcondition_failed', error, ...details, dispatched: true, effect: fx && fx.unchangedSince(mark) ? 'none' : 'possible' });
  const TOO_LATE = { code: 'execution_timeout', dropped: false };

  // A mouse drags the nearest draggable element around the one it grabbed.
  let source = el;
  while (source && !source.draggable) source = source.parentElement;
  const native = dragStrategy === 'html5dnd' || (dragStrategy === 'auto' && source && mouse);
  if (native) {
    source = source || el;
    report.strategy = 'html5dnd';
    const dataTransfer = new DataTransfer();
    // Browsers ignore the effects that a page sets on a DataTransfer made by a
    // script. Here they follow the rules of a real drag: the source allows some
    // in `dragstart`, and each `dragover` chooses among them.
    let allowed = 'uninitialized';
    let effect = 'none';
    let started = false;
    Object.defineProperties(dataTransfer, {
      effectAllowed: { get: () => allowed, set: value => { if (!started && /^(none|copy|copyLink|copyMove|link|linkMove|move|all|uninitialized)$/.test(value)) allowed = value; } },
      dropEffect: { get: () => effect, set: value => { if (/^(none|copy|link|move)$/.test(value)) effect = value; } },
    });
    // What the last `dragover` came to; `drop` and `dragend` are told.
    let operation = 'none';
    const drag = (node, type, p, extra) => {
      effect = type === 'drop' || type === 'dragend' ? operation
        : type !== 'dragenter' && type !== 'dragover' ? 'none'
        : /^(none|link)$/.test(allowed) ? allowed : /move$/i.test(allowed) ? 'move' : 'copy';
      return node.dispatchEvent(new DragEvent(type, init(p, { dataTransfer, buttons: 1, ...extra })));
    };
    if (drag(source, 'dragstart', start)) {
      started = true;
      if (allowed === 'uninitialized') allowed = 'all';
      // From here on the browser owns the pointer.
      source.dispatchEvent(new Pointer('pointercancel', init(start, { ...ptr, cancelable: false, buttons: 0 })));
      let over = null;
      let refusal = '';
      let changed = '';
      const hover = p => {
        drag(source, 'drag', p);
        const node = under(p);
        if (node !== over) {
          drag(node, 'dragenter', p, { relatedTarget: over });
          if (over) drag(over, 'dragleave', p, { relatedTarget: node, cancelable: false });
          over = node;
        }
        const taken = !drag(node, 'dragover', p);
        operation = taken && (allowed === 'all' || allowed.toLowerCase().includes(effect)) ? effect : 'none';
        refusal = taken ? 'dropEffect is "' + effect + '" and effectAllowed "' + allowed + '"' : 'no dragover handler called preventDefault';
        if (operation !== 'none') changed = '. The page accepted the drag on the way there, and a list that sorts during the drag may have changed; take a new snapshot before you try again';
      };
      const arrived = await travel(hover);
      // Browsers repeat the events while the pointer rests, so a page that
      // shows its drop area only now is reached too.
      if (arrived) hover(end);
      else operation = 'none';
      const dropped = operation !== 'none';
      if (dropped) drag(over, 'drop', end, { buttons: 0 });
      else if (over) drag(over, 'dragleave', end, { buttons: 0, cancelable: false });
      drag(source, 'dragend', end, { buttons: 0, cancelable: false });
      await pause(0);
      if (!arrived) return fail('The time ran out before the drop, so the drag was cancelled' + changed, TOO_LATE);
      report.targetTag = tag(over);
      if (dropped) return { ...report, dropped: true };
      return fail('Nothing was dropped: the element at the end point did not accept the drag (' + refusal + ')' + changed, { dropped: false });
    }
    if (dragStrategy === 'html5dnd') {
      release(start);
      return fail('The page cancelled dragstart, so no HTML5 drag began; try the pointer strategy', { dropped: false });
    }
    report.strategy = 'pointer';
  }

  const move = p => {
    const node = under(p);
    node.dispatchEvent(new Pointer('pointermove', init(p, { ...ptr, button: -1, buttons: 1 })));
    if (pressed) node.dispatchEvent(new MouseEvent('mousemove', init(p, { buttons: 1 })));
  };
  if (await travel(move)) return { ...report, targetTag: tag(release(end)) };
  // Released where it began, most things stay where they were.
  move(start);
  await pause(0);
  release(start);
  return fail('The time ran out before the drop, so the drag went back to its start', TOO_LATE);
})
