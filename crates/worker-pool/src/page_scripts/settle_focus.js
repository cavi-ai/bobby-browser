/** @param {Document} doc @param {Element | null} el @returns {Promise<boolean>} */
function settleFocus(doc, el) {
    const focused = () => {
        let active = doc.activeElement;
        while (active?.shadowRoot?.activeElement) {
            active = active.shadowRoot.activeElement;
        }
        return active;
    };

    return new Promise(resolve => {
        const started = performance.now();
        let last = focused();
        let stableSince = started;
        const poll = () => {
            const active = focused();
            const now = performance.now();
            if (active !== last) {
                last = active;
                stableSince = now;
            }
            if (now - stableSince >= 50 || now - started >= 500) {
                const editable = active && (/** @type {HTMLElement} */ (active).isContentEditable
                    || active.tagName === "INPUT" || active.tagName === "TEXTAREA");
                resolve(Boolean(editable && (!el || !el.isConnected || (active !== el && !el.contains(active)))));
                return;
            }
            setTimeout(poll, 10);
        };
        setTimeout(poll, 10);
    });
}

/** @param {HTMLElement} el @returns {Promise<boolean>} */
function focusAndSettle(el) {
    const doc = el.ownerDocument;
    el.focus();
    return settleFocus(doc, el);
}
