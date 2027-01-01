// Everything on a page that is there for search engines and for readers who arrive from one.
import { existsSync, readFileSync } from 'node:fs';
import { parse as parseYaml } from 'yaml';
import { outsideFences, plainText } from './markdown.mjs';

export const readSearchTexts = (file) => (existsSync(file) ? (parseYaml(readFileSync(file, 'utf8')) ?? {}) : {});

// A heading that skips a level ("##" and then "####") becomes one level deeper than its parent. A second "#" becomes "##".
export function evenHeadings(body) {
  const open = [{ was: 1, now: 1 }];
  return outsideFences(body, (run) =>
    run.replace(/^( {0,3})(#{1,6})( +.+)$/gm, (_, indent, marks, rest) => {
      const was = marks.length;
      while (open.length > 1 && open.at(-1).was >= was) open.pop();
      const now = Math.min(open.at(-1).now + 1, 6);
      open.push({ was, now });
      return indent + '#'.repeat(now) + rest;
    }),
  );
}

// The pages above this one, from the first tab down.
export function crumbsOf(nav, page) {
  const section = nav.find((one) => one.id === page.section.id);
  const walk = (items, above) => {
    for (const item of items) {
      if (item.path === page.path) return above;
      const found = walk(item.items, item.path === undefined ? above : [...above, { name: item.label, path: item.path }]);
      if (found) return found;
    }
    return null;
  };
  const above = section.groups.map((group) => walk(group.items, [])).find(Boolean) ?? [];
  const start = section.path && section.path !== page.path ? [{ name: section.label, path: section.path }] : [];
  return [...start, ...above.filter((one) => one.path !== section.path)];
}

const MOST_OFTEN = 7; // how many pages may offer the same page
const COMMON = new Set('the and for with that this from your you are can not when its has have will into they their then than but one all any each more out use used using see page mirrord operator cluster kubernetes app session sessions set run value true false name default config configuration yaml json which what how only also same other does did was were been'.split(' '));

// The pages that share the most telling words with a page. A page no text links to is offered by the one closest to it.
export function relatedPages(pages, linked) {
  const words = pages.map((page) => {
    const counts = new Map();
    for (const [text, weight] of [[page.title, 12], [page.headings.map((one) => one.text).join(' '), 3], [page.body, 1]])
      for (const word of plainText(text).toLowerCase().match(/[a-z][a-z0-9-]{2,}/g) ?? []) if (!COMMON.has(word)) counts.set(word, (counts.get(word) ?? 0) + weight);
    return counts;
  });
  const spread = new Map();
  for (const counts of words) for (const word of counts.keys()) spread.set(word, (spread.get(word) ?? 0) + 1);
  const vectors = words.map((counts) => {
    const vector = new Map([...counts].filter(([word]) => spread.get(word) > 1).map(([word, count]) => [word, (1 + Math.log(count)) * Math.log(pages.length / spread.get(word))]));
    const length = Math.sqrt([...vector.values()].reduce((sum, one) => sum + one * one, 0)) || 1;
    for (const [word, one] of vector) vector.set(word, one / length);
    return vector;
  });
  const close = (a, b) => {
    let sum = 0;
    for (const [word, one] of vectors[a]) sum += one * (vectors[b].get(word) ?? 0);
    return sum;
  };
  // Pages about the same thing name it in their titles. Long pages touch on everything, so none may be offered too often.
  const titles = pages.map((page) => new Set((plainText(page.title).toLowerCase().match(/[a-z][a-z0-9-]{2,}/g) ?? []).filter((word) => !COMMON.has(word) && spread.get(word) < pages.length / 3)));
  const sameTopic = (a, b) => ([...titles[a]].some((word) => titles[b].has(word)) ? 0.15 : 0);
  const times = new Map();
  const ranked = pages.map((_, index) => pages.map((__, other) => [other, close(index, other) + sameTopic(index, other)]).filter(([other]) => other !== index).sort((a, b) => b[1] - a[1]));
  const chosen = ranked.map((list, index) => list.filter(([other, score]) => score > 0.08 && (times.get(other) ?? 0) < MOST_OFTEN && pages[other].path && !pages[index].path.startsWith(`${pages[other].path}/`)).slice(0, 3).map(([other]) => (times.set(other, (times.get(other) ?? 0) + 1), other)));
  for (const [index, page] of pages.entries()) if (!linked.has(page.path) && !chosen.some((list) => list.includes(index)) && page.path) chosen[ranked[index].find(([other]) => pages[other].path)[0]].push(index);
  return new Map(pages.map((page, index) => [page.path, chosen[index].map((other) => pages[other])]));
}
