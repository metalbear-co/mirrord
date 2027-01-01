// Draws a stage (an animated diagram with named steps) from a short text file. See sites/mirrord/stages/ for examples.
//
//   actors:   { orders: { kind: queue, label: orders, at: [320, 90] } }
//   messages: { A: { color: coral, means: an order for Alice } }
//   steps:    [{ title: Send, say: The shop sends an order., send: ["shop -> orders: A"], point: { at: orders, say: It waits here } }]
//
// "->" is a normal arrow and "~>" is a mirrord arrow. A send that starts with "+" waits for the ones before it.
// A message that ends in "*" is copied: one stays behind and one moves.
// "clear: [app]" on a step takes away the messages that app has already handled.
// "like: other-stage" starts from another file and changes only what is written here. "words" swaps words in all its texts.
import { readFileSync, readdirSync, existsSync } from 'node:fs';
import { resolve } from 'node:path';
import { parse as parseYaml } from 'yaml';
import { escapeHtml } from './markdown.mjs';
import { placeMessages } from './moves.mjs';

// Every color of a diagram, as [light theme, dark theme]. Drawings only use the names, see paint().
const DARK_TEXT = '#232141';
const PALETTE = {
  paper: ['#FCFBFF', '#17152C'],
  dots: ['#E3E1F2', '#28254A'],
  sheet: ['#FFFFFF', '#2B2850'], // the inside of boxes, cards and bubbles
  slot: ['#FFFFFF', '#1D1A36'],
  text: [DARK_TEXT, '#F4F2FF'],
  soft: ['#4D4B69', '#BDB9DD'],
  line: [DARK_TEXT, '#A29BDB'], // outlines
  shade: [DARK_TEXT, '#0A0915'], // the edge below a box
  frame: [DARK_TEXT, '#49437A'], // the body of a laptop
  arrow: [DARK_TEXT, '#D9D5F6'],
  track: ['#E2E1EC', '#2A2748'],
  ours: ['#756DF3', '#A19AFF'], // arrows of mirrord
  'ours-track': ['#DCD9FC', '#363064'],
  off: ['#A9A7BD', '#716D94'],
  // A strong version for the thing itself, a light one for its surroundings, and one for text on the strong one.
  violet: ['#756DF3', '#756DF3'], 'violet-light': ['#E9E7FE', '#2C2859'], 'violet-on': ['#FFFFFF', '#FFFFFF'],
  coral: ['#F36869', '#EC6163'], 'coral-light': ['#FDE4E3', '#482634'], 'coral-on': ['#FFFFFF', '#FFFFFF'],
  sky: ['#3D9BF0', '#3D9BF0'], 'sky-light': ['#DFEFFE', '#1C3557'], 'sky-on': ['#FFFFFF', '#FFFFFF'],
  teal: ['#25A98B', '#25A98B'], 'teal-light': ['#D9F3EC', '#173F40'], 'teal-on': ['#FFFFFF', '#FFFFFF'],
  yellow: ['#FFCB7D', '#FFCB7D'], 'yellow-light': ['#FFF1DC', '#473924'], 'yellow-on': [DARK_TEXT, DARK_TEXT],
  ink: [DARK_TEXT, '#DAD6F7'], 'ink-light': ['#EDECF6', '#282546'], 'ink-on': ['#FFFFFF', DARK_TEXT],
};
const tone = (name) => `var(--d-${name})`;
const THEMES = { light: 0, dark: 1 };
// Fills in the colors of one theme, for a picture on its own. In the page the names stay, and the page's theme decides.
export const paint = (svg, theme) => svg.replace(/var\(--d-([\w-]+)\)/g, (_, name) => PALETTE[name][THEMES[theme]]);
export const paletteCss = () => Object.entries({ ':root': 'light', ":root[data-theme='dark']": 'dark' }).map(([selector, theme]) => `${selector} { ${Object.entries(PALETTE).map(([name, values]) => `--d-${name}: ${values[THEMES[theme]]};`).join(' ')} }`).join('\n') + '\n';

const INK = tone('text');
const SOFT = tone('soft');
const COLOR_NAMES = ['violet', 'coral', 'sky', 'teal', 'yellow', 'ink'];
export const color = (name = 'ink') => ((one) => [tone(one), tone(`${one}-light`), tone(`${one}-on`)])(COLOR_NAMES.includes(name) ? name : 'ink');
const FULL_VIEW_MAX_ARROWS = 9;
const CHIP = 38;

// kind: default size and color. "chips" says where messages rest, as a shift from the middle.
const KINDS = {
  service: { w: 130, h: 104, color: 'ink' },
  browser: { w: 170, h: 104, color: 'sky', chips: [0, 26] },
  app: { w: 180, h: 104, color: 'teal', chips: [-23, 14] },
  laptop: { w: 190, h: 122, color: 'violet', chips: [40, 18] },
  queue: { w: 210, h: 62, color: 'yellow' },
  router: { w: 220, h: 300, color: 'violet' },
  database: { w: 130, h: 116, color: 'sky', chips: [0, 26] },
  card: { w: 200, h: 110, color: 'violet' },
};
export const ICONS = {
  shop: '<path d="M3 9.5 5 4h14l2 5.5M4.5 11v9h15v-9M9.5 20v-5h5v5"/><path d="M3 9.5a3 3 0 0 0 6 0 3 3 0 0 0 6 0 3 3 0 0 0 6 0"/>',
  gear: '<circle cx="12" cy="12" r="3.4"/><path d="M12 3v3M12 18v3M3 12h3M18 12h3M5.6 5.6l2.2 2.2M16.2 16.2l2.2 2.2M5.6 18.4l2.2-2.2M16.2 7.8l2.2-2.2"/>',
  user: '<circle cx="12" cy="8" r="4"/><path d="M4 21c.6-4.6 3.6-7 8-7s7.4 2.4 8 7"/>',
  ai: '<rect x="4" y="8" width="16" height="12" rx="3"/><path d="M12 8V4M9 13v2M15 13v2M2 13v3M22 13v3"/><circle cx="12" cy="3" r="1"/>',
  git: '<circle cx="6" cy="5" r="2.4"/><circle cx="6" cy="19" r="2.4"/><circle cx="18" cy="8" r="2.4"/><path d="M6 7.5v9M18 10.5c0 4-5 4-9 5.5"/>',
  cloud: '<path d="M7 18.5a4.5 4.5 0 0 1-.6-9 6 6 0 0 1 11.4 1.3 3.9 3.9 0 0 1-.4 7.7z"/>',
  file: '<path d="M6 3h8l5 5v13H6zM14 3v5h5M9 13h7M9 17h7"/>',
  key: '<circle cx="8" cy="15" r="4.5"/><path d="M11.5 11.5 20 3M16 7l3 3"/>',
  clock: '<circle cx="12" cy="12" r="9"/><path d="M12 7v5l3.5 2"/>',
  box: '<path d="M12 3 20.5 7.5v9L12 21l-8.5-4.5v-9zM3.5 7.5 12 12l8.5-4.5M12 12v9"/>',
  terminal: '<rect x="3" y="4" width="18" height="16" rx="2.5"/><path d="m7 9 3 3-3 3M13 15h4"/>',
  chart: '<path d="M4 4v16h16M8 16v-4M12 16V8M16 16v-6"/>',
  test: '<path d="M9 3h6M10 3v6l-5 9a2 2 0 0 0 1.8 3h10.4a2 2 0 0 0 1.8-3l-5-9V3M8 15h8"/>',
  gate: '<path d="M4 20V8l8-5 8 5v12M4 12h16M9 20v-8M15 20v-8"/>',
  globe: '<circle cx="12" cy="12" r="9"/><path d="M3 12h18M12 3c5 5.5 5 12.5 0 18M12 3c-5 5.5-5 12.5 0 18"/>',
};

