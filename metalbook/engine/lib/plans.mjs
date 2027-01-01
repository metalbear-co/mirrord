// The page that lists every feature by plan. The list is sites/mirrord/plans.yaml, and the pages say whether it is still true.
import { existsSync, readFileSync } from 'node:fs';
import { parse as parseYaml } from 'yaml';
import { escapeHtml } from './markdown.mjs';
import { loose } from './support.mjs';

const slug = (text) => text.toLowerCase().replace(/[^a-z0-9]+/g, '-').replace(/^-|-$/g, '');

export function loadPlans(file) {
  return existsSync(file) ? parseYaml(readFileSync(file, 'utf8')) : null;
}

// Tags are written in several ways: "team", "teams", "open source". This gives the smallest plan, or undefined.
export const smallestPlan = (tags, plans) => {
  const names = (tags ?? []).map((tag) => String(tag).toLowerCase());
  return plans.find(({ id, name }) => names.some((tag) => tag === id || tag === `${id}s` || tag === name.toLowerCase()))?.id;
};

// Returns what no longer fits, one line each.
export function planProblems({ plans, groups, skip = [] }, pages) {
  const problems = [];
  const known = new Set(plans.map((plan) => plan.id));
  const rows = groups.flatMap((group) => group.rows);
  for (const row of rows) {
    const page = pages.get(row.page);
    const tagged = page && smallestPlan(page.data.tags, plans);
    if (!known.has(row.from)) problems.push(`Plans: ${row.name} has "from: ${row.from}", which is not a plan.`);
    else if (!page) problems.push(`Plans: ${row.name} points at ${row.page}, which is not a page.`);
    else if (row.proof && !loose(page.body).includes(loose(row.proof))) problems.push(`Plans: ${row.page} no longer says "${row.proof.slice(0, 70)}". Read the page and update ${row.name}.`);
    else if (!row.proof && !tagged) problems.push(`Plans: ${row.page} has no tags, so ${row.name} needs a "proof".`);
    else if (!row.proof && tagged !== row.from) problems.push(`Plans: ${row.name} says ${row.from}, but the tags of ${row.page} say ${tagged}.`);
  }
  // A page is covered when it, or a page above it, has a line.
  const covered = new Set([...rows.map((row) => row.page), ...skip]);
  for (const page of pages.values()) {
    const plan = smallestPlan(page.data.tags, plans);
    if (!plan || plan === plans[0].id || page.section.path) continue;
    const parts = page.path.split('/');
    if (!parts.some((_, index) => covered.has(parts.slice(0, index + 1).join('/')))) problems.push(`Plans: ${page.path} is for ${plan} and has no line in plans.yaml. Add one, or put the page under "skip".`);
  }
  return problems;
}

// The page as plain Markdown. It goes through the same steps as every other page.
export function plansPage({ page, plans, groups }, base) {
  const has = (row) => plans.findIndex((plan) => plan.id === row.from);
  const table = (rows) => [`| Feature | ${plans.map((plan) => plan.name).join(' | ')} |`, `| --- |${' --- |'.repeat(plans.length)}`, ...rows.map((row) => `| [${row.name}](${base}${row.page}): ${row.says}.${row.note ? ` ${row.note}` : ''} | ${plans.map((_, index) => (index >= has(row) ? 'Yes' : 'No')).join(' | ')} |`)].join('\n');
  return `${page.about}\n\n${groups.map((group) => `## ${group.name}\n\n${table(group.rows)}`).join('\n\n')}\n\n${page.more}\n`;
}

// The same tables for the page, with a button per plan above them.
export function plansHtml({ page, plans, groups }, address) {
  const rows = groups.flatMap((group) => group.rows);
  const rank = (id) => plans.findIndex((plan) => plan.id === id);
  const buttons = plans.map((plan, index) => {
    const own = rows.filter((row) => row.from === plan.id).length;
    return `<button type="button" data-plan="${plan.id}" aria-pressed="false"><strong>${escapeHtml(plan.name)}</strong><span>${escapeHtml(plan.says)}</span><small>${index ? `+${own}` : own} features</small></button>`;
  });
  const row = (one) =>
    `<tr data-from="${one.from}"><th scope="row"><a href="${address(one.page)}">${escapeHtml(one.name)}</a><span>${escapeHtml(one.says)}</span>${one.note ? `<small>${escapeHtml(one.note)}</small>` : ''}</th>` +
    `${plans.map((plan, index) => (index >= rank(one.from) ? `<td data-plan="${plan.id}" data-is="yes"${index === rank(one.from) ? ' data-first' : ''}><span aria-hidden="true">✓</span><span class="sr-only">Yes</span></td>` : `<td data-plan="${plan.id}" data-is="no"><span aria-hidden="true">✕</span><span class="sr-only">No</span></td>`)).join('')}</tr>`;
  const table = (group) =>
    `<div class="mb-plans-table not-content"><table><thead><tr><td></td>${plans.map((plan) => `<th scope="col" data-plan="${plan.id}">${escapeHtml(plan.name)}</th>`).join('')}</tr></thead><tbody>${group.rows.map(row).join('')}</tbody></table></div>`;
  return (
    `${page.about}\n\n<div class="mb-plans-pick not-content" role="group" aria-label="Show the features of one plan">${buttons.join('')}</div>\n<p class="mb-plans-say not-content" role="status" hidden></p>\n\n` +
    `${groups.map((group) => `## ${group.name} {#${slug(group.name)}}\n\n${table(group)}`).join('\n\n')}\n\n${page.more}`
  );
}
