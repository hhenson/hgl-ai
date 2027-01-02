// How the page changes, in a real browser. Run by tests/integration.rs with node, and by hand:
// `node --test tests/smooth.test.mjs`. HGL_AI_TEST_BROWSER names another browser than the first
// Chrome on PATH. HGL_AI_TEST_PICTURES names a directory for pictures of the pages "How you work" and "The deputy".
import assert from "node:assert/strict";
import { existsSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { pathToFileURL } from "node:url";
import { after, mock, test } from "node:test";
import { browser, open, start } from "./browser.mjs";
import { burst, deputy, proposal, question, triage, update, ways, whole } from "./burst.mjs";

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
  assert.deepEqual(await page.run(() => [sessionStorage.getItem("drafts"), document.querySelector(".failed")]), [null, null]);
});

test("what was written before the page was loaded is shown to its own user alone", options, async (t) => {
  const session = { sign_in: true, user: "Owner" };
  for (const [first, on] of [
    [() => sessionStorage.setItem("drafts", JSON.stringify({ of: "console:Owner", drafts: { "q-1": { choice: "option a" } } })), true],
    [() => sessionStorage.setItem("drafts", JSON.stringify({ of: "console:Other", drafts: { "q-1": { choice: "option a" } } })), false],
  ]) {
    const page = await shown(t, { draw_ms: 0 }, { session, first });
    page.say(update(question("q-1", 9)));
    await page.run(() => until(() => document.getElementById("option-a-q-1")));
    assert.deepEqual(await page.run(() => [document.getElementById("option-a-q-1").checked, sessionStorage.getItem("drafts") !== null]), [on, on]);
  }
});

test("a browser that keeps no site data shows the page, and has what is written in memory", options, async (t) => {
  const first = () => {
    for (const name of ["localStorage", "sessionStorage"]) {
      Object.defineProperty(window, name, { get() { throw new DOMException("Access is denied for this document.", "SecurityError"); } });
    }
  };
  const page = await shown(t, { draw_ms: 0 }, { session: { sign_in: true, user: "Owner" }, first });
  page.say(update(question("q-1", 9)));
  await page.run(() => until(() => document.getElementById("option-a-q-1")));
  await page.run(() => document.getElementById("option-a-q-1").click());
  await page.run(() => document.getElementById("note-q-1").focus());
  await page.type("not before noon");
  await page.run(() => document.getElementById("send-q-1").click());
  await page.run(() => until(() => document.querySelector(".failed")));
  assert.equal(await page.run(() => document.getElementById("note-q-1").value), "not before noon");
});

