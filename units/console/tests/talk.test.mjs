// The chat in a real browser. Run by tests/integration.rs with node, and by hand:
// `node --test tests/talk.test.mjs`. HGL_AI_TEST_PICTURES names a directory for pictures of it.
import assert from "node:assert/strict";
import { existsSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { after, test } from "node:test";
import { browser, open, start } from "./browser.mjs";
import { update, whole } from "./burst.mjs";

// The browser has the zone of this process.
process.env.TZ = "UTC";
const here = import.meta.dirname;
const web = existsSync(join(here, "web")) ? join(here, "web") : join(here, "../web");
const program = browser();
const options = { skip: program ? false : "there is no browser that this run may start" };
const chrome = program && start(program);
after(() => chrome?.close());

const OWNER = { sign_in: true, user: "Owner" };
const [TALK, NEW, DAY, ASKED] = ["c-0000000a", "c-0000000b", "c-0000000d", "q-0000000c"];
const thread = (id, title, messages, more) => ({
  [`doc.owner.thread.${id}`]: { id, kind: "conversation", title, state: "open", seat: "deputy", created_at: "20261223T100000Z", updated_at: "20261223T115000Z", messages, ...more },
});
const said = (id, at, body, more) => ({ id, sender: "owner", via: "page", at, body, ...more });
const answer = (id, at, body, more) => ({ id, sender: "deputy", model: "model-a", at, body, ...more });
const talk = (...more) => thread(TALK, "Which builds wait?", [
  said("m-1", "20261223T114000Z", "Which builds wait, and for what?", { taken_by: "deputy", taken_at: "20261223T114001Z" }),
  answer("m-2", "20261223T114100Z", "One waits, that of demo#1. It is behind a build with more priority.\n\n```\nhgl-ai builder status\n```\n\nThe `state` build goes first.", { links: [{ to: "demo#1", text: "The task" }, { to: "https://forge.example/demo/runs/3", text: "Its build" }] }),
  said("m-3", "20261223T114500Z", "How long will it take?", { taken_by: "deputy", taken_at: "20261223T114501Z" }),
  answer("m-4", "20261223T114600Z", "No record states that. The builder may know once the build runs.", { unknown: true, model: "model-b" }),
  ...more,
]);
const RULES = { "doc.rules.rules": { deputy: { host: "host-a", default: "quick", models: { quick: { model: "model-a", accounts: ["a"] }, deep: { model: "model-b", accounts: ["b"] } } } } };
const SPENT = { "doc.coordinator.accounts": { accounts: { b: { open: false, cause: "spent", models: { "model-b": { open: false, cause: "spent", until: "20261223T140000Z" } } } } } };
const seat = (more) => ({ "doc.state.seat.control.deputy": { role: "deputy", state: "idle", ...more } });
const REST = {
  ...thread(DAY, "The terminal, 23 December 2026", [said("m-1", "20261223T080000Z", "Roll the new version.", { via: "terminal" })], { day: "2026-12-23", seat: "operator" }),
  ...thread(ASKED, "How often do we release?", [], { kind: "question", seat: "architect", question: "How often do we release?", options: [{ label: "a", line: "Every week" }], suggested: "a" }),
};

const LINE = { text: "Short: the decision first, then the reason.", roles: ["deputy", "architect"], thread: TALK, at: "20261223T114500Z" };
const change = (id, at, act, sentence, shows, more) => ({
  id, at, act, sentence, shows, note: "n-1", state: "waiting", request: { kind: "req.rules.set", body: { key: shows.key, value: shows.then } }, ...more,
});
const EIGHT = change("p1", "20261223T114130Z", "rule", "Work on eight tasks at once.", { key: "tasks_in_hand", now: 6, then: 8 });
const CARDS = [
  change("p0", "20261221T100000Z", "rule", "Work on six tasks at once.", { key: "tasks_in_hand", now: 4, then: 6 }, { state: "done", by: "tap", ended_at: "20261221T100100Z" }),
  EIGHT,
  change("p2", "20261223T114700Z", "way", "I shall write the decision first.", { key: "ways.short", now: null, then: LINE }),
];
/** The conversation with these proposals, and with `more` messages. */
const carded = (proposals, ...more) => {
  const [[name, doc]] = Object.entries(talk(...more));
  return { [name]: { ...doc, proposals } };
};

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
  window.main = () => document.getElementById("main").textContent;
  /** To another view, which is drawn once this is over: the page hears of it first. */
  window.go = (to) => new Promise((done) => {
    if (location.hash === to) return done();
    window.addEventListener("hashchange", () => done(), { once: true });
    location.hash = to;
  });
  window.press = (what) => document.querySelector(what).click();
}

