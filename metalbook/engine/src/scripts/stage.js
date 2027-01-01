import { placeMessages } from '../../lib/moves.mjs';

// Plays a stage: one named step at a time, or the whole picture with numbers.
// Messages keep their place between steps, so a queue fills up and empties the way the real one does.
const SPEED = 0.15; // how far a message travels in one ms, in the units of the drawing
const SHORTEST = 320; // no trip along an arrow is quicker than this, in ms
const LEAVE = 260; // a message pops out of the shape it sits in
const ENTER = 340; // and pops in at the start of the arrow
const HOLD = 170; // it waits a moment at both ends of the arrow
const LAND = 420; // it pops in where it stays
const FADE = 600; // the colored trail and the ring go away
const FOLLOW = 850; // the next message on the same arrow starts this much later
const START = 700; // time to read the title before anything moves
const REST = 2600; // time to look at the result
const WORD = 330; // reading time per word
const RATES = [1, 0.5, 2];
const still = matchMedia('(prefers-reduced-motion: reduce)');
const ease = (t) => (t < 0.5 ? 4 * t * t * t : 1 - (-2 * t + 2) ** 3 / 2);
// Grows a little past its full size and settles, or shrinks away.
const popIn = (t) => 1 + 2.7 * (t - 1) ** 3 + 1.7 * (t - 1) ** 2;
const popOut = (t) => 1 - t * t;
const make = (tag, className, props = {}) => Object.assign(document.createElement(tag), { className }, props);

class Stage {
  constructor(root) {
    this.root = root;
    this.plan = JSON.parse(root.querySelector('script').textContent);
    this.art = root.querySelector('.mb-stage-art');
    this.items = [...root.querySelectorAll('.mb-stage-steps li')];
    this.svg = root.querySelector('.mb-stage-live').content.firstElementChild.cloneNode(true);
    this.live = this.svg.querySelector('.live');
    this.trails = this.svg.querySelector('.trails');
    this.numbers = [...this.svg.querySelectorAll('.number')].map((element) => {
      const { x, y, width, height } = element.querySelector('rect');
      return { element, x: x.baseVal.value + width.baseVal.value / 2, y: y.baseVal.value + height.baseVal.value / 2 };
    });
    this.arrows = new Map([...this.svg.querySelectorAll('.arrow')].map((arrow) => [arrow.dataset.arrow, arrow]));
    this.chips = new Map([...this.svg.querySelectorAll('.chips .chip')].map((chip) => [chip.dataset.message, chip]));
    this.full = this.svg.getAttribute('viewBox').split(' ').map(Number);
    this.art.replaceChildren(this.svg);
    this.steps = this.timeline();
    this.rate = 1;
    this.index = 0;
    this.time = 0;
    this.playing = !still.matches;
    this.controls();
    this.view(this.plan.view);
    new IntersectionObserver(([entry]) => {
      this.seen = entry.isIntersecting;
      if (this.seen) this.run();
    }, { threshold: 0.4 }).observe(this.art);
    new ResizeObserver(() => this.aim(true)).observe(this.art);
    root.classList.add('is-live');
  }

  // The time and the way of every move. A message only ever travels along its arrow, never across a shape.
  timeline() {
    return placeMessages(this.plan.steps, this.plan.start).map(({ before, moves }, index) => {
      let clock = START;
      let end = START;
      const last = new Map();
      const timed = moves.map((move) => {
        if (move.after) clock = end + 250;
        const way = this.way(move);
        const start = Math.max(clock, last.has(move.arrow) && !move.after ? last.get(move.arrow) : clock);
        // On a short arrow the next message waits until this one is gone.
        last.set(move.arrow, start + (way.length < way.size + 14 ? ENTER + HOLD * 2 + way.time + LEAVE : FOLLOW));
        const leave = move.copy || (move.fresh && move.after) ? 0 : LEAVE;
        const travel = start + leave + ENTER + HOLD;
        const drop = travel + way.time + HOLD;
        const one = { ...move, ...way, start, enter: start + leave, travel, drop, land: drop + LEAVE, from: move.from, end: drop + LEAVE + LAND };
        end = Math.max(end, one.end);
        return one;
      });
      const words = this.items[index].textContent.trim().split(/\s+/).length;
      return { before, moves: timed, moved: end, length: Math.max(end + REST, words * WORD + 2200) };
    });
  }

