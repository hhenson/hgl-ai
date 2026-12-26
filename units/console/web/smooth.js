// How a change reaches the page without a jump (hgl-ai#4072): what is the same keeps its
// element, what moved glides, and what the reader is at stays where it is.

/** Changes that come close together are one: the first at once, the next `wait()` ms after it. */
export function pace(act, wait, clock = () => performance.now()) {
  let [last, timer] = [-Infinity, null];
  const run = () => {
    clearTimeout(timer);
    [last, timer] = [clock(), null];
    act();
  };
  return {
    now: run,
    waits: () => timer !== null,
    soon() {
      if (timer !== null) return;
      const left = last + wait() - clock();
      if (left <= 0) run();
      else timer = setTimeout(run, left);
    },
  };
}

// ---- What the reader is at ------------------------------------------------------------

const ROW = "[data-row]";
const listOf = (at) => (at.matches(ROW) ? at.parentElement : at);

/**
 * The rows and lists that must not move now: under `pointer`, where he writes, and what he has
 * selected. `null`: none. What is on its way (`data-busy`), or was just taken (`data-free`), holds
 * nothing, or its card would stay.
 */
export function holding(main, pointer) {
  const under = pointer && document.elementFromPoint(pointer.x, pointer.y);
  const writes = document.activeElement?.matches("textarea") ? document.activeElement : null;
  const at = [under?.closest(ROW) ?? under?.closest(`:has(> ${ROW})`), writes?.closest(ROW)]
    .filter((e) => e && main.contains(e) && !e.querySelector(":is([data-send], [data-tap]):disabled, [data-busy], [data-free]"));
  const said = getSelection();
  const range = said.rangeCount && !said.isCollapsed ? said.getRangeAt(0) : null;
  const selects = range?.intersectsNode(main) ? range : null;
  return at.length || selects ? { at, range: selects } : null;
}

/** Whether what `held` had to wait for is over, as the reader is `now` elsewhere. */
export function released(held, now) {
  if (!now || (held.range && !now.range)) return true;
  const lists = now.at.map(listOf);
  return held.at.some((at) => !lists.includes(listOf(at)));
}

/** Whether the children of `parent` keep their places. In `data-still` all that is in it does. */
function still(parent, children, hold) {
  if (!hold) return false;
  const scope = parent.closest?.("[data-still]");
  if (hold.range && (hold.range.intersectsNode(parent) || (scope && hold.range.intersectsNode(scope)))) return true;
  return hold.at.some((at) => listOf(at) === parent || at.closest("[data-still]")?.contains(parent)
    || children.some((c) => c.dataset?.row !== undefined && c.contains(at)));
}

// ---- The same elements ----------------------------------------------------------------

/** The children by name: a row by its `data-row`, anything else by its kind and number. */
function named(parent) {
  const seen = new Map();
  return new Map([...parent.childNodes].map((node) => {
    const name = `${node.nodeName} ${node.dataset?.row ?? node.dataset?.part ?? ""}`;
    seen.set(name, (seen.get(name) ?? 0) + 1);
    return [`${name} ${seen.get(name)}`, node];
  }));
}

/** Of `places`, the indexes of the longest run that is in order already. -1 is a new one. */
function inOrder(places) {
  const runs = [];
  let best = -1;
  for (const [i, place] of places.entries()) {
    runs.push({ long: 0, before: -1 });
    if (place < 0) continue;
    for (let j = 0; j < i; j += 1) {
      if (places[j] >= 0 && places[j] < place && runs[j].long > runs[i].long) runs[i] = { long: runs[j].long, before: j };
    }
    runs[i].long += 1;
    if (best < 0 || runs[i].long > runs[best].long) best = i;
  }
  const out = new Set();
  for (let i = best; i >= 0; i = runs[i].before) out.add(i);
  return out;
}