const round = (value) => Math.round(value * 10) / 10;
const parseSend = (raw) => {
  const match = /^(\+ ?)?(\w+) *(->|~>) *(\w+) *: *(\w+)(\*)?$/.exec(raw);
  if (!match) throw new Error(`Cannot read "${raw}". Write it like "orders ~> operator: A".`);
  return { after: Boolean(match[1]), from: match[2], ours: match[3] === '~>', to: match[4], message: match[5], copy: Boolean(match[6]) };
};

/* Arrows */

function edge(actor, side) {
  const { x, y, w, h, kind } = actor;
  const behind = actor.stack ? 16 : 0; // the sheets behind a stack stick out at the top and the right
  if (side === 'left') return [x - w / 2 - (kind === 'laptop' ? 4 : 0), y];
  if (side === 'right') return [x + w / 2 + (kind === 'laptop' ? 4 : 0) + behind, y];
  if (side === 'top') return [x, y - h / 2 - behind];
  return [x, y + h / 2 + (kind === 'laptop' ? 20 : 6)];
}

// Straight where the two shapes face each other, otherwise right angles.
function route(from, to, hint = {}) {
  const dx = to.x - from.x;
  const dy = to.y - from.y;
  const flat = Math.abs(dx) - (from.w + to.w) / 2 >= Math.abs(dy) - (from.h + to.h) / 2;
  const [out, into] = hint.sides ?? (flat ? (dx > 0 ? ['right', 'left'] : ['left', 'right']) : dy > 0 ? ['bottom', 'top'] : ['top', 'bottom']);
  const shift = hint.shift ?? 0;
  const across = (side) => side === 'left' || side === 'right';
  const start = edge(from, out);
  const end = edge(to, into);
  const gap = 8;
  const back = { left: [-gap, 0], right: [gap, 0], top: [0, -gap], bottom: [0, gap] }[into];
  const tip = [end[0] + back[0], end[1] + back[1]];
  if (hint.via) return [start, ...hint.via, tip];
  if (across(out) !== across(into)) return [start, across(out) ? [tip[0], start[1]] : [start[0], tip[1]], tip];
  // Level the arrow when both shapes are large enough to share a line.
  const axis = across(out) ? 1 : 0;
  const size = axis ? 'h' : 'w';
  const [a, b] = axis ? [from.y, to.y] : [from.x, to.x];
  const low = Math.max(a - from[size] / 2, b - to[size] / 2) + 16;
  const high = Math.min(a + from[size] / 2, b + to[size] / 2) - 16;
  if (low <= high) {
    const small = from[size] < to[size] ? a : b;
    const level = Math.min(high, Math.max(low, small + shift));
    return axis ? [[start[0], level], [tip[0], level]] : [[level, start[1]], [level, tip[1]]];
  }
  const middle = start[1 - axis] + (tip[1 - axis] - start[1 - axis]) * (hint.bend ?? 0.5);
  return axis ? [start, [middle, start[1]], [middle, tip[1]], tip] : [start, [start[0], middle], [tip[0], middle], tip];
}

// Right angles with soft corners.
function pathOf(points, radius = 14) {
  let d = `M${round(points[0][0])} ${round(points[0][1])}`;
  for (let index = 1; index < points.length; index++) {
    const [x, y] = points[index];
    const next = points[index + 1];
    if (!next) {
      d += `L${round(x)} ${round(y)}`;
      break;
    }
    const [px, py] = points[index - 1];
    const cut = Math.min(radius, Math.hypot(x - px, y - py) / 2, Math.hypot(next[0] - x, next[1] - y) / 2);
    const from = [x - Math.sign(x - px) * cut, y - Math.sign(y - py) * cut];
    const to = [x + Math.sign(next[0] - x) * cut, y + Math.sign(next[1] - y) * cut];
    d += `L${round(from[0])} ${round(from[1])}Q${round(x)} ${round(y)} ${round(to[0])} ${round(to[1])}`;
  }
  return d;
}

function midpoint(points, part = 0.5) {
  const lengths = points.slice(1).map(([x, y], index) => Math.hypot(x - points[index][0], y - points[index][1]));
  let left = lengths.reduce((sum, value) => sum + value, 0) * part;
  for (const [index, length] of lengths.entries()) {
    if (left <= length) return points[index].map((value, axis) => value + (points[index + 1][axis] - value) * (length ? left / length : 0));
    left -= length;
  }
  return points.at(-1);
}

/* Shapes */

function text(x, y, value, { size = 17, weight = 700, fill = INK, mono, anchor = 'middle' } = {}) {
  const font = mono ? ' font-family="IBM Plex Mono,Menlo,Consolas,monospace"' : '';
  return `<text x="${round(x)}" y="${round(y)}" font-size="${size}" font-weight="${weight}" fill="${fill}" text-anchor="${anchor}"${font}>${escapeHtml(value)}</text>`;
}
const rect = (x, y, w, h, rx, fill, extra = '') => `<rect x="${round(x)}" y="${round(y)}" width="${round(w)}" height="${round(h)}" rx="${rx}" fill="${fill}"${extra}/>`;
const LINE = ` stroke="${tone('line')}" stroke-width="2.5"`;
const icon = (name, x, y, size, stroke = INK) => `<g transform="translate(${round(x - size / 2)} ${round(y - size / 2)}) scale(${round(size / 24)})" fill="none" stroke="${stroke}" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">${ICONS[name] ?? ''}</g>`;
// A solid shape on a dark edge, so it reads as an object and not as a table cell.
const block = (x, y, w, h, rx, fill) => rect(x, y + 6, w, h, rx, tone('shade')) + rect(x, y, w, h, rx, fill, LINE);
const mirror = (x, y, width) => `<use href="#mirrord" x="${round(x - width / 2)}" y="${round(y - width / 1.12)}" width="${round(width)}" height="${round(width / 0.56)}"/>`;

