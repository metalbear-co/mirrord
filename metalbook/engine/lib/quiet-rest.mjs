// The second pass over a line, for the page only: version numbers that sit in the middle of what a sentence says.
//
//   The operator does this from operator 3.247.0 or later.      The operator does this (v).
//   mirrord 3.295.0 or newer prints the reason.                 mirrord prints the reason (v).
//   `Config` requires CLI 3.221.0 or later. It replaces that.   `Config` (v) replaces that.
//   It is checked with `each`, or on an operator before 3.245.0.   It is checked with `each`.
//
// A sentence about upgrading, and one with something to set, keeps its number.
const NOTE = '\\u0003\\d+\\u0004';
const LATER = '(?: (?:or|and) (?:later|newer|above))?';
const LIST = `(?:mirrord )?(?:(?:mirrord )?[Oo]perator (?:and (?:the )?(?:share-ingress )?)?)?${NOTE}${LATER}(?:(?:,? and |,? with |, )(?:an? |the )?(?:mirrord )?(?:operator )?${NOTE}${LATER})*`;
const TILL = `${NOTE} (?:to|through) (?:${NOTE}|\`?\\d+\\.\\d+\\.x\`?)`;
const PLACE = '(?: (?:on|in) (?:the|every|each|that|a) [^.,;:!?()|`\\u0001-\\u0007]{1,90})';
const VERB = '\\b(?:[Rr]equires?|[Nn]eeds?)(?: at least)?';
const TALK = /upgrad|downgrad|made by|(?:Enterprise|an?|installed with a) license|check with/i; // words of a sentence that is about versions, or about more than versions
const NOT_VERBS = /^(?:on|in|for|and|or|with|to|the|an?|under|is|are|of|at|from|via|installed)$/;
const DROP = /^(?:and|or|but|so|that)$/i;

const numbers = (text) => [...text.matchAll(/\u0003(\d+)\u0004/g)].map(([, index]) => Number(index));