test("a card that changes after its tap takes another one", options, async (t) => {
  const page = await shown(t, { draw_ms: 0 }, { session: { sign_in: true, user: "Owner" } });
  page.say(update(proposal("c-1", 5)));
  await page.run(() => until(() => document.querySelector('[data-tap="accept"]')));
  await page.run(() => {
    window.card = document.querySelector('[data-row="c-1/p1"]');
    card.querySelector('[data-tap="accept"]').click();
  });
  await page.run(() => until(() => card.textContent.includes("Your tap is recorded")));
  page.say(update(proposal("c-1", 5, { shows: { key: "tasks_in_hand", now: 7, then: 8 } })));
  await page.run(() => until(() => card.textContent.includes("its value now was 6, and is 7")));
  assert.deepEqual(await page.run(() => [...card.querySelectorAll("[data-tap]")].map((b) => b.disabled)), [false, false]);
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
  for (const address of ["#themes", "#questions", "#active", "#queue", "#landed", "#health", "#accounts", "#rules", "#ways"]) {
    const page = await shown(t, { draw_ms: 0 });
    page.say(update(question("q-1", 9), question("q-3", 8), {
      "doc.rules.rules": {
        ways: { short: { text: "Short.", roles: ["all"] } },
        tasks_in_hand: 4,
      },
    }));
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

const OWNER = { session: { sign_in: true, user: "Owner" } };
const SHORT = { text: "Short: the decision first, then the reason.", roles: ["deputy", "architect"], thread: "c-39830001", at: "20261223T100000Z" };
const PLAIN = { text: "Plain words, no jargon.", roles: ["all"] };
const TABLES = { text: "No table on a phone.", roles: ["deputy"] };
const PAST = {
  short: [{ at: "20261221T100000Z", line: { text: "Short.", roles: ["deputy"] } }, { at: "20261223T100100Z", line: SHORT }],
  tables: [{ at: "20261220T100000Z", line: TABLES }, { at: "20261222T100000Z", line: null }],
};

/** The browser logs each answer of this status, which the test gave. It is no error of the page. */
const refusals = (page, status) => page.errors.splice(0, Infinity, ...page.errors.filter((e) => !e.includes(`status of ${status}`)));

/** The page "How you work" with these lines. */
async function howYouWork(t, lines, settings = {}) {
  const page = await shown(t, { draw_ms: 0 }, { ...OWNER, past: PAST, ...settings });
  page.say(update(ways(lines)));
  await page.run(async () => {
    location.hash = "#ways";
    window.tap = (id) => document.getElementById(id).click();
    window.said = () => document.querySelector(".failed, .taken")?.textContent;
    // The earlier versions are read, too.
    await until(() => document.querySelector('[data-part="gone"]'));
  });
  return page;
}

test("the archive catches up after the live ways", options, async (t) => {
  let lines = { tables: PAST.tables };
  const page = await howYouWork(t, { short: SHORT }, { past: () => [200, { lines }] });
  lines = PAST;
  const { now, status } = whole({ draw_ms: 0, archive: 1 });
  page.say({ now, status });
  await page.run(() => until(() => document.querySelector('[data-row="short"] details')));
});

test("a line is corrected, and one that somebody else changed is shown again first", options, async (t) => {
  const page = await howYouWork(t, { short: SHORT });
  await page.run(() => tap("edit-way-short"));
  await page.run(() => { document.getElementById("text-way-short").select(); });
  await page.type("Short, and plain.");
  await page.run(() => tap("architect-way-short"));
  const other = { ...SHORT, text: "Somebody else was here." };
  page.say(update(ways({ short: other })));
  await page.run(() => until(() => document.querySelector('[data-row="short"] h3').textContent.startsWith("Somebody")));
  await page.run(() => tap("send-way-short"));
  assert.match(await page.run(() => said()), /Nothing was sent: this line was changed meanwhile/);
  assert.deepEqual(page.posted, []);

  // Unit owner does not take it: the page says so, and keeps what was written.
  page.answers.push([409, { error: "It was not taken: not here yet" }]);
  await page.run(() => tap("send-way-short"));
  await page.run(() => until(() => said()?.includes("not taken")));
  assert.equal(await page.run(() => document.getElementById("text-way-short").value), "Short, and plain.");
  await page.run(() => tap("send-way-short"));
  await page.run(() => until(() => said()?.includes("next turn")));
  const sent = { id: "short", shown: other, line: { text: "Short, and plain.", roles: ["deputy"], thread: "c-39830001" } };
  assert.deepEqual(page.posted, [sent, sent]);
  assert.equal(await page.run(() => document.getElementById("text-way-short") === null), true);
  refusals(page, 409);
});

test("a line is taken out, put back and added, each with a tap", options, async (t) => {
  const page = await howYouWork(t, { short: SHORT });
  const taken = (n) => page.run(() => until(() => said()?.includes("next turn"))).then(() => assert.equal(page.posted.length, n));
  await page.run(() => tap("out-way-short"));
  await taken(1);
  await page.run(() => tap("back-way-short-0"));
  await page.run(() => until(() => !document.querySelector("[data-way=back]:disabled")));
  await page.run(() => tap("back-way-tables-0"));
  await page.run(() => until(() => document.querySelectorAll(".taken").length === 2));
  assert.deepEqual(page.posted, [
    { id: "short", shown: SHORT, line: null },
    { id: "short", shown: SHORT, line: PAST.short[0].line },
    { id: "tables", shown: null, line: TABLES },
  ]);
  await page.run(() => tap("new-new-way"));
  await page.type("Ask one thing at a time.");
  await page.run(() => tap("send-new-way"));
  assert.match(await page.run(() => document.querySelector(".failed").textContent), /Choose whom it is for/);
  await page.run(() => tap("all-new-way"));
  // The reply is lost. The second try has the same id, so it can add no second line.
  page.answers.push([504, { error: "it is not known" }]);
  await page.run(() => tap("send-new-way"));
  await page.run(() => until(() => document.querySelector(".failed")?.textContent.includes("not known")));
  await page.run(() => tap("send-new-way"));
  await page.run(() => until(() => document.querySelectorAll(".taken").length === 3));
  const [one, two] = page.posted.slice(3);
  assert.deepEqual(one, { id: one.id, shown: null, line: { text: "Ask one thing at a time.", roles: ["all"] } });
  assert.deepEqual(two, one);
  refusals(page, 504);
});

test("what is written after a try whose reply was lost is not taken for sent", options, async (t) => {
  const page = await howYouWork(t, { short: SHORT });
  await page.run(() => tap("new-new-way"));
  await page.type("Ask one thing.");
  await page.run(() => tap("deputy-new-way"));
  page.answers.push([504, { error: "it is not known" }]);
  await page.run(() => tap("send-new-way"));
  await page.run(() => until(() => said()?.includes("not known")));
  const [{ id, line }] = page.posted;
  const stands = { ...line, at: "20261223T110000Z" };
  page.say(update(ways({ short: SHORT, [id]: stands })));
  await page.run((row) => until(() => document.querySelector(`[data-row="${row}"]`)), id);
  await page.run(() => { document.getElementById("text-new-way").select(); });
  await page.type("Ask one thing at a time.");
  await page.run(() => tap("send-new-way"));
  assert.match(await page.run(() => said()), /did add this line/);
  assert.equal(page.posted.length, 1);
  await page.run(() => tap("send-new-way"));
  await page.run(() => until(() => said()?.includes("next turn")));
  assert.deepEqual(page.posted[1], { id, shown: stands, line: { text: "Ask one thing at a time.", roles: ["deputy"] } });
  refusals(page, 504);
});

test("a line that was taken out while it was corrected says so, and keeps its thread", options, async (t) => {
  const page = await howYouWork(t, { short: SHORT });
  await page.run(() => tap("edit-way-short"));
  await page.run(() => { document.getElementById("text-way-short").select(); });
  // All of a long text stays, and the page says that it is too long.
  await page.type("x".repeat(201));
  await page.run(() => tap("send-way-short"));
  assert.match(await page.run(() => said()), /This one has 201/);
  await page.run(() => { document.getElementById("text-way-short").select(); });
  await page.type("Short, and plain.");
  page.say(update(ways({})));
  await page.run(() => until(() => /waits/.test(document.getElementById("live").textContent)));
  assert.deepEqual(await page.run(() => [document.querySelectorAll("#text-way-short").length, document.querySelector('[data-part="gone"] #text-way-short')]), [1, null]);
  await page.run(() => tap("send-way-short"));
  assert.deepEqual(await page.run(() => [document.querySelectorAll("#text-way-short").length, document.querySelector('[data-part="gone"] #text-way-short')?.value]), [1, "Short, and plain."]);
  assert.match(await page.run(() => said()), /taken out meanwhile/);
  assert.deepEqual(page.posted, []);
  await page.run(() => tap("send-way-short"));
  await page.run(() => until(() => said()?.includes("next turn")));
  assert.deepEqual(page.posted, [{ id: "short", shown: null, line: { text: "Short, and plain.", roles: ["deputy", "architect"], thread: "c-39830001" } }]);
});

test("a line that was taken out while it was corrected moves once the reader leaves it", options, async (t) => {
  const page = await howYouWork(t, { short: SHORT, plain: PLAIN });
  await page.run(() => tap("edit-way-short"));
  await page.run(() => { document.getElementById("text-way-short").select(); });
  await page.type("Short, and plain.");
  page.say(update(ways({ plain: PLAIN })));
  await page.run(() => until(() => /waits/.test(document.getElementById("live").textContent)));
  assert.deepEqual(await page.run(() => [document.querySelectorAll("#text-way-short").length, document.querySelector('[data-part="gone"] #text-way-short')]), [1, null]);
  await page.run(() => document.getElementById("text-way-short").blur());
  await page.run(() => until(() => document.querySelector('[data-part="gone"] #text-way-short')));
  assert.deepEqual(await page.run(() => [document.querySelectorAll("#text-way-short").length, document.getElementById("text-way-short").value]), [1, "Short, and plain."]);
  await page.run(() => tap("send-way-short"));
  assert.match(await page.run(() => said()), /taken out meanwhile/);
  assert.deepEqual(page.posted, []);
});

test("a selection holds both lists so a removed line does not duplicate its form", options, async (t) => {
  const page = await howYouWork(t, { short: SHORT, plain: PLAIN });
  await page.run(() => tap("edit-way-short"));
  await page.run(() => { document.getElementById("text-way-short").select(); });
  await page.type("Short, and plain.");
  await page.run(() => {
    document.getElementById("text-way-short").blur();
    getSelection().selectAllChildren(document.querySelector('[data-row="short"] h3'));
  });
  page.say(update(ways({ plain: PLAIN })));
  await page.run(() => until(() => /waits/.test(document.getElementById("live").textContent)));
  assert.deepEqual(await page.run(() => [document.querySelectorAll("#text-way-short").length, document.querySelector('[data-part="gone"] #text-way-short')]), [1, null]);
  await page.run(() => getSelection().removeAllRanges());
  await page.run(() => until(() => document.querySelector('[data-part="gone"] #text-way-short')));
  assert.deepEqual(await page.run(() => [document.querySelectorAll("#text-way-short").length, document.getElementById("text-way-short").value]), [1, "Short, and plain."]);
  await page.run(() => tap("send-way-short"));
  assert.match(await page.run(() => said()), /taken out meanwhile/);
  assert.deepEqual(page.posted, []);
});

test("a line taken out before its history is read keeps its form and warning", options, async (t) => {
  const page = await shown(t, { draw_ms: 0 }, { ...OWNER, past: () => new Promise(() => {}) });
  page.say(update(ways({ short: SHORT })));
  await page.run(async () => {
    location.hash = "#ways";
    window.tap = (id) => document.getElementById(id).click();
    window.said = () => document.querySelector(".failed, .taken")?.textContent;
    await until(() => document.getElementById("edit-way-short"));
  });
  await page.run(() => tap("edit-way-short"));
  await page.run(() => { document.getElementById("text-way-short").select(); });
  await page.type("Short, and plain.");
  page.say(update(ways({})));
  await page.run(() => until(() => /waits/.test(document.getElementById("live").textContent)));
  assert.deepEqual(await page.run(() => [document.querySelectorAll("#text-way-short").length, document.querySelector('[data-part="gone"]')]), [1, null]);
  await page.run(() => tap("send-way-short"));
  assert.deepEqual(await page.run(() => [document.querySelectorAll("#text-way-short").length, document.querySelector('[data-part="gone"] #text-way-short')?.value]), [1, "Short, and plain."]);
  assert.match(await page.run(() => said()), /taken out meanwhile/);
  assert.deepEqual(page.posted, []);
  await page.run(() => tap("send-way-short"));
  await page.run(() => until(() => said()?.includes("next turn")));
  assert.deepEqual(page.posted, [{ id: "short", shown: null, line: { text: "Short, and plain.", roles: ["deputy", "architect"], thread: "c-39830001" } }]);
});

test("the cap is said before a tap, and a reader who is not signed in has no button", options, async (t) => {
  const all = Object.fromEntries(Array.from({ length: 60 }, (_, i) => [`w${i}`, PLAIN]));
  const page = await howYouWork(t, all);
  const [says, off] = await page.run(() => [document.querySelector('[data-part="new"]').textContent, [...document.querySelectorAll("#new-new-way, #back-way-tables-0")].map((b) => b.disabled)]);
  assert.match(says, /All 60 lines are in use\. Take one out before/);
  assert.deepEqual(off, [true, true]);
  const reader = await howYouWork(t, { short: SHORT }, { session: { sign_in: true } });
  assert.deepEqual(await reader.run(() => [document.querySelectorAll("main button").length, document.querySelector('main a[href="signin"]').textContent]), [0, "Sign in"]);
});

test("the page fits in light, in dark and on a phone", options, async (t) => {
  for (const [name, scheme, width] of [["light", "light", 1280], ["dark", "dark", 1280], ["phone", "light", 390]]) {
    const page = await howYouWork(t, { short: SHORT, plain: PLAIN }, { width, height: 1400, media: [{ name: "prefers-color-scheme", value: scheme }] });
    await page.run(async () => {
      document.querySelector('[data-row="short"] summary').click();
      tap("edit-way-short");
      document.activeElement.blur();
      await rest();
    });
    assert.ok(await page.run(() => document.documentElement.scrollWidth <= innerWidth), name);
    if (!process.env.HGL_AI_TEST_PICTURES) continue;
    const { data } = await page.call("Page.captureScreenshot", { format: "png" });
    writeFileSync(join(process.env.HGL_AI_TEST_PICTURES, `ways-${name}.png`), Buffer.from(data, "base64"));
  }
});

/** The page "The deputy". */
async function theDeputy(t, settings = {}) {
  const page = await shown(t, { draw_ms: 0 }, settings);
  page.say(update(deputy()));
  await page.run(async () => {
    location.hash = "#deputy";
    window.act = (name) => document.querySelector(`[data-part="powers"] [data-row="${name}"]`)?.textContent;
    await until(() => act("task"));
  });
  return page;
}

test("a row with enough says so until it is at once, and there is no button that would be refused", options, async (t) => {
  for (const session of [{ sign_in: true }, OWNER.session]) {
    const page = await theDeputy(t, { session });
    const [task, rule, deploy] = await page.run(() => [act("task"), act("rule"), act("deploy")]);
    assert.match(task, /at once, up to 20 a day.*on your tap.*20 cards: 20 taken unchanged.*Enough to let it/);
    assert.match(rule, /7 cards: 4 taken unchanged \(1 undone within a week\), 2 declined, 1 replaced/);
    assert.doesNotMatch(rule, /Enough/);
    assert.match(deploy, /nevernever/);
    assert.equal(await page.run(() => document.querySelectorAll("main button").length), 0);
    page.say(update(deputy({ task: { asked: "at_once", alone: "at_once" } })));
    await page.run(() => until(() => !act("task").includes("Enough")));
    // Taken back.
    page.say(update(deputy()));
    await page.run(() => until(() => act("task").includes("Enough")));
  }
});

test("without a table of powers the cards still show, and the page does not send the owner to the deputy", options, async (t) => {
  const page = await theDeputy(t);
  const part = (name) => page.run((n) => document.querySelector(`[data-part="${n}"]`).textContent, name);
  assert.match(await part("powers"), /ask the deputy for it.*each of its last 20 cards unchanged/);
  assert.match(await part("wakes"), /within 5 min are one wake.*one note at most tells of it/);
  assert.match(await part("counts"), /counted together.*evt\.deploy\.rolled_backcountcounts only250.*kind is "stuck_bridge"beside.*at least 2at least 3at least 1.*their sum\.beside.*314410$/);
  // The year is in the text: a phone shows no title.
  assert.match(await part("counts"), /2026/);
  const docs = deputy();
  delete docs["doc.rules.rules"].powers;
  page.say(update(docs));
  await page.run(() => until(() => act("task").includes("nevernever")));
  assert.match(await page.run(() => act("task")), /20 cards: 20 taken unchanged$/);
  assert.match(await part("powers"), /no table of powers.*cannot propose a change.*operator can change it/);
});

test("the page says that no wake is counted yet, or why the counts cannot be shown", options, async (t) => {
  const page = await theDeputy(t);
  const says = () => page.run(() => document.querySelector('[data-part="counts"]').textContent);
  page.say(update({ "doc.notifier.wakes": null }));
  await page.run(() => until(() => !document.querySelector(".counts")));
  assert.match(await says(), /No wake is counted yet/);
  const { status } = whole({ draw_ms: 0 });
  page.say({ ...update({}), status: { ...status, refused: ["doc.notifier.wakes"] } });
  await page.run(() => until(() => document.querySelector('[data-part="counts"]').textContent.includes("cannot be shown")));
  assert.match(await says(), /not what their contract says/);
});

test("an active task shows its usual step duration and marks late tasks", options, async (t) => {
  const page = await shown(t, { draw_ms: 0 });
  const textOf = (key) => page.run((k) => rowAt(".tasks", k).textContent, key);
  const isOverdue = (key) => page.run((k) => rowAt(".tasks", k).classList.contains("overdue"), key);
  // Without doc.state.usual no task has a usual duration or is marked late.
  assert.doesNotMatch(await textOf("demo.3"), /usually|late/);
  assert.equal(await isOverdue("demo.6"), false);

  // In whole(), demo.3 and demo.6 both have the label `unit:builder` and are in `CODING`, started 30 min and 60 min ago.
  page.say(update({
    "doc.state.usual.demo": {
      rows: [
        { state: "CODING", usual_s: 1200, count: 5, recent_s: [1200] },
        { state: "CODING", unit: "builder", usual_s: 2400, count: 3, recent_s: [2400] },
      ],
    },
  }));
  await page.run(() => until(() => rowAt(".tasks", "demo.6").classList.contains("overdue")));
  // demo.3 (30 min) matches the builder row (40 min) and is on time; demo.6 (60 min) is late.
  assert.equal(await isOverdue("demo.3"), false);
  assert.match(await textOf("demo.3"), /usually 40 min/);
  assert.doesNotMatch(await textOf("demo.3"), /late/);
  assert.equal(await isOverdue("demo.6"), true);
  assert.match(await textOf("demo.6"), /▲.*late, usually 40 min/);
});

test("the themes are read on a phone, and a row that is open stays so", options, async (t) => {
  const page = await shown(t, { draw_ms: 0 }, { width: 390, height: 844 });
  const at = "20261223T110000Z";
  const labelled = (issue, name, labels, more = {}) => ({ [`doc.state.task.demo.${issue}`]: { repo: "demo", issue, labels, state: { name, since: at }, ...more } });
  page.say(update(
    labelled(61, "QUEUED", ["theme:rust-runtime"]),
    labelled(62, "QUEUED", ["blocked", "theme:rust-runtime"]),
    labelled(1, "CODING", ["theme:feature-a"]),
    labelled(41, "DONE", ["theme:feature-a"], { landed: { place: 41 }, headline: "A lost host no longer loses its log." }),
  ));
  await page.run(async () => {
    location.hash = "#themes";
    await until(() => rowAt(".themes", "theme:rust-runtime"));
  });
  assert.equal(await page.run(() => document.querySelector("nav [aria-current]").textContent), "Themes");
  assert.deepEqual(await page.run(() => rowsOf(".themes")), ["theme:rust-runtime", "theme:feature-a", "none"]);
  assert.match(await page.run(() => rowAt(".themes", "theme:rust-runtime").querySelector("summary").textContent), /^Rust runtime Nobody on it.*2 not started1 blocked/);
  // A count of zero is said, too.
  assert.match(await page.run(() => rowAt(".themes", "theme:feature-a").querySelector("summary").textContent), /0 not started0 blocked1 landed in 7 days1 in 24 hours/);
  const fits = () => page.run(() => document.documentElement.scrollWidth <= innerWidth);
  assert.ok(await fits());
  const parts = await page.run(async () => {
    window.row = rowAt(".themes", "theme:feature-a");
    const details = row.querySelector("details");
    const opened = new Promise((done) => { details.addEventListener("toggle", done, { once: true }); });
    row.querySelector("summary").click();
    await opened;
    await rest();
    return [...row.querySelectorAll("[data-part]")].map((e) => [e.dataset.part, e.getBoundingClientRect().height > 0, e.textContent]);
  });
  assert.deepEqual(parts.map(([part, seen]) => [part, seen]), [["active", true], ["landed", true]]);
  assert.match(parts[0][2], /Writing the change/);
  assert.match(parts[1][2], /A lost host no longer loses its log\./);
  assert.ok(await fits());
  page.say(update(labelled(2, "CODING", ["theme:feature-a"])));
  await page.run(() => until(() => row.querySelectorAll(".tasks > [data-row]").length === 2));
  assert.deepEqual(await page.run(() => [row.isConnected, row.querySelector("details").open]), [true, true]);
});

test("the page of the deputy fits in light, in dark and on a phone", options, async (t) => {
  for (const [name, scheme, width] of [["light", "light", 1280], ["dark", "dark", 1280], ["phone", "light", 390]]) {
    const page = await theDeputy(t, { width, height: 1800, media: [{ name: "prefers-color-scheme", value: scheme }] });
    await page.run(() => rest());
    assert.ok(await page.run(() => document.documentElement.scrollWidth <= innerWidth), name);
    assert.deepEqual(await page.run(() => [document.querySelectorAll('[data-part="turns"] > .card tbody tr').length, document.querySelectorAll('[data-part="turns"] details tbody tr').length, document.querySelectorAll(".wakes li").length, document.querySelectorAll(".counts tbody tr").length]), [14, 2, 2, 4]);
    if (!process.env.HGL_AI_TEST_PICTURES) continue;
    for (const part of ["deputy", "counts"]) {
      if (part === "counts") await page.run(() => { document.querySelector('[data-part="counts"]').scrollIntoView(); return frame(); });
      const { data } = await page.call("Page.captureScreenshot", { format: "png" });
      writeFileSync(join(process.env.HGL_AI_TEST_PICTURES, `${part}-${name}.png`), Buffer.from(data, "base64"));
    }
  }
});

/** The page "Rules" with triage status and passes. */
async function rulesWithTriage(t, settings = {}, seat = {}) {
  const page = await shown(t, { draw_ms: 0 }, settings);
  page.say(update(triage(seat)));
  await page.run(async () => {
    location.hash = "#rules";
    await until(() => document.querySelector('[data-part="triage"] tbody tr'));
  });
  return page;
}

test("rules shows triage pass count, cost per day and per pass, and seat status", options, async (t) => {
  const page = await rulesWithTriage(t);
  const part = () => page.run(() => document.querySelector('[data-part="triage"]').textContent);
  const counts = () => page.run(() => [
    document.querySelectorAll('[data-part="triage"] > .card tbody tr').length,
    document.querySelectorAll('[data-part="triage"] details tbody tr').length,
  ]);
  assert.deepEqual(await counts(), [14, 2]);
  assert.match(await part(), /triage_1.*Idle/);
  assert.match(await part(), /Passes32.*16 days/);
  assert.match(await part(), /Total cost9\.60 USD/);
  assert.match(await part(), /Per pass0\.30 USD/);
  const cells = await page.run(() => [...document.querySelectorAll('[data-part="triage"] tbody [data-row="2026-12-23"] td')].map((td) => td.textContent));
  assert.equal(cells[1], "2");
  assert.match(cells[2], /^0\.60 USD/);
  assert.match(cells[3], /^0\.30 USD/);
  // Live update keeps the row element and updates seat status.
  await page.run(() => { window.firstRow = document.querySelector('[data-part="triage"] tbody [data-row="2026-12-23"]'); });
  page.say(update(triage({ state: "busy", turn: { started_at: "20261223T115000Z" } })));
  await page.run(() => until(() => document.querySelector('[data-part="triage"]').textContent.includes("Running a pass")));
  assert.equal(await page.run(() => window.firstRow.isConnected), true);
  // Empty and refused states.
  page.say(update({ "doc.usage.seat.control.triage_5f1": null }));
  await page.run(() => until(() => !document.querySelector('[data-part="triage"] tbody tr')));
  assert.match(await part(), /No triage pass is counted yet/);
  const { status } = whole({ draw_ms: 0 });
  page.say({ ...update({}), status: { ...status, refused: ["doc.usage.seat.control.triage_5f1"] } });
  await page.run(() => until(() => document.querySelector('[data-part="triage"]').textContent.includes("cannot be shown")));
  assert.match(await part(), /not what its contract says/);
});

test("the triage cost section fits in light, in dark and on a phone", options, async (t) => {
  for (const [name, scheme, width] of [["light", "light", 1280], ["dark", "dark", 1280], ["phone", "light", 390]]) {
    const page = await rulesWithTriage(t, { width, height: 1800, media: [{ name: "prefers-color-scheme", value: scheme }] });
    await page.run(() => rest());
    assert.ok(await page.run(() => document.documentElement.scrollWidth <= innerWidth), name);
  }
});
