// The search of the threads: a time in words, the request, which answer counts, the rows by day
// and the messages of one thread. Run by tests/integration.rs with node.
import assert from "node:assert/strict";
import { test } from "node:test";

// A zone with a change of the hour, whose day begins an hour before the hub's.
process.env.TZ = "Europe/Berlin";
const find = await import("./find.js");

/** A time of the reader's clock. */
const at = (...parts) => new Date(...parts).getTime();
const stamp = (ms) => `${new Date(ms).toISOString().slice(0, 19).replaceAll(/[-:]/g, "")}Z`;
const NOW = at(2026, 11, 23, 13); // a Wednesday
const clock = (s) => s;

/** The words and the first and the last day of what was written. */
function read(text, now = NOW) {
  const { words, from, to } = find.parse(text, now);
  const day = (ms) => { const d = new Date(ms); return `${d.getFullYear()}-${d.getMonth() + 1}-${d.getDate()}`; };
  if (from === null) return [words];
  assert.equal(new Date(from).getHours() + new Date(to).getHours(), 0, "whole days");
  return [words, day(from), day(to - 1)];
}

test("a time in words becomes dates, and all else stays words", () => {
  for (const [text, ...means] of [
    ["today", "", "2026-12-23", "2026-12-23"],
    ["Yesterday", "", "2026-12-22", "2026-12-22"],
    ["cadence yesterday demo", "cadence demo", "2026-12-22", "2026-12-22"],
    ["last week", "", "2026-12-14", "2026-12-20"],
    ["this  week", "", "2026-12-21", "2026-12-27"],
    ["last month", "", "2026-11-1", "2026-11-30"],
    ["last year", "", "2025-1-1", "2025-12-31"],
    ["22 Dec", "", "2026-12-22", "2026-12-22"],
    ["on December 22nd", "", "2026-12-22", "2026-12-22"],
    ["22 Dec 2025", "", "2025-12-22", "2025-12-22"],
    ["2026-12-01 release", "release", "2026-12-1", "2026-12-1"],
    // Never in the future: it is that of the year before.
    ["24 Dec", "", "2025-12-24", "2025-12-24"],
    ["29 Feb", "", "2024-2-29", "2024-2-29"],
    ["in November", "", "2026-11-1", "2026-11-30"],
    ["Dec 2025", "", "2025-12-1", "2025-12-31"],
    ["monday", "", "2026-12-21", "2026-12-21"],
    ["wednesday", "", "2026-12-23", "2026-12-23"],
    ["last wednesday", "", "2026-12-16", "2026-12-16"],
    ["3 days ago", "", "2026-12-20", "2026-12-20"],
    ["last 7 days", "", "2026-12-17", "2026-12-23"],
    // The first one in the text, and of two that begin together the longer.
    ["yesterday 22 Dec", "22 Dec", "2026-12-22", "2026-12-22"],
    ["today or 2026-12-01", "or 2026-12-01", "2026-12-23", "2026-12-23"],
    ["31 Feb or 1 Dec", "31 Feb or", "2026-12-1", "2026-12-1"],
    // No time.
    ["31 Feb", "31 Feb"],
    ["it may land", "it may land"],
    ["todays yesterday-build", "todays yesterday-build"],
    ['"last week" cadence', '"last week" cadence'],
    ['"not closed yesterday', '"not closed yesterday'],
    ["  two   words ", "two   words"],
    ["", ""],
  ]) assert.deepEqual(read(text), means, text);
  assert.deepEqual(read('"last week" yesterday'), ['"last week"', "2026-12-22", "2026-12-22"]);
});

