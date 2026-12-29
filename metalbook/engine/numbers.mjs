// Finds versions that were guessed before the release and turned out wrong, and fills in the {version: ...} notes that are out by now.
// The change is a patch. The docs themselves are not touched.
import { execFile } from 'node:child_process';
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { promisify } from 'node:util';
import { outsideFences } from './lib/markdown.mjs';
import { readSummary } from './lib/nav.mjs';
import { patches } from './lib/patch.mjs';
import { ROOT, site } from './lib/site.mjs';
import { sectionFolder } from './lib/sources.mjs';
import { TICKET, ticketReleases } from './lib/tickets.mjs';
import { NEXT, fillNext, readReleases, versionMarker } from './lib/versions.mjs';

const GUESS_DAYS = 7; // a number written this many days after its release can still be a guess, because a docs change waits for its review
const DAY = 86400000;
const AT_ONCE = 6; // git programs that run side by side
const run = promisify(execFile);
const git = async (repo, ...args) => (await run('git', ['-C', resolve(ROOT, repo), ...args], { maxBuffer: 1 << 28 })).stdout;
const NUMBER = /\d+\.\d+\.\d+/g;

// Who wrote each line: commit and day, one entry per line.
async function authors({ repo, ref, folder }, file) {
  const lines = [];
  let commit;
  let day;
  for (const line of (await git(repo, 'blame', '--line-porcelain', ref, '--', `${folder}/${file}`)).split('\n')) {
    if (/^[0-9a-f]{40} /.test(line)) commit = line.slice(0, 40);
    else if (line.startsWith('committer-time ')) day = Number(line.slice(15)) * 1000;
    else if (line.startsWith('\t')) lines.push({ text: line.slice(1), repo, folder, file, commit, day });
  }
  return lines;
}

export async function checkNumbers() {
  const changelog = site.sections.find((section) => section.id === 'changelog');
  const releases = Object.fromEntries(site.products.map((product) => [product.id, readReleases(readFileSync(resolve(sectionFolder(changelog), product.changelog), 'utf8'))]));
  const tickets = ticketReleases();
  const named = site.products.map(({ id, names }) => ({ id, names, list: releases[id] }));
  const label = (id) => site.products.find((product) => product.id === id).label;
  const dayOf = (product, version) => Date.parse(releases[product].find((one) => one.version === version)?.date ?? '9999-01-01');
  const mark = versionMarker({ products: site.products, releases, address: () => '', remove: () => {}, forget: 1200 });
  const patch = patches('version-numbers');
  const messages = new Map();
  const about = async ({ repo, folder, file, commit }) => {
    const key = `${commit} ${file}`;
    if (!messages.has(key)) {
      // A number that the change also took away was only moved.
      const removed = (await git(repo, 'show', '--format=', '-U0', commit, '--', `${folder}/${file}`)).split('\n').filter((line) => /^-(?!--)/.test(line));
      messages.set(key, { tickets: [...new Set((await git(repo, 'show', '-s', '--format=%B', commit)).match(TICKET))], moved: new Set(removed.flatMap((line) => line.match(NUMBER) ?? [])) });
    }
    return messages.get(key);
  };
  const wrong = [];
  const unsure = [];
  const moved = [];
  let filled = 0;
  let checked = 0;
  for (const section of site.sections.filter((one) => one !== changelog && one.source.repo)) {
    const { source } = section;
    const folder = sectionFolder(section);
    const pages = readSummary(readFileSync(resolve(folder, 'SUMMARY.md'), 'utf8'), section.path).pages.entries();
    const work = async () => {
      for (const [order, { file: full, path }] of pages) {
        const file = full.replace(`${folder}/`, '');
        const before = readFileSync(resolve(folder, file), 'utf8');
        let after = outsideFences(before, (run) =>
          run.replace(/^.*\{version:.*$/gm, (line) =>
            line.replace(/\{version:[^}]*\}/g, (note, offset) => {
              const said = fillNext(line.slice(0, offset + note.length), named, () => {}, tickets).slice(offset - line.length || undefined);
              const version = said.match(NUMBER)?.at(-1);
              if (!version || version === NEXT) return note;
              filled++;
              return `\`${version}\``;
            }),
          ),
        );
        if (before.match(NUMBER)) {
          const lines = after.split('\n');
          const written = await authors(source, file);
          // The page may have edits that are not committed yet, or git may have a newer one than the last sync. Then the lines do not line up.
          const same = written.map((line) => line.text).join('\n') === before.replace(/\n$/, '');
          if (!same) moved.push(path || '/');
          // The docs moved here from another repository, which still knows who wrote the older lines.
          let older;
          // A page that is new since the move has no older lines.
          const earlier = async () => (older ??= new Map((await authors(source.before, file).catch(() => [])).map((line) => [line.text, line])));
          for (const [index, author] of (same ? written : []).entries()) {
            const found = [];
            mark(author.text, found, {});
            const from = source.before && author.commit.startsWith(source.before.until) ? (await earlier()).get(author.text) : author;
            if (!found.length || !from) continue;
            const { tickets: mine, moved: carried } = await about(from);
            for (const { product, version } of found) {
              if (carried.has(version) || dayOf(product, version) < from.day - GUESS_DAYS * DAY) continue;
              const facts = mine.map((ticket) => ({ ticket, ...tickets[product]?.[ticket] })).filter((one) => one.releases?.length);
              if (!facts.length) continue;
              checked++;
              const real = [...new Set(facts.flatMap((one) => one.releases))];
              // "3.245.0 to 3.247.0" ends with the last release before the change.
              const ends = new RegExp(`\\b(?:to|through|until)\\s+[\`*v]*${version.replaceAll('.', '\\.')}`).test(author.text);
              if (real.includes(version) || ends) continue;
              const line = { order: [section.id, order, index], where: `${path || '/'}, line ${index + 1}`, says: `${label(product)} ${version}`, real, tickets: facts.map((one) => one.ticket).join(', '), text: author.text.trim() };
              // A ticket may have come out in parts, and one number may belong to two products on a line.
              const clear = real.length === 1 && found.filter((one) => one.version === version).every((one) => one.product === product);
              (clear ? wrong : unsure).push(line);
              if (clear) lines[index] = lines[index].replaceAll(version, real[0]);
            }
          }
          after = lines.join('\n');
        }
        if (after !== before) patch.add(section, file, before, after);
      }
    };
    await Promise.all(Array.from({ length: AT_ONCE }, work));
  }
  for (const list of [wrong, unsure]) list.sort((a, b) => a.order[0].localeCompare(b.order[0]) || a.order[1] - b.order[1] || a.order[2] - b.order[2]);
  const say = (list) => [...new Set(list.map((one) => `  ${one.where}\n      says ${one.says}, but ${one.tickets} came out in ${one.real.join(' and ')}\n      ${one.text.slice(0, 150)}`))].join('\n');
  console.log(`${checked} numbers were written around their release and can be checked with a ticket.`);
  if (wrong.length) console.log(`\nThese look wrong:\n${say(wrong)}`);
  if (unsure.length) console.log(`\nThese need a person, because the ticket came out in parts or the line names two products:\n${say(unsure)}`);
  if (filled) console.log(`\n${filled} {version: ...} notes are out and get their version.`);
  if (moved.length) console.log(`\nNumbers are only checked on pages that are the same as in git. ${moved.length} pages differ, and only got their notes filled in: ${moved.slice(0, 5).join(', ')}`);
  const files = patch.write();
  if (files.length) console.log(`\nThe change is in:\n${files.join('\n')}\nRead it, then run "git apply" with it on that branch of the docs repository.`);
  return wrong.length;
}
