// Finds the folder of each section. One that lives on another branch or in another repository is copied out of git into .sources/.
import { execFileSync, spawnSync } from 'node:child_process';
import { existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { ROOT, SOURCES, site } from './site.mjs';

const git = (repo, ...args) => execFileSync('git', ['-C', repo, ...args], { maxBuffer: 1 << 28 });

// The checkout whose files are read as they are: the one of --work, or this one for a section that names HEAD.
const checkout = ({ source }) => (source.repo && process.env.METALBOOK_WORK) || (source.ref === 'HEAD' && resolve(ROOT, source.repo));

export function sectionFolder(section) {
  const folder = checkout(section) && resolve(checkout(section), section.source.folder);
  return folder && existsSync(folder) ? folder : resolve(SOURCES, section.id, section.source.folder);
}
export const sectionSettings = (section) =>
  section.source.settings && resolve(section.source.ref === 'HEAD' ? resolve(ROOT, section.source.repo) : resolve(SOURCES, section.id), section.source.settings);

// The newest commits and release tags of every repository the site reads. No branch or file of a checkout changes.
function fetchAll() {
  const refs = new Map();
  for (const { repo, ref } of [...site.sections.map((section) => section.source), ...site.products.map((product) => product.code)].filter((one) => one?.repo && existsSync(resolve(ROOT, one.repo)))) {
    const known = refs.get(repo) ?? new Set();
    if (ref !== 'HEAD') known.add(`+refs/heads/${ref.split('/')[1]}:refs/remotes/${ref}`);
    refs.set(repo, known);
  }
  for (const [name, wanted] of refs) {
    const repo = resolve(ROOT, name);
    // A build server often clones only the newest commit, but the date of a page and the release of a ticket need the whole history.
    const shallow = git(repo, 'rev-parse', '--is-shallow-repository').toString().trim() === 'true';
    const history = shallow ? ['--unshallow'] : [];
    // A build server may leave the clone without a remote. This repository is public, so its address works as well.
    const known = spawnSync('git', ['-C', repo, 'remote', 'get-url', 'origin']).status === 0;
    const from = known ? 'origin' : site.repository;
    const { status, stderr } = spawnSync('git', ['-C', repo, 'fetch', ...history, from, ...(shallow ? [git(repo, 'rev-parse', 'HEAD').toString().trim()] : []), ...wanted, 'refs/tags/*:refs/tags/*'], { encoding: 'utf8' });
    // Git keeps a tag that is here already and says so. That is right for tags that move, such as "latest", and the new ones still arrive.
    const failed = (stderr ?? '').split('\n').filter((line) => /^(fatal|error)|rejected/.test(line) && !/would clobber existing tag/.test(line));
    if (status && (failed.length || !/would clobber/.test(stderr))) console.warn(`Could not fetch the newest commits and tags of ${name}, so a ticket that came out lately may still say "Not released yet". ${failed[0] ?? ''}`);
  }
}

export function sync({ fetch = true } = {}) {
  mkdirSync(SOURCES, { recursive: true });
  if (fetch) fetchAll();
  const dates = {};
  for (const section of site.sections) {
    const { source } = section;
    let repo = source.repo && resolve(ROOT, source.repo);
    if (source.git) {
      repo = resolve(SOURCES, 'git', section.id);
      if (!existsSync(repo)) execFileSync('git', ['clone', '-q', '--bare', source.git, repo]);
      else if (fetch) git(repo, 'fetch', '-q', 'origin', `+${source.ref}:${source.ref}`);
    }
    const target = resolve(SOURCES, section.id);
    rmSync(target, { recursive: true, force: true });
    if (source.ref !== 'HEAD') {
      mkdirSync(target, { recursive: true });
      const wanted = [source.folder, source.settings].filter(Boolean);
      execFileSync('tar', ['-x', '-C', target], { input: git(repo, 'archive', source.ref, ...wanted) });
    }
    // Newest commit that touched each file, in one pass over the history.
    const seen = (dates[section.id] = {});
    let day;
    for (const line of git(repo, 'log', '--format=@%cs', '--name-only', source.ref, '--', source.folder).toString().split('\n')) {
      if (line.startsWith('@')) day = line.slice(1);
      else if (line) seen[line.slice(source.folder.length + 1)] ??= day;
    }
    console.log(`${section.label}: ${source.ref} at ${git(repo, 'rev-parse', '--short', source.ref).toString().trim()}`);
  }
  writeFileSync(resolve(SOURCES, 'dates.json'), JSON.stringify(dates));
}

export const dates = () => JSON.parse(readFileSync(resolve(SOURCES, 'dates.json'), 'utf8'));
