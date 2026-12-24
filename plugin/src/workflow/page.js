// This expression returns the page-local workflow dispatcher. All arguments are
// supplied as serialized JSON by dom.rs; no user data is interpolated as code.
// mod.rs puts `connectorClick` and `connectorInput` in its scope, so that a step
// acts on the page the way the single commands do.
(() => {
  'use strict';
  const slot = '__TAURI_CONNECTOR_WORKFLOW_V1__';
  if (window[slot]) return window[slot];

  const semantic = window.__CONNECTOR_SEMANTIC__;
  if (!semantic) throw new Error("Trusted semantic runtime is missing");
  const semanticVersion = semantic.version;
  const pageEpoch = window.__CONNECTOR_BOOTSTRAP__?.pageEpoch || crypto.randomUUID();
  const clock = window.__CONNECTOR_BOOTSTRAP__?.now ?? Date.now;
  const observations = new Map();
  const normalize = value => String(value || '').replace(/\s+/gu, ' ').trim();
  const fail = (code, message, stage = 'preparing', reason) => {
    throw Object.assign(new Error(message), { code, stage, reason });
  };
  // These can pass by themselves: an animation shows an element twice for a
  // moment, a dialog still covers the page, or a busy page is slow to search.
  const temporary = new Set(['target_not_found', 'not_actionable', 'ambiguous_target', 'semantic_budget_exceeded']);
  const literal = value => value && typeof value === 'object' && Object.prototype.hasOwnProperty.call(value, 'literal') ? value.literal : value;
  const string = (value, field, nonempty = false) => {
    value = literal(value);
    if (typeof value !== 'string') fail('binding_type_mismatch', `${field} must resolve to a string`);
    if (nonempty && !value.trim()) fail('invalid_spec', `${field} must not be empty`);
    return value;
  };
  const coverage = {
    correlation: 'state_only', businessPersistence: 'unobserved',
    observation: 'document_dom', shadowDom: 'unsupported',
    iframe: 'unsupported', nativeInput: 'unsupported',
    accessibleName: semantic.coverage.name, semanticVersion
  };
  const description = element => element ? {
    tag: element.tagName.toLowerCase(), id: element.id || undefined,
    role: role(element), windowId: undefined, pageEpoch
  } : null;
  const text = element => normalize(element.textContent);
  const name = semantic.getAccessibleName;
  const role = semantic.getRole;
  function resolve(locator, until, allowMissing = false) {
    // Strict workflow policy wraps the same semantic resolver used by inspection.
    const candidates = semantic.resolveCandidates(locator, document, { limit: 1, timeoutMs: Math.max(1, until - performance.now()) });
    if (candidates.length > 1) fail('ambiguous_target', 'Strict locator matched more than one element', 'locating');
    if (!candidates.length) {
      if (allowMissing) return null;
      fail('target_not_found', 'Strict locator matched no element', 'locating');
    }
    return candidates[0];
  }
  const visible = semantic.isVisible;
  const enabled = semantic.isEnabled;
  const editable = semantic.isEditable;
  const unreachable = { disabled: 'Target is disabled', not_visible: 'Target is not visible', covered: 'Another element covers the target',
    outside_viewport: 'Target is outside the viewport and scrolling did not bring it into view' };
  // Scrolls the target to where a user can act on it, or says why nobody can.
  function reach(element, op) {
    let { reason } = semantic.checkActionability(element), hit;
    // The click helper scrolls if it has to, and knows which part of a clipped
    // box or a wrapped link the pointer can hit.
    if (reason === 'covered' || reason === 'outside_viewport' || op === 'click' && !reason) {
      const aim = connectorClick(element, { aim: true });
      reason = aim.reason ?? (aim.mismatch ? 'covered' : null);
      hit = aim.hit;
    }
    if (!reason) return;
    const by = hit ? `: <${hit.tagName.toLowerCase()}${hit.id ? ` id="${hit.id}"` : ''}>` : '';
    fail('not_actionable', unreachable[reason] + by, 'locating', reason);
  }
  const valueOf = element => !element ? undefined : 'value' in element ? element.value : element.isContentEditable ? element.textContent : null;
  const sensitive = semantic.isSensitive;
  function pointer(data, path) {
    if (path === '') return { exists: true, value: data };
    if (typeof path !== 'string' || !path.startsWith('/') || /~(?![01])/u.test(path)) fail('invalid_spec', 'Invalid JSON pointer');
    for (const encoded of path.slice(1).split('/')) {
      const key = encoded.replace(/~1/gu, '/').replace(/~0/gu, '~');
      if (data === null || typeof data !== 'object' || !Object.prototype.hasOwnProperty.call(data, key)) return { exists: false };
      data = data[key];
    }
    return { exists: true, value: data };
  }
  function sameValue(a, b) {
    if (a === b) return true;
    if (!a || !b || typeof a !== 'object' || typeof b !== 'object' || Array.isArray(a) !== Array.isArray(b)) return false;
    const keys = Object.keys(a);
    return keys.length === Object.keys(b).length && keys.every(key => Object.prototype.hasOwnProperty.call(b, key) && sameValue(a[key], b[key]));
  }
  function evaluate(condition, results, until, depth = 0, budget = { nodes: 0 }) {
    if (!condition || typeof condition !== 'object') fail('invalid_spec', 'A condition is required', 'verifying');
    if (++budget.nodes > 100 || depth > 8) fail('invalid_spec', 'Condition tree limit exceeded', 'verifying');
    if ((condition.semantics && condition.semantics !== 'current_state') || (condition.observation && condition.observation !== 'current_state')) fail('unsupported_condition', 'Only current_state DOM conditions are supported', 'verifying');
    if (['all', 'any'].includes(condition.kind)) {
      if (!Array.isArray(condition.conditions) || !condition.conditions.length) fail('invalid_spec', 'Condition groups must be nonempty', 'verifying');
      const children = condition.conditions.map(child => evaluate(child, results, until, depth + 1, budget));
      const matchedBranches = children.flatMap((child, index) => child.satisfied ? [index] : []);
      const satisfied = condition.kind === 'all' ? matchedBranches.length === children.length : matchedBranches.length > 0;
      return { satisfied, issue: satisfied ? undefined : children.find(child => child.issue)?.issue,
        lastObserved: { kind: condition.kind, matchedBranches, children: children.map(child => child.lastObserved) } };
    }
    if (condition.kind === 'result') {
      const found = Object.prototype.hasOwnProperty.call(results, condition.stepId) ? pointer(results[condition.stepId], condition.pointer) : { exists: false };
      let satisfied;
      if (condition.operator === 'exists') satisfied = found.exists;
      else if (condition.operator === 'nonEmptyString') satisfied = found.exists && typeof found.value === 'string' && found.value.length > 0;
      else if (condition.operator === 'eq') satisfied = found.exists && sameValue(found.value, literal(condition.expected));
      else fail('unsupported_condition', 'Unsupported result operator', 'verifying');
      return { satisfied, lastObserved: { kind: 'result', exists: found.exists, valueType: found.exists ? typeof found.value : 'missing', satisfied } };
    }
    if (!['element', 'valueEquals', 'textContains', 'attributeEquals'].includes(condition.kind)) fail('unsupported_condition', `Unsupported condition kind: ${condition.kind}`, 'verifying');
    let element;
    try { element = resolve(condition.target, until, true); }
    catch (error) {
      if (!temporary.has(error.code)) throw error;
      // Nobody can tell yet, so it is not true yet, whatever state it asks for.
      return { satisfied: false, issue: { code: error.code, stage: error.stage, message: error.message },
        lastObserved: { kind: condition.kind, state: condition.state, matched: false, satisfied: false, target: null } };
    }
    let satisfied = false;
    if (condition.kind === 'element') {
      if (!['visible', 'hidden', 'attached', 'detached', 'enabled', 'editable'].includes(condition.state)) fail('unsupported_condition', 'Unsupported element state', 'verifying');
      satisfied = { visible: () => visible(element), hidden: () => !visible(element), attached: () => Boolean(element?.isConnected), detached: () => !element?.isConnected,
        enabled: () => enabled(element), editable: () => editable(element) }[condition.state]();
    } else if (condition.kind === 'valueEquals') {
      const expected = string(condition.expected, 'condition.expected');
      satisfied = Boolean(element) && valueOf(element) === expected;
    } else if (condition.kind === 'textContains') {
      const expected = string(condition.expected, 'condition.expected');
      satisfied = Boolean(element) && (element.textContent || '').includes(expected);
    } else {
      const attribute = string(condition.name, 'condition.name', true);
      const expected = literal(condition.expected);
      if (expected !== null && typeof expected !== 'string') fail('binding_type_mismatch', 'Attribute expected must be a string or null', 'verifying');
      satisfied = Boolean(element) && element.getAttribute(attribute) === expected;
    }
    return { satisfied, lastObserved: { kind: condition.kind, state: condition.state, matched: Boolean(element), satisfied, target: description(element) } };
  }
  function cleanup(id) {
    const observation = observations.get(id);
    if (!observation) return false;
    observations.delete(id);
    observation.observer?.disconnect();
    clearTimeout(observation.expiry);
    return true;
  }
  function checkContext(args, observation) {
    const expected = args.context || {};
    if (window.__CONNECTOR_SEMANTIC__ !== semantic || (expected.semanticVersion !== undefined && expected.semanticVersion !== semanticVersion)) fail('semantic_version_changed', 'Semantic runtime changed during workflow observation', 'preparing');
    if ((args.expectedPageEpoch !== undefined && args.expectedPageEpoch !== pageEpoch) || (expected.pageEpoch !== undefined && expected.pageEpoch !== pageEpoch)) fail('stale_ref', 'Page context has changed', 'preparing');
    if (expected.origin !== undefined && expected.origin !== location.origin) fail('target_changed', 'Page origin has changed', 'preparing');
    if (observation && ((expected.appInstanceId !== undefined && expected.appInstanceId !== observation.context.appInstanceId) || (expected.windowId !== undefined && expected.windowId !== observation.context.windowId))) fail('target_changed', 'Application or window identity has changed', 'preparing');
  }
  function sample(observation, until) {
    observation.sampleCount++;
    return evaluate(observation.condition, observation.results, until);
  }
  function observe(args, until) {
    checkContext(args);
    const id = string(args.observationId, 'observationId', true);
    if (observations.has(id)) fail('observation_failed', 'Observation identifier is already active');
    if (observations.size >= 128) fail('resource_busy', 'Page observation capacity reached');
    const timeoutMs = args.timeoutMs ?? 10000;
    if (!Number.isFinite(timeoutMs) || timeoutMs <= 0 || timeoutMs > 300000) fail('invalid_spec', 'Observation budget must be between 1 and 300000 ms');
    const observation = {
      context: { appInstanceId: string(args.context?.appInstanceId, 'context.appInstanceId', true), windowId: string(args.context?.windowId, 'context.windowId', true), pageEpoch, semanticVersion, origin: location.origin },
      deadline: performance.now() + timeoutMs, condition: args.condition || null, results: args.results || {},
      mutationCount: 0, sampleCount: 0, dispatched: new Map()
    };
    try {
      // Only counts, which tells later whether the page reacted at all. Checking
      // a condition with every change would keep a busy page from its own work.
      observation.observer = new MutationObserver(records => { observation.mutationCount += records.length; });
      observation.observer.observe(document.documentElement, { childList: true, attributes: true, characterData: true, subtree: true });
      observations.set(id, observation);
      observation.expiry = setTimeout(() => cleanup(id), timeoutMs);
      // A condition that can never be checked stops the step before it is sent.
      const baseline = observation.condition ? sample(observation, until).lastObserved : null;
      return { ok: true, ready: true, observationId: id, context: observation.context, correlation: 'state_only', coverage, baseline };
    } catch (error) {
      if (!cleanup(id)) observation.observer?.disconnect();
      if (error.code) throw error;
      fail('observation_failed', 'Could not register page observation');
    }
  }
  function active(args) {
    const observation = observations.get(args.observationId);
    if (!observation || performance.now() >= observation.deadline) {
      cleanup(args.observationId);
      fail('observation_failed', 'Observation is missing, expired or cancelled');
    }
    checkContext(args, observation);
    return observation;
  }
  async function execute(args, state, until) {
    const observation = active(args);
    const step = args.step || args.resolvedStep;
    if (!step || !['click', 'fill', 'type', 'press', 'query'].includes(step.op)) fail('unsupported_feature', 'DOM executor supports click, fill, type, press and query');
    const signature = JSON.stringify(step);
    if (step.id && observation.dispatched.has(step.id)) {
      const previous = observation.dispatched.get(step.id);
      if (previous.signature !== signature) fail('run_key_conflict', 'Step identifier already dispatched with different input');
      return previous.result;
    }
    if (observation.dispatched.size >= 100) fail('resource_busy', 'Observation dispatch cache capacity reached');
    const typing = step.op === 'fill' || step.op === 'type';
    const text = typing ? string(step.value, 'step.value') : undefined;
    const key = step.op === 'press' ? string(step.key, 'step.key', true) : undefined;
    const element = step.target ? resolve(step.target, until) : step.op === 'press' ? document.activeElement : null;
    if (!element) fail('target_not_found', 'No target or actual focus is available', 'locating');
    const about = node => ({ ...description(node), windowId: observation.context.windowId });
    const target = about(element);
    if (step.op === 'query') {
      if (sensitive(element, step.query?.kind === 'attribute' ? step.query.name : null)) fail('capability_unavailable', 'Sensitive field extraction requires an explicit host adapter', 'querying');
      let value;
      if (step.query?.kind === 'value') value = valueOf(element);
      else if (step.query?.kind === 'text') value = element.textContent || '';
      else if (step.query?.kind === 'attribute') value = element.getAttribute(string(step.query.name, 'query.name', true));
      else fail('unsupported_feature', 'Unsupported query kind');
      return { ok: true, dispatched: false, data: { value, target }, coverage };
    }
    // Without a target, a key goes to whatever has the focus, wherever that is.
    // The field of a Monaco editor hides under its lines; users reach the editor.
    if (step.target) reach(step.op !== 'click' && element.closest('.monaco-editor') || element, step.op);
    if (clock() >= args.dispatchBeforeMs) fail('condition_timeout', 'The step ran out of time before it could be sent');
    // Reserve before the first side effect, including synchronous reentrancy
    // from application handlers. A duplicate can observe uncertainty but must
    // never dispatch again while the original request is completing.
    if (step.id) observation.dispatched.set(step.id, { signature, result: {
      ok: false, dispatched: true, error: { code: 'outcome_unknown', stage: 'executing',
        message: 'The original step is still completing', retryableBeforeDispatch: false }, coverage
    } });
    state.dispatched = true;
    // What the locator means by now: handlers may render the target anew or give
    // its node to another entity. A search that takes too long tells nothing.
    const current = () => {
      if (!step.target) return element;
      try { return resolve(step.target, performance.now() + 1000, true); }
      catch (error) { return error.code === 'semantic_budget_exceeded' ? element : null; }
    };
    let result, lost = false;
    try {
      const late = () => clock() >= args.dispatchBeforeMs;
      const unsent = () => {
        state.dispatched = false;
        fail('condition_timeout', 'The step ran out of time before its input could be sent');
      };
      // The focus alone can do that, so look again before the input goes out.
      // An editor also takes a while to settle, and then the time may be up.
      const confirm = () => {
        lost = current() !== element;
        if (!lost && late()) unsent();
        return !lost;
      };
      const done = await (step.op === 'click' ? connectorClick(element, { late }) : connectorInput(element, { action: step.op, text, key, confirm, late }));
      if (done.code && !done.dispatched) {
        state.dispatched = false;
        fail(done.code, done.error, 'locating', done.reason);
      }
      if (done.code === 'execution_timeout') {
        // For a click it was too late to press: only the pointer has moved.
        if (step.op === 'click') unsent();
        fail(done.code, done.error, 'executing');
      }
      let failure = !done.code ? null : done.code === 'target_changed' || !element.isConnected ? 'target_changed' : 'execution_failed';
      let field = element;
      if (typing && !lost && failure !== 'execution_failed') {
        field = current();
        const kept = field === element ? !failure : step.op === 'fill' && valueOf(field) === text;
        failure = kept ? null : 'target_changed';
      }
      if (failure) fail(failure, done.error || 'Target changed while it was given input', 'executing');
      const { warning, note, defaultPrevented, defaultAction } = done;
      const data = { target, interactionMode: 'synthetic', defaultPrevented, defaultAction, warning, note };
      // This confirms only the observable DOM value, never application persistence.
      if (typing) Object.assign(data, { target: about(field), value: done.value ?? valueOf(field) });
      result = { ok: true, dispatched: true, data, effectScope: typing ? 'dom_value' : 'ui_event_dispatch', interactionMode: 'synthetic', coverage };
    } catch (error) {
      result = errorResult(error, state.dispatched);
    }
    // A step that was refused after all may be tried again.
    if (step.id && state.dispatched) observation.dispatched.set(step.id, { signature, result });
    else observation.dispatched.delete(step.id);
    return result;
  }
  function condition(args, until) {
    const observation = active(args);
    if (args.condition !== undefined) observation.condition = args.condition;
    if (args.results !== undefined) observation.results = args.results;
    if (!observation.condition) fail('invalid_spec', 'No condition was prepared', 'verifying');
    const { satisfied, issue, lastObserved } = sample(observation, until);
    return { ok: true, satisfied, issue, lastObserved, correlation: 'state_only', coverage,
      observation: { sampleCount: observation.sampleCount, mutationCount: observation.mutationCount } };
  }
  function evidence(args, until) {
    const observation = observations.get(args.observationId);
    const budget = Math.max(256, Math.min(16384, Number(args.maxBytes) || 4096));
    const elements = [];
    let root = document;
    let scope = 'document_fallback';
    if (args.target) {
      try {
        if (args.target.scope) { root = resolve(args.target.scope, until); scope = 'locator_scope'; }
        else { root = resolve(args.target, until); scope = 'target'; }
      } catch (_) { /* Preserve failure evidence even when strict resolution failed. */ }
    }
    const result = { ok: true, context: observation?.context || { pageEpoch }, coverage, scope, elements, truncated: false,
      observation: { active: Boolean(observation), mutationCount: observation?.mutationCount || 0, sampleCount: observation?.sampleCount || 0 } };
    const bytes = () => new TextEncoder().encode(JSON.stringify(result)).length;
    const selector = 'button,input,textarea,select,[role="dialog"],[role="alert"]';
    const candidates = [...(root.nodeType === 1 ? [root] : []), ...root.querySelectorAll(selector)];
    for (const element of candidates) {
      // Deliberately omit values, text, names, IDs and arbitrary attributes.
      const tag = element.tagName.toLowerCase();
      const safeTag = /^(?:a|article|aside|button|div|dialog|form|h[1-6]|img|input|label|li|main|nav|ol|option|output|p|section|select|span|table|tbody|td|textarea|th|thead|tr|ul)$/u.test(tag) ? tag : 'element';
      const elementRole = role(element);
      const safeRole = /^(?:alert|alertdialog|article|banner|button|cell|checkbox|columnheader|combobox|complementary|contentinfo|dialog|form|grid|gridcell|group|heading|img|link|list|listbox|listitem|main|menu|menuitem|navigation|none|option|presentation|progressbar|radio|region|row|rowgroup|rowheader|scrollbar|search|searchbox|separator|slider|spinbutton|status|switch|tab|table|tablist|tabpanel|textbox|timer|toolbar|tooltip|tree|treeitem)$/u.test(elementRole || '') ? elementRole : null;
      elements.push({ tag: safeTag, role: safeRole, visible: visible(element), enabled: enabled(element), editable: editable(element) });
      if (elements.length > 40 || bytes() > budget) { elements.pop(); result.truncated = true; break; }
    }
    if (bytes() > budget) return { ok: true, truncated: true, elements: [], coverage: { capture: 'budget_exhausted' } };
    return result;
  }
  function errorResult(error, dispatched) {
    return { ok: false, dispatched, error: { code: error.code || 'execution_failed', stage: error.stage || (dispatched ? 'executing' : 'preparing'), reason: error.reason,
      message: error.code ? error.message : 'Page operation failed', retryableBeforeDispatch: !dispatched && temporary.has(error.code) }, coverage };
  }
  const dispatcher = async args => {
    const state = { dispatched: false };
    try {
      if (!args || typeof args !== 'object') fail('invalid_spec', 'A command object is required');
      const until = performance.now() + (Number.isFinite(args.timeoutMs) ? args.timeoutMs : 1000);
      if (args.cmd === 'prepare') return observe(args, until);
      if (args.cmd === 'execute') return await execute(args, state, until);
      if (args.cmd === 'condition') return condition(args, until);
      if (args.cmd === 'cleanup') return { ok: true, cleaned: cleanup(args.observationId) };
      if (args.cmd === 'evidence') return evidence(args, until);
      fail('unsupported_feature', 'Unknown DOM workflow command');
    } catch (error) { return errorResult(error, state.dispatched); }
  };
  const dispose = () => {
    for (const id of observations.keys()) cleanup(id);
    window.removeEventListener('pagehide', dispose);
    if (window[slot] === dispatcher) delete window[slot];
  };
  dispatcher.dispose = dispose;
  dispatcher.activeObservers = () => observations.size;
  window.addEventListener('pagehide', dispose);
  Object.defineProperty(window, slot, { value: dispatcher, configurable: true, writable: false });
  return dispatcher;
})()
