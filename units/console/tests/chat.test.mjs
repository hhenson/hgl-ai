// The chat: what is sent, once, what the browser keeps of it, who answers and what a message
// waits for. Run by tests/integration.rs with node.
import assert from "node:assert/strict";
import { test } from "node:test";
import * as chats from "./chat.js";

const NOW = Date.UTC(2026, 11, 23, 12);
const stamp = (minutes) => `${new Date(NOW - minutes * 60_000).toISOString().slice(0, 19).replaceAll(/[-:]/g, "")}Z`;
const clock = (ms) => new Date(ms).toISOString().slice(11, 16);
const T = "c-0000000a";
const failure = (status, message) => Object.assign(new Error(message), { status });

const owner = (id, minutes, more) => ({ id, sender: "owner", at: stamp(minutes), body: `Text of ${id}`, ...more });
const answer = (id, minutes, more) => ({ id, sender: "deputy", at: stamp(minutes), body: "So.", ...more });
const thread = (id, messages, more) => ({
  [`doc.owner.thread.${id}`]: { id, kind: "conversation", title: id, state: "open", seat: "deputy", created_at: stamp(600), updated_at: stamp(1), messages, ...more },
});
const rules = (more = {}) => ({
  "doc.rules.rules": { deputy: {
    host: "host-a", default: "quick", models: { quick: { model: "model-a", accounts: ["a", "b"] }, deep: { model: "model-b", accounts: ["b"] } }, ...more,
  } },
});
const accounts = (all) => ({ "doc.coordinator.accounts": { accounts: all } });
const shut = (model, cause, minutes) => ({ open: false, cause, models: { [model]: { open: false, cause, ...(minutes && { until: stamp(minutes) }) } } });
const seat = (more) => ({ "doc.state.seat.control.deputy": { role: "deputy", state: "idle", ...more } });

/** A browser's storage, which outlives the page. */
function storage() {
  const kept = new Map();
  return {
    kept, getItem: (k) => kept.get(k) ?? null, setItem: (k, v) => kept.set(k, v), removeItem: (k) => kept.delete(k),
    get length() { return kept.size; }, key: (i) => [...kept.keys()][i] ?? null,
  };
}

/** A storage with no room for what `is` says. */
const full = (store, is = () => true) => ({ ...store, get length() { return store.length; }, setItem(k, v) { if (is(k)) throw new Error("QuotaExceededError"); store.setItem(k, v); } });

/** A page on the browser's storage and its tab's. `answer` is the console: it gives what it says, or throws. */
function page(store = storage(), docs = rules(), tab = storage()) {
  const p = { store, tab, docs, user: { id: "console:a" }, asked: [], went: [], answer: async () => ({ thread: T }) };
  p.chat = chats.chatting({
    storage: () => p.store, tab: () => p.tab, signedIn: () => p.user, docs: () => p.docs, now: () => NOW, draw: () => {},
    send: (path, said) => { p.asked.push([path, said]); return p.answer(said); },
    went: (m, to) => p.went.push([m.id, to]),
    fresh: () => { fresh += 1; return String(fresh).padStart(32, "0"); },
  });
  p.write = (text, where = "home") => p.chat.change(where, { text });
  return p;
}
let fresh = 0;
const texts = (p) => p.chat.unsent().map((m) => m.text);

test("a message starts a thread or goes to one, under an id of its own", async () => {
  const p = page();
  p.write("  What waits?\n");
  await p.chat.say("home", null);
  const [[path, said]] = p.asked;
  assert.equal(path, "api/chat");
  assert.match(said.id, /^say-[0-9a-f]{32}$/);
  assert.deepEqual(said, { id: said.id, text: "What waits?", model: "quick" });
  assert.deepEqual([p.chat.draft("home").text, texts(p), p.went], ["", [], [[said.id, T]]]);
  p.write("And now?", T);
  await p.chat.say(T, T);
  assert.equal(p.asked[1][1].thread, T);
  assert.notEqual(p.asked[1][1].id, said.id);
});

test("a double tap is one message, and an empty box sends none", async () => {
  const p = page();
  p.write("Once");
  const first = p.chat.say("home", null);
  assert.equal(p.chat.say("home", null), null);
  await first;
  p.write(" \n");
  assert.equal(p.chat.say("home", null), null);
  assert.equal(p.asked.length, 1);
});

