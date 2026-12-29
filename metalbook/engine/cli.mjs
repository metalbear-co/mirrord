#!/usr/bin/env node
// metalbook sync | dev | build | preview | check | stage
import { spawnSync, spawn } from 'node:child_process';
import { existsSync, rmSync, watch } from 'node:fs';
import { resolve } from 'node:path';
import { DIST, ENGINE, OUT, ROOT, SITE, SOURCES, site } from './lib/site.mjs';

const [command = 'help', ...rest] = process.argv.slice(2);
const option = (name) => rest[rest.indexOf(`--${name}`) + 1 || rest.length];
const env = { ...process.env, ASTRO_TELEMETRY_DISABLED: '1', METALBOOK_ROOT: ROOT };
const work = rest.includes('--work') && option('work');
if (work) process.env.METALBOOK_WORK = env.METALBOOK_WORK = resolve(work);
if (work && !site.sections.some((one) => one.source.repo && existsSync(resolve(work, one.source.folder)))) {
  console.error(`No docs folder in ${resolve(work)}. Give --work a checkout of a branch that has them.`);
  process.exit(1);
}
const astro = [resolve(ROOT, 'node_modules/astro/bin/astro.mjs')];

const { sectionFolder, sync } = await import('./lib/sources.mjs');
const { prepare } = await import('./prepare.mjs');
const ready = async () => {
  if (!existsSync(resolve(SOURCES, 'dates.json'))) sync();
  await prepare();
};

if (command === 'sync') sync();
else if (command === 'build') {
  if (rest.includes('--sync')) sync();
  await ready();
  rmSync(OUT, { recursive: true, force: true });
  const { status } = spawnSync(process.execPath, [...astro, 'build', '--root', ENGINE], { stdio: 'inherit', env });
  // Our own sitemap has the exact live addresses and the change dates.
  for (const file of ['sitemap-index.xml', 'sitemap-0.xml']) rmSync(resolve(DIST, file), { force: true });
  if (!status) (await import('./finish.mjs')).finish();
  process.exitCode = status;
} else if (command === 'dev') {
  await ready();
  // Astro moves itself to the background when an AI agent starts it, which would end the watcher below.
  env.ASTRO_DEV_BACKGROUND = '1';
  const child = spawn(process.execPath, [...astro, 'dev', '--root', ENGINE, '--port', option('port') ?? '4400'], { stdio: 'inherit', env });
  child.on('exit', (code) => process.exit(code ?? 0));
  for (const signal of ['SIGINT', 'SIGTERM']) process.on(signal, () => child.kill(signal));
  let timer;
  const again = () => {
    clearTimeout(timer);
    timer = setTimeout(() => prepare().catch((error) => console.error(error.message)), 250);
  };
  const folders = [resolve(SITE, 'stages'), resolve(SITE, 'compares'), resolve(SITE, 'support'), ...site.sections.map(sectionFolder).filter((folder) => !folder.startsWith(SOURCES))];
  for (const folder of folders.filter(existsSync)) watch(folder, { recursive: true }, again);
} else if (command === 'preview') (await import('./serve.mjs')).serve(Number(option('port') ?? 4401));
else if (command === 'stage') await (await import('./sheet.mjs')).sheet(rest);
else if (command === 'check') process.exitCode = (await import('./check.mjs')).check() ? 1 : 0;
else if (command === 'support') process.exitCode = (await import('./support-check.mjs')).supportCheck() ? 1 : 0;
else if (command === 'versions') (await import('./versions-clean.mjs')).cleanVersions({ months: Number(option('older-than') ?? 12) });
else if (command === 'numbers') process.exitCode = (await (await import('./numbers.mjs')).checkNumbers()) ? 1 : 0;
else console.log('metalbook sync | dev [--work ../mirrord] | build [--sync] | preview | check | support | versions [--older-than 12] | numbers | stage <name>');
