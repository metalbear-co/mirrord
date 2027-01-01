// How far along each feature is, drawn from the pages themselves: nobody has to keep a second list.
//
//   status:
//     page: /release-stages/feature-matrix     a page with one table: feature, platform, then one column per way to use it
//     stages: /release-stages                  a page with one heading per stage
//     order: [Planned, Alpha, Beta, GA]        from least to most finished
import { escapeHtml, plainText } from './markdown.mjs';

const TABLE = /(?:^[ \t]*\|.*\|[ \t]*\n?){3,}/m;
const LINK = /\[([^\]]+)\]\(([^)\s]+)\)/;
const cells = (line) => line.trim().replace(/^\||\|$/g, '').split('|').map((cell) => cell.trim());
const nothing = (cell) => /^[-\u2013\u2014]?$/.test(cell);

// Rows with an empty first cell belong to the feature above them.
export function readStatus(text) {
  const table = TABLE.exec(text);
  if (!table) return null;
  const [head, , ...lines] = table[0].trim().split('\n').map(cells);
  const uses = head.slice(2).map(plainText);
  const features = [];
  for (const [feature, platform, ...stages] of lines) {
    if (feature) features.push({ ...named(feature), rows: [] });
    features.at(-1).rows.push({ ...(nothing(platform) ? { name: null } : named(platform)), stages: stages.map((stage) => (nothing(plainText(stage)) ? null : plainText(stage))) });
  }
  return { source: table[0], uses, features };
}

function named(cell) {
  const link = LINK.exec(cell);
  const rest = plainText(cell.replace(LINK, '')).replace(/^\*+|\*+$/g, '').trim();
  return { name: plainText(link?.[1] ?? cell), href: link?.[2], note: link && rest ? rest.replace(/^\(|\)$/g, '') : undefined };
}

export function statusProblems(found, order, page) {
  if (!found) return [`Status: ${page} has no table.`];
  const known = new Set(order);
  return [...new Set(found.features.flatMap((feature) => feature.rows.flatMap((row) => row.stages.filter((stage) => stage && !known.has(stage)))))].map((stage) => `Status: ${page} uses the stage "${stage}", which is not in "order" of metalbook.yaml.`);
}

const pill = (stage) => `<b data-stage="${escapeHtml(stage.toLowerCase())}">${escapeHtml(stage)}</b>`;

// A card per feature: its stage for every way to use it, then every platform. A platform that is at another stage says so.
export function statusHtml({ uses, features }) {
  const card = (feature) => {
    const usual = uses.map((_, index) => {
      const counts = new Map();
      for (const row of feature.rows) if (row.stages[index]) counts.set(row.stages[index], (counts.get(row.stages[index]) ?? 0) + 1);
      return [...counts].sort((a, b) => b[1] - a[1])[0]?.[0] ?? null;
    });
    const platforms = feature.rows.filter((row) => row.name);
    const chip = (row) => {
      const other = uses.map((use, index) => (row.stages[index] !== usual[index] ? `${use}: ${row.stages[index] ? pill(row.stages[index]) : 'no'}` : null)).filter(Boolean);
      return `<li><a href="${escapeHtml(row.href ?? feature.href)}">${escapeHtml(row.name)}${row.note ? ` <small>${escapeHtml(row.note)}</small>` : ''}${other.length ? ` <small>${other.join(', ')}</small>` : ''}</a></li>`;
    };
    return (
      `<section${platforms.length ? ' class="is-wide"' : ''}><p class="mb-status-name"><a href="${escapeHtml(feature.href)}">${escapeHtml(feature.name)}</a>${platforms.length ? `<small>${platforms.length} platforms</small>` : ''}</p>` +
      `<ul class="mb-status-uses">${uses.map((use, index) => (usual[index] ? `<li><span>${escapeHtml(use)}</span>${pill(usual[index])}</li>` : '')).join('')}</ul>` +
      (platforms.length ? `<ul class="mb-status-platforms">${platforms.map(chip).join('')}</ul>` : '') +
      '</section>'
    );
  };
  return `<div class="mb-status not-content">${features.map(card).join('')}</div>`;
}

// The stages as steps, with the first sentence each heading has on its page.
export function stagesHtml(steps, matrix) {
  return (
    `<div class="mb-stages not-content"><ol>${steps.map((step) => `<li data-stage="${escapeHtml(step.name.toLowerCase())}"><a href="#${step.id}"><strong>${escapeHtml(step.name)}</strong><span>${escapeHtml(step.says)}</span></a></li>`).join('')}</ol>` +
    `<a class="mb-stages-more" href="${matrix.href}"><strong>${escapeHtml(matrix.title)}</strong><span>See the stage of each feature with your queue or database</span></a></div>`
  );
}
