// Turns the synced sources into the pages, images and data files the site is built from.
import { cpSync, existsSync, mkdirSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { basename, dirname, extname, relative, resolve } from 'node:path';
import sharp from 'sharp';
import { parse as parseYaml, stringify as toYaml } from 'yaml';
import { imageStore } from './lib/images.mjs';
import { firstSentence, headingsOf, insertAbove, outsideFences, plainText, splitFrontmatter, stripTitle, translate } from './lib/markdown.mjs';
import { drawCards } from './lib/cards.mjs';
import { compareHtml, comparePlain, loadCompares } from './lib/compare.mjs';
import { plainPage } from './lib/plain.mjs';
import { readSummary } from './lib/nav.mjs';
import { newsList, newsPlain, releaseFeed, versionList, whatsNew, wrapReleases } from './lib/releases.mjs';
import { ENGINE, GENERATED, ROOT, SITE, site } from './lib/site.mjs';
import { dates, sectionFolder, sectionSettings } from './lib/sources.mjs';
import { crumbsOf, evenHeadings, readSearchTexts, relatedPages } from './lib/seo.mjs';
import { readStatus, stagesHtml, statusHtml, statusProblems } from './lib/status.mjs';
import { ticketReleases } from './lib/tickets.mjs';
import { loadSupport, supportHtml, supportPlain, supportProblems, supportStrip } from './lib/support.mjs';
import { loadPlans, planProblems, plansHtml, plansPage } from './lib/plans.mjs';
import { drawStage, loadStages, paint, paletteCss, stageHtml, symbolsFrom } from './lib/stage.mjs';
import { NEXT, compare, fillNext, nextWords, readReleases, versionMarker } from './lib/versions.mjs';

const CONTENT = resolve(ENGINE, 'src/content/docs');
const PUBLIC = resolve(ENGINE, 'public');
const HOME = `${site.url}${site.base}`;

const write = (file, text) => {
  mkdirSync(dirname(file), { recursive: true });
  writeFileSync(file, text);
};
export const walk = (folder) =>
  readdirSync(folder, { withFileTypes: true }).flatMap((entry) => (entry.isDirectory() ? walk(resolve(folder, entry.name)) : [resolve(folder, entry.name)]));

export async function prepare() {
  const problems = [];
  const changed = dates();
  for (const folder of [CONTENT, PUBLIC, GENERATED]) rmSync(folder, { recursive: true, force: true });

  mkdirSync(PUBLIC, { recursive: true });
  cpSync(resolve(SITE, 'theme/favicon.svg'), resolve(PUBLIC, 'favicon.svg'));

  // 1. Every page with its address.
  const nav = [];
  const pages = [];
  for (const section of site.sections) {
    const folder = sectionFolder(section);
    const summary = readSummary(readFileSync(resolve(folder, 'SUMMARY.md'), 'utf8'), section.path);
    nav.push({ id: section.id, label: section.label, path: section.path, groups: summary.groups });
    for (const page of summary.pages) {
      const file = resolve(folder, page.file);
      const { data, body } = splitFrontmatter(readFileSync(file, 'utf8'));
      const text = evenHeadings(stripTitle(body));
      pages.push({ ...page, section, file, folder, data, body: text, headings: headingsOf(text), date: changed[section.id][page.file] });
    }
  }
  // The page with every feature by plan is written here, and is then a page like any other.
  const plans = loadPlans(resolve(SITE, 'plans.yaml'));
  if (plans) {
    const { path, title, after, description } = plans.page;
    const spot = pages.findIndex((page) => page.path === after);
    const { section, group, folder } = pages[spot];
    const body = plansPage(plans, site.base);
    pages.splice(spot + 1, 0, { path, title, label: title, group, section, folder, file: resolve(folder, `${path.slice(1)}.md`), data: { description }, body, headings: headingsOf(body), own: true });
    const items = nav.find((one) => one.id === section.id).groups.find((one) => one.label === group).items;
    items.splice(items.findIndex((item) => item.path === after) + 1, 0, { label: title, path, items: [] });
  }
  const byPath = new Map(pages.map((page) => [page.path, page]));
  const byFile = new Map(pages.map((page) => [page.file, page]));

  const searchTexts = readSearchTexts(resolve(SITE, 'search.yaml'));
  for (const path of Object.keys(searchTexts)) if (!byPath.has(path) && path !== '/changelog/whats-new') problems.push(`search.yaml: ${path} is not a page.`);
  for (const page of pages) page.description = searchTexts[page.path]?.description ?? page.data.description ?? firstSentence(page.body);

  // 2. Forwarding addresses: the ones in our repos plus the ones only GitBook knew.
  const redirects = {};
  for (const section of site.sections) {
    const settings = sectionSettings(section);
    if (!settings || !existsSync(settings)) continue;
    const folder = sectionFolder(section);
    for (const [from, to] of Object.entries(parseYaml(readFileSync(settings, 'utf8')).redirects ?? {})) {
      const [target, hash] = to.split('#');
      const page = byFile.get(resolve(folder, target)) ?? byPath.get(`${section.path}/${target}`);
      if (!page) problems.push(`Redirect ${from} points at ${to}, which is not a page.`);
      else redirects[`${section.path}/${from}`] = page.path + (hash ? `#${hash}` : '');
    }
  }
  for (const [from, to] of Object.entries(site.redirects ?? {})) redirects[`/${from}`] = `/${to}`;
  // GitBook also answers on a page's file path, so those addresses keep working too.
  for (const page of pages) redirects[`${page.section.path}/${page.file.slice(page.folder.length + 1).replace(/(\/?README)?\.md$/, '')}`.replace(/\/$/, '')] ??= page.path;
  for (const from of Object.keys(redirects)) if (byPath.has(from)) delete redirects[from];

  // 3. Releases of every product.
  const changelog = site.sections.find((section) => section.id === 'changelog');
  const releases = {};
  const releasePage = {};
  for (const product of site.products) {
    const page = pages.find((one) => one.section === changelog && one.file === resolve(one.folder, product.changelog));
    releases[product.id] = readReleases(page.body);
    releasePage[product.id] = page;
    page.product = product;
  }
  // "Next release" notes get their version as soon as the changelog has it.
  const named = site.products.map(({ id, names }) => ({ id, names, list: releases[id] }));
  const waiting = [];
  // Reading the history of the code takes a moment, so only when a page asks for it.
  const tickets = pages.some((page) => /\{version:\s*(?:[A-Z]{2,}-|#)\d+\s*\}/.test(page.body)) ? ticketReleases() : {};
  const sayNext = nextWords(site.products);
  for (const page of pages) {
    if (page.section === changelog) continue;
    page.body = outsideFences(page.body, (run) =>
      fillNext(run, named, ({ words, product, wrong, parts }) => {
        if (parts) return problems.push(`${page.path || '/'}: ${words} came out in ${parts.join(' and ')}. The page says ${parts[0]}. Name the pull request, like {version: #1234}, when a later one is right.`);
        waiting.push({ page: page.path || '/', product, words });
        if (wrong) problems.push(`${page.path || '/'}: the note {version: ${words}} ${wrong}.`);
      }, tickets),
    );
    if (page.headings.some((heading) => heading.text.includes('{version:'))) problems.push(`${page.path || '/'}: a {version: ...} note cannot be in a heading.`);
  }
  const labelOf = (id) => site.products.find((product) => product.id === id)?.label ?? '';
  const strange = (product, version) => problems.push(`${marking}: ${labelOf(product)} ${version} was never released.`);
  let marking;
  const address = (path) => (site.base + path).replace(/\/$/, '') || '/';
  const mark = versionMarker({ products: site.products, releases, address: (product) => address(releasePage[product].path), forget: site.versions?.forget, strange });

  if (plans) problems.push(...planProblems(plans, byPath));

  // 4. Pictures and stages.
  const images = imageStore({ publicFolder: PUBLIC, base: site.base, cache: resolve(ROOT, '.cache/images') });
  const files = site.sections.flatMap((section) => walk(sectionFolder(section)));
  const symbols = symbolsFrom(files.filter((file) => file.endsWith('.svg')).map((file) => readFileSync(file, 'utf8')));
  write(resolve(GENERATED, 'diagrams.css'), paletteCss());
  const stages = [];
  for (const { id, stage, error, places, after } of loadStages(resolve(SITE, 'stages'))) {
    if (error) {
      problems.push(error);
      continue;
    }
    const picture = drawStage(stage, symbols);
    write(resolve(PUBLIC, `_media/stage-${id}.svg`), paint(picture, 'light'));
    write(resolve(PUBLIC, `_media/stage-${id}-dark.svg`), paint(picture, 'dark'));
    stages.push({ card: { svg: paint(picture, 'dark'), size: stage.size }, id, places, after, html: stageHtml(stage, symbols, `${site.base}/_media/stage-${id}.svg`, `${site.base}/_media/stage-${id}-dark.svg`), used: 0 });
    problems.push(...new Set(stage.warnings));
  }

  const compares = loadCompares(resolve(SITE, 'compares'));
  for (const { error, warnings } of compares) problems.push(...(error ? [error] : warnings));
  // A before and after block brings its own heading too, on every page it is on.
  for (const one of compares.filter((other) => !other.error))
    one.places = [one.above].flat().filter((place) => {
      const headings = byPath.get(place.page)?.headings ?? [];
      const spot = headings.findIndex((heading) => heading.id === place.heading);
      if (spot < 0) problems.push(`Compare ${one.id}: ${place.page} has no heading #${place.heading}.`);
      else headings.splice(spot, 0, { depth: 2, text: one.heading, id: one.anchor });
      return spot >= 0;
    });

  // A support table brings its own heading, so it is in the list on the right and has an address.
  const tables = loadSupport(resolve(SITE, 'support'));
  for (const table of tables) {
    const wrong = supportProblems(table, byPath);
    problems.push(...wrong);
    table.page = wrong.some((line) => /has to be|not a page/.test(line)) || table.error ? null : byPath.get(table.above?.page);
    const spot = table.page?.headings.findIndex((heading) => heading.id === table.above.heading) ?? -1;
    if (spot < 0) problems.push(`Support ${table.id}: "above" names no page and heading.`);
    else table.page.headings.splice(spot, 0, { depth: 2, text: table.title, id: table.id });
    table.spot = spot;
  }

  const loose = (id) => id.toLowerCase().replace(/[^a-z0-9]/g, '');
  // Finds the heading an anchor means, also when it uses an older spelling or moved to a sibling page.
  function findAnchor(page, hash) {
    if (page.headings.some((heading) => heading.id === hash) || page.body.includes(`id="${hash}"`)) return { page, hash };
    const wanted = new Set([loose(hash), loose(`root-${hash}`), loose(`id-${hash}`), loose(hash.slice(0, 100))]);
    for (const candidate of [page, ...pages.filter((other) => other.section === page.section && other !== page && page.section.id === 'config')]) {
      const found = candidate.headings.find((heading) => heading.id === hash || wanted.has(loose(heading.id)));
      if (found) return { page: candidate, hash: found.id };
    }
    return null;
  }

  // Every full address these docs have had, so a full link to a page is checked like a short one.
  const hosts = [site.url, ...(site.also ?? [])].map((host) => host + site.base);
  const ownAddress = (link) => {
    const target = link.replace(/^http:/, 'https:');
    const host = hosts.find((one) => target.startsWith(one) && /^([/#?]|$)/.test(target.slice(one.length)));
    return host ? `docs:${target.slice(host.length)}` : link;
  };

  function linkFrom(page) {
    return (target) => {
      target = site.fixes?.[page.path]?.[target] ?? site.fixes?.['*']?.[target] ?? target;
      if (target.startsWith(`${site.base}/`) || target === site.base) target = site.url + target;
      const clean = ownAddress(target);
      let rest = clean;
      let destination;
      if (clean.startsWith('docs:')) {
        rest = clean.slice(5);
      } else if (/^([a-z][\w+.-]*:|\/\/)/i.test(target)) return target;
      const [rawPath, hash] = rest.split('#');
      const path = decodeURI(rawPath.split('?')[0]);
      if (clean.startsWith('docs:')) {
        const plain = path.replace(/\/$/, '');
        destination = byPath.get(plain);
        const forward = !destination && redirects[plain];
        if (forward) {
          const [to, toHash] = forward.split('#');
          destination = byPath.get(to);
          if (!hash && toHash) return `${address(to)}#${toHash}`;
        }
        if (!destination && /\.\w+$/.test(plain)) return address(plain);
        if (!destination) {
          problems.push(`${page.path || '/'}: link to ${target} has no page.`);
          return target;
        }
      } else if (!path) destination = page;
      else {
        const file = resolve(dirname(page.file), path);
        destination = byFile.get(file) ?? byFile.get(resolve(file, 'README.md')) ?? byFile.get(`${file}.md`);
        if (!destination) {
          if (existsSync(file) && extname(file) && extname(file) !== '.md') return images.get(file)?.src ?? target;
          problems.push(`${page.path || '/'}: link to ${target} has no page.`);
          return target;
        }
      }
      if (!hash) return address(destination.path);
      const anchor = findAnchor(destination, decodeURIComponent(hash));
      if (!anchor) {
        problems.push(`${page.path || '/'}: link to ${target} names a heading that does not exist.`);
        return `${address(destination.path)}#${hash}`;
      }
      return anchor.page === page ? `#${anchor.hash}` : `${address(anchor.page.path)}#${anchor.hash}`;
    };
  }

  // 5. Images first, because sizing them is slow and the pages need the result.
  const wantedImages = new Map();
  for (const page of pages)
    outsideFences(page.body, (run) => {
      const targets = [...run.matchAll(/!\[(?:\\.|[^\]\\])*\]\((?:<([^>]+)>|([^\s)]+))/g), ...run.matchAll(/<(?:img|a)\b[^>]*?\b(?:src|href)=(?:")([^"]+\.(?:png|svg|jpe?g|gif|webp))"/g)];
      for (const [, one, two] of targets) {
        const target = one ?? two;
        if (/^https?:/.test(target)) continue;
        const file = resolve(dirname(page.file), decodeURI(target));
        if (existsSync(file)) wantedImages.set(file, page.section.id);
        else problems.push(`${page.path || '/'}: image ${target} does not exist.`);
      }
      return run;
    });
  for (const [file, section] of wantedImages) await images.add(file, section);

  // 6. The pages themselves.
  // Links inside a text say which pages belong together. The changelogs would drown everything else.
  const readable = pages.filter((page) => page.section !== changelog);
  const linked = new Set(readable.flatMap((page) => [...page.body.matchAll(/\]\(([^)\s#]+)/g)].map(([, target]) => byFile.get(resolve(dirname(page.file), decodeURI(target)))?.path).filter((path) => path !== undefined && path !== page.path)));
  const related = relatedPages(readable, linked);
  const mentions = {};
  for (const page of pages) {
    const link = linkFrom(page);
    marking = page.path || '/';
    const found = [];
    const state = {};
    const image = (target, alt) => {
      if (/^https?:/.test(target)) return { src: target, html: `<img src="${target}" alt="${alt ?? ''}" loading="lazy">` };
      // A crowded picture may be replaced by several stages, shown one after the other.
      const instead = stages.filter((one) => one.places.includes(basename(decodeURI(target))));
      if (instead.length) {
        for (const stage of instead) stage.used++;
        page.picture ??= instead[0].card;
        return { html: instead.map((one) => one.html).join('\n\n'), src: `${site.base}/_media/stage-${instead[0].id}.svg` };
      }
      const entry = images.get(resolve(dirname(page.file), decodeURI(target)));
      if (!entry) return { src: target, html: '' };
      return { src: entry.src, html: images.html(entry, alt && plainText(alt)) };
    };
    let text = translate(page.body, {
      resolve: { link, image },
      markVersions: page.section === changelog ? null : (run) => mark(run, found, state),
    });
    for (const stage of stages.filter((one) => one.after?.page === page.path)) {
      const spot = text.indexOf(`{#${stage.after.heading}}`);
      if (spot < 0) problems.push(`Stage ${stage.id}: ${page.path} has no heading #${stage.after.heading}.`);
      else {
        const end = text.indexOf('\n', spot);
        text = `${text.slice(0, end)}\n\n${stage.html}\n${text.slice(end)}`;
        stage.used++;
        page.picture ??= stage.card;
      }
    }
    // Before and after blocks go right above their heading, in the page and in its plain copy.
    let plainBody = page.body;
    for (const one of compares) {
      const place = one.places?.find((other) => other.page === page.path);
      if (!place) continue;
      const start = text.lastIndexOf('\n', text.indexOf(`{#${place.heading}}`)) + 1;
      text = `${text.slice(0, start)}## ${one.heading} {#${one.anchor}}\n\n${compareHtml(one)}\n\n${text.slice(start)}`;
      plainBody = insertAbove(plainBody, place.heading, `## ${one.heading}\n\n${comparePlain(one)}`);
    }
    for (const table of tables.filter((one) => one.page === page && one.spot >= 0)) {
      const start = text.lastIndexOf('\n', text.indexOf(`{#${table.above.heading}}`)) + 1;
      text = `${text.slice(0, start)}## ${table.title} {#${table.id}}\n\n${supportHtml(table, address)}\n\n${text.slice(start)}`;
      plainBody = insertAbove(plainBody, table.above.heading, `## ${table.title}\n\n${supportPlain(table)}`);
    }
    for (const table of tables) if (table.page && table.strip && table.rows.some((row) => row.page === page.path)) text = `${supportStrip(table, page.path, address)}\n\n${text.trimStart()}`;
    if (page.path === plans?.page.path) text = plansHtml(plans, address);
    if (site.status?.page === page.path) {
      const now = readStatus(text);
      const wrong = statusProblems(now, site.status.order, page.path);
      problems.push(...wrong);
      if (!wrong.length) text = `${statusHtml(now)}\n\n${text.trimStart().replace(now.source, () => `<details class="mb-as-table"><summary>Show the table</summary>\n\n${now.source.replace(/^[ \t]+/gm, '')}\n</details>\n\n`)}`;
    }
    if (site.status?.stages === page.path) {
      const steps = site.status.order.map((name) => page.headings.find((heading) => heading.text.split(' ')[0] === name)).filter(Boolean);
      const says = (heading) => plainText(page.body.slice(page.body.indexOf(`## ${heading.text}`) + heading.text.length + 3)).replace(/\s+/g, ' ').trim().split(/(?<=\.) /)[0];
      const matrix = byPath.get(site.status.page);
      if (steps.length) text = `${stagesHtml(steps.map((heading) => ({ name: heading.text, id: heading.id, says: says(heading) })), { title: matrix.title, href: address(matrix.path) })}\n\n${text.trimStart()}`;
    }
    text = text.replace(/^([ \t>]*(?:`{3,}|~{3,}))(\w+)/gm, (_, fence, language) => fence + language.toLowerCase());
    // Pictures above the first heading are on the screen at once, so they load at once.
    const top = text.search(/^## /m);
    if (top > 0) text = text.slice(0, top).replaceAll(' loading="lazy"', '') + text.slice(top);
    if (page.product) text = wrapReleases(text, page.product);
    page.pictures = [...new Set([...text.matchAll(/src="([^"]*\/_media\/[^"]+)"/g)].map(([, src]) => src))];
    const searchTitle = site.newTitles === false ? undefined : searchTexts[page.path]?.title;
    mentions[page.path] = found;
    const trail = page.path && [page.section.path || page.group ? page.section.label : null, page.group].filter(Boolean);
    const suffix = page.section.path ? ` | ${page.section.path === page.path && page.section.id === 'guides' ? '' : `${page.section.label} | `}` : ' | ';
    write(
      resolve(CONTENT, `${page.path.slice(1) || 'index'}.md`),
      `---\n${toYaml({
        title: page.title,
        description: page.description || undefined,
        editUrl: page.section.edit && !page.own ? page.section.edit + relative(page.folder, page.file) : false,
        lastUpdated: page.date ? new Date(`${page.date}T00:00:00Z`) : undefined,
        tableOfContents: { minHeadingLevel: 2, maxHeadingLevel: page.product ? 2 : page.section.id === 'config' ? 3 : 4 },
        mb: { path: page.path, section: page.section.id, trail: trail || [], tags: page.data.tags ?? [], browserTitle: searchTitle ? `${searchTitle} | ${site.name}` : `${page.title}${suffix}${site.name}`, crumbs: crumbsOf(nav, page), related: (related.get(page.path) ?? []).map((one) => ({ title: searchTexts[one.path]?.title ?? one.title, path: one.path, description: one.description, section: one.section.label })), product: page.product?.id, versions: found, toc: page.product && versionList(releases[page.product.id]) },
      })}---\n${text}\n`,
    );
    write(resolve(PUBLIC, `${page.path.slice(1) || 'index'}.md`), plainPage({ ...page, body: sayNext(plainBody) }, (target) => new URL(link(target), HOME + page.path).href));
  }
  for (const stage of stages) if (!stage.used) problems.push(`Stage ${stage.id} is not used on any page.`);

  // 7. What's new, across all products.
  const news = whatsNew({ products: site.products, releases, address, releasePage });
  write(
    resolve(CONTENT, 'changelog/whats-new.md'),
    `---\n${toYaml({ title: "What's new", description: searchTexts['/changelog/whats-new']?.description, editUrl: false, tableOfContents: { minHeadingLevel: 2, maxHeadingLevel: 2 }, mb: { path: '/changelog/whats-new', section: 'changelog', trail: ['Changelog'], tags: [], crumbs: [{ name: 'Changelog', path: '/changelog' }], browserTitle: `${searchTexts['/changelog/whats-new']?.title ?? "What's new"} | ${site.name}`, versions: [], toc: newsList({ products: site.products, releases }) } })}---\n${news}\n`,
  );
  write(resolve(PUBLIC, 'changelog/whats-new.md'), `# What's new\n\n${newsPlain({ products: site.products, releases, releasePage, home: HOME })}\n`);
  nav.find((section) => section.id === 'changelog').groups[0].items.unshift({ label: "What's new", path: '/changelog/whats-new', items: [], isNew: true });
  write(resolve(PUBLIC, 'changelog/rss.xml'), releaseFeed({ products: site.products, releases, releasePage, home: HOME, name: site.name }));

  // The picture of each page for links shared in Slack and elsewhere. Pages without a diagram show the logo, changelogs their newest version.
  const dark = (name) => paint(`var(--d-${name})`, 'dark');
  await drawCards(
    [
      ...pages.map((page) => ({ file: `${page.path.slice(1) || 'index'}.png`, title: page.title, description: page.description, label: [page.section.label, page.group].filter(Boolean).join(' / '), color: dark(page.section.color), picture: page.picture, big: page.product && releases[page.product.id][0].version })),
      { file: 'changelog/whats-new.png', title: "What's new", description: `The latest releases of ${site.products.map((one) => one.label).join(', ')} in one list.`, label: changelog.label, color: dark(changelog.color) },
    ].map((card) => ({ ...card, logo: readFileSync(resolve(SITE, 'theme/logo.svg'), 'utf8').replace(/^[\s\S]*?<svg[^>]*>|<\/svg>\s*$/g, '') })),
    {
      fonts: Object.fromEntries(Object.entries(site.cards).map(([family, weights]) => [family, Object.fromEntries(Object.entries(weights).map(([weight, file]) => [weight, resolve(SITE, 'theme/fonts', file)]))])),
      theme: { paper: dark('paper'), dots: dark('dots'), text: dark('text'), soft: dark('soft'), symbols: symbols.mirrord, mark: (x, y) => `<use href="#mirrord" xlink:href="#mirrord" x="${x - 80}" y="${y - 143}" width="160" height="286"/>` },
      folder: resolve(PUBLIC, '_cards'),
      cache: resolve(ROOT, '.cache/cards'),
    },
  );

  // 8. Data for the page parts, and files for search engines and AI tools.
  const versionData = Object.fromEntries(site.products.map((product) => [product.id, { label: product.label, path: address(releasePage[product.id].path), releases: releases[product.id].map(({ version, date }) => [version, date]) }]));
  const said = new Intl.DateTimeFormat('en', { month: 'short', day: 'numeric', timeZone: 'UTC' });
  const [lately] = site.products.map((product) => ({ label: product.short ?? product.label, ...releases[product.id][0] })).sort((a, b) => b.date.localeCompare(a.date));
  for (const section of nav) {
    const { pins = [], groups = {} } = site.sections.find((one) => one.id === section.id);
    section.pins = pins.map((pin) => ({ ...pin, note: pin.note === 'newest release' ? `${lately.label} ${lately.version}, ${said.format(new Date(lately.date))}` : pin.note }));
    for (const pin of pins) if (!byPath.has(pin.page) && pin.page !== '/changelog/whats-new') problems.push(`metalbook.yaml: the pin ${pin.page} is not a page.`);
    for (const label of Object.keys(groups)) if (!section.groups.some((group) => group.label === label)) problems.push(`metalbook.yaml: the menu of ${section.label} has no group called "${label}".`);
    for (const group of section.groups) Object.assign(group, groups[group.label]);
  }
  write(resolve(GENERATED, 'nav.json'), JSON.stringify(nav));
  write(resolve(GENERATED, 'latest.json'), JSON.stringify(Object.fromEntries(Object.entries(versionData).map(([id, one]) => [id, { label: one.label, latest: one.releases[0][0] }]))));
  // The smallest version a page asks for before its first heading, or under "Prerequisites".
  const needs = {};
  for (const [path, found] of Object.entries(mentions))
    for (const one of found) {
      if (one.older || !one.needs || (one.heading && !/prerequisite|requirement|before you/i.test(one.section))) continue;
      const page = (needs[path || '/'] ??= {});
      if (!page[one.product] || compare(one.version, page[one.product]) < 0) page[one.product] = one.version;
    }
  write(resolve(PUBLIC, '_data/versions.json'), JSON.stringify({ ...versionData, pages: needs }));
  write(resolve(PUBLIC, '_data/anchors.json'), JSON.stringify(Object.fromEntries(pages.map((page) => [address(page.path), page.headings.map((heading) => heading.id)]))));
  write(resolve(PUBLIC, 'redirects.json'), JSON.stringify(redirects, null, 1));
  write(resolve(PUBLIC, '_redirects'), Object.entries(redirects).map(([from, to]) => `${site.base}${from} ${address(to.split('#')[0])}${to.includes('#') ? `#${to.split('#')[1]}` : ''} 301`).join('\n') + '\n');
  write(resolve(PUBLIC, 'robots.txt'), site.published ? `User-agent: *\nAllow: /\nSitemap: ${HOME}/sitemap.xml\n` : 'User-agent: *\nDisallow: /\n');
  const newest = Object.values(releases).map((list) => list[0].date).sort().at(-1);
  const places = [...pages, { path: '/changelog/whats-new', date: newest, pictures: [] }];
  write(resolve(PUBLIC, 'sitemap.xml'), `<?xml version="1.0" encoding="UTF-8"?>\n<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9" xmlns:image="http://www.google.com/schemas/sitemap-image/1.1">\n${places.map((page) => `<url><loc>${HOME}${page.path}</loc>${page.date ? `<lastmod>${page.date}</lastmod>` : ''}${page.pictures.map((src) => `<image:image><image:loc>${site.url}${src}</image:loc></image:image>`).join('')}</url>`).join('\n')}\n</urlset>\n`);
  // Rules for the web server, in the form Cloudflare Pages and Netlify read. Files with a hash in their name never change.
  // The Markdown copies are for AI tools. Google would see them as a second copy of each page.
  write(resolve(PUBLIC, '_headers'), [`${site.base}/_astro/*\n  Cache-Control: public, max-age=31536000, immutable`, `${site.base}/_media/*\n  Cache-Control: public, max-age=86400`, `${site.base}/_cards/*\n  Cache-Control: public, max-age=86400`, `${site.base}/*.md\n  X-Robots-Tag: noindex`, `${site.base}/llms*\n  X-Robots-Tag: noindex`].join('\n') + '\n');
  for (const [name, size] of [['apple-touch-icon.png', 180], ['icon-192.png', 192]]) write(resolve(PUBLIC, name), await sharp(readFileSync(resolve(SITE, 'theme/favicon.svg')), { density: 600 }).resize(size, size).flatten({ background: '#ffffff' }).png().toBuffer());
  const outline = nav.map((section) => `## ${section.label}\n\n${pages.filter((page) => page.section.id === section.id).map((page) => `- [${page.title}](${HOME}${page.path || '/index'}.md)${page.description ? `: ${page.description.replace(/\s+/g, ' ')}` : ''}`).join('\n')}`);
  write(resolve(PUBLIC, 'llms.txt'), `# ${site.name}\n\n${outline.join('\n\n')}\n`);
  write(resolve(PUBLIC, 'llms-full.txt'), pages.filter((page) => page.section.id !== 'changelog').map((page) => readFileSync(resolve(PUBLIC, `${page.path.slice(1) || 'index'}.md`), 'utf8')).join('\n\n---\n\n'));

  for (const [path, found] of Object.entries(mentions)) {
    for (const { product, version } of found.filter((one) => one.waiting && one.version !== NEXT)) problems.push(`${path || '/'}: ${labelOf(product)} ${version} is a guess, it is not released yet. Write {version: ...} with the ticket or pull request instead.`);
  }
  const unique = [...new Set(problems)];
  write(resolve(GENERATED, 'problems.json'), JSON.stringify(unique, null, 1));
  console.log(`${pages.length + 1} pages, ${images.all.size} images, ${stages.length} stages, ${Object.values(mentions).flat().length} version badges, ${Object.keys(redirects).length} redirects`);
  for (const problem of unique) console.log(`  ! ${problem}`);
  // What the docs promise and the changelogs do not have yet. A line that stays here for long has a typo or missed its release.
  const promised = waiting.map(({ page, product, words }) => `${page}: next ${labelOf(product)} release, "${words}"`);
  if (promised.length) console.log(`Not released yet, ${promised.length} notes:\n${[...new Set(promised)].map((line) => `  - ${line}`).join('\n')}`);
  return unique;
}