test("a time in words at the change of a day, of a year and of the hour", () => {
  const [before, after] = [at(2026, 11, 31, 23, 59, 59), at(2027, 0, 1, 0, 0, 0)];
  const both = (text) => [read(text, before).slice(1), read(text, after).slice(1)];
  assert.deepEqual(both("today"), [["2026-12-31", "2026-12-31"], ["2027-1-1", "2027-1-1"]]);
  assert.deepEqual(both("yesterday"), [["2026-12-30", "2026-12-30"], ["2026-12-31", "2026-12-31"]]);
  assert.deepEqual(both("22 Dec"), [["2026-12-22", "2026-12-22"], ["2026-12-22", "2026-12-22"]]);
  assert.deepEqual(both("1 Jan"), [["2026-1-1", "2026-1-1"], ["2027-1-1", "2027-1-1"]]);
  assert.deepEqual(both("this year"), [["2026-1-1", "2026-12-31"], ["2027-1-1", "2027-12-31"]]);
  assert.deepEqual(both("last month"), [["2026-11-1", "2026-11-30"], ["2026-12-1", "2026-12-31"]]);
  // The new year began in the middle of a week.
  assert.deepEqual(both("last week"), [["2026-12-21", "2026-12-27"], ["2026-12-21", "2026-12-27"]]);
  // The hub's day changes an hour later, and the request has its times.
  const { from, to } = find.parse("today", after);
  assert.deepEqual(find.query({ ...find.ALL, from, to }), { from: "20261231T230000Z", to: "20270101T230000Z" });
  // A day of 23 hours is a whole one.
  const short = find.parse("29 March 2026", NOW);
  assert.equal(short.to - short.from, 23 * 3_600_000);
});

test("each filter alone and two together are in the request, and each can be removed", () => {
  const time = find.parse("yesterday", NOW);
  const alone = [
    [{ words: "cadence" }, { words: "cadence" }, "the words cadence"],
    [{ from: time.from, to: time.to }, { from: "20261221T230000Z", to: "20261222T230000Z" }, "Tue, Dec 22"],
    [{ around: "20261222T101500Z" }, { around: "20261222T101500Z" }, "around 20261222T101500Z"],
    [{ projects: ["demo"] }, { projects: ["demo"] }, "demo"],
    [{ changes: ["rule"] }, { changes: ["rule"] }, "changed a rule"],
    [{ decided: true }, { decided: true }, "decisions only"],
  ];
  const says = (of) => find.says(of, NOW, clock, "en-US");
  assert.deepEqual([find.query(find.ALL), says(find.ALL)], [{}, ""]);
  for (const [i, [more, body, words]] of alone.entries()) {
    const of = { ...find.ALL, ...more };
    assert.deepEqual([find.query(of), says(of)], [body, words]);
    // Without it nothing narrows the list. The words are removed in the box.
    for (const f of find.filters(of, NOW, clock)) assert.deepEqual(f.without, find.ALL);
    for (const [other, its, too] of alone.slice(i + 1)) {
      const two = { ...of, ...other };
      assert.deepEqual([find.query(two), says(two)], [{ ...body, ...its }, `${words} and ${too}`]);
    }
  }
  const two = { ...find.ALL, projects: ["a", "b"], decided: true };
  const [first] = find.filters(two, NOW, clock);
  assert.deepEqual(first.without, { ...two, projects: ["b"] });
  const week = find.parse("last week", NOW);
  assert.equal(says({ ...find.ALL, from: week.from, to: week.to }), "Dec 14 to Dec 20");
  const old = find.parse("22 Dec 2025", NOW);
  assert.match(says({ ...find.ALL, from: old.from, to: old.to }), /2025/);
});

/** A finder whose requests the test answers, in any order. */
function asked() {
  const requests = [];
  let drawn = 0;
  const finder = find.finder((body) => new Promise((give, fail) => { requests.push({ body, give, fail }); }), () => { drawn += 1; }, () => requests.length);
  return { finder, held: finder.held, requests, drawn: () => drawn };
}
const result = (...ids) => ({ threads: ids.map((id) => ({ id })), days: [] });

test("a slow answer to an older search does not replace a newer one", async () => {
  const { finder, held, requests, drawn } = asked();
  const [one, two] = [{ ...find.ALL, words: "one" }, { ...find.ALL, words: "two" }];
  const [first, second] = [finder.search(one), finder.search(two)];
  requests[1].give(result("two"));
  await second;
  requests[0].give(result("one"));
  await first;
  assert.deepEqual([held.shown, held.pages, held.busy, drawn()], [two, [result("two")], false, 1]);
  // Nor does its failure, or the answer for more of it.
  const third = finder.search(one);
  const fourth = finder.search(two);
  requests[2].fail(new Error("late"));
  await third;
  assert.deepEqual([held.why, held.busy], [null, true]);
  requests[3].give({ ...result("two"), next: "n-1" });
  await fourth;
  const more = finder.more();
  assert.deepEqual(requests[4].body, { words: "two", after: "n-1" });
  const fifth = finder.search(one);
  requests[5].give(result("one"));
  await fifth;
  requests[4].give(result("more of two"));
  await more;
  assert.deepEqual([held.shown, held.pages], [one, [result("one")]]);
});

