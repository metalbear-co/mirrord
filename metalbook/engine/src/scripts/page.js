// Small page helpers: tabs, videos, picture zoom, copy buttons and old anchors.
const base = import.meta.env.BASE_URL.replace(/\/$/, '');

// Keeps the current page visible in a long sidebar.
const pane = document.querySelector('.sidebar-pane');
const here = pane?.querySelector('.mb-sidebar [aria-current]');
if (here) {
  const { top, bottom } = here.getBoundingClientRect();
  const box = pane.getBoundingClientRect();
  if (top < box.top || bottom > box.bottom - 40) pane.scrollTop += top - box.top - box.height / 3;
}

// The list on the right follows the page, so the current entry never scrolls out of it.
const contents = document.querySelector('.right-sidebar');
if (contents)
  new MutationObserver((changes) => {
    const link = changes.map(({ target }) => target).find((target) => target.getAttribute('aria-current') === 'true');
    if (!link) return;
    const { top, bottom } = link.getBoundingClientRect();
    const box = contents.getBoundingClientRect();
    if (top < box.top + 70 || bottom > box.bottom - 70) contents.scrollTo({ top: contents.scrollTop + top - box.top - box.height / 3 });
  }).observe(contents, { subtree: true, attributes: true, attributeFilter: ['aria-current'] });

for (const tabs of document.querySelectorAll('.mb-tabs')) {
  const panels = [...tabs.children].filter((child) => child.classList.contains('mb-tab'));
  const list = document.createElement('div');
  list.className = 'mb-tablist';
  list.setAttribute('role', 'tablist');
  const choose = (name) => {
    for (const [index, panel] of panels.entries()) {
      panel.hidden = panel.dataset.title !== name;
      list.children[index].setAttribute('aria-selected', String(!panel.hidden));
      list.children[index].tabIndex = panel.hidden ? -1 : 0;
    }
  };
  for (const panel of panels) {
    const button = document.createElement('button');
    button.type = 'button';
    button.textContent = panel.dataset.title;
    button.setAttribute('role', 'tab');
    panel.setAttribute('role', 'tabpanel');
    panel.classList.add('is-ready');
    // Every group on the page that has the same tab follows along.
    button.addEventListener('click', () => {
      for (const group of document.querySelectorAll('.mb-tabs')) group.choose?.(panel.dataset.title);
    });
    list.append(button);
  }
  list.addEventListener('keydown', (event) => {
    const step = { ArrowRight: 1, ArrowLeft: -1 }[event.key];
    if (!step) return;
    const next = list.children[([...list.children].indexOf(event.target) + step + panels.length) % panels.length];
    next.focus();
    next.click();
  });
  tabs.prepend(list);
  tabs.choose = (name) => panels.some((panel) => panel.dataset.title === name) && choose(name);
  choose(panels[0].dataset.title);
}

document.addEventListener('click', (event) => {
  const video = event.target.closest('.mb-video');
  if (video && !event.metaKey && !event.ctrlKey) {
    event.preventDefault();
    const frame = document.createElement('iframe');
    frame.src = `https://www.youtube-nocookie.com/embed/${video.dataset.video}?autoplay=1`;
    frame.allow = 'autoplay; fullscreen';
    frame.title = 'Video';
    video.replaceChildren(frame);
    return;
  }
  const picture = event.target.closest('.sl-markdown-content img');
  if (picture && !picture.closest('a')) {
    const dialog = document.createElement('dialog');
    dialog.className = 'mb-zoom';
    const copy = new Image();
    copy.src = picture.src;
    copy.alt = picture.alt;
    dialog.append(copy);
    dialog.addEventListener('click', () => dialog.close());
    dialog.addEventListener('close', () => dialog.remove());
    document.body.append(dialog);
    dialog.showModal();
  }
});

const copyButton = document.querySelector('[data-copy]');
copyButton?.addEventListener('click', async () => {
  const text = await (await fetch(copyButton.dataset.copy)).text();
  await navigator.clipboard.writeText(text);
  copyButton.textContent = 'Copied';
  setTimeout(() => (copyButton.textContent = 'Copy page'), 1500);
});
for (const button of document.querySelectorAll('[data-ask]'))
  button.addEventListener('click', () => {
    const page = document.querySelector('link[rel="alternate"][type="text/markdown"]')?.href;
    const canonical = document.querySelector('link[rel="canonical"]')?.href;
    open(button.dataset.ask + encodeURIComponent(`Read ${canonical ?? page} and help me with it. My question: `), '_blank', 'noopener');
  });