/** The page at `address`, with a console that keeps what it is told and answers as `played` says. */
async function shown(t, address = "", { docs = {}, ...settings } = {}) {
  const played = { asked: [], answer: () => [200, { thread: TALK }] };
  const page = await open(chrome, web, {
    session: OWNER, say: (body) => { played.asked.push(body); return played.answer(body); }, find: () => [200, { threads: [], days: [] }], ...settings,
  });
  t.after(page.close);
  const all = whole({ draw_ms: 0, glide_ms: 0, quiet_hours: 4, issue_url: "https://forge.example/{repo}/issues/{n}" });
  played.all = { ...all, docs: { ...all.docs, ...RULES, ...REST, ...docs } };
  page.say(played.all);
  await page.run(helpers);
  const known = settings.session?.sign_in !== false;
  await page.run(async (to, who) => {
    await until(() => document.querySelector("main > *") && (!who || document.getElementById("who").textContent));
    await go(to);
  }, address, known);
  return { page, played };
}

async function write(page, box, text) {
  await page.run((id) => { const e = document.getElementById(id); e.focus(); e.select(); }, box);
  await page.type(text);
}
/** The browser logs each answer of this status, which the test gave. */
const refusals = (page, status) => page.errors.splice(0, Infinity, ...page.errors.filter((e) => !e.includes(`status of ${status}`)));

test("a message from the first screen starts a thread and opens it, and a double tap sends one", options, async (t) => {
  const { page, played } = await shown(t);
  played.answer = () => [200, { thread: NEW }];
  await write(page, "say-home", "What waits for me?");
  await page.run(() => { press('[data-put="home"]'); press('[data-put="home"]'); });
  await page.run((to) => until(() => location.hash === `#thread/${to}`), NEW);
  const [{ id }] = played.asked;
  assert.deepEqual(played.asked, [{ id, text: "What waits for me?", model: "quick" }]);
  page.say(update(thread(NEW, "What waits for me?", [said(id, "20261223T115900Z", "What waits for me?")])));
  await page.run((row) => until(() => document.querySelector(`#messages [data-row="${row}"]`)), id);
  assert.match(await page.run(() => main()), /It is recorded\. No bridge has taken it since 11:59/);
  assert.equal(await page.run(() => document.querySelector("[data-part=unsent]")), null);

  page.say(update(seat({ state: "busy", turn: { started_at: "20261223T115930Z" } }), thread(NEW, "What waits for me?", [said(id, "20261223T115900Z", "What waits for me?", { taken_by: "deputy", taken_at: "20261223T115930Z" })])));
  await page.run(() => until(() => /System works on it since 11:59/.test(main())));
  assert.deepEqual(page.errors, []);
});

test("the first screen goes on with the last conversation, and New starts another", options, async (t) => {
  const { page, played } = await shown(t, "", { docs: talk() });
  await write(page, "say-home", "And tomorrow?");
  assert.match(await page.run(() => document.querySelector('[data-part="goes on"]').textContent), /Goes on with Which builds wait\?.*System/);
  // What is written comes along.
  await page.run(async () => { press('a[href="#new"]'); await until(() => document.querySelector(".chat .title")); });
  assert.equal(await page.run(() => document.getElementById("say-home").value), "And tomorrow?");
  await page.run(async () => { location.hash = ""; await until(() => document.querySelector('[data-part="goes on"]')); });
  await page.run(() => press('[data-put="home"]'));
  await page.run((to) => until(() => location.hash === `#thread/${to}`), TALK);
  assert.equal(played.asked[0].thread, TALK);
});

