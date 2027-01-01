// Serves dist/ the way a static host would, redirects included, on this machine only.
import { createReadStream, existsSync, readFileSync, statSync } from 'node:fs';
import { createServer } from 'node:http';
import { extname, resolve, sep } from 'node:path';
import { createGzip } from 'node:zlib';
import { DIST, OUT, site } from './lib/site.mjs';

const TYPES = { '.html': 'text/html', '.css': 'text/css', '.js': 'text/javascript', '.json': 'application/json', '.svg': 'image/svg+xml', '.png': 'image/png', '.webp': 'image/webp', '.gif': 'image/gif', '.jpg': 'image/jpeg', '.woff2': 'font/woff2', '.xml': 'application/xml', '.txt': 'text/plain', '.md': 'text/markdown', '.wasm': 'application/wasm' };

export function findFile(path) {
  for (const name of [path, `${path}.html`, `${path}/index.html`]) {
    const file = resolve(DIST, `.${name}`);
    if (file !== DIST && !file.startsWith(DIST + sep)) return null;
    if (existsSync(file) && statSync(file).isFile()) return file;
  }
  return null;
}

// The rules in `_headers`, so a speed test here sees the same cache times as on the real host.
function headerRules() {
  const file = resolve(OUT, '_headers');
  const rules = [];
  for (const line of existsSync(file) ? readFileSync(file, 'utf8').split('\n') : []) {
    if (/^\s+\S/.test(line)) rules.at(-1).headers[line.slice(0, line.indexOf(':')).trim().toLowerCase()] = line.slice(line.indexOf(':') + 1).trim();
    else if (line.trim()) rules.push({ path: new RegExp(`^${line.trim().split('*').map((part) => part.replace(/[.+?^${}()|[\]\\]/g, '\\$&')).join('.*')}$`), headers: {} });
  }
  return (path) => Object.assign({}, ...rules.filter((rule) => rule.path.test(path)).map((rule) => rule.headers));
}

export function serve(port) {
  const headers = headerRules();
  const redirects = JSON.parse(readFileSync(resolve(DIST, 'redirects.json'), 'utf8'));
  createServer((request, response) => {
    let path;
    try {
      path = decodeURIComponent(new URL(request.url, 'http://localhost').pathname);
    } catch {
      return response.writeHead(400).end();
    }
    const go = (to) => response.writeHead(301, { location: to }).end();
    if (path === '/' || (!path.startsWith(`${site.base}/`) && path !== site.base)) return go(site.base);
    const inside = path.slice(site.base.length);
    if (inside.endsWith('/')) return go(site.base + inside.replace(/\/+$/, ''));
    if (redirects[inside]) return go(site.base + redirects[inside]);
    const file = findFile(inside || '/index');
    const found = file ?? findFile('/404');
    const type = TYPES[extname(found)] ?? 'application/octet-stream';
    const text = /text|json|xml|svg|javascript/.test(type) && /gzip/.test(request.headers['accept-encoding'] ?? '');
    response.writeHead(file ? 200 : 404, { ...(file ? headers(path) : {}), 'content-type': `${type}${/text|json|xml/.test(type) ? '; charset=utf-8' : ''}`, ...(text ? { 'content-encoding': 'gzip' } : {}) });
    const stream = createReadStream(found);
    if (text) stream.pipe(createGzip()).pipe(response);
    else stream.pipe(response);
  }).listen(port, '127.0.0.1', () => console.log(`http://localhost:${port}${site.base}`));
}
