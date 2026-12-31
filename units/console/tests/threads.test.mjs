// The list of threads and one thread, in a real browser. Run by tests/integration.rs with node,
// and by hand: `node --test tests/threads.test.mjs`. HGL_AI_TEST_PICTURES names a directory for
// pictures of them.
import assert from "node:assert/strict";
import { existsSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { after, test } from "node:test";
import { browser, open, start } from "./browser.mjs";
import { update, whole } from "./burst.mjs";
import { ASKED, LONG, OTHER, RULE, docs, owner } from "./threads.mjs";

// The browser has the zone of this process.
process.env.TZ = "UTC";
const here = import.meta.dirname;
const web = existsSync(join(here, "web")) ? join(here, "web") : join(here, "../web");
const program = browser();
const options = { skip: program ? false : "there is no browser that this run may start" };
const chrome = program && start(program);
after(() => chrome?.close());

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
  window.all = (what) => [...document.querySelectorAll(what)];
  window.texts = (what) => all(what).map((e) => e.textContent);
  window.press = (what) => document.querySelector(what).click();
  window.idle = () => document.querySelector(".busy")?.textContent === "";
}

/** The page at `address`, with the invented threads and unit owner played by the test. */
async function shown(t, address, settings = {}, initial = docs) {
  const played = owner();
  const page = await open(chrome, web, { find: played.find, ...settings });
  t.after(page.close);
  const all = whole({ draw_ms: 0, glide_ms: 0, pr_url: "https://forge.example/{repo}/pulls/{n}", issue_url: "https://forge.example/{repo}/issues/{n}" });
  page.say({ ...all, docs: { ...all.docs, ...initial } });
  await page.run(helpers);
  await page.run(async (to) => {
    await until(() => document.querySelector("main > *"));
    location.hash = to;
  }, address);
  return { page, played };
}

test("only opening a thread reads its words, and a new summary refreshes them", options, async (t) => {
  const key = `doc.owner.thread.${OTHER}`;
  const requests = [];
  let full = { ...docs[key], seq: 1 };
  const brief = () => ({ ...full, messages: full.messages.map(({ body, ...rest }) => rest) });
  const { page } = await shown(t, "#threads", { thread(id) { requests.push(id); return full; } }, { ...docs, [key]: brief() });
  await page.run(() => until(() => all(".day").length));
  assert.deepEqual(requests, []);
  await page.run(async (id) => {
    location.hash = "#thread/" + id;
    await until(() => texts("#messages").join("").includes("Which builds"));
  }, OTHER);
  full = { ...full, seq: 2, messages: [...full.messages, { ...full.messages[0], id: "m-2", body: "A new reply" }] };
  page.say(update({ [key]: brief() }));
  await page.run(() => until(() => texts("#messages").join("").includes("A new reply")));
  assert.deepEqual(requests, [OTHER, OTHER]);
  assert.deepEqual(page.errors, []);
});

/** The list, once it has so many `days`. A low window has not the end of it, and so three. */
async function listed(t, settings, days = 4) {
  const both = await shown(t, "#threads", settings);
  await both.page.run((n) => until(() => idle() && all(".day").length >= n), days);
  return both;
}

/** Write `text` in the box and send it. */
async function find(page, text) {
  await page.run(() => { const box = document.getElementById("box"); box.focus(); box.select(); });
  await page.type(text);
  await page.run(async () => { press("#find .box button"); await until(idle); });
}

test("the list has every thread by day, with the lines of the day and one row for the landings", options, async (t) => {
  const { page, played } = await listed(t);
  // The end of the list was in the window, so the next part was read too.
  assert.deepEqual(played.asked, [{}, { after: "n-1" }]);
  assert.deepEqual((await page.run(() => texts(".day > h3"))).slice(0, 2), ["Today", "Yesterday"]);
  assert.deepEqual(await page.run(() => all(".day > .rows > li").map((e) => (e.querySelector("details") ?? e.querySelector("div > :first-child")).firstChild.textContent)), [
    "The release cadence", "Rule: ", "3 landings", "Which builds go first at night?", "Deploy: ", "How often do we release?",
  ]);
  assert.equal(await page.run(() => document.querySelector("details .rows").checkVisibility()), false);
  await page.run(() => press(".day summary"));
  assert.equal(await page.run(() => document.querySelector("details .rows").checkVisibility()), true);
  assert.deepEqual(page.errors, []);
});