test("an answer shows its links, its code, its model, and that it does not know", options, async (t) => {
  const { page } = await shown(t, `#thread/${TALK}`, { docs: talk() });
  await page.run(() => until(() => document.getElementById("messages")));
  const [first, second] = await page.run(() => ["m-2", "m-4"].map((row) => {
    const e = document.querySelector(`[data-row="${row}"]`);
    return { who: e.querySelector("small").textContent, links: [...e.querySelectorAll("a")].map((a) => [a.textContent, a.getAttribute("href")]), code: [...e.querySelectorAll("pre, code")].map((c) => c.textContent), badge: e.querySelector(".badge")?.textContent };
  }));
  assert.match(first.who, /^System, model-a, /);
  assert.deepEqual(first.links, [["demo#1", "#task/demo.1"], ["The task", "#task/demo.1"], ["Its build", "https://forge.example/demo/runs/3"]]);
  assert.deepEqual(first.code, ["hgl-ai builder status", "state"]);
  assert.match(second.who, /^System, model-b, /);
  assert.equal(second.badge, "I don't know");
});

test("a proposal's card stands between the messages, and is the one of the first screen", options, async (t) => {
  const { page } = await shown(t, `#thread/${TALK}`, { docs: carded(CARDS) });
  await page.run(() => until(() => document.getElementById("messages")));
  const rows = () => page.run(() => [...document.querySelectorAll("#messages > li")].map((e) => e.dataset.row));
  const [p0, p1, p2] = CARDS.map((p) => `${TALK}/${p.id}`);
  assert.deepEqual(await rows(), [p0, "m-1", "m-2", p1, "m-3", "m-4", p2]);
  // Without the time that counts.
  const card = (row) => page.run((r) => {
    const e = document.querySelector(`li[data-row="${r}"] > article, article[data-row="${r}"]`)?.cloneNode(true);
    e?.querySelector(".tags small").remove();
    return e?.innerHTML ?? null;
  }, row);
  const there = [await card(p1), await card(p2)];
  assert.match(there[0], /Do it.*Leave it/);
  // An old one stays in its thread, without a button.
  assert.doesNotMatch(await card(p0), /<button/);
  await page.run(async () => { await go("#"); await until(() => document.getElementById("status")); });
  assert.deepEqual([await card(p1), await card(p2), await card(p0)], [...there, null]);
  assert.deepEqual(page.errors, []);
});

test("a card is tapped in its thread, and an answer comes below it with the pointer on it", options, async (t) => {
  const { page } = await shown(t, `#thread/${TALK}`, { docs: carded([EIGHT]) });
  await page.run(() => until(() => document.querySelector('[data-tap="accept"]')));
  const [x, y] = await page.run(() => {
    window.card = document.querySelector("#messages article");
    card.scrollIntoView({ block: "center", behavior: "instant" });
    const { left, top, width, height } = card.getBoundingClientRect();
    return [left + width / 2, top + height / 2];
  });
  await page.pointer(x, y);
  await page.run(() => press('[data-tap="accept"]'));
  await page.run(() => until(() => card.textContent.includes("Your tap is recorded")));
  assert.deepEqual(page.taps, [{ path: `/api/threads/${TALK}/proposals/p1/accept`, said: { seen: { sentence: EIGHT.sentence, shows: EIGHT.shows } } }]);
  const done = { ...EIGHT, state: "done", by: "tap", ended_at: "20261223T115900Z" };
  page.say(update(carded([done])));
  await page.run(() => until(() => card.textContent.includes("Done after your tap")));
  page.say(update(carded([done], answer("m-5", "20261223T115930Z", "It is eight now."))));
  await page.run(() => until(() => document.querySelector('#messages [data-row="m-5"]')));
  assert.deepEqual(await page.run((...on) => [card.isConnected, card.contains(document.elementFromPoint(...on)), card.querySelector("button").textContent], x, y), [true, true, "Take it back"]);
});

test("the card of a way of working shows the line as the page How you work does", options, async (t) => {
  const rules = { "doc.rules.rules": { ...RULES["doc.rules.rules"], ways: { short: LINE } } };
  const { page } = await shown(t, `#thread/${TALK}`, { docs: { ...rules, ...carded(CARDS) } });
  await page.run(() => until(() => document.querySelector("#messages .shows h3")));
  const line = (of) => page.run((where) => ["h3", "h3 + p"].map((e) => document.querySelector(`${where} ${e}`).outerHTML), of);
  const inThread = await line("#messages .shows dd:last-child");
  assert.match(inThread.join(), /Short: the decision first.*For deputy and architect\. .*Which builds wait\?/);
  await page.run(async () => { await go("#ways"); await until(() => document.querySelector('[data-row="short"]')); });
  assert.deepEqual(await line('[data-row="short"]'), inThread);
});

