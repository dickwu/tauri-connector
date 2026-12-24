// Checked state, scrolling into view and leaving an element.
//
// options.action:
//   check, uncheck    reads the real state, clicks only when it differs, and
//                     fails unless the wanted state was reached
//   scroll-into-view  scrolls at once and fails if the element stays hidden
//   hover-off         sends the events of a pointer that leaves
// `late` returns true once the caller has given up; then nothing more is sent.
// `connectorClick` is the helper in click.js.
(async function connectorAction(el, options, connectorClick) {
  'use strict';
  const { action, late = () => false } = options;
  const refuse = (code, error, details) => ({ code, error, ...details, dispatched: false });

  if (action === 'scroll-into-view') {
    el.scrollIntoView({ block: 'center', inline: 'nearest', behavior: 'instant' });
    const seen = connectorClick(el, { aim: true });
    if (seen.code) return seen;
    return seen.mismatch ? { inViewport: true, warning: 'The element is in the viewport, but another element covers it' } : { inViewport: true };
  }

  if (action === 'hover-off') {
    const r = el.getBoundingClientRect();
    const hit = document.elementFromPoint(r.x + r.width / 2, r.y + r.height / 2);
    const from = hit && el.contains(hit) ? hit : el;
    const init = { bubbles: true, cancelable: true, composed: true, view: window, clientX: 0, clientY: 0 };
    const mouse = { pointerId: 1, pointerType: 'mouse', isPrimary: true };
    // Leave events do not bubble: each ancestor gets its own, innermost first.
    const leave = (Type, type, extra) => {
      for (let n = from; n; n = n.parentElement || (n.parentNode && n.parentNode.host)) n.dispatchEvent(new Type(type, { ...init, ...extra, bubbles: false, cancelable: false, composed: false }));
    };
    from.dispatchEvent(new PointerEvent('pointerout', { ...init, ...mouse }));
    leave(PointerEvent, 'pointerleave', mouse);
    from.dispatchEvent(new MouseEvent('mouseout', init));
    leave(MouseEvent, 'mouseleave');
    return { dispatched: true };
  }

  if (action !== 'check' && action !== 'uncheck') return refuse('unsupported_feature', 'Unsupported action: ' + action);
  const want = action === 'check';
  const isNative = n => n instanceof HTMLInputElement && (n.type === 'checkbox' || n.type === 'radio');
  const TOGGLES = 'input[type="checkbox"],input[type="radio"],[role="checkbox"],[role="switch"],[role="radio"],[role="menuitemcheckbox"],[role="menuitemradio"],[aria-checked]';
  // true, false or "mixed"; null for an element without a checked state.
  const read = n => {
    // Custom elements such as <sl-switch> also expose `checked`.
    if (isNative(n) || (!(n instanceof HTMLInputElement) && typeof n.checked === 'boolean')) return n.indeterminate ? 'mixed' : n.checked;
    const aria = n.getAttribute('aria-checked');
    if (aria === 'mixed') return 'mixed';
    return aria === 'true' ? true : n.matches(TOGGLES) ? false : null;
  };
  // The element itself, the control its label or surrounding toggle stands
  // for, or the only toggle inside a wrapper.
  const label = el.closest('label');
  const inner = Array.from(el.querySelectorAll(TOGGLES)).filter(n => n.getAttribute('aria-hidden') !== 'true');
  let control = [el, label && label.control, el.closest(TOGGLES), inner.length === 1 && inner[0]].find(n => n && read(n) !== null);
  if (!control) {
    return refuse('invalid_arguments', inner.length ? 'Target contains ' + inner.length + ' checkboxes or switches; target one of them' : 'Target is not a checkbox, radio button or switch');
  }
  if (control.disabled || control.matches(':disabled') || control.closest('[aria-disabled="true"],[inert]')) {
    return refuse('not_actionable', 'Target is disabled', { reason: 'disabled' });
  }
  const before = read(control);
  if (before === want) return { checked: before, changed: false };
  if (!want && (control.type === 'radio' || /^(radio|menuitemradio)$/.test(control.getAttribute('role') || ''))) {
    return refuse('invalid_arguments', 'A radio button cannot be unchecked; check another one of its group');
  }

  const fx = window.__CONNECTOR_EFFECTS__;
  const mark = fx ? fx.mark() : 0;
  const fail = (code, error, details) => ({ code, error, ...details, dispatched: true, effect: fx && fx.unchangedSince(mark) ? 'none' : 'possible' });
  let state = before;
  let sent = null;
  let trail;
  // From "mixed" the first click may lead to the state that is not wanted.
  for (let clicks = before === 'mixed' ? 2 : 1; clicks && state !== want; clicks--) {
    // A control that took its place could belong to the next item.
    if (sent && !trail.sure()) break;
    if (sent && late()) return fail('execution_timeout', 'The time ran out before the second click was sent', { checked: state });
    trail = connectorClick(control, { follow: true });
    // Styled checkboxes hide the native input behind their label. Clicking
    // the input directly is what the label does, whatever the label contains.
    const at = isNative(control) ? connectorClick(control, { aim: true }) : null;
    if (at && (at.code || (at.mismatch && Array.from(control.labels).some(face => face.contains(at.hit))))) {
      const shown = !at.code || [el, ...control.labels].some(face => !connectorClick(face, { aim: true }).code);
      control.click();
      sent = { dispatched: true };
      if (!shown) sent.warning = 'Neither the control nor a label of it is visible, so a user could not have changed it';
    } else {
      // Asked right before the press. By then the page may have rendered the
      // control anew, because the pointer has arrived.
      const lateNow = () => { control = trail.find() || control; return late(); };
      sent = await connectorClick(control, { late: lateNow });
      if (sent.code) return sent;
    }
    // Components may commit the state, or take it back, in a later task, and
    // the item may be shown by another element then.
    const from = state;
    const started = Date.now();
    do {
      await new Promise(resolve => setTimeout(resolve, 20));
      if (!control.isConnected || read(control) !== want) control = trail.find() || control;
      if (control.isConnected) state = read(control);
    } while (state === from && Date.now() - started < 1000);
    if (!control.isConnected) {
      if (read(control) !== want) return fail('target_changed', (sent.note || 'The click was sent, but the page replaced or removed the target') + '; take a new snapshot to read its state');
      return { ...sent, checked: want, changed: true, note: 'After the click the page replaced or removed the target; this is the state it had last' };
    }
  }
  if (state !== want) {
    const other = trail.sure() ? '' : '. It may stand for another item now: take a new snapshot before you try again';
    return fail('postcondition_failed', 'The click was sent but the target is still ' + (state === 'mixed' ? 'mixed' : state ? 'checked' : 'unchecked') + other, { checked: state });
  }
  return { ...sent, checked: state, changed: true };
})
