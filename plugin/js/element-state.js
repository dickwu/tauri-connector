// Whether an element (or null) is in a `wait` state such as visible or hidden.
(el, state) => {
    const target = String(state || 'attached').toLowerCase();
    if (target === 'attached') return !!el;
    if (target === 'detached') return !el;
    if (!el) return target === 'hidden';
    const semantic = window.__CONNECTOR_SEMANTIC__;
    if (!semantic) throw new Error('Trusted semantic runtime is missing');
    if (target === 'visible') return semantic.isVisible(el);
    if (target === 'hidden') return !semantic.isVisible(el);
    if (target === 'enabled') return semantic.isEnabled(el);
    if (target === 'editable') return semantic.isEditable(el);
    return !!el;
}
