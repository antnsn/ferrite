// Ferrite web interface. No framework, no build step: this file is the app.
// Everything from the server is put into the page as text, never as HTML.
'use strict';

const $app = document.getElementById('app');
const state = {
  torrents: [], status: null, selected: new Set(), anchor: null,
  filter: 'all', category: null, tag: null, search: '', sort: { key: 'queue', dir: 1 }, timer: null, rows: new Map(),
};

// ---------- helpers ----------

function h(tag, props, ...children) {
  const el = document.createElement(tag);
  for (const [k, v] of Object.entries(props || {})) {
    if (k === 'class') el.className = v;
    else if (k.startsWith('on')) el.addEventListener(k.slice(2), v);
    else if (v === true) el.setAttribute(k, '');
    else if (v !== false && v != null) el.setAttribute(k, v);
  }
  for (const c of children.flat(Infinity)) if (c != null && c !== false) el.append(c);
  return el;
}

function bytes(n) {
  if (!n) return '0 B';
  const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB'];
  const i = Math.min(units.length - 1, Math.floor(Math.log2(n) / 10));
  const v = n / 2 ** (10 * i);
  return (i === 0 ? v : v.toFixed(v >= 100 ? 0 : v >= 10 ? 1 : 2)) + ' ' + units[i];
}
const rate = (n) => (n ? bytes(n) + '/s' : '');
function eta(s) {
  if (s == null) return '';
  if (s >= 8640000) return '∞';
  const d = Math.floor(s / 86400), hh = Math.floor((s % 86400) / 3600), m = Math.floor((s % 3600) / 60);
  return d ? `${d}d ${hh}h` : hh ? `${hh}h ${m}m` : m ? `${m}m ${s % 60}s` : `${s}s`;
}
const ratio = (t) => (t.size_bytes && t.uploaded_bytes ? (t.uploaded_bytes / t.size_bytes).toFixed(2) : '');

// One set of icons, drawn on a 16 px grid with the text colour.
const ICONS = {
  add: '<path d="M8 3v10M3 8h10"/>',
  play: '<path d="M5 3.5v9l7-4.5z"/>',
  pause: '<path d="M5.5 3.5v9M10.5 3.5v9"/>',
  details: '<path d="M3 4.5h10M3 8h10M3 11.5h10"/>',
  top: '<path d="M3.5 3h9M8 13V6M5 8.5l3-3 3 3"/>',
  bottom: '<path d="M3.5 13h9M8 3v7M5 7.5l3 3 3-3"/>',
  remove: '<path d="M3 4.5h10M6.5 4.5V3h3v1.5M4.5 4.5l.6 8.5h5.8l.6-8.5M6.8 7v3.5M9.2 7v3.5"/>',
  rss: '<path d="M3.5 8.5a4 4 0 0 1 4 4M3.5 4.5a8 8 0 0 1 8 8"/><circle cx="4" cy="12" r=".9" fill="currentColor" stroke="none"/>',
  labels: '<path d="M2.5 8.2V3.5a1 1 0 0 1 1-1h4.7l5.3 5.3a1 1 0 0 1 0 1.4l-4.3 4.3a1 1 0 0 1-1.4 0z"/><circle cx="5.6" cy="5.6" r=".9" fill="currentColor" stroke="none"/>',
  settings: '<circle cx="8" cy="8" r="2"/><circle cx="8" cy="8" r="4.6"/><path d="M8 1.8v1.6M8 12.6v1.6M1.8 8h1.6M12.6 8h1.6M3.6 3.6l1.15 1.15M11.25 11.25l1.15 1.15M3.6 12.4l1.15-1.15M11.25 4.75l1.15-1.15"/>',
  signout: '<path d="M6.5 2.5h-3v11h3M10 5l3 3-3 3M13 8H6.5"/>',
  x: '<path d="M4 4l8 8M12 4l-8 8"/>',
  list: '<path d="M5.5 4.5H13M5.5 8H13M5.5 11.5H13"/><path d="M3 4.5h.01M3 8h.01M3 11.5h.01"/>',
  down: '<path d="M8 2.5v8M5 7.5l3 3 3-3M3.5 13.5h9"/>',
  up: '<path d="M8 13.5v-8M5 8.5l3-3 3 3M3.5 2.5h9"/>',
  check: '<path d="M3 8.5l3.2 3.2L13 5"/>',
  clock: '<circle cx="8" cy="8" r="5.5"/><path d="M8 5v3.2l2 1.3"/>',
  bolt: '<path d="M9 2L4 9h3.5L7 14l5-7H8.5z"/>',
  alert: '<circle cx="8" cy="8" r="5.5"/><path d="M8 5v3.5M8 11h.01"/>',
  folder: '<path d="M2.5 12.5v-9h4l1.5 1.5h5.5v7.5z"/>',
  fold: '<path d="M4 6l4 4 4-4"/>',
  columns: '<path d="M2.5 3.5h11v9h-11zM6.2 3.5v9M9.8 3.5v9"/>',
  unfold: '<path d="M4 10l4-4 4 4"/>',
};
function icon(name) {
  const el = h('span', { class: 'ico', 'aria-hidden': 'true' });
  el.innerHTML = `<svg viewBox="0 0 16 16" width="16" height="16" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round">${ICONS[name]}</svg>`;
  return el;
}

// What the user sees, which is a little finer than the engine's states.
function statusOf(t) {
  const done = t.size_bytes > 0 && t.completed_bytes === t.size_bytes;
  if (t.state === 'paused' && done) return ['completed', 'Completed'];
  if (t.state === 'downloading' && !t.download_rate) return ['stalled', 'Stalled'];
  const names = {
    fetching_metadata: 'Fetching metadata', checking: 'Checking', downloading: 'Downloading',
    seeding: 'Seeding', queued: 'Queued', paused: 'Paused', moving: 'Moving', error: t.error || 'Error',
  };
  return [t.state, names[t.state] || t.state];
}

function toast(message, ok) {
  const el = h('div', { class: 'toast' + (ok ? ' ok' : '') }, h('span', { class: 'dot' }), h('span', {}, message));
  document.getElementById('toasts').append(el);
  setTimeout(() => el.remove(), ok ? 2500 : 6000);
}

async function rpc(method, params) {
  const res = await fetch('/api/rpc', {
    method: 'POST', headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ method, params: params || {} }),
  });
  if (res.status === 401) { showLogin(); throw new Error('Signed out'); }
  const body = await res.json();
  if (!body.ok) throw new Error(body.error);
  return body.result;
}
// For user actions: report failures instead of throwing.
async function act(method, params) {
  try { return await rpc(method, params); } catch (e) { toast(e.message); return null; }
}

function dialog(title, content, buttons, wide) {
  const dlg = h('dialog', { class: wide ? 'wide' : '' });
  const close = () => { dlg.close(); dlg.remove(); };
  const actions = h('div', { class: 'actions' }, buttons(close));
  const form = h('form', { method: 'dialog', onsubmit: (e) => e.preventDefault() },
    h('h2', {}, title), h('div', { class: 'content' }, content), actions);
  dlg.append(form);
  dlg.addEventListener('cancel', () => setTimeout(() => dlg.remove()));
  document.body.append(dlg);
  dlg.showModal();
  return dlg;
}

// ---------- sign in ----------

function showLogin() {
  clearInterval(state.timer);
  state.timer = null;
  document.querySelectorAll('dialog').forEach((d) => d.remove());
  const err = h('div', { class: 'err' });
  const pw = h('input', { class: 'field', type: 'password', placeholder: 'Password', autocomplete: 'current-password', 'aria-label': 'Password' });
  const go = h('button', { class: 'btn primary', type: 'submit' }, 'Sign in');
  // There is one account; naming it lets password managers file the password.
  const user = h('input', { type: 'text', name: 'username', autocomplete: 'username', value: 'ferrite', hidden: true });
  const form = h('form', { class: 'login', onsubmit: async (e) => {
    e.preventDefault();
    go.disabled = true;
    err.textContent = '';
    try {
      const res = await fetch('/api/login', { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ password: pw.value }) });
      if (res.ok) return showMain();
      err.textContent = res.status === 401 ? 'Wrong password.' : 'Could not sign in.';
    } catch { err.textContent = 'Ferrite is not reachable.'; }
    go.disabled = false;
    pw.select();
  } }, h('img', { src: '/logo.svg', alt: '' }), h('h1', {}, 'Ferrite'), user, pw, go, err);
  $app.replaceChildren(form);
  pw.focus();
}

// ---------- main view ----------