// An anchor from an older version of the docs: look for the heading it meant.
async function rescue() {
  const hash = decodeURIComponent(location.hash.slice(1));
  if (!hash || hash.startsWith(':~:') || document.getElementById(hash)) return;
  const anchors = await (await fetch(`${base}/_data/anchors.json`)).json();
  const loose = (text) => text.toLowerCase().replace(/[^a-z0-9]/g, '');
  const wanted = new Set([loose(hash), loose(`root-${hash}`), loose(`id-${hash}`)]);
  const here = location.pathname.replace(/\/$/, '').replace(/\.html$/, '');
  const family = Object.keys(anchors).filter((path) => path !== here && path.startsWith(`${here}/`));
  for (const path of [here, ...family]) {
    const id = anchors[path]?.find((one) => wanted.has(loose(one)));
    if (id) return location.replace(`${path}#${id}`);
  }
}
rescue();
addEventListener('hashchange', rescue);

// Support tables: the line below the table explains the cell or column a reader points at. On a touch screen the first tap explains, the second one opens the page.
for (const table of document.querySelectorAll('.mb-support')) {
  const line = Object.assign(document.createElement('p'), { className: 'mb-support-say', textContent: matchMedia('(hover: none)').matches ? 'Tap a mark to see what it means. A second tap opens the docs about it.' : 'Point at a mark to see what it means. A click opens the docs about it.' });
  line.setAttribute('aria-hidden', 'true');
  table.querySelector('.mb-support-scroll').after(line);
  let on;
  const explain = (target) => {
    const next = target.closest('[data-say]');
    if (!next || next === on) return false;
    on?.classList.remove('is-on');
    on = next;
    on.classList.add('is-on');
    line.textContent = on.dataset.say;
    return true;
  };
  table.addEventListener('pointerover', (event) => event.pointerType !== 'touch' && explain(event.target));
  table.addEventListener('focusin', (event) => event.target.matches(':focus-visible') && explain(event.target));
  table.addEventListener('click', (event) => event.pointerType === 'touch' && explain(event.target) && event.preventDefault());
}

// Features by plan: a button shows only what one plan has. "?plan=team" does the same, and the plan label of a page uses it.
const pick = document.querySelector('.mb-plans-pick');
if (pick) {
  const buttons = [...pick.querySelectorAll('button')];
  const say = document.querySelector('.mb-plans-say');
  const order = buttons.map((button) => button.dataset.plan);
  const showPlan = (plan) => {
    const rank = order.indexOf(plan);
    const root = pick.parentElement;
    root.toggleAttribute('data-show-plan', rank >= 0);
    for (const button of buttons) button.setAttribute('aria-pressed', String(button.dataset.plan === plan));
    for (const row of root.querySelectorAll('.mb-plans-table tbody tr')) row.classList.toggle('is-out', rank >= 0 && order.indexOf(row.dataset.from) > rank);
    for (const cell of root.querySelectorAll('.mb-plans-table [data-plan]')) cell.classList.toggle('is-on', cell.dataset.plan === plan);
    for (const table of root.querySelectorAll('.mb-plans-table')) {
      const empty = !table.querySelector('tbody tr:not(.is-out)');
      table.classList.toggle('is-out', empty);
      table.previousElementSibling?.classList.toggle('mb-plans-empty', empty);
    }
    say.hidden = rank < 0;
    if (rank < 0) return;
    const count = root.querySelectorAll('.mb-plans-table tbody tr:not(.is-out)').length;
    const all = Object.assign(document.createElement('button'), { type: 'button', textContent: 'Show every feature' });
    all.addEventListener('click', () => choose(null));
    say.replaceChildren(`${buttons[rank].querySelector('strong').textContent} has these ${count} features.`, all);
  };
  const choose = (plan) => {
    showPlan(plan);
    const url = new URL(location.href);
    plan ? url.searchParams.set('plan', plan) : url.searchParams.delete('plan');
    history.replaceState(null, '', url);
  };
  for (const button of buttons) button.addEventListener('click', () => choose(button.getAttribute('aria-pressed') === 'true' ? null : button.dataset.plan));
  showPlan(new URLSearchParams(location.search).get('plan'));
}
