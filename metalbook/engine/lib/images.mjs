// Copies the images pages use into the site, sizes them, and shrinks heavy screenshots.
import { copyFileSync, existsSync, mkdirSync, readFileSync, statSync } from 'node:fs';
import { basename, dirname, extname, resolve } from 'node:path';
import sharp from 'sharp';
import { escapeHtml } from './markdown.mjs';

const HEAVY = 120 * 1024;
const MAX_WIDTH = 1800;

export function imageStore({ publicFolder, base, cache }) {
  const done = new Map();
  mkdirSync(cache, { recursive: true });

  function name(file, section) {
    return `${section}-${basename(file).toLowerCase().replace(/[^a-z0-9.]+/g, '-').replace(/-+\./g, '.')}`;
  }

  async function add(file, section) {
    if (done.has(file)) return done.get(file);
    let target = name(file, section);
    if ([...done.values()].some((other) => other.file === target)) target = `${basename(dirname(file))}-${target}`;
    const folder = resolve(publicFolder, '_media');
    mkdirSync(folder, { recursive: true });
    let entry;
    if (extname(file) === '.svg') {
      const svg = readFileSync(file, 'utf8');
      const box = /viewBox="([\d.\s-]+)"/.exec(svg)?.[1].split(/\s+/).map(Number);
      copyFileSync(file, resolve(folder, target));
      entry = { file: target, width: Math.round(box?.[2] ?? 0), height: Math.round(box?.[3] ?? 0), diagram: true };
    } else {
      const { size, mtimeMs } = statSync(file);
      const meta = await sharp(file).metadata();
      entry = { file: target, width: meta.width, height: meta.height };
      if (size > HEAVY && ['.png', '.jpg', '.jpeg'].includes(extname(file).toLowerCase())) {
        entry.file = target.replace(/\.\w+$/, '.webp');
        const cached = resolve(cache, `${size}-${Math.round(mtimeMs)}-${entry.file}`);
        if (!existsSync(cached)) await sharp(file).resize({ width: MAX_WIDTH, withoutEnlargement: true }).webp({ quality: 86 }).toFile(cached);
        copyFileSync(cached, resolve(folder, entry.file));
      } else copyFileSync(file, resolve(folder, target));
    }
    entry.src = `${base}/_media/${entry.file}`;
    done.set(file, entry);
    return entry;
  }

  const get = (file) => done.get(file);
  function html(entry, alt) {
    const size = entry.width ? ` width="${entry.width}" height="${entry.height}"` : '';
    const kind = entry.diagram ? ' class="mb-diagram"' : '';
    return `<img${kind} src="${entry.src}" alt="${escapeHtml(alt ?? '')}"${size} loading="lazy" decoding="async">`;
  }
  return { add, get, html, all: done };
}