// A low box gets a smaller icon, so the icon never touches the name.
const iconRadius = (actor) => Math.min(21, (actor.h - (actor.note ? 59 : 48)) / 2);
const SMALLEST_ICON = 14;

const SHAPES = {
  service(actor, [strong, light, on]) {
    const { x, w, h, left, top } = actor;
    const r = iconRadius(actor);
    return block(left, top, w, h, 16, tone('sheet')) + `<circle cx="${x}" cy="${round(top + 13 + r)}" r="${round(r)}" fill="${actor.color ? strong : light}"${LINE}/>` + icon(actor.icon ?? 'gear', x, top + 13 + r, r * 1.15, actor.color ? on : INK) + text(x, top + h - (actor.note ? 29 : 18), actor.label) + (actor.note ? text(x, top + h - 12, actor.note, { size: 13.5, weight: 400, fill: SOFT }) : '');
  },
  browser(actor, [strong, light, on]) {
    const { x, w, h, left, top } = actor;
    const bar = `<path d="M${left} ${top + 26}V${top + 14}a14 14 0 0 1 14-14h${w - 28}a14 14 0 0 1 14 14v12z" fill="${strong}"${LINE}/>`;
    const dots = [16, 29, 42].map((at) => `<circle cx="${left + at}" cy="${top + 13}" r="4" fill="${on}"/>`).join('');
    return block(left, top, w, h, 14, light) + bar + dots + text(x, top + 47, actor.label, { size: 16 });
  },
  app(actor, [strong, light, on]) {
    const { x, w, h, left, top } = actor;
    const strip = `<path d="M${left} ${top + h - 22}h${w}v6a16 16 0 0 1-16 16h${32 - w}a16 16 0 0 1-16-16z" fill="${strong}"${LINE}/>`;
    const lights = [18, 32].map((at) => `<circle cx="${left + at}" cy="${top + h - 11}" r="4.5" fill="${on}"/>`).join('') + [0, 1, 2, 3].map((at) => `<path d="M${left + w - 20 - at * 9} ${top + h - 16}v10" stroke="${on}" stroke-width="2.5"/>`).join('');
    return block(left, top, w, h, 16, light) + strip + lights + text(x, top + 27, actor.label) + (actor.note ? text(x, top + 46, actor.note, { size: 13.5, weight: 400, fill: SOFT }) : '') + (actor.k8s === false ? '' : `<use href="#k8s" x="${left + w - 19}" y="${top - 14}" width="34" height="34"/>`);
  },
  laptop(actor, [strong, light, on]) {
    const { x, w, h, left, top } = actor;
    const base = top + h;
    const parts = [rect(left, top, w, h, 12, tone('frame')), rect(left + 8, top + 8, w - 16, h - 16, 6, light)];
    parts.push(`<path d="M${left} ${base}H${left + w}L${left + w + 16} ${base + 14}H${left - 16}Z" fill="${tone('sheet')}"${LINE} stroke-linejoin="round"/><path d="M${left + 10} ${base + 5.5}H${left + w - 10}" stroke="${tone('line')}" stroke-width="3" stroke-dasharray="6 3"/>`, rect(left - 20, base + 14, w + 40, 6, 3, tone('line')));
    // Who sits here, and some code.
    parts.push(rect(left + 8, top + 8, w - 16, 32, 6, strong), rect(left + 8, top + 30, w - 16, 10, 0, strong));
    parts.push(`<circle cx="${left + 27}" cy="${top + 24}" r="11.5" fill="#fff"/>`, icon('user', left + 27, top + 24, 16, DARK_TEXT), text(left + 46, top + 30, actor.label, { size: 16, fill: on, anchor: 'start' }));
    for (const [index, [indent, length]] of [[0, 46], [10, 34], [10, 52], [0, 28]].entries()) parts.push(rect(left + 20 + indent, top + 54 + index * 13, length, 6, 3, index === 2 ? strong : tone('sheet'), index === 2 ? '' : ` stroke="${strong}" stroke-opacity="0.5" stroke-width="1"`));
    if (actor.mirrord !== false) parts.push(mirror(left + w - 22, top + 25, 13));
    if (actor.note) parts.push(text(x, base + 40, actor.note, { size: 14.5, weight: 500, fill: SOFT, mono: actor.code }));
    return parts.join('');
  },
  // A pipe lying on its side. Messages line up in it, the first one at the open end.
  queue(actor, [strong, light]) {
    const { y, w, h, left, top } = actor;
    const cap = 13;
    const right = left + w;
    const edgeOf = actor.temporary ? ` stroke="${strong}" stroke-width="2.5" stroke-dasharray="8 6"` : LINE;
    const body = `<path d="M${left + cap} ${top}H${right - cap}V${top + h}H${left + cap}A${cap} ${h / 2} 0 0 1 ${left + cap} ${top}Z" fill="${light}"${edgeOf}/><ellipse cx="${right - cap}" cy="${y}" rx="${cap}" ry="${h / 2}" fill="${actor.temporary ? tone('slot') : strong}"${edgeOf}/>`;
    const slots = Array.from({ length: actor.slots }, (_, index) => restingPlace(actor, index)).map(([sx, sy]) => rect(sx - actor.chip / 2, sy - CHIP / 2, actor.chip, CHIP, 10, tone('slot'), ` fill-opacity="0.75" stroke="${actor.temporary ? strong : '#c79445'}" stroke-width="1.5" stroke-dasharray="4 4"`)).join('');
    const logo = actor.logo ? `<use href="#${actor.logo}" x="${left - 6}" y="${top - 32}" width="28" height="28"/>` : '';
    const from = left + (actor.logo ? 28 : 6);
    const title = `<text x="${from}" y="${top - 11}" font-size="16.5" fill="${INK}"><tspan font-weight="700">${escapeHtml(actor.label)}</tspan>${actor.note ? `<tspan dx="7" font-size="13.5" fill="${SOFT}">${escapeHtml(actor.note)}</tspan>` : ''}</text>`;
    return body + slots + logo + title;
  },
  // The part that decides: an inbox on top, and one line per rule.
  router(actor, [strong, , on]) {
    const { w, h, left, top } = actor;
    const parts = [block(left, top, w, h, 22, strong), mirror(left + 34, top + 42, 28), text(left + 60, top + 38, actor.label, { size: 18, fill: on, anchor: 'start' })];
    if (actor.note) parts.push(text(left + 60, top + 57, actor.note, { size: 13.5, weight: 400, fill: on, anchor: 'start' }));
    if (actor.slots) parts.push(rect(left + 16, top + 80, w - 32, trayHeight(actor), 14, '#fff', ' fill-opacity="0.18"'));
    for (const rule of actor.rules ?? []) {
      const [dot] = color(rule.color);
      parts.push(`<g class="rule" data-rule="${escapeHtml(rule.message ?? '')}">${rect(left + 16, rule.y - 19, w - 32, 38, 11, tone('sheet'))}<circle cx="${left + 36}" cy="${rule.y}" r="8" fill="${dot}" stroke="${tone('line')}" stroke-width="2"/>${text(left + 53, rule.y + 5, rule.text, { size: 14.5, weight: 600, mono: rule.code !== false, anchor: 'start' })}</g>`);
    }
    return parts.join('');
  },
  // A small sheet with a title and a few lines: settings, variables, a list.
  card(actor, [strong, light, on]) {
    const { w, h, left, top } = actor;
    const head = `<path d="M${left} ${top + 32}V${top + 12}a12 12 0 0 1 12-12h${w - 24}a12 12 0 0 1 12 12v20z" fill="${strong}"${LINE}/>`;
    // SVG drops spaces at the start of a line, so an indent moves the line instead.
    const lines = (actor.lines ?? []).map((line, index) => text(left + 14 + line.search(/\S|$/) * 14 * 0.6, top + 54 + index * 21, line.trim(), { size: 14, weight: 500, mono: actor.code !== false, anchor: 'start' }));
    return block(left, top, w, h, 12, tone('sheet')) + head + text(left + 14, top + 22, actor.label, { size: 15.5, fill: on, anchor: 'start' }) + lines.join('');
  },
  database(actor, [strong, light]) {
    const { x, w, h, left, top } = actor;
    const cap = 14;
    const ring = (at) => `<path d="M${left} ${at}A${w / 2} ${cap} 0 0 0 ${left + w} ${at}" fill="none"${LINE}/>`;
    return `<path d="M${left} ${top + cap}V${top + h - cap}A${w / 2} ${cap} 0 0 0 ${left + w} ${top + h - cap}V${top + cap}" fill="${light}"${LINE}/>${ring(top + h * 0.5)}<ellipse cx="${x}" cy="${top + cap}" rx="${w / 2}" ry="${cap}" fill="${strong}"${LINE}/>${text(x, top + 50, actor.label, { size: 16 })}`;
  },
};

