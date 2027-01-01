// The last step of a build: makes the finished pages smaller, and puts the files a web server looks for at the top of its folder.
import { copyFileSync, readFileSync, readdirSync, renameSync, writeFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { DIST, OUT, site } from './lib/site.mjs';

// The link icon of every heading is drawn by the stylesheet instead.
const ICON = /(<span aria-hidden="true" class="sl-anchor-icon">)<svg[\s\S]*?<\/svg>/g;

export function finish() {
  for (const file of readdirSync(DIST, { recursive: true }).filter((name) => name.endsWith('.html'))) {
    const path = resolve(DIST, file);
    const before = readFileSync(path, 'utf8');
    const after = before.replace(ICON, '$1');
    if (after !== before) writeFileSync(path, after);
  }
  for (const file of ['_headers', '_redirects', 'robots.txt']) renameSync(resolve(DIST, file), resolve(OUT, file));
  // Cloudflare Pages answers every unknown address with the start page when there is no 404.html at the top.
  copyFileSync(resolve(DIST, '404.html'), resolve(OUT, '404.html'));
  // Without this copy the start page would only answer with a slash at the end, which is not its address.
  copyFileSync(resolve(DIST, 'index.html'), `${DIST}.html`);
  writeFileSync(resolve(OUT, '_redirects'), `/ ${site.base} 302\n${readFileSync(resolve(OUT, '_redirects'), 'utf8')}`);
}