test("a page that stopped before the reply goes on with the same message", async () => {
  const p = page();
  p.write("Do not lose me");
  p.answer = () => new Promise(() => {});
  p.chat.say("home", null);
  // The page is gone. The next one has the same storage alone.
  const next = page(p.store);
  assert.deepEqual(texts(next), ["Do not lose me"]);
  await next.chat.run();
  assert.deepEqual(next.asked, p.asked);
  assert.deepEqual(texts(next), []);
});

test("a message that its thread shows is recorded, whatever became of the reply", async () => {
  const p = page();
  p.write("Seen");
  p.answer = async () => { throw failure(504, "Unit owner did not reply"); };
  await p.chat.say("home", null);
  assert.deepEqual(p.chat.unsent().map((m) => m.why), ["Unit owner did not reply"]);
  const [[, { id }]] = p.asked;
  p.docs = { ...p.docs, ...thread(T, [owner(id, 0)]) };
  p.chat.settle();
  assert.deepEqual([texts(p), p.went], [[], [[id, T]]]);
  await p.chat.run();
  assert.equal(p.asked.length, 1);
});

test("a reply that comes after the thread showed the message changes nothing", async () => {
  const p = page();
  let reply;
  p.answer = () => new Promise((done) => { reply = done; });
  p.write("Seen first");
  const sent = p.chat.say("home", null);
  p.docs = { ...p.docs, ...thread(T, [owner(p.asked[0][1].id, 0)]) };
  p.chat.settle();
  reply({ thread: T });
  await sent;
  assert.equal(p.went.length, 1);
});

test("with a lost hub all is kept, and goes out in its order once it is back", async () => {
  const p = page();
  p.answer = async () => { throw new Error("the network is gone"); };
  p.write("One", T);
  await p.chat.say(T, T);
  p.write("Two", T);
  await p.chat.say(T, T);
  assert.deepEqual(texts(p), ["One", "Two"]);
  assert.match(p.chat.unsent()[0].why, /not known whether/);
  const before = p.asked.length;
  p.answer = async () => ({ thread: T });
  await p.chat.run();
  assert.deepEqual(p.asked.slice(before).map(([, m]) => m.text), ["One", "Two"]);
  assert.equal(new Set(p.asked.map(([, m]) => m.id)).size, 2);
  assert.deepEqual(texts(p), []);
});

test("what unit owner has and has not finished is not sent as another one", async () => {
  const p = page();
  p.answer = async () => ({ error: "Unit owner has your message, but has not recorded it yet" });
  p.write("Half");
  await p.chat.say("home", null);
  await p.chat.run();
  assert.deepEqual([texts(p), p.asked[0]], [["Half"], p.asked[1]]);
});

test("a refused message is in its box again, before what was written since", async () => {
  const p = page();
  let refuse;
  p.answer = () => new Promise((_, fail) => { refuse = () => fail(failure(409, "It was refused: too long")); });
  p.write("First");
  p.chat.change("home", { model: "deep" });
  const sent = p.chat.say("home", null);
  p.write("Second");
  refuse();
  await sent;
  assert.deepEqual([p.chat.draft("home").text, p.chat.draft("home").model, p.chat.refused("home"), texts(p)], ["First\n\nSecond", "deep", "It was refused: too long", []]);
  // It is another message now.
  p.answer = async () => ({ thread: T });
  await p.chat.say("home", null);
  assert.notEqual(p.asked[1][1].id, p.asked[0][1].id);
  assert.equal(p.chat.refused("home"), "");
});

test("nothing is lost over a sign-in, and nothing goes out without one", async () => {
  const p = page();
  p.answer = async () => { p.user = null; throw failure(401, "not signed in"); };
  p.write("Kept", T);
  p.write("Sent");
  await p.chat.say("home", null);
  assert.deepEqual([p.chat.unsent(), p.chat.say("home", null)], [[], null]);
  await p.chat.run();
  assert.equal(p.asked.length, 1);
  p.user = { id: "console:a" };
  p.chat.belongs("console:a");
  assert.deepEqual([p.chat.draft(T).text, texts(p)], ["Kept", ["Sent"]]);
  p.answer = async () => ({ thread: T });
  await p.chat.run();
  assert.equal(p.asked[1][1].id, p.asked[0][1].id);
});

