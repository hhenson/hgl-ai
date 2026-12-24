// The owner's tap on a card: what is sent of it, and what the card says. Run by
// tests/integration.rs with node.
import assert from "node:assert/strict";
import { test } from "node:test";
import { tapping } from "./tap.js";

const RULE = { key: "tasks_in_hand", now: 6, then: 8 };
const card = (more = {}) => ({
  row: "c-1/p1", thread: "c-1", id: "p1", state: "waiting", mark: more.state ?? "waiting", back: false, touch: false, saw: { sentence: "Eight at once.", shows: RULE }, ...more,
});
const failure = (status, message) => Object.assign(new Error(message), { status });

/** One page with one card: what the console answers, and what it was asked. */
function page(first = card()) {
  const p = { card: first, user: { id: "a", user: "Owner" }, asked: [], by: [], touches: 0, answer: async () => ({}), touch: async () => ({ started: "s1" }) };
  const taps = tapping({
    send: (path, said, who) => { p.asked.push([path, said]); p.by.push(who); return p.answer(); },
    touch: (who) => { p.touches += 1; return p.touch(who); },
    signedIn: () => p.user,
    find: (row) => (p.card?.row === row ? p.card : undefined),
    draw: () => {},
    now: () => 1000,
  });
  return Object.assign(p, {
    /** Draw the card: the number that its buttons have. */
    draws: () => taps.face(p.card),
    says: () => taps.of(p.card),
    taps,
    tap: (what, face = taps.face(p.card)) => taps.tap(what, "c-1/p1", face),
  });
}

test("a tap says what the card had, and the card waits for its record", async () => {
  const p = page();
  await p.tap("accept");
  assert.deepEqual(p.asked, [["api/threads/c-1/proposals/p1/accept", { seen: card().saw }]]);
  assert.deepEqual([p.says().off, p.says().why, p.says().at], [true, "", 1000]);
  // The record goes on: under way since the tap, then done, with the button of a rule.
  p.card = card({ state: "doing" });
  assert.deepEqual([p.says().off, p.says().at], [false, 1000]);
  p.card = card({ state: "done", back: true });
  await p.tap("back");
  assert.equal(p.asked.at(-1)[0], "api/threads/c-1/proposals/p1/back");
  assert.equal(p.says().off, true);
  // The change back was refused, on a card of its own: this one can be taken back again.
  p.card = card({ state: "done", back: true, mark: "done, c-1/p2 refused" });
  assert.equal(p.says().off, false);
});

test("a double tap is one", async () => {
  const p = page();
  let answer;
  p.answer = () => new Promise((done) => { answer = done; });
  const first = p.tap("accept");
  await p.tap("accept");
  await p.tap("decline");
  assert.deepEqual([p.asked.length, p.says().off, p.says().busy], [1, true, "Sending…"]);
  answer({});
  await first;
  await p.tap("accept");
  assert.equal(p.asked.length, 1);
});

test("a card that changed since it was shown takes no tap, and says what differs", async () => {
  const p = page();
  const shown = p.draws();
  p.card = card({ saw: { sentence: "Eight at once.", shows: { ...RULE, now: 7 } } });
  await p.tap("accept", shown);
  assert.equal(p.asked.length, 0);
  assert.match(p.says().why, /did nothing/);
  assert.deepEqual(p.says().changed, ["its value now was 6, and is 7"]);
  // It is drawn again, and the next tap is on what it has now.
  await p.tap("accept");
  assert.equal(p.asked[0][1].seen.shows.now, 7);
});

test("a change that only unit owner knows is told when its record comes", async () => {
  const p = page();
  p.answer = async () => { throw failure(409, "It was refused: the key has another value"); };
  await p.tap("accept");
  assert.deepEqual([p.says().why, p.says().off, p.says().changed], ["It was refused: the key has another value", false, []]);
  p.card = card({ saw: { sentence: "Eight at once.", shows: { ...RULE, now: 5 } } });
  assert.deepEqual(p.says().changed, ["its value now was 6, and is 5"]);
});

test("a card that ended on another page, or was replaced while it was open, takes no tap", async () => {
  for (const state of ["doing", "done", "replaced"]) {
    const p = page();
    const shown = p.draws();
    p.card = card({ state });
    await p.tap("accept", shown);
    assert.deepEqual([p.asked.length, /no longer waits/.test(p.says().why)], [0, true], state);
  }
  // Its record has dropped it.
  const p = page();
  const shown = p.draws();
  p.card = undefined;
  await p.tap("accept", shown);
  assert.equal(p.asked.length, 0);
});