  // The part of the arrow where the whole message is clear of both shapes.
  way({ arrow, message }) {
    const line = this.arrows.get(arrow).querySelector('.flow');
    const total = line.getTotalLength();
    const { width, height } = this.chips.get(message).querySelector('rect');
    const [w, h] = [width.baseVal.value, height.baseVal.value];
    const room = (near, far) => {
      const [a, b] = [line.getPointAtLength(near), line.getPointAtLength(far)];
      return (Math.abs(b.x - a.x) > Math.abs(b.y - a.y) ? w : h) / 2 + 5;
    };
    const first = Math.min(room(0, 4), total / 2);
    const final = Math.max(total - room(total - 4, total), total / 2);
    return { line, first, length: final - first, size: Math.max(w, h), time: Math.max(SHORTEST, (final - first) / SPEED) };
  }

  spot(at, slot) {
    return this.plan.places[at][Math.min(3, slot)];
  }

  controls() {
    const button = (className, text, act, label) => {
      const one = make('button', className, { type: 'button', textContent: text, onclick: act });
      if (label) one.setAttribute('aria-label', label);
      return one;
    };
    const bar = make('div', 'mb-stage-bar');
    const views = make('div', 'mb-stage-views');
    this.views = Object.entries({ steps: 'Step by step', full: 'Whole picture' }).map(([name, text]) => {
      const one = button('', text, () => this.view(name));
      one.dataset.view = name;
      views.append(one);
      return one;
    });
    bar.append(this.root.querySelector('figcaption'), views);
    this.tabs = make('div', 'mb-stage-tabs');
    this.tabs.append(
      ...this.items.map((item, index) => {
        const tab = button('', '', () => this.choose(index));
        tab.append(make('b', '', { textContent: index + 1 }), make('span', '', { textContent: item.querySelector('strong').textContent.replace(/\.$/, '') }), make('i', ''));
        return tab;
      }),
    );
    this.say = make('p', 'mb-stage-say');
    this.say.setAttribute('aria-live', 'polite');
    this.play = button('mb-stage-play', '', () => this.toggle());
    this.speed = button('mb-stage-speed', '1x', () => {
      this.rate = RATES[(RATES.indexOf(this.rate) + 1) % RATES.length];
      this.speed.textContent = `${this.rate}x`;
    }, 'Speed');
    const buttons = make('div', 'mb-stage-buttons');
    buttons.append(button('', 'Back', () => this.choose(Math.max(0, this.index - 1))), this.play, button('', 'Next', () => this.choose(Math.min(this.steps.length - 1, this.index + 1))), this.speed);
    const foot = make('div', 'mb-stage-foot');
    foot.append(this.root.querySelector('.mb-stage-legend'), buttons);
    this.root.prepend(bar, this.tabs, this.say);
    this.art.after(foot);
    for (const [index, item] of this.items.entries()) item.addEventListener('click', () => this.choose(index));
  }

  view(name) {
    this.mode = name;
    this.root.dataset.view = name;
    for (const one of this.views) one.setAttribute('aria-pressed', String(one.dataset.view === name));
    this.go(this.index);
  }

  // Picking a step plays that step and stays on it.
  choose(index) {
    this.playing = false;
    this.once = !still.matches;
    this.go(index);
  }

  toggle() {
    const ended = this.index === this.steps.length - 1 && this.time >= this.steps[this.index].length;
    this.playing = ended || !(this.playing || this.once);
    this.once = false;
    if (ended) this.go(0);
    else this.run();
    this.buttons();
  }

  buttons() {
    const ended = this.index === this.steps.length - 1 && this.time >= this.steps[this.index].length;
    this.play.textContent = ended ? 'Play again' : this.playing || this.once ? 'Pause' : 'Play';
  }

