// Finds version notes that are old enough to delete for good, and writes the change as a patch. The docs themselves are not touched.
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { outsideFences } from './lib/markdown.mjs';
import { readSummary } from './lib/nav.mjs';
import { patches } from './lib/patch.mjs';
import { site } from './lib/site.mjs';
import { sectionFolder } from './lib/sources.mjs';
import { readReleases, versionMarker } from './lib/versions.mjs';

const HEADING = /^( {0,3}#{1,6} +)(.*)$/gm;

// Removes the spaces and empty lines that a deleted sentence leaves behind, and touches no other line.
function tidy(before, after) {
  const was = before.split('\n');
  const now = after.split('\n');
  return now
    .map((line, index) => (line === was[index] ? line : line.replace(/^ (?=\S)/, '').trimEnd()))
    .filter((line, index) => line !== '' || was[index].trim() === '' || (was[index - 1] !== '' && was[index + 1] !== ''))
    .join('\n');
}

export function cleanVersions({ months }) {
  const changelog = site.sections.find((section) => section.id === 'changelog');
  const releases = Object.fromEntries(site.products.map((product) => [product.id, readReleases(readFileSync(resolve(sectionFolder(changelog), product.changelog), 'utf8'))]));
  const patch = patches('old-versions');
  let total = 0;
  const pages = [];
  const kept = [];
  const today = Object.values(releases).map((list) => list[0].date).sort().at(-1);
  const old = (one) => one.date && (Date.parse(today) - Date.parse(one.date)) / 2.63e9 >= months;
  for (const section of site.sections.filter((one) => one !== changelog && one.source.repo)) {
    const folder = sectionFolder(section);
    for (const { file, path } of readSummary(readFileSync(resolve(folder, 'SUMMARY.md'), 'utf8'), section.path).pages) {
      const before = readFileSync(resolve(folder, file), 'utf8');
      let mine = 0;
      const mark = versionMarker({ products: site.products, releases, address: () => '', forget: months, remove: () => mine++ });
      const state = {};
      const found = [];
      // The anchor only tells the marker which section a line is in, and goes away again.
      const after = outsideFences(before, (run) => tidy(run, mark(run.replace(HEADING, '$1$2 {#x}'), found, state).replace(/ \{#x\}$/gm, ''))).replace(/\{% hint [^%]*%\}\s*\{% endhint %\}\n*/g, '');
      const stay = found.filter(old).length - mine;
      if (stay > 0) kept.push(`  ${stay}  ${path}`);
      if (!mine || after === before) continue;
      total += mine;
      pages.push(`  ${mine}  ${path}`);
      patch.add(section, file, before, after);
    }
  }
  const left = kept.length ? `\n\nThese pages have older notes inside sentences that a person has to change:\n${kept.join('\n')}` : '';
  if (!total) return console.log(`No version note older than ${months} months can be deleted by itself.${left}`);
  const files = patch.write();
  console.log(`${total} notes older than ${months} months can go, on ${pages.length} pages:\n${pages.join('\n')}\n\nThe change is in:\n${files.join('\n')}\nRead it, then run "git apply" with it on that branch of the docs repository.${left}`);
}
