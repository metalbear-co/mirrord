// The version picker: remembers what the reader runs and shows every page for those versions.
import { folder } from './fold.js';

const KEY = 'metalbook-versions';
const NEXT = '99999.0.0'; // the next release, before it has a number
const base = import.meta.env.BASE_URL.replace(/\/$/, '');
const number = (version) => version.split('.').reduce((sum, part) => sum * 1000 + Number(part), 0);
const selects = [...document.querySelectorAll('.mb-versions select')];
const label = (product) => selects.find((select) => select.dataset.product === product)?.dataset.label ?? product;
const plural = (count, one, many = `${one}s`) => `${count} ${count === 1 ? one : many}`;
const make = (tag, props = {}, ...children) => {
  const element = Object.assign(document.createElement(tag), props);
  element.append(...children);
  return element;
};

let data;
const versions = async () => (data ??= await (await fetch(`${base}/_data/versions.json`)).json());

function load() {
  let chosen = {};
  try {
    chosen = JSON.parse(localStorage.getItem(KEY) ?? '{}');
  } catch {}
  // A link such as ?operator=3.240.0 wins, so a page can be shared as one version sees it.
  for (const select of selects) {
    const asked = new URLSearchParams(location.search).get(select.dataset.product);
    if (asked && /^\d+\.\d+(\.\d+)?$/.test(asked)) chosen[select.dataset.product] = asked.split('.').length === 2 ? `${asked}.0` : asked;
  }
  return chosen;
}

let chosen = load();
const content = document.querySelector('.sl-markdown-content');
const pages = content && !document.querySelector('.mb-release-tools, .mb-news-filter') ? folder(content, label) : null;
let banner;

function toc(places) {
  for (const link of document.querySelectorAll('starlight-toc a, mobile-starlight-toc a')) link.classList.toggle('mb-toc-newer', places.has(decodeURIComponent(link.hash.slice(1))));
}

function pageBanner(names, done) {
  banner?.remove();
  banner = null;
  if (!names.length || !pages) return;
  const running = names.map(([id, version]) => `${label(id)} ${version}`).join(' and ');
  const folded = [done.sections && plural(done.sections, 'section'), done.notes && plural(done.notes, 'detail')].filter(Boolean).join(' and ');
  const any = content.querySelector('.mb-ver');
  const lines = [];
  // The lowest version per product is what the page as a whole asks for.
  const least = new Map();
  for (const one of done.page) if (!least.has(one.product) || number(one.version) < number(least.get(one.product).version)) least.set(one.product, one);
  if (done.page.length) lines.push(make('strong', { textContent: `This page needs ${[...least.values()].map((one) => one.needs).join(' and ')} or later.` }));
  if (folded) lines.push(`${folded} ${done.sections + done.notes === 1 ? 'needs' : 'need'} another version and ${done.sections + done.notes === 1 ? 'is' : 'are'} folded.`);
  if (done.missing) lines.push(`${plural(done.missing, 'requirement')} ${done.missing === 1 ? 'is' : 'are'} not met, marked in red.`);
  if (done.yours) lines.push(`${plural(done.yours, 'sentence')} about older versions ${done.yours === 1 ? 'applies' : 'apply'} to you, marked in yellow.`);
  if (!lines.length) lines.push(any ? 'Everything on this page works with your versions.' : 'Nothing on this page depends on a version.');
  const words = make('p', {}, make('span', { className: 'mb-shown-for', textContent: `You run ${running}` }), ' ', ...lines.flatMap((line) => [line, ' ']));
  banner = make('div', { className: `mb-version-banner${done.page.length ? ' is-blocked' : ''}` }, words);
  banner.setAttribute('role', 'status');
  const buttons = make('div');
  if (folded) {
    const all = make('button', { type: 'button', textContent: 'Unfold all' });
    all.addEventListener('click', () => {
      const open = all.textContent === 'Unfold all';
      for (const button of content.querySelectorAll('.mb-fold')) if ((button.getAttribute('aria-expanded') === 'true') !== open) button.click();
      all.textContent = open ? 'Fold again' : 'Unfold all';
    });
    buttons.append(all);
  }
  const latest = make('button', { type: 'button', textContent: 'Show latest' });
  latest.addEventListener('click', reset);
  buttons.append(latest);
  banner.append(buttons);
  content.before(banner);
}

