// Text matching shared by the `text` locator strategy and `wait --text`, and
// the choice among the elements that a selector matches.
// Normalises NBSP and other Unicode spaces so rendered text matches what a
// user typed, and resolves a text locator to the deepest matching element
// rather than the first ancestor (`<html>`) whose textContent contains it.
(function connectorText() {
  'use strict';
  const SKIP = /^(SCRIPT|STYLE|NOSCRIPT|TEMPLATE)$/;
  const norm = value => String(value == null ? '' : value)
    .replace(/[\s\u00a0\u1680\u2000-\u200b\u2028\u2029\u202f\u205f\u3000\ufeff]+/g, ' ')
    .trim();
  const ownText = el => {
    let out = '';
    const walk = node => {
      for (let child = node.firstChild; child; child = child.nextSibling) {
        if (child.nodeType === 3) out += child.nodeValue;
        else if (child.nodeType === 1 && !SKIP.test(child.tagName)) walk(child);
      }
    };
    walk(el);
    return out;
  };
  const documents = doc => {
    const out = [doc];
    let frames = [];
    try { frames = Array.from(doc.querySelectorAll('iframe,frame')); } catch (_) {}
    for (const frame of frames) {
      try {
        const inner = frame.contentDocument;
        if (inner && inner !== doc) out.push(...documents(inner));
      } catch (_) { /* cross-origin frame */ }
    }
    return out;
  };
  const fieldValues = doc => {
    const values = [];
    try {
      for (const field of doc.querySelectorAll('input,textarea,select')) {
        const type = String(field.type || '').toLowerCase();
        if (type === 'password' || type === 'hidden') continue;
        if (field.value) values.push(field.value);
      }
    } catch (_) {}
    return values;
  };
  const visible = el => {
    try { return el.getClientRects().length > 0; } catch (_) { return true; }
  };
  function has(needle, doc) {
    const want = norm(needle);
    if (!want) return true;
    for (const d of documents(doc || document)) {
      const root = d.body || d.documentElement;
      if (!root) continue;
      if (norm(root.innerText).includes(want)) return true;
      if (norm(ownText(root)).includes(want)) return true;
      if (fieldValues(d).some(value => norm(value).includes(want))) return true;
    }
    return false;
  }
  // The deepest elements containing the text, in document order.
  function findAll(needle, doc) {
    const want = norm(needle);
    const d = doc || document;
    const root = d.body || d.documentElement;
    if (!want || !root) return [];
    const matches = new Set();
    for (const el of [root, ...root.querySelectorAll('*')]) {
      if (!SKIP.test(el.tagName) && norm(ownText(el)).includes(want)) matches.add(el);
    }
    return Array.from(matches).filter(el => !Array.from(el.children).some(child => matches.has(child)));
  }
  // The element a css, xpath or text selector means: the first visible match,
  // or else the first one, or null. `only` says that no other match is
  // visible. An invalid selector is an `error` of the caller.
  function pick(selector, strategy) {
    const semantic = window.__CONNECTOR_SEMANTIC__;
    let found;
    try {
      if (strategy === 'text') found = findAll(selector);
      else if (strategy === 'xpath') {
        const nodes = document.evaluate(selector, document, null, XPathResult.ORDERED_NODE_SNAPSHOT_TYPE, null);
        found = Array.from({ length: nodes.snapshotLength }, (_, i) => nodes.snapshotItem(i));
        found = Array.from(new Set(found.map(node => node.nodeType === 1 ? node : node.ownerElement || node.parentElement))).filter(Boolean);
      } else found = Array.from(document.querySelectorAll(selector));
    } catch (error) {
      return { code: 'invalid_arguments', error: 'Invalid ' + strategy + ' selector ' + JSON.stringify(selector) + ': ' + (error && error.message || error), dispatched: false };
    }
    if (semantic) found = found.filter(el => !semantic.isConnectorOwned(el));
    const shown = semantic ? semantic.isVisible : visible;
    const first = found.findIndex(el => shown(el));
    return {
      el: found[Math.max(first, 0)] || null,
      count: found.length,
      only: first >= 0 && !found.slice(first + 1).some(el => shown(el)),
      warning: found.length < 2 ? undefined : found.length + ' elements match; used the first ' + (first < 0 ? 'one, as none is visible' : 'visible one'),
    };
  }
  return { norm, has, findAll, pick };
})()