  go(index) {
    this.index = index;
    this.time = this.playing || this.once ? 0 : this.steps[index].length;
    this.live.replaceChildren();
    this.trails.replaceChildren();
    const step = this.steps[index];
    const active = new Set(step.moves.map((move) => move.arrow));
    const parts = this.mode === 'steps';
    for (const [name, arrow] of this.arrows) arrow.classList.toggle('is-on', active.has(name));
    for (const part of this.svg.querySelectorAll('[data-from], [data-until]')) {
      const gone = parts && (Number(part.dataset.from ?? 0) > index + 1 || Number(part.dataset.until ?? 99) < index + 1);
      part.classList.toggle('is-gone', gone);
    }
    this.svg.classList.toggle('is-steps', parts);
    this.near = new Set([...step.moves.flatMap((move) => [move.from, move.to]), ...[...this.svg.querySelectorAll(`.pointer[data-step="${index}"]`)].map((one) => one.dataset.at)]);
    for (const [at, tab] of [...this.tabs.children].entries()) {
      tab.setAttribute('aria-current', String(at === index));
      tab.classList.toggle('is-done', at < index);
      tab.style.setProperty('--p', 0);
    }
    for (const [at, item] of this.items.entries()) item.classList.toggle('is-on', at === index);
    this.say.textContent = this.items[index].querySelector('span').textContent;
    this.aim();
    this.draw();
    this.buttons();
    this.run();
  }

  // A ring that opens where a message lands, and the colored line it leaves on the arrow.
  effect(parent, tag, key, attributes) {
    let one = parent.querySelector(`[data-key="${CSS.escape(key)}"]`);
    if (!one) {
      one = document.createElementNS('http://www.w3.org/2000/svg', tag);
      one.dataset.key = key;
      one.setAttribute('fill', 'none');
      parent.prepend(one);
    }
    for (const [name, value] of Object.entries(attributes)) one.setAttribute(name, value);
    return one;
  }

  chip(key, message) {
    let chip = this.live.querySelector(`[data-key="${CSS.escape(key)}"]`);
    if (!chip) {
      chip = this.chips.get(message).cloneNode(true);
      chip.dataset.key = key;
      this.live.append(chip);
    }
    return chip;
  }

  draw() {
    const step = this.steps[this.index];
    const { time } = this;
    const shown = new Set();
    const put = (key, message, x, y, opacity = 1, size = 1) => {
      const chip = this.chip(key, message);
      chip.setAttribute('transform', `translate(${x.toFixed(1)} ${y.toFixed(1)}) scale(${Math.max(0.001, size).toFixed(3)})`);
      chip.setAttribute('opacity', opacity.toFixed(2));
      shown.add(chip);
    };
    const busy = new Set();
    const traveling = [];
    for (const one of step.before) {
      const key = `${one.message}@${one.at}#${one.slot}`;
      const move = step.moves.find((candidate) => candidate.key === key && !candidate.copy);
      if (!move || time < move.start) put(key, one.message, ...this.spot(one.at, one.slot));
    }
    for (const [at, move] of step.moves.entries()) {
      const key = `new${at}`;
      const color = this.plan.colors[move.message];
      const origin = this.spot(move.from, move.fromSlot);
      if (time < move.start) {
        if (move.fresh && !move.after) put(key, move.message, ...origin, 1, popIn(Math.min(1, time / ENTER)));
        continue;
      }
      if (time < move.end + FADE && time >= move.enter) {
        const done = ease(Math.min(1, Math.max(0, (time - move.travel) / move.time)));
        const fade = Math.min(1, Math.max(0, 1 - (time - move.drop) / FADE));
        if (fade) shown.add(this.effect(this.trails, 'path', key, { d: move.line.getAttribute('d'), stroke: color, 'stroke-width': 9, 'stroke-linecap': 'round', 'stroke-linejoin': 'round', 'stroke-dasharray': `${(move.first + move.length * done).toFixed(1)} 9999`, opacity: (0.5 * fade).toFixed(2) }));
      }
      // A later move in this step may already have taken it further.
      const further = step.moves.slice(at + 1).find((next) => next.message === move.message && next.from === move.to && !next.copy);
      if (further && time >= further.start) continue;
      if (time < move.enter) {
        put(key, move.message, ...origin, 1, popOut((time - move.start) / LEAVE));
        busy.add(move.from);
      } else if (time < move.land) {
        const { x, y } = move.line.getPointAtLength(move.first + move.length * ease(Math.min(1, Math.max(0, (time - move.travel) / move.time))));
        const size = time < move.enter + ENTER ? popIn((time - move.enter) / ENTER) : time < move.drop ? 1 : popOut((time - move.drop) / LEAVE);
        put(key, move.message, x, y, 1, size);
        traveling.push({ x, y, size: move.size });
        busy.add(time < move.travel + move.time / 2 ? move.from : move.to);
      } else {
        const target = this.spot(move.to, move.toSlot);
        put(key, move.message, ...target, 1, popIn(Math.min(1, (time - move.land) / LAND)));
        const share = (time - move.land) / FADE;
        if (share < 1) {
          busy.add(move.to);
          shown.add(this.effect(this.live, 'circle', `ring${at}`, { cx: target[0], cy: target[1], r: (16 + 30 * ease(share)).toFixed(1), stroke: color, 'stroke-width': (6 * (1 - share)).toFixed(1), opacity: (1 - share).toFixed(2) }));
        }
      }
    }
    for (const one of [...this.live.children, ...this.trails.children]) if (!shown.has(one)) one.remove();
    // A step number steps aside while a message goes through it.
    for (const { element, x, y } of this.numbers) element.classList.toggle('is-under', traveling.some((one) => Math.hypot(one.x - x, one.y - y) < one.size / 2 + 20));
    const parts = this.mode === 'steps';
    const settled = time >= step.moved;
    for (const actor of this.svg.querySelectorAll('.actor')) {
      const on = busy.has(actor.dataset.id) || (settled && step.moves.at(-1)?.to === actor.dataset.id) || (!step.moves.length && this.near.has(actor.dataset.id));
      actor.classList.toggle('is-busy', on);
    }
    for (const rule of this.svg.querySelectorAll('.rule')) rule.classList.toggle('is-on', step.moves.some((move) => rule.dataset.rule.split(' ').includes(move.message) && rule.closest('.actor').dataset.id === move.from) && time > START / 2);
    for (const one of this.svg.querySelectorAll('.pointer, .marks')) {
      const late = one.classList.contains('marks') || 'late' in one.dataset;
      one.classList.toggle('is-shown', parts && Number(one.dataset.step) === this.index && time >= (late ? step.moved - LAND / 2 : 250));
    }
    this.tabs.children[this.index].style.setProperty('--p', Math.min(1, time / step.length));
  }

