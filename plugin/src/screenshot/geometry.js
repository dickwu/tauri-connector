// The page's part of a screenshot. `prepare` waits until the page is drawn and
// says where everything is, `verify` says it again once the native frame is
// taken, and `dom_capture` draws the page itself where no native frame can be
// had. Field values, names and page text stay here: only tags and boxes leave.
(() => {
  'use strict';
  const OWNED = '[data-connector-picker-ui][data-connector-owned="picker"]';
  // As MAX_PIXELS in screenshot/mod.rs.
  const MAX_PIXELS = 16000000;
  // Browsers leave a canvas with a longer side blank, without an error.
  const MAX_SIDE = 16384;
  const MAX_REGIONS = 2048;
  const MAX_REGIONS_PER_ELEMENT = 64;
  const FRAME_WAIT_MS = 1000;
  const VERIFY_WAIT_MS = 250;
  const FORGET_MS = 30000;
  const FIELDS = 'input,textarea,select';
  const PICTURES = `img,svg,canvas,video,iframe,object,embed,progress,meter,${FIELDS}`;
  // As in semantic/core.js. React writes "false" on what is not a secret.
  const MARKED = '[data-connector-sensitive]:not([data-connector-sensitive="false"]),[data-sensitive="true"]';
  const SENSITIVE = `${FIELDS},${MARKED}`;
  const SECRET_FIELD = /password|secret|token|api.?key|credit.?card|cc-number|ssn/;
  const captures = new Map();
  const waiting = new Set();
  let lastCapture = 0;

  const refusal = (code, message, reason) => Object.assign(new Error(message), {code, reason});
  const semantic = () => {
    if (!window.__CONNECTOR_SEMANTIC__) throw refusal('runtime_missing', 'the semantic resolver is not installed');
    return window.__CONNECTOR_SEMANTIC__;
  };
  const snapdom = () => {
    const library = window.snapdom;
    return [library, library?.snapdom].find(value => typeof value === 'function');
  };

  const round = value => Math.round(value * 100) / 100;
  const box = rect => ({x: round(rect.x), y: round(rect.y), width: round(rect.width), height: round(rect.height)});
  const rectOf = node => box(node.getBoundingClientRect());
  const viewportBox = () => ({x: 0, y: 0, width: innerWidth, height: innerHeight});
  const hasArea = rect => rect.width > 0 && rect.height > 0;
  const some = rect => hasArea(rect) ? box(rect) : null;
  const between = (left, top, right, bottom) => ({x: left, y: top, width: right - left, height: bottom - top});
  const overlap = (a, b) => between(Math.max(a.x, b.x), Math.max(a.y, b.y),
    Math.min(a.x + a.width, b.x + b.width), Math.min(a.y + a.height, b.y + b.height));
  const union = (a, b) => between(Math.min(a.x, b.x), Math.min(a.y, b.y),
    Math.max(a.x + a.width, b.x + b.width), Math.max(a.y + a.height, b.y + b.height));
  const contains = (a, b) => b.x >= a.x && b.y >= a.y
    && b.x + b.width <= a.x + a.width && b.y + b.height <= a.y + a.height;
  const isSame = (a, b) => ['x', 'y', 'width', 'height'].every(key => Math.abs(a[key] - b[key]) < 1);
  const isPage = element => element.matches('html,body');
  const scrolls = element => /auto|scroll|hidden/.test(getComputedStyle(element).overflow);
  const above = element => element.assignedSlot || element.parentElement || element.getRootNode().host;
  const isIn = (element, outer) => {
    while (element && element !== outer) element = above(element);
    return Boolean(element);
  };

  // Resolves to whether the page drew `count` frames in time.
  function drawFrames(count, timeoutMs) {
    return new Promise((resolve, reject) => {
      let request = 0;
      const finish = (settle, value) => {
        cancelAnimationFrame(request);
        clearTimeout(timer);
        waiting.delete(cancel);
        settle(value);
      };
      const cancel = () => finish(reject, refusal('capture_context_changed', 'the page was replaced'));
      const timer = setTimeout(() => finish(resolve, false), timeoutMs);
      const next = () => {
        if (count-- > 0) request = requestAnimationFrame(next);
        else finish(resolve, true);
      };
      waiting.add(cancel);
      next();
    });
  }

  // Right after a hot reload the first frames can still show the old page, and
  // innerWidth can briefly report a stale size. Waits, within a small budget,
  // until the document is parsed and the viewport stays the same from one frame
  // to the next and fits the native window, where the host knows its size.
  async function settle({windowPx, settleMs = 400}) {
    const read = () => [innerWidth, innerHeight, devicePixelRatio].join();
    // A title bar or safe area makes the page shorter than its window.
    const fits = () => !windowPx || (Math.abs(innerWidth - windowPx.width / devicePixelRatio) <= 2
      && innerHeight <= windowPx.height / devicePixelRatio + 2);
    const until = performance.now() + Math.min(settleMs, FRAME_WAIT_MS);
    let before = read();
    while (performance.now() < until) {
      await drawFrames(1, 50);
      const now = read();
      if (now === before && document.readyState !== 'loading' && fits()) return true;
      before = now;
    }
    return false;
  }

  function secrecy(element) {
    const tag = element.localName;
    if (element.matches(MARKED)) return 'marked_sensitive';
    if (tag === 'input' && element.type === 'password') return 'password_field';
    const names = ['name', 'id', 'autocomplete'].map(key => element.getAttribute(key) || '').join(' ');
    return element.matches(FIELDS) && SECRET_FIELD.test(names.toLowerCase()) ? 'secret_field_name' : null;
  }

  function textBoxes(node) {
    const range = node.ownerDocument.createRange();
    range.selectNodeContents(node);
    return [...range.getClientRects()];
  }

  // Everything inside an element, also in open shadow roots, from the outside in.
  const everythingIn = element => (element.shadowRoot ? [element.shadowRoot, element] : [element])
    .flatMap(root => [...root.querySelectorAll('*')])
    .flatMap(inner => inner.shadowRoot ? [inner, ...everythingIn(inner.shadowRoot)] : [inner]);

  // Whether an element keeps its content in its box. For <html> and <body> it is
  // the window that does it. An inline box has no client size, and cuts nothing
  // off, nor do the rows of a table.
  const cutsOff = (element, {display, overflow}) => !isPage(element) && !overflow.includes('visible')
    && element.clientWidth + element.clientHeight > 0 && !/^table-(row|header|footer)/.test(display);

  // Boxes of everything an element shows, which can stick out of its own box.
  // Something that cuts its content off keeps it in its box, except for what is
  // positioned against an element further out.
  function drawnBoxes(marked) {
    const boxes = [], kept = new Set();
    for (const element of [marked, ...everythingIn(marked)]) {
      const style = getComputedStyle(element), {position, visibility} = style;
      const inside = element !== marked
        && kept.has(['absolute', 'fixed'].includes(position) ? element.offsetParent : above(element));
      const cuts = visibility === 'visible' && cutsOff(element, style);
      if (inside || cuts) kept.add(element);
      if (inside || visibility !== 'visible') continue;
      boxes.push(element.getBoundingClientRect());
      const content = cuts ? [] : [...element.childNodes, ...(element.shadowRoot?.childNodes || [])];
      for (const node of content) if (node.nodeType === 3) boxes.push(...textBoxes(node));
    }
    return boxes;
  }

  const drawsOwnContent = element => [...element.childNodes].some(node => node.nodeType === 1
    ? node.getClientRects().length > 0
    : node.nodeType === 3 && node.data.trim() !== '' && textBoxes(node).length > 0);

  // A page cannot see a closed shadow root. A registered custom element that
  // takes up room, but draws none of the content it was given, has one.
  const hasClosedRoot = element => element.localName.includes('-') && element.matches(':defined')
    && !element.shadowRoot && !drawsOwnContent(element);

  function documentIn(frame) {
    try {
      return frame.contentDocument || frame.getSVGDocument?.() || null;
    } catch (_) {
      return null;
    }
  }

  // The regions the application declares, or null if they are not valid.
  function declaredRegions() {
    const declared = window.__CONNECTOR_SENSITIVE_REGIONS__ ?? [];
    const valid = region => region && [region.x, region.y, region.width, region.height].every(Number.isFinite)
      && region.width >= 0 && region.height >= 0;
    return Array.isArray(declared) && declared.length <= 256 && declared.every(valid) ? declared : null;
  }

  const hasGeneratedText = element => ['::before', '::after']
    .some(pseudo => !['none', 'normal', '""'].includes(getComputedStyle(element, pseudo).content));

  // Leaves a part out of a drawing. WebKit gives up the height of a table section
  // that is left out, but not that of its rows. So the elements in it are left out
  // instead, unless it has a text or picture of its own: that would still be drawn.
  const hide = (part, hidden) => {
    const {content, display} = getComputedStyle(part);
    const goesByElements = part.matches('thead,tbody,tfoot') && /^(table-|contents)/.test(display)
      && part.childElementCount > 0 && content === 'normal' && !hasGeneratedText(part)
      && [null, '::before', '::after'].every(own => getComputedStyle(part, own).backgroundImage === 'none')
      && ![...part.childNodes].some(node => node.nodeType === 3 && node.data.trim() !== '');
    for (const each of goesByElements ? part.children : [part]) hidden.add(each);
  };

  // Everything that must not be readable in the picture: fields and elements
  // marked as sensitive, regions the application declares, and content nobody
  // can look into. The elements behind the regions are added to `hidden`.
  function sensitiveRegions(captured, hidden) {
    const regions = [], uncoveredReasons = [];
    const own = captured ? [rectOf(captured)] : [], areas = [viewportBox(), ...own];
    const add = (tag, reason, rect, place, margin) => {
      let covered = {
        x: place.x + (rect.x - margin) * place.scaleX, y: place.y + (rect.y - margin) * place.scaleY,
        width: (rect.width + 2 * margin) * place.scaleX, height: (rect.height + 2 * margin) * place.scaleY,
      };
      if (place.clip) covered = overlap(covered, place.clip);
      if (!hasArea(covered) || !areas.some(area => hasArea(overlap(area, covered)))) return;
      if (regions.length < MAX_REGIONS) regions.push({tag, reason, rect: box(covered)});
      else regions[MAX_REGIONS - 1] = {tag: '*', reason: 'too_many_regions', rect: box(union(regions[MAX_REGIONS - 1].rect, covered))};
    };
    const cover = (element, reason, place) => {
      if (element.closest(OWNED)) return;
      hide(element, hidden);
      const style = getComputedStyle(element), boxes = [];
      if (style.display === 'none') return;
      // Drawn by the page, the captured element also shows what a marked list
      // around it cuts off.
      for (const rect of [...drawnBoxes(element), ...(isIn(captured, element) ? own : [])]) {
        if (!hasArea(rect) || boxes.some(known => contains(known, rect))) continue;
        if (boxes.length < MAX_REGIONS_PER_ELEMENT) boxes.push(rect);
        else boxes[boxes.length - 1] = union(boxes[boxes.length - 1], rect);
      }
      // A shadow or blur reaches its offset plus three times its radius.
      const reach = `${style.textShadow} ${style.filter}`.match(/[\d.]+(?=px)/g) || [];
      const margin = 2 + 4 * Math.max(0, ...reach.map(Number));
      for (const rect of boxes) add(element.localName, reason, rect, place, margin);
    };
    const inside = (frame, place) => {
      const rect = frame.getBoundingClientRect(), style = getComputedStyle(frame);
      const scaleX = rect.width / frame.offsetWidth || 1, scaleY = rect.height / frame.offsetHeight || 1;
      const left = rect.x + (frame.clientLeft + parseFloat(style.paddingLeft)) * scaleX;
      const top = rect.y + (frame.clientTop + parseFloat(style.paddingTop)) * scaleY;
      const clip = {
        x: place.x + rect.x * place.scaleX, y: place.y + rect.y * place.scaleY,
        width: rect.width * place.scaleX, height: rect.height * place.scaleY,
      };
      return {
        x: place.x + left * place.scaleX, y: place.y + top * place.scaleY,
        scaleX: place.scaleX * scaleX, scaleY: place.scaleY * scaleY,
        clip: place.clip ? overlap(place.clip, clip) : clip,
      };
    };
    const visit = (root, place) => {
      for (const element of root.querySelectorAll(SENSITIVE)) {
        const reason = secrecy(element);
        if (reason) cover(element, reason, place);
      }
      for (const frame of root.querySelectorAll('iframe,frame,object,embed')) {
        if (getComputedStyle(frame).visibility === 'hidden') continue;
        const content = documentIn(frame);
        if (content) visit(content, inside(frame, place));
        else if (!drawsOwnContent(frame)) cover(frame, frame.localName.endsWith('frame') ? 'cross_origin_frame' : 'plugin_content', place);
      }
      for (const element of root.querySelectorAll('*')) {
        if (element.shadowRoot) visit(element.shadowRoot, place);
        else if (hasClosedRoot(element)) cover(element, 'closed_shadow_root', place);
      }
    };
    const page = {x: 0, y: 0, scaleX: 1, scaleY: 1, clip: null};
    // Declared regions only add to the rules above.
    const declared = declaredRegions();
    if (!declared) uncoveredReasons.push('invalid_declared_regions');
    else for (const region of declared) if (hasArea(region)) add('*', 'declared_region', region, page, 2);
    visit(document, page);
    return {regions, uncoveredReasons};
  }

  function viewport() {
    const visual = window.visualViewport;
    return {
      widthCss: innerWidth, heightCss: innerHeight, devicePixelRatio,
      visualScale: visual?.scale ?? 1, offsetLeft: visual?.offsetLeft ?? 0, offsetTop: visual?.offsetTop ?? 0,
    };
  }

  // What the window, or the box of `root`, and everything on the way there that
  // cuts its content off leave to see of these elements: null where that is
  // nothing, and no entry for what is positioned against something around
  // `root`. Resolves to null for a page that draws no frames.
  async function visibleParts(elements, timeoutMs, {root = null, rootMargin} = {}) {
    const parts = new Map();
    const note = entries => {
      for (const {target, boundingClientRect: seen, intersectionRect, rootBounds} of entries) {
        const rect = target.getBoundingClientRect();
        if (isSame(seen, rect)) parts.set(target, some(intersectionRect));
        // WebKit has other boxes for SVG text and for the options of a list.
        else if (!root || hasArea(seen)) parts.set(target, some(overlap(rect, rootBounds)));
      }
    };
    const observer = new IntersectionObserver(note, {root, rootMargin});
    try {
      for (const element of elements) observer.observe(element);
      if (elements.length && !await drawFrames(2, timeoutMs)) return null;
      note(observer.takeRecords());
    } finally {
      observer.disconnect();
    }
    return parts;
  }

  // What is left to see of elements in `outer` once that is drawn alone: only
  // the lists in it cut something off then, not those around it.
  async function partsWithin(outer, elements, timeoutMs) {
    const frame = outer.getBoundingClientRect();
    const [within, anywhere] = await Promise.all([
      visibleParts(elements, timeoutMs, {root: outer}),
      visibleParts([outer, ...elements], timeoutMs, {rootMargin: '1000000px'}),
    ]);
    if (!within || !anywhere) return null;
    // The page may have removed the element by now.
    const isInList = element => {
      do element = above(element); while (element && element !== outer && getComputedStyle(element).overflow === 'visible');
      return element !== outer;
    };
    // What is around `outer` cuts nothing of it off, nor of what is in its box.
    const isWhole = isSame(anywhere.get(outer) || {}, frame);
    const partOf = element => {
      if (element === outer) return frame;
      if (isWhole) return anywhere.get(element);
      if (within.has(element)) return within.get(element);
      // Positioned against something around `outer`, as a popup or a row in it.
      return isInList(element) ? anywhere.get(element) : element.getBoundingClientRect();
    };
    return new Map(elements.map(element => {
      const part = partOf(element);
      return [element, part && some(overlap(part, frame))];
    }));
  }

  // Everything whose movement would make the picture wrong.
  function look({node, shown, labels}, hidden = new Set()) {
    const drawn = element => !['hidden', 'collapse'].includes(getComputedStyle(element).visibility) && element.getClientRects().length > 0;
    return {
      viewport: viewport(),
      ...sensitiveRegions(node, hidden),
      ready: document.readyState !== 'loading',
      pickerVisible: [...document.querySelectorAll(OWNED)].some(drawn),
      target: node?.isConnected ? rectOf(node) : null,
      shown,
      labels: labels.filter(([, element]) => element.isConnected).map(([ref, element]) => [ref, rectOf(element)]),
    };
  }

  function findTarget({target, selector, ref}, left) {
    let found;
    if (ref) {
      const node = semantic().resolveRef(ref.identity);
      if (!node) throw refusal('stale_ref', `ref=${ref.id} no longer matches an element; run snapshot again.`);
      found = [node];
    } else if (selector) {
      try {
        found = [...document.querySelectorAll(selector)].filter(node => !node.closest(OWNED));
      } catch (_) {
        throw refusal('invalid_arguments', `'${selector}' is not a valid CSS selector`);
      }
    } else if (target) {
      found = semantic().resolveCandidates(target, document, {limit: 1, maxNodes: 200000, timeoutMs: Math.min(5000, left())});
      if (found.length > 1) throw refusal('ambiguous_target', 'target matches more than one element; narrow it down');
    } else {
      return {};
    }
    if (!found.length) throw refusal('target_not_found', 'no element matches');
    const node = found.find(semantic().isVisible);
    if (!node) throw refusal('not_actionable', 'the element is not visible, so there is nothing to capture', 'not_visible');
    return {node, matchCount: found.length};
  }

  // The elements behind the refs of a snapshot, as a click would find them, and
  // the refs that cannot get a label. `frame` is what the picture shows.
  function findLabels(refs, captured, frame) {
    const refOf = new Map(), notDrawn = {stale: [], notVisible: [], outsideImage: [], covered: [], sameElement: []};
    for (const [ref, identity] of refs) {
      const node = identity && semantic().resolveRef(identity);
      const rect = node && node.getBoundingClientRect();
      if (!node) notDrawn.stale.push(ref);
      else if (!hasArea(rect)) notDrawn.notVisible.push(ref);
      // The number of what is around the captured element would be on that one.
      else if (!hasArea(overlap(frame, rect)) || (node !== captured && isIn(captured, node))) notDrawn.outsideImage.push(ref);
      else if (!semantic().isVisible(node)) notDrawn.notVisible.push(ref);
      else {
        // One that changed and changed back has two; the last number counts.
        if (refOf.has(node)) notDrawn.sameElement.push(refOf.get(node));
        refOf.set(node, ref);
      }
    }
    return {refOf, notDrawn};
  }

  // Whether a click at this point reaches an element, or what it lies on where
  // it is round or lets clicks through. What an open picker puts over the page
  // does not count.
  function reaches(element, x, y) {
    const root = element.getRootNode();
    const hit = (root.elementFromPoint ? root : document).elementFromPoint(x, y);
    return !hit || element.contains(hit) || isIn(element, hit) || Boolean(hit.closest(OWNED));
  }

  // The place for a badge on the visible part of an element: its corner, its
  // left edge or its centre, unless something else covers them all.
  function badgeOn(element, {x, y, width, height}) {
    const inset = Math.min(10, width / 6, height / 6);
    const corner = [[x, y], [x, y + height / 2], [x + width / 2, y + height / 2]]
      .find(([left, top]) => reaches(element, left + inset, top + inset));
    return corner && box(between(...corner, x + width, y + height));
  }

  // Leaves out the labels that would be on something else than their elements,
  // and says where a badge goes if that is not the corner of its element.
  // `within` is what the captured element shows, which the window may not.
  function placeLabels(refOf, frame, parts, within, notDrawn) {
    const labels = [], badges = {};
    for (const [element, ref] of refOf) {
      const part = parts.get(element), seen = part && some(overlap(part, frame));
      const badge = seen ? badgeOn(element, seen) : within.get(element);
      if (!element.isConnected) notDrawn.stale.push(ref);
      else if (!badge) (seen ? notDrawn.covered : notDrawn.outsideImage).push(ref);
      else {
        const {x, y} = rectOf(element);
        labels.push([ref, element]);
        if (badge.x !== x || badge.y !== y) badges[ref] = badge;
      }
    }
    return {labels, badges};
  }

  // Whether an element begins inside of the window and of every list around it.
  // Lists hold sticky parts inside of their padding, not at their edge.
  function beginsInView(element) {
    const {x, y} = element.getBoundingClientRect();
    while ((element = above(element))) {
      if (!scrolls(element)) continue;
      const rect = element.getBoundingClientRect(), {paddingLeft, paddingTop} = getComputedStyle(element);
      // `clientLeft` and `clientTop` are rounded.
      if (x + 1 < rect.x + element.clientLeft + parseFloat(paddingLeft) || y + 1 < rect.y + element.clientTop + parseFloat(paddingTop)) return false;
    }
    return x > -1 && y > -1;
  }

  // Whether a picture that the page draws, of `outer` or of all of it, has this
  // part somewhere else than the window.
  function isMoved(part, outer) {
    // snapdom begins a scrolled list that grows upwards, or whose lines do, at
    // its other end.
    const list = above(part);
    if (list && (list.scrollTop || list.scrollLeft) && /column-reverse|wrap-reverse/.test(getComputedStyle(list).flexFlow)) return true;
    if (!outer || isPage(outer)) return false;
    // Alone, an element is drawn without the window and the lists around it, and
    // those hold fixed and sticky parts in their places.
    const {position, top, left, bottom, right} = getComputedStyle(part);
    if (position === 'fixed') {
      const {x, y} = outer.getBoundingClientRect();
      return x !== 0 || y !== 0;
    }
    if (position !== 'sticky') return false;
    do part = above(part); while (part !== outer && !scrolls(part));
    if (scrolls(part)) return false;
    return bottom !== 'auto' || right !== 'auto' || parseFloat(top) > 0 || parseFloat(left) > 0 || !beginsInView(outer);
  }

  // The labels that would be wrong in a picture that the page draws: of one
  // element, it is without what else the window shows at that place.
  function wrongDrawn(labels, captured) {
    const wrong = {outsideImage: [], moved: []};
    for (const [ref, element] of labels) {
      let part = element;
      if (captured && !isPage(captured) && !isIn(element, captured)) wrong.outsideImage.push(ref);
      else {
        while (part && part !== captured && !isMoved(part, captured)) part = above(part);
        if (part && part !== captured) wrong.moved.push(ref);
      }
    }
    return wrong;
  }

  // Finds what has to go with a left-out cell or row, so that the rest of its
  // table stays where it is: a renderer puts one empty cell in the place of one
  // that spans several, and loses one that reaches into the next rows. Such cells
  // tie rows together.
  function tiedRows(root) {
    const groups = new Map(), tied = row => [...(groups.get(row) || [row])];
    for (const cell of everythingIn(root)) {
      if (!cell.matches('td,th') || cell.rowSpan === 1) continue;
      const rows = [];
      // 0 is all rows to the end, hidden ones do not count, and a row that is
      // captured is drawn without others.
      for (let row = cell.parentElement; row && rows.length < (cell.rowSpan || Infinity); row = row === root ? null : row.nextElementSibling) {
        if (row.getClientRects().length) rows.push(row);
      }
      const group = new Set(rows.flatMap(tied));
      for (const row of group) groups.set(row, group);
    }
    return part => {
      const isSpanning = part.matches('td,th') && part.colSpan * part.rowSpan !== 1;
      const row = isSpanning ? part.parentElement : part.matches('tr') && part;
      return row ? tied(row) : [part];
    };
  }

  // Whether an element with no others in it shows more than its text.
  const isPainted = element => !(element.shadowRoot || element).childElementCount
    && (getComputedStyle(element).backgroundImage !== 'none' || hasGeneratedText(element));

  // What a declared region covers in the window, and each text or picture that it
  // touches. A drawing is without these parts: such a region is only a place, and
  // a renderer can have them in another one.
  function declaredParts(root, goingWith) {
    const declared = declaredRegions() || [], parts = new Set();
    // Regions are often rounded, and then reach a little into what is beside them.
    const meets = rect => declared.map(region => overlap(region, rect)).some(({width, height}) => width > 1 && height > 1);
    const isCovered = rect => hasArea(rect) && declared.some(({x, y, width, height}) => contains(between(x - 2, y - 2, x + width + 2, y + height + 2), rect));
    // Whether one meets what the elements around leave to see of this box, as in
    // a column that is too narrow for its texts. Something positioned can be
    // outside of them.
    const isTouched = (element, rect) => {
      for (let outer = element; outer && meets(rect); outer = above(outer)) {
        const style = getComputedStyle(outer);
        if (cutsOff(outer, style)) rect = overlap(rect, outer.getBoundingClientRect());
        if (outer === root || ['absolute', 'fixed'].includes(style.position)) break;
      }
      return meets(rect);
    };
    for (const part of declared.length ? [root, ...everythingIn(root)] : []) {
      let outer = part;
      while (outer && !parts.has(outer)) outer = above(outer);
      if (outer) continue;
      const rect = part.getBoundingClientRect();
      // The captured element itself is in its place, only its text may not be.
      const isPicture = part !== root && isTouched(part, rect) && (part.matches(PICTURES) || isPainted(part));
      // A text can be shorter than the box of its element, or longer.
      const texts = [...part.childNodes, ...(part.shadowRoot?.childNodes || [])].filter(node => node.nodeType === 3 && node.data.trim());
      if (!isPicture && !isCovered(rect) && !texts.flatMap(textBoxes).some(line => isTouched(part, line))) continue;
      for (const gone of part === root ? [part] : goingWith(part)) parts.add(gone);
    }
    return parts;
  }

  function forget(id) {
    clearTimeout(captures.get(id)?.timer);
    captures.delete(id);
  }

  async function prepare(args) {
    const until = performance.now() + (args.remainingMs || FRAME_WAIT_MS);
    const left = () => Math.max(1, until - performance.now());
    const frame = await drawFrames(2, Math.min(FRAME_WAIT_MS, left()));
    const visibility = document.visibilityState;
    if (!frame) return {frame, visibility, viewport: viewport()};
    const settled = await settle(args);
    const {node, matchCount} = findTarget(args, left);
    const area = node ? rectOf(node) : viewportBox();
    const {refOf, notDrawn} = findLabels(args.labels || [], node, area);
    const labelled = [...refOf.keys()], limit = Math.min(FRAME_WAIT_MS, left());
    const [parts, within] = await Promise.all([
      visibleParts(node ? [node, ...labelled] : labelled, limit),
      node ? partsWithin(node, labelled.filter(element => isIn(element, node)), limit) : new Map(),
    ]);
    if (!parts || !within) return {frame: false, visibility: document.visibilityState, viewport: viewport()};
    const {labels, badges} = placeLabels(refOf, area, parts, within, notDrawn);
    const captureId = String(++lastCapture);
    const capture = {node, shown: parts.get(node), labels, area: args.rect, timer: setTimeout(() => captures.delete(captureId), FORGET_MS)};
    captures.set(captureId, capture);
    return {
      frame, visibility, settled, captureId, matchCount, notDrawn, badges, alone: wrongDrawn(labels, node),
      renderer: Boolean(snapdom()), ...look(capture),
    };
  }

  function known(id) {
    const capture = captures.get(id);
    if (!capture) throw refusal('capture_context_changed', 'the page no longer knows this capture');
    return capture;
  }

  async function verify({captureId}) {
    const capture = known(captureId), {node} = capture;
    forget(captureId);
    // Without new frames the window still shows what it did.
    const parts = node && await visibleParts([node], VERIFY_WAIT_MS);
    if (parts) capture.shown = parts.get(node);
    return look(capture);
  }

  const newCanvas = (width, height) => {
    const canvas = document.createElement('canvas');
    canvas.width = Math.max(1, Math.round(width));
    canvas.height = Math.max(1, Math.round(height));
    const context = canvas.getContext('2d');
    if (!context) throw refusal('capture_failed', 'the page got no canvas context');
    return [canvas, context];
  };

  // The largest scale up to `wanted` a canvas of this CSS size can have. Below
  // a quarter of the CSS size nothing on it could be read.
  function scaleFor({width, height}, wanted, remedy) {
    const most = Math.min(0.999 * Math.sqrt(MAX_PIXELS / (width * height)), MAX_SIDE / width, MAX_SIDE / height);
    if (most < wanted && most < Math.min(devicePixelRatio, 1) / 4) {
      throw refusal('capture_budget_exceeded', `${Math.round(width)}x${Math.round(height)} px do not fit a canvas even at a quarter of their size; ${remedy}`);
    }
    return Math.min(wanted, most);
  }

  // Draws part of the page through the snapdom the application brings along.
  async function drawPage(area, wanted, options) {
    const capture = snapdom(), root = document.documentElement;
    const clip = {x: area.x + scrollX, y: area.y + scrollY, width: area.width, height: area.height};
    let scale = scaleFor(area, wanted, 'capture a smaller part of it');
    let result = await capture(root, {...options, scale, clip});
    if (result.meta?.clip) return {picture: await result.toCanvas(), scale, wholeDocument: false};
    // Versions that do not know `clip` draw the whole document, moved up and
    // left by what the page is scrolled, except for what is positioned against
    // the page itself. Too large a canvas would stay blank.
    if (area.x < 0 || area.y < 0) throw refusal('capture_failed', 'this @zumer/snapdom cannot draw what the page is scrolled past, 2.24.18 and newer can');
    const size = {width: root.scrollWidth, height: root.scrollHeight};
    const fitting = scaleFor(size, scale, 'this @zumer/snapdom draws the whole document, 2.24.18 and newer only the visible part');
    if (fitting < scale) {
      scale = fitting;
      result = await capture(root, {...options, scale});
    }
    const full = await result.toCanvas();
    const ratio = full.width / size.width;
    const [picture, context] = newCanvas(area.width * ratio, area.height * ratio);
    context.drawImage(full, -area.x * ratio, -area.y * ratio);
    return {picture, scale: ratio, wholeDocument: true};
  }

  function encode(canvas, {format, quality = 80, maxBytes = Infinity}) {
    const types = {jpeg: 'image/jpeg', jpg: 'image/jpeg', webp: 'image/webp'};
    let type = types[format] || 'image/png', converted = false;
    for (;;) {
      const url = canvas.toDataURL(type, quality / 100);
      const base64 = url.slice(url.indexOf(',') + 1), bytes = base64.length * 3 / 4;
      // WebKit answers with a PNG when it cannot write the format.
      const mimeType = url.slice(5, url.indexOf(';'));
      if (bytes <= maxBytes) return {base64, mimeType, converted, width: canvas.width, height: canvas.height};
      if (!format && !converted) {
        type = 'image/jpeg';
        converted = true;
        continue;
      }
      // Rounded down, or a few pixels would stay as many for ever.
      const width = Math.floor(0.95 * Math.sqrt(maxBytes / bytes) * canvas.width);
      if (width < 1) throw refusal('capture_budget_exceeded', `no size of this image fits into ${maxBytes} bytes`);
      const [smaller, context] = newCanvas(width, canvas.height * width / canvas.width);
      context.imageSmoothingQuality = 'high';
      context.drawImage(canvas, 0, 0, smaller.width, smaller.height);
      canvas = smaller;
    }
  }

  async function domCapture(args) {
    // Forgotten only once there is a picture: after a failure a native source
    // takes one, and asks to `verify` it.
    const capture = known(args.captureId), {node} = capture;
    if (!snapdom()) throw refusal('capture_backend_unavailable', "dom_rendering needs a host-bundled snapdom on window.snapdom; installing @zumer/snapdom is not enough (this pipeline never imports modules). Add `import { snapdom } from '@zumer/snapdom'; window.snapdom = snapdom;` to the app entry, or use --source webview_native");
    const hidden = new Set(), before = look(capture, hidden);
    const area = node ? before.target : overlap(capture.area || viewportBox(), viewportBox());
    if (!area || !hasArea(area)) throw refusal('capture_context_changed', 'the element is gone');
    const wanted = Math.min(devicePixelRatio, (args.maxWidth || Infinity) / area.width);
    const [left, top] = [scrollX, scrollY];
    const root = node || document.documentElement, goingWith = tiedRows(root), leftOut = [];
    const leaveOut = (parts, reason) => {
      for (const part of parts) {
        if (part === node) before.regions.push({rect: area});
        else hide(part, hidden);
        if (drawnBoxes(part).some(shown => hasArea(overlap(shown, area)))) leftOut.push({tag: part.localName, reason, rect: rectOf(part)});
      }
    };
    // Also rows outside the picture: a renderer can draw them as well, and one
    // that has lost a cell there moves the columns of the whole table.
    const marked = [...hidden].filter(element => element !== root && isIn(element, root)).flatMap(goingWith);
    leaveOut(new Set(marked.filter(row => !hidden.has(row))), 'marked_sensitive');
    leaveOut(declaredParts(root, goingWith), 'declared_region');
    // Left out rather than only painted over: a renderer can misplace things.
    const options = {dpr: 1, filter: element => !hidden.has(element)};
    let drawn;
    try {
      // The renderer draws <body> and <html> with all the page holds, also
      // below their boxes.
      if (node && !isPage(node)) {
        const scale = scaleFor(area, wanted, 'capture a smaller element');
        drawn = {picture: await (await snapdom()(node, {...options, scale})).toCanvas(), scale, wholeDocument: false};
      } else {
        drawn = await drawPage(area, wanted, options);
      }
    } finally {
      // Older versions leave the page scrolled to its top.
      if (scrollX !== left || scrollY !== top) scrollTo({left, top, behavior: 'instant'});
    }
    const {picture, scale, wholeDocument} = drawn;
    if (!picture.width || !picture.height) throw refusal('capture_failed', 'snapdom drew an empty picture');
    const [canvas, context] = newCanvas(area.width * scale, area.height * scale);
    // An element is drawn without what is behind it, and JPEG would turn that
    // black.
    const colours = [];
    for (let parent = node && above(node); parent; parent = above(parent)) colours.unshift(getComputedStyle(parent).backgroundColor);
    for (const colour of ['#fff', ...colours]) {
      context.fillStyle = colour;
      context.fillRect(0, 0, canvas.width, canvas.height);
    }
    // Effects outside an element's box stick out on both sides alike. Whole
    // pixels only, or the picture would blur.
    const spare = [canvas.width - picture.width, canvas.height - picture.height];
    if (spare.every(side => Math.abs(side) <= 8 * scale + 1)) context.drawImage(picture, ...spare.map(side => Math.trunc(side / 2)));
    else context.drawImage(picture, 0, 0, canvas.width, canvas.height);
    const after = look(capture);
    context.fillStyle = '#000';
    for (const {rect} of [...before.regions, ...after.regions]) {
      const x = Math.floor((rect.x - area.x) * scale), y = Math.floor((rect.y - area.y) * scale);
      context.fillRect(x, y, Math.ceil((rect.x + rect.width - area.x) * scale) - x, Math.ceil((rect.y + rect.height - area.y) * scale) - y);
    }
    const image = encode(canvas, args);
    forget(args.captureId);
    return {...image, area, wholeDocument, leftOut, after};
  }

  const commands = {prepare, verify, dom_capture: domCapture};
  async function dispatch(args) {
    try {
      const command = Object.hasOwn(commands, args?.cmd) && commands[args.cmd];
      if (!command) throw refusal('invalid_arguments', 'unknown geometry command');
      // The runtime puts its identity into `context`.
      return {context: {}, ...await command(args)};
    } catch (error) {
      const code = error?.code === 'invalid_spec' ? 'invalid_arguments' : typeof error?.code === 'string' ? error.code : 'capture_failed';
      return {context: {}, error: {code, message: String(error?.message || error), reason: error?.reason}};
    }
  }
  return {dispatch, dispose() {
    for (const cancel of [...waiting]) cancel();
    for (const id of [...captures.keys()]) forget(id);
    return {cleaned: true};
  }};
})()
