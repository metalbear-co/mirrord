// The search window. Pagefind finds the matches in the browser, so there is no search server.
const base = import.meta.env.BASE_URL.replace(/\/$/, '');
const RECENT = 'metalbook-searches';
const PAGES = 8; // pages per batch
const PARTS = 3; // sections shown under a page
const PAUSE = 90; // wait for the next letter, in ms

const root = document.querySelector('site-search');
const dialog = root.querySelector('dialog');
const input = dialog.querySelector('input');
const list = dialog.querySelector('.mb-find-list');
const view = dialog.querySelector('.mb-find-view');
const clear = dialog.querySelector('.mb-find-clear');
const filters = [...dialog.querySelectorAll('.mb-find-filters button')];
const icons = dialog.querySelector('.mb-find-icons').content;
const wide = matchMedia('(min-width: 60rem)');

const make = (tag, props = {}, ...children) => {
  const element = Object.assign(document.createElement(tag), props);
  element.append(...children.filter(Boolean));
  return element;
};
const icon = (name) => (icons.querySelector(`[data-section="${CSS.escape(name)}"]`) ?? icons.querySelector('[data-section="#"]')).cloneNode(true);
const clean = (url) => url.replace(/\.html(?=#|$)/, '').replace(/\/(?=#|$)/, '') || '/';
const recent = () => {
  try {
    return JSON.parse(localStorage.getItem(RECENT) ?? '[]');
  } catch {
    return [];
  }
};

let engine;
const pagefind = () =>
  (engine ??= import(/* @vite-ignore */ `${base}/pagefind/pagefind.js`).then(async (one) => {
    await one.options({ baseUrl: `${base}/`, excerptLength: 22 });
    await one.init();
    await one.filters(); // without this the counts per section stay at zero
    return one;
  }));

let section = '';
let active = -1;
let turn = 0;
let options = [];

/* The list */

function choose(index, scroll = true) {
  options[active]?.setAttribute('aria-selected', 'false');
  active = options.length ? (index + options.length) % options.length : -1;
  const one = options[active];
  if (!one) return input.removeAttribute('aria-activedescendant');
  one.setAttribute('aria-selected', 'true');
  input.setAttribute('aria-activedescendant', one.id);
  if (scroll) one.scrollIntoView({ block: 'nearest' });
  preview(one);
}

function collect(first) {
  options = [...list.querySelectorAll('[role="option"]')];
  for (const [index, one] of options.entries()) one.id = `mb-find-${index}`;
  if (first) active = -1;
  choose(first ? 0 : active, false);
}

function start() {
  list.replaceChildren(dialog.querySelector('.mb-find-start').content.cloneNode(true));
  const past = list.querySelector('.mb-find-recent');
  for (const words of recent()) {
    const row = make('button', { type: 'button', onclick: () => ask(words) }, icon('recent'), make('span', {}, make('strong', { textContent: words })));
    row.setAttribute('role', 'option');
    past.append(row);
    past.hidden = false;
  }
  for (const filter of filters) if (filter.dataset.section) filter.querySelector('b').textContent = '';
  collect(true);
}

function row(href, kind, title, excerpt, color, trail) {
  const words = make('span', {}, make('strong', { textContent: title }), trail && make('small', { textContent: trail }), excerpt && make('em', { innerHTML: excerpt }));
  const link = make('a', { href, className: trail === undefined ? 'is-part' : '' }, icon(kind), words);
  link.setAttribute('role', 'option');
  if (color) link.dataset.color = color;
  return link;
}

// One block per page: the page itself, then the sections that match best.
function pageBlock(data) {
  const name = data.filters.Section?.[0] ?? '';
  const color = icons.querySelector(`[data-section="${CSS.escape(name)}"]`)?.dataset.color;
  const weight = (part) => part.weighted_locations.reduce((sum, one) => sum + one.balanced_score, 0);
  const parts = data.sub_results.filter((part) => part.url.includes('#') && !part.url.endsWith('#_top'));
  const best = parts.sort((a, b) => weight(b) - weight(a)).slice(0, PARTS);
  return make(
    'div',
    { className: 'mb-find-page' },
    row(clean(data.url), name, data.meta.title, best.length ? '' : data.excerpt, color, data.meta.trail || name),
    ...best.map((part) => row(clean(part.url), '#', part.title, part.excerpt, color)),
  );
}

// Settings whose own name is what was typed: "http_filter" finds feature.network.incoming.http_filter.
let anchors;
async function settings(words) {
  const path = root.dataset.settings;
  const name = words.toLowerCase().replace(/["':\s]+/g, '').replace(/[._]/g, '-');
  if (!path || name.length < 3 || (section && section !== settingsLook().name)) return [];
  anchors ??= fetch(`${base}/_data/anchors.json`).then((answer) => answer.json());
  const ids = (await anchors)[path] ?? [];
  const plain = (id) => id.replace(/^root-/, '').replace(/[._]/g, '-').toLowerCase();
  const hits = ids.filter((id) => plain(id) === name || plain(id).endsWith(`-${name}`)).sort((a, b) => a.length - b.length).slice(0, 3);
  if (!hits.length) return [];
  const page = await load(path);
  return hits.map((id) => ({ id, title: page.getElementById(id)?.textContent.trim() || id }));
}
const settingsLook = () => ({ name: root.dataset.settingsSection, color: icons.querySelector(`[data-section="${CSS.escape(root.dataset.settingsSection)}"]`)?.dataset.color });
const settingRow = ({ id, title }) => row(`${root.dataset.settings}#${id}`, settingsLook().name, title, '', settingsLook().color, 'Setting');

async function search() {
  const words = input.value.trim();
  const mine = ++turn;
  clear.hidden = !input.value;
  dialog.querySelector('.mb-find-ask span').textContent = words ? `Ask Claude about "${words.length > 32 ? `${words.slice(0, 30)}...` : words}"` : 'Ask Claude';
  if (!words) return start();
  await new Promise((resolve) => setTimeout(resolve, PAUSE));
  if (mine !== turn) return;
  let found;
  try {
    found = await (await pagefind()).search(words, section ? { filters: { Section: section } } : {});
  } catch {
    list.replaceChildren(make('p', { className: 'mb-find-none', textContent: 'Search works on the built site. Run "pnpm run build", then "pnpm run preview".' }));
    return;
  }
  if (mine !== turn) return;
  const counts = found.totalFilters?.Section ?? {};
  for (const filter of filters) if (filter.dataset.section) filter.querySelector('b').textContent = counts[filter.dataset.section] ?? 0;
  let shown = 0;
  const more = async () => {
    const batch = await Promise.all(found.results.slice(shown, shown + PAGES).map((one) => one.data()));
    const exact = shown ? [] : await settings(words);
    if (mine !== turn) return;
    const first = shown === 0;
    shown += batch.length;
    if (first) list.replaceChildren();
    list.querySelector('.mb-find-more')?.remove();
    if (exact.length) list.append(make('div', { className: 'mb-find-page' }, ...exact.map(settingRow)));
    list.append(...batch.map(pageBlock));
    if (shown < found.results.length) {
      const button = make('button', { type: 'button', className: 'mb-find-more', textContent: `Show more pages (${found.results.length - shown} left)`, onclick: more });
      list.append(button);
    }
    if (first) list.scrollTop = 0;
    collect(first);
  };
  if (found.results.length) return more();
  const everywhere = section && make('button', { type: 'button', textContent: 'Search everything instead', onclick: () => pick('') });
  list.replaceChildren(make('div', { className: 'mb-find-none' }, make('strong', { textContent: `Nothing found for "${words}"${section ? ` in ${section}` : ''}` }), make('span', { textContent: 'Try fewer or other words, or ask Claude below.' }), everywhere));
  view.replaceChildren();
  options = [];
}

/* The preview: the section itself, taken from its page */

const documents = new Map();
const load = (path) => {
  if (!documents.has(path)) documents.set(path, fetch(path).then(async (answer) => new DOMParser().parseFromString(await answer.text(), 'text/html')));
  return documents.get(path);
};

async function preview(one) {
  if (!wide.matches || !one.href) return view.replaceChildren();
  const [path, hash] = one.getAttribute('href').split('#');
  view.dataset.wanted = one.href;
  let page;
  try {
    page = await load(path);
  } catch {
    return;
  }
  if (view.dataset.wanted !== one.href) return;
  const content = page.querySelector('.sl-markdown-content');
  if (!content) return;
  const heading = hash && page.getElementById(decodeURIComponent(hash));
  const body = make('div', { className: 'sl-markdown-content' });
  let next = heading ? (heading.closest('.sl-heading-wrapper') ?? heading) : content.firstElementChild;
  const level = heading ? Number(heading.tagName[1]) : 7;
  if (heading) next = next.nextElementSibling;
  const depth = (element) => Number(/^H([1-6])$/.exec((element.matches('.sl-heading-wrapper') ? element.querySelector('h1,h2,h3,h4,h5,h6') : element)?.tagName ?? '')?.[1] ?? 9);
  for (let size = 0; next && size < 2400 && depth(next) > level; next = next.nextElementSibling) {
    body.append(next.cloneNode(true));
    size += next.textContent.length;
  }
  for (const part of body.querySelectorAll('template, script, iframe, .mb-stage-steps, .mb-stage-legend')) part.remove();
  for (const part of body.querySelectorAll('[id]')) part.removeAttribute('id');
  for (const part of body.querySelectorAll('a, button')) part.tabIndex = -1;
  const title = page.querySelector('h1')?.textContent ?? '';
  mark(body);
  view.replaceChildren(make('small', { textContent: heading ? title : [...page.querySelectorAll('.mb-trail > *')].map((one) => one.textContent).join(' / ') }), make('h2', { textContent: heading ? heading.textContent : title }), body);
  view.scrollTop = 0;
  const hit = view.querySelector('mark');
  if (heading && hit && hit.offsetTop > view.clientHeight * 0.8) view.scrollTop = hit.offsetTop - view.clientHeight / 3;
}

// Marks the searched words inside the preview.
function mark(body) {
  const words = input.value.trim().split(/\s+/).filter((word) => word.length > 2).map((word) => word.replace(/[.*+?^${}()|[\]\\]/g, '\\$&'));
  if (!words.length) return;
  const wanted = new RegExp(`(${words.join('|')})`, 'gi');
  const walker = document.createTreeWalker(body, NodeFilter.SHOW_TEXT, (node) => (node.parentElement.closest('svg') ? NodeFilter.FILTER_REJECT : NodeFilter.FILTER_ACCEPT));
  const nodes = [];
  while (walker.nextNode()) nodes.push(walker.currentNode);
  for (const node of nodes) {
    const parts = node.data.split(wanted);
    if (parts.length > 1) node.replaceWith(...parts.map((part, index) => (index % 2 ? make('mark', { textContent: part }) : part)));
  }
}

/* Opening, closing and keys */

function ask(words) {
  input.value = words;
  input.focus();
  search();
}
function pick(name) {
  section = name;
  for (const filter of filters) filter.setAttribute('aria-pressed', String(filter.dataset.section === name));
  input.focus();
  search();
}
function open() {
  if (dialog.open) return;
  dialog.showModal();
  document.body.toggleAttribute('data-search-modal-open', true);
  pagefind().catch(() => {});
  if (input.value) input.select();
  search();
}
function remember() {
  const words = input.value.trim();
  if (words) localStorage.setItem(RECENT, JSON.stringify([words, ...recent().filter((one) => one !== words)].slice(0, 4)));
}

root.querySelector('.mb-find-open').addEventListener('click', open);
dialog.querySelector('.mb-find-close').addEventListener('click', () => dialog.close());
dialog.addEventListener('close', () => document.body.toggleAttribute('data-search-modal-open', false));
dialog.addEventListener('click', (event) => {
  const link = event.target.closest('a[href]');
  if (event.target === dialog) dialog.close();
  else if (link) {
    remember();
    if (!event.metaKey && !event.ctrlKey) dialog.close();
  }
});
clear.addEventListener('click', () => ask(''));
input.addEventListener('input', search);
for (const filter of filters) filter.addEventListener('click', () => pick(filter.dataset.section));
list.addEventListener('mousemove', (event) => {
  const index = options.indexOf(event.target.closest('[role="option"]'));
  if (index >= 0 && index !== active) choose(index, false);
});
dialog.querySelector('.mb-find-ask').addEventListener('click', () => {
  const words = input.value.trim();
  const site = `${document.querySelector('link[rel="canonical"]')?.href.split(base)[0] ?? location.origin}${base}`;
  window.open(`https://claude.ai/new?q=${encodeURIComponent(`Use the docs at ${site}/llms.txt to answer. My question: ${words}`)}`, '_blank', 'noopener');
});
dialog.addEventListener('keydown', (event) => {
  if (event.key === 'ArrowDown') choose(active + 1);
  else if (event.key === 'ArrowUp') choose(active - 1);
  else if (event.key === 'Tab' && event.target === input) {
    const at = filters.findIndex((filter) => filter.dataset.section === section);
    pick(filters[(at + (event.shiftKey ? -1 : 1) + filters.length) % filters.length].dataset.section);
  } else if (event.key === 'Enter' && event.target === input) {
    const one = options[active];
    if (one?.href && (event.metaKey || event.ctrlKey)) {
      remember();
      window.open(one.href, '_blank', 'noopener');
    } else one?.click();
  } else return;
  event.preventDefault();
});
addEventListener('keydown', (event) => {
  const typing = event.target.closest?.('input, textarea, select, [contenteditable]');
  if ((event.key.toLowerCase() === 'k' && (event.metaKey || event.ctrlKey)) || (event.key === '/' && !typing)) {
    event.preventDefault();
    if (dialog.open && event.key !== '/') dialog.close();
    else open();
  }
});