test("a time in the box becomes a filter that can be removed, and the filters combine", options, async (t) => {
  const { page, played } = await listed(t);
  await find(page, "two weeks yesterday");
  const day = { from: "20261222T000000Z", to: "20261223T000000Z" };
  assert.deepEqual(played.asked.at(-1), { words: "two weeks", ...day });
  assert.equal(await page.run(() => document.getElementById("box").value), "two weeks");
  assert.deepEqual(await page.run(() => texts("mark")), ["two weeks"]);
  await page.run(async () => { press('[data-filter="projects"][value="demo"]'); await until(idle); });
  assert.deepEqual(played.asked.at(-1), { words: "two weeks", ...day, projects: ["demo"] });
  assert.equal(await page.run(() => all(".chips button").length), 2);
  await page.run(async () => { press('[data-drop="time"]'); await until(idle); });
  await page.run(async () => { press('[data-drop="project demo"]'); await until(idle); });
  assert.deepEqual(played.asked.at(-1), { words: "two weeks" });
  assert.equal(await page.run(() => document.querySelector('[data-filter="projects"][value="demo"]').checked), false);

  await find(page, "nothing");
  assert.equal(await page.run(() => document.querySelector(".empty").textContent), "Nothing was found. Searched for: the words nothing.");
  assert.deepEqual(page.errors, []);
});

test("a tap on a line of the day shows the list around it", options, async (t) => {
  const { page, played } = await listed(t);
  await page.run(async () => { press("[data-around]"); await until(() => idle() && document.querySelector(".on")); });
  assert.deepEqual(played.asked.at(-1), { around: RULE.at });
  assert.match(await page.run(() => document.querySelector(".on").textContent), /every two weeks/);
});

test("a decision that was replaced leads to the newer one", options, async (t) => {
  const { page } = await listed(t);
  await page.run(async () => { press('[data-filter="decided"]'); await until(idle); });
  assert.deepEqual(await page.run(() => texts(".day > .rows > li > div > a")), ["Release every two weeks.", "Release every week."]);
  assert.deepEqual(await page.run(() => all(".warn a").map((e) => [e.textContent, e.getAttribute("href")])), [["Release every two weeks.", `#thread/${LONG}/m-29`]]);
});

test("a lost hub is said, and the list stays", options, async (t) => {
  const { page, played } = await listed(t);
  const before = await page.run(() => texts(".day"));
  played.lost = true;
  await find(page, "cadence");
  assert.match(await page.run(() => document.querySelector(".failed").textContent), /it is lost.*still the list of the search before/);
  assert.deepEqual(await page.run(() => texts(".day")), before);
  played.lost = false;
  await page.run(async () => { press("[data-again]"); await until(idle); });
  assert.deepEqual(await page.run(() => [texts(".failed"), texts("mark")]), [[], ["cadence"]]);
});

test("a hit opens its thread there, and older messages come as the reader goes back", options, async (t) => {
  const { page, played } = await listed(t, { height: 500 }, 3);
  await find(page, "two weeks");
  await page.run(async () => { press(".hits a"); await until(() => document.querySelector(".goal")); });
  assert.deepEqual(played.asked.at(-1), { thread: LONG, message: "m-12" });
  const { top, bottom } = await page.run(() => { const box = document.querySelector(".goal").getBoundingClientRect(); return { top: box.top, bottom: box.bottom }; });
  assert.ok(top >= 0 && bottom <= 500, `the message is from ${top} to ${bottom}`);

  const place = () => page.run(() => document.querySelector('[data-row="m-07"]').getBoundingClientRect().top);
  await page.run(() => document.querySelector('[data-read="older"]').scrollIntoView());
  const was = await place();
  await page.run(() => until(() => document.querySelector('[data-row="m-02"]')));
  assert.deepEqual(played.asked.at(-1), { thread: LONG, message: "m-07", after: 0 });
  assert.ok(Math.abs(await place() - was) <= 1, "what he reads stays where it is");
  await page.run(async () => { press('[data-read="newer"]'); await until(() => document.querySelector('[data-row="m-30"]')); });
  assert.equal(await page.run(() => new Set(all("#messages > li").map((e) => e.dataset.row)).size), await page.run(() => all("#messages > li").length));

  // Back in the list it is the same one, not read anew.
  const asked = played.asked.length;
  await page.run(async () => { location.hash = "#threads"; await until(() => document.querySelector(".hits")); });
  assert.equal(played.asked.length, asked);
  assert.deepEqual(page.errors, []);
});

test("a thread that could not be read is asked for again, by the button and when it is opened again", options, async (t) => {
  const { page, played } = await listed(t);
  await find(page, "two weeks");
  const failed = () => page.run(() => until(() => document.querySelector("[data-retry]")));
  const count = () => played.asked.filter((body) => body.message === "m-12").length;
  played.lost = true;
  await page.run(() => press(".hits a"));
  await failed();
  assert.equal(count(), 1);
  await page.run(async () => { location.hash = "#threads"; await until(() => document.querySelector(".hits")); });
  await page.run(async () => { press(".hits a"); await until(() => document.querySelector("#messages")); });
  await failed();
  assert.equal(count(), 2);
  played.lost = false;
  await page.run(async () => { press("[data-retry]"); await until(() => document.querySelector(".goal")); });
  assert.equal(count(), 3);

  // One whose document is not there either: that it does not exist is not known.
  played.lost = true;
  await page.run(async () => { location.hash = "#thread/c-0000000f/m-1"; await until(() => document.querySelector(".empty")); });
  await failed();
  assert.equal(await page.run(() => document.querySelector(".empty").textContent), "The thread could not be read.");
});