test("a search that fails says why and leaves the list, and can be tried again", async () => {
  const { finder, held, requests } = asked();
  const first = finder.search();
  requests[0].give({ ...result("a"), next: "n-1" });
  await first;
  const more = finder.more();
  requests[1].fail(new Error("the hub is lost"));
  await more;
  assert.deepEqual([held.why, held.pages.length, finder.goesOn()], ["the hub is lost", 1, true]);
  const again = finder.again();
  assert.deepEqual([requests[2].body, held.why], [{ after: "n-1" }, null]);
  requests[2].give(result("b"));
  await again;
  assert.deepEqual([held.pages.map((p) => p.threads[0].id), finder.goesOn()], [["a", "b"], false]);

  const other = finder.search({ ...find.ALL, decided: true });
  requests[3].fail(new Error("no reply"));
  await other;
  assert.deepEqual([held.why, held.shown, held.pages.length, finder.goesOn()], ["no reply", find.ALL, 2, false]);
  finder.again();
  assert.deepEqual(requests[4].body, { decided: true });
});

test("where unit owner refuses to go on, trying again begins the search anew", async () => {
  const { finder, held, requests } = asked();
  const first = finder.search();
  requests[0].give({ ...result("a"), next: "n-1" });
  await first;
  const more = finder.more();
  requests[1].fail(Object.assign(new Error("search anew"), { refused: true }));
  await more;
  assert.deepEqual([held.why, held.pages, finder.goesOn()], ["search anew", [result("a")], false]);
  const again = finder.again();
  assert.deepEqual(requests[2].body, {});
  requests[2].give(result("b"));
  await again;
  assert.deepEqual([held.why, held.pages], [null, [result("b")]]);
});

const doc = (id, ...times) => ({ [`doc.owner.thread.${id}`]: { id, kind: "conversation", created_at: stamp(times[0]), updated_at: stamp(times.at(-1)), messages: times.map((t, i) => ({ id: `m-${i}`, at: stamp(t), sender: "owner", body: "" })) } });
const thread = (id, updated, more = {}) => ({ id, title: id, kind: "conversation", state: "open", updated_at: stamp(updated), ...more });
const line = (when, kind, text) => ({ day: "2026-12-22", at: stamp(when), kind, text, repo: "demo" });
const listed = (pages, of, docs) => find.rows(pages, { ...find.ALL, ...of }, docs, NOW, NOW, "en-GB").map((d) => [d.day.replace(",", ""), ...d.rows.map((r) => r.lines ? `${r.lines.length} landings` : r.line?.text ?? r.key)]);

test("the list goes by day in the reader's zone, with the lines between and one for the landings", () => {
  // 23:30 on the 21st at the hub is the 22nd here.
  const night = Date.UTC(2026, 11, 21, 23, 30);
  const docs = { ...doc("c-1", at(2026, 11, 23, 9)), ...doc("c-2", at(2026, 11, 22, 12)), ...doc("c-3", night), ...doc("c-4", at(2025, 11, 31, 23, 59)) };
  const first = {
    threads: [thread("c-1", at(2026, 11, 23, 9)), thread("c-2", at(2026, 11, 22, 12))],
    days: [line(at(2026, 11, 22, 16), "landing", "A"), line(at(2026, 11, 22, 14), "rule", "R"), line(at(2026, 11, 22, 10), "landing", "B")],
  };
  const second = { threads: [thread("c-3", night), thread("c-4", at(2025, 11, 31, 23, 59))], days: [line(at(2026, 11, 22, 8), "landing", "C")] };
  assert.deepEqual(listed([first, second], {}, docs), [
    ["Today", "c-1"],
    ["Yesterday", "3 landings", "R", "c-2", "c-3"],
    ["Wednesday 31 December 2025", "c-4"],
  ]);
  assert.deepEqual(listed([{ threads: [], days: [] }], {}, {}), []);
});

