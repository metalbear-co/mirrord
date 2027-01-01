// Checks the support tables against the pages, without building the site.
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { headingsOf, splitFrontmatter, stripTitle } from './lib/markdown.mjs';
import { readSummary } from './lib/nav.mjs';
import { SITE, site } from './lib/site.mjs';
import { sectionFolder } from './lib/sources.mjs';
import { loadSupport, supportProblems } from './lib/support.mjs';

export function supportCheck() {
  const pages = new Map();
  for (const section of site.sections) {
    const folder = sectionFolder(section);
    for (const page of readSummary(readFileSync(resolve(folder, 'SUMMARY.md'), 'utf8'), section.path).pages) {
      const body = stripTitle(splitFrontmatter(readFileSync(resolve(folder, page.file), 'utf8')).body);
      pages.set(page.path, { body, headings: headingsOf(body) });
    }
  }
  const problems = loadSupport(resolve(SITE, 'support')).flatMap((table) => supportProblems(table, pages));
  console.log(problems.length ? problems.join('\n') : 'Every cell of the support tables still matches the docs.');
  return problems.length;
}