test("a thread opens from its document alone, and says when another is changed", options, async (t) => {
  const { page, played } = await shown(t, `#thread/${ASKED}`);
  await page.run(() => until(() => document.getElementById("messages")));
  assert.deepEqual([played.asked, await page.run(() => texts("#messages p"))], [[], ["Every week"]]);
  await page.run(async () => { location.hash = "#threads"; await until(() => document.querySelector(".day") && idle()); });
  assert.equal(await page.run(() => document.querySelector('[data-part="new"]')), null);
  const name = `doc.owner.thread.${OTHER}`;
  page.say(update({ [name]: { ...docs[name], updated_at: "20261223T115959Z" } }));
  await page.run(() => until(() => document.querySelector('[data-part="new"]')));
});

test("pictures, light, dark and on a phone", { skip: options.skip || (process.env.HGL_AI_TEST_PICTURES ? false : "HGL_AI_TEST_PICTURES is not set") }, async (t) => {
  const looks = { light: {}, dark: { media: [{ name: "prefers-color-scheme", value: "dark" }] }, phone: { width: 390, height: 844 } };
  for (const [look, settings] of Object.entries(looks)) {
    const { page } = await listed(t, settings, 3);
    const picture = async (name) => {
      const { data } = await page.call("Page.captureScreenshot", { format: "png" });
      writeFileSync(join(process.env.HGL_AI_TEST_PICTURES, `${name}-${look}.png`), Buffer.from(data, "base64"));
    };
    await picture("threads");
    await find(page, "two weeks last week");
    await picture("search");
    await page.run(async () => { press(".hits a"); await until(() => document.querySelector(".goal")); });
    await picture("thread");
    // Nothing is wider than the window.
    assert.ok(await page.run(() => document.documentElement.scrollWidth <= innerWidth), look);
  }
});

test("a failed first history read still follows a one-message thread window through retry", options, async (t) => {
  const key = "doc.owner.thread." + LONG;
  const one = (n) => ({ ...docs[key], seq: n, older: n - 1, messages: [docs[key].messages.find((m) => m.id === `m-${n}`)] });
  const full = one(30);
  const { page, played } = await shown(t, "#thread/" + LONG, { thread: () => full }, { [key]: one(29) });
  played.lost = true;
  await page.run(async () => {
    await until(() => document.querySelector('[data-read="older"]'));
    press('[data-read="older"]');
    await until(() => document.querySelector("[data-retry]"));
  });
  page.say(update({ [key]: { ...full, messages: full.messages.map(({ body, ...m }) => m) } }));
  await page.run(() => until(() => document.querySelector('[data-row="m-30"]')));
  played.lost = false;
  await page.run(async () => {
    press("[data-retry]");
    await until(() => document.querySelector('[data-row="m-24"]'));
  });
  assert.deepEqual(await page.run(() => all("#messages > li").map((e) => e.dataset.row)),
    ["m-24", "m-25", "m-26", "m-27", "m-28", "m-29", "m-30"]);
});

test("older messages keep their anchor when a new summary arrives before the reply", options, async (t) => {
  const key = "doc.owner.thread." + LONG;
  const full = { ...docs[key], seq: 2, messages: [...docs[key].messages, { ...docs[key].messages.at(-1), id: "m-31" }] };
  const { page } = await shown(t, "#thread/" + LONG, { thread: () => full });
  await page.run(async () => {
    await until(() => document.querySelector('[data-read="older"]'));
    const read = window.fetch;
    window.fetch = (url, ...args) => new Promise((resolve) => {
      const resume = () => resolve(read(url, ...args));
      if (url === "api/find") window.historyReply = resume;
      else if (url.startsWith("api/threads/")) window.wordsReply = resume;
      else resume();
    });
    press('[data-read="older"]');
  });
  page.say(update({ [key]: { ...full, messages: full.messages.map(({ body, ...m }) => m) } }));
  await page.run(async () => {
    await until(() => window.wordsReply);
    window.historyReply();
    await until(() => document.querySelector('[data-row="m-16"]'));
    window.wordsReply();
    await until(() => document.querySelector('[data-row="m-31"]'));
  });
  assert.equal(await page.run(() => all("#messages > li").length), 16);
  assert.deepEqual(page.errors, []);
});

test("a failed outcome read can be retried while the question stays collapsed", options, async (t) => {
  const key = "doc.owner.thread." + ASKED;
  const message = { ...docs[key].messages[0], outcome: true };
  const full = { ...docs[key], seq: 2, messages: [message] };
  let calls = 0;
  const { page } = await shown(t, "#questions", { thread: () => ++calls === 1 ? { ...full, seq: 1 } : full },
    { [key]: { ...full, messages: [{ ...message, body: undefined }] } });
  await page.run(async () => {
    await until(() => document.querySelector("[data-words]")?.checkVisibility());
    press("[data-words]");
    await until(() => document.querySelector(".ask .became")?.textContent.includes("Every week"));
  });
  assert.equal(calls, 2);
  assert.equal(await page.run(() => document.querySelector(".ask details").open), false);
  assert.deepEqual(page.errors, []);
});
