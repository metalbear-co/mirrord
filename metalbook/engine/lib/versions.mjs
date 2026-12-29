// Reads release lists out of changelogs, and finds the version notes inside pages.
import { deleteDraw, quietDraw, quietLine } from './quiet.mjs';
import { slugger } from './slug.mjs';

const RELEASE = /^## \[?(\d+\.\d+\.\d+)\]?(?:\([^)]*\))? - (\d{4}-\d{2}-\d{2})/;

export function readReleases(text) {
  const slug = slugger();
  const releases = [];
  let current;
  let kind;
  for (const line of text.split('\n')) {
    const heading = /^(#{2,6}) (.*)$/.exec(line);
    if (heading) {
      const anchor = slug(heading[2].trim());
      const release = RELEASE.exec(line);
      if (release) {
        current = { version: release[1], date: release[2], anchor, changes: [] };
        releases.push(current);
        kind = null;
      } else if (current) kind = heading[2].trim();
    } else if (current && kind && /^- /.test(line)) current.changes.push({ kind, text: line.slice(2).trim() });
    else if (current?.changes.length && /^ {2,}\S/.test(line)) current.changes.at(-1).text += ` ${line.trim()}`;
  }
  return releases;
}

export function compare(a, b) {
  const [x, y] = [a, b].map((version) => version.split('.').map(Number));
  return x[0] - y[0] || x[1] - y[1] || x[2] - y[2];
}

// Stands for "the next release" until that release is in the changelog. Higher than any real version.
export const NEXT = '99999.0.0';
const SOON = 5; // minor versions ahead of the newest release that can still be one we plan
const NEXT_NOTE = /\{version:\s*([^}]+?)\s*\}/g;
const plainWords = (text) => text.replace(/[`*]/g, '').replace(/\s+/g, ' ').toLowerCase();

// "operator {version: snapshot of the source}" becomes the version of the release whose changelog has these words.
// "operator {version: INT-1606}" or "operator {version: #3212}" becomes the version of the release that first held the code of that ticket or pull request.
// Until there is one it stays "the next release". Nothing is guessed: no match, or two, is reported and changes nothing.
export function fillNext(text, releases, report = () => {}, tickets = {}) {
  return text.replace(NEXT_NOTE, (note, words, offset) => {
    // The product is the last one named before the note.
    const before = text.slice(text.lastIndexOf('\n\n', offset) + 1, offset).toLowerCase();
    const [product] = releases.map(({ names, id }) => [id, Math.max(...names.map((name) => before.lastIndexOf(name.toLowerCase())))]).filter(([, at]) => at >= 0).sort((a, b) => b[1] - a[1])[0] ?? [];
    if (!product) {
      report({ words, wrong: 'names no product before it' });
      return NEXT;
    }
    if (/^([A-Z]{2,}-|#)\d+$/.test(words)) {
      const one = tickets[product]?.[words];
      if (one?.releases.length) {
        // The first one stays the answer when a fix for the same ticket follows later.
        if (one.releases.length > 1) report({ words, product, parts: one.releases });
        return one.releases[0];
      }
      report({ words, product });
      return NEXT;
    }
    const wanted = plainWords(words);
    const found = releases.find(({ id }) => id === product).list.filter((release) => release.changes.some((change) => plainWords(change.text).includes(wanted)));
    if (found.length === 1) return found[0].version;
    report({ words, product, wrong: found.length ? `matches ${found.length} releases (${found.map((one) => one.version).join(', ')}), so use more words` : null });
    return NEXT;
  });
}

// "operator 99999.0.0 or later" is written as "the next operator release".
export function nextWords(products) {
  const names = products.flatMap((product) => product.names).sort((a, b) => b.length - a.length).join('|');
  const note = new RegExp(`(?:\\b(?:the|an?) )?\\b(${names})s?(?: versions?| releases?)?\\s+${NEXT.replace(/\./g, '\\.')}(?:\\s+(?:or|and)\\s+(?:later|newer|above|higher|up))?`, 'gi');
  return (text) => text.replace(note, 'the next $1 release').replaceAll(NEXT, 'the next release');
}

const BEFORE = '(older than|earlier than|before|below|prior to)';
const AFTER = '(\\s+(?:(?:or|and|on|upwards?)\\s+)?(?:later|newer|above|higher|up|onwards?|older|earlier|below)\\b|\\+)?';
const OPEN = '(?:>=\\s*|\\*\\*|`)*(?:>=\\s*)?v?';
const NUMBER = '(\\d+\\.\\d+\\.\\d+)';
// The plus of `3.141.0+` may sit inside the code marks.
const CLOSE = '\\+?(?:`|\\*\\*)*';
const KEEP = /(!?\[(?:\\.|[^\]\\])*\]\([^)]*\))|(<[a-z/][^>]*>)|(https?:\/\/\S+)/gi;

