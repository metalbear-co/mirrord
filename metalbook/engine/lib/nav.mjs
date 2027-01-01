import { pathPart } from './slug.mjs';

const ITEM = /^( *)\* \[((?:\\.|[^\]\\])*)\]\((\S+?)(?: "(.*)")?\)/;
const unescape = (text) => text.replace(/\\([\\[\]_*`])/g, '$1');

// Reads a SUMMARY.md into sidebar groups and gives every page its address.
export function readSummary(text, mount) {
  const groups = [{ label: null, items: [] }];
  const pages = [];
  let prefix = '';
  let stack = [];
  for (const line of text.split('\n')) {
    if (line.startsWith('## ')) {
      const label = unescape(line.slice(3).trim());
      prefix = `/${pathPart(label)}`;
      stack = [];
      groups.push({ label, items: [] });
      continue;
    }
    if (line.startsWith('***')) {
      prefix = '';
      stack = [];
      groups.push({ label: null, items: [] });
      continue;
    }
    const match = ITEM.exec(line);
    if (!match) continue;
    const [, indent, rawTitle, file, short] = match;
    const title = unescape(rawTitle);
    const label = short ? unescape(short) : title;
    const depth = indent.length / 2;
    const siblings = depth ? stack[depth - 1].item.items : groups.at(-1).items;
    if (/^https?:/.test(file)) {
      const item = { label, href: file, external: true, items: [] };
      siblings.push(item);
      stack = [...stack.slice(0, depth), { item, path: stack[depth - 1]?.path ?? prefix }];
      continue;
    }
    const parts = file.replace(/\.md$/, '').split('/');
    const name = parts.at(-1) === 'README' ? (parts.at(-2) ?? '') : parts.at(-1);
    const path = name ? `${depth ? stack[depth - 1].path : prefix}/${name}` : '';
    const item = { label, path: mount + path, items: [] };
    siblings.push(item);
    stack = [...stack.slice(0, depth), { item, path }];
    pages.push({ file, title, label, path: mount + path, group: groups.at(-1).label });
  }
  return { groups: groups.filter((group) => group.items.length), pages };
}
