const dock = {
  roots(root, found = []) {
    found.push(root);
    for (const element of root.querySelectorAll('*')) {
      if (element.shadowRoot) dock.roots(element.shadowRoot, found);
      if (element.tagName === 'IFRAME') {
        try { if (element.contentDocument) dock.roots(element.contentDocument, found); } catch (error) {}
      }
    }
    return found;
  },
  box(element) {
    const box = element.getBoundingClientRect();
    let x = box.x, y = box.y;
    for (let frame = element.ownerDocument.defaultView.frameElement; frame; frame = frame.ownerDocument.defaultView.frameElement) {
      const outer = frame.getBoundingClientRect();
      x += outer.x + frame.clientLeft;
      y += outer.y + frame.clientTop;
    }
    return { x, y, width: box.width, height: box.height };
  },
};
