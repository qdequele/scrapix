// Runs in the isolated CDP world, after actions and before reading outerHTML.
// Never modify the live document or stringify unselected parts of the page.
(() => {
    const selectors = PROJECTION_SELECTORS;
    const matches = new Set();
    for (const selector of selectors) {
        try {
            for (const node of Document.prototype.querySelectorAll.call(document, selector)) {
                matches.add(node);
            }
        } catch {
            return false;
        }
    }

    const parts = [];
    let length = 0;
    const serialize = Object.getOwnPropertyDescriptor(Element.prototype, 'outerHTML').get;
    const parent = Object.getOwnPropertyDescriptor(Node.prototype, 'parentElement').get;
    // A union in document order. Descendants of selected parents are already included.
    const nodes = [...matches].sort((a, b) =>
        a === b ? 0 : Node.prototype.compareDocumentPosition.call(a, b) & 4 ? -1 : 1);
    for (const node of nodes) {
        let ancestor = parent.call(node);
        while (ancestor && !matches.has(ancestor)) ancestor = parent.call(ancestor);
        if (ancestor) continue;
        const fragment = serialize.call(node);
        length += fragment.length;
        if (length > MAX_LENGTH) return length;
        parts.push(fragment);
    }
    const html = parts.join('');
    const mime = Object.getOwnPropertyDescriptor(Document.prototype, 'contentType').get.call(document);
    return location.href + '\n' + (mime || '') + '\n' +
        (typeof html.toWellFormed === 'function' ? html.toWellFormed() : html);
})()
