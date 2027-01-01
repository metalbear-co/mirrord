// Draws all steps of a stage into one picture, and lists what looks wrong. "metalbook stage kafka-two-developers"
import { mkdirSync, readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import sharp from 'sharp';
import { ROOT, SITE, site } from './lib/site.mjs';
import { sectionFolder } from './lib/sources.mjs';
import { drawSheet, loadStages, symbolsFrom } from './lib/stage.mjs';
import { walk } from './prepare.mjs';

const AT_ONCE = 4;

export async function sheet(asked) {
  const theme = asked.includes('--dark') ? 'dark' : 'light';
  const names = asked.filter((one) => !one.startsWith('--'));
  const symbols = symbolsFrom(site.sections.flatMap((section) => walk(sectionFolder(section))).filter((file) => file.endsWith('.svg')).map((file) => readFileSync(file, 'utf8')));
  const folder = resolve(ROOT, '.cache/stages');
  mkdirSync(folder, { recursive: true });
  const all = loadStages(resolve(SITE, 'stages'));
  for (const name of names) if (!all.some((one) => one.id === name)) console.log(`There is no stage called ${name}.`);
  const chosen = all.filter((one) => !names.length || names.includes(one.id));
  // A few at a time: one by one is slow for all diagrams, and all at once would fill the memory.
  for (let start = 0; start < chosen.length; start += AT_ONCE) {
    const batch = chosen.slice(start, start + AT_ONCE);
    await Promise.all(batch.filter((one) => !one.error).map(({ id, stage }) => sharp(Buffer.from(drawSheet(stage, symbols, theme)), { unlimited: true }).resize({ width: 1700 }).png().toFile(resolve(folder, `${id}.png`))));
    for (const { id, stage, error } of batch) {
      if (error) {
        console.log(`  ! ${error}`);
        continue;
      }
      console.log(resolve(folder, `${id}.png`));
      for (const warning of new Set(stage.warnings)) console.log(`  ! ${warning}`);
    }
  }
}
