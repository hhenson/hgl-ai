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

/** A page on that storage. `answer` is the console: it gives what it says, or throws. */
function page(store = storage(), docs = rules()) {
  const p = { store, docs, user: { id: "console:a" }, asked: [], went: [], answer: async () => ({ thread: T }), n: 0 };
  p.chat = chats.chatting({
    storage: () => store, signedIn: () => p.user, docs: () => p.docs, now: () => NOW, draw: () => {},
    send: (path, said) => { p.asked.push([path, said]); return p.answer(said); },
    went: (m, to) => p.went.push([m.id, to]),
    fresh: () => { p.n += 1; return `${store.kept.size}${p.n}`.padStart(32, "0"); },
  });
  p.write = (text, where = "home") => p.chat.change(where, { text });
  return p;
}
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
  assert.deepEqual([p.store.kept.size, texts(p), p.chat.draft(T).text], [0, [], ""]);
  // Theirs does not wait for the reply to the first one's, which is nothing to them.
  p.write("Theirs");
  const theirs = p.chat.say("home", null);
  reply({ thread: T });
  await theirs;
  assert.deepEqual([p.asked[1][1].text, p.went.length], ["Theirs", 1]);
  void sent;
  p.write("More");
  p.chat.clear();
  assert.equal(p.store.kept.size, 0);
});

test("a browser that keeps nothing has it in memory", async () => {
  const p = page({ kept: new Map(), getItem() { throw new Error("no"); }, setItem() { throw new Error("no"); }, removeItem() { throw new Error("no"); }, get length() { throw new Error("no"); } });
  p.write("Still here");
  assert.equal(p.chat.draft("home").text, "Still here");
  p.answer = async () => { throw failure(503, "The hub is lost"); };
  await p.chat.say("home", null);
  assert.deepEqual(texts(p), ["Still here"]);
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
  assert.equal(chats.latest({}, NOW, 4), null);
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
  assert.deepEqual([died.bad, died.again], [true, "Text of m1"]);
  // A turn that said nothing runs once more.
  assert.equal(says([taken], { "doc.state.seat.control.deputy": { state: "busy", turn: { started_at: stamp(4) }, activity: { last_turn_ended_at: stamp(5) } } }).bad, undefined);
  assert.match(says([{ ...said, dropped: "the seat was cleared" }]).says, /Nobody takes it: the seat was cleared/);

  assert.equal(says([taken, answer("m2", 5)]), null);
  // The answer to the one before it is none to one that nobody has taken yet.
  assert.match(says([taken, owner("m2", 6), answer("m3", 5)]).says, /No bridge has taken it since 11:54/);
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
