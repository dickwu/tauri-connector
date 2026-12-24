// Element lookup for `find_element`. Returns the matches in document order,
// each with its `ref` and the `entry` that the host caches for it.
(function connectorFind(query, connectorText) {
  'use strict';
  const semantic = window.__CONNECTOR_SEMANTIC__;
  if (!semantic) return { code: 'runtime_missing', error: 'Trusted semantic runtime is missing', dispatched: false };
  const invalid = message => ({ code: 'invalid_arguments', error: message, dispatched: false });
  const SKIP = /^(script|style|noscript|template)$/i;
  const rawText = el => {
    let text = '';
    for (let child = el.firstChild; child; child = child.nextSibling) {
      if (child.nodeType === 3) text += child.nodeValue;
      else if (child.nodeType === 1 && !SKIP.test(child.tagName)) text += rawText(child);
    }
    return text;
  };
  const textOf = el => connectorText.norm(rawText(el));

  // Every ancestor contains its descendants' text, so an element counts only
  // when nothing inside it matched.
  const innermost = matches => {
    const found = [];
    const visit = el => {
      if (SKIP.test(el.tagName) || semantic.isConnectorOwned(el)) return false;
      let hit = false;
      for (const child of el.children) if (visit(child)) hit = true;
      if (!hit && matches(el)) { found.push(el); hit = true; }
      return hit;
    };
    if (document.body) visit(document.body);
    return found;
  };

  const strategies = {
    css: () => Array.from(document.querySelectorAll(query.selector)),
    xpath: () => {
      const nodes = document.evaluate(query.selector, document, null, XPathResult.ORDERED_NODE_SNAPSHOT_TYPE, null);
      const found = new Set();
      for (let i = 0; i < nodes.snapshotLength; i++) {
        const node = nodes.snapshotItem(i);
        const el = node.nodeType === 1 ? node : node.ownerElement || node.parentElement;
        if (el) found.add(el);
      }
      return Array.from(found);
    },
    text: () => {
      const wanted = connectorText.norm(query.selector);
      return innermost(el => textOf(el).includes(wanted));
    },
    regex: () => {
      // Callers bring the pattern of a snapshot search, which needs `(?i)` to
      // ignore case. JavaScript refuses that.
      const pattern = new RegExp(query.selector.replace(/^\(\?i\)/, ''), 'i');
      if (query.target === 'text') return innermost(el => pattern.test(textOf(el)));
      if (query.target === 'all') return innermost(el => pattern.test(el.outerHTML));
      const value = query.target === 'attr'
        ? el => Array.from(el.attributes).map(a => a.name + '=' + a.value).join(' ')
        : el => el.getAttribute(query.target) || '';
      return document.body ? [document.body, ...document.body.querySelectorAll('*')].filter(el => pattern.test(value(el))) : [];
    }
  };
  let found;
  try {
    found = strategies[query.strategy]().filter(el => !semantic.isConnectorOwned(el));
  } catch (error) {
    return invalid('Invalid ' + query.strategy + ' ' + JSON.stringify(query.selector) + ': ' + (error && error.message || error));
  }

  // getAttribute, not el.id: a field named "id" shadows the property of its form.
  const cssPath = el => {
    const parts = [];
    for (let at = el; at; at = at.parentElement) {
      const id = at.getAttribute('id'), byId = '#' + CSS.escape(id || '');
      if (id && document.querySelectorAll(byId).length === 1) { parts.unshift(byId); break; }
      const same = at.parentElement ? Array.from(at.parentElement.children).filter(sibling => sibling.localName === at.localName) : [];
      parts.unshift(CSS.escape(at.localName) + (same.length > 1 ? ':nth-of-type(' + (same.indexOf(at) + 1) + ')' : ''));
    }
    return parts.join(' > ');
  };
  // The ref a snapshot gives the element, and the entry it makes for it.
  const scan = semantic.openScan({ until: Infinity, refStart: query.refStart });
  const refOf = el => {
    const { ref, identity } = semantic.rememberRef(el), role = semantic.getRole(el);
    const entry = { tag: el.tagName.toLowerCase(), name: scan.read(el).name.substring(0, 100), selector: cssPath(el), identity };
    if (role) entry.role = role;
    return { ref, entry };
  };
  const describe = el => {
    const { x, y, width, height } = el.getBoundingClientRect();
    return {
      tag: el.tagName.toLowerCase(),
      id: el.getAttribute('id') || null,
      className: el.getAttribute('class') || null,
      text: textOf(el).substring(0, 200),
      rect: { x, y, width, height },
      visible: semantic.isVisible(el),
      ...refOf(el)
    };
  };
  return { count: found.length, truncated: found.length > query.limit, elements: found.slice(0, query.limit).map(describe) };
})