test("another user finds nothing, and a sign-out leaves nothing", async () => {
  const p = page();
  let reply;
  p.answer = () => new Promise((done) => { reply = done; });
  p.write("Mine", T);
  p.write("On its way");
  const sent = p.chat.say("home", null);
  p.user = { id: "console:b" };
  p.chat.belongs("console:b");
  assert.deepEqual([p.store.kept.size, p.tab.kept.size, texts(p), p.chat.draft(T).text], [0, 0, [], ""]);
  // Theirs does not wait for the reply to the first one's, which is nothing to them.
  p.write("Theirs");
  const theirs = p.chat.say("home", null);
  reply({ thread: T });
  await theirs;
  assert.deepEqual([p.asked[1][1].text, p.went.length], ["Theirs", 1]);
  void sent;
  p.write("More");
  p.chat.clear();
  assert.deepEqual([p.store.kept.size, p.tab.kept.size], [0, 0]);
});

test("two tabs have a box each, and one of them alone opens the thread of what it sent", async () => {
  const one = page();
  const two = page(one.store);
  one.write("Of the first", T);
  two.write("Of the second", T);
  await one.chat.say(T, T);
  assert.deepEqual([one.asked[0][1].text, two.chat.draft(T).text], ["Of the first", "Of the second"]);

  one.answer = async () => { throw failure(504, "no reply"); };
  one.write("Seen by both");
  await one.chat.say("home", null);
  const { id } = one.asked[1][1];
  // Both have it on their page, and the other one sees the record first.
  for (const p of [two, one]) p.docs = { ...p.docs, ...thread(T, [owner(id, 0)]) };
  assert.deepEqual(texts(two), ["Seen by both"]);
  two.chat.settle();
  assert.deepEqual([texts(one), two.went], [[], []]);
  // Its own thread opens in the tab that sent it, once.
  const before = one.went.length;
  one.chat.settle();
  one.chat.settle();
  assert.deepEqual(one.went.slice(before), [[id, T]]);
});

test("a message that another tab is refused stays for the one that sent it", async () => {
  const one = page();
  one.answer = async () => { throw failure(504, "no reply"); };
  one.write("Of the first");
  await one.chat.say("home", null);
  const two = page(one.store);
  two.write("Of the second");
  two.answer = async () => { throw failure(409, "It was refused: too long"); };
  await two.chat.run();
  assert.deepEqual([two.chat.draft("home").text, two.chat.refused("home")], ["Of the second", ""]);
  assert.deepEqual(two.chat.unsent().map((m) => [m.text, m.refused]), [["Of the first", "It was refused: too long"]]);
  // It is not sent again, nor does the one after it wait for it.
  await two.chat.run();
  assert.equal(two.asked.length, 1);

  // A third tab has it only by the reader's own tap.
  const third = page(storage(), rules(), storage());
  for (const [k, v] of one.store.kept) third.store.kept.set(k, v);
  third.chat.settle();
  assert.equal(third.chat.draft("home").text, "");
  third.chat.unsend(two.chat.unsent()[0].id);
  assert.deepEqual([third.chat.draft("home").text, texts(third)], ["Of the first", []]);

  one.chat.settle();
  assert.deepEqual([one.chat.draft("home").text, one.chat.refused("home"), texts(two)], ["Of the first", "It was refused: too long", []]);
});

/** A tab's storage as a duplicate of the tab has it. */
function copy(from) {
  const to = storage();
  for (const [k, v] of from.kept) to.kept.set(k, v);
  return to;
}