function attributes(old, next) {
  for (const { name } of [...old.attributes]) if (!next.hasAttribute(name)) old.removeAttribute(name);
  for (const { name, value } of next.attributes) if (old.getAttribute(name) !== value) old.setAttribute(name, value);
  // What the reader has set is a property, which the attribute no longer changes.
  if (old.matches("input[type=radio], input[type=checkbox]")) old.checked = next.checked;
  else if (old.matches("input, textarea") && old.value !== next.value) old.value = next.value;
}

function same(old, next, hold, did) {
  if (old.isEqualNode(next)) return;
  // Its buttons say what its text said, so with a part of it held none of it changes.
  if (old.nodeType === Node.ELEMENT_NODE && old.matches("[data-whole]") && hold?.range?.intersectsNode(old)) {
    did.owed = true;
    return;
  }
  if (old.nodeType === Node.ELEMENT_NODE) {
    attributes(old, next);
    children(old, next, hold, did);
  } else if (hold?.range?.intersectsNode(old)) did.owed = true;
  else {
    old.data = next.data;
    did.said.push(old.parentElement);
  }
}

/**
 * Give `old` the children of `next`, and replace nothing that is in both. `did` is told what
 * is gone, whose text is new, and whether something is owed, since `hold` keeps it.
 */
export function children(old, next, hold, did) {
  const [has, wants] = [named(old), named(next)];
  const lost = [...has].filter(([name]) => !wants.has(name)).map(([, node]) => node);
  for (const [name, node] of wants) if (has.has(name)) same(has.get(name), node, hold, did);
  const places = [...has.keys()];
  const order = [...wants.keys()].map((name) => places.indexOf(name));
  const moved = lost.length > 0 || order.some((place, i) => place !== i);
  if (!moved) return;
  if (still(old, [...has.values()], hold) || lost.some((node) => hold?.at.some((at) => node.contains(at)))) {
    did.owed = true;
    return;
  }
  for (const node of lost) {
    node.remove();
    if (node.dataset?.row !== undefined) did.gone.push([node, old]);
  }
  const stay = inOrder(order);
  let after = null;
  for (const [i, [name, node]] of [...[...wants].entries()].reverse()) {
    const put = has.get(name) ?? node;
    if (!stay.has(i)) old.insertBefore(put, after);
    after = put;
  }
}

// ---- Movement -------------------------------------------------------------------------

const BLOCKS = "section, article, div, h2, h3, p, ul, ol, li, dl, dt, dd, details, table, tr";
const NEAR = 0.5;

const seen = ({ top, bottom }) => bottom > 0 && top < innerHeight;

/** Where each block is, but for those that are not drawn. */
function places(main) {
  const out = new Map();
  for (const e of [main, ...main.querySelectorAll(BLOCKS)]) {
    const box = e.getBoundingClientRect();
    if (box.width || box.height) out.set(e, box);
  }
  return out;
}

/** By how much most of what the reader sees has moved down: he reads on where he was. */
function push(before, after) {
  const by = new Map();
  for (const [e, box] of before) {
    if (!seen(box) || !after.has(e) || !e.matches(BLOCKS)) continue;
    const d = Math.round(after.get(e).top - box.top);
    by.set(d, (by.get(d) ?? 0) + 1);
  }
  return [...by].reduce((most, x) => (x[1] > most[1] ? x : most), [0, 0])[0];
}

const motions = new Set();
const ghosts = new Set();
/** The end of every movement, before the next change. */
function settle(main) {
  for (const m of motions) m.cancel();
  for (const g of ghosts) g.remove();
  motions.clear();
  ghosts.clear();
  main.classList.remove("moves");
  [main.style.paddingTop, main.style.paddingBottom] = ["", ""];
}

/** Scroll so that `at` is where it was, or without one what most of the page is. A page that
 *  cannot scroll so far is given the room, until nothing is held. */
