(target) => {
  let element = null;
  if (target.ref) {
    element = window.__dockRefs && window.__dockRefs.get(target.ref);
    if (!element || !element.isConnected) return { error: 'ref ' + target.ref + ' is not on this page any more: take a new snapshot' };
  } else if (target.selector) {
    try {
      for (const root of dock.roots(document)) if ((element = root.querySelector(target.selector))) break;
    } catch (error) { return { error: 'that selector is not valid: ' + target.selector }; }
    if (!element) return { error: 'nothing matches the selector ' + target.selector };
  } else {
    const wanted = target.text.replace(/\s+/g, ' ').trim().toLowerCase();
    let best = null;
    for (const root of dock.roots(document)) {
      for (const node of root.querySelectorAll('*')) {
        const text = (node.innerText || node.value || node.getAttribute('aria-label') || '').replace(/\s+/g, ' ').trim().toLowerCase();
        if (!text || !text.includes(wanted)) continue;
        const box = node.getBoundingClientRect();
        if (box.width === 0 || box.height === 0) continue;
        const exact = text === wanted ? 0 : 1;
        if (!best || exact < best.exact || (exact === best.exact && text.length <= best.length)) best = { node, exact, length: text.length };
      }
    }
    if (!best) return { error: 'no visible element shows the text ' + target.text };
    element = best.node;
  }
  if (target.peek) return { found: true };
  if (target.element) return element;
  if (target.select) {
    if (element.tagName !== 'SELECT') return { error: 'that element is not a select box' };
    const wanted = target.select.map(String);
    const chosen = [];
    for (const option of element.options) {
      const picked = (wanted.includes(option.value) || wanted.includes(option.label.trim())) && (element.multiple || chosen.length === 0);
      option.selected = picked;
      if (picked) chosen.push(option.value);
    }
    if (chosen.length === 0) return { error: 'no option matches ' + wanted.join(', ') };
    element.dispatchEvent(new Event('input', { bubbles: true }));
    element.dispatchEvent(new Event('change', { bubbles: true }));
    return { value: chosen };
  }
  element.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' });
  const box = dock.box(element);
  if (box.width === 0 || box.height === 0) return { error: 'that element is not visible' };
  return { x: Math.round(box.x + box.width / 2), y: Math.round(box.y + box.height / 2), checked: element.checked === true, file: element.type === 'file' };
}
