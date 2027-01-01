// Draws a "before and after" block from a short text file. See sites/mirrord/compares/ for examples.
//
//   title:  what happens in this story
//   heading: a short name, for the list on the right and for links
//   above:  { page: /some/page, heading: some-heading }   the block goes right above that heading. A list puts it on several pages
//   left, right: the names of the two sides
//   rows:   - same: a line that is true on both sides
//           - [what happens on the left, what happens on the right]
//   result: [how it ends on the left, how it ends on the right]
//
// `code` marks work in every text.
import { existsSync, readFileSync, readdirSync } from 'node:fs';
import { resolve } from 'node:path';
import { parse as parseYaml } from 'yaml';
import { escapeHtml } from './markdown.mjs';
import { slugger } from './slug.mjs';

const KEYS = ['heading', 'title', 'above', 'left', 'right', 'rows', 'result'];
const LONGEST_LINE = 95; // a longer one is a paragraph, and nobody compares two paragraphs
const isPair = (value) => Array.isArray(value) && value.length === 2 && value.every((one) => typeof one === 'string');

export function loadCompares(folder) {
  const names = existsSync(folder) ? readdirSync(folder).filter((file) => file.endsWith('.compare.yaml')).sort() : [];
  return names.map((name) => {
    const id = name.replace('.compare.yaml', '');
    try {
      return readCompare(id, parseYaml(readFileSync(resolve(folder, name), 'utf8')));
    } catch (error) {
      return { id, error: `${error.message.startsWith(id) ? '' : `${id}: `}${error.message.split('\n')[0]}` };
    }
  });
}

export function readCompare(id, spec) {
  const missing = KEYS.filter((key) => !spec?.[key]);
  if (missing.length) throw new Error(`${id}: ${missing.join(', ')} is missing.`);
  const unknown = Object.keys(spec).filter((key) => !KEYS.includes(key));
  if (unknown.length) throw new Error(`${id}: unknown setting ${unknown.join(', ')}. Use ${KEYS.join(', ')}.`);
  for (const [index, row] of [...spec.rows, spec.result].entries())
    if (!isPair(row) && typeof row?.same !== 'string') throw new Error(`${id}: row ${index + 1} needs "same: text" or two texts, [left, right]. Quote a text that has a comma.`);
  if (!isPair(spec.result)) throw new Error(`${id}: result needs two texts, [left, right].`);
  const warnings = spec.rows.flatMap((row) => (row.same ? [row.same] : row)).filter((line) => line.length > LONGEST_LINE).map((line) => `${id}: "${line.slice(0, 40)}..." has ${line.length} letters. Keep a line under ${LONGEST_LINE}.`);
  if (spec.rows.every((row) => row.same)) warnings.push(`${id}: both sides are the same in every row.`);
  return { id, ...spec, anchor: slugger()(spec.heading), warnings };
}

const inline = (text) => escapeHtml(text).replace(/`([^`]+)`/g, '<code>$1</code>');

// A real table, so search engines and screen readers get every pair. The roles stay when the styles turn rows into cards.
export function compareHtml({ title, left, right, rows, result }) {
  const cell = (side, name, text) => `<td role="cell" class="is-${side}" data-side="${escapeHtml(name)}"><span>${inline(text)}</span></td>`;
  const pair = ([one, two], className) => `<tr role="row" class="${className}">${cell('left', left, one)}${cell('right', right, two)}</tr>`;
  const lines = rows.map((row) => (row.same ? `<tr role="row" class="is-same"><td role="cell" colspan="2">${inline(row.same)}</td></tr>` : pair(row, 'is-pair')));
  return (
    `<figure class="mb-compare not-content"><figcaption>${inline(title)}</figcaption>` +
    `<table role="table"><thead role="rowgroup"><tr role="row"><th role="columnheader" scope="col" class="is-left">${inline(left)}</th><th role="columnheader" scope="col" class="is-right">${inline(right)}</th></tr></thead>` +
    `<tbody role="rowgroup">${lines.join('')}${pair(result, 'is-result')}</tbody></table></figure>`
  ).replace(/\n+/g, ' ');
}

// The same block for the plain Markdown copy of a page.
export function comparePlain({ title, left, right, rows, result }) {
  const line = (one, two) => `| ${[one, two].map((text) => text.replace(/\|/g, '\\|')).join(' | ')} |`;
  return [`**${title}**`, '', line(left, right), '| --- | --- |', ...rows.map((row) => (row.same ? line(row.same, 'The same.') : line(...row))), line(...result.map((text) => `**${text}**`))].join('\n');
}
