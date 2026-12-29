// The version tags in the text. Pointing at one, or a tap, opens a card: which version, when it came out, and what changed.
// The sentence it is about lights up meanwhile.
import { sentences } from './fold.js';

const make = (tag, props = {}, ...children) => {
  const element = Object.assign(document.createElement(tag), props);
  element.append(...children);
  return element;
};
const day = (date) => new Date(`${date}T00:00:00Z`).toLocaleDateString('en-US', { day: 'numeric', month: 'short', year: 'numeric', timeZone: 'UTC' });
const marks = [...document.querySelectorAll('.mb-since')];
const about = new Map();

// The sentence of a tag. A note that was a sentence of its own is about the one before it.
for (const mark of marks) {
  const block = mark.closest('p, li, td, dd, h2, h3, h4, h5');
  if (!block) continue;
  const spans = sentences(block);
  const at = spans.findIndex((span) => span.contains(mark));
  if (at < 0) continue;
  const copy = spans[at].cloneNode(true);
  for (const part of copy.querySelectorAll('.mb-said, .mb-since')) part.remove();
  about.set(mark, copy.textContent.trim().length > 1 ? spans[at] : (spans[at - 1] ?? spans[at + 1]));
}

const card = make('div', { className: 'mb-note', id: 'mb-note', hidden: true });
document.body.append(card);
let holder;
let wait;

function close() {
  clearTimeout(wait);
  card.hidden = true;
  holder?.setAttribute('aria-expanded', 'false');
  about.get(holder)?.classList.remove('is-about');
  holder = null;
}

function open(mark) {
  clearTimeout(wait);
  if (holder === mark) return;
  close();
  holder = mark;
  mark.setAttribute('aria-expanded', 'true');
  const sentence = about.get(mark);
  if (sentence) {
    sentence.classList.add('is-about');
    sentence.dataset.product = mark.firstElementChild.dataset.product;
  }
  const say = mark.dataset.say;
  // "Needs Operator 3.245.0 or later" is what the rows below say. Anything more, such as "on the Primary", stays.
  const plain = /^(?:Needs|Since) [^,]*?\d(?: and [^,]*?\d)?(?: or later)?$/.test(say);
  card.replaceChildren(
    ...(plain ? [] : [make('p', { textContent: say })]),
    ...[...mark.children].map(({ dataset }) => {
      const row = make('div', {}, make('strong', { textContent: `${dataset.name} ${dataset.version}` }), ' or later', make('small', { textContent: `Released ${day(dataset.date)}` }), make('a', { href: dataset.href, textContent: 'What changed' }));
      row.dataset.product = dataset.product;
      return row;
    }),
  );
  card.hidden = false;
  const at = mark.getBoundingClientRect();
  const { width, height } = card.getBoundingClientRect();
  const top = (document.querySelector('header.header')?.getBoundingClientRect().bottom ?? 0) + 8;
  card.style.left = `${Math.min(Math.max(12, at.left - 12), document.documentElement.clientWidth - width - 12) + scrollX}px`;
  card.style.top = `${(at.top - height - 8 > top ? at.top - height - 8 : at.bottom + 8) + scrollY}px`;
}

const later = (run, time) => {
  clearTimeout(wait);
  wait = setTimeout(run, time);
};
for (const mark of marks) {
  mark.setAttribute('aria-expanded', 'false');
  mark.setAttribute('aria-controls', 'mb-note');
  mark.addEventListener('pointerenter', (event) => event.pointerType !== 'touch' && later(() => open(mark), 120));
  mark.addEventListener('pointerleave', (event) => event.pointerType !== 'touch' && later(close, 220));
  // From the keyboard the first link gets the focus, and Escape goes back to the tag.
  mark.addEventListener('click', (event) => {
    open(mark);
    if (event.detail === 0) card.querySelector('a')?.focus({ preventScroll: true });
  });
}
card.addEventListener('pointerenter', () => clearTimeout(wait));
card.addEventListener('pointerleave', (event) => event.pointerType !== 'touch' && later(close, 220));
card.addEventListener('focusout', (event) => event.relatedTarget && !card.contains(event.relatedTarget) && close());
document.addEventListener('click', (event) => holder && !card.contains(event.target) && !holder.contains(event.target) && close());
document.addEventListener('change', close);
document.addEventListener('keydown', (event) => {
  if (event.key !== 'Escape' || !holder) return;
  const back = card.contains(document.activeElement) ? holder : null;
  close();
  back?.focus({ preventScroll: true });
});