// How many messages fit next to each other in a router, and how high its tray is.
const trayColumns = (actor) => Math.max(1, Math.min(actor.slots, Math.floor((actor.w - 44 + 10) / (actor.chip + 10))));
const trayHeight = (actor) => 54 + (Math.ceil(actor.slots / trayColumns(actor)) - 1) * (CHIP + 6);

// Where message number "index" rests inside an actor. Wide messages form a small pile.
function restingPlace(actor, index) {
  const { kind, chip } = actor;
  const big = chip > CHIP;
  if (kind === 'queue') return [actor.left + actor.w - 26 - chip / 2 - 8 - index * (chip + 7), actor.y];
  if (kind === 'router') {
    if (!actor.slots) return [actor.x + index * (chip + 10), actor.y];
    const columns = trayColumns(actor);
    return [actor.x + ((index % columns) - (columns - 1) / 2) * (chip + 10), actor.top + 107 + Math.floor(index / columns) * (CHIP + 6)];
  }
  const [dx, dy] = actor.chips ?? (kind === 'app' && actor.note ? [-23, actor.h / 2 - 22] : KINDS[kind].chips) ?? [0, actor.h / 2 + 6];
  if (big) return [actor.x + (actor.chips || kind !== 'app' ? dx : 0) - (kind === 'laptop' && !actor.chips ? Math.max(0, dx + chip / 2 - actor.w / 2 + 12) : 0) + index * 10, actor.y + dy - index * 12];
  return [actor.x + dx + index * (kind === 'laptop' ? -46 : 46), actor.y + dy];
}

function drawActor(name, actor, live) {
  const life = `${actor.from ? ` data-from="${actor.from}"` : ''}${actor.until ? ` data-until="${actor.until}"` : ''}`;
  const glow = actor.kind === 'laptop' ? [28, 10] : [9, 9];
  const [strong] = color(actor.color ?? KINDS[actor.kind].color);
  const halo = !live ? '' : rect(actor.left - glow[0], actor.top - 9, actor.w + glow[0] * 2, actor.h + 20 + glow[1], 26, 'none', ` class="halo" stroke="${strong}" stroke-width="5"`);
  const stack = actor.stack ? [16, 8].map((shift) => rect(actor.left + shift, actor.top - shift, actor.w, actor.h, 16, tone('sheet'), LINE)).join('') : '';
  return `<g class="actor" data-id="${name}"${life}>${halo}<g class="body">${stack}${SHAPES[actor.kind](actor, color(actor.color ?? KINDS[actor.kind].color))}</g></g>`;
}

const zoneLabel = ({ box, labelAt = [22, 32] }) => [box[0] + labelAt[0], box[1] + labelAt[1]];

function drawZone(zone) {
  const [x, y, w, h] = zone.box;
  const [strong, light] = color(zone.color ?? 'violet');
  const logo = zone.logo ? `<use href="#${zone.logo}" x="${x + w - 44}" y="${y - 17}" width="36" height="36"/>` : '';
  return `<g class="zone">${rect(x, y, w, h, 24, light, ` fill-opacity="0.55" stroke="${strong}" stroke-width="2"`)}${text(...zoneLabel(zone), zone.label, { size: 16.5, fill: INK, anchor: 'start' })}${logo}</g>`;
}

const chipWidth = (label) => (label.length > 2 ? label.length * 8.6 + 22 : CHIP);
function drawChip(name, spec = {}) {
  const [fill, , ink] = color(spec.color ?? 'violet');
  const label = spec.label ?? name;
  const wide = label.length > 2;
  const width = chipWidth(label);
  const height = wide ? 32 : CHIP;
  return `<g class="chip" data-message="${escapeHtml(name)}">${rect(-width / 2, -height / 2 + 4, width, height, 10, tone('shade'))}${rect(-width / 2, -height / 2, width, height, 10, fill, LINE)}${text(0, wide ? 5 : 7, label, { size: wide ? 14 : 20, weight: 700, fill: ink, mono: wide })}</g>`;
}

const MARKS = {
  ok: ['teal', '<path d="M-6.5 .5-2 5 7-4.5" />'],
  no: ['coral', '<path d="M-5-5 5 5M5-5-5 5"/>'],
  wait: ['yellow', '<path d="M0-6V1L4 4"/>'],
};
function drawMark(actor, kind) {
  const [name, d] = MARKS[kind] ?? MARKS.ok;
  const [fill, , ink] = color(name);
  const at = actor.kind === 'queue' ? [actor.left + actor.w + 4, actor.top - 2] : actor.kind === 'card' ? [actor.left - 5, actor.top - 7] : [actor.left + 2, actor.top - 2];
  return `<g transform="translate(${round(at[0])} ${round(at[1])})"><g class="pop"><circle r="16" fill="${fill}"${LINE}/><g fill="none" stroke="${ink}" stroke-width="3.5" stroke-linecap="round" stroke-linejoin="round">${d}</g></g></g>`;
}

