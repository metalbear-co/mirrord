// Turns a GitBook page into plain Markdown plus a few HTML blocks. Text inside code is never touched.
import { parse as parseYaml } from 'yaml';
import { slugger } from './slug.mjs';

export function splitFrontmatter(text) {
  const match = /^---\r?\n([\s\S]*?)\r?\n---\r?\n?/.exec(text);
  return match ? { data: parseYaml(match[1]) ?? {}, body: text.slice(match[0].length) } : { data: {}, body: text };
}

// Calls edit() on each run of lines outside fenced code.
export function outsideFences(text, edit) {
  const out = [];
  let run = [];
  let fence = null;
  let top = ''; // the last line outside the fence that could have opened a list item
  const flush = () => {
    if (run.length) out.push(edit(run.join('\n')));
    run = [];
  };
  for (const line of text.split('\n')) {
    const mark = /^[\s>]*(`{3,}|~{3,})(.*)$/.exec(line);
    const indent = line.length - line.trimStart().length;
    // A fence inside a list item ends with the item, even when nobody closed it.
    if (fence && fence.inList && line.trim() && indent < fence.indent) {
      out.push(' '.repeat(fence.indent) + fence.mark);
      fence = null;
    }
    if (fence) {
      out.push(line);
      if (mark && mark[1][0] === fence.mark[0] && mark[1].length >= fence.mark.length && !mark[2].trim()) fence = null;
    } else if (mark && !(mark[1][0] === '`' && mark[2].includes('`'))) {
      flush();
      fence = { mark: mark[1], indent, inList: indent > 0 && /^\s*([-*+]|\d+[.)])\s/.test(top) };
      out.push(line);
    } else {
      run.push(line);
      if (line.trim() && (indent === 0 || /^\s*([-*+]|\d+[.)])\s/.test(line))) top = line;
    }
  }
  flush();
  return out.join('\n');
}

// Hides every match of the pattern while edit() runs.
export function hiding(pattern, text, edit) {
  const kept = [];
  const masked = text.replace(pattern, (match) => `\u0001${kept.push(match) - 1}\u0002`);
  let out = edit(masked);
  while (/\u0001\d+\u0002/.test(out)) out = out.replace(/\u0001(\d+)\u0002/g, (_, index) => kept[index]);
  return out;
}
export const INLINE_CODE = /(?<!`)(`+)(?!`)[\s\S]*?[^`]\1(?!`)/g;

const attribute = (tag, name) => new RegExp(`${name}="([^"]*)"`).exec(tag)?.[1];
export const escapeHtml = (text) =>
  text.replace(/&(?!#?\w+;)/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;').replace(/"/g, '&quot;');

const HINT_NAMES = { info: 'Note', success: 'Tip', warning: 'Warning', danger: 'Danger' };

function blockTag(name, tag) {
  switch (name) {
    case 'hint': {
      const style = attribute(tag, 'style') ?? 'info';
      return `<aside class="mb-hint mb-hint-${style}" aria-label="${HINT_NAMES[style] ?? 'Note'}">`;
    }
    case 'endhint':
      return '</aside>';
    case 'stepper':
      return '<div class="mb-steps">';
    case 'step':
      return '<div class="mb-step">';
    case 'tabs':
      return '<div class="mb-tabs">';
    case 'tab':
      return `<section class="mb-tab" data-title="${escapeHtml(attribute(tag, 'title') ?? '')}">`;
    case 'endtab':
      return '</section>';
    case 'content-ref':
      return '<div class="mb-ref">';
    case 'endstepper':
    case 'endstep':
    case 'endtabs':
    case 'endcontent-ref':
      return '</div>';
    case 'embed': {
      const url = attribute(tag, 'url') ?? '';
      const video = /(?:v=|youtu\.be\/|embed\/)([\w-]{11})/.exec(url)?.[1];
      if (!video) return `<p class="mb-ref"><a href="${url}">${url}</a></p>`;
      return `<a class="mb-video" data-video="${video}" href="${url}"><img src="https://i.ytimg.com/vi/${video}/hqdefault.jpg" alt="Video" width="480" height="360" loading="lazy"><span>Play video</span></a>`;
    }
    default:
      throw new Error(`Unknown GitBook block {% ${name} %}. Add it to engine/lib/markdown.mjs.`);
  }
}

function cards(table, resolve) {
  const rows = [...table.matchAll(/<tr>(.*?)<\/tr>/gs)].slice(1);
  const html = rows.map(([, row]) => {
    const cells = [...row.matchAll(/<td>(.*?)<\/td>/gs)].map((cell) => cell[1]);
    const links = cells.map((cell) => /<a href="([^"]+)"/.exec(cell)?.[1]).filter(Boolean);
    const image = links.find((link) => /\.(png|svg|jpe?g|webp)$/.test(link));
    const target = links.find((link) => link !== image);
    const [title, text] = cells;
    const picture = image ? `<img src="${resolve.image(image).src}" alt="" loading="lazy">` : '';
    return `<a class="mb-card" href="${resolve.link(target)}">${picture}<span class="mb-card-text">${title}<span>${text ?? ''}</span></span></a>`;
  });
  return `\n<div class="mb-cards">${html.join('')}</div>\n`;
}

// resolve: { link(target) -> address, image(target, alt) -> { html, src } }, versions: optional marker.
export function translate(body, { resolve, markVersions }) {
  const slug = slugger();
  return outsideFences(body, (run) => {
    let text = run.replace(HEADING, (line, marks, raw) => {
      const own = EXPLICIT_ID.exec(raw)?.[1];
      return `${marks} ${raw.replace(EXPLICIT_ID, '').trimEnd()} {#${slug(plainText(raw), own)}}`;
    });
    text = text.replace(/^([ \t]*)\{% ([\w-]+)([^%]*)%\}[ \t]*$/gm, (_, indent, name, rest) => `\n${indent}${blockTag(name, rest)}\n`);
    text = text.replace(/<table data-view="cards".*?<\/table>/gs, (table) => cards(table, resolve));
    if (markVersions) text = markVersions(text);
    return hiding(INLINE_CODE, text, (masked) =>
      masked
        .replace(/!\[((?:\\.|[^\]\\])*)\]\((?:<([^>]+)>|([^\s)]+))(?:\s+"[^"]*")?\)/g, (_, alt, angled, plain) => resolve.image(angled ?? plain, alt).html)
        .replace(/(\]\()\s*(?:<([^>]+)>|([^\s)]+))/g, (_, open, angled, plain) => `${open}${resolve.link(angled ?? plain)}`)
        .replace(/(<a\b[^>]*?\bhref=")([^"]+)(")/g, (_, open, target, close) => open + resolve.link(target) + close)
        .replace(/(<img\b[^>]*?\bsrc=")([^"]+)(")/g, (_, open, target, close) => open + resolve.image(target, '').src + close),
    );
  });
}

const HEADING = /^ {0,3}(#{1,6}) +(.+?)(?: +#+)?[ \t]*$/gm;
const EXPLICIT_ID = /\{#([^}\s]+)[^}]*\}\s*$/;

// The first level-one heading is the page title, which the page template prints itself.
export function stripTitle(body) {
  let seen = false;
  return outsideFences(body, (run) => {
    const first = seen ? null : /^(#{1,6}) .*$/m.exec(run);
    if (!first) return run;
    seen = true;
    return first[1] === '#' ? run.slice(0, first.index) + run.slice(first.index + first[0].length) : run;
  });
}

export const plainText = (markdown) =>
  hiding(INLINE_CODE, markdown.replace(/\s*\{#[^}]*\}\s*$/, ''), (text) =>
    text
      .replace(/!\[[^\]]*\]\([^)]*\)/g, '')
      .replace(/\[((?:\\.|[^\]\\])*)\]\([^)]*\)/g, '$1')
      .replace(/<\/?[a-z][^>]*>/gi, '')
      .replace(/\*\*|__/g, '')
      .replace(/\\([^\w\s])/g, '$1'),
  )
    .replace(/(`+)(.*?)\1/g, '$2')
    .trim();

// Every heading of a page with its anchor, in order.
export function headingsOf(body) {
  const slug = slugger();
  const found = [];
  outsideFences(body, (run) => {
    for (const [, marks, raw] of run.matchAll(HEADING)) {
      const text = plainText(raw);
      found.push({ depth: marks.length, text, id: slug(text, EXPLICIT_ID.exec(raw)?.[1]) });
    }
    return run;
  });
  return found;
}

// Puts a block right above the heading with this anchor.
export function insertAbove(body, id, block) {
  const slug = slugger();
  return outsideFences(body, (run) => run.replace(HEADING, (line, _, raw) => (slug(plainText(raw), EXPLICIT_ID.exec(raw)?.[1]) === id ? `${block}\n\n${line}` : line)));
}

// The first real sentence, for pages that have no description of their own.
export function firstSentence(body) {
  let found = '';
  outsideFences(body, (run) => {
    for (const block of run.split(/\n\s*\n/)) {
      if (found || /^\s*([#<|{>!*-]|\d+\.)/.test(block)) continue;
      const text = plainText(block.replace(/\n/g, ' '));
      if (text.length < 40) continue;
      found = text.length > 160 ? `${text.slice(0, 157).replace(/\s+\S*$/, '')}...` : text;
    }
    return run;
  });
  return found;
}