test("a thread stands where the search found it, not where it last changed", () => {
  const [early, late] = [at(2026, 11, 15, 10), at(2026, 11, 23, 9)];
  const docs = { ...doc("c-1", early, late), ...doc("c-2", at(2026, 11, 14, 10)) };
  const page = { threads: [thread("c-1", late), thread("c-2", at(2026, 11, 14, 10))], days: [] };
  const { from, to } = find.parse("last week", NOW);
  assert.deepEqual(listed([page], { from, to }, docs).map(([, row]) => row), ["c-1", "c-2"]);
  assert.match(listed([page], { from, to }, docs)[0][0], /15 December/);
  assert.match(listed([page], { around: stamp(early) }, docs)[0][0], /15 December/);
  // Its document no longer has the message: it stays between its neighbours.
  const { ["doc.owner.thread.c-1"]: _, ...without } = docs;
  const three = { threads: [page.threads[1], page.threads[0]], days: [] };
  assert.deepEqual(listed([three], { from, to }, without).map((d) => d.slice(1)), [["c-2", "c-1"]]);
  // What came after the search does not move it.
  const later = doc("c-2", at(2026, 11, 14, 10), NOW + 60_000);
  assert.match(listed([{ threads: [page.threads[1]], days: [] }], {}, later)[0][0], /14 December/);
});

test("a thread whose message is no longer in its document never stands outside the filter", () => {
  const { from, to } = find.parse("last week", NOW);
  const of = { from, to };
  const on = (d) => at(2026, 11, d, 10);
  const long = (id) => ({ [`doc.owner.thread.${id}`]: { id, created_at: stamp(at(2026, 10, 1)), updated_at: stamp(NOW), older: 30, messages: [{ id: "m-80", at: stamp(on(22)) }] } });
  const docs = { ...long("c-1"), ...long("c-2"), ...doc("c-3", on(18)), ...doc("c-4", on(16)) };
  const page = (...ids) => ({ threads: ids.map((id) => thread(id, id < "c-3" ? NOW : on(18))), days: [] });
  const days = (pages, more = of) => listed(pages, more, docs).map(([day, ...rows]) => [day.split(" ")[1], ...rows]);
  // The first of all stands with the next one that is known.
  assert.deepEqual(days([page("c-1", "c-3")]), [["18", "c-1", "c-3"]]);
  // The first of a later part stands with the last one before it.
  assert.deepEqual(days([page("c-3"), page("c-1", "c-4")]), [["18", "c-3", "c-1"], ["16", "c-4"]]);
  // Alone it is at the end of the days that were asked for.
  assert.deepEqual(days([page("c-1", "c-2")]), [["20", "c-1", "c-2"]]);
  // Around a time before the messages that the document has.
  const around = { around: stamp(on(17)) };
  assert.deepEqual(days([page("c-1", "c-3")], around), [["18", "c-1", "c-3"]]);
  assert.deepEqual(days([page("c-1")], around), [["17", "c-1"]]);
});

test("a thread whose time is not sure at the end of a part does not move the parts after it", () => {
  const of = { from: at(2026, 10, 1), to: at(2026, 11, 1) };
  const on = (d) => at(2026, 10, d, 10);
  // Made on the first of the days, and all that its document still has is after them.
  const long = { id: "c-2", created_at: stamp(on(1)), updated_at: stamp(NOW), older: 30, messages: [{ id: "m-80", at: stamp(at(2026, 11, 20)) }] };
  const docs = { ...doc("c-1", on(28)), "doc.owner.thread.c-2": long, ...doc("c-3", on(27)), ...doc("c-4", on(2)) };
  const known = [{ threads: [thread("c-3", on(27)), thread("c-4", on(2))], days: [] }];
  const days = (...first) => listed([{ threads: first, days: [] }, ...known], of, docs).map(([day, ...rows]) => [day.split(" ")[1], ...rows]);
  const rest = [["27", "c-3"], ["2", "c-4"]];
  assert.deepEqual(days(thread("c-1", on(28)), thread("c-2", NOW)), [["28", "c-1", "c-2"], ...rest]);
  // A hit in those days need not be its newest message there.
  const hits = [{ message: "m-9", at: stamp(on(3)), hit: "two" }];
  assert.deepEqual(days(thread("c-1", on(28)), thread("c-2", NOW, { hits })), [["28", "c-1", "c-2"], ...rest]);
  // One without a document has only its hit: it is not older than the first of the next part.
  assert.deepEqual(days(thread("c-1", on(28)), thread("c-5", NOW, { hits })), [["28", "c-1"], ["27", "c-5", "c-3"], ["2", "c-4"]]);
});

