// How the page changes, in a real browser. Run by tests/integration.rs with node, and by hand:
// `node --test tests/smooth.test.mjs`. HGL_AI_TEST_BROWSER names another browser than the first
// Chrome on PATH.
import assert from "node:assert/strict";
import { existsSync } from "node:fs";
import { join } from "node:path";
import { pathToFileURL } from "node:url";
import { after, mock, test } from "node:test";
import { browser, open, start } from "./browser.mjs";
import { burst, proposal, question, update, whole } from "./burst.mjs";

/** The most layout shift, as the browser counts it, over a burst. It counts none for an element
 *  that was made again, so the test holds the elements too. */
const MOST_SHIFT = 0.01;

const here = import.meta.dirname;
const web = existsSync(join(here, "web")) ? join(here, "web") : join(here, "../web");
const { children, pace } = await import(pathToFileURL(join(web, "smooth.js")));
const program = browser();
const options = { skip: program ? false : "there is no browser that this run may start" };
const chrome = program && start(program);
after(() => chrome?.close());

/** Helpers in the page. Each waits for the page's own `drawn`, or for the end of a movement. */
function helpers() {
  window.until = (holds) => new Promise((done) => {
    const look = () => {
      if (!holds()) return;
      document.removeEventListener("drawn", look);
      done();
    };
    document.addEventListener("drawn", look);
    look();
  });
  window.frame = () => new Promise((done) => { requestAnimationFrame(() => requestAnimationFrame(done)); });
  window.rest = async () => {
    await Promise.allSettled(document.getAnimations().map((a) => a.finished));
    await frame();
  };
  window.rowsOf = (list) => [...document.querySelectorAll(`${list} > [data-row]:not(.goes)`)].map((e) => e.dataset.row);
  window.rowAt = (list, row) => document.querySelector(`${list} > [data-row="${row}"]:not(.goes)`);
  window.topOf = (list, row) => rowAt(list, row).getBoundingClientRect().top;
  window.shifts = [];
  window.watch = new PerformanceObserver((l) => shifts.push(...l.getEntries()));
  watch.observe({ type: "layout-shift" });
}

const TASKS = ".tasks";
/** At the same place: a page scrolls by whole pixels. */
const near = (now, then) => assert.ok(Math.abs(now - then) <= 1, `from ${then} to ${now}`);
const middle = (page, list, row) => page.run((l, r) => {
  const { left, top, width, height } = rowAt(l, r).getBoundingClientRect();
  return [left + width / 2, top + height / 2];
}, list, row);

/** The page with the whole fleet on it. */
async function shown(t, tuning, settings) {
  const page = await open(chrome, web, settings);
  t.after(page.close);
  page.say(whole(tuning));
  await page.run(helpers);
  await page.run(() => until(() => rowsOf(".tasks").length === 8));
  await page.run(() => rest());
  t.after(() => assert.deepEqual(page.errors, []));
  return page;
}

test("the first change shows at once, and those soon after it as one", (t) => {
  t.after(() => mock.timers.reset());
  mock.timers.enable({ apis: ["setTimeout", "Date"] });
  let [drawn, wait] = [0, 1000];
  const drawing = pace(() => { drawn += 1; }, () => wait, () => Date.now());
  const soon = (n) => { for (let i = 0; i < n; i += 1) drawing.soon(); return drawn; };
  assert.equal(soon(1), 1);
  assert.equal(soon(20), 1);
  mock.timers.tick(999);
  assert.deepEqual([soon(1), drawing.waits()], [1, true]);
  mock.timers.tick(1);
  assert.deepEqual([drawn, drawing.waits()], [2, false]);
  // After a quiet time at once again, and with another setting after that one.
  mock.timers.tick(1000);
  assert.equal(soon(1), 3);
  wait = 50;
  soon(5);
  mock.timers.tick(50);
  assert.equal(drawn, 4);
});