test("a duplicate of a tab is not the one that sent its message", async () => {
  const one = page();
  one.answer = async () => { throw failure(504, "no reply"); };
  for (const text of ["Refused", "Recorded"]) {
    one.write(text);
    await one.chat.say("home", null);
  }
  one.write("A draft");
  const two = page(one.store, rules(), copy(one.tab));
  assert.equal(two.chat.draft("home").text, "A draft");
  two.write("Another draft");
  two.answer = async ({ text }) => { if (text === "Refused") throw failure(409, "It was refused: no"); return { thread: T }; };
  await two.chat.run();
  // It has neither the one in its box, nor opens the thread of the other.
  assert.deepEqual([two.chat.draft("home").text, texts(two), two.went], ["Another draft", ["Refused"], []]);
  one.docs = { ...one.docs, ...thread(T, [owner(two.asked[1][1].id, 0)]) };
  one.chat.settle();
  assert.deepEqual([one.chat.draft("home").text, texts(one), one.went.length], ["Refused\n\nA draft", [], 1]);
});

test("a browser with no room for the reason still knows that a message was refused", async () => {
  const one = page();
  one.answer = async () => { throw failure(504, "no reply"); };
  one.write("Of the first");
  await one.chat.say("home", null);
  // From here on nothing fits that is longer than what stands there.
  const { store } = one;
  const tight = { ...store, get length() { return store.length; }, setItem(k, v) {
    if (v.length > (store.kept.get(k)?.length ?? -1)) throw new Error("QuotaExceededError");
    store.setItem(k, v);
  } };
  const two = page(tight);
  two.answer = async () => { throw failure(409, "It was refused: no"); };
  await two.chat.run();
  // Neither that page nor one that is loaded later sends it again.
  const later = page(store);
  for (const p of [two, later]) {
    const asked = p.asked.length;
    await p.chat.run();
    assert.equal(p.asked.length, asked);
    assert.match(p.chat.unsent()[0].refused, /refused.*no room to keep the reason/);
  }
  later.chat.unsend(later.chat.unsent()[0].id);
  assert.equal(later.chat.draft("home").text, "Of the first");
  assert.equal([...store.kept.keys()].some((name) => / (out|shut|reason) /.test(name)), false);
});

test("a refusal does not bring back what another tab has taken off", async () => {
  const one = page();
  one.answer = async () => { throw failure(504, "no reply"); };
  one.write("Of the first");
  await one.chat.say("home", null);
  // It is taken off in the moment between the look and the write.
  const { store } = one;
  const out = [...store.kept.keys()].find((name) => name.includes(" out "));
  const two = page({ ...store, get length() { return store.length; }, setItem(k, v) { store.kept.delete(out); store.setItem(k, v); } });
  two.answer = async () => { throw failure(409, "It was refused: no"); };
  await two.chat.run();
  assert.deepEqual([two.asked.length, two.chat.unsent(), store.kept.has(out)], [1, [], false]);
  // What the refusal wrote beside it goes too.
  two.chat.settle();
  assert.equal(store.kept.size, 0);
});

/** `store`, where `act` runs before each write and can refuse it. */
const watched = (store, act) => ({ ...store, get length() { return store.length; }, setItem(k, v) { act(k); store.setItem(k, v); } });

test("no other tab sends a message for which the browser has no room", async () => {
  for (const without of [" shut ", " out "]) {
    const store = storage();
    const others = [];
    // Another tab at every step, also between the two writes. Each is a new one: a page whose run
    // is not over yet would not look again.
    const look = () => {
      const other = page(store);
      other.chat.settle();
      others.push({ other, over: other.chat.run() });
    };
    const one = page(watched(store, (name) => {
      look();
      if (name.includes(without)) throw new Error("QuotaExceededError");
    }));
    one.write("Once");
    assert.equal(one.chat.say("home", null), null);
    look();
    await Promise.all(others.map(({ over }) => over));
    assert.deepEqual([others.flatMap(({ other }) => other.asked), one.chat.draft("home").text, store.kept.size], [[], "Once", 0], without);
  }
});

