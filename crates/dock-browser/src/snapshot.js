(options) => {
  const interactive = 'a[href],button,input,select,textarea,summary,iframe,[role=button],[role=link],[role=checkbox],[role=radio],[role=tab],[role=menuitem],[role=option],[role=switch],[role=textbox],[role=combobox],[contenteditable=""],[contenteditable=true],[onclick],[tabindex]:not([tabindex="-1"])';
  const roles = { A: 'link', BUTTON: 'button', SELECT: 'combobox', TEXTAREA: 'textbox', SUMMARY: 'button', IFRAME: 'frame' };
  const inputRoles = { checkbox: 'checkbox', radio: 'radio', button: 'button', submit: 'button', reset: 'button', range: 'slider', file: 'file' };
  const clean = (text) => (text || '').replace(/\s+/g, ' ').trim().slice(0, 120);
  const refs = new Map();
  const elements = [];
  let truncated = false;
  for (const root of dock.roots(document)) {
    for (const element of root.querySelectorAll(interactive)) {
      const style = getComputedStyle(element);
      const box = dock.box(element);
      if (box.width === 0 || box.height === 0 || style.visibility === 'hidden' || style.display === 'none' || element.disabled || element.id === '__dock_cursor') continue;
      if (elements.length >= options.max) { truncated = true; break; }
      const ref = 'e' + (elements.length + 1);
      refs.set(ref, element);
      const labels = element.labels ? Array.from(element.labels, (label) => label.innerText).join(' ') : '';
      const secret = element.type === 'password';
      const entry = {
        ref,
        role: element.getAttribute('role') || (element.tagName === 'INPUT' ? inputRoles[element.type] || 'textbox' : roles[element.tagName]) || 'generic',
        name: clean(element.getAttribute('aria-label') || labels || element.innerText || element.placeholder || element.title || element.alt || (element.tagName === 'INPUT' && !secret ? element.value : '') || element.name),
        x: Math.round(box.x + box.width / 2),
        y: Math.round(box.y + box.height / 2),
        width: Math.round(box.width),
        height: Math.round(box.height),
      };
      if ('value' in element && element.tagName !== 'BUTTON') entry.value = secret ? (element.value ? '(hidden)' : '') : String(element.value).slice(0, 200);
      if (element.type === 'checkbox' || element.type === 'radio') entry.checked = element.checked;
      if (element.tagName === 'A') entry.href = element.href;
      if (element.tagName === 'IFRAME') {
        entry.name = clean(element.title || element.name || element.src);
        try { entry.readable = !!element.contentDocument; } catch (error) { entry.readable = false; }
      }
      elements.push(entry);
    }
  }
  window.__dockRefs = refs;
  const text = document.body ? document.body.innerText : '';
  return {
    title: document.title,
    url: location.href,
    text: text.slice(0, options.maxChars),
    elements,
    truncated: truncated || text.length > options.maxChars,
    viewport: { width: innerWidth, height: innerHeight, scrollX: Math.round(scrollX), scrollY: Math.round(scrollY) },
  };
}