test("a card with a part of it selected changes as a whole or not at all", (t) => {
  t.after(() => { delete globalThis.Node; });
  globalThis.Node = { ELEMENT_NODE: 1 };
  /** A card whose attributes and children are not to be looked at. */
  const card = () => ({
    nodeName: "ARTICLE", nodeType: 1, dataset: { row: "c-1/p1" }, isEqualNode: () => false, matches: (s) => s === "[data-whole]",
    get attributes() { throw new Error("its buttons change"); },
    get childNodes() { throw new Error("its text changes"); },
  });
  const [old, next] = [{ childNodes: [card()] }, { childNodes: [card()] }];
  const did = { gone: [], said: [], owed: false };
  children(old, next, { at: [], range: { intersectsNode: () => true } }, did);
  assert.equal(did.owed, true);
  assert.throws(() => children(old, next, { at: [], range: { intersectsNode: () => false } }, did), /its buttons change/);
});

test("a burst of messages is drawn as one, keeps each row's element and shifts nothing", options, async (t) => {
  const page = await shown(t);
  await page.run(() => {
    window.kept = [...document.querySelectorAll("[data-row]")].map((e) => [e, e.parentElement, e.dataset.row]);
    window.looks = [rowsOf(".tasks").join()];
    document.addEventListener("drawn", () => { if (rowsOf(".tasks").join() !== looks.at(-1)) looks.push(rowsOf(".tasks").join()); });
  });
  page.say(...burst());
  await page.run(() => until(() => rowAt(".tasks", "demo.60")));
  const moving = await page.run(() => document.getAnimations().length);
  assert.ok(moving > 0, "nothing glides");
  await page.run(() => rest());
  const { looks, same, gone, shift } = await page.run(() => {
    shifts.push(...watch.takeRecords());
    const now = (list, row) => [...list.children].find((e) => e.dataset.row === row);
    return {
      looks: looks.length,
      same: kept.filter(([e, list, row]) => now(list, row) === e).length,
      gone: kept.filter(([e, list, row]) => now(list, row) !== e).map(([e, list, row]) => [row, Boolean(now(list, row)), e.isConnected]),
      shift: shifts.reduce((sum, s) => sum + s.value, 0),
    };
  });
  t.diagnostic(`layout shift ${shift.toFixed(4)}, at most ${MOST_SHIFT}`);
  // Before it, after its first message where the page was quiet, and after all the others.
  assert.ok(looks === 2 || looks === 3, `${looks} looks`);
  // Only a row that left its list is gone, and none was made again. Task 21 was next in the
  // status too.
  assert.deepEqual(gone.filter(([, again, there]) => again || there), []);
  assert.equal(same, 22);
  assert.deepEqual(gone.map(([row]) => row).sort(), ["b2", "demo#45", "demo.21", "demo.21", "demo.24", "demo.8"]);
  assert.ok(shift < MOST_SHIFT, `the layout shifted by ${shift}`);
});

test("no row moves under the pointer, and it moves when the pointer has left", options, async (t) => {
  const page = await shown(t, { draw_ms: 0 });
  const before = await page.run(() => rowsOf(".tasks"));
  const row = before[3];
  await page.pointer(...await middle(page, TASKS, row));
  const top = await page.run((r) => topOf(".tasks", r), row);
  page.say(update({ [`doc.state.task.${before[0]}`]: null }), ...burst());
  // Another list does not wait.
  await page.run(() => until(() => rowsOf(".runs").includes("b4")));
  await page.run(() => rest());
  assert.deepEqual(await page.run(() => rowsOf(".tasks")), before);
  near(await page.run((r) => topOf(".tasks", r), row), top);
  assert.match(await page.run(() => document.getElementById("live").textContent), /waits/);
  await page.pointer(1, 1);
  await page.run(() => until(() => rowAt(".tasks", "demo.60")));
  assert.equal(await page.run(() => document.getElementById("live").textContent), "Live");
});

test("what is above the row under the pointer does not push it", options, async (t) => {
  const page = await shown(t, { draw_ms: 0 });
  await page.pointer(...await middle(page, TASKS, "demo.1"));
  const top = await page.run(() => topOf(".tasks", "demo.1"));
  // Warnings above the page, which come and go again.
  const lost = { ...whole({ draw_ms: 0, refused: ["doc.a", "doc.b"] }).status };
  for (const status of [lost, whole({ draw_ms: 0 }).status]) {
    page.say({ ...update(), status });
    await page.run((n) => until(() => document.querySelectorAll("#alerts p").length === n), status.refused.length ? 1 : 0);
    near(await page.run(() => topOf(".tasks", "demo.1")), top);
    await page.run(() => rest());
    near(await page.run(() => topOf(".tasks", "demo.1")), top);
  }
});