test("a refusal stays though another tab began to clear up before the message was there", async () => {
  const store = storage();
  const [id, name] = ["say-1", (what) => `hgl_v3_chat console:a ${what} say-1`];
  store.setItem(name("shut"), "0");
  // Between its list of the names and its look at the mark, the message comes and is refused.
  let then = () => {
    store.setItem(name("out"), JSON.stringify({ id, to: null, where: "home", text: "Once", at: NOW, n: 1 }));
    store.setItem(name("shut"), "1");
    store.setItem(name("reason"), JSON.stringify("It was refused: no"));
  };
  const other = page({ ...store, get length() { return store.length; }, getItem(k) {
    if (k === name("shut")) { then(); then = () => {}; }
    return store.getItem(k);
  } });
  other.chat.settle();
  await other.chat.run();
  assert.deepEqual([other.asked, store.getItem(name("shut"))], [[], "1"]);
  assert.deepEqual(other.chat.unsent().map((m) => [m.text, m.refused]), [["Once", "It was refused: no"]]);
});

test("the mark beside a message outlives another tab that looks before the message is there", async () => {
  const store = storage();
  const other = page(store);
  const one = page(watched(store, () => other.chat.settle()));
  one.answer = async () => { throw failure(504, "no reply"); };
  one.write("Once");
  await one.chat.say("home", null);
  assert.deepEqual([...store.kept].filter(([name]) => name.includes(" shut ")).map(([, v]) => v), ["0"]);
});

test("a refused message stays where it is kept while its tab has no room for it", async () => {
  const p = page();
  const { tab } = p;
  let refuse;
  p.answer = () => new Promise((_, fail) => { refuse = () => fail(failure(409, "It was refused: no")); });
  p.write("First");
  const sent = p.chat.say("home", null);
  p.write("Second");
  p.tab = full(tab);
  refuse();
  await sent;
  assert.equal(p.chat.draft("home").text, "Second");
  const [m] = p.chat.unsent();
  assert.deepEqual([m.text, m.refused], ["First", "It was refused: no"]);
  assert.match(m.why, /no room/);
  p.chat.unsend(m.id);
  // A page that is loaded again still has it.
  assert.deepEqual(texts(page(p.store)), ["First"]);
  p.tab = tab;
  p.chat.settle();
  assert.deepEqual([p.chat.draft("home").text, texts(p), p.asked.length], ["First\n\nSecond", [], 1]);
});

test("a message that the browser has no room for is not sent and stays in its box", async () => {
  const p = page();
  const { store } = p;
  p.store = full(store, (name) => name.includes(" out "));
  p.write("Too much to keep");
  assert.equal(p.chat.say("home", null), null);
  assert.deepEqual([p.asked, texts(p), p.chat.draft("home").text], [[], [], "Too much to keep"]);
  assert.match(p.chat.refused("home"), /not sent: this browser has no room/);
  // A question from the search is in the box too, once.
  p.chat.say("home", null, { text: "And this?" });
  p.chat.say("home", null, { text: "And this?" });
  assert.equal(p.chat.draft("home").text, "Too much to keep\n\nAnd this?");
  p.store = store;
  await p.chat.say("home", null);
  assert.deepEqual([p.asked.length, p.chat.refused("home"), p.chat.draft("home").text], [1, "", ""]);
});

test("a draft that the browser does not keep is in memory, and the page knows it", () => {
  const p = page();
  const { tab } = p;
  p.write("Kept");
  assert.equal(p.chat.loose("home"), false);
  p.tab = full(tab);
  p.write("Kept, and more");
  assert.deepEqual([p.chat.draft("home").text, p.chat.loose("home")], ["Kept, and more", true]);
  p.tab = tab;
  p.write("Kept again");
  assert.equal(p.chat.loose("home"), false);
});

test("what stands behind a message goes on once its thread shows that one", async () => {
  for (const early of [false, true]) {
    const p = page();
    const replies = [];
    let goes;
    const second = new Promise((done) => { goes = done; });
    p.answer = () => new Promise((done, fail) => { if (replies.push({ done, fail }) === 2) goes(); });
    p.write("One", T);
    const sent = p.chat.say(T, T);
    p.write("Two", T);
    p.chat.say(T, T);
    const shows = () => { p.docs = { ...p.docs, ...thread(T, [owner(p.asked[0][1].id, 0)]) }; p.chat.settle(); };
    // The record can come before the failed reply, and after it.
    if (early) shows();
    replies[0].fail(failure(504, "no reply"));
    if (!early) {
      await sent;
      assert.equal(p.asked.length, 1);
      shows();
    }
    await second;
    assert.equal(p.asked[1][1].text, "Two");
    replies[1].done({ thread: T });
    await p.chat.run();
    assert.deepEqual([texts(p), p.asked.length], [[], 2]);
  }
});