const NEEDS = /\b(requires?|needs?|added in|minimum|at least|available|introduced)\b/i;

// The same rule as in the page script: "requires X" or "X or later" on its own, not "From X, the user needs a role".
function asks(line, version) {
  const before = line.slice(0, line.indexOf(version)).split(/[.:!?]\**\s+/).at(-1).replace(/^[\s*>|-]+|[`*]/g, '').trim();
  return before.split(/\s+/).length <= 3 && /^\s*[-*]/.test(line) ? true : NEEDS.test(before) && !/^(from|with|since|to|if|in|when|on)\b/i.test(before);
}

const upTo = (word) => /older|earlier|before|below|prior/i.test(word ?? '');

// A paragraph written over several lines becomes one line, so its sentences can be read whole. Only one that names a version.
function unwrap(text) {
  const words = (line) => /\S/.test(line) && !/^\s*(?:[-*+] |\d+[.)] |[|#<>=]|---|!\[|\{%|\[\^|:::)/.test(line) && !/^ {4,}/.test(line);
  return text.split(/(\n[ \t]*\n)/).map((block) => {
    if (!/\d+\.\d+\.\d+/.test(block)) return block;
    const lines = [];
    for (const line of block.split('\n')) {
      const last = lines.at(-1);
      if (last !== undefined && words(line) && /\S/.test(last) && !/^\s*(?:[|#<>=]|---|!\[|\{%)|(?: {2}|\\)$/.test(last)) lines[lines.length - 1] = `${last} ${line.trim()}`;
      else lines.push(line);
    }
    return lines.join('\n');
  }).join('');
}

// Wraps every "operator 3.170.0 or later" in a badge that links to that release, and lists what it found.
// forget: after how many months a note loses its mark. remove: a function that counts, when old notes are deleted from the text instead.
// strange: a function that is told about numbers of a product that were never released.
export function versionMarker({ products, releases, address, forget = 6, remove, strange = () => {} }) {
  const today = Object.values(releases).map((list) => list[0].date).sort().at(-1);
  const label = (id) => products.find((product) => product.id === id).label;
  // What a tag in a sentence says before the number. Empty for the product most notes are about.
  const short = (id) => products.find((product) => product.id === id).tag ?? label(id);
  const oldest = new Date(Date.parse(today) - forget * 2.63e9).toISOString().slice(0, 10);
  const names = products.flatMap((product) => product.names.map((name) => ({ name, id: product.id })));
  names.sort((a, b) => b.name.length - a.name.length);
  const sayNext = nextWords(products);
  const idOf = new Map(names.map(({ name, id }) => [name.toLowerCase(), id]));
  const alternatives = names.map(({ name }) => name.replace(/[.*+?^${}()|[\]\\]/g, '\\$&').replace(/ /g, '\\s+')).join('|');
  const named = new RegExp(
    `(?:\\b${BEFORE}\\s+(?:an?\\s+|the\\s+)?)?(?<![\\w/-])(${alternatives})s?\\b((?:\\s+image)?,?(?:\\s+is)?(?:\\s+(?:of\\s+)?(?:versions?|releases?))?)\\s+(?:${BEFORE}\\s+)?${OPEN}${NUMBER}${CLOSE}${AFTER}`,
    'gi',
  );
  const bare = new RegExp(`(?<=^|[\\s(|])(?:${BEFORE}\\s+)?${OPEN}${NUMBER}${CLOSE}${AFTER}(?=$|[\\s,.;:)|])`, 'gi');
  const known = Object.fromEntries(Object.entries(releases).map(([id, list]) => [id, new Map(list.map((release) => [release.version, release]))]));

  const drawn = new Map();

  function badge(found, text, product, version, older) {
    // A link that cuts through code marks would swallow the rest of the paragraph.
    if ((text.match(/`/g) ?? []).length % 2) return text;
    const release = known[product].get(version);
    if (!release) return waiting(found, text, product, version, older);
    const attributes = `class="mb-ver${release.date < oldest ? ' mb-ver-old' : ''}" data-product="${product}" data-version="${version}"${older ? ' data-older' : ''}`;
    return put(found, { product, version, older, text, chart: /chart/i.test(text), href: `${address(product)}#${release.anchor}`, date: release.date, latest: releases[product][0].version === version }, text, `<a ${attributes} data-date="${release.date}" href="${address(product)}#${release.anchor}">${text}</a>`);
  }

  // The note waits as a token until the whole line is known, so quietLine can move it.
  function put(found, note, text, html) {
    found.push(note);
    drawn.set(note, remove ? text : html);
    return `\u0003${found.length - 1}\u0004`;
  }

  // A version that is not out: no link, and a tag that says so. It becomes a normal badge once the changelog has the release.
  function waiting(found, text, product, version, older) {
    const words = version === NEXT ? sayNext(text) : text;
    return put(found, { product, version, older, waiting: true }, text, `<span class="mb-ver mb-ver-next" data-product="${product}" data-version="${version}"${older ? ' data-older' : ''}>${words}<span class="mb-next-tag">Not released yet</span></span>`);
  }
  // Released, or one of the next few. Any other number was never released or belongs to something else, and stays plain text.
  const isKnown = (product, version) => {
    if (!known[product]) return false;
    if (known[product].has(version) || version === NEXT) return true;
    const latest = releases[product][0].version;
    const [major, minor] = version.split('.').map(Number);
    const [latestMajor, latestMinor] = latest.split('.').map(Number);
    return major === latestMajor && minor <= latestMinor + SOON && compare(version, latest) > 0;
  };

  function markLine(line, found, carried, column, section) {
    let last = carried;
    const kept = [];
    const keep = (text) => `\u0001${kept.push(text) - 1}\u0002`;
    const marks = [];
    // Bold around a version would be cut in half when the version moves.
    const thin = remove ? line : line.replace(/\b(requires|needs) \*\*([^*]{0,30}\d+\.\d+\.\d+`?(?: or (?:later|newer))?)\*\*/g, '$1 $2').replace(/\*\*(`?\d+\.\d+\.\d+`?(?: or (?:later|newer))?)\*\*/g, '$1');
    let out = thin.replace(KEEP, keep).replace(named, (text, before, name, _, between, version, after) => {
      const product = idOf.get(name.toLowerCase().replace(/\s+/g, ' '));
      if (!isKnown(product, version)) {
        if (known[product] && version.split('.')[0] === releases[product][0].version.split('.')[0]) strange(product, version);
        return text;
      }
      marks.push({ product });
      return badge(found, text, product, version, upTo(before) || upTo(between) || upTo(after));
    });
    if (marks.length) last = marks.at(-1).product;
    // A bare number belongs to the product named before it, or to its table column.
    if (last || column) {
      out = out.replace(bare, (text, before, version, after, offset) => {
        const cell = column?.(out.slice(0, offset).split('|').length - 1);
        const earlier = [...out.slice(0, offset).matchAll(/\u0003(\d+)\u0004/g)].map((m) => found[m[1]].product).at(-1);
        const product = cell ?? earlier ?? carried;
        if (!product || !isKnown(product, version)) return text;
        return badge(found, text, product, version, upTo(before) || upTo(after));
      });
    }
    const draw = remove ? deleteDraw({ notes: found, forget, today, count: remove }) : quietDraw({ notes: found, forget, today, label, short });
    out = quietLine(out, { notes: found, section, draw }).replace(/\u0003(\d+)\u0004/g, (_, index) => drawn.get(found[index]));
    while (/\u0001\d+\u0002/.test(out)) out = out.replace(/\u0001(\d+)\u0002/g, (_, index) => kept[index]);
    // "Needs the operator {version: ...}" already has its "the".
    return { out: out.replace(/\b(?:the|an?) (<span class="mb-ver mb-ver-next"[^>]*>the next )/gi, '$1'), last };
  }

  // found gets { product, version, older, date, heading } for each badge on the page.
  return function mark(text, found, headingState) {
    let carried;
    let column;
    let row = 0;
    return (remove ? text : unwrap(text))
      .split('\n')
      .map((line) => {
        const heading = /^ {0,3}#{1,6} .*\{#([^}\s]+)\}\s*$/.exec(line);
        if (heading) {
          headingState.id = heading[1];
          headingState.text = line.replace(/^ {0,3}#+ /, '').replace(/ *\{#.*$/, '').replace(/[`*]/g, '');
          carried = undefined;
          return line;
        }
        if (!line.trim()) carried = undefined;
        if (/^\s*\|/.test(line)) {
          if (row++ === 0) {
            const cells = line.split('|').map((cell) => names.find(({ name }) => cell.toLowerCase().includes(name.toLowerCase()))?.id);
            column = (index) => cells[index];
          }
        } else {
          row = 0;
          column = undefined;
        }
        if (/^\s*<|^\s*!\[/.test(line) || row === 1) return line;
        const mine = [];
        const { out, last } = markLine(line, mine, column ? undefined : carried, column, headingState.text);
        carried = last;
        for (const item of mine) found.push({ ...item, heading: headingState.id, section: headingState.text, needs: asks(line, item.version) });
        return out;
      })
      .join('\n');
  };
}
