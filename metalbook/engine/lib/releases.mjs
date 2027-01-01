// Changelog pages: one block per release, a combined "What's new" page and a feed.
import { escapeHtml, outsideFences, plainText } from './markdown.mjs';

const RECENT_DAYS = 90;
const SHOWN_CHANGES = 6;
const MONTHS = ['January', 'February', 'March', 'April', 'May', 'June', 'July', 'August', 'September', 'October', 'November', 'December'];

export function wrapReleases(text, product) {
  let open = false;
  const body = outsideFences(text, (run) =>
    run.replace(/^## (.*)$/gm, (line, title) => {
      const version = /\d+\.\d+\.\d+/.exec(title)?.[0] ?? '';
      const start = `${open ? '\n</section>\n\n' : ''}<section class="mb-release" data-version="${version}">\n\n${line}`;
      open = true;
      return start;
    }),
  );
  const tools = `<div class="mb-release-tools" data-product="${product.id}"></div>\n\n`;
  return `${tools}${body}${open ? '\n\n</section>\n' : ''}`;
}

const short = (text) => {
  const plain = plainText(text).replace(/\s*\[?#\d+\]?.*$/, '');
  const sentence = /^.{30,}?[.!?](?=\s|$)/.exec(plain)?.[0] ?? plain;
  return sentence.length > 200 ? `${sentence.slice(0, 197).replace(/\s+\S*$/, '')}...` : sentence;
};
const HIDDEN = /^(internal|infrastructure)$/i;

function recent(products, releases) {
  const all = products.flatMap((product) => releases[product.id].map((release) => ({ product, release })));
  all.sort((a, b) => b.release.date.localeCompare(a.release.date));
  const since = new Date(new Date(all[0].release.date) - RECENT_DAYS * 86400000).toISOString().slice(0, 10);
  return all.filter(({ release }) => release.date >= since);
}

// The list next to a changelog: every version, under the month it came out.
function byMonth(items) {
  const months = new Map();
  for (const { date, ...item } of items) {
    const [year, month, day] = date.split('-').map(Number);
    const label = `${MONTHS[month - 1]} ${year}`;
    if (!months.has(label)) months.set(label, []);
    months.get(label).push({ ...item, day: `${day} ${MONTHS[month - 1].slice(0, 3)}` });
  }
  return [...months].map(([label, list]) => ({ label, items: list }));
}
export const versionList = (releases) => byMonth(releases.map(({ version, anchor, date }) => ({ text: version, id: anchor, date })));
export const newsList = ({ products, releases }) => byMonth(recent(products, releases).map(({ product, release }) => ({ text: release.version, id: `${product.id}-${release.version}`, date: release.date, product: product.id })));

export function whatsNew({ products, releases, address, releasePage }) {
  const out = [`Every release of the last ${RECENT_DAYS} days in one list. Pick a product to see only its releases, or [follow the feed](${address('/changelog/rss.xml')}).\n`, `<div class="mb-news-filter">${products.map((product) => `<button type="button" data-product="${product.id}" aria-pressed="false">${product.label}</button>`).join('')}</div>\n`];
  let month;
  for (const { product, release } of recent(products, releases)) {
    const [year, number, day] = release.date.split('-').map(Number);
    if (month !== `${MONTHS[number - 1]} ${year}`) out.push(`\n## ${(month = `${MONTHS[number - 1]} ${year}`)}\n`);
    const changes = release.changes.filter((change) => !HIDDEN.test(change.kind));
    const items = changes.slice(0, SHOWN_CHANGES).map((change) => `<li><span class="mb-kind" data-kind="${change.kind.toLowerCase()}">${escapeHtml(change.kind)}</span><span>${escapeHtml(short(change.text))}</span></li>`);
    const more = changes.length - items.length;
    const link = `${address(releasePage[product.id].path)}#${release.anchor}`;
    out.push(`<article class="mb-news" id="${product.id}-${release.version}" data-product="${product.id}"><header><span class="mb-product" data-product="${product.id}">${product.label}</span><a href="${link}">${release.version}</a><time datetime="${release.date}">${day} ${MONTHS[number - 1]}</time></header>${items.length ? `<ul>${items.join('')}</ul>` : '<p>Internal changes only.</p>'}${more > 0 ? `<p><a href="${link}">${more} more in the full notes</a></p>` : ''}</article>\n`);
  }
  return out.join('\n');
}

export function newsPlain({ products, releases, releasePage, home }) {
  return recent(products, releases)
    .map(({ product, release }) => `## ${product.label} ${release.version} - ${release.date}\n\n${release.changes.map((change) => `- ${change.kind}: ${short(change.text)}`).join('\n')}\n\nFull notes: ${home}${releasePage[product.id].path}#${release.anchor}`)
    .join('\n\n');
}

export function releaseFeed({ products, releases, releasePage, home, name }) {
  const items = recent(products, releases).map(({ product, release }) => {
    const link = `${home}${releasePage[product.id].path}#${release.anchor}`;
    const text = release.changes.map((change) => `${change.kind}: ${plainText(change.text)}`).join('\n');
    return `<item><title>${escapeHtml(`${product.label} ${release.version}`)}</title><link>${link}</link><guid isPermaLink="false">${product.id}-${release.version}</guid><pubDate>${new Date(`${release.date}T00:00:00Z`).toUTCString()}</pubDate><description>${escapeHtml(text)}</description></item>`;
  });
  return `<?xml version="1.0" encoding="UTF-8"?>\n<rss version="2.0"><channel><title>${escapeHtml(name)}: releases</title><link>${home}/changelog</link><description>New releases</description>\n${items.join('\n')}\n</channel></rss>\n`;
}