test("a message that is taken back lets the next one go", async () => {
  const p = page();
  p.answer = async () => { throw failure(504, "no reply"); };
  p.write("One");
  await p.chat.say("home", null);
  p.write("Two");
  await p.chat.say("home", null);
  p.answer = async () => ({ thread: T });
  p.chat.unsend(p.asked[0][1].id);
  await p.chat.run();
  assert.deepEqual([p.asked.at(-1)[1].text, texts(p), p.chat.draft("home").text], ["Two", [], "One"]);
});

test("a question from the search that is on its way is not asked twice", async () => {
  const p = page();
  let reply;
  p.answer = () => new Promise((done) => { reply = done; });
  const first = p.chat.say("home", null, { text: "What waits?" });
  const second = p.chat.say("home", null, { text: "What waits?" });
  reply({ thread: T });
  await Promise.all([first, second]);
  assert.equal(p.asked.length, 1);
});

test("a choice for the thread holds for the next message, also before the first is recorded", async () => {
  const p = page();
  p.answer = async () => { throw failure(503, "the hub is lost"); };
  p.chat.change(T, { text: "One", model: "deep", keep: true });
  await p.chat.say(T, T);
  assert.equal(p.chat.row(T), "deep");
  p.write("Two", T);
  await p.chat.say(T, T);
  p.answer = async () => ({ thread: T });
  await p.chat.run();
  assert.deepEqual(p.asked.slice(-2).map(([, m]) => [m.text, m.model]), [["One", "deep"], ["Two", "deep"]]);
});

test("the menu is for System's threads: another seat is asked with no model", async () => {
  const p = page(storage(), { ...rules(), ...thread("q-0000000c", [], { kind: "question", seat: "architect" }) });
  assert.equal(p.chat.row("q-0000000c"), null);
  p.chat.change("q-0000000c", { text: "Why?", model: "deep" });
  await p.chat.say("q-0000000c", "q-0000000c");
  assert.equal("model" in p.asked[0][1], false);
});

test("a model is for one message, or for the thread from now on", async () => {
  const p = page();
  const say = async (to, more) => {
    const where = to ?? "home";
    p.chat.change(where, { text: "x", ...more });
    await p.chat.say(where, to);
    return p.asked.at(-1)[1].model;
  };
  assert.equal(await say(T, { model: "deep" }), "deep");
  assert.equal(await say(T), "quick");
  assert.equal(await say(T, { model: "deep", keep: true }), "deep");
  assert.equal(await say(T), "deep");
  // One that has left the menu is passed over.
  p.docs = rules({ models: { quick: { model: "model-a", accounts: ["a"] } } });
  assert.equal(await say(T), "quick");

  // Unit owner takes the first message's for the thread. The page says the standard one after it.
  const other = "c-0000000b";
  Object.assign(p, { docs: rules(), answer: async () => ({ thread: other }) });
  assert.equal(await say(null, { model: "deep" }), "deep");
  p.docs = { ...rules(), ...thread(other, [], { model: "deep" }) };
  assert.equal(await say(other), "quick");
  // A thread that began elsewhere has what it was started with.
  p.docs = { ...rules(), ...thread("c-0000000c", [], { model: "deep" }) };
  assert.equal(await say("c-0000000c"), "deep");
  // Without a menu none is named.
  p.docs = {};
  assert.equal(await say(T), undefined);
});

test("a text of its own leaves the box as it is, and a link goes along once", async () => {
  const p = page();
  p.write("A draft");
  await p.chat.say("home", null, { text: "How often do we release?" });
  assert.deepEqual([p.asked[0][1].text, p.chat.draft("home").text], ["How often do we release?", "A draft"]);
  p.answer = async () => { throw failure(409, "no"); };
  for (const n of [1, 2]) {
    if (n === 1) p.write("Why?", "new/c-1");
    await p.chat.say("new/c-1", null, { about: "About: c-0000000a" });
    assert.equal(p.asked.at(-1)[1].text, "Why?\n\nAbout: c-0000000a");
  }
});