test("decisions only: each in a row of its own, and one that was replaced leads to the newer", () => {
  const decision = (id, when, more) => ({ id, at: stamp(when), line: id, by: "owner", ...more });
  const newer = { thread: "c-00000002", id: "d-2" };
  const [a, b] = [decision("d-1", at(2026, 11, 21, 9), { replaced_by: newer }), decision("d-0", at(2026, 11, 21, 8))];
  const page = { threads: [thread("c-00000001", NOW, { hits: [{ decision: a }] }), thread("c-00000001", NOW, { hits: [{ decision: b }] })], days: [] };
  assert.deepEqual(listed([page], { decided: true }, {}), [["Monday 21 December", "c-00000001/d-1", "c-00000001/d-0"]]);
  const docs = { "doc.owner.thread.c-00000002": { decisions: [decision("d-2", NOW, { message: "m-9" })] } };
  assert.equal(find.decision(docs, newer).message, "m-9");
  assert.equal(find.decision({}, newer), null);
  assert.equal(find.address(newer.thread, "m-9"), "#thread/c-00000002/m-9");
  assert.deepEqual(find.addressed("#thread/c-00000002/m-9"), { thread: "c-00000002", message: "m-9" });
  assert.deepEqual(find.addressed("#thread/c-00000002"), { thread: "c-00000002", message: null });
  assert.equal(find.addressed("#threads"), null);
});

test("a thread opens at its place, and older and newer messages are put on their side", () => {
  const messages = (...ids) => ids.map((id) => ({ id }));
  const ids = ({ messages: all, older, newer }) => [all.map((m) => m.id).join(""), older, newer];
  const d = { messages: messages("g", "h"), older: 6 };
  assert.deepEqual(ids(find.joined(null, d)), ["gh", 6, 0]);
  const got = { thread: "c-1", messages: messages("c", "d", "e"), older: 2, newer: 3 };
  assert.deepEqual(ids(find.joined(got, d)), ["cde", 2, 3]);
  assert.deepEqual([find.edge(got, "older"), find.edge(got, "newer")], ["c", "e"]);
  assert.deepEqual(find.place("c-1", "c"), { thread: "c-1", message: "c" });
  assert.deepEqual(find.place("c-1", "c", "older"), { thread: "c-1", message: "c", after: 0 });
  assert.deepEqual(find.place("c-1", "e", "newer"), { thread: "c-1", message: "e", before: 0 });
  const back = find.grown(got, { messages: messages("a", "b", "c"), older: 0, newer: 5 }, "c", "older");
  assert.deepEqual(ids(back), ["abcde", 0, 3]);
  const on = find.grown(back, { messages: messages("e", "f", "g"), older: 4, newer: 1 }, "e", "newer");
  assert.deepEqual(ids(on), ["abcdefg", 0, 1]);
  // The document has the rest, and each message that comes later.
  assert.deepEqual(ids(find.joined(on, d)), ["abcdefgh", 0, 0]);
  assert.deepEqual(ids(find.joined(on, { ...d, cut: true })), ["abcdefg", 0, 1]);
  assert.equal(find.edge({ messages: [{ at: "x" }] }, "older"), null);
});

test("a lagging document leaves newer messages reachable after either join", () => {
  const messages = (...ids) => ids.map((id) => ({ id }));
  const read = { messages: messages("a", "b"), older: 0, newer: 2 };
  for (const doc of [{ older: 2, messages: messages("c") }, { older: 1, messages: messages("b", "c") }]) {
    const shown = find.joined(read, doc);
    assert.deepEqual(shown.messages, messages("a", "b", "c"));
    assert.equal(shown.newer, 1);
    assert.equal(find.edge(shown, "newer"), "c");
  }
  assert.equal(find.joined(read, { older: 1, messages: messages("b") }).newer, 2);
  assert.equal(find.joined(read, { older: 2, messages: messages("c", "d", "e") }).newer, 0);
});

test("a late older reply joins an adjacent one-message window and exposes gaps", () => {
  const message = (id) => ({ id, body: id });
  const window = (id, older) => ({ messages: [message(id)], older });
  const before = find.joined(null, window("a", 1));
  const reply = { messages: [message("first"), message("a")], older: 0, newer: 1 };
  const history = find.grown(before, reply, "a", "older");
  const adjacent = find.joined(history, window("b", 2));
  assert.deepEqual(adjacent.messages.map((m) => m.id), ["first", "a", "b"]);
  assert.equal(adjacent.newer, 0);
  const gap = find.joined(history, window("c", 3));
  assert.deepEqual(gap.messages, history.messages);
  assert.equal(gap.newer, 2);
  assert.equal(find.edge(gap, "newer"), "a");
  const next = find.grown(gap, { messages: [message("a"), message("b")], newer: 1 }, "a", "newer");
  assert.deepEqual(find.joined(next, window("c", 3)).messages.map((m) => m.id), ["first", "a", "b", "c"]);
});