  // On a small screen the picture zooms in on the part the step is about.
  aim(now) {
    const small = this.art.clientWidth < 560 && this.mode === 'steps';
    this.art.classList.toggle('is-small', small);
    let box = this.full;
    if (small && this.near.size) {
      const wanted = [...this.near].map((id) => this.svg.querySelector(`.actor[data-id="${id}"] .body`));
      wanted.push(...this.svg.querySelectorAll(`.pointer[data-step="${this.index}"], .marks[data-step="${this.index}"]`));
      const boxes = wanted.filter(Boolean).map((one) => one.getBBox());
      const x = Math.min(...boxes.map((one) => one.x)) - 26;
      const y = Math.min(...boxes.map((one) => one.y)) - 22;
      let w = Math.max(...boxes.map((one) => one.x + one.width)) + 26 - x;
      let h = Math.max(...boxes.map((one) => one.y + one.height)) + 22 - y;
      const shape = this.art.clientWidth / this.art.clientHeight || 1;
      const grow = Math.max(w, h * shape, 380);
      box = [x + w / 2 - grow / 2, y + h / 2 - grow / shape / 2, grow, grow / shape];
    }
    const from = this.camera ?? box;
    const begin = performance.now();
    cancelAnimationFrame(this.pan);
    const move = (time) => {
      const share = now || still.matches ? 1 : Math.min(1, (time - begin) / 700);
      this.camera = from.map((value, index) => value + (box[index] - value) * ease(share));
      this.svg.setAttribute('viewBox', this.camera.map((value) => value.toFixed(1)).join(' '));
      if (share < 1) this.pan = requestAnimationFrame(move);
    };
    move(begin);
  }

  run() {
    if (this.running || !this.seen || !(this.playing || this.once)) return;
    this.running = true;
    let last = performance.now();
    const frame = (now) => {
      if (!this.seen || !(this.playing || this.once)) return void (this.running = false);
      this.time += Math.min(60, now - last) * this.rate;
      last = now;
      const { length } = this.steps[this.index];
      if (this.time >= length) {
        this.time = length;
        this.draw();
        if (this.playing && this.index < this.steps.length - 1) this.go(this.index + 1);
        else {
          this.playing = false;
          this.once = false;
          this.running = false;
          this.buttons();
          return;
        }
      } else this.draw();
      requestAnimationFrame(frame);
    };
    requestAnimationFrame(frame);
  }
}

for (const root of document.querySelectorAll('.mb-stage')) root.stage = new Stage(root);