test("the first screen goes on with the last conversation until that is quiet", () => {
  const docs = {
    ...rules(),
    ...thread("c-1", [owner("m1", 200), answer("m2", 190)]),
    ...thread("c-2", [owner("m1", 100)]),
    ...thread("c-3", [owner("m1", 1)], { state: "closed" }),
    ...thread("c-4", [owner("m1", 1)], { day: "2026-12-23", seat: "operator" }),
    ...thread("c-5", [owner("m1", 1)], { seat: "architect" }),
    ...thread("q-6", [owner("m1", 1)], { kind: "question" }),
    ...thread("c-7", undefined),
  };
  assert.equal(chats.latest(docs, NOW, 4).id, "c-2");
  assert.equal(chats.latest(docs, NOW, 1), null);
  // Without a deputy no thread is known to be System's.
  const { "doc.rules.rules": _, ...others } = docs;
  assert.equal(chats.latest(others, NOW, 4), null);
});

test("the menu says what is free, as the deputy's bridge reads it", () => {
  const free = (all) => chats.menu({ ...rules(), ...accounts(all) }, NOW).rows.map((r) => [r.name, r.free, r.until]);
  assert.deepEqual(free({}), [["quick", true, null], ["deep", true, null]]);
  const spent = { a: shut("model-a", "spent", -90), b: { ...shut("model-a", "stop", -60), models: { ...shut("model-a", "stop", -60).models, ...shut("model-b", "signed-out").models } } };
  assert.deepEqual(free(spent), [["quick", false, NOW + 3_600_000], ["deep", false, null]]);
  // A place that is full is a worker's. One that has ended is over.
  assert.deepEqual(free({ a: shut("model-a", "full"), b: shut("model-b", "spent", 1) }).map(([, f]) => f), [true, true]);
  // No worker gets the model there: what is of the whole login holds all the same.
  assert.deepEqual(free({ b: { cause: "signed-out", models: {} } }).map(([, f]) => f), [true, false]);
  const says = (all, name) => chats.noAccount(chats.menu({ ...rules(), ...accounts(all) }, NOW), name, clock);
  assert.equal(says({ b: shut("model-b", "spent", -90) }, "deep"), "No account for deep is free until 13:30. Free now: quick.");
  assert.match(says(spent, "deep"), /nothing states until when\. No other model is free either/);
  assert.equal(says({}, "deep"), "");
});

