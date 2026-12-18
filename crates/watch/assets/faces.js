// Ticking faces (shift-click for a range), and keys for the review. The pages work without it.
(() => {
  const boxes = form => [...form.querySelectorAll('input[type=checkbox][name=face]')];
  const count = form => {
    const all = boxes(form), n = all.filter(b => b.checked).length;
    form.querySelectorAll('[data-count]').forEach(e => { e.textContent = `${n} of ${all.length} ticked`; });
    form.querySelectorAll('button[data-needs-faces]').forEach(b => { b.disabled = n === 0; });
  };
  document.querySelectorAll('form.faces').forEach(form => {
    let last = null;
    form.addEventListener('click', e => {
      const set = e.target.closest('[data-tick]');
      if (set) {
        boxes(form).forEach(b => { b.checked = set.dataset.tick === 'all'; });
        count(form);
        return;
      }
      if (!e.target.matches('input[name=face]')) return;
      const all = boxes(form), i = all.indexOf(e.target);
      if (e.shiftKey && last !== null) {
        for (let j = Math.min(i, last); j <= Math.max(i, last); j++) all[j].checked = e.target.checked;
      }
      last = i;
      count(form);
    });
    count(form);
  });
  // The browser may bring ticks back when returning to a page.
  addEventListener('pageshow', () => document.querySelectorAll('form.faces').forEach(count));
  document.addEventListener('keydown', e => {
    if (e.ctrlKey || e.metaKey || e.altKey || e.repeat) return;
    if (e.target.matches('input, textarea, select')) {
      if (e.key === 'Escape') e.target.blur();
      return;
    }
    const to = document.querySelector(`[data-key="${CSS.escape(e.key.toLowerCase())}"]`);
    if (!to) return;
    e.preventDefault();
    if (to.matches('input')) to.focus(); else to.click();
  });
})();