test("nothing changes in a selection until it is over", options, async (t) => {
  const page = await shown(t, { draw_ms: 0 });
  const text = await page.run(() => {
    getSelection().selectAllChildren(rowAt(".tasks", "demo.2"));
    window.top_ = topOf(".tasks", "demo.2");
    return getSelection().toString();
  });
  page.say(...burst());
  await page.run(() => until(() => /waits/.test(document.getElementById("live").textContent)));
  await page.run(() => rest());
  assert.equal(await page.run(() => getSelection().toString()), text);
  near(await page.run(() => topOf(".tasks", "demo.2") - top_), 0);
  await page.run(() => getSelection().removeAllRanges());
  await page.run(() => until(() => rowAt(".tasks", "demo.60")));
});

test("a reader further down reads on where they were", options, async (t) => {
  const page = await shown(t, { draw_ms: 0 }, { height: 500 });
  const top = await page.run(async () => {
    document.querySelector(".landed").scrollIntoView();
    await frame();
    return document.querySelector(".landed").getBoundingClientRect().top;
  });
  // Three more rows above.
  page.say(update(...[1, 2, 3].map((n) => ({ [`doc.state.task.demo.${52 + n}`]: { repo: "demo", issue: 52 + n, state: { name: "CODING", since: "20261223T110000Z" }, workers: [] } }))));
  await page.run(() => until(() => rowsOf(".tasks").length === 11));
  await page.run(() => rest());
  const now = await page.run(() => document.querySelector(".landed").getBoundingClientRect().top);
  near(now, top);
});

test("nothing moves for a reader who wants no movement, or by the setting", options, async (t) => {
  for (const [tuning, media] of [[{ draw_ms: 0 }, [{ name: "prefers-reduced-motion", value: "reduce" }]], [{ draw_ms: 0, glide_ms: 0 }, []]]) {
    const page = await shown(t, tuning, { media });
    await page.run(() => {
      window.most = 0;
      document.addEventListener("drawn", () => { most = Math.max(most, document.getAnimations().length); });
    });
    page.say(...burst());
    await page.run(() => until(() => rowAt(".tasks", "demo.60")));
    assert.equal(await page.run(() => most), 0);
  }
});

test("an answer that is being written keeps its card, its text and the focus", options, async (t) => {
  const page = await shown(t, { draw_ms: 0 }, { session: { sign_in: true, user: "Owner" } });
  page.say(update(question("q-1", 9)));
  await page.run(() => until(() => document.getElementById("option-a-q-1")));
  await page.run(() => document.getElementById("option-a-q-1").click());
  await page.run(() => { window.box = document.getElementById("note-q-1"); box.focus(); });
  await page.type("not before");
  // One that holds up a task comes before it.
  page.say(...burst(), update(question("q-2", 1, 5)));
  await page.run(() => until(() => rowAt(".tasks", "demo.60")));
  await page.type(" noon");
  assert.deepEqual(await page.run(() => [box.isConnected, box === document.activeElement, box.value]), [true, true, "not before noon"]);
  await page.run(() => box.blur());
  await page.run(() => until(() => document.getElementById("option-a-q-2")));
});

test("what was written stays while an answer is not recorded, and goes with a sign-out", options, async (t) => {
  const page = await shown(t, { draw_ms: 0 }, { session: { sign_in: true, user: "Owner" } });
  page.say(update(question("q-1", 9)));
  await page.run(() => until(() => document.getElementById("option-a-q-1")));
  await page.run(() => document.getElementById("option-a-q-1").click());
  await page.run(() => document.getElementById("note-q-1").focus());
  await page.type("not before noon");
  await page.run(() => document.getElementById("send-q-1").click());
  await page.run(() => until(() => document.querySelector(".failed")));
  const kept = await page.run(() => [document.querySelector(".failed").textContent, document.getElementById("note-q-1").value, document.getElementById("send-q-1").disabled]);
  assert.deepEqual(kept, ["▲ It is not recorded yet", "not before noon", false]);
  assert.match(await page.run(() => sessionStorage.getItem("drafts")), /not before noon/);

  await page.run(() => [...document.querySelectorAll("#who button")].find((b) => b.textContent === "Sign out").click());
  await page.run(() => until(() => !document.getElementById("send-q-1")));
  assert.deepEqual(await page.run(() => [sessionStorage.getItem("drafts"), document.querySelector(".failed")]), ["{}", null]);
});