// A speech bubble whose tail touches the thing it talks about.
function bubble(stage, pointer) {
  const actor = stage.actors[pointer.at];
  const limit = pointer.width ?? 26;
  const lines = [''];
  for (const word of pointer.say.split(' ')) {
    if (lines.at(-1) && (lines.at(-1) + ' ' + word).length > limit) lines.push(word);
    else lines[lines.length - 1] = `${lines.at(-1)} ${word}`.trim();
  }
  const w = Math.max(...lines.map((one) => one.length)) * 8.1 + 30;
  const h = lines.length * 20 + 20;
  const side = pointer.side ?? 'top';
  const reach = 20;
  const extra = actor.kind === 'laptop' && side === 'bottom' ? (actor.note ? 50 : 22) : actor.kind === 'queue' && side === 'top' ? 30 : side === 'bottom' ? 8 : 4;
  const [tx, ty] = {
    top: [actor.x, actor.top - extra],
    bottom: [actor.x, actor.top + actor.h + extra],
    left: [actor.left - extra - (actor.kind === 'laptop' ? 18 : 0), actor.y],
    right: [actor.left + actor.w + extra + (actor.kind === 'laptop' ? 18 : 0), actor.y],
  }[side].map((value, axis) => value + (pointer.shift?.[axis] ?? 0));
  const [width, height] = stage.size;
  const hold = (value, low, high) => Math.min(high, Math.max(low, value));
  const x = side === 'left' ? tx - reach - w : side === 'right' ? tx + reach : hold(tx - w / 2, 8, width - w - 8);
  const y = side === 'top' ? ty - reach - h : side === 'bottom' ? ty + reach : hold(ty - h / 2, 8, height - h - 8);
  return { lines, side, tx, ty, box: [x, y, w, h] };
}
function drawPointer(stage, pointer) {
  const { lines, side, tx, ty, box: [x, y, w, h] } = bubble(stage, pointer);
  const tail = {
    top: `M${tx - 10} ${y + h - 1.5}L${tx} ${ty}L${tx + 10} ${y + h - 1.5}`,
    bottom: `M${tx - 10} ${y + 1.5}L${tx} ${ty}L${tx + 10} ${y + 1.5}`,
    left: `M${x + w - 1.5} ${ty - 10}L${tx} ${ty}L${x + w - 1.5} ${ty + 10}`,
    right: `M${x + 1.5} ${ty - 10}L${tx} ${ty}L${x + 1.5} ${ty + 10}`,
  }[side];
  return `<g class="pop">${rect(x, y, w, h, 13, tone('sheet'), LINE)}<path d="${tail}" fill="${tone('sheet')}"${LINE} stroke-linejoin="round"/>${lines.map((one, index) => text(x + w / 2, y + 25.5 + index * 20, one, { size: 15, weight: 500 })).join('')}</g>`;
}

/* Layout checks: what a reader would notice at once and a writer would not */