// A moment as the date and time it was here, as in the desktop app.
function stamp(at) {
  if (!at) return '';
  const d = new Date(at * 1000), p = (n) => String(n).padStart(2, '0');
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())} ${p(d.getHours())}:${p(d.getMinutes())}`;
}
// A length of time, in its two largest units.
function span(s) {
  if (!s) return '';
  const d = Math.floor(s / 86400), hh = Math.floor((s % 86400) / 3600), m = Math.floor((s % 3600) / 60);
  return d ? `${d}d ${hh}h` : hh ? `${hh}h ${m}m` : m ? `${m}m` : `${s}s`;
}
const ago = (at) => (at ? span(Math.max(1, Math.floor(Date.now() / 1000) - at)) + ' ago' : '');
const host = (url) => ((url || '').split('://')[1] || url || '').split(/[/?]/)[0].replace(/:\d+$/, '');
const left = (t) => Math.max(0, t.size_bytes - t.completed_bytes);

// Every column there is. `get` is what it sorts by, `text` what a cell
// says, `on` whether it shows until the user chooses otherwise.
const COLUMNS = [
  { key: 'queue', label: '#', menu: 'Place in the queue', cls: 'c-queue r', td: 'dim num', on: true, get: (t) => t.queue, text: (t) => String(t.queue) },
  { key: 'name', label: 'Name', cls: 'c-name', td: 'name', on: true, get: (t) => t.name.toLowerCase(), text: (t) => t.name },
  { key: 'category', label: 'Category', cls: 'c-cat', td: 'dim', on: true, get: (t) => t.category.toLowerCase(), text: (t) => t.category },
  { key: 'tags', label: 'Tags', cls: 'c-tags', td: 'dim', on: true, get: (t) => t.tags.join(', ').toLowerCase(), text: (t) => t.tags.join(', ') },
  { key: 'size', label: 'Size', cls: 'c-size r', td: 'num', on: true, get: (t) => t.size_bytes, text: (t) => (t.size_bytes ? bytes(t.size_bytes) : '') },
  { key: 'progress', label: 'Progress', cls: 'c-progress', on: true, get: (t) => t.progress },
  { key: 'status', label: 'Status', cls: 'c-status', on: true, get: (t) => statusOf(t)[1] },
  { key: 'down', label: 'Down', cls: 'c-down r', td: 'num', on: true, get: (t) => t.download_rate, text: (t) => rate(t.download_rate) },
  { key: 'up', label: 'Up', cls: 'c-up r', td: 'num', on: true, get: (t) => t.upload_rate, text: (t) => rate(t.upload_rate) },
  { key: 'peers', label: 'Peers', cls: 'c-peers r', td: 'num', on: true, get: (t) => t.peers, text: (t) => (t.peers ? `${t.peers} (${t.seeds})` : '') },
  { key: 'eta', label: 'ETA', cls: 'c-eta r', td: 'num', on: true, get: (t) => (t.eta_seconds == null ? Infinity : t.eta_seconds), text: (t) => eta(t.eta_seconds) },
  { key: 'ratio', label: 'Ratio', cls: 'c-ratio r', td: 'num dim', on: true, get: (t) => (t.size_bytes ? t.uploaded_bytes / t.size_bytes : 0), text: (t) => ratio(t) },
  { key: 'added', label: 'Added on', cls: 'c-more', td: 'num dim', get: (t) => t.added_on || 0, text: (t) => stamp(t.added_on) },
  { key: 'completed', label: 'Completed on', cls: 'c-more', td: 'num dim', get: (t) => t.completed_on || 0, text: (t) => stamp(t.completed_on) },
  { key: 'tracker', label: 'Tracker', cls: 'c-more c-clip', td: 'dim', get: (t) => host(t.tracker), text: (t) => host(t.tracker) },
  { key: 'uploaded', label: 'Uploaded', cls: 'c-more r', td: 'num dim', get: (t) => t.uploaded_bytes, text: (t) => (t.uploaded_bytes ? bytes(t.uploaded_bytes) : '') },
  { key: 'remaining', label: 'Remaining', cls: 'c-more r', td: 'num dim', get: left, text: (t) => (left(t) ? bytes(left(t)) : '') },
  { key: 'seeding', label: 'Seeding time', cls: 'c-more r', td: 'num dim', get: (t) => t.seeding_seconds || 0, text: (t) => span(t.seeding_seconds) },
  { key: 'down_limit', label: 'Down limit', cls: 'c-more r', td: 'num dim', get: (t) => t.download_limit, text: (t) => rate(t.download_limit * 1024) },
  { key: 'up_limit', label: 'Up limit', cls: 'c-more r', td: 'num dim', get: (t) => t.upload_limit, text: (t) => rate(t.upload_limit * 1024) },
  { key: 'activity', label: 'Last activity', cls: 'c-more r', td: 'num dim', get: (t) => t.last_activity || 0, text: (t) => ago(t.last_activity) },
  { key: 'save_path', label: 'Save path', cls: 'c-more c-clip', td: 'dim', get: (t) => t.save_path.toLowerCase(), text: (t) => t.save_path },
  { key: 'hash', label: 'Info hash', cls: 'c-more c-clip', td: 'num dim', get: (t) => t.hash, text: (t) => t.hash },
];
// Which of them show is each browser's own choice: screens differ.
const USUAL = COLUMNS.filter((c) => c.on).map((c) => c.key);
function loadColumns() {
  try {
    const keys = JSON.parse(localStorage.getItem('ferrite.columns'));
    if (Array.isArray(keys)) return keys.filter((k) => COLUMNS.some((c) => c.key === k));
  } catch { /* nothing stored, or private mode */ }
  return [...USUAL];
}
state.columns = loadColumns();
const shown = () => COLUMNS.filter((c) => c.key === 'name' || state.columns.includes(c.key));
function setColumns(keys) {
  state.columns = keys;
  try { localStorage.setItem('ferrite.columns', JSON.stringify(keys)); } catch { /* private mode */ }
  // Sorting by a column that is gone could not be undone.
  if (!shown().some((c) => c.key === state.sort.key)) state.sort = { key: 'queue', dir: 1 };
  for (const row of state.rows.values()) row.tr.remove();
  state.rows.clear();
  render();
}

// The menu that chooses the columns: a right-click on the header, or the
// button at its end where there is no right button to click.
let closeColumns = () => {};
function showColumns(x, y) {
  closeColumns();
  const box = (c) => h('input', { type: 'checkbox', checked: state.columns.includes(c.key),
    onchange: (e) => setColumns(COLUMNS.map((k) => k.key).filter((k) => (k === c.key ? e.target.checked : state.columns.includes(k)))) });
  const menu = h('div', { class: 'menu', role: 'group', 'aria-label': 'Columns' },
    COLUMNS.filter((c) => c.key !== 'name').map((c) => h('label', {}, box(c), c.menu || c.label)),
    h('button', { class: 'btn ghost', type: 'button', onclick: () => { closeColumns(); setColumns([...USUAL]); } }, 'Reset to the usual ones'));
  document.body.append(menu);
  menu.style.left = Math.max(8, Math.min(x, window.innerWidth - menu.offsetWidth - 8)) + 'px';
  menu.style.top = Math.max(8, Math.min(y, window.innerHeight - menu.offsetHeight - 8)) + 'px';
  const away = (e) => { if (!menu.contains(e.target)) closeColumns(); };
  const key = (e) => { if (e.key === 'Escape') closeColumns(); };
  closeColumns = () => {
    menu.remove();
    document.removeEventListener('pointerdown', away, true);
    document.removeEventListener('keydown', key);
    closeColumns = () => {};
  };
  document.addEventListener('pointerdown', away, true);
  document.addEventListener('keydown', key);
}

// The same status filters as the desktop app's sidebar, plus the queue.
const FILTERS = [
  ['all', 'All', () => true, 'list'],
  ['downloading', 'Downloading', (t) => ['downloading', 'fetching_metadata', 'checking', 'moving'].includes(t.state), 'down'],
  ['seeding', 'Seeding', (t) => t.state === 'seeding', 'up'],
  ['completed', 'Completed', (t) => t.size_bytes > 0 && t.completed_bytes === t.size_bytes, 'check'],
  ['queued', 'Queued', (t) => t.state === 'queued', 'clock'],
  ['paused', 'Paused', (t) => t.state === 'paused', 'pause'],
  ['active', 'Active', (t) => t.download_rate > 0 || t.upload_rate > 0, 'bolt'],
  ['error', 'Errored', (t) => t.state === 'error', 'alert'],
];

let ui = {};

function showMain() {
  const tool = (icon, label, onclick, extra) =>
    h('button', { class: 'btn ' + (extra || ''), type: 'button', title: label, 'aria-label': label, onclick }, window.icon(icon), h('span', { class: 'label' }, label));
  ui = {
    resume: tool('play', 'Resume', () => onSelected('torrents.resume')),
    pause: tool('pause', 'Pause', () => onSelected('torrents.pause')),
    files: tool('details', 'Details', () => showDetails()),
    top: tool('top', 'Move to top', () => moveSelected('top'), 'ghost compact queue'),
    bottom: tool('bottom', 'Move to bottom', () => moveSelected('bottom'), 'ghost compact queue'),
    remove: tool('remove', 'Remove', () => showRemove(), 'danger'),
    filters: h('div', { class: 'filters' }),
    side: h('nav', { class: 'side', 'aria-label': 'Filters' }),
    pane: makePane(),
    head: h('tr', { oncontextmenu: (e) => { e.preventDefault(); showColumns(e.clientX, e.clientY); } }),
    body: h('tbody'),
    empty: h('div', { class: 'empty' }),
    foot: h('footer'),
  };
  const search = h('input', { id: 'search', class: 'field', type: 'search', placeholder: 'Filter by name', 'aria-label': 'Filter by name',
    oninput: (e) => { state.search = e.target.value.toLowerCase(); render(); } });
  const header = h('header', {},
    h('div', { class: 'brand' }, h('img', { src: '/logo.svg', alt: '' }), h('span', {}, 'Ferrite')),
    tool('add', 'Add', () => showAdd(), 'primary'),
    h('div', { class: 'sep' }), ui.resume, ui.pause, ui.files, ui.top, ui.bottom, ui.remove,
    h('div', { class: 'spacer' }), search,
    tool('rss', 'RSS', () => showFeeds(), 'ghost nav'),
    tool('labels', 'Labels', () => showLabels(), 'ghost nav'),
    tool('settings', 'Settings', () => showSettings(), 'ghost nav'),
    tool('signout', 'Sign out', async () => { await fetch('/api/logout', { method: 'POST' }); showLogin(); }, 'ghost compact'));
  const table = h('table', {}, h('thead', {}, ui.head), ui.body);
  const list = h('div', { class: 'list', onclick: (e) => { if (e.target === list || e.target === ui.empty) select(null); } }, table, ui.empty);
  // Wide windows get the sidebar; narrow ones the row of chips instead.
  $app.replaceChildren(header, h('div', { class: 'body' }, ui.side, h('div', { class: 'main' }, ui.filters, list, ui.pane.el)), ui.foot);
  state.rows.clear();

  // Dropping .torrent files anywhere opens the add dialog with them.
  $app.ondragover = (e) => e.preventDefault();
  $app.ondrop = (e) => { e.preventDefault(); if (e.dataTransfer.files.length) showAdd([...e.dataTransfer.files]); };

  refresh();
  clearInterval(state.timer);
  state.timer = setInterval(refresh, 1000);
}

async function refresh() {
  if (document.hidden) return;
  try {
    const [torrents, status] = await Promise.all([rpc('torrents.list'), rpc('status')]);
    torrents.forEach((t, i) => { t.queue = i + 1; });
    state.torrents = torrents;
    state.status = status;
    // Ferrite was updated under this page: load the new interface, unless
    // that would throw away something being filled in.
    if (state.version && state.version !== status.version && !document.querySelector('dialog[open]')) return location.reload();
    state.version = state.version || status.version;
    const known = new Set(torrents.map((t) => t.hash));
    for (const hash of state.selected) if (!known.has(hash)) state.selected.delete(hash);
    render();
  } catch (e) {
    if (e.message !== 'Signed out') ui.foot.replaceChildren('Lost contact with Ferrite. Retrying…');
  }
}

// The category and tag picked in the filter bar ('' = those without one).
function labelled(t) {
  return (state.category == null || t.category === state.category)
    && (state.tag == null || (state.tag === '' ? !t.tags.length : t.tags.includes(state.tag)));
}

// A drop-down over the labels in use, shown only when there are any.
function labelFilter(what, none, values, current, pick) {
  if (!values.length && current == null) return null;
  const options = [h('option', { value: '*', selected: current == null }, what), h('option', { value: '', selected: current === '' }, none),
    ...values.map((v) => h('option', { value: v, selected: v === current }, v))];
  return h('select', { class: 'field pick', 'aria-label': what, onchange: (e) => pick(e.target.value === '*' ? null : e.target.value) }, options);
}

function visible() {
  const pass = FILTERS.find((f) => f[0] === state.filter)[2];
  const col = COLUMNS.find((c) => c.key === state.sort.key);
  return state.torrents
    .filter((t) => pass(t) && labelled(t) && (!state.search || t.name.toLowerCase().includes(state.search)))
    .sort((a, b) => {
      const [x, y] = [col.get(a), col.get(b)];
      return (x < y ? -1 : x > y ? 1 : a.queue - b.queue) * state.sort.dir;
    });
}

// The sidebar: status, then the categories and tags in use. A label that
// is already chosen goes back to "all" when it is pressed again.
function renderSide(categories, tags) {
  // Drawn again only when something in it changed: a button replaced under
  // the pointer loses its click.
  const key = JSON.stringify([state.filter, state.category, state.tag, state.torrents.map((t) => [t.state, t.category, t.tags, t.size_bytes === t.completed_bytes, t.download_rate > 0 || t.upload_rate > 0])]);
  if (key === ui.sideKey) return;
  ui.sideKey = key;
  const row = (ico, label, count, on, pick) =>
    h('button', { class: 'row' + (on ? ' on' : ''), type: 'button', 'aria-pressed': String(on), title: label, onclick: () => { pick(); render(); } },
      icon(ico), h('span', { class: 'name' }, label), h('b', {}, String(count)));
  const count = (pass) => state.torrents.filter(pass).length;
  const rows = [h('h2', {}, 'Status'),
    ...FILTERS.map(([id, label, pass, ico]) => row(ico, label, count(pass), state.filter === id, () => { state.filter = id; }))];
  if (categories.length) {
    rows.push(h('h2', {}, 'Categories'),
      ...[...categories, ''].map((c) => row('folder', c || 'Uncategorized', count((t) => (t.category || '') === c), state.category === c,
        () => { state.category = state.category === c ? null : c; })));
  }
  if (tags.length) {
    rows.push(h('h2', {}, 'Tags'),
      ...tags.map((g) => row('labels', g, count((t) => t.tags.includes(g)), state.tag === g, () => { state.tag = state.tag === g ? null : g; })),
      row('labels', 'Untagged', count((t) => !t.tags.length), state.tag === '', () => { state.tag = state.tag === '' ? null : ''; }));
  }
  ui.side.replaceChildren(...rows);
}

function render() {
  const categories = [...new Set(state.torrents.map((t) => t.category).filter(Boolean))].sort();
  const tags = [...new Set(state.torrents.flatMap((t) => t.tags))].sort();
  renderSide(categories, tags);
  // The list is drawn every second. A drop-down that is replaced while it
  // is open closes, so the row is only built again when it would differ.
  const counts = FILTERS.map(([, , pass]) => state.torrents.filter(pass).length);
  const filtersKey = JSON.stringify([state.filter, counts, categories, tags, state.category, state.tag]);
  if (filtersKey !== ui.filtersKey) {
    ui.filtersKey = filtersKey;
    ui.filters.replaceChildren(...[...FILTERS.map(([id, label], i) =>
      h('button', { class: 'chip' + (state.filter === id ? ' on' : ''), type: 'button', onclick: () => { state.filter = id; render(); } },
        label, h('b', {}, String(counts[i])))),
      h('span', { class: 'spacer' }),
      labelFilter('All categories', 'No category', categories, state.category, (v) => { state.category = v; render(); }),
      labelFilter('All tags', 'No tags', tags, state.tag, (v) => { state.tag = v; render(); })].filter(Boolean));
  }

  renderPane();

  // Built again only when it would differ: a header replaced under the
  // pointer loses its click.
  const headKey = JSON.stringify([state.sort, state.columns]);
  if (headKey !== ui.headKey) {
    ui.headKey = headKey;
    ui.head.replaceChildren(...shown().map((c) =>
      h('th', { class: c.cls, onclick: () => {
        state.sort = { key: c.key, dir: state.sort.key === c.key ? -state.sort.dir : 1 };
        render();
      } }, c.label, state.sort.key === c.key ? h('span', { class: 'arrow' }, state.sort.dir > 0 ? '▲' : '▼') : null)),
      h('th', { class: 'c-pick' }, h('button', { type: 'button', title: 'Choose columns', 'aria-label': 'Choose columns',
        onclick: (e) => { e.stopPropagation(); const r = e.currentTarget.getBoundingClientRect(); showColumns(r.right, r.bottom + 4); } }, icon('columns'))));
  }

  const list = visible();
  const keep = new Set(list.map((t) => t.hash));
  for (const [hash, row] of state.rows) if (!keep.has(hash)) { row.tr.remove(); state.rows.delete(hash); }
  list.forEach((t, i) => {
    let row = state.rows.get(t.hash);
    if (!row) { row = makeRow(t.hash); state.rows.set(t.hash, row); }
    updateRow(row, t);
    if (ui.body.children[i] !== row.tr) ui.body.insertBefore(row.tr, ui.body.children[i] || null);
  });

  ui.empty.hidden = list.length > 0;
  if (!list.length) {
    ui.empty.replaceChildren(...(state.torrents.length
      ? [h('b', {}, 'Nothing matches'), 'Try another filter.']
      : [h('b', {}, 'No torrents yet'), 'Press Add, or drop .torrent files anywhere on this page.']));
  }

  const any = state.selected.size > 0;
  for (const b of [ui.resume, ui.pause, ui.top, ui.bottom, ui.remove]) b.disabled = !any;
  ui.files.disabled = state.selected.size !== 1;

  const s = state.status;
  if (s) {
    const fwd = { mapped: `forwarded (${s.port_forwarding.method})`, searching: 'looking for router…', failed: 'not forwarded', off: null }[s.port_forwarding.state];
    ui.foot.replaceChildren(...[
      h('span', { class: 'rate down' }, rate(s.download_rate) || '0 B/s'),
      h('span', { class: 'rate up' }, rate(s.upload_rate) || '0 B/s'),
      h('span', {}, `${s.torrents} torrent${s.torrents === 1 ? '' : 's'}`),
      h('span', {}, `${s.connections} connections`),
      h('span', {}, s.dht_nodes == null ? 'DHT off' : `DHT ${s.dht_nodes} nodes`),
      h('span', { title: s.port_forwarding.error || '' }, `Port ${s.listen_port}` + (fwd ? ` · ${fwd}` : '')),
      s.ip_filter.ranges || s.ip_filter.error
        ? h('span', { class: s.ip_filter.error ? 'warn' : '', title: s.ip_filter.error || `${s.ip_filter.refused} connections refused` },
          `IP filter ${s.ip_filter.ranges} range${s.ip_filter.ranges === 1 ? '' : 's'}`)
        : null,
      h('span', { class: 'spacer' }),
      h('button', { class: 'alt' + (s.alt_limits ? ' on' : ''), type: 'button', 'aria-pressed': String(s.alt_limits),
        title: 'Alternative speed limits. Set them, and a schedule, under Settings.',
        onclick: async () => { if (await act('settings.set', { key: 'speed.use_alt_limits', value: !s.alt_limits })) refresh(); } },
        s.alt_limits ? 'Alternative limits on' : 'Alternative limits'),
      h('span', {}, 'Ferrite ' + s.version)].filter(Boolean));
  }
}

// ---------- details pane ----------
//
// Under the list, for the one torrent that is selected: what it is doing,
// what its trackers said, who it is connected to, and its files. Changing
// a torrent's settings stays in the Details dialog.

const PANE_TABS = [['general', 'General'], ['trackers', 'Trackers'], ['peers', 'Peers'], ['files', 'Files']];
const stored = (key, fallback) => { try { return localStorage.getItem('ferrite.pane.' + key) ?? fallback; } catch { return fallback; } };
const store = (key, value) => { try { localStorage.setItem('ferrite.pane.' + key, String(value)); } catch { /* private mode */ } };
const pane = {
  tab: PANE_TABS.some(([id]) => id === stored('tab', '')) ? stored('tab', '') : 'general',
  open: stored('open', '1') !== '0',
  height: Math.min(Math.max(Number(stored('height', 260)) || 260, 140), 700),
  turn: 0,
};
// Room for a pane at all: not on a phone.
const paneFits = () => window.matchMedia('(min-width: 900px) and (min-height: 520px)').matches;

function makePane() {
  const body = h('div', { class: 'pane-body' });
  const tabs = PANE_TABS.map(([id, label]) => h('button', { class: 'tab', type: 'button', role: 'tab',
    onclick: () => { pane.tab = id; pane.open = true; store('tab', id); store('open', 1); renderPane(); } }, label));
  const fold = h('button', { class: 'btn ghost compact', type: 'button',
    onclick: () => { pane.open = !pane.open; store('open', pane.open ? 1 : 0); renderPane(); } });
  const title = h('span', { class: 'pane-title' });
  const grip = h('div', { class: 'grip', role: 'separator', 'aria-orientation': 'horizontal', 'aria-label': 'Resize the details' });
  const el = h('section', { class: 'pane', hidden: true, 'aria-label': 'Details of the selected torrent' },
    grip, h('div', { class: 'pane-head', role: 'tablist' }, tabs, title, h('span', { class: 'spacer' }), fold), body);
  grip.onpointerdown = (e) => {
    if (!pane.open) return;
    grip.setPointerCapture(e.pointerId);
    const [from, start] = [e.clientY, pane.height];
    grip.onpointermove = (m) => {
      pane.height = Math.round(Math.min(Math.max(start + from - m.clientY, 140), window.innerHeight * 0.65));
      el.style.height = pane.height + 'px';
    };
    grip.onpointerup = () => { grip.onpointermove = grip.onpointerup = null; store('height', pane.height); };
  };
  return { el, body, tabs, fold, title, shape: '' };
}

// One table of the pane. A cell is text, or { bar, text } for progress, or
// { check, change } for a tick box. Drawn once and then updated in place,
// so a tick box is never replaced under the pointer.
function paneTable(shape, columns, rows, empty) {
  const p = ui.pane;
  if (!rows.length) { p.shape = ''; p.body.replaceChildren(h('div', { class: 'pane-empty' }, empty)); return; }
  shape += ':' + rows.length;
  if (p.shape !== shape) {
    p.shape = shape;
    p.body.replaceChildren(h('table', { class: 'ptable' },
      h('thead', {}, h('tr', {}, columns.map(([label, cls]) => h('th', { class: cls || '' }, label)))),
      h('tbody', {}, rows.map((row) => h('tr', {}, row.map((cell, i) => {
        const td = h('td', { class: columns[i][1] || '' });
        if (cell && cell.bar != null) td.append(h('span', { class: 'cellbar' }, h('span', { class: 'bar' }, h('i')), h('span', { class: 'num' })));
        else if (cell && cell.check != null) td.append(h('input', { type: 'checkbox', 'aria-label': 'Download this file' }));
        return td;
      }))))));
  }
  const trs = p.body.querySelectorAll('tbody tr');
  rows.forEach((row, r) => row.forEach((cell, c) => {
    const td = trs[r].children[c];
    if (cell && cell.bar != null) {
      td.querySelector('i').style.width = (cell.bar * 100).toFixed(1) + '%';
      td.querySelector('.num').textContent = cell.text;
    } else if (cell && cell.check != null) {
      const box = td.firstChild;
      box.checked = cell.check;
      box.onchange = () => cell.change(box.checked);
    } else {
      const text = cell == null ? '' : String(cell);
      if (td.textContent !== text) { td.textContent = text; td.title = text.length > 28 ? text : ''; }
      td.classList.toggle('bad', !!(cell && cell.bad));
    }
  }));
}

const clock = (at) => (at ? new Date(at * 1000).toLocaleTimeString([], { hour: '2-digit', minute: '2-digit', second: '2-digit' }) : '');
const percent = (x) => (x * 100).toFixed(1) + '%';
const bad = (text) => Object.assign(new String(text), { bad: true });

async function renderPane() {
  const p = ui.pane;
  const t = state.selected.size === 1 && paneFits() ? state.torrents.find((x) => state.selected.has(x.hash)) : null;
  p.el.hidden = !t;
  if (!t) { p.shape = ''; return; }
  p.el.style.height = pane.open ? pane.height + 'px' : '';
  p.el.classList.toggle('folded', !pane.open);
  p.tabs.forEach((b, i) => { const on = pane.open && PANE_TABS[i][0] === pane.tab; b.classList.toggle('on', on); b.setAttribute('aria-selected', String(on)); });
  p.fold.replaceChildren(icon(pane.open ? 'fold' : 'unfold'));
  p.fold.title = pane.open ? 'Hide the details' : 'Show the details';
  p.fold.setAttribute('aria-label', p.fold.title);
  p.title.textContent = t.name;
  if (!pane.open) { p.shape = ''; p.body.replaceChildren(); return; }

  const turn = ++pane.turn;
  // Only the newest answer is drawn: the selection may have moved on.
  const ask = async (method) => { try { const got = await rpc(method, { hash: t.hash }); return turn === pane.turn ? got : null; } catch { return null; } };
  const shape = t.hash + ':' + pane.tab;
  if (pane.tab === 'general') {
    const done = t.size_bytes > 0 && t.completed_bytes === t.size_bytes;
    const items = [
      ['Status', statusOf(t)[1]], ['Progress', percent(t.progress)],
      ['Size', done ? bytes(t.size_bytes) : `${bytes(t.completed_bytes)} of ${bytes(t.size_bytes)}`],
      ['Downloaded', bytes(t.downloaded_bytes)], ['Uploaded', bytes(t.uploaded_bytes)], ['Ratio', ratio(t) || '0.00'],
      ['Download speed', rate(t.download_rate) || '0 B/s'], ['Upload speed', rate(t.upload_rate) || '0 B/s'],
      ['Time left', t.eta_seconds != null ? eta(t.eta_seconds) : '–'],
      ['Peers', `${t.peers} connected, ${t.seeds} of them seeds`],
      ['Category', t.category || '–'], ['Tags', t.tags.join(', ') || '–'],
      ['Save path', t.save_path], t.download_path ? ['Downloading in', t.download_path] : null,
      ['Info-hash', t.hash],
    ].filter(Boolean);
    if (p.shape !== shape + ':' + items.length) {
      p.shape = shape + ':' + items.length;
      p.body.replaceChildren(h('dl', { class: 'facts' }, items.map(([k]) => h('div', {}, h('dt', {}, k), h('dd')))));
    }
    p.body.querySelectorAll('dd').forEach((dd, i) => { if (dd.textContent !== items[i][1]) dd.textContent = items[i][1]; });
  } else if (pane.tab === 'trackers') {
    const got = await ask('torrents.get');
    if (!got) return;
    paneTable(shape, [['Tracker'], ['Status'], ['Peers', 'r'], ['Seeds', 'r'], ['Downloading', 'r'], ['Last announce', 'r'], ['Next announce', 'r']],
      (got.trackers || []).map((k) => [k.url,
        k.state === 'error' ? bad(k.error || 'Error') : k.state === 'working' ? 'Working' : 'Not asked yet',
        k.state === 'working' ? k.peers : '', k.seeders ?? '', k.leechers ?? '', clock(k.last_announce), clock(k.next_announce)]),
      t.state === 'fetching_metadata' ? 'The trackers are listed once the metadata has been fetched.' : 'This torrent has no trackers. Peers come from the DHT and peer exchange.');
  } else if (pane.tab === 'peers') {
    const got = await ask('torrents.peers');
    if (!got) return;
    paneTable(shape, [['Address'], ['Client'], ['Progress'], ['Down', 'r'], ['Up', 'r'], ['Downloaded', 'r'], ['Uploaded', 'r'], ['Connection']],
      got.map((k) => [k.address, k.client, { bar: k.progress, text: percent(k.progress) }, rate(k.download_rate), rate(k.upload_rate),
        k.downloaded_bytes ? bytes(k.downloaded_bytes) : '', k.uploaded_bytes ? bytes(k.uploaded_bytes) : '',
        (k.outgoing ? 'Outgoing' : 'Incoming') + (k.encrypted ? ', encrypted' : '')]),
      'Not connected to any peers.');
  } else {
    const got = await ask('torrents.files');
    if (!got) return;
    const parts = got.map((f) => f.path.split(/[\\/]/));
    const cut = parts.length && parts.every((x) => x.length > 1 && x[0] === parts[0][0]) ? parts[0][0].length + 1 : 0;
    const choose = async (index, on) => {
      const skip = got.filter((f) => (f.index === index ? !on : !f.download)).map((f) => f.index);
      await act('torrents.select_files', { hash: t.hash, skip });
      refresh();
    };
    paneTable(shape, [['', 'tick'], ['File'], ['Size', 'r'], ['Progress']],
      got.map((f) => [{ check: f.download, change: (on) => choose(f.index, on) }, f.path.slice(cut), bytes(f.size_bytes),
        { bar: f.size_bytes ? f.completed_bytes / f.size_bytes : 1, text: percent(f.size_bytes ? f.completed_bytes / f.size_bytes : 1) }]),
      'The file list is known once the metadata has been fetched.');
  }
}

function makeRow(hash) {
  const row = { hash, cells: [] };
  const tds = shown().map((c) => {
    if (c.key === 'progress') {
      row.fill = h('i');
      row.pct = h('span', { class: 'pct num' });
      row.bar = h('div', { class: 'bar' }, row.fill);
      return h('td', { class: c.cls }, h('div', { class: 'prog' }, row.bar, row.pct));
    }
    if (c.key === 'status') {
      row.st = h('span', { class: 'st' });
      return h('td', { class: c.cls }, row.st);
    }
    const td = h('td', { class: c.cls + ' ' + (c.td || '') });
    row.cells.push([td, c]);
    return td;
  });
  row.tr = h('tr', { onclick: (e) => select(hash, e), ondblclick: () => { select(hash); showDetails(); } }, tds, h('td', { class: 'c-pick' }));
  return row;
}

function updateRow(row, t) {
  const set = (el, text) => { if (el.textContent !== text) el.textContent = text; };
  const [cls, label] = statusOf(t);
  for (const [td, c] of row.cells) {
    const text = c.text(t);
    set(td, text);
    // Whatever may be cut short can be read in full by pointing at it.
    if (c.key === 'name' || c.cls.includes('c-clip')) td.title = text;
  }
  if (row.fill) {
    row.fill.style.width = (t.progress * 100).toFixed(1) + '%';
    set(row.pct, (Math.floor(t.progress * 1000) / 10).toFixed(1) + '%');
    row.bar.className = 'bar s-' + cls;
  }
  if (row.st) {
    row.st.className = 'st s-' + cls;
    set(row.st, label);
    row.st.title = label;
  }
  row.tr.classList.toggle('sel', state.selected.has(t.hash));
}

function select(hash, e) {
  const order = visible().map((t) => t.hash);
  if (hash == null) state.selected.clear();
  else if (e && e.shiftKey && state.anchor) {
    const [a, b] = [order.indexOf(state.anchor), order.indexOf(hash)].sort((x, y) => x - y);
    state.selected = new Set(order.slice(Math.max(a, 0), b + 1));
  } else if (e && (e.ctrlKey || e.metaKey)) {
    state.selected.has(hash) ? state.selected.delete(hash) : state.selected.add(hash);
    state.anchor = hash;
  } else { state.selected = new Set([hash]); state.anchor = hash; }
  render();
}

async function onSelected(method) {
  if (await act(method, { hashes: [...state.selected] })) refresh();
}

async function moveSelected(to) {
  // Keep a multi-selection in its current order.
  let picked = state.torrents.filter((t) => state.selected.has(t.hash)).map((t) => t.hash);
  if (to === 'top') picked = picked.reverse();
  for (const hash of picked) if (!(await act('torrents.queue', { hash, to }))) break;
  refresh();
}

document.addEventListener('keydown', (e) => {
  if (!state.timer || document.querySelector('dialog[open]') || e.target.matches('input, textarea, select')) return;
  if (e.key === 'Delete' && state.selected.size) showRemove();
  else if (e.key === 'Escape') select(null);
  else if (e.key === 'Enter' && state.selected.size === 1 && !e.target.closest('button, a, [role=button]')) showDetails();
  else if (['ArrowDown', 'ArrowUp', 'Home', 'End'].includes(e.key)) {
    const order = visible().map((t) => t.hash);
    if (!order.length) return;
    e.preventDefault();
    const down = e.key === 'ArrowDown', last = order.length - 1;
    const picked = order.map((hash, i) => (state.selected.has(hash) ? i : -1)).filter((i) => i >= 0);
    const at = picked.length ? (down ? picked[picked.length - 1] : picked[0]) : -1;
    const to = e.key === 'Home' ? 0 : e.key === 'End' ? last : at < 0 ? (down ? 0 : last) : Math.max(0, Math.min(last, at + (down ? 1 : -1)));
    select(order[to]);
    state.rows.get(order[to])?.tr.scrollIntoView({ block: 'nearest' });
  }
  else if (e.key === 'a' && (e.ctrlKey || e.metaKey)) {
    e.preventDefault();
    state.selected = new Set(visible().map((t) => t.hash));
    render();
  }
});

// ---------- dialogs ----------

function fileList(files, checked) {
  const boxes = files.map((f) => h('input', { type: 'checkbox', checked: checked(f) }));
  // The folder every file is in is the torrent's name, shown above already.
  const parts = files.map((f) => f.path.split(/[\\/]/));
  const cut = parts.length && parts.every((p) => p.length > 1 && p[0] === parts[0][0]) ? parts[0][0].length + 1 : 0;
  const total = h('span', { class: 'caption' });
  const update = () => {
    const picked = files.filter((_, i) => boxes[i].checked);
    total.textContent = `${picked.length} of ${files.length} files, ${bytes(picked.reduce((n, f) => n + f.size_bytes, 0))}`;
  };
  const all = (on) => () => { boxes.forEach((b) => { b.checked = on; }); update(); };
  boxes.forEach((b) => b.addEventListener('change', update));
  update();
  const el = h('div', { class: 'col' },
    h('div', { class: 'filetools' }, total, h('span', { class: 'spacer' }),
      h('button', { class: 'btn ghost', type: 'button', onclick: all(true) }, 'All'),
      h('button', { class: 'btn ghost', type: 'button', onclick: all(false) }, 'None')),
    h('div', { class: 'files' }, files.map((f, i) =>
      h('label', {}, boxes[i], h('span', { class: 'path', title: f.path }, f.path.slice(cut)), h('span', { class: 'dim num' }, bytes(f.size_bytes))))));
  return { el, skipped: () => files.filter((_, i) => !boxes[i].checked).map((f) => f.index) };
}

// A text field that suggests the existing categories.
function categoryField(value) {
  const list = h('datalist', { id: 'categories' });
  rpc('categories.list').then((all) => list.replaceChildren(...all.map((c) => h('option', { value: c.name })))).catch(() => {});
  const input = h('input', { class: 'field', type: 'text', list: 'categories', value: value || '', placeholder: 'None', autocomplete: 'off' });
  return { input, el: h('label', { class: 'col' }, h('span', {}, 'Category'), input, list) };
}

function readBase64(file) {
  return new Promise((resolve, reject) => {
    const r = new FileReader();
    r.onload = () => resolve(String(r.result).split(',')[1] || '');
    r.onerror = () => reject(new Error(`Could not read ${file.name}`));
    r.readAsDataURL(file);
  });
}

async function showAdd(dropped) {
  let picked = [];        // [{ name, data }]
  let chooser = null;     // file list, when exactly one torrent is picked
  const magnets = h('textarea', { class: 'field', rows: '3', placeholder: 'magnet:?xt=urn:btih:…  (one per line)', 'aria-label': 'Magnet links' });
  const input = h('input', { type: 'file', accept: '.torrent,application/x-bittorrent', multiple: true, hidden: true });
  const drop = h('div', { class: 'drop', role: 'button', tabindex: '0' }, 'Choose .torrent files, or drop them here');
  const preview = h('div', { class: 'col' });
  const save = h('input', { class: 'field', type: 'text', placeholder: 'Default save path' });
  const paused = h('input', { type: 'checkbox' });
  const category = categoryField('');
  const tags = h('input', { class: 'field', type: 'text', placeholder: 'None', autocomplete: 'off' });
  rpc('settings.list').then((list) => {
    const get = (key) => (list.find((s) => s.key === key) || {}).value;
    save.placeholder = get('downloads.save_path') || save.placeholder;
    paused.checked = get('downloads.start_paused') === 'true';
  }).catch(() => {});

  const take = async (files) => {
    try {
      picked = await Promise.all(files.map(async (f) => ({ name: f.name, data: await readBase64(f) })));
      chooser = null;
      drop.textContent = picked.length === 1 ? picked[0].name : `${picked.length} torrent files`;
      preview.replaceChildren();
      if (picked.length === 1) {
        const info = await rpc('torrents.inspect', { data_base64: picked[0].data });
        drop.textContent = `${info.name} · ${bytes(info.size_bytes)}`;
        if (info.files.length > 1) { chooser = fileList(info.files, () => true); preview.replaceChildren(chooser.el); }
      }
    } catch (e) { picked = []; drop.textContent = 'Choose .torrent files, or drop them here'; toast(e.message); }
  };
  drop.onclick = () => input.click();
  drop.onkeydown = (e) => { if (e.key === 'Enter' || e.key === ' ') input.click(); };
  input.onchange = () => take([...input.files]);
  drop.ondragover = (e) => { e.preventDefault(); drop.classList.add('over'); };
  drop.ondragleave = () => drop.classList.remove('over');
  drop.ondrop = (e) => { e.preventDefault(); e.stopPropagation(); drop.classList.remove('over'); take([...e.dataTransfer.files]); };
  if (dropped) take(dropped);

  dialog('Add torrents', [
    h('label', { class: 'col' }, h('span', {}, 'Magnet links'), magnets),
    drop, input, preview,
    h('label', { class: 'col' }, h('span', {}, 'Save to (a folder on the machine Ferrite runs on)'), save),
    h('div', { class: 'pair' }, category.el, h('label', { class: 'col' }, h('span', {}, 'Tags (comma-separated)'), tags)),
    h('label', { class: 'row' }, paused, 'Add paused'),
  ], (close) => [
    h('button', { class: 'btn', type: 'button', onclick: close }, 'Cancel'),
    h('button', { class: 'btn primary', type: 'submit', onclick: async (e) => {
      const common = { save_path: save.value.trim(), paused: paused.checked, category: category.input.value.trim(), tags: tags.value };
      const jobs = [
        ...magnets.value.split('\n').map((l) => l.trim()).filter(Boolean).map((source) => ({ source, ...common })),
        ...picked.map((p) => ({ data_base64: p.data, skip: chooser ? chooser.skipped() : [], ...common })),
      ];
      if (!jobs.length) return toast('Paste a magnet link or choose a .torrent file.');
      e.target.disabled = true;
      let added = 0;
      for (const job of jobs) if (await act('torrents.add', job)) added++;
      if (added) toast(`Added ${added} torrent${added === 1 ? '' : 's'}`, true);
      if (added === jobs.length) close(); else e.target.disabled = false;
      refresh();
    } }, 'Add'),
  ]);
  if (!dropped) magnets.focus();
}

function showRemove() {
  const targets = state.torrents.filter((t) => state.selected.has(t.hash));
  if (!targets.length) return;
  const del = h('input', { type: 'checkbox' });
  dialog(targets.length === 1 ? 'Remove torrent?' : `Remove ${targets.length} torrents?`, [
    h('div', {}, targets.length === 1 ? targets[0].name : targets.slice(0, 6).map((t) => h('div', {}, t.name))),
    targets.length > 6 ? h('div', { class: 'dim' }, `…and ${targets.length - 6} more`) : null,
    h('label', { class: 'row' }, del, 'Also delete the downloaded files'),
  ], (close) => [
    h('button', { class: 'btn', type: 'button', onclick: close }, 'Cancel'),
    h('button', { class: 'btn destructive', type: 'submit', onclick: async () => {
      for (const t of targets) await act('torrents.remove', { hash: t.hash, delete_files: del.checked });
      state.selected.clear();
      close();
      refresh();
    } }, 'Remove'),
  ]);
}

async function showDetails() {
  const t = state.torrents.find((x) => state.selected.has(x.hash));
  if (!t) return;
  const files = (await act('torrents.files', { hash: t.hash })) || [];
  // What each tracker said last: the place to look when nobody connects.
  const asked = ((await act('torrents.get', { hash: t.hash })) || {}).trackers || [];
  const ago = (at) => { const s = Math.max(0, Math.round(Date.now() / 1000 - at)); return s < 90 ? `${s} s ago` : s < 5400 ? `${Math.round(s / 60)} min ago` : `${Math.round(s / 3600)} h ago`; };
  const said = (k) => k.state === 'error' ? k.error
    : k.state === 'working' ? `${k.peers} peers${k.seeders == null ? '' : `, ${k.seeders} seeds and ${k.leechers ?? 0} downloading in the swarm`}`
    : 'Not asked yet';
  const trackers = asked.length ? h('div', { class: 'col' }, h('span', {}, 'Trackers'),
    h('div', { class: 'trackers' }, asked.map((k) => [
      h('span', { class: 'path', title: k.url }, k.url),
      h('span', { class: k.state === 'error' ? 'bad' : k.state === 'working' ? '' : 'dim' }, said(k)),
      h('span', { class: 'dim num' }, k.last_announce ? ago(k.last_announce) : '')]))) : null;
  const chooser = files.length ? fileList(files, (f) => f.download) : null;
  const row = (k, v) => [h('dt', {}, k), h('dd', {}, v)];
  const category = categoryField(t.category);
  category.input.onchange = async () => {
    if (await act('torrents.set_category', { hash: t.hash, category: category.input.value.trim() })) refresh();
  };
  // One field of the torrent's own settings; saved when it changes.
  const option = (label, value, placeholder, save) => {
    const input = h('input', { class: 'field', type: 'text', value, placeholder, autocomplete: 'off' });
    input.onchange = async () => { if (await save(input.value.trim())) refresh(); };
    return h('label', { class: 'col' }, h('span', {}, label), input);
  };
  const share = (v) => (v == null ? '' : v < 0 ? 'none' : String(v));
  // '' follows the category and the settings, 'none' lifts the limit.
  const shareValue = (text) => (text === '' ? 'default' : text.toLowerCase() === 'none' ? 'none' : Number(text.replace(',', '.')));
  const limits = (params) => act('torrents.set_limits', { hash: t.hash, ...params });
  const location = h('input', { class: 'field', type: 'text', value: t.save_path, autocomplete: 'off', 'aria-label': 'Save path' });
  const move = h('button', { class: 'btn', type: 'button', onclick: async () => {
    if (await act('torrents.set_location', { hash: t.hash, path: location.value.trim() })) { toast('Moving the files', true); refresh(); }
  } }, 'Move');
  // Seeding the same data for another torrent of the release.
  const done = t.size_bytes > 0 && t.completed_bytes === t.size_bytes && !t.download_path;
  const source = t.cross_seed_of && state.torrents.find((x) => x.hash === t.cross_seed_of);
  const pick = h('input', { type: 'file', accept: '.torrent,application/x-bittorrent', hidden: true });
  pick.onchange = async () => {
    if (!pick.files.length) return;
    try {
      const added = await rpc('torrents.cross_seed', { hash: t.hash, data_base64: await readBase64(pick.files[0]) });
      toast('Checking ' + added.name + ' against the data', true);
      refresh();
    } catch (e) { toast(e.message); }
    pick.value = '';
  };
  const find = h('button', { class: 'btn', type: 'button', onclick: async () => {
    find.disabled = true;
    find.textContent = 'Searching…';
    const found = await act('torrents.find_cross_seeds', { hash: t.hash });
    find.disabled = false;
    find.textContent = 'Search the indexers';
    if (found) { showCrossSeeds(found); refresh(); }
  } }, 'Search the indexers');
  const cross = done && !t.cross_seed_of ? h('div', { class: 'col' },
    h('span', { class: 'caption' }, 'Cross-seed: seed these files for the same release on another tracker, without downloading them again.'),
    h('div', { class: 'inline' }, find,
      h('button', { class: 'btn', type: 'button', onclick: () => pick.click() }, 'Add its .torrent…'), pick)) : null;
  dialog(t.name, [
    h('dl', { class: 'kv' },
      row('Status', statusOf(t)[1]),
      t.cross_seed_of ? row('Cross-seed of', source ? source.name : t.cross_seed_of) : [],
      t.download_path ? row('Downloading in', t.download_path) : [],
      row('Size', `${bytes(t.completed_bytes)} of ${bytes(t.size_bytes)}`),
      row('Uploaded', `${bytes(t.uploaded_bytes)} (ratio ${ratio(t) || '0.00'})`),
      row('Peers', `${t.peers} connected, ${t.seeds} seeds`), row('Info-hash', t.hash)),
    h('label', { class: 'col' }, h('span', {}, t.download_path ? 'Save path (moved here when complete)' : 'Save path'),
      h('div', { class: 'inline' }, location, move)),
    h('div', { class: 'pair' }, category.el,
      option('Tags (comma-separated)', t.tags.join(', '), 'None', (v) => act('torrents.set_tags', { hash: t.hash, clear: true, add: v }))),
    h('div', { class: 'quad' },
      option('Download limit (KiB/s)', t.download_limit || '', 'Unlimited', (v) => limits({ download_limit: Number(v) || 0 })),
      option('Upload limit (KiB/s)', t.upload_limit || '', 'Unlimited', (v) => limits({ upload_limit: Number(v) || 0 })),
      option('Stop at ratio', share(t.ratio_limit), 'Default', (v) => limits({ ratio_limit: shareValue(v) })),
      option('Stop after (minutes)', share(t.seed_minutes), 'Default', (v) => limits({ seed_minutes: shareValue(v) }))),
    h('div', { class: 'caption' }, 'Leave a seeding limit empty to follow the category and the settings, or write none to seed without it.'),
    trackers,
    cross,
    chooser ? chooser.el : h('div', { class: 'dim' }, 'The file list is known once the metadata has been fetched.'),
  ], (close) => [
    h('button', { class: 'btn', type: 'button', onclick: close }, 'Close'),
    files.length ? h('button', { class: 'btn', type: 'button', onclick: async () => {
      if (await act('torrents.recheck', { hash: t.hash })) { toast('Checking the files again', true); close(); refresh(); }
    } }, 'Check files again') : null,
    chooser && files.length > 1 ? h('button', { class: 'btn primary', type: 'submit', onclick: async () => {
      if (await act('torrents.select_files', { hash: t.hash, skip: chooser.skipped() })) { close(); refresh(); }
    } }, 'Apply file selection') : null,
  ], true);
}

// What a search of the indexers came back with.
function showCrossSeeds(found) {
  const lines = found.results.map((r) => h('div', { class: 'set' },
    h('div', { class: 'what' }, r.title || r.indexer,
      h('small', {}, r.added ? 'Added; it starts once its data has been checked.' : (r.skipped || r.error) + (r.title ? ' · ' + r.indexer : ''))),
    h('span', { class: 'st ' + (r.added ? 's-seeding' : r.error ? 's-error' : 's-paused') }, r.added ? 'Added' : r.error ? 'Failed' : 'Skipped')));
  dialog('Cross-seeds of ' + found.name, [
    h('div', {}, found.added ? `Added ${found.added} of ${found.results.length} found.` : 'Nothing new to add.'),
    lines.length ? h('div', { class: 'settings' }, lines) : null,
  ], (close) => [h('button', { class: 'btn primary', type: 'button', onclick: close }, 'Done')], true);
}

// Categories with their save paths and seeding rules, and the tags.
async function showLabels() {
  const [categories, tags] = [await act('categories.list'), await act('tags.list')];
  if (!categories || !tags) return;
  const share = (v) => (v == null ? '' : v < 0 ? 'none' : String(v));
  const shareValue = (text) => (text === '' ? null : text.toLowerCase() === 'none' ? -1 : Number(text.replace(',', '.')));
  const body = h('div', { class: 'col' });
  const draw = () => {
    const field = (c, key, placeholder, cls, label) => h('input', { class: 'field ' + cls, type: 'text', value: key === 'save_path' ? c.save_path : share(c[key]),
      placeholder, 'aria-label': label + ' for ' + c.name, autocomplete: 'off',
      onchange: async (e) => {
        const value = key === 'save_path' ? e.target.value.trim() : shareValue(e.target.value.trim());
        if (Number.isNaN(value)) return toast('Write a number, none, or leave it empty.');
        if (await act('categories.create', { name: c.name, [key]: value })) c[key] = value;
      } });
    body.replaceChildren(
      h('h3', {}, 'Categories'),
      categories.length ? h('div', { class: 'labels' },
        h('span', { class: 'caption' }, 'Name'), h('span', { class: 'caption' }, 'Save path'), h('span', { class: 'caption' }, 'Stop at ratio'),
        h('span', { class: 'caption' }, 'Stop after (min)'), h('span', {}),
        categories.map((c) => [
          h('span', { class: 'path', title: c.name }, c.name),
          field(c, 'save_path', 'Default save path', 'long', 'Save path'),
          field(c, 'ratio_limit', 'Default', 'num', 'Ratio limit'),
          field(c, 'seed_minutes', 'Default', 'num', 'Seeding time limit'),
          h('button', { class: 'btn ghost danger', type: 'button', title: 'Remove ' + c.name, 'aria-label': 'Remove ' + c.name, onclick: async () => {
            if (await act('categories.remove', { name: c.name })) { categories.splice(categories.indexOf(c), 1); draw(); refresh(); }
          } }, icon('x')),
        ])) : h('div', { class: 'dim' }, 'No categories yet.'),
      h('div', { class: 'caption' }, 'Torrents in a category are saved to its path and follow its seeding limits, unless they have their own. Write none for no limit.'),
      adder('New category', async (name) => {
        if (!(await act('categories.create', { name }))) return false;
        if (!categories.some((c) => c.name === name)) categories.push({ name, save_path: '', ratio_limit: null, seed_minutes: null });
        categories.sort((a, b) => a.name.localeCompare(b.name));
        return true;
      }),
      h('h3', {}, 'Tags'),
      tags.length ? h('div', { class: 'tags' }, tags.map((tag) => h('span', { class: 'tag' }, tag,
        h('button', { type: 'button', title: 'Remove ' + tag, 'aria-label': 'Remove ' + tag, onclick: async () => {
          if (await act('tags.remove', { tags: [tag] })) { tags.splice(tags.indexOf(tag), 1); draw(); refresh(); }
        } }, icon('x'))))) : h('div', { class: 'dim' }, 'No tags yet.'),
      adder('New tag', async (name) => {
        const all = await act('tags.create', { tags: [name] });
        if (!all) return false;
        tags.splice(0, tags.length, ...all);
        return true;
      }));
  };
  const adder = (placeholder, add) => {
    const input = h('input', { class: 'field', type: 'text', placeholder, 'aria-label': placeholder, autocomplete: 'off' });
    const go = async () => { const name = input.value.trim(); if (name && (await add(name))) draw(); };
    input.onkeydown = (e) => { if (e.key === 'Enter') { e.preventDefault(); go(); } };
    return h('div', { class: 'inline' }, input, h('button', { class: 'btn', type: 'button', onclick: go }, 'Add'));
  };
  draw();
  dialog('Categories and tags', [body], (close) => [h('button', { class: 'btn primary', type: 'button', onclick: close }, 'Done')], true);
}

const SECTION_TITLES = {
  downloads: 'Downloads', connection: 'Connection', proxy: 'Proxy', speed: 'Speed', bittorrent: 'BitTorrent',
  agents: 'Agents & automation', cross_seed: 'Cross-seeding', rss: 'RSS', web: 'Web interface',
};

async function showFeeds() {
  let rss = await act('rss.list');
  if (!rss) return;
  let shown = rss.feeds[0] ? rss.feeds[0].url : null;
  const body = h('div', { class: 'col' });
  const again = async (result) => { if (result) { rss = (await act('rss.list')) || rss; draw(); } return !!result; };
  const draw = () => {
    if (!rss.feeds.some((f) => f.url === shown)) shown = rss.feeds[0] ? rss.feeds[0].url : null;
    const feed = rss.feeds.find((f) => f.url === shown);
    const ruleField = (r, key, placeholder, label) => h('input', { class: 'field', type: 'text', value: Array.isArray(r[key]) ? r[key].join(', ') : r[key],
      placeholder, 'aria-label': label + ' for ' + r.name, autocomplete: 'off',
      onchange: (e) => again(act('rss.set_rule', { name: r.name, [key]: e.target.value.trim() })) });
    body.replaceChildren(
      h('h3', {}, 'Feeds'),
      rss.feeds.length ? h('div', { class: 'feeds' }, rss.feeds.map((f) => [
        h('span', { class: 'path', title: f.url }, f.name),
        h('span', { class: 'path ' + (f.error ? 'bad' : 'dim'), title: f.error || '' },
          f.error || (f.fetched ? `${f.items.length} item${f.items.length === 1 ? '' : 's'}` : 'Not read yet')),
        h('button', { class: 'btn ghost danger', type: 'button', title: 'Remove ' + f.name, 'aria-label': 'Remove ' + f.name,
          onclick: () => again(act('rss.remove_feed', { url: f.url })) }, icon('x')),
      ])) : h('div', { class: 'dim' }, 'No feeds yet.'),
      h('div', { class: 'inline' },
        adder('Feed address (https://…)', (url) => act('rss.add_feed', { url })),
        h('button', { class: 'btn', type: 'button', disabled: !rss.feeds.length, onclick: async (e) => {
          e.target.disabled = true;
          await again(await act('rss.refresh'));
          refresh();
        } }, 'Read now')),

      h('h3', {}, 'Download rules'),
      rss.rules.length ? h('div', { class: 'rules' },
        h('span', {}), h('span', { class: 'caption' }, 'Name'), h('span', { class: 'caption' }, 'Title must contain'),
        h('span', { class: 'caption' }, 'Must not contain'), h('span', { class: 'caption' }, 'Category'), h('span', { class: 'caption' }, 'Tags'), h('span', {}),
        rss.rules.map((r) => [
          h('input', { type: 'checkbox', checked: r.enabled, 'aria-label': 'Use the rule ' + r.name,
            onchange: (e) => again(act('rss.set_rule', { name: r.name, enabled: e.target.checked })) }),
          h('span', { class: 'path', title: r.name }, r.name),
          ruleField(r, 'must_contain', 'Anything', 'Title must contain'),
          ruleField(r, 'must_not_contain', 'Nothing', 'Title must not contain'),
          ruleField(r, 'category', 'None', 'Category'),
          ruleField(r, 'tags', 'None', 'Tags'),
          h('button', { class: 'btn ghost danger', type: 'button', title: 'Remove ' + r.name, 'aria-label': 'Remove ' + r.name,
            onclick: () => again(act('rss.remove_rule', { name: r.name })) }, icon('x')),
        ])) : h('div', { class: 'dim' }, 'No rules yet.'),
      h('div', { class: 'caption' }, 'A rule adds new items whose title has every word: "show 1080p | show 720p" means show and 1080p, or show and 720p. ' +
        '* and ? stand for any text and any one character. Rules look at items that arrive after the feed was first read; older ones can be added below.'),
      adder('New rule', (name) => act('rss.set_rule', { name })),

      h('h3', {}, 'Items'),
      rss.feeds.length > 1 ? h('select', { class: 'field pick', 'aria-label': 'Feed', onchange: (e) => { shown = e.target.value; draw(); } },
        rss.feeds.map((f) => h('option', { value: f.url, selected: f.url === shown }, f.name))) : null,
      feed && feed.items.length ? h('div', { class: 'items' }, feed.items.map((item) => h('div', { class: 'item' },
        h('span', { class: 'path', title: item.title }, item.title),
        item.error ? h('span', { class: 'bad', title: item.error }, item.error) : null,
        item.added ? h('span', { class: 'dim' }, 'Added')
          : h('button', { class: 'btn', type: 'button', onclick: async (e) => {
            e.target.disabled = true;
            const done = await act('rss.download', { feed: feed.url, id: item.id });
            await again(true);
            if (done) refresh();
          } }, 'Add')))) : h('div', { class: 'dim' }, feed ? 'Nothing in this feed yet.' : 'Add a feed to see its items.'));
  };
  const adder = (placeholder, add) => {
    const input = h('input', { class: 'field', type: 'text', placeholder, 'aria-label': placeholder, autocomplete: 'off' });
    const go = async () => { const text = input.value.trim(); if (text) await again(await add(text)); };
    input.onkeydown = (e) => { if (e.key === 'Enter') { e.preventDefault(); go(); } };
    return h('div', { class: 'inline grow' }, input, h('button', { class: 'btn', type: 'button', onclick: go }, 'Add'));
  };
  draw();
  dialog('RSS', [body], (close) => [h('button', { class: 'btn primary', type: 'button', onclick: close }, 'Done')], true);
}

async function showSettings() {
  const list = await act('settings.list');
  if (!list) return;
  const content = h('div', { class: 'settings' });
  // What the search looks through: each setting's row, and each section's heading.
  const rows = [], headings = {};
  const none = h('div', { class: 'dim', hidden: true }, 'No setting\u2019s name or description contains what you searched for.');
  const search = h('input', { class: 'field find', type: 'search', placeholder: 'Search settings', 'aria-label': 'Search settings', autocomplete: 'off',
    oninput: () => {
      const words = search.value.toLowerCase().split(/\s+/).filter(Boolean);
      const shown = new Set();
      for (const row of rows) {
        row.el.hidden = !words.every((w) => row.hay.includes(w));
        if (!row.el.hidden) shown.add(row.section);
      }
      for (const [name, el] of Object.entries(headings)) el.hidden = !shown.has(name);
      none.hidden = shown.size > 0;
    } });
  let section = null;
  for (const s of list) {
    const name = s.key.split('.')[0];
    if (!SECTION_TITLES[name]) continue; // desktop-only settings (tray, theme)
    if (name !== section) { section = name; headings[name] = h('h3', {}, SECTION_TITLES[name]); content.append(headings[name]); }
    let control;
    const commit = async (value, revert) => {
      try { await rpc('settings.set', { key: s.key, value }); s.value = String(value); }
      catch (e) { toast(e.message); revert(); }
    };
    if (s.type === 'bool') {
      control = h('input', { type: 'checkbox', checked: s.value === 'true', disabled: s.user_only,
        onchange: (e) => commit(e.target.checked, () => { e.target.checked = s.value === 'true'; }) });
    } else if (s.type === 'choice') {
      control = h('select', { class: 'field', disabled: s.user_only, onchange: (e) => commit(e.target.value, () => { e.target.value = s.value; }) },
        s.options.map((o) => h('option', { value: o, selected: o === s.value }, o)));
    } else {
      const numeric = s.type === 'integer' || s.type === 'number';
      const short = numeric || s.type === 'time';
      control = h('input', { class: 'field' + (short ? ' num' : ' long'), type: numeric ? 'number' : s.type === 'time' ? 'time' : 'text', value: s.value,
        title: short ? null : s.value, 'aria-label': s.label,
        min: s.min, max: s.max, step: s.type === 'number' ? '0.1' : null, disabled: s.user_only,
        onchange: (e) => commit(e.target.value, () => { e.target.value = s.value; }) });
    }
    const el = h('div', { class: 'set' },
      h('div', { class: 'what' }, s.label, s.needs_restart ? h('span', { class: 'badge' }, 'restart') : null,
        h('small', {}, s.help + (s.user_only ? ' Change it in config.toml.' : ''))),
      control, s.unit ? h('span', { class: 'unit' }, s.unit) : null);
    rows.push({ el, section: name, hay: [s.label, s.help, s.key, SECTION_TITLES[name]].join(' ').toLowerCase() });
    content.append(el);
  }
  content.append(none);
  const where = state.status ? h('div', { class: 'caption' }, 'Config file: ' + state.status.config_file) : null;
  dialog('Settings', [search, content, where], (close) => [h('button', { class: 'btn primary', type: 'button', onclick: close }, 'Done')], true);
  // Not on a phone, where it would bring up the keyboard over the settings.
  if (matchMedia('(min-width: 900px)').matches) search.focus();
}

// ---------- start ----------

document.addEventListener('visibilitychange', () => { if (!document.hidden && state.timer) refresh(); });
fetch('/api/session').then((r) => r.json()).then((s) => (s.signed_in ? showMain() : showLogin())).catch(showLogin);