test("a card is tapped once, and says on its own element what came of it", options, async (t) => {
  const page = await shown(t, { draw_ms: 0 }, { session: { sign_in: true, user: "Owner" } });
  page.say(update(question("q-1", 9), proposal("c-1", 5)));
  await page.run(() => until(() => document.querySelector('[data-tap="accept"]')));
  await page.run(() => {
    window.card = document.querySelector('[data-row="c-1/p1"]');
    const yes = card.querySelector('[data-tap="accept"]');
    yes.click();
    yes.click();
  });
  await page.run(() => until(() => card.textContent.includes("Your tap is recorded")));
  assert.deepEqual(page.taps, [{ path: "/api/threads/c-1/proposals/p1/accept", said: { seen: { sentence: "Work on eight tasks at once.", shows: { key: "tasks_in_hand", now: 6, then: 8 } } } }]);
  page.say(update(proposal("c-1", 5, { state: "done", by: "tap", ended_at: update().now })));
  await page.run(() => until(() => card.textContent.includes("Done after your tap")));
  assert.deepEqual(await page.run(() => [card.isConnected, [...card.querySelectorAll("button")].map((b) => b.textContent)]), [true, ["Take it back"]]);
});

test("a card that changed while its text is selected takes no tap for what was not shown", options, async (t) => {
  const page = await shown(t, { draw_ms: 0 }, { session: { sign_in: true, user: "Owner" } });
  page.say(update(proposal("c-1", 5)));
  await page.run(() => until(() => document.querySelector('[data-tap="accept"]')));
  await page.run(() => {
    window.card = document.querySelector('[data-row="c-1/p1"]');
    getSelection().selectAllChildren(card.querySelectorAll(".shows dd")[1]);
  });
  page.say(update(proposal("c-1", 5, { shows: { key: "tasks_in_hand", now: 7, then: 8 } })), ...burst());
  await page.run(() => until(() => rowAt(".tasks", "demo.60")));
  assert.equal(await page.run(() => card.querySelector(".shows").textContent), "Keytasks_in_handNow6Then8");
  await page.run(() => card.querySelector('[data-tap="accept"]').click());
  await page.run(() => until(() => card.textContent.includes("did nothing")));
  assert.deepEqual(page.taps, []);
  assert.match(await page.run(() => card.textContent), /its value now was 6, and is 7/);
});

test("a reader without a sign-in sees the card and no button", options, async (t) => {
  const page = await shown(t, { draw_ms: 0 });
  page.say(update(proposal("c-1", 5)));
  await page.run(() => until(() => document.querySelector('[data-row="c-1/p1"]')));
  assert.deepEqual(await page.run(() => [document.querySelectorAll("main button").length, document.querySelector(".shows").textContent]), [0, "Keytasks_in_handNow6Then8"]);
});

test("each page takes a burst and keeps its rows", options, async (t) => {
  for (const address of ["#questions", "#active", "#queue", "#landed", "#health", "#accounts"]) {
    const page = await shown(t, { draw_ms: 0 });
    page.say(update(question("q-1", 9), question("q-3", 8)));
    await page.run(async (to) => {
      location.hash = to;
      await until(() => document.querySelector('nav [href="#"]').getAttribute("aria-current") === (["#active", "#queue"].includes(to) ? "page" : null));
      await until(() => document.querySelector("main [data-row]") && !document.getElementById("status"));
      window.kept = [...document.querySelectorAll("main [data-row]")].map((e) => [e, e.parentElement, e.dataset.row]);
      window.ended = false;
      document.addEventListener("drawn", () => { ended = document.getElementById("live").title.includes("0.5"); });
    }, address);
    // The setting comes last, and the page says it.
    page.say(...burst(), { ...update(), status: whole({ draw_ms: 500 }).status });
    await page.run(() => until(() => ended));
    const again = await page.run(() => kept.filter(([e, list, row]) => !e.isConnected && [...list.children].some((x) => x.dataset.row === row)).map(([, , row]) => row));
    assert.deepEqual(again, [], address);
  }
});
