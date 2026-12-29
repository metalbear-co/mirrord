// Compares the built site with what is live today: addresses, titles, heading anchors, and every link inside.
import { readFileSync, readdirSync, existsSync } from 'node:fs';
import { relative, resolve } from 'node:path';
import { findFile } from './serve.mjs';
import { readSearchTexts } from './lib/seo.mjs';
import { DIST, SITE, site } from './lib/site.mjs';

const decode = (text) => text.replace(/&quot;/g, '"').replace(/&#x27;|&#39;/g, "'").replace(/&lt;/g, '<').replace(/&gt;/g, '>').replace(/&amp;/g, '&');
const walk = (folder) => readdirSync(folder, { withFileTypes: true }).flatMap((entry) => (entry.isDirectory() ? walk(resolve(folder, entry.name)) : [resolve(folder, entry.name)]));
const SHOWN = 12;
const LONGEST_BADGE = 80; // letters
// Google cuts a title after about 60 letters and a description after about 160. The site name at the end may be cut.
const TITLE = [12, 70];
const DESCRIPTION = [40, 165];

export function check() {
  const redirects = JSON.parse(readFileSync(resolve(DIST, 'redirects.json'), 'utf8'));
  const results = [];
  const report = (name, total, failures) => results.push({ name, total, failures });
  const cache = new Map();
  const read = (file) => {
    if (!cache.has(file)) {
      const html = readFileSync(file, 'utf8');
      const visible = html.replace(/<template[\s\S]*?<\/template>|<script[\s\S]*?<\/script>/g, '');
      cache.set(file, { html, visible, ids: new Set([...visible.matchAll(/\sid="([^"]+)"/g)].map((match) => decode(match[1]))) });
    }
    return cache.get(file);
  };
  // Follows forwards the way a browser does. Returns the page file and the anchor that comes with it.
  const land = (path) => {
    let [inside, hash] = path.split('#');
    inside = inside.split('?')[0];
    for (let hop = 0; hop < 3 && redirects[inside]; hop++) {
      const [to, toHash] = redirects[inside].split('#');
      inside = to;
      hash ??= toHash;
    }
    return { file: findFile(inside || '/index'), hash };
  };

  // The picture a shared link shows, for every page that has an address of its own.
  const faceless = walk(DIST).filter((file) => file.endsWith('.html')).filter((file) => {
    const html = read(file).html;
    const card = /<meta property="og:image" content="([^"]+)"/.exec(html)?.[1];
    return /<link rel="canonical"/.test(html) && !(card && existsSync(resolve(DIST, card.slice(`${site.url}${site.base}/`.length))));
  });
  report('Pages with a preview picture', walk(DIST).filter((file) => file.endsWith('.html')).length - 1, faceless.map((file) => relative(DIST, file)));

  // 1. The pages that are live today.
  const live = Object.entries(JSON.parse(readFileSync(resolve(SITE, 'baseline.json'), 'utf8')));
  const lost = [];
  const titles = [];
  const anchors = [];
  const canonicals = [];
  const searchTexts = readSearchTexts(resolve(SITE, 'search.yaml'));
  let anchorCount = 0;
  for (const [path, was] of live) {
    const inside = path === '/' ? '' : path;
    const file = redirects[inside] ? null : findFile(inside || '/index');
    if (!file) {
      lost.push(path);
      continue;
    }
    const now = read(file);
    const title = decode(/<title>([\s\S]*?)<\/title>/.exec(now.html)?.[1] ?? '');
    if (title !== was.title && !searchTexts[path]?.title) titles.push(`${path}: "${was.title}" is now "${title}"`);
    const canonical = /<link rel="canonical" href="([^"]+)"/.exec(now.html)?.[1];
    if (canonical !== was.canonical) canonicals.push(`${path}: ${was.canonical} is now ${canonical}`);
    for (const [, id] of was.headings) {
      anchorCount++;
      if (!now.ids.has(id)) anchors.push(`${path}#${id}`);
    }
  }
  report('Live pages at the same address', live.length, lost);
  report('Page titles as today, or chosen in search.yaml', live.length, titles);
  report('Canonical addresses', live.length, canonicals);
  report('Heading anchors', anchorCount, anchors);

  // 2. Old addresses, forwards included.
  // One "status address" per line, as the audit recorded them. Lines with a 404 were already dead.
  const old = readFileSync(resolve(SITE, 'addresses.txt'), 'utf8')
    .split('\n')
    .map((line) => /^(\d+) (\S+)/.exec(line))
    .filter((match) => match && match[1] !== '404')
    .map(([, , address]) => new URL(address).pathname.slice(site.base.length).replace(/\/$/, ''));
  report('Old addresses that must still answer', old.length, old.filter((path) => !land(path).file));
  report('Forwards that end on a page and heading', Object.keys(redirects).length, Object.keys(redirects).filter((from) => {
    const { file, hash } = land(from);
    return !file || (hash && !read(file).ids.has(hash));
  }));

  // 3. Every link and picture inside the new site.
  const broken = new Set();
  const badAnchors = new Set();
  const noAlt = [];
  let links = 0;
  let toHeadings = 0;
  let pictures = 0;
  const damaged = [];
  let badges = 0;
  for (const file of walk(DIST).filter((name) => name.endsWith('.html'))) {
    const page = `/${relative(DIST, file).replace(/(^|\/)index\.html$|\.html$/, '')}`;
    const { visible, ids } = read(file);
    for (const [, target] of visible.matchAll(/<(?:a|img)\b[^>]*?\s(?:href|src)="([^"]+)"/g)) {
      const link = decode(target);
      if (link.startsWith('#')) {
        links++;
        if (link.length > 1) toHeadings++;
        if (link.length > 1 && !ids.has(decodeURIComponent(link.slice(1)))) badAnchors.add(`${page} -> ${link}`);
      } else if (link === site.base || link.startsWith(`${site.base}/`) || link.startsWith(`${site.base}#`)) {
        links++;
        const { file: found, hash } = land(decodeURI(link.slice(site.base.length)));
        if (hash) toHeadings++;
        if (!found) broken.add(`${page} -> ${link}`);
        else if (hash && found.endsWith('.html') && !read(found).ids.has(decodeURIComponent(hash))) badAnchors.add(`${page} -> ${link}`);
      }
    }
    // A tag that shows up as text, or a version link that swallowed the words after it, pushes a page past its edge.
    const text = visible.replace(/<pre[\s\S]*?<\/pre>/g, '');
    if (text.includes('&lt;/a&gt;') || /<\/?a&gt;|&lt;\/a>/.test(text)) damaged.push(`${page}: a link that was not closed`);
    for (const [, inside] of text.matchAll(/<a class="mb-ver"[^>]*>([\s\S]*?)<\/a>/g)) {
      badges++;
      const words = inside.replace(/<[^>]*>/g, '');
      if (words.length > LONGEST_BADGE) damaged.push(`${page}: version link "${words.slice(0, 60)}..."`);
    }
    for (const [tag] of visible.matchAll(/<img\b[^>]*>/g)) {
      pictures++;
      if (!/\salt=/.test(tag)) noAlt.push(`${page}: ${tag.slice(0, 80)}`);
    }
  }
  report('Links and pictures inside the site', links, [...broken]);
  report('Links to a heading', toHeadings, [...badAnchors]);
  report('Version links that end where they should', badges, damaged);
  report('Pictures with alt text set', pictures, noAlt);

  // 4. What search engines read.
  const facts = [];
  const outline = [];
  const linkedFrom = new Set();
  const seen = { title: new Map(), description: new Map() };
  const places = new Set([...readFileSync(resolve(DIST, 'sitemap.xml'), 'utf8').matchAll(/<loc>([^<]+)<\/loc>/g)].map(([, one]) => one));
  const own = walk(DIST).filter((file) => file.endsWith('.html') && !file.endsWith('404.html'));
  for (const file of own) {
    const page = `/${relative(DIST, file).replace(/(^|\/)index\.html$|\.html$/, '')}`;
    const { html, visible } = read(file);
    const values = { title: decode(/<title>([^<]*)/.exec(html)?.[1] ?? ''), description: decode(/<meta name="description" content="([^"]*)"/.exec(html)?.[1] ?? '') };
    for (const [name, [least, most]] of [['title', TITLE], ['description', DESCRIPTION]]) {
      const value = values[name];
      if (value.length < least || value.length > most || value.endsWith('...')) facts.push(`${page}: the ${name} has ${value.length} letters: "${value.slice(0, 60)}"`);
      if (seen[name].has(value)) facts.push(`${page}: the same ${name} as ${seen[name].get(value)}`);
      seen[name].set(value, page);
    }
    if (!places.has(/<link rel="canonical" href="([^"]+)"/.exec(html)?.[1])) facts.push(`${page}: not in the sitemap`);
    try {
      const graph = JSON.parse(/<script type="application\/ld\+json"[^>]*>([\s\S]*?)<\/script>/.exec(html)[1])['@graph'];
      for (const type of ['TechArticle', 'BreadcrumbList']) if (!graph.some((one) => one['@type'] === type)) facts.push(`${page}: no ${type} data`);
    } catch {
      facts.push(`${page}: the page data for search engines cannot be read`);
    }
    // Code samples hold HTML of their own, and the picker and the lists around the text are not part of the outline.
    const main = visible.slice(visible.indexOf('<main')).replace(/<pre[\s\S]*?<\/pre>|data-code="[^"]*"/g, '');
    const levels = [...main.matchAll(/<h([1-6])[ >]/g)].map((match) => Number(match[1]));
    const article = levels.slice(levels.indexOf(1));
    if (levels.filter((level) => level === 1).length !== 1) outline.push(`${page}: ${levels.filter((level) => level === 1).length} main headings`);
    else if (article.some((level, index) => index && level > article[index - 1] + 1)) outline.push(`${page}: a heading skips a level`);
    for (const [, target] of main.matchAll(/<a\b[^>]*?\shref="([^"#]+)/g)) if (decode(target).startsWith(site.base)) {
      const { file: to } = land(decodeURI(decode(target).slice(site.base.length)));
      if (to && to !== file) linkedFrom.add(to);
    }
  }
  report('Titles, descriptions and data for search engines', own.length, facts);
  report('Headings in order, one main heading', own.length, outline);
  report('Pages that another page links to', own.length, own.filter((file) => !linkedFrom.has(file)).map((file) => relative(DIST, file)));

  let failed = 0;
  for (const { name, total, failures } of results) {
    failed += failures.length;
    console.log(`${failures.length ? 'FAIL' : 'ok  '} ${name}: ${total - failures.length} of ${total}`);
    for (const failure of failures.slice(0, SHOWN)) console.log(`       ${failure}`);
    if (failures.length > SHOWN) console.log(`       and ${failures.length - SHOWN} more`);
  }
  if (!existsSync(resolve(DIST, 'pagefind/pagefind.js'))) console.log('FAIL Search index is missing') || failed++;
  return failed;
}