test("a card stands between the messages by its time, and comes with those around it", () => {
  const message = (id, minute) => ({ id, at: stamp(at(2026, 11, 23, 10, minute)) });
  const cards = [["a", 0], ["b", 15], ["c", 20], ["d", 40]].map(([id, minute]) => ({ id, at: at(2026, 11, 23, 10, minute) }));
  const messages = [message("1", 10), message("2", 20), message("3", 30)];
  const order = (shown) => find.placed({ older: 0, newer: 0, ...shown }, cards).map((r) => r.card?.id ?? r.message.id).join("");
  assert.equal(order({ messages }), "a1b2c3d");
  assert.equal(order({ messages, older: 4 }), "1b2c3d");
  assert.equal(order({ messages, newer: 4 }), "a1b2c3");
  assert.equal(order({ messages: [] }), "abcd");
  // Without an id nothing more can be read, so no card waits for that.
  assert.equal(order({ messages: messages.map((m) => ({ ...m, id: undefined })), older: 4 }), "abcd");
});

test("only a record with an address is a link", () => {
  const status = { issue_url: "https://forge.example/{repo}/issues/{n}" };
  assert.equal(find.record("demo#12", status), "https://forge.example/demo/issues/12");
  assert.equal(find.record("https://forge.example/x", status), "https://forge.example/x");
  assert.equal(find.record("javascript:alert(1)", status), null);
  assert.equal(find.record("doc.state.task.demo.12", status), null);
});

test("Ask again reads the uncut document once, even without a message id or search access", async () => {
  const message = { sender: "owner", at: stamp(NOW), dropped: "seat cleared" };
  const doc = { id: "q-00000001", seq: 7, messages: [{ ...message }, message] };
  const docs = { ["doc.owner.thread." + doc.id]: doc };
  let calls = 0;
  const bodies = find.bodies(() => docs, async () => {
    calls++;
    return { ...doc, messages: doc.messages.map((m, i) => ({ ...m, body: "words " + i })) };
  }, () => {});
  const pending = bodies.read(doc);
  const text = await find.wholeText(doc, message, bodies, () => assert.fail("search denied"));
  assert.equal(text, "words 1");
  assert.equal(calls, 1);
  assert.equal(await pending.ready, docs["doc.owner.thread." + doc.id]);
});

test("question search continues past failed reads without a draw and retries only failures", async () => {
  const rows = ["a", "b", "c"].map((id) => ({ id, seq: 1, messages: [{ id }] }));
  const docs = Object.fromEntries(rows.map((q) => ["doc.owner.thread." + q.id, q]));
  const calls = [];
  let complete;
  const done = new Promise((resolve) => { complete = resolve; });
  const bodies = find.bodies(() => docs, async (id) => {
    calls.push(id);
    if (calls.length === 1) throw new Error("first read failed");
    return { id, seq: 1, messages: [{ id, body: "match" }] };
  }, () => { if (calls.length === 3) complete(); });
  assert.equal(bodies.search(rows, 1).left, 3);
  assert.deepEqual(calls, ["a"]);
  await done;
  assert.deepEqual(calls, ["a", "b", "c"]);
  assert.equal(docs["doc.owner.thread.c"].messages[0].body, "match");
  assert.deepEqual(bodies.search(rows, 1), { left: 1, failed: [rows[0]] });
  bodies.retry(rows[0]);
  bodies.search(rows, 1);
  await bodies.read(rows[0]).ready;
  assert.deepEqual(calls, ["a", "b", "c", "a"]);
  assert.equal(bodies.search(rows, 1).left, 0);
});

test("an in-flight read cannot restore words from before a reconnect", async () => {
  const old = { id: "a", seq: 1, messages: [{}] };
  const docs = { "doc.owner.thread.a": old };
  const bodies = find.bodies(() => docs, async () => ({ ...old, messages: [{ body: "old" }] }), () => {});
  const attempt = bodies.read(old);
  const fresh = { ...old };
  docs["doc.owner.thread.a"] = fresh;
  assert.equal(await attempt.ready, null);
  assert.equal(docs["doc.owner.thread.a"], fresh);
});
