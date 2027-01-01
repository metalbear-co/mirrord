// Which release first held the code of a ticket. Git knows: a commit that names the ticket is part of every release after it.
import { execFileSync } from 'node:child_process';
import { existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { ROOT, site } from './site.mjs';
import { compare } from './versions.mjs';

const CACHE = resolve(ROOT, '.cache/tickets.json');
export const TICKET = new RegExp(`\\b(?:${site.tickets ?? '[A-Z]{2,}-\\d+'})\\b`, 'g');
export const git = (repo, ...args) => execFileSync('git', ['-C', resolve(ROOT, repo), ...args], { maxBuffer: 1 << 29, stdio: ['ignore', 'pipe', 'ignore'] }).toString();

// { operator: { "INT-1606": { releases: ["3.248.0"] }, "#3212": { releases: ["3.244.0"] } } }, oldest release first. A key with no releases waits for one.
export function ticketReleases() {
  const sources = site.products.filter((product) => product.code && existsSync(resolve(ROOT, product.code.repo)));
  const tagsOf = Object.fromEntries(sources.map(({ id, code }) => [id, git(code.repo, 'tag').split('\n').filter((tag) => /^\d+\.\d+\.\d+$/.test(tag)).sort(compare)]));
  const key = JSON.stringify(sources.map(({ id, code }) => [id, code, git(code.repo, 'rev-parse', code.ref).trim(), tagsOf[id].length, tagsOf[id].at(-1)]));
  if (existsSync(CACHE)) {
    const kept = JSON.parse(readFileSync(CACHE, 'utf8'));
    if (kept.key === key) return kept.found;
  }
  const found = {};
  for (const { id, code } of sources) {
    const release = new Map();
    let last;
    for (const tag of tagsOf[id]) {
      for (const commit of git(code.repo, 'rev-list', tag, ...(last ? [`^${last}`] : [])).split('\n')) if (commit && !release.has(commit)) release.set(commit, tag);
      last = tag;
    }
    const mine = (found[id] = {});
    const noted = new Set();
    if (code.notes) {
      let commit;
      for (const line of git(code.repo, 'log', code.ref, '--format=@%H', '--name-only', '--diff-filter=A', '--', code.notes).split('\n')) {
        if (line.startsWith('@')) commit = line.slice(1);
        else if (/\.md$/.test(line) && !/\.internal\.md$/.test(line)) noted.add(commit);
      }
    }
    // A commit that only changes the docs says nothing about when the code came out.
    for (const entry of git(code.repo, 'log', code.ref, '--format=%H%x01%B%x02', '--', '.', ...(code.skip ?? []).map((folder) => `:!${folder}`)).split('\x02')) {
      const [commit, message] = entry.trim().split('\x01');
      if (!message) continue;
      // Tests and follow-up chores name the ticket too. Only a commit with a changelog note for users counts.
      const told = !code.notes || noted.has(commit);
      const pull = /\(#(\d+)\)$/.exec(message.split('\n')[0].trim())?.[1];
      for (const name of new Set([...(told ? (message.match(TICKET) ?? []) : []), ...(pull ? [`#${pull}`] : [])])) {
        const one = (mine[name] ??= { releases: [] });
        if (release.has(commit) && !one.releases.includes(release.get(commit))) one.releases.push(release.get(commit));
      }
    }
    for (const one of Object.values(mine)) one.releases.sort(compare);
  }
  mkdirSync(resolve(CACHE, '..'), { recursive: true });
  writeFileSync(CACHE, JSON.stringify({ key, found }));
  return found;
}