// Close to the real width of the letters in our font, a little on the safe side.
const wide = (text, size, weight = 700, mono) => (mono ? text.length * 0.6 : [...text].reduce((sum, letter) => sum + (/[iljtfrI1.,:;'!| ]/.test(letter) ? 0.34 : /[mwMW@%]/.test(letter) ? 0.92 : /[A-Z]/.test(letter) ? 0.7 : 0.6), 0) * (weight > 600 ? 1 : 0.95)) * size;

function boxOf(actor) {
  const { left, top, w, h, kind } = actor;
  if (kind === 'laptop') return [left - 20, top, w + 40, h + (actor.note ? 46 : 20)];
  if (kind === 'queue') return [left - 6, top - 30, w + 6, h + 30];
  return [left, top, w, h + 6];
}
const overlap = ([ax, ay, aw, ah], [bx, by, bw, bh], slack = 0) => Math.min(ax + aw, bx + bw) - Math.max(ax, bx) > slack && Math.min(ay + ah, by + bh) - Math.max(ay, by) > slack;
const together = (a, b) => (a.from ?? 1) <= (b.until ?? 99) && (b.from ?? 1) <= (a.until ?? 99);
const pieces = (points) => points.slice(1).map(([x, y], index) => [Math.min(x, points[index][0]) - 1, Math.min(y, points[index][1]) - 1, Math.abs(x - points[index][0]) + 2, Math.abs(y - points[index][1]) + 2]);

const titleWidth = (actor) => wide(actor.label, 16.5) + (actor.note ? 7 + wide(actor.note, 13.5, 400) : 0) + (actor.logo ? 28 : 6);

function layoutWarnings(stage) {
  const found = [];
  for (const zone of stage.zones) if (zoneLabel(zone)[0] + wide(zone.label, 16.5) > zone.box[0] + zone.box[2] - (zone.logo && !zone.labelAt ? 46 : 8)) found.push(`the name of the area ${zone.label} is too long for it.`);
  const list = Object.entries(stage.actors);
  const [width, height] = stage.size;
  for (const [index, [name, actor]] of list.entries()) {
    const box = boxOf(actor);
    if (box[0] < 2 || box[1] < 2 || box[0] + box[2] > width - 2 || box[1] + box[3] > height - 2) found.push(`${name} goes past the edge of the picture.`);
    for (const [other, two] of list.slice(index + 1)) if (together(actor, two) && overlap(box, boxOf(two), 1)) found.push(`${name} and ${other} overlap.`);
    const room = { laptop: actor.w - 82, router: actor.w - 74, queue: actor.w + 20 }[actor.kind] ?? actor.w - 16;
    const label = actor.kind === 'queue' ? titleWidth(actor) : wide(actor.label, { laptop: 16, browser: 16, database: 16, router: 18 }[actor.kind] ?? 17);
    if (label > room) found.push(`the name of ${name} is too long for its shape. Make it about ${Math.ceil((label - room) / 10) * 10} wider or say it shorter.`);
    if (actor.kind === 'service' && iconRadius(actor) < SMALLEST_ICON) found.push(`${name} is too low for its icon. Make it higher.`);
    if (actor.note && ['browser', 'card', 'database'].includes(actor.kind)) found.push(`${name} is a ${actor.kind}, which has no place for a note.`);
    if (actor.note && !['queue', 'laptop'].includes(actor.kind) && wide(actor.note, 13.5, 400) > room) found.push(`the note of ${name} is too long for its shape.`);
    if (actor.note && actor.kind === 'laptop' && wide(actor.note, 14.5, 500, actor.code) > actor.w + 40) found.push(`the note of ${name} is too long for its shape.`);
    const fits = Math.max(1, Math.floor((actor.w - 40) / (actor.chip + 7)));
    if (actor.kind === 'queue' && actor.slots > fits) found.push(`${name} has room for ${fits} messages, not ${actor.slots}. Make it wider or give it fewer slots.`);
    if (actor.kind === 'router' && !actor.slots && stage.steps.some((step) => step.sends.some((send) => send.to === name))) found.push(`${name} receives messages but has no place for them. Give it "slots" and about 60 more height.`);
    if (actor.kind === 'router' && actor.slots && actor.top + 80 + trayHeight(actor) + 8 > Math.min(actor.top + actor.h + 8, ...(actor.rules ?? []).map((rule) => rule.y - 19))) found.push(`the tray of ${name} does not fit. Make it higher or move its rules down.`);
    for (const line of actor.lines ?? []) if (wide(line, 14, 500, actor.code !== false) > actor.w - 24) found.push(`the line "${line}" is too long for ${name}.`);
    if (actor.lines && 54 + (actor.lines.length - 1) * 21 + 12 > actor.h) found.push(`${name} is too low for its ${actor.lines.length} lines.`);
    if (actor.icon && !ICONS[actor.icon]) found.push(`there is no icon called "${actor.icon}". Use one of ${Object.keys(ICONS).join(', ')}.`);
    for (const rule of actor.rules ?? []) if (wide(rule.text, 14.5, 600, rule.code !== false) > actor.w - 78) found.push(`the rule "${rule.text}" is too long for ${name}.`);
    for (const arrow of stage.arrows) {
      const [from, to] = arrow.name.split('>');
      if (name !== from && name !== to && together(actor, arrow.hint) && pieces(arrow.points).some((piece) => overlap(piece, box, 0))) found.push(`the arrow ${from} > ${to} runs through ${name}.`);
    }
  }
  for (const arrow of stage.arrows) {
    const length = arrow.points.slice(1).reduce((sum, [x, y], index) => sum + Math.hypot(x - arrow.points[index][0], y - arrow.points[index][1]), 0);
    if (arrow.points.slice(1).some(([x, y], index) => Math.abs(x - arrow.points[index][0]) > 2 && Math.abs(y - arrow.points[index][1]) > 2)) found.push(`the arrow ${arrow.name.replace('>', ' > ')} runs at an angle. Set "sides" next to its "via".`);
    for (const end of arrow.name.split('>')) {
      const actor = stage.actors[end];
      if (actor.kind === 'queue' && pieces(arrow.points).some((piece) => overlap(piece, [actor.left, actor.top - 27, Math.min(actor.w + 20, titleWidth(actor)), 20], 0))) found.push(`the arrow ${arrow.name.replace('>', ' > ')} runs through the name of ${end}. Move it with "shift".`);
    }
    for (const zone of stage.zones) {
      const [x, y] = zoneLabel(zone);
      if (pieces(arrow.points).some((piece) => overlap(piece, [x - 8, y - 14, wide(zone.label, 16.5) * 1.1 + 16, 18], 0))) found.push(`the arrow ${arrow.name.replace('>', ' > ')} runs through the name of the area ${zone.label}. Move the name with "labelAt".`);
    }
    if (length < 34) found.push(`the arrow ${arrow.name.replace('>', ' > ')} is too short to see a message on it. Move the two apart.`);
  }
  for (const [index, step] of stage.steps.entries()) {
    const boxes = step.point.map((pointer) => ({ pointer, box: bubble(stage, pointer).box }));
    for (const [at, { pointer, box }] of boxes.entries()) {
      const [x, y, w, h] = box;
      if (x < 0 || y < 0 || x + w > width || y + h > height) found.push(`the bubble "${pointer.say}" does not fit on the ${pointer.side ?? 'top'}.`);
      for (const [name, actor] of list) if (name !== pointer.at && (actor.from ?? 1) <= index + 1 && (actor.until ?? 99) >= index + 1 && overlap(box, boxOf(actor), 2)) found.push(`the bubble "${pointer.say}" covers ${name}.`);
      for (const { name, points } of stage.arrows) if (step.sends.some((send) => send.arrow === name) && pieces(points).some((piece) => overlap(piece, box, 0))) found.push(`the bubble "${pointer.say}" covers the arrow ${name.replace('>', ' > ')} while a message is on it.`);
      for (const other of boxes.slice(at + 1)) if (overlap(box, other.box)) found.push(`two bubbles of step ${index + 1} overlap.`);
    }
  }
  return found.map((one) => `${stage.id}: ${one}`);
}

/* Reading and drawing a stage */

const isMap = (value) => value && typeof value === 'object' && !Array.isArray(value);
const merge = (base, over) => (isMap(base) && isMap(over) ? Object.fromEntries([...new Set([...Object.keys(base), ...Object.keys(over)])].filter((key) => over[key] !== null).map((key) => [key, key in over ? merge(base[key], over[key]) : base[key]])) : over);
const swap = (value, words) => (typeof value === 'string' ? Object.entries(words).reduce((text, [from, to]) => text.split(from).join(to), value) : Array.isArray(value) ? value.map((one) => swap(one, words)) : isMap(value) ? Object.fromEntries(Object.entries(value).map(([key, one]) => [key, swap(one, words)])) : value);

// Every stage of a folder, with "like" filled in.
export function loadStages(folder) {
  const names = existsSync(folder) ? readdirSync(folder).filter((file) => file.endsWith('.stage.yaml')) : [];
  const files = new Map(names.map((name) => [name.replace('.stage.yaml', ''), resolve(folder, name)]));
  const full = (id, seen = []) => {
    const { like, words = {}, ...own } = parseYaml(readFileSync(files.get(id), 'utf8'));
    if (!like) return own;
    if (!files.has(like) || seen.includes(like)) throw new Error(`${id}: "like: ${like}" does not name another stage.`);
    const { replaces, after, ...base } = full(like, [...seen, id]);
    return merge(swap(base, words), own);
  };
  // One broken file is reported and does not stop the others.
  return [...files.keys()].sort().map((id) => {
    try {
      const spec = full(id);
      return { id, spec, stage: readStage(id, spec), places: [spec.replaces ?? []].flat(), after: spec.after };
    } catch (error) {
      return { id, error: `${error.message.startsWith(id) ? '' : `${id}: `}${error.message.split('\n')[0]}` };
    }
  });
}

export function readStage(id, spec) {
  // Every resting place is wide enough for the widest message.
  const chip = Math.max(CHIP, ...Object.entries(spec.messages ?? {}).map(([name, one]) => chipWidth(String(one.label ?? name))));
  const actors = Object.fromEntries(
    Object.entries(spec.actors).map(([name, actor]) => {
      if (!KINDS[actor.kind]) throw new Error(`${id}: unknown kind "${actor.kind}" for ${name}. Use one of ${Object.keys(KINDS).join(', ')}.`);
      const [x, y] = actor.at;
      const [w, h] = actor.size ?? [KINDS[actor.kind].w, KINDS[actor.kind].h];
      const slots = actor.slots ?? (actor.kind === 'queue' ? Math.floor((w - 40) / (chip + 7)) : 0);
      return [name, { ...actor, chip, x, y, w, h, left: x - w / 2, top: y - h / 2, slots }];
    }),
  );
  const messages = Object.fromEntries(Object.entries(spec.messages ?? {}).map(([name, one]) => [name, one.label === undefined ? one : { ...one, label: String(one.label) }]));
  const arrows = new Map();
  const known = (name, step) => {
    if (!actors[name]) throw new Error(`${id}, step ${step}: there is no actor called "${name}".`);
  };
  const steps = spec.steps.map((step, index) => {
    if (!step.title || !step.say) throw new Error(`${id}, step ${index + 1}: a step needs a title and a sentence.`);
    for (const pointer of [step.point ?? []].flat()) {
      const odd = Object.keys(pointer).find((key) => !['at', 'say', 'side', 'width', 'shift', 'late'].includes(key));
      if (odd) throw new Error(`${id}, step ${index + 1}: "${odd}" is not a bubble setting. Put quotes around a text that has a comma.`);
    }
    for (const name of [...(step.clear ?? []), ...Object.keys(step.mark ?? {}), ...[step.point ?? []].flat().map((one) => one.at)]) known(name, index + 1);
    return {
      ...step,
      point: [step.point ?? []].flat(),
      sends: [step.send ?? []].flat().map((raw) => {
        const send = parseSend(raw);
        const name = `${send.from}>${send.to}`;
        for (const end of [send.from, send.to]) known(end, index + 1);
        if (!messages[send.message]) throw new Error(`${id}, step ${index + 1}: describe the message "${send.message}" under "messages".`);
        // An arrow lives as long as both of its ends, unless it says otherwise.
        const ends = [actors[send.from], actors[send.to]];
        const life = { from: Math.max(...ends.map((one) => one.from ?? 1)), until: Math.min(...ends.map((one) => one.until ?? 99)) };
        const hint = { ...(life.from > 1 && { from: life.from }), ...(life.until < 99 && { until: life.until }), ...spec.arrows?.[name.replace('>', ' > ')] };
        if (!arrows.has(name)) arrows.set(name, { name, ours: send.ours, steps: [], points: route(actors[send.from], actors[send.to], hint), hint });
        const arrow = arrows.get(name);
        if (!arrow.steps.includes(index + 1)) arrow.steps.push(index + 1);
        return { arrow: name, from: send.from, to: send.to, message: send.message, after: send.after, copy: send.copy };
      }),
    };
  });
  const view = spec.view ?? 'steps';
  const warnings = [];
  if (arrows.size > FULL_VIEW_MAX_ARROWS) warnings.push(`${id}: ${arrows.size} arrows is a lot for one picture. Split it in two.`);
  const crossing = crossings([...arrows.values()].filter((arrow) => !arrow.hint.until));
  if (crossing) warnings.push(`${id}: ${crossing} arrows cross. Move an actor.`);
  const stage = { id, title: spec.title, alt: spec.alt, size: spec.size, view, actors, zones: spec.zones ?? [], messages, arrows: [...arrows.values()], steps, warnings };
  warnings.push(...layoutWarnings(stage));
  return stage;
}

function crossings(arrows) {
  const pieces = arrows.flatMap((arrow, owner) => arrow.points.slice(1).map((point, index) => ({ owner, a: arrow.points[index], b: point })));
  const side = (p, q, r) => Math.sign((q[0] - p[0]) * (r[1] - p[1]) - (q[1] - p[1]) * (r[0] - p[0]));
  let count = 0;
  for (const [index, one] of pieces.entries())
    for (const two of pieces.slice(index + 1))
      if (one.owner !== two.owner && side(one.a, one.b, two.a) * side(one.a, one.b, two.b) < 0 && side(two.a, two.b, one.a) * side(two.a, two.b, one.b) < 0) count++;
  return count;
}

// The picture with every arrow numbered. "live" adds the parts the page script shows step by step.
export function drawStage(stage, symbols, { live } = {}) {
  const [width, height] = stage.size;
  const prefix = `${stage.id}${live ? 'l' : ''}`.replace(/\W/g, '');
  const used = new Set(['mirrord', 'k8s', ...stage.zones.map((zone) => zone.logo), ...Object.values(stage.actors).map((actor) => actor.logo)].filter(Boolean));
  const head = (name, fill) => `<marker id="${prefix}-${name}" viewBox="0 0 12 12" refX="7" refY="6" markerWidth="17" markerHeight="17" markerUnits="userSpaceOnUse" orient="auto"><path d="M1.5 1.5 11 6 1.5 10.5z" fill="${fill}" stroke="${fill}" stroke-width="1.5" stroke-linejoin="round"/></marker>`;
  const grid = `<pattern id="${prefix}-dots" width="22" height="22" patternUnits="userSpaceOnUse"><circle cx="2" cy="2" r="1.2" fill="${tone('dots')}"/></pattern>`;
  const parts = [`<defs>${head('ink', tone('arrow'))}${head('ours', tone('ours'))}${head('off', tone('off'))}${grid}${[...used].map((name) => symbols[name] ?? '').join('')}</defs>`, `<rect width="${width}" height="${height}" fill="${tone('paper')}"/><rect width="${width}" height="${height}" fill="url(#${prefix}-dots)"/>`];
  for (const zone of stage.zones) parts.push(drawZone(zone));
  for (const arrow of stage.arrows) {
    const d = pathOf(arrow.points);
    const off = arrow.hint.until;
    const life = [arrow.hint.from && ` data-from="${arrow.hint.from}"`, off && ` data-until="${off}"`].filter(Boolean).join('');
    const stroke = tone(off && !live ? 'off' : arrow.ours ? 'ours' : 'arrow');
    const end = off && !live ? 'off' : arrow.ours ? 'ours' : 'ink';
    parts.push(`<g class="arrow" data-arrow="${escapeHtml(arrow.name)}"${life}><path class="track" d="${d}" fill="none" stroke="${tone(arrow.ours ? 'ours-track' : 'track')}" stroke-width="13" stroke-linecap="round" stroke-linejoin="round"/><path class="flow" d="${d}" fill="none" stroke="${stroke}" stroke-width="3.5" stroke-linejoin="round"${off && !live ? ' stroke-dasharray="7 7"' : ''} marker-end="url(#${prefix}-${end})"/></g>`);
  }
  if (live) parts.push('<g class="trails"></g>');
  for (const [name, actor] of Object.entries(stage.actors)) parts.push(drawActor(name, actor, live));
  for (const arrow of stage.arrows) {
    const [x, y] = midpoint(arrow.points, arrow.hint.number ?? 0.5);
    const label = arrow.steps.join(', ');
    const wide = arrow.steps.length > 1 ? 9 : 0;
    parts.push(`<g class="number" data-steps="${arrow.steps.join(',')}">${rect(x - 15 - wide, y - 15, 30 + wide * 2, 30, 15, tone('yellow'), LINE)}${text(x, y + 5.5, label, { size: 16, fill: tone('yellow-on') })}</g>`);
  }
  if (live) {
    parts.push(`<g class="live"></g>`);
    for (const [index, step] of stage.steps.entries()) {
      const marks = Object.entries(step.mark ?? {}).map(([name, kind]) => drawMark(stage.actors[name], kind)).join('');
      if (marks) parts.push(`<g class="marks" data-step="${index}">${marks}</g>`);
      for (const pointer of step.point) parts.push(`<g class="pointer" data-step="${index}" data-at="${pointer.at}"${pointer.late ? ' data-late=""' : ''}>${drawPointer(stage, pointer)}</g>`);
    }
    parts.push(`<g class="chips" style="display:none">${Object.entries(stage.messages).map(([name, spec]) => drawChip(name, spec)).join('')}</g>`);
  }
  const root = live ? 'aria-hidden="true"' : `xmlns="http://www.w3.org/2000/svg" width="${width}" height="${height}" role="img" aria-labelledby="t d"`;
  const words = live ? '' : `<title id="t">${escapeHtml(stage.title)}</title><desc id="d">${escapeHtml(stage.alt)}</desc>`;
  return `<svg ${root} viewBox="0 0 ${width} ${height}" font-family="Poppins,Inter,Helvetica,Arial,sans-serif">${words}${parts.join('')}</svg>`;
}

const startOf = (stage) => Object.fromEntries(Object.entries(stage.messages).filter(([, one]) => one.start).map(([name, one]) => [name, one.start]));

// Every step as the reader sees it at its end, and the whole picture last. For looking at a stage without the site.
export function drawSheet(stage, symbols, theme = 'light') {
  const [width, height] = stage.size;
  const states = placeMessages(stage.steps, startOf(stage));
  const cells = stage.steps.map((step, index) => {
    const active = new Set(step.sends.map((send) => send.arrow));
    const hidden = [...Object.entries(stage.actors).map(([name, one]) => [`.actor[data-id="${name}"]`, one]), ...stage.arrows.map((one) => [`.arrow[data-arrow="${escapeHtml(one.name)}"]`, one.hint])].filter(([, one]) => (one.from ?? 1) > index + 1 || (one.until ?? 99) < index + 1);
    const chips = states[index].after.map((one) => {
      const [x, y] = restingPlace(stage.actors[one.at], Math.min(3, one.slot));
      return `<g transform="translate(${x} ${y})">${drawChip(one.message, stage.messages[one.message])}</g>`;
    });
    const css = [`.halo,.number,.pointer,.marks{opacity:0}`, `.pointer[data-step="${index}"],.marks[data-step="${index}"]{opacity:1}`, ...stage.arrows.filter((one) => !active.has(one.name)).map((one) => `.arrow[data-arrow="${escapeHtml(one.name)}"]{opacity:0.4}`), ...hidden.map(([selector]) => `${selector}{opacity:0}`)];
    const scoped = css.map((rule) => rule.replace(/(^|,)\./g, `$1#s${index} .`)).join('');
    return { title: `${index + 1}. ${step.title}: ${step.say}`, body: `<style>${scoped}</style><g id="s${index}">${drawStage(stage, symbols, { live: true }).replace('<g class="live"></g>', `<g class="live">${chips.join('')}</g>`)}</g>` };
  });
  cells.push({ title: 'Whole picture', body: drawStage(stage, symbols) });
  const rows = Math.ceil(cells.length / 2);
  const step = height + 50;
  const drawn = cells.map(({ title, body }, index) => `<g transform="translate(${(index % 2) * (width + 20)} ${Math.floor(index / 2) * step})">${text(8, 30, title.length > 118 ? `${title.slice(0, 115)}...` : title, { size: 15, anchor: 'start' })}<g transform="translate(0 44)">${body.replace(/<svg [^>]*viewBox/, `<svg xmlns="http://www.w3.org/2000/svg" width="${width}" height="${height}" viewBox`)}</g></g>`);
  return paint(`<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" viewBox="0 0 ${width * 2 + 20} ${rows * step}" width="${width * 2 + 20}" height="${rows * step}" font-family="Poppins,Inter,Helvetica,Arial,sans-serif"><rect width="100%" height="100%" fill="${tone('sheet')}"/>${drawn.join('')}</svg>`, theme);
}

// The block that goes into the page: a real image, the steps as real text, and the parts the script animates.
export function stageHtml(stage, symbols, src, darkSrc) {
  const [width, height] = stage.size;
  const places = Object.fromEntries(Object.entries(stage.actors).map(([name, actor]) => [name, Array.from({ length: 4 }, (_, index) => restingPlace(actor, index).map(round))]));
  const plan = JSON.stringify({ view: stage.view, places, colors: Object.fromEntries(Object.entries(stage.messages).map(([name, one]) => [name, color(one.color ?? 'violet')[0]])), start: startOf(stage), steps: stage.steps.map((step) => ({ sends: step.sends, clear: step.clear ?? [] })) }).replace(/</g, '\\u003c');
  const list = stage.steps.map((step) => `<li><strong>${escapeHtml(step.title)}.</strong> <span>${escapeHtml(step.say)}</span></li>`).join('');
  const legend = Object.entries(stage.messages).filter(([, one]) => one.means).map(([name, one]) => `<li><b style="background:${color(one.color)[0]};color:${color(one.color)[2]}">${escapeHtml((one.label ?? name).length > 2 ? '' : (one.label ?? name))}</b>${escapeHtml(one.means)}</li>`);
  if (stage.arrows.some((arrow) => arrow.ours)) legend.push('<li><i></i>handled by mirrord</li>');
  return (
    `<figure class="mb-stage" data-view="${stage.view}">` +
    `<figcaption>${escapeHtml(stage.title)}</figcaption>` +
    `<div class="mb-stage-art"><img class="mb-diagram mb-on-light" src="${src}" alt="${escapeHtml(stage.alt)}" width="${width}" height="${height}" loading="lazy" decoding="async"><img class="mb-diagram mb-on-dark" src="${darkSrc}" alt="" width="${width}" height="${height}" loading="lazy" decoding="async"></div>` +
    `<ul class="mb-stage-legend">${legend.join('')}</ul>` +
    `<ol class="mb-stage-steps">${list}</ol>` +
    `<template class="mb-stage-live" data-pagefind-ignore="all">${drawStage(stage, symbols, { live: true })}</template>` +
    `<script type="application/json">${plan}</script></figure>`
  ).replace(/\n+/g, ' ');
}

// Collects the shared drawings (mirrord mirror, Kubernetes wheel, broker logos) from the diagrams we already have.
export function symbolsFrom(svgs) {
  const symbols = {};
  for (const svg of svgs)
    for (const [whole, id] of svg.matchAll(/<symbol id="([\w-]+)"[\s\S]*?<\/symbol>/g)) symbols[id] ??= whole.replace(/\s+/g, ' ').replace(/> </g, '><');
  return symbols;
}
