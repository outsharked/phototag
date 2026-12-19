// What every page uses: picking a known name, the activity panel, naming groups in place, and the
// config page. All of it works without this script, only less conveniently.
(() => {
  const $ = (s, el = document) => el.querySelector(s);
  const $$ = (s, el = document) => [...el.querySelectorAll(s)];

  // ----- the panel behind the activity line: a click elsewhere or Escape closes it -----
  const panel = $('#activity details');
  document.addEventListener('click', e => {
    if (panel?.open && !panel.contains(e.target) && e.target.isConnected) panel.open = false;
  });
  document.addEventListener('keydown', e => {
    if (e.key === 'Escape' && panel?.open) { panel.open = false; $('summary', panel).focus(); }
  });

  // ----- picking a known name, for inputs with list="names" -----
  // The names and a face for each are in the page's <datalist>, which is what the browser uses
  // when this script isn't there.
  const list = document.createElement('ul');
  list.id = 'picker'; list.setAttribute('role', 'listbox'); list.setAttribute('aria-label', 'Known people');
  list.hidden = true;
  document.body.append(list);
  let input = null, at = -1;
  const known = () => $$('datalist#names option').map(o => ({ name: o.value, face: o.dataset.face }));
  const fold = s => s.normalize('NFD').replace(/\p{M}/gu, '').toLowerCase().trim();

  const close = () => {
    list.hidden = true; at = -1;
    input?.setAttribute('aria-expanded', 'false');
    input?.removeAttribute('aria-activedescendant');
  };
  const mark = i => {
    const all = $$('[role=option]', list);
    at = all.length ? (i + all.length) % all.length : -1;
    all.forEach((o, n) => o.setAttribute('aria-selected', n === at));
    if (at < 0) { input.removeAttribute('aria-activedescendant'); return; }
    input.setAttribute('aria-activedescendant', all[at].id);
    all[at].scrollIntoView({ block: 'nearest' });
  };
  const place = () => {
    const r = input.getBoundingClientRect(), width = Math.max(r.width, 230);
    const below = innerHeight - r.bottom - 12, up = below < 180 && r.top > below;
    list.style.width = `${width}px`;
    list.style.left = `${Math.max(8, Math.min(r.left, document.documentElement.clientWidth - width - 8))}px`;
    list.style.maxHeight = `${Math.min(320, up ? r.top - 12 : below)}px`;
    list.style.top = up ? 'auto' : `${r.bottom + 4}px`;
    list.style.bottom = up ? `${innerHeight - r.top + 4}px` : 'auto';
  };
  const open = () => {
    const typed = fold(input.value), all = known();
    // Those whose name, or a later word of it, starts with what was typed go first.
    const rank = n => { const f = fold(n); return f.startsWith(typed) ? 0 : f.includes(` ${typed}`) ? 1 : f.includes(typed) ? 2 : 3; };
    const hits = all.filter(p => rank(p.name) < 3).sort((a, b) => rank(a.name) - rank(b.name));
    const rows = hits.map((p, i) => {
      const li = document.createElement('li');
      li.id = `pick-${i}`; li.setAttribute('role', 'option'); li.setAttribute('aria-selected', 'false'); li.dataset.name = p.name;
      const img = document.createElement(p.face ? 'img' : 'span');
      if (p.face) { img.src = `/face/${p.face}`; img.alt = ''; img.loading = 'lazy'; }
      li.append(img, p.name);
      return li;
    });
    if (typed && !all.some(p => fold(p.name) === typed)) {
      const li = document.createElement('li');
      li.className = 'muted new'; li.setAttribute('role', 'presentation');
      li.textContent = `New person: ${input.value.trim()}`;
      rows.push(li);
    }
    list.replaceChildren(...rows);
    if (!rows.length) { close(); return; }
    list.hidden = false;
    input.setAttribute('aria-expanded', 'true');
    place(); at = -1;
    input.removeAttribute('aria-activedescendant');
  };
  const pick = li => {
    input.value = li.dataset.name;
    input.dispatchEvent(new Event('change', { bubbles: true }));
    input.focus(); close();
  };
  const adopt = el => {
    if (el.matches?.('input[list=names]')) {
      el.removeAttribute('list');
      el.dataset.names = '';
      el.setAttribute('role', 'combobox');
      el.setAttribute('aria-autocomplete', 'list');
      el.setAttribute('aria-controls', 'picker');
    }
    return el.matches?.('input[data-names]');
  };
  document.addEventListener('focusin', e => {
    if (adopt(e.target)) { input = e.target; open(); } else if (!list.contains(e.target)) close();
  });
  document.addEventListener('focusout', e => { if (e.target === input) setTimeout(() => { if (document.activeElement !== input) close(); }); });
  document.addEventListener('input', e => { if (e.target === input) open(); });
  document.addEventListener('click', e => { if (e.target === input && list.hidden) open(); });
  // Not letting the press take the focus keeps the list open until the click arrives.
  list.addEventListener('mousedown', e => e.preventDefault());
  list.addEventListener('click', e => { const li = e.target.closest('[role=option]'); if (li) pick(li); });
  document.addEventListener('keydown', e => {
    if (e.target !== input || e.isComposing) return;
    if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
      e.preventDefault();
      if (list.hidden) open();
      if (!list.hidden) mark(e.key === 'ArrowDown' ? at + 1 : Math.max(at, 0) - 1);
    } else if (e.key === 'Enter' && !list.hidden && at >= 0) {
      e.preventDefault(); pick($$('[role=option]', list)[at]);
    } else if (e.key === 'Escape' && !list.hidden) {
      e.preventDefault(); e.stopImmediatePropagation(); close();
    }
  }, true);
  const follow = () => { if (list.hidden) return; if (input.isConnected) place(); else close(); };
  addEventListener('scroll', follow, true);
  addEventListener('resize', follow);
  document.addEventListener('htmx:afterSwap', follow);

  // ----- naming groups on the People page without leaving it -----
  const say = text => {
    let t = $('#toast');
    if (!t) { t = document.createElement('div'); t.id = 'toast'; t.setAttribute('role', 'status'); document.body.append(t); }
    t.textContent = text; t.classList.add('on');
    clearTimeout(say.timer);
    say.timer = setTimeout(() => t.classList.remove('on'), 4000);
  };
  let busy = 0, refreshing = 0;
  // Naming some faces may have matched others: bring the page up to date, but leave alone any
  // group being named right now.
  const refresh = async () => {
    const turn = ++refreshing;
    const r = await fetch(location.pathname + location.search);
    if (!r.ok || busy || turn !== refreshing) return;
    const page = new DOMParser().parseFromString(await r.text(), 'text/html');
    if (busy || turn !== refreshing) return;
    const fresh = $('.groups', page), here = $('.groups');
    $('#known-people').replaceWith($('#known-people', page));
    $('datalist#names')?.replaceWith($('datalist#names', page));
    $('.title').replaceWith($('.title', page));
    if (!fresh || !here) { if (fresh || here) $('#groups').replaceWith($('#groups', page)); return; }
    $('#group-total').textContent = $('#group-total', page).textContent;
    const old = $('#groups .pager'), now = $('#groups .pager', page);
    if (old && now) old.replaceWith(now); else old?.remove();
    const cards = new Map($$('.group', fresh).map(c => [c.dataset.group, c]));
    for (const c of $$('.group', here)) {
      const next = cards.get(c.dataset.group);
      cards.delete(c.dataset.group);
      if (c.contains(document.activeElement) || $('input[type=text]', c).value) continue;
      if (!next) c.remove();
      else if ($('[name=face]', next).value !== $('[name=face]', c).value) c.replaceWith(next);
    }
    here.append(...cards.values());
  };
  document.addEventListener('submit', async e => {
    const card = e.target.closest?.('form.group');
    if (!card) return;
    e.preventDefault();
    if (card.inert) return;
    const ignore = e.submitter?.getAttribute('formaction');
    const name = $('input[type=text]', card).value.trim();
    const body = new URLSearchParams(new FormData(card));
    const after = card.nextElementSibling ?? card.previousElementSibling;
    const error = $('[data-error]', card);
    error.hidden = true;
    card.inert = true; close();
    if (after) $('input[type=text]', after).focus({ preventScroll: true });
    busy++;
    let failed = null;
    try {
      const r = await fetch(ignore ?? card.getAttribute('action'), { method: 'POST', headers: { 'X-In-Place': '1' }, body });
      if (!r.ok) failed = new DOMParser().parseFromString(await r.text(), 'text/html').querySelector('p')?.textContent ?? `Error ${r.status}`;
    } catch { failed = "Nothing was changed: phototag can't be reached."; }
    busy--;
    if (failed) { card.inert = false; error.textContent = failed; error.hidden = false; return; }
    card.remove();
    say(ignore ? `Ignored ${card.dataset.n} faces` : `Named ${card.dataset.n} faces ${name}`);
    // The next card can offer the name at once.
    if (!ignore && !known().some(p => fold(p.name) === fold(name))) {
      const o = document.createElement('option');
      o.value = name; o.dataset.face = $('[name=face]', card).value.split(',')[0];
      $('datalist#names').append(o);
    }
    document.body.dispatchEvent(new Event('activity'));
    if (!busy) refresh().catch(() => {});
  });

  // ----- config -----
  const config = $('#config');
  if (config) {
    // Choosing how strict matching is sets the numbers under Advanced, which are what's saved.
    const auto = config.elements.faces_auto_threshold, suggest = config.elements.faces_suggest_threshold;
    const radios = $$('#strictness input');
    $('#strictness').hidden = false;
    const show = () => {
      const hit = radios.find(r => +r.dataset.auto === +auto.value && +r.dataset.suggest === +suggest.value);
      radios.forEach(r => { r.checked = r === (hit ?? radios.at(-1)); });
    };
    radios.forEach(r => r.addEventListener('change', () => {
      radios.forEach(o => { o.checked = o === r; });
      if ('custom' in r.dataset) { $('#advanced').open = true; auto.focus(); return; }
      auto.value = r.dataset.auto; suggest.value = r.dataset.suggest;
    }));
    [auto, suggest].forEach(i => i.addEventListener('input', show));
    show();
    const unsaved = () => { $('#unsaved').textContent = 'Unsaved changes'; };
    config.addEventListener('input', unsaved);
    config.addEventListener('submit', e => {
      const ask = e.submitter?.dataset.confirm;
      if (ask && !confirm(ask)) e.preventDefault();
    });
  }
})();