export function quietRest(text, { notes, draw, basics }) {
  // "With an operator older than 3.248.0, it is not available. From those versions, it runs there."
  const line = basics ? text : text.replace(new RegExp(`(^|[.!?\\u0005] )(With an? ${NOTE}[^.!?|]{1,200}\\. From those versions, )(\\S+)`, 'g'), (all, before, words, word) => before + draw.lead(words, numbers(words), word));
  // "Those operators" points back at a number, so that number stays.
  if (/\bthose (?:operators|versions|CLIs)\b/i.test(line) || numbers(line).some((index) => notes[index].waiting)) return line;
  const table = /^\s*\|/.test(line);
  const older = (index) => notes[index].older;
  const open = (index) => /later|newer|above|\+/i.test(notes[index].text); // "or later"
  const gone = (text) => numbers(text.replace(new RegExp(TILL, 'g'), '')).every(older);
  const whole = (words) => ['`', '**'].every((sign) => words.split(sign).length % 2) && words.split('(').length === words.split(')').length;
  const cut = (text, pattern, make) => text.replace(new RegExp(pattern, 'g'), (all, ...rest) => (whole(all) ? (make(all, ...rest) ?? all) : all));
  const hide = (words) => draw.gone(words);

  function sentence(text, next, first) {
    if (!/\u0003/.test(text)) return text;
    const [, lead, body] = /^([ \t]*(?:(?:[-*+]|\d+\.)[ \t]+)?)([^]*)$/.exec(text);
    let out = body;
    if (TALK.test(out)) return text;

    out = cut(out, `,? and on ${TILL}(?=,)`, (all) => hide(all));
    // What only an older version does.
    const about = new RegExp(`^(?:Earlier operators: )?(?:(?:With|On|Under) (?:an? )?(?:Primary )?|An? |[^.!?|\\u0003]{0,40})?(?:${TILL}|${NOTE})`).exec(out);
    const past = about && (gone(out) || (/^(?:With|On|Under|Before)\b/.test(out) && older(numbers(about[0])[0])) || (older(numbers(out)[0]) && /, so an? [^\u0003]{1,30}\u0003/.test(out)));
    const aside = new RegExp(`, ${NOTE}, `).test(out) || new RegExp(` from ${TILL}\\.$`).test(out);
    const choice = new RegExp(`^(?:With|On) (?:an? )?${NOTE},? or (?:with|on) (?!an? ${NOTE})`).test(out);
    const mixed = new RegExp(`^An? ${NOTE} image under an older `).test(out);
    if (!basics && !table && !choice && (past || mixed || (aside && gone(out))) && out.length < 480 && /\.$/.test(out) && whole(out) && !/^ (?:It|They|This|That|Those|These|So)\b/.test(next)) return lead + draw.past(out);
    const exact = new RegExp(`^On (?:an? )?(${NOTE})(?! (?:or|and|on)\\b)[^,;]{1,120}\\.$`).exec(out);
    if (exact && numbers(out).length === 1 && !open(numbers(out)[0]) && !notes[numbers(out)[0]].latest) return lead + draw.past(out);

    // "On operators 3.241.0 to 3.247.0 it waits; on operator 3.248.0 or later it goes on."
    out = out.replace(new RegExp(`^(On ${TILL} [^;.]{1,140}; on (${LIST}),? )(\\S+)`), (all, words, list, word) => draw.lead(words, numbers(list), word));
    // The part of a sentence that is about older versions.
    const old = `(?:an? )?(?:${TILL}|${NOTE})`;
    out = cut(out, `^((?:With|On) (?:an? )?${NOTE},? or )(with|on)`, (all, words, word) => (gone(words) ? hide(words) + word[0].toUpperCase() + word.slice(1) : null));
    out = cut(out, `(?:a workload cluster that|when it) runs ${old}(?:, or ${old} under an older chart)?,? and `, (all) => (older(numbers(all)[0]) || new RegExp(TILL).test(all) ? ` ${hide(all)}` : null));
    out = cut(out, `, (?:for example|as for) [^,;.\\u0003]{1,80} ${old}(?=\\.)`, (all) => (gone(all) ? hide(all) : null));
    out = cut(out, ` and \\S+ on ${TILL}(?=[.,;)])`, (all) => hide(all));
    out = cut(out, `,? or (?:(?:when it )?runs |running |with |on )?${old}`, (all) => (gone(all) ? hide(all) : null));
    out = cut(out, ` or [^.,;()\\u0003]{1,80} \\(${TILL}\\)`, (all) => hide(all));
    out = cut(out, `; (?:on |with |under )?${old},? [^.;]{1,160}(?=[.;)]|$)`, (all) => (gone(all) ? hide(all) : null));
    out = cut(out, `,? and with ${old} also [^.;,()]{1,120}?(?= \\(|[.;,])`, (all) => (gone(all) ? hide(all) : null));
    out = cut(out, ` \\([^()]{0,24}${old}[^()]{0,120}\\)`, (all) => (gone(all) ? hide(all) : null));
    out = cut(out, `(?:,? and|;)(?: with)? (?:an )?(?:older|earlier) (?:CLIs?|operators?|versions?|CLI|mirrord)\\b[^.;:\\u0003]{1,140}(?=\\.|;|$)`, (all) => hide(all));
    out = cut(out, `; [^.;\\u0003]{1,60} on older (?:CLIs|operators)(?=\\.|$)`, (all) => hide(all));
    // A title such as "**One replica per session before operator 3.244.0.**"
    out = out.replace(new RegExp(` ${NOTE}(?=\\.\\*\\*$)`), (all) => (gone(all) ? hide(all) : all));
    if (!/\u0003/.test(out)) return lead + out;
    if (numbers(out).some(older) || new RegExp(TILL).test(out)) return lead + out;

    // The number and nothing else.
    out = cut(out, ` \\((?:share-ingress )?(${LIST}), (see [^()]*)\\)`, (all, list, see) => `${draw.inside(all, numbers(list))} (${see})`);
    out = cut(out, ` \\(share-ingress (${LIST})\\)`, (all, list) => draw.inside(all, numbers(list)));
    out = cut(out, ` \\((default [^(),]*), (${LIST})\\)`, (all, value, list) => `${draw.inside(all, numbers(list))} (${value})`);
    out = cut(out, ` runs (${LIST}) and(?= is )`, (all, list) => draw.inside(all, numbers(list)));
    out = cut(out, `, which requires (?:the )?(${LIST})(?=[.:])`, (all, list) => draw.inside(all, numbers(list)));
    out = out.replace(new RegExp(`^(It requires (${LIST}); )(see)\\b`), (all, words, list, word) => draw.lead(words, numbers(list), word));
    out = out.replace(new RegExp(`^(Requires (${LIST}), and )(\\S+)`), (all, words, list, word) => draw.lead(words, numbers(list), word));

    // "mirrord 3.295.0 or newer prints", "Operator 3.205.0 and later accept"
    out = out.replace(new RegExp(`(^|, |; |: )(${NOTE}) ([a-z]+)\\b`, 'g'), (all, before, note, verb) => {
      const [index] = numbers(note);
      const name = { operator: 'operator', cli: 'mirrord' }[notes[index].product];
      if (!open(index) || !name || NOT_VERBS.test(verb) || notes[index].chart) return all;
      const says = name === 'mirrord' ? name : before ? 'the operator' : 'The operator';
      return `${before}${draw.name(note, [index], says)} ${/ and /.test(notes[index].text) && !verb.endsWith('s') ? `${verb}s` : verb}`;
    });

    // At the start.
    out = out.replace(new RegExp(`^((From|Since|With|On|So with) (${LIST})(?: on(?! (?:the|every|each|a)\\b))?(${PLACE}(?=,))?(?:, | ))(\\S+)`), (all, words, start, list, place, word) =>
      (!/^(?:to|through|or|and|under|with|via|on)$/.test(word) && (/^(?:From|Since)$/.test(start) || open(numbers(list).at(-1)) || / or /.test(list)) ? draw.lead(words, numbers(list), word, place) : all));

    // Anywhere else.
    out = cut(out, `(,?) (from|since|on|with|a setting of) (?:the |an? )?(${LIST})( on(?= |,)(?! (?:the|every|each)))?(${PLACE}(?=[,.]))?(,?)(?= |[.;:)\\u0006]|$)`, (all, comma, start, list, on, place, after, offset, full) => {
      const before = full.slice(0, offset);
      const rest = full.slice(offset + all.length);
      if (basics && !/^(?:from|since)$/.test(start)) return null;
      if (new RegExp(`${VERB}[^\\u0003:]{0,60}$`).test(before) || /works$/.test(before) || /^ (?:to|through|under) /.test(rest)) return null;
      if (!/^(?:from|since)$/.test(start) && !start.startsWith('a setting') && !open(numbers(list).at(-1)) && !/ or /.test(list)) return null;
      const word = /(\w+)$/.exec(before)?.[1] ?? '';
      const words = start.startsWith('a setting') ? all.slice(0, -after.length || undefined).replace(/^.*? a setting/, '') : all;
      if (start.startsWith('a setting')) return `${comma} a setting${draw.inside(words, numbers(list), place)}${after}`;
      return draw.inside(all.slice(0, all.length - after.length), numbers(list), place) + (DROP.test(word) ? '' : after);
    });
    out = cut(out, ` and (${LIST})(?=, your)`, (all, list) => (/mode$/.test(out.split(all)[0]) ? draw.inside(all, numbers(list)) : null));
    return lead + out;
  }

  let out = line;
  if (!basics) {
    // "`Config` requires X. It replaces that."
    out = out.replace(new RegExp(`(^(?:\\*\\*Note\\*\\*: )?|[.!?\\u0005] )((?!It|This|That|These|You)[^.!?|\\u0001-\\u0007 ][^.!?|\\u0003]{1,60}?)( ${VERB} (${LIST})\\. It)(?= (?!needs|requires|is\\b)[a-z]+s\\b)`, 'g'), (all, before, subject, words, list) =>
      (whole(subject) && !numbers(list).some(older) ? before + subject + draw.inside(words, numbers(list)) : all));
    // "Earlier operators don't apply it. From 3.201.0 on, they log a warning."
    out = out.replace(new RegExp(`(^ *|[.!?\\u0005] )((?:Earlier|Older) (?:operators|versions|CLIs) [^.!?|\\u0003]{1,200}\\. From ${NOTE} on, they (?:[^.!?|]|\\.(?=\\w))*\\.)(?= |$)`, 'g'), (all, before, words) => before + draw.past(words));
    // "It filters on a field. `config_patch` needs X:" The example that follows belongs to the sentence before.
    out = out.replace(new RegExp(`([a-z\`)])(\\. (?:It|\`[^\`]+\`) needs (${LIST})):$`), (all, before, words, list) => `${before}${draw.inside(words, numbers(list))}:`);
    const server = new RegExp(`^This feature requires (?:at least )?\\S+-license-server (${NOTE})\\.$`).exec(out);
    if (server) return draw.named(out, numbers(server[1]), 'License server Helm chart');
    // One sentence that is the whole paragraph, and says where or with what: one line, with those words behind it.
    const alone = new RegExp(`^([^.!?|\\u0003]{0,140}?) ?(${VERB}|Requires|Needs|requires?) (?:the |an )?(${LIST})((?:,? (?:on|in|plus|for|with)| -) (?:[^.!?|\\u0003]|\\.(?=[\\w\`]))+)\\.$`).exec(out);
    if (alone && whole(alone[1]) && !TALK.test(out) && !/^(?:[-*+]|\d+\.) /.test(out) && !numbers(out).some(older)) return draw.tail(out, alone[1], alone[2], numbers(alone[3]), alone[4]);
    // "It requires X, and is present only while something is held." What comes after the number stays.
    out = out.replace(new RegExp(`(^|[.!?\\u0005] )([^.!?|\\u0003\\u0005]{0,140}?${VERB} (?:the |an )?(${LIST})(${PLACE})?(?:; |, and ))((?!on |older|earlier|mirrord |operator |the operator )[^ \\u0003]+)(?=(?:[^.!?|\\u0003]|\\.(?=[\\w\`]))*\\.(?: |$))`, 'g'), (all, before, words, list, place, word) => {
      if (!whole(words) || numbers(list).some(older) || /^(?:[-*+]|\d+\.) /.test(words) || (!before && !/^[A-Z\`*]/.test(words)) || (word === 'with' && /^[^.]* with an? (?:older|earlier)/.test(all.slice(before.length + words.length - 1)))) return all;
      return before + draw.lead(words, numbers(list), word, place);
    });
    // "This needs X on the Primary." The mark says all of it.
    const place = new RegExp(`(^|[.!?\\u0005] )([^.!?|\\u0003\\u0005]{0,140}?${VERB} (?:the |an )?${LIST}(?:[^.!?|\\u0001\\u0005\\u0006]|\\.(?=[\\w\`])){1,240}\\.|[^.!?|\\u0003\\u0005]{0,140}?${VERB} (?:${LIST}), because [^.!?|\\u0003]{1,120}\\.)(?= |$)`, 'g');
    out = out.replace(place, (all, before, words, offset) => {
      const rest = out.slice(offset + all.length);
      const leans = /^ (?:It|They|This|That|These|Those|Both|Otherwise|The same|With an older)\b/.test(rest);
      if (leans || !whole(words) || TALK.test(words) || numbers(words).some(older) || /^(?:[-*+]|\d+\.) /.test(words) || (!before && !/^[A-Z`*]/.test(words)) || /^[^\u0003]*\u0003.*(?:, and (?!on |mirrord |operator |\u0003)|; (?!with an older|older|earlier))/.test(words.split(':')[0]) || /turned on|value|\bflag\b|`operator\.[a-z]/.test(words)) return all;
      return before + draw.told(words, numbers(words));
    });
  }
  if (/\u0003/.test(text)) out = out.replace(/(^|[.!?*\u0005] )((?:With|On) an older (?:operator|CLI|version|mirrord),? or )(with|on)\b/gi, (all, before, words, word) => before + draw.gone(words) + word[0].toUpperCase() + word.slice(1));
  const parts = out.split(table ? /(?<=[.!?]["')*]*|\u0005)(?= )|(?=\|)|(?<=\|)/ : /(?<=[.!?]["')*]*|\u0005)(?= )/);
  return parts.map((part, index) => {
    const space = /^ */.exec(part)[0];
    return space + sentence(part.slice(space.length), parts[index + 1] ?? '', index === 0);
  }).join('');
}
