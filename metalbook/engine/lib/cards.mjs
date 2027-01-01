// The picture other sites show when somebody shares a link: the title, a line about the page, and its first diagram.
// Letters are drawn as shapes, so the result does not depend on the fonts of the machine that builds it.
import { createHash } from 'node:crypto';
import { copyFileSync, existsSync, mkdirSync, readFileSync, readdirSync, writeFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { create } from 'fontkitten';
import sharp from 'sharp';

const [WIDTH, HEIGHT] = [1200, 630];
const LEFT = 64;
const TEXT_WIDTH = 500;
const PICTURE = [620, 70, 540, 490]; // left, top, width, height
const AT_ONCE = 6;
const round = (value) => Math.round(value * 100) / 100;
const decode = (text) => text.replace(/&quot;/g, '"').replace(/&#x27;|&#39;/g, "'").replace(/&lt;/g, '<').replace(/&gt;/g, '>').replace(/&amp;/g, '&');

// fonts: { sans: { 400: file, 600: file }, mono: { ... } }
function letters(fonts) {
  const open = Object.fromEntries(Object.entries(fonts).map(([family, weights]) => [family, Object.entries(weights).map(([weight, file]) => ({ weight: Number(weight), font: create(readFileSync(file)), shapes: new Map() }))]));
  const face = (family, weight) => open[family].reduce((best, one) => (Math.abs(one.weight - weight) < Math.abs(best.weight - weight) ? one : best));
  const glyphs = ({ font }, text) => [...text].filter((letter) => font.hasGlyphForCodePoint(letter.codePointAt(0))).map((letter) => font.glyphForCodePoint(letter.codePointAt(0)));
  const width = (text, size, { family = 'sans', weight = 400 } = {}) => {
    const one = face(family, weight);
    return (glyphs(one, text).reduce((sum, glyph) => sum + glyph.advanceWidth, 0) * size) / one.font.unitsPerEm;
  };
  const draw = (text, x, y, size, fill, { family = 'sans', weight = 400 } = {}) => {
    const one = face(family, weight);
    let at = 0;
    const shapes = glyphs(one, text).map((glyph) => {
      if (!one.shapes.has(glyph.id)) one.shapes.set(glyph.id, glyph.path.toSVG());
      const shape = `<path transform="translate(${at})" d="${one.shapes.get(glyph.id)}"/>`;
      at += glyph.advanceWidth;
      return shape;
    });
    const scale = size / one.font.unitsPerEm;
    return `<g fill="${fill}" transform="translate(${round(x)} ${round(y)}) scale(${scale} ${-scale})">${shapes.join('')}</g>`;
  };
  const wrap = (text, size, limit, look) => {
    const lines = [''];
    for (const word of text.split(/\s+/)) {
      const longer = `${lines.at(-1)} ${word}`.trim();
      if (lines.at(-1) && width(longer, size, look) > limit) lines.push(word);
      else lines[lines.length - 1] = longer;
    }
    return lines;
  };
  // Replaces the <text> parts of a drawing with shapes.
  const outline = (svg) =>
    svg.replace(/<text ([^>]*)>([\s\S]*?)<\/text>/g, (_, attributes, inside) => {
      const get = (from, name) => new RegExp(`(?:^|\\s)${name}="([^"]*)"`).exec(from)?.[1];
      const pieces = inside.includes('<tspan') ? [...inside.matchAll(/<tspan([^>]*)>([^<]*)<\/tspan>/g)].map(([, own, text]) => ({ own, text })) : [{ own: '', text: inside }];
      const looks = pieces.map(({ own, text }) => {
        const pick = (name) => get(own, name) ?? get(attributes, name);
        const look = { family: /mono/i.test(pick('font-family') ?? '') ? 'mono' : 'sans', weight: Number(pick('font-weight') ?? 400) };
        const size = Number(pick('font-size'));
        return { text: decode(text), size, look, fill: pick('fill'), gap: Number(get(own, 'dx') ?? 0), width: width(decode(text), size, look) };
      });
      const total = looks.reduce((sum, one) => sum + one.gap + one.width, 0);
      let x = Number(get(attributes, 'x')) - { middle: total / 2, end: total }[get(attributes, 'text-anchor')] || Number(get(attributes, 'x'));
      return looks.map((one) => {
        x += one.gap;
        const shape = draw(one.text, x, Number(get(attributes, 'y')), one.size, one.fill, one.look);
        x += one.width;
        return shape;
      }).join('');
    });
  return { width, draw, wrap, outline };
}

// Shrinks the title until it fits, and cuts the description at a whole word.
function words(pen, { title, description }) {
  let size = 62;
  let lines;
  do lines = pen.wrap(title, (size -= 4), TEXT_WIDTH, { weight: 600 });
  while (size > 34 && (lines.length > 3 || lines.some((line) => pen.width(line, size, { weight: 600 }) > TEXT_WIDTH)));
  const about = pen.wrap((description ?? '').replaceAll('`', ''), 23, TEXT_WIDTH, {});
  const room = Math.max(2, 5 - lines.length + 1);
  if (about.length > room) {
    about.length = room;
    about[room - 1] = `${about[room - 1].split(' ').slice(0, -1).join(' ').replace(/[,;:.]$/, '')}...`;
  }
  return { size, lines, about };
}

export function cardSvg(pen, { title, description, label, color, picture, big, logo, theme }) {
  const { size, lines, about } = words(pen, { title, description });
  const height = lines.length * size * 1.16 + 22 + about.length * 34;
  let y = Math.max(150, (HEIGHT - height) / 2 + 20);
  const parts = [`<rect width="${WIDTH}" height="${HEIGHT}" fill="${theme.paper}"/><rect width="${WIDTH}" height="${HEIGHT}" fill="url(#card-dots)"/><rect width="10" height="${HEIGHT}" fill="${color}"/>`];
  parts.push(`<svg x="${LEFT}" y="56" width="${142 * 1.35}" height="${40 * 1.35}" viewBox="0 0 142 40" color="${theme.text}">${pen.outline(logo)}</svg>`);
  for (const line of lines) parts.push(pen.draw(line, LEFT, (y += size * 1.16) - size * 0.2, size, theme.text, { weight: 600 }));
  y += 22;
  for (const line of about) parts.push(pen.draw(line, LEFT, (y += 34) - 8, 23, theme.soft));
  parts.push(`<circle cx="${LEFT + 8}" cy="${HEIGHT - 62}" r="8" fill="${color}"/>`, pen.draw(label, LEFT + 28, HEIGHT - 54, 22, theme.soft, { weight: 500 }));
  const [px, py, pw, ph] = PICTURE;
  if (picture) {
    const [w, h] = picture.size;
    const scale = Math.min(pw / w, ph / h);
    const [x, top] = [px + (pw - w * scale) / 2, py + (ph - h * scale) / 2];
    parts.push(`<rect x="${x - 7}" y="${top - 7}" width="${w * scale + 14}" height="${h * scale + 14}" rx="20" fill="${theme.paper}" stroke="${color}" stroke-width="2.5"/>`, `<svg x="${x}" y="${top}" width="${w * scale}" height="${h * scale}" viewBox="0 0 ${w} ${h}">${pen.outline(picture.svg.replace(/^<svg[^>]*>|<\/svg>$|<title[\s\S]*?<\/title>|<desc[\s\S]*?<\/desc>/g, ''))}</svg>`);
  } else {
    const middle = px + pw / 2 + 20;
    parts.push(`<circle cx="${middle}" cy="${HEIGHT / 2}" r="205" fill="${color}" fill-opacity="0.16"/><circle cx="${middle}" cy="${HEIGHT / 2}" r="150" fill="${color}" fill-opacity="0.22"/>`);
    if (big) parts.push(pen.draw(big, middle - pen.width(big, 84, { weight: 700 }) / 2, HEIGHT / 2 + 30, 84, theme.text, { weight: 700 }));
    else parts.push(theme.mark(middle, HEIGHT / 2));
  }
  return `<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="${WIDTH}" height="${HEIGHT}" viewBox="0 0 ${WIDTH} ${HEIGHT}"><defs><pattern id="card-dots" width="24" height="24" patternUnits="userSpaceOnUse"><circle cx="2" cy="2" r="1.3" fill="${theme.dots}"/></pattern>${theme.symbols}</defs>${parts.join('')}</svg>`;
}

// cards: [{ file, title, ... }]. A picture is drawn again only when something in it changed.
export async function drawCards(cards, { fonts, theme, folder, cache }) {
  const pen = letters(fonts);
  mkdirSync(cache, { recursive: true });
  for (let index = 0; index < cards.length; index += AT_ONCE)
    await Promise.all(
      cards.slice(index, index + AT_ONCE).map(async (card) => {
        const svg = cardSvg(pen, { ...card, theme });
        const kept = resolve(cache, `${createHash('sha1').update(svg).digest('hex')}.png`);
        if (!existsSync(kept)) writeFileSync(kept, await sharp(Buffer.from(svg)).png({ palette: true, colours: 128, effort: 4 }).toBuffer());
        const target = resolve(folder, card.file);
        mkdirSync(resolve(target, '..'), { recursive: true });
        copyFileSync(kept, target);
      }),
    );
}
