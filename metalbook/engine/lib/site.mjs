import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { parse } from 'yaml';

// The bundler moves this file, so the command line passes the folder on.
export const ROOT = process.env.METALBOOK_ROOT ?? resolve(fileURLToPath(import.meta.url), '../../..');
export const ENGINE = resolve(ROOT, 'engine');
export const SITE = resolve(ROOT, 'sites', process.env.METALBOOK_SITE ?? 'mirrord');
export const SOURCES = resolve(ROOT, '.sources');
export const GENERATED = resolve(ENGINE, 'src/generated');
export const site = parse(readFileSync(resolve(SITE, 'metalbook.yaml'), 'utf8'));
// What the web server gets, and the folder in it that holds the pages: a static host needs them under the address they have.
export const OUT = resolve(ROOT, 'dist');
export const DIST = resolve(OUT, `.${site.base}`);