function keep(main, before, at) {
  if (!at && scrollY <= 0) return;
  const off = () => (at ? at.getBoundingClientRect().top - before.get(at).top : push(before, places(main)));
  const by = off();
  if (Math.abs(by) < NEAR) return;
  const from = scrollY;
  scrollBy({ top: by, behavior: "instant" });
  const rest = by - (scrollY - from);
  if (!at || Math.abs(rest) < NEAR) return;
  if (rest < 0) main.style.paddingTop = `${-rest}px`;
  else {
    main.style.paddingBottom = `${rest}px`;
    scrollBy({ top: rest, behavior: "instant" });
  }
}

/**
 * Change `main` to `next`. `hold` is what `holding` gave, and `ms` how long a movement takes, 0
 * for none. `beside` changes what is above `main`. Returns whether something waits until the
 * reader has left what he is at.
 */
export function change(main, next, hold, ms, beside) {
  const before = places(main);
  settle(main);
  beside();
  const did = { gone: [], said: [], owed: false };
  children(main, next, hold, did);
  const from = hold?.range?.startContainer;
  const at = [...(hold?.at ?? []), (from?.closest ? from : from?.parentElement)?.closest(BLOCKS)]
    .find((e) => e?.isConnected && before.has(e));
  keep(main, before, at);
  if (!ms) return did.owed;

  const move = (e, frames) => {
    const m = e.animate(frames, { duration: ms, easing: "ease-in-out" });
    motions.add(m);
    return m;
  };
  const after = places(main);
  // How far each is drawn from its new place at the start, with what it is in.
  const drawn = new Map();
  const above = (e) => {
    for (let p = e.parentElement; p; p = p.parentElement) if (drawn.has(p)) return drawn.get(p);
    return [0, 0];
  };
  for (const [e, box] of after) {
    const [x, y] = above(e);
    const was = before.get(e);
    drawn.set(e, [x, y]);
    if (!was) {
      if (e.dataset.row !== undefined && before.has(e.parentElement) && seen(box)) {
        move(e, [{ opacity: 0, transform: "translateY(-.5rem)" }, { opacity: 1, transform: "none" }]);
      }
      continue;
    }
    if (!seen(was) && !seen(box)) continue;
    const [dx, dy] = [was.left - box.left - x, was.top - box.top - y];
    if (Math.abs(dx) < NEAR && Math.abs(dy) < NEAR) continue;
    drawn.set(e, [x + dx, y + dy]);
    move(e, [{ transform: `translate(${dx}px, ${dy}px)` }, { transform: "none" }]);
  }
  for (const [e, list] of did.gone) {
    const [was, box] = [before.get(e), after.get(list)];
    // A row of a table has its widths from the table.
    if (!was || !box || !seen(was) || e.localName === "tr") continue;
    const [x, y] = drawn.get(list);
    e.classList.add("goes");
    e.inert = true;
    // A ghost is only for the eye while it fades, so its ids must not shadow a moved row.
    e.removeAttribute("id");
    for (const n of e.querySelectorAll("[id]")) n.removeAttribute("id");
    Object.assign(e.style, {
      left: `${was.left - box.left - x}px`, top: `${was.top - box.top - y}px`,
      width: `${was.width}px`, height: `${was.height}px`,
    });
    list.append(e);
    ghosts.add(e);
    move(e, [{ opacity: 1, transform: "none" }, { opacity: 0, transform: "translateY(-.5rem)" }]).onfinish = () => {
      e.remove();
      ghosts.delete(e);
    };
  }
  for (const e of did.said) if (e?.matches(".figure")) move(e, [{ opacity: 0.35 }, { opacity: 1 }]);
  if (motions.size) {
    main.classList.add("moves");
    const these = [...motions];
    Promise.all(these.map((m) => m.finished)).then(() => {
      for (const m of these) motions.delete(m);
      main.classList.remove("moves");
    }, () => {}); // The next change ended them.
  }
  return did.owed;
}