test("a lost hub and a page that is loaded again lose nothing, and the message is one", options, async (t) => {
  const { page, played } = await shown(t, `#thread/${TALK}`, { docs: talk() });
  await page.run(() => until(() => document.getElementById("say-c-0000000a")));
  played.answer = () => [503, { error: "It is not known whether your message was recorded: the hub is lost" }];
  await write(page, "say-c-0000000a", "Keep this");
  await page.run(() => press("[data-put]"));
  await page.run(() => until(() => document.querySelector("[data-unsend]")));
  assert.match(await page.run(() => document.querySelector("[data-part=unsent]").textContent), /not recorded yet.*Keep this.*the hub is lost/);
  await write(page, "say-c-0000000a", "And this draft");
  const lost = { ...played.all.status, lost: "20261223T120000Z" };
  page.say({ ...update(), status: lost });
  await page.run(() => until(() => document.querySelectorAll("#alerts p").length === 1));
  const before = played.asked.length;
  played.answer = () => [200, { thread: TALK }];
  page.say({ ...update(), status: played.all.status });
  await page.run(() => until(() => !document.querySelector("[data-part=unsent]")));
  assert.deepEqual([played.asked.length, new Set(played.asked.map((m) => m.id)).size], [before + 1, 1]);
  assert.equal(await page.run(() => document.getElementById("say-c-0000000a").value), "And this draft");
  assert.match(await page.run(() => Object.values(sessionStorage).join()), /And this draft/);
  refusals(page, 503);
});

test("what an earlier page left goes out once, and its draft is in the box", options, async (t) => {
  const first = () => {
    const keep = (name, value, where = localStorage) => where.setItem(`hgl_v3_chat console:Owner ${name}`, JSON.stringify(value));
    const id = `say-${"0".repeat(31)}1`;
    keep(`out ${id}`, { id, to: null, where: "home", from: "", at: 1, n: 1, text: "Was I heard?", model: "quick", stands: "quick", own: true, keep: false });
    keep("draft home", { text: "Half a sen", model: null, keep: false }, sessionStorage);
  };
  const { page, played } = await shown(t, "", { first });
  await page.run(() => until(() => document.getElementById("say-home") && !document.querySelector("[data-part=unsent]")));
  assert.deepEqual([...new Set(played.asked.map((m) => m.id))], [`say-${"0".repeat(31)}1`]);
  assert.deepEqual(await page.run(() => [document.getElementById("say-home").value, location.hash]), ["Half a sen", ""]);
});

test("a refused message is in the box again, with the reason", options, async (t) => {
  const { page, played } = await shown(t);
  played.answer = () => [409, { error: "It was refused: too long to deliver" }];
  await write(page, "say-home", "Too much");
  await page.run(() => press('[data-put="home"]'));
  await page.run(() => until(() => document.querySelector(".say .failed")));
  assert.deepEqual(await page.run(() => [document.getElementById("say-home").value, document.querySelector(".say .failed").textContent, document.querySelector("[data-part=unsent]")]), ["Too much", "▲ It was refused: too long to deliver", null]);
  refusals(page, 409);
});

test("the menu picks for one message or for the thread, and says what is not free", options, async (t) => {
  const { page, played } = await shown(t, `#thread/${TALK}`, { docs: { ...talk(), ...SPENT } });
  await page.run(() => until(() => document.getElementById("say-c-0000000a")));
  const on = () => page.run(() => document.querySelector(".say summary").textContent);
  assert.equal(await on(), "Answered by quick");
  const send = async (deep, keep) => {
    await write(page, "say-c-0000000a", "Again");
    if (deep) await page.run(() => press("#model-c-0000000a-deep"));
    if (keep) await page.run(() => press("#keep-c-0000000a"));
    const says = await page.run(() => document.querySelector(".say").textContent);
    const n = played.asked.length;
    await page.run(async () => { press("[data-put]"); await until(() => !document.querySelector("[data-part=unsent]")); });
    assert.equal(played.asked.length, n + 1);
    return [played.asked.at(-1).model, says.includes("No account for deep is free until 14:00. Free now: quick.")];
  };
  assert.deepEqual(await send(true, false), ["deep", true]);
  assert.equal(await on(), "Answered by quick");
  assert.deepEqual(await send(false, false), ["quick", false]);
  assert.deepEqual(await send(true, true), ["deep", true]);
  assert.equal(await on(), "Answered by deep");
  assert.deepEqual(await send(false, false), ["deep", true]);
});

