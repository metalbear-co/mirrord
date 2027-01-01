// Changelog tools: search, the product filter, and the list of versions that follows the page.
const entries = new Map([...document.querySelectorAll('.mb-toc-releases a')].map((link) => [decodeURIComponent(link.hash.slice(1)), link]));
// Shows only the versions that are on the page right now.
function match(blocks, idOf) {
  for (const block of blocks) {
    const link = entries.get(idOf(block));
    if (link) link.parentElement.hidden = block.hidden;
  }
  for (const month of document.querySelectorAll('.mb-toc-releases > div')) month.hidden = !month.querySelector('li:not([hidden])');
}
const releaseId = (release) => release.querySelector('h2')?.id;

const tools = document.querySelector('.mb-release-tools');
if (tools) {
  const releases = [...document.querySelectorAll('.mb-release')];
  const texts = releases.map((release) => release.textContent.toLowerCase());
  const search = Object.assign(document.createElement('input'), { type: 'search', placeholder: `Search ${releases.length} releases` });
  search.setAttribute('aria-label', 'Search releases');
  const count = document.createElement('output');
  tools.append(search, count);
  search.addEventListener('input', () => {
    const words = search.value.toLowerCase().split(/\s+/).filter(Boolean);
    let shown = 0;
    for (const [index, release] of releases.entries()) {
      release.hidden = !words.every((word) => texts[index].includes(word));
      shown += !release.hidden;
    }
    match(releases, releaseId);
    count.textContent = words.length ? `${shown} found` : '';
  });
}

const filter = document.querySelector('.mb-news-filter');
filter?.addEventListener('click', (event) => {
  const button = event.target.closest('button');
  if (!button) return;
  const on = button.getAttribute('aria-pressed') !== 'true';
  for (const other of filter.children) other.setAttribute('aria-pressed', String(on && other === button));
  for (const card of document.querySelectorAll('.mb-news')) card.hidden = on && card.dataset.product !== button.dataset.product;
  match(document.querySelectorAll('.mb-news'), (card) => card.id);
});

if (entries.size) {
  const blocks = [...document.querySelectorAll('.mb-release, .mb-news')];
  const inView = new Set();
  let current;
  const watch = new IntersectionObserver((changes) => {
    for (const { target, isIntersecting } of changes) inView[isIntersecting ? 'add' : 'delete'](target);
    const block = blocks.find((one) => inView.has(one));
    const link = block && entries.get(block.id || releaseId(block));
    if (!link || link === current) return;
    current?.removeAttribute('aria-current');
    link.setAttribute('aria-current', 'true');
    current = link;
  }, { rootMargin: '-215px 0px -60% 0px' });
  for (const block of blocks) watch.observe(block);
}
