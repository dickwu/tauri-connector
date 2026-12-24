// Finds an element by role, text, label and similar filters and optionally acts
// on it. `query.late` returns true once the caller has given up. The other
// arguments are the helpers in input.js, click.js and action.js.
(async function connectorLocate(query, connectorInput, connectorClick, connectorAction) {
            const normalize = (value) => String(value || '').replace(/\s+/g, ' ').trim();
            const matchText = (value, expected) => {
                if (expected == null) return true;
                const a = normalize(value);
                const b = normalize(expected);
                return query.exact ? a === b : a.toLowerCase().includes(b.toLowerCase());
            };
            const semantic = window.__CONNECTOR_SEMANTIC__;
            if (!semantic) return {code:'runtime_missing', error:'Trusted semantic runtime is missing', dispatched:false};
            const implicitRole = semantic.getRole;
            const accessibleName = semantic.getAccessibleName;
            const labelText = el => semantic.getLabelTexts(el).join(' ');
            const cssPath = (el) => {
                if (!el || el.nodeType !== 1) return '';
                if (el.id) return '#' + CSS.escape(el.id);
                const parts = [];
                let cur = el;
                while (cur && cur.nodeType === 1 && cur !== document.documentElement) {
                    let part = cur.tagName.toLowerCase();
                    const parent = cur.parentElement;
                    if (parent) {
                        const siblings = Array.from(parent.children).filter((child) => child.tagName === cur.tagName);
                        if (siblings.length > 1) part += ':nth-of-type(' + (siblings.indexOf(cur) + 1) + ')';
                    }
                    parts.unshift(part);
                    cur = parent;
                }
                return parts.join(' > ');
            };

            const textOnly = ['role', 'label', 'placeholder', 'alt', 'title', 'testId', 'name'].every(key => query[key] == null);
            const nameOnly = query.name != null && ['role', 'text', 'label', 'placeholder', 'alt', 'title', 'testId'].every(key => query[key] == null);
            let ignoreName = false;
            const findMatches = () => Array.from(document.querySelectorAll('*')).filter((el) => {
                if (el.isConnected === false || semantic.isConnectorOwned(el)) return false;
                // A name-only query matches what a snapshot lists: exposed elements.
                if ((query.role != null || query.label != null || nameOnly) && !semantic.isAccessibilityExposed(el)) return false;
                if (query.role != null && !matchText(implicitRole(el), query.role)) return false;
                if (query.text != null) {
                    if (!matchText(el.textContent || '', query.text)) return false;
                    if (textOnly && Array.from(el.children || []).some(child => matchText(child.textContent || '', query.text))) return false;
                }
                if (query.label != null && !matchText(labelText(el), query.label)) return false;
                for (const attr of ['placeholder', 'alt', 'title']) {
                    if (query[attr] != null && !matchText(el.getAttribute(attr), query[attr])) return false;
                }
                if (query.testId != null) {
                    const value = el.getAttribute('data-testid') || el.getAttribute('data-test-id') || el.getAttribute('data-test') || el.getAttribute('testid');
                    if (!matchText(value, query.testId)) return false;
                }
                return ignoreName || query.name == null || matchText(accessibleName(el), query.name);
            });
            const filtered = findMatches();
            const count = filtered.length;
            let index = query.last ? count - 1 : 0;
            if (query.nth !== null && query.nth !== undefined) index = Number(query.nth);
            if (query.first) index = 0;
            const el = filtered[index];
            if (!el) {
                const miss = { count, index, code: 'target_not_found', error: 'No element matched locator', dispatched: false };
                if (query.name != null && !nameOnly) {
                    // Say which accessible names the other filters did find,
                    // so a name mismatch is visible instead of a bare miss.
                    ignoreName = true;
                    const near = findMatches().slice(0, 5);
                    ignoreName = false;
                    miss.candidates = near.map(node => ({ tag: node.tagName.toLowerCase(), role: implicitRole(node) || null, name: semantic.isNameSensitive(node) ? '[redacted]' : normalize(accessibleName(node)).slice(0, 100) }));
                    if (near.length) miss.error += '; --name ' + JSON.stringify(query.name) + ' did not match the accessible names of ' + near.length + ' element(s) the other filters found (see candidates)';
                }
                return miss;
            }
            const action = query.action || null;
            const value = query.value || '';
            if (action && action !== 'text' && count > 1 && !query.first && !query.last && query.nth == null) return {count, code:'ambiguous_target', error:'Locator matched multiple elements; provide a unique locator or explicit index', dispatched:false};
            // Monaco's input surface is a 1px hidden textarea under the rendered
            // lines; the editor itself is what must be actionable.
            const editorRoot = (action === 'fill' || action === 'type') && typeof el.closest === 'function' ? el.closest('.monaco-editor') : null;
            if (action && action !== 'text') {
                // The other helpers check what they need themselves: styled
                // checkboxes and selects often hide the native control.
                if (['click', 'double-click', 'hover', 'fill', 'type'].includes(action)) {
                    // The click helper scrolls if it has to, and knows which
                    // part of a clipped box or a wrapped link can be hit.
                    const aim = connectorClick(editorRoot || el, { aim: true });
                    let { reason } = semantic.checkActionability(editorRoot || el, 'click');
                    if (reason === 'covered' || reason === 'outside_viewport') reason = aim.reason ?? (aim.mismatch ? 'covered' : null);
                    if (reason) return {count,index,code:'not_actionable',reason,error:'Target is not actionable (' + reason + ')',dispatched:false};
                }
                const current = findMatches();
                if (current.length !== count || current[index] !== el) return {count,index,code:'target_changed',error:'Target changed before dispatch',dispatched:false};
            }
            const { late } = query;
            let acted = {};
            if (action === 'click' || action === 'double-click' || action === 'hover') {
                acted = await connectorClick(el, { count: action === 'hover' ? 0 : action === 'click' ? 1 : 2, late });
            } else if (['focus', 'fill', 'type', 'select'].includes(action)) {
                acted = await connectorInput(el, { action, text: value, late }, connectorClick);
            } else if (['check', 'uncheck', 'scroll-into-view'].includes(action)) {
                acted = await connectorAction(el, { action, late }, connectorClick);
            } else if (action && action !== 'text') {
                return { count, index, code: 'invalid_arguments', error: 'Unknown locator action: ' + action, dispatched: false };
            }
            if (acted.error) return { count, index, ...acted };
            const { checked, selected, changed, scrolled, note, warning } = acted;
            const rect = el.getBoundingClientRect();
            return {
                count,
                index,
                action,
                checked,
                selected,
                changed,
                scrolled,
                note,
                warning,
                interactionMode: action && action !== 'text' ? 'synthetic' : undefined,
                value: action === 'text' ? (semantic.isSensitive(el) ? '[redacted]' : normalize(el.textContent || '')) : undefined,
                matched: {
                    tag: el.tagName.toLowerCase(),
                    role: implicitRole(el) || null,
                    name: semantic.isNameSensitive(el) ? '[redacted]' : accessibleName(el),
                    description: semantic.isNameSensitive(el) ? '[redacted]' : semantic.getAccessibleDescription(el),
                    states: semantic.getAriaStates(el),
                    semanticVersion: semantic.version,
                    text: semantic.isSensitive(el) ? '[redacted]' : normalize(el.textContent || '').slice(0, 300),
                    selector: cssPath(el),
                    rect: { x: rect.x, y: rect.y, width: rect.width, height: rect.height },
                    visible: !!(rect.width || rect.height || el.getClientRects().length)
                }
            };
})
