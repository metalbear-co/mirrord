// Draws support tables: one row per product (a queue, a database), one column per feature. See sites/mirrord/support/ for examples.
//
//   title, about:  the heading and the sentence under it
//   above:         { page: /some/page, heading: some-heading }   the table goes right above that heading
//   order:         when several tables go to the same place, 1 comes first
//   columns:       - { id: body, label: Filter by content, means: what this feature does }     "strip: false" keeps it off the row's own page
//   strip:         { title: "What mirrord can do with {name}", more: Compare all queues }   shows a row at the top of its own page
//   rows:          - name: Kafka
//                    page: /sharing-the-cluster/queue-splitting/kafka
//                    cells:
//                      body: { is: yes, at: "#filtering-on-message-content-with-jq", proof: "words copied from that page" }
//
// is:    yes, no, partly, text or unknown. "partly" and "text" need a "note", the others may have one.
// at:    where a reader finds more: "#heading" on the page of the row, or "/another/page#heading".
// proof: words copied from the page "at" points to. When they disappear from the page, the build asks for a new look at the cell.
import { existsSync, readFileSync, readdirSync } from 'node:fs';
import { resolve } from 'node:path';
import { parse as parseYaml } from 'yaml';
import { escapeHtml } from './markdown.mjs';

const KINDS = { yes: ['✓', 'Yes'], no: ['✕', 'No'], partly: ['◐', 'Partly'], text: ['', ''], unknown: ['?', 'The docs do not say'] };
const LONGEST_NOTE = 170;
export const loose = (text) => text.replace(/\{#[^}]*\}|[`*\\]/g, '').replace(/\]\([^)]*\)/g, '').replace(/\[/g, '').replace(/\s+/g, ' ').trim().toLowerCase();

export function loadSupport(folder) {
  const names = existsSync(folder) ? readdirSync(folder).filter((file) => file.endsWith('.support.yaml')).sort() : [];
  return names
    .map((name) => {
      const id = name.replace('.support.yaml', '');
      try {
        return { id, ...parseYaml(readFileSync(resolve(folder, name), 'utf8')) };
      } catch (error) {
        return { id, error: `${id}: ${error.message.split('\n')[0]}` };
      }
    })
    .sort((a, b) => (a.order ?? 99) - (b.order ?? 99));
}

const placeOf = (row, cell) => {
  const [path, hash] = (cell.at ?? '').split('#');
  return { path: path || row.page, hash };
};

// pages: address -> { body, headings }. Returns what is wrong, one line each.
export function supportProblems({ id, error, columns = [], rows = [] }, pages) {
  if (error) return [error];
  const problems = [];
  const texts = new Map();
  const textOf = (path) => texts.get(path) ?? texts.set(path, loose(pages.get(path).body)).get(path);
  for (const row of rows) {
    if (!pages.has(row.page)) {
      problems.push(`Support ${id}: ${row.name} points at ${row.page}, which is not a page.`);
      continue;
    }
    for (const key of Object.keys(row.cells)) if (!columns.some((column) => column.id === key)) problems.push(`Support ${id}: ${row.name} has a cell for "${key}", which is not a column.`);
    for (const column of columns) {
      const cell = row.cells[column.id];
      const where = `Support ${id}: ${row.name}, ${column.label}`;
      if (!cell || !KINDS[cell.is]) problems.push(`${where}: "is" has to be ${Object.keys(KINDS).join(', ')}.`);
      else if (cell.is !== 'unknown') {
        const { path, hash } = placeOf(row, cell);
        const page = pages.get(path);
        if (!page) problems.push(`${where}: ${path} is not a page.`);
        else {
          if (hash && !page.headings.some((heading) => heading.id === hash)) problems.push(`${where}: ${path} has no heading #${hash}.`);
          if (!cell.proof) problems.push(`${where}: "proof" is missing. Copy the words that say it.`);
          else if (!textOf(path).includes(loose(cell.proof))) problems.push(`${where}: ${path} no longer says "${cell.proof.slice(0, 70)}". Read the page and update the cell.`);
        }
        if (['partly', 'text'].includes(cell.is) && !cell.note) problems.push(`${where}: "${cell.is}" needs a note.`);
        if (cell.note?.length > LONGEST_NOTE) problems.push(`${where}: the note has ${cell.note.length} letters. Keep it under ${LONGEST_NOTE}.`);
      }
    }
  }
  return problems;
}

const say = (row, column, cell) => `${row.name}, ${column.label}: ${[KINDS[cell.is][1], cell.note && cell.note[0].toUpperCase() + cell.note.slice(1)].filter(Boolean).join('. ')}`;

// One table with its notes as text below it. The page script shows the note of a cell when a reader points at it.
export function supportHtml({ title, about, columns, rows }, address) {
  const cell = (row, column) => {
    const one = row.cells[column.id];
    const { path, hash } = placeOf(row, one);
    const inside = one.is === 'text' ? escapeHtml(one.note) : `<span aria-hidden="true">${KINDS[one.is][0]}</span>${one.note ? '<i aria-hidden="true"></i>' : ''}`;
    const words = escapeHtml(say(row, column, one));
    return `<td data-is="${one.is}">${one.is === 'unknown' ? `<span tabindex="0" role="img" aria-label="${words}" data-say="${words}">?</span>` : `<a href="${address(path)}${hash ? `#${hash}` : ''}" aria-label="${words}" data-say="${words}">${inside}</a>`}</td>`;
  };
  const notes = rows.flatMap((row) => columns.filter((column) => row.cells[column.id].note && row.cells[column.id].is !== 'text').map((column) => `<li>${escapeHtml(say(row, column, row.cells[column.id]))}</li>`));
  return (
    `<figure class="mb-support not-content"><figcaption>${escapeHtml(about)}</figcaption>` +
    `<div class="mb-support-scroll" tabindex="0" role="region" aria-label="${escapeHtml(title)}"><table><thead><tr><td></td>${columns.map((column) => `<th scope="col" data-say="${escapeHtml(`${column.label}: ${column.means}`)}">${escapeHtml(column.label)}</th>`).join('')}</tr></thead>` +
    `<tbody>${rows.map((row) => `<tr><th scope="row"><a href="${address(row.page)}">${escapeHtml(row.name)}</a></th>${columns.map((column) => cell(row, column)).join('')}</tr>`).join('')}</tbody></table></div>` +
    `<p class="mb-support-key"><span data-is="yes">✓</span> yes <span data-is="partly">◐</span> with a limit <span data-is="no">✕</span> no <span data-is="unknown">?</span> the docs do not say <i></i> has a note</p>` +
    `<details><summary>What the columns mean, and every note</summary><dl>${columns.map((column) => `<dt>${escapeHtml(column.label)}</dt><dd>${escapeHtml(column.means)}</dd>`).join('')}</dl><ul>${notes.join('')}</ul></details></figure>`
  ).replace(/\n+/g, ' ');
}

// The row of one product, for the top of its own page.
export function supportStrip({ id, columns, rows, strip, page }, path, address) {
  const mine = rows.filter((row) => row.page === path);
  const line = (row) => {
    const items = columns.filter((column) => column.strip !== false && !['unknown', 'text'].includes(row.cells[column.id].is)).map((column) => {
      const one = row.cells[column.id];
      const place = placeOf(row, one);
      const words = escapeHtml(say(row, column, one));
      return `<li data-is="${one.is}"><a href="${place.path === path ? '' : address(place.path)}${place.hash ? `#${place.hash}` : ''}" title="${words}"><i aria-hidden="true">${KINDS[one.is][0]}</i>${escapeHtml(column.label)}${one.is === 'yes' ? '' : `<span class="sr-only"> (${KINDS[one.is][1]})</span>`}</a></li>`;
    });
    return `<p>${escapeHtml(strip.title.replace('{name}', row.name))}</p><ul>${items.join('')}</ul>`;
  };
  return `<aside class="mb-can not-content" data-pagefind-ignore>${mine.map(line).join('')}<a class="mb-can-more" href="${address(page.path)}#${id}">${escapeHtml(strip.more)}</a></aside>`;
}

export function supportPlain({ about, columns, rows }) {
  const line = (cells) => `| ${cells.map((one) => one.replace(/\|/g, '\\|')).join(' | ')} |`;
  const word = (cell) => (cell.is === 'text' ? cell.note : `${KINDS[cell.is][1]}${cell.note ? ` (${cell.note})` : ''}`);
  return [about, '', line(['', ...columns.map((column) => column.label)]), line(['---', ...columns.map(() => '---')]), ...rows.map((row) => line([row.name, ...columns.map((column) => word(row.cells[column.id]))]))].join('\n');
}
