// Takes version numbers out of the sentences, so a page reads as if everything in it is simply there.
//
//   From operator 3.248.0, a copy is faster.            [3.248+] A copy is faster.
//   You can set a limit (operator 3.241.0 or later).    You can set a limit [3.241+].
//   The mode exists. It needs CLI 3.258.0 or later.     The mode exists. [CLI 3.258+]
//   Operators before 3.241.0 have no limit.             not shown
//
// The words stay in the page, hidden, so the version picker can work with them. The small tag has the number, and a card says the rest when a reader points at it.
// A sentence that says more than this keeps its number, because taking it out could change what it means.
//
// It works on one line of Markdown in which markVersions has put \u0003n\u0004 in the place of each version note.
import { quietRest } from './quiet-rest.mjs';
import { compare } from './versions.mjs';

const NOTE = '\\u0003\\d+\\u0004';
const JOIN = '(?:,? (?:and|or|with|and with|plus) (?:the |an? )?(?:mirrord )?(?:operator |operator and )?|, (?:operator )?)';
const LIST = `(?:(?:the )?(?:mirrord )?operator (?:and (?:the )?(?:share-ingress )?)?)?${NOTE}(?:${JOIN}${NOTE})*(?: or (?:later|newer|above))?`;
// Letters of one sentence. A dot inside a name such as operator.hostNetwork, or at the end of one such as `mirrord.`, does not end it.
const WORDS = '(?:[^.!?|\\u0003\\u0005]|\\.(?=[\\w`]))';
const SUBJECT = 140; // letters before "needs". A longer sentence says more than what it needs.
const END = '(?:[.!?]["\')*]*|\\u0005)'; // the end of the sentence before
const START = `(^[ \\t]*(?:(?:[-*+]|\\d+\\.)[ \\t]+|>[ \\t]*)?|\\| *|(?:${END}|:\\*{0,2})[ ]+)`;
const BRACKETS = new RegExp(` ?\\((?:from |since |in |with |on |requires? |needs? |added in )?(${LIST})(?: on)?(?:; (?:an? )?(?:earlier|older|before)[^()]*)?\\)`, 'gi');
const OPENING = new RegExp(`${START}((?:from|since|with|starting (?:from|with)|as of|in|on) (${LIST})(?:, | (?=(?:an?|the|it|they|you|this|these|each|every|all) )))(\\S+)`, 'gim');
// "...; earlier operators reject it." The words stay in the page, so a search for the error an older version prints still finds it.
const REMARK = `(?:(?: -|[;,:]) (?:with |on )?(?:an? |the )?(?:earlier|older) ${WORDS}{0,240})?`;
const VERB = '\\b(?:requires?|needs?|holds? from|(?:is |are )?(?:available|supported) (?:from|in|since)|added in|minimum versions? required (?:is|are))(?: at least)?';
const REQUIREMENT = new RegExp(`(^[ \\t]*[*_]?|${END} )(${WORDS}{0,${SUBJECT}}?${VERB} (?:the |an )?(${LIST})(?: to take effect)?${REMARK}\\.?)(?= [A-Z\`\\u0001\\u0006<]|$)`, 'gi');
// A paragraph that says what several things need: "`one` requires operator 3.195.0, and `two` requires operator 3.204.0."
const SEVERAL = new RegExp(`^${WORDS}{1,${SUBJECT}}?${VERB} (?:the |an )?${LIST}(?:(?:, and|;) ${WORDS}{1,${SUBJECT}}?${VERB} (?:the |an )?${LIST})+${REMARK}\\.$`, 'i');
const EACH = new RegExp(`(?:^|(?:, and|;) )(${WORDS}{1,${SUBJECT}}?) (${VERB}) (?:the |an )?(${LIST})`, 'gi');
// "It requires operator 3.179.0, and operator Helm chart 3.179.0 with the `name` value set to `true`." The value is something to do, so it stays in sight.
const WITH_VALUE = new RegExp(`^(${WORDS}{0,${SUBJECT}}?${VERB} (?:the |an )?(${LIST})((?:,? and operator Helm chart [^ ]+)?) (with the [^ ]+ value set to [^ ]+?)\\.)(?= |$)`, 'i');
// A line of its own such as "_Added in operator 3.103.0_".
const ADDED = new RegExp(`^([ \\t]*)([*_])((?:added|supported|available) (?:in|from|since) (${LIST}))\\2[ \\t]*$`, 'gi');
const PAST = new RegExp(`(${END} )([^.!?|\\u0003]{0,40}(${NOTE})[^.!?|\\u0003]*\\.)(?= (?!(?:It|They|There|This|That|Those|These|So|In that|Then|Otherwise|Instead)\\b)|$)`, 'g');
// "Operators 3.241.0 to 3.247.0 stop instead." is over once a newer one is out.
const RANGE = new RegExp(`(${END} )((?:On |An )?${NOTE} (?:to|through) (${NOTE})[^.!?|\\u0003]{0,240}\\.)(?= |$)`, 'g');
// "Older operators ignore it." has no number, and says nothing to somebody who is up to date.
const OLDER = /(^ *|[.!?]["')*]* |\u0005 )((?:On |Against |With |In )?(?:an? |the )?(?:earlier|older) (?:mirrord )?(?:operators?|versions?|CLIs?|mirrord|charts?)\b(?! of )[^.!?|\u0003]{0,200}\.)(?= |$)/gi;
const LEANS = /^\s*(?:(?:It|They|This(?! tutorial)|That|These|Those|Both|Otherwise|The same)\b|[^.!?]*\bit (?:requires|needs)\b)/;
const BASICS = /prerequisite|requirement|before you/i;
const BASICS_ITEM = /^\s*[-*+] \*\*Version requirements/i;

const numbers = (text) => [...text.matchAll(/\u0003(\d+)\u0004/g)].map(([, index]) => Number(index));

// notes:  what markVersions found, by number: { product, version, older, waiting, date }
// draw:   says what to put in the place of the words: draw.lead, draw.inside, draw.whole and draw.past
export function quietLine(line, { notes, section, draw }) {
  // A list of what you need is the one place where a reader looks for numbers. A table says them in a column.
  if (BASICS.test(section ?? '') || BASICS_ITEM.test(line)) return draw.finish ? draw.finish(quietRest(line, { notes, draw, basics: true })) : line;
  // Words that hold half of a bold or code mark cannot be taken out.
  const whole = (words) => ['`', '**'].every((sign) => words.split(sign).length % 2) && words.split('(').length === words.split(')').length;
  const plain = (text) => numbers(text).every((index) => !notes[index].older && !notes[index].waiting);
  let out = line.replace(ADDED, (all, before, sign, words, list) => {
    if (!plain(list)) return all;
    const inside = `${sign}${words}${sign}`;
    return draw.alone && !draw.old(numbers(list)) ? before + draw.alone(inside, numbers(list)) : before + draw.whole(inside, numbers(list));
  });
  out = out.replace(RANGE, (all, before, words, last) => (whole(words) && !notes[numbers(last)[0]].latest ? before + draw.past(words) : all));
  out = out.replace(PAST, (all, before, words, note) => (whole(words) && words.length < 150 && numbers(note).every((index) => notes[index].older && !notes[index].waiting) ? before + draw.past(words) : all));
  out = out.replace(BRACKETS, (all, list) => (plain(list) ? draw.inside(all, numbers(list)) : all));
  out = out.replace(OPENING, (all, before, words, list, word) => (plain(list) ? before + draw.lead(words, numbers(list), word) : all));
  if (draw.each && SEVERAL.test(out) && whole(out) && plain(out)) {
    return draw.finish(draw.each(out, [...out.matchAll(EACH)].map(([, subject, verb, list]) => ({ start: `${starts(subject) ? subject[0].toUpperCase() + subject.slice(1) : subject} ${/^(?:require|need)\b/i.test(verb) ? 'need' : 'needs'}`, indexes: numbers(list) }))));
  }
  if (draw.alone) {
    out = out.replace(WITH_VALUE, (all, words, list, chart, value) => (plain(list) ? draw.alone(words, numbers(list), draw.old(numbers(list)) ? value : `${chart.replace(/^,? and/, 'with')}${chart && ' '}${value}`) : all));
  }
  const requirement = (all, before, words, list, offset) => {
    // A line can start in the middle of a sentence. A list item is a list of what you need.
    if (!plain(list) || !whole(words) || (!before.trim() && !/^[A-Z`*]/.test(words)) || /^(?:[-*+]|\d+\.) /.test(words)) return all;
    // "It needs X. With Java it needs Y." The next sentence leans on this one, so this one stays.
    if (LEANS.test(out.slice(offset + all.length))) return all;
    // On its own in a paragraph it is what the paragraph is for, so there it becomes a tag until it is old.
    const alone = !before.trim() && offset + all.length >= out.length;
    if (alone && !draw.old(numbers(list))) return draw.alone ? before + draw.alone(words, numbers(list)) : all;
    return (alone || /\.`*$/.test(words)) ? before + draw.whole(words, numbers(list)) : all;
  };
  // Twice, because the end of one sentence is also the start of the next one.
  for (let pass = 0; pass < 2; pass++) out = out.replace(REQUIREMENT, requirement);
  if (draw.finish) out = quietRest(out, { notes, draw });
  // What older versions do goes together with the number it belongs to, never alone.
  if (out !== line && !/\bthose (?:operators|versions|CLIs)\b/i.test(out)) out = out.replace(OLDER, (all, before, words) => (whole(words) ? before + draw.older(words) : all));
  return draw.finish ? draw.finish(out) : out;
}

// A name keeps its small letter at the start of a sentence.
const NAMES = /^(?:mirrord|jq|kubectl|turbopuffer|librdkafka)\b/;
const starts = (word) => /^[a-z]/.test(word) && !NAMES.test(word);

const months = (date, today) => (Date.parse(today) - Date.parse(date)) / 2.63e9;

const TWIN = /(<button class="mb-since"[^>]*>((?:<span [^>]*>[^<]*<\/span>)+)<\/button>[.,;:)]*\s*<span class="mb-said[^"]*">[^<]*<\/span>)(<button class="mb-since)("[^>]*>\2<\/button>)/g;

// For the page: the words stay, hidden, with a mark. After "forget" months the mark goes too.
export function quietDraw({ notes, forget, today, label, short = label }) {
  const old = (indexes) => indexes.every((index) => months(notes[index].date, today) >= forget);
  // What is drawn waits as one letter, so the rules after it do not read its text. \u0005 ends a sentence, \u0007 does not.
  const kept = [];
  const keep = (html, end = '\u0007') => `\u0006${kept.push(html) - 1}${end}`;
  const mark = (indexes, where = '', told, from) => {
    if (old(indexes)) return '';
    const names = asked(indexes).map((one) => `${one.name} ${one.version}`).join(' and ');
    const words = told ?? (from ? `Since ${names}${where}` : `Needs ${names} or later${where}`);
    // One tag per product, such as "3.245+" and "CLI 3.298+". What the card about it says is in the attributes.
    const tags = asked(indexes).map(({ product, version, date, href, name }) => `<span data-product="${product}" data-version="${version}" data-name="${name}" data-date="${date}" data-href="${href}">${[short(product), `${version.replace(/\.0$/, '')}+`].filter(Boolean).join(' ')}</span>`).join('');
    return `<button class="mb-since" type="button" aria-label="${words}" data-say="${words}" data-pagefind-ignore>${tags}</button>`;
  };
  // One entry per product. "Operator 3.222.0 or later, operator Helm chart 3.222.0" is one thing to install, not two.
  const asked = (indexes) => {
    const products = new Map();
    for (const { product, version, chart, href, date } of indexes.map((index) => notes[index])) {
      const one = products.get(product) ?? { product, version, href, date, chart: false, app: false };
      if (compare(version, one.version) > 0) Object.assign(one, { version, href, date });
      one.chart ||= chart;
      one.app ||= !chart;
      products.set(product, one);
    }
    return [...products.values()].map((one) => ({ ...one, name: one.chart ? `${label(one.product)}${one.app ? ' and' : ''} Helm chart` : label(one.product) }));
  };
  const line = (start, indexes, value = '') => {
    const parts = old(indexes) ? '' : asked(indexes).map((one) => `<a href="${one.href}" data-product="${one.product}">${one.name} <strong>${one.version}</strong></a>`).join('');
    return `<span class="mb-asks"><b>${start}</b>${parts}<i>${[parts && 'or later', value && (parts ? value : `the Helm chart ${value}`)].filter(Boolean).join(', ')}</i></span>`;
  };
  const said = (words, kind = '') => `<span class="mb-said${kind}">${words}</span>`;
  const inTheEnd = (html) => keep(html, '\u0005');
  const capital = (word) => (starts(word) ? `<span class="mb-first">${word[0]}</span>${word.slice(1)}` : word);
  const since = (words) => /^\W*(?:from|since)\b/i.test(words);
  // "`session_id` needs operator 3.241.0 or later": the mark names what it is about. "This needs ..." says no more than "Needs ...".
  const about = (words) => (/^\W*(?:it|this|that|these|requires?|needs?|added|available|supported)\b/i.test(words) || /[\u0001<]/.test(words) || words.length > 170 ? undefined : plainText(words));
  const plainText = (words) => words.replace(/^([^:;]*\u0003[^:;]*)[:;].*$/, '$1').replace(/\u0003(\d+)\u0004/g, (_, index) => notes[index].text).replace(/[`*]|\.$/g, '').replace(/&/g, '&amp;').replace(/"/g, '&quot;').replace(/</g, '&lt;').trim();
  return {
    old,
    finish(text) {
      let out = text;
      while (/\u0006\d+[\u0005\u0007]/.test(out)) out = out.replace(/\u0006(\d+)[\u0005\u0007]/g, (_, index) => kept[index]);
      // Two notes that meet, "as they were 3.245+. 3.245+ The rules", need one tag. The second stays for the version picker.
      return out.replace(TWIN, '$1$3 mb-twin$4');
    },
    older: (words) => inTheEnd(said(words, ' mb-said-whole')),
    alone: (words, indexes, value = '') => inTheEnd(said(words, ' mb-said-whole') + line('Needs', indexes, value)),
    each: (words, rows) => inTheEnd(said(words, ' mb-said-whole') + rows.map(({ start, indexes }) => (old(indexes) ? '' : line(start, indexes))).join('')),
    // The words after the versions stay in sight: "Needs X or later, on the Primary".
    tail(words, subject, verb, indexes, rest) {
      if (old(indexes)) return words;
      const start = /^(?:|it|this|that)$/i.test(subject) ? 'Needs' : `${starts(subject) ? subject[0].toUpperCase() + subject.slice(1) : subject} ${/^(?:require|need)$/.test(verb) ? 'need' : 'needs'}`;
      return inTheEnd(said(words, ' mb-said-whole') + line(start, indexes, rest.replace(/^,? /, '')));
    },
    inside: (words, indexes, where) => keep(said(words) + mark(indexes, where, undefined, since(words))),
    name: (words, indexes, name) => `${keep(said(words))}<span class="mb-name">${name}</span>${keep(mark(indexes))}`,
    gone: (words) => keep(said(words)),
    named: (words, indexes, name) => (old(indexes) ? words : inTheEnd(`${said(words, ' mb-said-whole')}<span class="mb-asks"><b>Needs</b><a href="${notes[indexes[0]].href}" data-product="${notes[indexes[0]].product}">${name} <strong>${notes[indexes[0]].version}</strong></a><i>or later</i></span>`)),
    told: (words, indexes) => inTheEnd(said(words, ' mb-said-whole') + mark(indexes, '', /\u0001/.test(words) ? undefined : plainText(words))),
    lead: (words, indexes, word, where) => `${inTheEnd(said(words) + mark(indexes, where, undefined, since(words)))}${old(indexes) ? '' : ' '}${capital(word)}`,
    whole: (words, indexes) => inTheEnd(said(words, ' mb-said-whole') + mark(indexes, '', about(words))),
    past: (words) => inTheEnd(said(words, ' mb-said-whole')),
  };
}

// For the files: the words go away for good. Used by "pnpm run versions".
export function deleteDraw({ notes, forget, today, count }) {
  const old = (indexes) => indexes.every((index) => months(notes[index].date, today) >= forget);
  const drop = (indexes, words, rest = '') => (old(indexes) ? (count(), rest) : words + rest);
  return {
    old,
    older: () => '',
    inside: (words, indexes) => drop(indexes, words),
    lead: (words, indexes, word) => (old(indexes) ? (count(), starts(word) ? word[0].toUpperCase() + word.slice(1) : word) : words + word),
    whole: (words, indexes) => drop(indexes, words),
    past: (words) => drop(numbers(words), words),
  };
}
