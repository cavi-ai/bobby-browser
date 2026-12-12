/** @param {Element} el @returns {"uneditable" | "checkable" | "select" | "text"} */
function typingTargetKind(el) {
    if (!(el instanceof HTMLElement) || ("disabled" in el && el.disabled)
        || el.closest("fieldset[disabled]")) {
        return "uneditable";
    }
    if (el instanceof HTMLInputElement) {
        const type = (el.type || "text").toLowerCase();
        if (el.readOnly || ["hidden", "button", "submit", "reset", "image", "file"].includes(type)) {
            return "uneditable";
        }
        return type === "checkbox" || type === "radio" ? "checkable" : "text";
    }
    if (el instanceof HTMLTextAreaElement) {
        return el.readOnly ? "uneditable" : "text";
    }
    if (el instanceof HTMLSelectElement) {
        return "select";
    }
    return el.isContentEditable ? "text" : "uneditable";
}
