// Collects changes to the docs and writes them as patches. The docs themselves are never touched.
import { execFileSync } from 'node:child_process';
import { mkdirSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { ROOT } from './site.mjs';

export function patches(name) {
  const work = resolve(ROOT, '.cache/patches', name);
  rmSync(work, { recursive: true, force: true });
  for (const file of readdirSync(ROOT)) if (file.startsWith(`${name}-`) && file.endsWith('.patch')) rmSync(resolve(ROOT, file));
  const branches = new Set(); // one patch each, because the sections of the docs live on different branches
  return {
    add(section, file, before, after) {
      const ref = section.source.ref.split('/').at(-1);
      branches.add(ref);
      for (const [side, text] of [['a', before], ['b', after]]) {
        const target = resolve(work, ref, side, section.source.folder, file);
        mkdirSync(resolve(target, '..'), { recursive: true });
        writeFileSync(target, text);
      }
    },
    write() {
      return [...branches].map((ref) => {
        let patch = '';
        try {
          execFileSync('git', ['diff', '--no-index', '--no-color', 'a', 'b'], { cwd: resolve(work, ref) });
        } catch (error) {
          patch = error.stdout.toString().replace(/^(diff --git a\/)a\/(.* b\/)b\//gm, '$1$2').replace(/^(--- a\/)a\//gm, '$1').replace(/^(\+\+\+ b\/)b\//gm, '$1');
        }
        const file = resolve(ROOT, `${name}-${ref}.patch`);
        writeFileSync(file, patch);
        return `  ${file}, for ${ref === 'HEAD' ? 'this checkout' : `the branch ${ref}`}`;
      });
    },
  };
}