test("a message says what it waits for", () => {
  const says = (messages, more = {}, of = {}) => {
    const docs = { ...rules(), ...thread(T, messages, of), ...more };
    return chats.waits(docs, docs[`doc.owner.thread.${T}`], NOW, () => "deep", clock);
  };
  const said = owner("m1", 10);
  const taken = { ...said, taken_by: "deputy", taken_at: stamp(9) };
  const busy = (minutes) => seat({ state: "busy", turn: { started_at: stamp(minutes) } });
  assert.match(says([said]).says, /^It is recorded\. No bridge has taken it since 11:50/);
  assert.match(says([said], busy(20)).says, /works on something else since 11:40/);
  assert.match(says([said], seat({ state: "held", held: { reason: "a restart", queued: 1 } })).says, /System is held: a restart/);
  assert.match(says([said], accounts({ b: shut("model-b", "spent", -90) })).says, /No account for deep is free until 13:30\. Free now: quick\. Send another/);
  assert.equal(says([taken], busy(9)).says, "System works on it since 11:51.");
  assert.match(says([taken]).says, /took it at 11:51\. No answer/);
  const died = says([taken], seat({ activity: { observed_since: stamp(99), last_turn_ended_at: stamp(5) } }));
  assert.deepEqual([died.bad, died.again.body], [true, "Text of m1"]);
  // A turn that said nothing runs once more.
  assert.equal(says([taken], { "doc.state.seat.control.deputy": { state: "busy", turn: { started_at: stamp(4) }, activity: { last_turn_ended_at: stamp(5) } } }).bad, undefined);
  assert.match(says([{ ...said, dropped: "the seat was cleared" }]).says, /Nobody takes it: the seat was cleared/);

  assert.equal(says([taken, answer("m2", 5)]), null);
  // The answer to the one before it is none to one that nobody has taken yet.
  assert.match(says([taken, owner("m2", 6), answer("m3", 5)]).says, /No bridge has taken it since 11:54/);
  // Nor is it once the next turn has taken that one, or died with it.
  const next = owner("m2", 6, { taken_by: "deputy", taken_at: stamp(4) });
  assert.match(says([taken, next, answer("m3", 5)], busy(4)).says, /works on it since 11:56/);
  assert.equal(says([taken, next, answer("m3", 5)], seat({ activity: { last_turn_ended_at: stamp(3) } })).bad, true);
  assert.equal(says([taken, next, answer("m3", 5), answer("m4", 3)]), null);
  // One turn answers all that was there when it began.
  assert.equal(says([taken, owner("m2", 9.5, { taken_by: "deputy", taken_at: stamp(4) }), answer("m3", 5)]), null);
  // Within one second nobody knows which was first, so it waits: the reply before the pickup...
  const tied = owner("m2", 6, { taken_by: "deputy", taken_at: stamp(5) });
  assert.match(says([taken, tied, answer("m3", 5)], busy(5)).says, /works on it since 11:55/);
  assert.equal(says([taken, tied, answer("m3", 5)], seat({ activity: { last_turn_ended_at: stamp(4) } })).bad, true);
  // ...and the message as the turn before it began.
  assert.match(says([taken, owner("m2", 9), answer("m3", 5)]).says, /No bridge has taken it/);
  assert.equal(says([taken, tied, answer("m3", 5), answer("m4", 4)]), null);
  // A pickup in the second of the message is still its own.
  assert.equal(says([owner("m1", 9, { taken_by: "deputy", taken_at: stamp(9) }), answer("m2", 5)]), null);
  // An old thread of another seat does not say who took what.
  assert.equal(says([said, { ...answer("m2", 5), sender: "architect" }], {}, { seat: "architect" }), null);
  assert.equal(says([]), null);
  assert.equal(says([said], {}, { day: "2026-12-23" }), null);
  // What is written there for the record waits for nobody.
  assert.equal(says([owner("m1", 5, { body: "Decision d-1: Weekly." })], {}, { decisions: [{ id: "d-1" }] }), null);
  assert.equal(says([said], {}, { answer: { at: said.at } }), null);
});

test("who speaks: the deputy is System under each of its names", () => {
  const docs = rules({ name: "aide_1" });
  assert.deepEqual(["owner", "aide_1", "deputy", "architect"].map((s) => chats.speaker(docs, s)), ["You", "System", "System", "architect"]);
});

test("a question is known by its mark or by how it begins", () => {
  for (const [text, is] of [
    ["the release cadence?", true], ["How often do we release", true], ["is the mac build green", true],
    ["release cadence", false], ["is", false], ["two weeks yesterday", false], ["", false],
  ]) assert.equal(chats.isQuestion(text), is, text);
});

test("the links in a text are links, and nothing else is", () => {
  const links = (text) => chats.pieces(text).filter((p) => p.to).map((p) => [p.text, p.to]);
  const text = "See demo#12, [the plan](https://a.example/p?q=1#x) and https://a.example/b. In c-0000000a.";
  assert.deepEqual(links(text), [["demo#12", "demo#12"], ["the plan", "https://a.example/p?q=1#x"], ["https://a.example/b", "https://a.example/b"], [T, T]]);
  assert.equal(chats.pieces("See demo#12.").map((p) => p.text).join(""), "See demo#12.");
  assert.deepEqual(links("[x](javascript:alert(1)) #12 a/b#3x c-0000000ab"), []);
  const docs = { "doc.state.task.demo.12": {} };
  const here = "https://console.example/";
  const inside = (to) => chats.inside(to, docs, here);
  assert.deepEqual([T, `doc.owner.thread.${T}`, `${here}#thread/${T}`, "demo#12", "doc.state.task.demo.12"].map(inside), [`#thread/${T}`, `#thread/${T}`, `#thread/${T}`, "#task/demo.12", "#task/demo.12"]);
  assert.deepEqual(["demo#13", "https://a.example/#x", "doc.usage.account.a"].map(inside), [null, null, null]);
});
