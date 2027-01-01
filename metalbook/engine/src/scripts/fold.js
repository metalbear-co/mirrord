// Shows a page as one set of versions sees it. What needs a newer version folds into a short line that opens on a click.
// Works on whole sections, on sentences, and on table rows. Nothing is removed, and "unfold" puts the page back.
const number = (version) => version.split('.').reduce((sum, part) => sum * 1000 + Number(part), 0);
const NEEDS = /\b(requires?|needs?|added in|minimum|at least|available|introduced)\b/i;
const BASICS = /prerequisite|requirement|before you/i;
const OLDER = /\b(earlier|older|before that|previous)\b/i;
const HEADING = '.sl-heading-wrapper';
const level = (wrapper) => Number(/level-h(\d)/.exec(wrapper.className)?.[1] ?? 7);

// Splits a block into one span per sentence, so a sentence can fold without its neighbours.
export function sentences(block) {
  if (block.querySelector(':scope > .mb-sentence')) return [...block.querySelectorAll(':scope > .mb-sentence')];
  const groups = [[]];
  for (const node of [...block.childNodes]) {
    if (node.nodeType === 1 && /^(UL|OL|P|DIV|TABLE|PRE|FIGURE|IMG|DETAILS)$/.test(node.tagName)) {
      groups.push(node, []);
      continue;
    }
    if (node.nodeType !== 3) {
      groups.at(-1).push(node);
      // Words that the build hid as a whole are a sentence of their own, with the mark behind them.
      if (node.matches?.('.mb-said-whole:not(:has(+ .mb-since)), .mb-said-whole + .mb-since')) groups.push([]);
      // "**Buffer size.** The operator ..." is a title and then a sentence.
      if (/^(STRONG|B)$/.test(node.tagName) && /[.:]$/.test(node.textContent.trim())) groups.push([]);
      continue;
    }
    // A sentence ends at ". " before a capital, a backtick word or the end of the text.
    for (const [index, piece] of node.data.split(/(?<=[.!?:]["')]?)\s+(?=[A-Z"(]|$)/).entries()) {
      if (index) groups.push([]);
      // The space at the end of the text goes to the next sentence, as in "others: `abs`".
      if (piece || index) groups.at(-1).push(document.createTextNode(index ? ` ${piece}` : piece));
    }
  }
  const spans = [];
  const parts = groups.flatMap((group) => {
    if (!Array.isArray(group)) return [group];
    if (!group.length || !group.some((node) => node.textContent.trim())) return [];
    const span = document.createElement('span');
    span.className = 'mb-sentence';
    span.append(...group);
    spans.push(span);
    return [span];
  });
  block.replaceChildren(...parts);
  return spans;
}

export function folder(root, label) {
  let undo = [];
  let openers = [];
  const change = (apply, revert) => {
    apply();
    undo.push(revert);
  };
  const hide = (element) => change(() => element.classList.add('mb-folded'), () => element.classList.remove('mb-folded'));
  const mark = (element, name) => change(() => element.classList.add(name), () => element.classList.remove(name));
  const insert = (place, element) => change(() => place(element), () => element.remove());

  // True for "This feature requires X" and "X or later", but not for "From X, the user needs a role".
  function asks(sentence, badge) {
    const range = document.createRange();
    range.setStart(sentence, 0);
    range.setEndBefore(badge);
    const before = range.toString().trim();
    return /^(the|an?)?$/i.test(before) || (NEEDS.test(before) && !/^(from|with|since|to|if|in|when|on)\b/i.test(before));
  }

  const isNext = (badge) => badge.dataset.version === '99999.0.0';
  const wants = (badge) => (isNext(badge) ? `the next ${label(badge.dataset.product)} release` : `${label(badge.dataset.product)} ${badge.dataset.version}`);

  function opener(kind, text, targets) {
    const button = document.createElement('button');
    button.type = 'button';
    button.className = `mb-fold mb-fold-${kind}`;
    button.textContent = text;
    button.setAttribute('aria-expanded', 'false');
    button.addEventListener('click', () => {
      const open = button.getAttribute('aria-expanded') !== 'true';
      button.setAttribute('aria-expanded', String(open));
      for (const target of targets) target.classList.toggle('mb-folded', !open);
    });
    openers.push({ button, targets });
    return button;
  }

  // The elements that belong to a heading: everything up to the next heading of the same or a higher level.
  function sectionOf(wrapper) {
    const rest = [];
    for (let next = wrapper.nextElementSibling; next && !(next.matches(HEADING) && level(next) <= level(wrapper)); next = next.nextElementSibling) rest.push(next);
    return rest;
  }

  function place(badge) {
    let top = badge;
    while (top.parentElement !== root && !top.parentElement.matches('.mb-step, .mb-panel, details, .tabpanel, [role=tabpanel]')) top = top.parentElement;
    let wrapper = top.previousElementSibling;
    const first = Boolean(wrapper?.matches(HEADING));
    while (wrapper && !wrapper.matches(HEADING)) wrapper = wrapper.previousElementSibling;
    return { top, wrapper, first };
  }

  function lacks(block, mine, done) {
    for (const one of block.querySelectorAll('.mb-asks a:not(.is-missing)')) {
      const yours = mine[one.dataset.product];
      if (!yours || number(one.querySelector('strong').textContent) <= number(yours)) continue;
      mark(one, 'is-missing');
      one.dataset.yours = `you run ${yours}`;
      done.missing++;
    }
  }

  function fold(mine) {
    const done = { sections: 0, notes: 0, yours: 0, page: [], places: new Set(), missing: 0 };
    const newer = (badge) => mine[badge.dataset.product] && number(badge.dataset.version) > number(mine[badge.dataset.product]);
    for (const badge of root.querySelectorAll('.mb-ver')) {
      if (!mine[badge.dataset.product] || badge.closest('.mb-folded')) continue;
      const old = 'older' in badge.dataset;
      const cell = badge.closest('td');
      const block = badge.closest('p, li, td, h2, h3, h4, h5, dd');
      if (!block) continue;

      // A cell that holds only a version speaks about its whole row.
      if (cell && !old && newer(badge) && cell.textContent.replace(badge.textContent, '').replace(/[()]|helm chart|[\d.]/gi, '').trim() === '') {
        mark(cell.parentElement, 'mb-row-newer');
        done.notes++;
        continue;
      }
      const spans = sentences(block);
      const sentence = spans.find((span) => span.contains(badge));
      if (!sentence) continue;
      const { top, wrapper, first } = place(badge);

      if (old) {
        if (newer(badge)) {
          mark(sentence, 'mb-yours');
          done.yours++;
        } else if (!sentence.querySelector('.mb-ver:not([data-older]), .mb-said-whole')) {
          insert((element) => sentence.before(element), opener('note', `only before ${wants(badge)}`, [sentence]));
          hide(sentence);
          done.notes++;
        }
        continue;
      }
      if (!newer(badge)) continue;

      const opening = spans[0] === sentence && !cell && asks(sentence, badge);
      // Said before the first heading, or under "Prerequisites": it is about the whole page.
      if (opening && (!wrapper || BASICS.test(wrapper.textContent))) {
        lacks(block, mine, done);
        done.page.push({ needs: wants(badge), product: badge.dataset.product, version: badge.dataset.version, href: badge.href });
        mark(sentence, 'mb-blocks');
        continue;
      }
      if (opening && first && !block.closest('li') && NEEDS.test(sentence.textContent)) {
        const rest = sectionOf(wrapper);
        const card = document.createElement('p');
        card.className = 'mb-fold-card';
        const what = document.createElement('span');
        what.textContent = `This section needs ${wants(badge)}. You run ${mine[badge.dataset.product]}.`;
        const link = Object.assign(document.createElement('a'), { href: badge.href, textContent: 'What that release added' });
        card.append(what, opener('section', 'Show it anyway', rest), ...(badge.href ? [link] : []));
        insert((element) => wrapper.after(element), card);
        for (const element of rest) if (element !== card) hide(element);
        mark(wrapper, 'mb-section-newer');
        for (const one of [wrapper, ...rest]) for (const heading of [one, ...one.querySelectorAll?.('*') ?? []]) if (/^H[2-6]$/.test(heading.tagName) && heading.id) done.places.add(heading.id);
        done.sections++;
        continue;
      }
      // A "Needs" line stays, and says itself what is missing.
      if (sentence.querySelector('.mb-said-whole') && block.querySelector('.mb-asks')) {
        lacks(block, mine, done);
        continue;
      }
      // One sentence. A sentence that ends in ":" takes the example or list after it along.
      const targets = [sentence];
      const last = spans.at(-1) === sentence;
      const next = (block === top || block.parentElement === top) && last ? top.nextElementSibling : null;
      if (next && /:\s*$/.test(sentence.textContent) && !next.matches(`p, ${HEADING}`)) targets.push(next);
      insert((element) => sentence.before(element), opener('note', `needs ${wants(badge)}`, targets));
      for (const target of targets) hide(target);
      const after = spans[spans.indexOf(sentence) + 1];
      if (after && OLDER.test(after.textContent) && !after.querySelector('.mb-ver')) {
        mark(after, 'mb-yours');
        done.yours++;
      }
      done.notes++;
    }
    return done;
  }

  function unfold() {
    for (const revert of undo.reverse()) revert();
    undo = [];
    openers = [];
  }

  // A link to a folded place opens it.
  function reveal(target) {
    const holder = target?.closest('.mb-folded');
    const opener = holder && openers.find((one) => one.targets.includes(holder) && one.button.getAttribute('aria-expanded') === 'false');
    opener?.button.click();
    return Boolean(opener);
  }
  return { fold, unfold, reveal };
}