// Pages that need a newer version get a small tag in the sidebar.
async function sidebar(names) {
  for (const tag of document.querySelectorAll('.mb-side-needs')) tag.remove();
  if (!names.length) return;
  const { pages: needs } = await versions();
  for (const link of document.querySelectorAll('.mb-sidebar a')) {
    const need = needs[link.pathname.slice(base.length) || '/'];
    for (const [id, version] of names) {
      if (!need?.[id] || number(need[id]) <= number(version) || link.querySelector('.mb-side-needs')) continue;
      link.append(make('span', { className: 'mb-side-needs', textContent: need[id] === NEXT ? 'next' : `${need[id].split('.').slice(0, 2).join('.')}+`, title: need[id] === NEXT ? `Needs the next ${label(id)} release` : `Needs ${label(id)} ${need[id]} or later` }));
    }
  }
}

// In a changelog: a line at the release the reader runs, and a tag on the newer ones.
function changelog() {
  document.querySelector('.mb-you')?.remove();
  const product = document.querySelector('.mb-release-tools')?.dataset.product;
  const mine = chosen[product];
  const releases = product ? [...document.querySelectorAll('.mb-release')] : [];
  let count = 0;
  for (const release of releases) {
    const newer = Boolean(mine) && number(release.dataset.version) > number(mine);
    release.classList.toggle('is-newer', newer);
    count += newer;
  }
  // The list on the right dims what is newer and marks the reader's own version.
  let own;
  for (const link of product ? document.querySelectorAll('.mb-toc-releases a') : []) {
    const newer = Boolean(mine) && number(link.dataset.version) > number(mine);
    link.classList.toggle('is-newer', newer);
    link.classList.toggle('is-yours', Boolean(mine) && !newer && !own);
    if (mine && !newer) own = link;
  }
  if (!mine) return;
  const yours = releases.find((release) => number(release.dataset.version) <= number(mine));
  const line = make('p', { className: 'mb-you' }, count ? `You run ${label(product)} ${mine}. The ${plural(count, 'release')} above ${count === 1 ? 'is' : 'are'} newer.` : `You run ${label(product)} ${mine}, the newest one.`);
  yours?.before(line);
}

function show() {
  chosen = Object.fromEntries(Object.entries(chosen).filter(([, version]) => version));
  const names = Object.entries(chosen);
  pages?.unfold();
  const done = pages?.fold(chosen);
  toc(done?.places ?? new Set());
  pageBanner(names, done);
  changelog();
  sidebar(names);
  // A tag about something the reader already has says nothing to them.
  for (const mark of document.querySelectorAll('.mb-since')) {
    mark.classList.toggle('is-met', [...mark.children].every(({ dataset }) => chosen[dataset.product] && number(dataset.version) <= number(chosen[dataset.product])));
  }
  for (const row of document.querySelectorAll('.mb-needs tbody tr')) {
    const mine = chosen[row.dataset.product];
    row.classList.toggle('is-missing', Boolean(mine) && number(row.dataset.version) > number(mine));
  }
  document.querySelector('.mb-version-button')?.classList.toggle('is-set', names.length > 0);
  const text = document.querySelector('.mb-version-label');
  if (text) text.textContent = names.length ? names.map(([id, version]) => `${label(id)} ${version}`).join(', ') : 'Latest versions';
}

for (const badge of document.querySelectorAll('a.mb-ver')) badge.title = `Released ${badge.dataset.date}. Click to read what changed.`;

let filled = false;
async function fill() {
  if (filled) return;
  filled = true;
  const list = await versions();
  for (const select of selects) {
    for (const [version, date] of list[select.dataset.product].releases) select.add(new Option(`${version}  (${date})`, version));
    select.value = chosen[select.dataset.product] ?? '';
  }
}

function save() {
  show();
  try {
    localStorage.setItem(KEY, JSON.stringify(chosen));
  } catch {}
  const url = new URL(location.href);
  for (const select of selects) url.searchParams.delete(select.dataset.product);
  if (url.href !== location.href) history.replaceState(null, '', url);
}

function reset() {
  chosen = {};
  for (const select of selects) select.value = '';
  save();
}

document.querySelector('.mb-versions')?.addEventListener('beforetoggle', fill);
document.querySelector('.mb-versions')?.addEventListener('change', (event) => {
  chosen[event.target.dataset.product] = event.target.value;
  save();
});
document.querySelector('.mb-reset')?.addEventListener('click', reset);

const reveal = () => {
  const target = location.hash && document.getElementById(decodeURIComponent(location.hash.slice(1)));
  if (target && pages?.reveal(target)) target.scrollIntoView();
};
addEventListener('hashchange', reveal);
show();
reveal();