test("the chat stands first in the search for a question, and for what was not found", options, async (t) => {
  const { page, played } = await shown(t, "#threads");
  const look = async (text) => {
    await write(page, "box", text);
    await page.run(async () => { press("#find .box button"); await until(() => document.querySelector(".busy")?.textContent === ""); });
    return page.run(() => document.querySelector('[data-part="ask"]')?.textContent ?? null);
  };
  assert.match(await look("which builds waited yesterday?"), /Ask the chat: which builds waited yesterday\?/);
  assert.match(await look("cadence"), /Ask the chat: cadence/);
  // Two taps on the one button.
  await page.run(() => { const ask = document.querySelector("[data-ask]"); ask.click(); ask.click(); });
  await page.run((to) => until(() => location.hash === `#thread/${to}`), TALK);
  assert.deepEqual(played.asked.map((m) => [m.text, m.thread]), [["cadence", undefined]]);
});

test("a question takes a message back, and a record of the terminal has no box", options, async (t) => {
  const { page, played } = await shown(t, `#thread/${ASKED}`);
  await page.run(() => until(() => document.getElementById("say-q-0000000c")));
  played.answer = () => [200, { thread: ASKED }];
  // The menu is System's, and an architect answers here.
  assert.equal(await page.run(() => document.querySelector(".say details")), null);
  await write(page, "say-q-0000000c", "What does a week cost?");
  await page.run(async () => { press("[data-put]"); await until(() => !document.querySelector("[data-part=unsent]")); });
  assert.deepEqual([played.asked[0].thread, played.asked[0].model], [ASKED, undefined]);

  await page.run(async (to) => { location.hash = `#thread/${to}`; await until(() => document.querySelector('a[href^="#new/"]')); }, DAY);
  assert.equal(await page.run(() => document.querySelectorAll("main textarea").length), 0);
  await page.run(async () => { press('a[href^="#new/"]'); await until(() => document.querySelector("textarea")); });
  await write(page, "say-new-c-0000000d", "Did that work?");
  played.answer = () => [200, { thread: NEW }];
  await page.run(() => press("[data-put]"));
  await page.run((to) => until(() => location.hash === `#thread/${to}`), NEW);
  const { text, thread: to } = played.asked[1];
  assert.equal(to, undefined);
  assert.match(text, /^Did that work\?\n\nAbout: The terminal, 23 December 2026, http:\/\/127\.0\.0\.1:\d+\/#thread\/c-0000000d$/);
});

test("Ask again has the whole message in the box, and not the shortened one", options, async (t) => {
  const short = said("m-5", "20261223T115000Z", "A long story [cut]", { dropped: "the seat was cleared" });
  const docs = talk(short);
  docs[`doc.owner.thread.${TALK}`].cut = true;
  let lost = true;
  const find = (body) => (lost ? [503, { error: "The hub did not take it" }]
    : [200, { thread: body.thread, messages: [{ ...short, body: "A long story to its end" }], older: 4, newer: 0 }]);
  const { page } = await shown(t, `#thread/${TALK}`, { docs, find });
  await page.run(() => until(() => document.querySelector("[data-retry]") && document.querySelector("[data-ask-again]")));
  await page.run(async () => { press("[data-ask-again]"); await until(() => document.querySelector(".say .failed")); });
  assert.deepEqual(await page.run(() => [document.querySelector(".say .failed").textContent.includes("cannot be read whole"), document.querySelector("textarea").value]), [true, ""]);
  lost = false;
  await page.run(async () => { press("[data-ask-again]"); await until(() => document.querySelector("textarea").value); });
  assert.equal(await page.run(() => document.querySelector("textarea").value), "A long story to its end");
  refusals(page, 503);
});

test("Ask again does not take a shortened message from what was read on", options, async (t) => {
  const messages = Array.from({ length: 4 }, (_, i) => said(`m-${i + 1}`, "20261223T114000Z", `Text ${i + 1}`));
  const docs = talk();
  const name = `doc.owner.thread.${TALK}`;
  docs[name] = { ...docs[name], cut: true, older: 2, messages: messages.slice(2) };
  const asked = [];
  let whole = messages;
  const find = (body) => {
    asked.push(body);
    const from = body.after === 0 ? 0 : 2;
    return [200, { thread: TALK, messages: whole.slice(from), older: from, newer: 0 }];
  };
  const { page } = await shown(t, `#thread/${TALK}`, { docs, find });
  await page.run(() => until(() => document.querySelector('#messages [data-row="m-4"]') && document.querySelector('[data-read="older"]:not(:disabled)')));
  // A long message comes, shortened, and then the older ones are read.
  const long = said("m-5", "20261223T115000Z", "A long story", { dropped: "the seat was cleared" });
  whole = [...messages, { ...long, body: "A long story to its end" }];
  page.say(update({ [name]: { ...docs[name], messages: [...messages.slice(2), long] } }));
  await page.run(() => until(() => document.querySelector('#messages [data-row="m-5"]')));
  await page.run(async () => { press('[data-read="older"]'); await until(() => document.querySelector('#messages [data-row="m-1"]')); });
  const before = asked.length;
  await page.run(async () => { press("[data-ask-again]"); await until(() => document.querySelector("textarea").value); });
  assert.equal(await page.run(() => document.querySelector("textarea").value), "A long story to its end");
  assert.deepEqual(asked.slice(before), [{ thread: TALK, message: "m-5" }]);
});

test("a reader without a sign-in reads all and has nothing to send with", options, async (t) => {
  for (const session of [{ sign_in: true }, { sign_in: false }]) {
    const { page, played } = await shown(t, "", { session, docs: talk() });
    for (const address of ["", "#new", `#thread/${TALK}`, `#thread/${ASKED}`]) {
      await page.run((to) => go(to), address);
      assert.deepEqual(await page.run(() => [document.querySelectorAll("main textarea").length, document.querySelectorAll("[data-put]").length]), [0, 0], address);
    }
    assert.deepEqual(played.asked, []);
  }
});

test("pictures, light, dark and on a phone", { skip: options.skip || (process.env.HGL_AI_TEST_PICTURES ? false : "HGL_AI_TEST_PICTURES is not set") }, async (t) => {
  const looks = { light: {}, dark: { media: [{ name: "prefers-color-scheme", value: "dark" }] }, phone: { width: 390, height: 844 } };
  for (const [look, settings] of Object.entries(looks)) {
    const { page, played } = await shown(t, "", { docs: { ...talk(), ...SPENT }, ...settings });
    const picture = async (name) => {
      const { data } = await page.call("Page.captureScreenshot", { format: "png" });
      writeFileSync(join(process.env.HGL_AI_TEST_PICTURES, `${name}-${look}.png`), Buffer.from(data, "base64"));
      // Nothing is wider than the window.
      assert.ok(await page.run(() => document.documentElement.scrollWidth <= innerWidth), `${name} ${look}`);
    };
    await write(page, "say-home", "Which of them can wait until tomorrow?");
    await picture("chat-first-screen");
    await page.run(async (to) => { location.hash = `#thread/${to}`; await until(() => document.getElementById("say-c-0000000a")); }, TALK);
    await page.run(() => { press(".say summary"); press("#model-c-0000000a-deep"); });
    played.answer = () => [503, { error: "It is not known whether your message was recorded: the hub is lost" }];
    await write(page, "say-c-0000000a", "And the one after it?");
    await page.run(async () => { press("[data-put]"); await until(() => document.querySelector("[data-unsend]")); });
    await page.run(() => document.querySelector(".say").scrollIntoView({ block: "end" }));
    await picture("chat-thread");
    refusals(page, 503);
    page.say(update(carded(CARDS)));
    await page.run(async () => { await until(() => document.querySelectorAll("#messages article").length === 3); });
    for (const [name, n] of [["chat-card", 1], ["chat-card-way", 2]]) {
      await page.run((i) => document.querySelectorAll("#messages article")[i].scrollIntoView({ block: "center", behavior: "instant" }), n);
      await picture(name);
    }
  }
});