test("the table of powers asks for a new touch first, and to leave it for none", async () => {
  const p = page(card({ touch: true }));
  p.touch = async () => { throw new Error("not allowed"); };
  await p.tap("accept");
  assert.deepEqual([p.asked.length, p.says().off], [0, false]);
  assert.match(p.says().why, /Nothing was done.*not allowed/);
  p.touch = async () => ({ started: "s2" });
  await p.tap("accept");
  assert.deepEqual([p.asked[0][1].touch, p.touches], [{ started: "s2" }, 2]);

  const other = page(card({ touch: true }));
  await other.tap("decline");
  assert.deepEqual([other.asked[0][1], other.touches], [{ seen: card().saw }, 0]);
});

test("a tap stays the user's who began it, also over the touch", async () => {
  const p = page(card({ touch: true }));
  const touched = [];
  p.touch = async (who) => { touched.push(who); p.user = { id: "b", user: "Owner" }; return { started: "s1" }; };
  p.answer = async () => { throw failure(409, "Nothing was done: Other is signed in"); };
  await p.tap("accept");
  assert.deepEqual([touched, p.by].map((all) => all.map((who) => who.id)), [["a"], ["a"]]);
  assert.deepEqual([p.says().why, p.says().off], ["Nothing was done: Other is signed in", false]);
  p.touch = async () => { throw failure(409, "Nothing was done: Owner is signed in"); };
  await p.tap("accept");
  assert.deepEqual([p.by.length, p.says().why], [1, "Nothing was done: Owner is signed in"]);
});

test("a reply that comes after the user changed says nothing on the next one's card", async () => {
  for (const end of [(give) => give({}), (give) => give({ error: "It is not recorded yet" }), (_, fail) => fail(failure(409, "It is done.")), (_, fail) => fail(new Error("gone"))]) {
    const p = page();
    let settle;
    p.answer = () => new Promise((give, fail) => { settle = () => end(give, fail); });
    const first = p.tap("accept");
    p.taps.clear();
    settle();
    await first;
    assert.deepEqual([p.says().busy, p.says().off, p.says().why, p.says().at], ["", false, "", null]);
  }
});

test("a refusal since the user changed is said, but not over the next one's tap", async () => {
  const changed = Object.assign(failure(409, "Nothing was done: Other is signed in"), { changed: true });
  const p = page();
  p.answer = async () => { p.taps.clear(); throw changed; };
  await p.tap("accept");
  assert.equal(p.says().why, changed.message);

  const busy = page();
  let refuse;
  busy.answer = () => new Promise((_, fail) => { refuse = () => fail(changed); });
  const first = busy.tap("accept");
  busy.taps.clear();
  busy.answer = () => new Promise(() => {});
  busy.tap("accept");
  refuse();
  await first;
  assert.deepEqual([busy.says().busy, busy.says().why], ["Sending…", ""]);
});

test("a touch that ends after the user changed sends nothing", async () => {
  const p = page(card({ touch: true }));
  p.touch = async () => { p.taps.clear(); return { started: "s1" }; };
  await p.tap("accept");
  assert.deepEqual([p.asked.length, p.says().off], [0, false]);
  assert.match(p.says().why, /the sign-in has changed/);
});

test("a session that ended does nothing and says so", async () => {
  const p = page();
  p.answer = async () => { throw failure(401, "not signed in"); };
  await p.tap("accept");
  assert.match(p.says().why, /no longer signed in/);
  p.user = null;
  await p.tap("accept");
  assert.deepEqual([p.asked.length, p.says().off], [1, false]);
  p.taps.clear();
  assert.equal(p.says().why, "");
});

test("what nobody knows is said until the record goes on, and a refusal stays", async () => {
  const p = page();
  p.answer = async () => { throw new Error("the network is gone"); };
  await p.tap("accept");
  assert.match(p.says().why, /not known/);
  p.answer = async () => ({ error: "It is not recorded yet" });
  await p.tap("accept");
  assert.deepEqual([p.says().why, p.says().off], ["It is not recorded yet", false]);
  p.card = card({ state: "done" });
  assert.equal(p.says().why, "");

  const late = page();
  late.answer = async () => { throw failure(409, "It is done."); };
  await late.tap("accept");
  late.card = card({ state: "done" });
  assert.equal(late.says().why, "It is done.");
});
