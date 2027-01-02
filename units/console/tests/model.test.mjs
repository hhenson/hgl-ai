// The words, the groups and the order of the page. Run by tests/integration.rs with node.
import assert from "node:assert/strict";
import { test } from "node:test";
import * as model from "./model.js";

const NOW = Date.UTC(2026, 11, 23, 12);
const STATUS = {
  issue_url: "https://forge.example/o/{repo}/issues/{n}",
  pr_url: "https://forge.example/o/{repo}/pulls/{n}",
  landed_hours: 24,
};
const task = (issue, state, more = {}) => ({ repo: "demo", issue, ...(state && { state }), ...more });
const WORKERS = [{ worker: { role: "impl" }, model: "claude-opus-5-5", account: "claude-a", host: "host-a" }];
const docs = (...tasks) =>
  Object.fromEntries(tasks.map((t) => [`doc.state.task.${t.repo}.${t.issue}`, t]));
const shown = ({ active, queue, landed }) =>
  Object.fromEntries(Object.entries({ active, queue, landed }).map(([id, rows]) => [id, rows.map((r) => r.name)]));

test("each task is in one group, by its state", () => {
  const at = "20261223T100000Z";
  const waiting = (reason) => ({ name: "WAITING", since: at, for: reason });
  const all = docs(
    task(1, { name: "CODING", since: at }),
    task(2, { name: "LANDING", since: "20261223T090000Z" }),
    task(3, waiting("owner"), { workers: WORKERS }),
    task(4, waiting("review")),
    task(5, waiting("room")),
    task(6, { name: "QUEUED", since: at }, { queue: { priority: false, created_at: "2026-12-20T00:00:00Z" } }),
    task(7, { name: "QUEUED", since: at }),
    task(8, { name: "DONE", since: at }, { landed: { place: 9 } }),
    task(9, { name: "DONE", since: "20261222T100000Z" }, { landed: { place: 8 } }),
    task(10, { name: "DONE", since: at }, { closed_at: "2026-12-23T10:00:00Z" }),
    task(11, waiting("owner"), { queue: { priority: false, created_at: "2026-12-21T00:00:00Z" } }),
    task(12, waiting("owner"), { workers: [] }),
  );
  assert.deepEqual(shown(model.tasks(all, STATUS, NOW)), {
    // First what waits for a person, then the nearest to landing.
    active: ["demo#3", "demo#11", "demo#12", "demo#2", "demo#4", "demo#1"],
    // A task that only waits for a free place is no question to a person.
    queue: ["demo#6", "demo#5"],
    landed: ["demo#8"],
  });
  assert.equal(model.tasks(all, STATUS, NOW).unready, 1);
});

test("a parked task waits for what its state says, with a worker or without", () => {
  const parked = (reason, detail) => ({ name: "WAITING", for: reason, since: "20261223T100000Z", detail });
  const all = docs(
    task(1, parked("owner", "claude-a: signed out")),
    task(2, parked("owner", "claude-a: signed out"), { workers: WORKERS }),
    task(3, parked("room", "tasks_in_hand is full")),
  );
  const { active, queue } = model.tasks(all, STATUS, NOW);
  const says = (rows) => rows.map((r) => [r.name, r.step, r.detail, r.person]);
  assert.deepEqual(says(active), [
    ["demo#1", "Waits for a person", "claude-a: signed out", true],
    ["demo#2", "Waits for a person", "claude-a: signed out", true],
  ]);
  assert.deepEqual(says(queue), [["demo#3", "Waits for a free place", "tasks_in_hand is full", false]]);
  // As many wait for a person as the state has.
  assert.equal(active.filter((r) => r.person).length, Object.values(all).filter((t) => t.state.for === "owner").length);
  // Its own page says the same.
  assert.equal(model.task(all, "demo.1", STATUS).step, "Waits for a person");
  // So does its story, for the time before it had a worker.
  const at = (time, kind, from, to, reason) => ({ kind, at: `20261223T${time}Z`, change: { from, to, for: reason } });
  const rows = [
    at("070000", "evt.coordinator.decision", "QUEUED", "WAITING", "room"),
    at("080000", "evt.coordinator.decision", "WAITING", "WAITING", "owner"),
    at("090000", "evt.bridge.seat", "WAITING", "WAITING", "turn"),
    at("091000", "evt.bridge.turn", "WAITING", "CODING"),
  ];
  assert.deepEqual(model.story(rows, [], NOW).rounds[0].steps.map((s) => s.waits.map((w) => w.for)),
    [["for a free place", "for a person", "for its next turn to start"]]);
});

test("a task blocked by a clash with newer code says so, in the words that its state has", () => {
  // The coordinator's reason for its `escalate`, as unit state writes it.
  const detail = "rules r7: merge conflict: the implementor that wrote the change is not bound";
  const all = docs(task(1, { name: "WAITING", for: "owner", since: "20261223T100000Z", detail }));
  const [row] = model.tasks(all, STATUS, NOW).active;
  assert.deepEqual([row.step, row.detail, row.person], ["Waits for a person", detail, true]);
});

const stopped = (detail) => ({ name: "WAITING", for: "owner", since: "20261223T100000Z", ...(detail && { detail }) });
const asks = (id, issue, state = "open") => ({ [`doc.owner.thread.${id}`]: {
  id, kind: "question", title: id, state, seat: "s", created_at: "20261223T100000Z", updated_at: "20261223T100000Z", ...(issue && { issue }),
} });
const causes = (of) => ({ "doc.coordinator.accounts": { accounts: Object.fromEntries(Object.entries(of).map(([name, cause]) =>
  [name, { host: "host-a", runtime: "claude", open: !cause, ...(cause && { cause }), workers: 0, models: {} }])) } });
const forPerson = (all) => model.forPerson(all, model.tasks(all, STATUS, NOW).active, model.questions(all, STATUS).open);

test("for a person is only what one can act on now, each with what to do", () => {
  const works = (n, state) => task(n, state, { workers: WORKERS });
  const all = {
    ...docs(works(1, stopped("no route for stage review")), works(2, stopped("blocked")), works(3, stopped("blocked")), works(4, stopped()),
      works(5, { name: "WAITING", for: "review", since: "20261223T100000Z" })),
    ...asks("q-1", "demo#2"), ...asks("q-2", "demo#3", "answered"),
    ...causes({ "claude-b": "signed-out", "claude-a": "spent", "claude-c": null }),
  };
  const { open, signIns, tasks } = forPerson(all);
  assert.deepEqual(open.map((q) => [q.id, q.holds]), [["q-1", true]]);
  assert.deepEqual(signIns.map((s) => s.act), ["Sign claude-b in again on host-a"]);
  // Task 2 is told by its question, and that of task 3 is answered.
  assert.deepEqual(tasks.map((r) => [r.name, r.act]), [["demo#1", "Read why it stopped and decide"], ["demo#4", "Look why it stopped"]]);
  assert.equal(model.task(all, "demo.2", STATUS).act, "Answer its question");
  assert.equal(model.calls(forPerson(all)), "1 question, 1 sign-in and 2 tasks wait for a person.");
  assert.equal(model.calls(forPerson(asks("q-1"))), "1 question waits for you.");
  assert.equal(model.calls(forPerson(causes({ a: "signed-out" }))), "1 sign-in waits for a person.");
});

test("a reported block is shown as that alone, and is not counted for a person", () => {
  const all = docs(task(1, stopped("blocked"), { workers: WORKERS }), task(2, stopped("blocked")),
    task(3, stopped("blocked by a login, see #9"), { workers: WORKERS }));
  const rows = model.tasks(all, STATUS, NOW).active;
  assert.deepEqual(Object.fromEntries(rows.map((r) => [r.name, [r.step, r.person, r.blocked, r.detail]])), {
    // The word does not say whether other work or a person ends it.
    "demo#1": ["Reported as blocked", false, true, ""],
    "demo#2": ["Reported as blocked", false, true, ""],
    // Other words are the coordinator's, for a person.
    "demo#3": ["Waits for a person", true, false, "blocked by a login, see #9"],
  });
  assert.equal(model.calls(forPerson(all)), "1 task waits for a person.");
  assert.deepEqual(model.waits(rows.filter((r) => !r.person)), [["reported as blocked", 2]]);
  // Its story says the same of the wait that goes on.
  const wait = [{ kind: "evt.roles.blocked", at: "20261223T100000Z", change: { from: "CODING", to: "WAITING", for: "owner" } }];
  assert.equal(model.story(wait, [], NOW, model.task(all, "demo.1", STATUS)).rounds[0].steps[0].says, "Reported as blocked");
});

test("the stated origin of an owner wait tells a report from a decision with the same text", () => {
  const said = "Blocked: demo#12 waits on demo#41";
  const from = (origin, detail) => ({ ...stopped(detail), origin });
  const all = docs(
    task(1, from("report", said), { labels: ["blocked"] }), task(2, from("decision", said), { labels: ["blocked"] }),
    task(3, from("report", "blocked")), task(4, from("decision", "blocked")),
    // The list of origins is open: another one is no report.
    task(5, from("schedule", "blocked")), task(6, from("report")),
    task(7, from("report", said)),
  );
  Object.assign(all, asks("q-1", "demo#7"));
  const rows = model.tasks(all, STATUS, NOW).active;
  const decide = "Read why it stopped and decide";
  const expected = {
    "demo#1": ["Reported as blocked", false, true, "", said],
    "demo#2": ["Waits for a person", true, false, decide, said],
    "demo#3": ["Reported as blocked", false, true, "", ""],
    "demo#4": ["Waits for a person", true, false, decide, "blocked"],
    "demo#5": ["Waits for a person", true, false, decide, "blocked"],
    "demo#6": ["Reported as blocked", false, true, "", ""],
    "demo#7": ["Waits for the owner’s answer", true, false, "Answer its question", said],
  };
  const says = (r) => [r.step, r.person, r.blocked, r.act, r.detail];
  assert.deepEqual(Object.fromEntries(rows.map((r) => [r.name, says(r)])), expected);
  assert.deepEqual(says(model.task(all, "demo.1", STATUS)), expected["demo#1"]);
  assert.deepEqual(forPerson(all).tasks.map((r) => r.name), ["demo#2", "demo#4", "demo#5"]);
  assert.equal(model.calls(forPerson(docs(all["doc.state.task.demo.1"]))),
    "Nothing is known to wait for a person, but 1 task is reported as blocked.");
});

test("a blocked task with an open question waits for the answer, also without a worker", () => {
  const all = { ...docs(task(1, stopped("blocked"))), ...asks("q-1", "demo#1") };
  const { active, queue } = model.tasks(all, STATUS, NOW);
  assert.deepEqual([active.map((r) => [r.name, r.step, r.act]), queue], [[["demo#1", "Waits for the owner’s answer", "Answer its question"]], []]);
  assert.equal(model.questions(all, STATUS).open[0].holds, true);
  assert.equal(model.calls(forPerson(all)), "1 question waits for you.");
});

test("dispatch pauses, free places, owner questions and withdrawn issues stay distinct", () => {
  const queue = { priority: false, created_at: "2026-12-20T00:00:00Z" };
  const waiting = (reason) => ({ name: "WAITING", since: "20261223T100000Z", for: reason });
  const all = { ...docs(
    task(1, { ...waiting("hold"), paused: true }, { queue }),
    task(2, waiting("room"), { queue }),
    task(3, waiting("owner")),
    task(4, { name: "QUEUED" }),
    task(5, waiting("hold")),
    task(6, { name: "QUEUED" }, { queue }),
  ), ...asks("q-1", "demo#3") };
  const view = model.tasks(all, STATUS, NOW);
  assert.deepEqual(view.queue.map((r) => [r.step, r.person]), [["Dispatch paused", false], ["Waits for a free place", false], ["In the queue", false]]);
  assert.deepEqual(view.active.map((r) => [r.step, r.person]), [["Waits for the owner’s answer", true], ["Held back by a hold", false]]);
  assert.deepEqual(model.statusWaits(view), {
    total: 3, reasons: [["held back by a hold", 1], ["Dispatch paused", 1], ["for a free place", 1]],
  });
  assert.equal(view.unready, 1);
  assert.equal(model.task(all, "demo.4", STATUS).step, "Not ready");
  assert.equal(model.task(all, "demo.1", STATUS).step, "Dispatch paused");
  assert.equal(model.calls(forPerson(all)), "1 question waits for you.");
});

test("a task without state needs a queue entry to be ready", () => {
  // doc.state.task.v1 examples new.json and ready.json.
  const fresh = task(1);
  const ready = task(2, null, { queue: { priority: false, created_at: "2026-12-15T08:40:02Z" } });
  const all = docs(fresh, ready);
  const { unready, queue } = model.tasks(all, STATUS, NOW);
  assert.equal(unready, 1);
  assert.equal(model.task(all, "demo.1", STATUS).step, "Not ready");
  assert.deepEqual(queue.map((r) => [r.name, r.step]), [["demo#2", "In the queue"]]);
});

test("the timeline and story keep a dispatch pause separate from the hold before it", () => {
  const hold = { kind: "evt.coordinator.decision", state: "WAITING", change: { from: "WAITING", to: "WAITING", for: "hold" } };
  const rows = [
    { ...hold, at: "20261223T100000Z" },
    { ...hold, at: "20261223T101000Z", paused: true },
    { ...hold, at: "20261223T102000Z" },
  ];
  assert.deepEqual(model.timeline(rows).map((r) => r.change.to), ["Held back by a hold", "Dispatch paused", "Held back by a hold"]);
  const [last] = model.story(rows, [], NOW).rounds[0].steps;
  assert.deepEqual(last.waits.map((w) => w.for), ["Held back by a hold", "Dispatch paused"]);
  assert.equal(last.says, "Held back by a hold");
});

test("where nothing waits for a person, the top line says so, and what it does not know", () => {
  const quiet = { ...docs(task(2, { ...stopped("claude-a is full"), for: "room" })), ...causes({ a: "spent" }), ...asks("q-1", "demo#2", "answered") };
  assert.equal(model.calls(forPerson(quiet)), "Nothing waits for a person.");
  assert.equal(model.calls(forPerson({})), "Nothing waits for a person.");
  const blocked = (...issues) => forPerson({ ...quiet, ...docs(...issues.map((n) => task(n, stopped("blocked"), { workers: WORKERS }))) });
  assert.equal(model.calls(blocked(1)), "Nothing is known to wait for a person, but 1 task is reported as blocked.");
  assert.equal(model.calls(blocked(1, 3)), "Nothing is known to wait for a person, but 2 tasks are reported as blocked.");
});

test("a fault that is mended says so, by the priority in its title", () => {
  const titles = ["[P2] v3 builder: a retry loses its error (#7)", "P1 — A set loses a member", "P0: the release fails", "[P2/P3] v3 lander — late answers", "v3 kit: a clock", "P4x is a name"];
  const row = (title, t) => model.row("demo.7", task(7, t.state, t), STATUS, title).title;
  const landed = { state: { name: "DONE", since: "20261223T100000Z" }, landed: { place: 9 } };
  assert.deepEqual(titles.map((t) => row(t, landed)),
    ["Fixed: A retry loses its error", "Fixed: A set loses a member", "Fixed: The release fails", "Fixed: Late answers", "A clock", "P4x is a name"]);
  // Until it has landed, nothing is fixed.
  assert.equal(row(titles[0], { state: { name: "CODING" } }), "A retry loses its error");
  assert.equal(row("", landed), "demo#7");
});

test("the queue is in the order of hgl-ai status", () => {
  // units/state/src/command.rs, the_queue_by_repository_priority
  const queue = [["alpha", 105, true, 1], ["beta", 8, true, 2], ["alpha", 101, false, 3],
    ["beta", 3, false, 3], ["gamma", 21, false, 4], ["alpha", 107, false, 5]]
    .map(([repo, issue, priority, age]) => ({
      repo, issue, priority, queue: { created_at: `2026-01-01T00:00:0${age}Z` },
    }));
  const order = (first) => model.inOrder(queue, first).map((t) => t.issue);
  assert.deepEqual(order(["gamma", "beta"]), [8, 105, 21, 3, 101, 107]);
  assert.deepEqual(order([]), [105, 8, 101, 3, 21, 107]);
});

test("a row says the step, the wait, the workers and the links in words", () => {
  const row = model.row("demo.7", task(7, { name: "WAITING", since: "20261223T100000Z", for: "turn", detail: "sendback" }, {
    round: 2,
    pr: { number: 40, head: "a".repeat(40) },
    workers: [
      { worker: { role: "impl" }, model: "claude-opus-5-5", account: "claude-a", host: "host-a" },
      { worker: { role: "review-spec" }, model: "gpt-6.2-sol", account: "codex-b", host: "host-b" },
    ],
  }), STATUS);
  assert.equal(row.step, "Waits for its next turn to start");
  assert.equal(row.detail, "to correct what was sent back");
  assert.deepEqual(row.workers.map((w) => `${w.who}: ${w.does}`),
    ["claude-opus-5-5 @ claude-a: writes", "gpt-6.2-sol @ codex-b: reviews (spec)"]);
  assert.equal(row.issue, "https://forge.example/o/demo/issues/7");
  const says = (name, round) => model.row("demo.7", task(7, { name }, { round }), STATUS).says;
  assert.deepEqual([says("REVIEWING", 1), says("REVIEWING", 2), says("FIXING", 1), says("CODING", 0)], ["", ", round\u00a02", ", after review\u00a01", ""]);
  assert.deepEqual(row.pr, { name: "#40", url: "https://forge.example/o/demo/pulls/40" });
  // A state or a reason that this version does not know is shown as it is stated.
  assert.equal(model.step("WAITING", "moon"), "Waits: moon");
  assert.equal(model.step("SLEEPING"), "SLEEPING");
  assert.equal(model.link(null, "demo", 7), null);
});

test("a task has its place on the way where its state tells it", () => {
  const at = (name, reason, detail) => model.WAY[model.part({ name, for: reason, detail })] ?? null;
  assert.deepEqual(["CODING", "FIXING", "BUILDING", "TESTING", "REVIEWING", "LANDING"].map((n) => at(n)),
    ["Write", "Write", "Build", "Test", "Review", "Land"]);
  assert.deepEqual(["push", "build", "test", "review", "family", "queue"].map((n) => at("WAITING", n)),
    ["Write", "Build", "Test", "Review", "Review", "Land"]);
  assert.deepEqual(["sendback", "test", "review"].map((n) => at("WAITING", "turn", n)), ["Write", "Test", "Review"]);
  // A hold or a question can come at any place, and a new state is not guessed.
  assert.deepEqual([at("WAITING", "hold"), at("WAITING", "owner"), at("WAITING", "turn", "moon"), at("SLEEPING")], [null, null, null, null]);
});

test("a title is a sentence, without what only the project needs", () => {
  const says = (t) => Object.values(model.sentence(t));
  assert.deepEqual(says("[P2] v3 builder: a retry stopped by another step hides the first (#3823)"), ["builder", "A retry stopped by another step hides the first"]);
  assert.deepEqual(says("v3 forge, lander: a base that is changed is not noticed"), ["forge, lander", "A base that is changed is not noticed"]);
  assert.deepEqual(says("v3 coordinator — a failed turn is never run again (#2409, #2410)"), ["coordinator", "A failed turn is never run again"]);
  assert.deepEqual(says("v3 — a pin update enters the gate by its own Ready"), ["", "A pin update enters the gate by its own Ready"]);
  // Names keep their letters, and what is not a part in front stays.
  assert.deepEqual(says("v3 contracts: hgl_core has a pin"), ["contracts", "hgl_core has a pin"]);
  assert.deepEqual(says("v3 tester: hgl progress lines are no errors"), ["tester", "hgl progress lines are no errors"]);
  assert.deepEqual(says("v3 unit: lander"), ["", "v3 unit: lander"]);
  assert.deepEqual(says("Design: a chat with the system"), ["", "Design: a chat with the system"]);
  assert.deepEqual(says("The fold of `a: b` (slowly) loses a value"), ["", "The fold of `a: b` (slowly) loses a value"]);
});

test("a row has the title that the task's thread states, or else its number", () => {
  const all = {
    ...docs(task(7, { name: "CODING", since: "20261223T100000Z" }), task(8, { name: "CODING", since: "20261223T110000Z" })),
    "doc.state.thread.demo.7": { issue_text: { title: "v3 kit: a clock" } },
  };
  assert.deepEqual(model.tasks(all, STATUS, NOW).active.map((r) => [r.title, r.area]), [["A clock", "kit"], ["demo#8", ""]]);
  assert.equal(model.task(all, "demo.7", STATUS).title, "A clock");
});

test("what landed is by day and project, and says what it was about", () => {
  const done = (repo, issue, since) => ({ repo, issue, state: { name: "DONE", since }, landed: { place: issue } });
  const all = docs(done("demo", 1, "20261223T090000Z"), done("other", 2, "20261223T100000Z"),
    done("demo", 3, "20261223T110000Z"), done("demo", 4, "20261222T230000Z"), done("demo", 5, "20261220T100000Z"));
  for (const [n, title] of [[1, "v3 kit: a clock"], [3, "v3 kit, forge: a bell"], [4, "v3 forge: a door"]]) {
    all[`doc.state.thread.demo.${n}`] = { issue_text: { title } };
  }
  const zone = process.env.TZ;
  process.env.TZ = "UTC";
  try {
    const { landed } = model.tasks(all, { ...STATUS, landed_hours: 168 }, NOW);
    const days = model.days(landed, NOW, "en-US");
    assert.deepEqual(days.map((d) => [d.day, d.projects.map((p) => [p.repo, p.rows.map((r) => r.name)])]), [
      ["today", [["demo", ["demo#3", "demo#1"]], ["other", ["other#2"]]]],
      ["yesterday", [["demo", ["demo#4"]]]],
      ["on Sunday, December 20", [["demo", ["demo#5"]]]],
    ]);
    assert.deepEqual(model.about(days[0].rows), [["kit", 2], ["other", 1]]);
  } finally {
    if (zone === undefined) delete process.env.TZ;
    else process.env.TZ = zone;
  }
});

test("what the tasks wait for is counted in words", () => {
  const wait = (n, reason) => model.row(`demo.${n}`, task(n, { name: "WAITING", for: reason }), STATUS);
  assert.deepEqual(model.waits([wait(1, "review"), wait(2, "hold"), wait(3, "review")]), [["for a review", 2], ["held back by a hold", 1]]);
});

test("a length of time", () => {
  const minute = 60_000;
  assert.equal(model.length(59_999), "less than a minute");
  assert.equal(model.length(65 * minute), "1 h 5 min");
  assert.equal(model.length(2 * 1440 * minute + 3 * minute), "2 d 3 min");
  assert.equal(model.time("nothing"), null);
});

test("a timeline is newest first, and says each change in words", () => {
  const rows = [
    { place: 1, at: "20261223T100000Z", kind: "evt.bridge.seat", sender: "bridge.host-a", state: "WAITING",
      change: { from: "QUEUED", to: "WAITING", for: "turn" }, summary: "bound" },
    { place: 2, at: "20261223T100100Z", kind: "evt.bridge.note", sender: "bridge.host-a", state: "WAITING",
      note: { id: "n", kind: "note.assign", sender: "coordinator", state: "taken",
        seat: { kind: "worker", role: "impl", repo: "demo", issue: 7 } } },
    { place: 3, at: "20261223T100200Z", kind: "evt.new.thing", sender: "new", state: "CODING" },
  ];
  const [thing, note, seat] = model.timeline(rows);
  assert.equal(thing.event, "evt.new.thing");
  assert.equal(note.says, "assign from coordinator to impl-demo#7: taken");
  assert.deepEqual(seat.change, { from: "Idle", to: "Waits for its next turn to start" });
});

const at = "20261223T110000Z";
const build = (id, more = {}) => ({
  id, repo: "demo", unit: "kit", purpose: "gate", host: "build-a", platform: "linux", arch: "x86_64",
  status: "running", started_at: at, steps: [], ...more,
});

test("iterate builds and their runs say TEST", () => {
  for (const name of ["doc.builder.build.b-1", "doc.tester.run.r-1"]) {
    const [row] = model.runs({ [name]: build("one", { purpose: "iterate" }) }, STATUS);
    assert.equal(row.why, "TEST");
  }
});

test("a build says what runs, how far it is and what the change does not need", () => {
  const fields = [{ name: "steps", value: 2, total: 75 }, { name: "step", value: "lint" }, { name: "usual_s", value: 840 }];
  const all = {
    ...docs(task(7, { name: "BUILDING", since: at }, { progress: [{ unit: "builder", place: 9, work: { kind: "build", id: "b-1" }, fields }] })),
    "doc.builder.build.b-1": build("b-1", { test_plan: [{ name: "unit" }, { name: "docs", selection: "unrelated" }, { name: "night", trigger_skip: "trigger-mismatch" }] }),
    "doc.builder.build.b-2": build("b-2", {
      unit: "repository", started_at: "20261223T100000Z",
      total_steps: 4,
      steps: [{ name: "fmt", status: "pass" }, { name: "test", status: "running" }, { name: "web", status: "skipped", selection: "unrelated" }, { name: "pack", status: "skipped", reason: "a step before it failed" }],
    }),
    "doc.builder.build.b-3": build("b-3", { status: "queued", unit: "demo", started_at: "20261223T090000Z", queue_position: 2, reason: "waits for its checkout" }),
    "doc.builder.build.b-4": build("b-4", { status: "queued", started_at: "20261223T093000Z", queue_position: 1 }),
    "doc.tester.run.r-1": build("r-1", { purpose: undefined, kind: "rehearsal" }),
    "doc.state.thread.demo.7": { issue_text: { title: "v3 kit: a clock" } },
  };
  const rows = model.runs(all, STATUS);
  // The longest first, and what only waits after what runs.
  assert.deepEqual(rows.map((r) => r.id), ["b-2", "b-1", "r-1", "b-4", "b-3"]);
  const [whole, one, run, , queued] = rows;
  assert.deepEqual([one.now, one.usual, one.issue.name, one.of, one.why], [["lint"], "14 min", "demo#7", "demo, kit", "to land"]);
  // It has its task's title and leads to it. One without a task has neither.
  assert.deepEqual([one.title, one.area, one.key, one.usualMs], ["A clock", "kit", "demo.7", 840_000]);
  assert.deepEqual([whole.title, whole.key, whole.usualMs], ["", null, null]);
  assert.deepEqual([one.unneeded, one.untested], [[], ["docs", "night"]]);
  assert.deepEqual([whole.now, whole.unneeded, whole.of, whole.issue], [["test"], ["web"], "demo", null]);
  assert.deepEqual([run.kind, run.why, run.now], ["Tests", "rehearsal", []]);
  assert.deepEqual([queued.status, queued.of, queued.place, queued.reason, queued.done], ["In the queue", "demo", 2, "waits for its checkout", ""]);
  // The one that was left out does not count, the one that could not run does.
  assert.deepEqual([whole.done, one.done, run.done], ["2 of 4 steps done", "", ""]);
  assert.ok(!JSON.stringify(rows).includes("75"));
});

test("a test run's count is of the steps that it runs", () => {
  const night = { name: "night", status: "skipped", trigger_skip: "trigger-mismatch" };
  const done = (steps, total_steps = 2) => model.runs({ "doc.tester.run.r-1": build("r-1", { total_steps, steps }) }, STATUS)[0].done;
  assert.equal(done([{ name: "unit", status: "running" }, night]), "0 of 1 steps done");
  assert.equal(done([{ name: "unit", status: "pass" }, night]), "1 of 1 steps done");
  // One that could not run counts.
  assert.equal(done([{ name: "unit", status: "fail" }, { name: "web", status: "skipped", reason: "a step before it failed" }, night], 3), "2 of 2 steps done");
  // Before the first row it is not known what is left out.
  assert.equal(done([]), "");
  assert.equal(done([night], 1), "");
});

test("main is tested up to a commit, so many landings ago", () => {
  const head = "0123456789abcdef".padEnd(40, "0");
  const ran = [["cli", "macos-arm64"], ["cli", "linux-x86_64"], ["kit", "linux-x86_64"], ["rules", "linux-x86_64"]].map(([unit, platform]) => ({ unit, platform }));
  const says = (later, more = false) => model.mainTests([{ repo: "demo", tested: [{ head, later, more, ran }] }])[0].tested[0];
  assert.equal(says(3).commit, "0123456789ab");
  assert.deepEqual(says(3).ran, ["cli on linux-x86_64, macos-arm64", "kit, rules on linux-x86_64"]);
  assert.deepEqual([0, 1, 3].map((n) => says(n).later), ["no landing since", "1 landing ago", "3 landings ago"]);
  assert.equal(says(2, true).later, "at least 2 landings ago");
  // None known to be later is no proof that none was.
  assert.equal(says(0, true).later, "no later landing known");
  // The first screen names a few units and counts more.
  assert.equal(says(1).brief, "cli on linux-x86_64, macos-arm64 and kit, rules on linux-x86_64");
  const many = ["a", "b", "c", "d"].map((unit) => ({ unit, platform: "linux-x86_64" }));
  const [both] = model.mainTests([{ repo: "demo", tested: [{ head, later: 1, ran: many, unordered: true }, { head, later: 2, ran }] }]);
  assert.deepEqual(both.tested.map((t) => [t.brief.split(" on ")[0], t.unordered]), [["4 units", true], ["cli", false]]);
  assert.equal(says(null).later, "landings since not known");

  // A commit that has a row for one unit is still told for the unit that has none for it.
  const further = (others) => model.mainTests([{ repo: "demo", tested: [{ head, later: 1, ran: ran.slice(2, 3) }], others }])[0];
  const left = further([{ head, units: ["cli"] }, { head: "1".repeat(40), units: ["cli", "rules"] }, { head: "2".repeat(40), units: ["fmt"] }]);
  assert.deepEqual(left.others.slice(0, 2), [{ head, units: "cli" }, { head: "1".repeat(40), units: "cli, rules" }]);
  assert.equal(left.further, "2 for cli and 1 for fmt, rules");
  assert.equal(further([{ head, units: ["a", "b", "c", "d"] }]).further, "1 for 4 units");
  assert.equal(further([]).further, "");

  const batch = (state, at = head, missing = []) => ({ head: at, state, of: ran.slice(0, 1), missing });
  const last = (...newest) => model.mainTests([{ repo: "demo", tested: [], newest }])[0].newest;
  const newest = (...of) => last(batch(...of))[0];
  assert.deepEqual(newest("failed"), { mark: "bad", head, says: "0123456789ab failed", of: ["cli on macos-arm64"], missing: [], lacks: "" });
  const lacking = newest("incomplete", head, ran.slice(1, 3));
  assert.deepEqual([lacking.mark, lacking.says, lacking.missing, lacking.lacks], ["warn", "0123456789ab is not complete", ["cli, kit on linux-x86_64"], "no record of cli, kit on linux-x86_64"]);
  assert.equal(newest("unknown").says, "0123456789ab does not say what it should hold");
  // Two of one second: neither hides the other.
  assert.deepEqual(last(batch("passed"), batch("failed")).map((n) => n.mark), ["good", "bad"]);
  assert.deepEqual(model.mainTests([{ repo: "demo", tested: [] }])[0].newest, []);
  assert.equal(newest("running").mark, "work");
  assert.equal(newest("not-run", null).says, "A run of several commits gave no whole result");
  assert.deepEqual(model.mainTests(null), []);
});

test("first tests that failed are counted by repository, platform and time", () => {
  const first = (repo, at, failed, platform = "linux-x86_64") => ({ repo, platform, at, failed });
  const rows = model.firstTests([
    first("demo", "20261223T110000Z", true),
    first("demo", "20261222T120001Z", false, "macos-aarch64"),
    first("demo", "20261222T130000Z", false),
    // To the second a day ago: of the days before.
    first("demo", "20261222T120000Z", true),
    first("demo", "20261215T120001Z", false),
    // Older than both.
    first("demo", "20261215T120000Z", true),
    first("older", "20261201T120000Z", true),
    first("core", "20261220T120000Z", false),
    // Now, and by a clock that is ahead.
    first("core", "20261223T120000Z", true),
    first("core", "20261223T120001Z", true),
    first("ahead", "20261223T120001Z", true),
    // Its record states no end.
    first("core", null, true),
  ], NOW);
  assert.deepEqual(rows.map((r) => r.undated), [1, 0]);
  assert.deepEqual(rows.map((r) => [r.repo, r.day, r.before]), [
    ["core", { failed: 1, ended: 1, share: "100%" }, { failed: 0, ended: 1, share: "0%" }],
    ["demo", { failed: 1, ended: 3, share: "33%" }, { failed: 1, ended: 2, share: "50%" }],
  ]);
  assert.deepEqual(rows[1].platforms.map((p) => [p.platform, p.day.share, p.day.ended, p.before.ended]), [
    ["linux-x86_64", "50%", 2, 2],
    ["macos-aarch64", "0%", 1, 0],
  ]);
  assert.deepEqual(model.firstTests(null, NOW), []);
});

test("first test summaries use the configured window", () => {
  const recent = { repo: "demo", platform: "linux-x86_64", at: "20261223T110000Z", failed: false };
  const older = { ...recent, at: "20261213T120000Z", failed: true };
  const boundary = { ...recent, at: "20261209T120000Z", failed: true };
  const rows = [recent, older, boundary];
  const [wide] = model.firstTests(rows, NOW, 14);
  assert.deepEqual(wide.before, { failed: 1, ended: 1, share: "100%" });
  assert.deepEqual(wide.platforms[0].before, wide.before);
  const [narrow] = model.firstTests(rows, NOW, 1);
  assert.equal(narrow.before.ended, 0);
  assert.equal(narrow.day.ended, 1);
});

test("a service is shown as it was last stated, those that need a look first", () => {
  const unit = (more) => ({ state: "idle", installed: "a".repeat(40), reason: null, ...more });
  const daemon = (ready) => ({ status: { daemon: { running_version: "b".repeat(40), pid: 1, started_at: at, ready } } });
  const rows = model.services({
    "doc.deploy.host.host-a": { units: {
      bridge: unit(daemon(true)), builder: unit(daemon(false)), cap: unit(), lander: unit({ state: "verifying" }),
      rules: unit({ state: "broken", reason: "no version of it runs" }), usage: unit({ installed: null }),
    } },
    "doc.state.host.host-a": { host: "host-a", units: [{ unit: "bridge", version: "c".repeat(40) }] },
    "doc.state.host.host-b": { host: "host-b", units: [{ unit: "bridge", version: "d".repeat(40) }] },
    "doc.state.host.host-c": { host: "host-c" },
  }, NOW);
  assert.deepEqual(rows.map((r) => `${r.unit} ${r.host}: ${r.says}`), [
    "builder host-a: Started, and was not ready", "rules host-a: Broken",
    "lander host-a: Its new version is tried",
    "bridge host-a: Started, and was ready", "bridge host-b: Has started",
    "cap host-a: Installed", "usage host-a: Not installed",
  ]);
  // Its own last start is newer than what deploy saw.
  assert.equal(rows[3].version, "ccccccccc");
});

test("a service runs, or is silent, by its own sign of life", () => {
  const sign = (unit, host, at, every_s = 60) => [`doc.${unit}.alive.${host}`, { unit, host, version: "3.0.1", id: `${unit}-1`, started_at: "20261223T100000Z", at, every_s }];
  const unit = (more) => ({ state: "idle", installed: "a".repeat(40), reason: null, ...more });
  const rows = model.services({
    ...Object.fromEntries([
      sign("bridge", "host-a", "20261223T115700Z"), sign("bridge", "host-b", "20261223T115659Z"),
      // Its own beat is slower.
      sign("state", "host-a", "20261223T115000Z", 600),
      sign("rules", "host-a", "20261223T100000Z"), sign("usage", "host-a", "20261223T100000Z"),
    ]),
    "doc.deploy.host.host-a": { units: {
      bridge: unit({ status: { daemon: { running_version: "b".repeat(40), pid: 1, started_at: "20261222T100000Z", ready: false } } }),
      // It stopped because deploy changes it, and because it was taken off.
      rules: unit({ state: "installing" }), usage: unit({ installed: null }), tester: unit(),
    } },
  }, NOW);
  assert.deepEqual(rows.map((r) => `${r.unit} ${r.host}: ${r.says} ${r.silent ?? ""}`), [
    "bridge host-b: Silent 20261223T115659Z", "rules host-a: Its new version is installed ",
    "bridge host-a: Runs ", "state host-a: Runs ", "tester host-a: Installed ", "usage host-a: Not installed ",
  ]);
  assert.deepEqual([rows[2].version, rows[2].started], ["3.0.1", "20261223T100000Z"]);
});

test("a service and a machine are silent after as many beats as their own record states", () => {
  const silent = (at, more) => {
    const beat = { host: "host-a", at, every_s: 60, ...more };
    const docs = { "doc.usage.alive.host-a": { ...beat, unit: "usage", version: "3.0.1", id: "usage-1", started_at: at }, "doc.bridge.load.host-a": beat };
    return [model.services(docs, NOW)[0].silent !== null, model.machines(docs, NOW)[0].silent];
  };
  // 180 s ago, and 181 s.
  const [three, over] = ["20261223T115700Z", "20261223T115659Z"];
  assert.deepEqual([silent(three), silent(over)], [[false, false], [true, true]]);
  assert.deepEqual([silent(three, { silent_after: 2 }), silent(over, { silent_after: 5 })], [[true, true], [false, false]]);
  assert.deepEqual([silent("20261223T115500Z", { silent_after: 5 }), silent("20261223T115459Z", { silent_after: 5 })], [[false, false], [true, true]]);
});

test("an account has its windows, each with its reset and its forecast", () => {
  const account = { runtime: "codex", account: "0a1b2c3d4e5f", host: "host-b", observed_at: at, login: "codex-b" };
  const rows = model.accounts({
    "doc.usage.account.codex.1": { ...account, label: "Second", buckets: [
      { scope: "all", window: "5h", used_pct: 41.5, resets_at: "20261223T140000Z" },
      { scope: "spark", window: "week", used_pct: 72 },
    ], forecast: [{ scope: "spark", window: "week", spent_at: "20261224T140000Z" }] },
    "doc.usage.account.codex.2": { ...account, replaced_by: "f".repeat(12), buckets: [] },
    "doc.usage.account.claude.3": { ...account, runtime: "claude", login: undefined, buckets: [], limit_reached: "weekly" },
  });
  assert.deepEqual(rows.map((r) => [r.name, r.login, r.limit]), [["0a1b2c3d4e5f", "", "weekly"], ["Second", "codex-b", ""]]);
  assert.deepEqual(rows[1].windows, [
    { name: "5 hours", used: 41.5, resets: "20261223T140000Z", spent: null },
    { name: "Week, spark", used: 72, resets: null, spent: "20261224T140000Z" },
  ]);
  assert.equal(model.when("20261223T140000Z", NOW), "in 2 h");
  assert.equal(model.when(at, NOW), "1 h ago");
  assert.equal(model.when(null, NOW), "");
});

test("a time of today is the time alone, 24 hours, in the reader's zone", () => {
  const zone = process.env.TZ;
  process.env.TZ = "Asia/Dubai";
  try {
    const now = model.time("20261223T140000Z"); // 18:00 there
    const at = (stamp, days = 6) => model.clock(model.time(stamp), now, days, "en-US");
    assert.equal(at("20261223T133000Z"), "17:30");
    // Midnight is the zone's own, and it is 00, not 24.
    assert.equal(at("20261222T201500Z"), "00:15");
    assert.equal(at("20261222T195900Z"), "Tue 23:59");
    assert.equal(at("20261223T201500Z"), "Thu 00:15");
    // How far the weekday goes is a setting.
    assert.equal(at("20261218T081500Z"), "Fri 12:15");
    assert.equal(at("20261218T081500Z", 5), "Dec 18, 2026, 12:15");
    assert.equal(at("20261222T195900Z", 0), "Dec 22, 2026, 23:59");
    assert.equal(at("20261212T081500Z"), "Dec 12, 2026, 12:15");
    assert.equal(at(null), "");
  } finally {
    if (zone === undefined) delete process.env.TZ;
    else process.env.TZ = zone;
  }
});

const stamp = (clock) => `20261223T${clock.replace(":", "")}00Z`;
const event = (clock, kind, to, reason, summary) => ({
  at: stamp(clock), kind: `evt.${kind}`, summary, ...(to && { change: { to, ...(reason && { for: reason }) } }),
});
const told = (steps) => steps.map((s) => [s.says, s.outcome, s.took === null ? null : model.length(s.took),
  s.waits.map((w) => `${model.length(w.ms)} ${w.for}`).join(", ")]);

test("a saved link shows completed history outside the feed until the task returns", () => {
  const key = "demo.1";
  const landing = { ...event("09:00", "bridge.turn", "LANDING"), place: 1, state: "LANDING" };
  const done = { ...event("10:00", "lander.landed", "DONE"), place: 2, state: "DONE" };
  const history = { rows: [landing, done], reviews: [] };
  const saved = { key, place: model.folded({}, key), told: history, again: NOW };
  const read = (all, held) => model.taskTimeline(all, key, held);
  const past = read({}, saved);
  assert.equal(past.told, history);
  assert.equal(model.story(past.told.rows, [], NOW).rounds[0].steps.at(-1).says, "Landed");

  const wait = { ...event("11:00", "coordinator.decision", "WAITING", "room"), place: 3, state: "WAITING" };
  const latest = { rows: [...history.rows, wait], reviews: [] };
  assert.ok(read({}, { ...saved, told: latest }).why);
  const live = docs(task(1, { name: "WAITING", for: "room" }, { folded: { place: 3 } }));
  assert.equal(read(live, saved), null);
  const refresh = { ...saved, place: 3 };
  assert.ok(read(live, refresh).why);
  assert.equal(read(live, { ...refresh, told: latest }).told, latest);
});

test("a refresh cannot lend a pause's start to a new wait or keep it live after withdrawal", () => {
  const key = "demo.1";
  const pause = { ...event("10:00", "coordinator.decision", "WAITING", "hold"), paused: true, place: 1 };
  const cached = { key, place: 1, told: { rows: [pause], reviews: [] } };
  for (const owner of [true, false]) {
    const state = owner ? { name: "WAITING", for: "owner" } : { name: "QUEUED" };
    const all = docs(task(1, state, { folded: { place: 2 } }));
    if (owner) Object.assign(all, asks("q-1", "demo#1"));
    const read = (held) => model.taskTimeline(all, key, held);
    assert.equal(read(cached), null);
    const pending = { key, place: 2 };
    assert.equal(read(pending).told, undefined);
    const stale = { ...pending, told: cached.told, again: NOW };
    assert.deepEqual(read({ ...stale, why: "offline" }), { why: "offline", again: NOW });
    for (const place of [1, 3]) {
      const mismatch = read({ ...stale, told: { rows: [{ ...pause, place }] } });
      assert.equal(mismatch.told, undefined);
      assert.ok(mismatch.why);
      assert.equal(mismatch.again, NOW);
    }
    const next = event("11:00", owner ? "coordinator.decision" : "forge.issue", state.name, state.for);
    const fresh = { rows: [pause, { ...next, place: 2 }], reviews: [] };
    const { rows, reviews } = read({ ...pending, told: fresh }).told;
    const { rounds, spent } = model.story(rows, reviews, NOW, model.task(all, key, STATUS));
    assert.deepEqual(told(rounds[0].steps), [
      [owner ? "Waits for the owner’s answer" : "Not ready", "", owner ? "1 h" : null, "1 h Dispatch paused"],
    ]);
    assert.deepEqual(spent, [{ what: "Waiting", ms: (owner ? 2 : 1) * 3_600_000 }]);
  }
});

test("withdrawal ends a pause or room wait even when re-entry has no state change", () => {
  const state = { name: "QUEUED", since: stamp("10:10") };
  const queue = { priority: false, created_at: "2026-12-20T00:00:00Z" };
  const withdrawn = model.task(docs(task(1, state)), "demo.1", STATUS);
  const ready = model.task(docs(task(1, state, { queue })), "demo.1", STATUS);
  assert.deepEqual([withdrawn.since, ready.since], [null, null]);
  for (const [reason, words] of [["hold", "Dispatch paused"], ["room", "for a free place"]]) {
    const rows = [
      { ...event("10:00", "coordinator.decision", "WAITING", reason), ...(reason === "hold" && { paused: true }) },
      { ...event("10:10", "forge.issue"), change: { from: "WAITING", to: "QUEUED" } },
    ];
    const story = (row) => {
      const { rounds, spent } = model.story(rows, [], NOW, row);
      assert.deepEqual(spent, [{ what: "Waiting", ms: 10 * 60_000 }]);
      if (row) assert.equal(rounds[0].steps[0].from, null);
      return told(rounds[0].steps);
    };
    const wait = `10 min ${words}`;
    assert.deepEqual(story(withdrawn), [["Not ready", "", null, wait]]);
    rows.push(event("11:00", "forge.issue"));
    assert.deepEqual(story(ready), [["In the queue", "", null, wait]]);
    assert.equal(model.timeline(rows)[1].change.to, "Idle");
    rows.push(event("11:30", "forge.issue", "DONE"));
    assert.deepEqual(story(null), [["Idle", "", null, wait], ["Closed", "", null, ""]]);
  }
});

test("a timeline is told in rounds, each step with its time, its waits and its result", () => {
  const rows = [
    event("06:10", "bridge.seat", "WAITING", "turn"),
    event("06:13", "bridge.turn", "CODING"),
    event("06:14", "bridge.note"),
    event("08:00", "bridge.turn", "WAITING", "build"),
    event("08:05", "builder.progress", "BUILDING"),
    event("08:14", "builder.built", "WAITING", "review", "pass ready demo"),
    event("08:30", "bridge.turn", "REVIEWING"),
    event("09:00", "roles.receipt", null, null, "findings"),
    event("09:01", "bridge.note", "WAITING", "turn"),
    event("09:21", "bridge.turn", "FIXING"),
    event("10:00", "bridge.turn", "WAITING", "review"),
    event("10:10", "bridge.turn", "REVIEWING"),
    // The turn's end can come before its receipt, and a build can run beside a review.
    event("10:15", "builder.built", null, null, "fail gate demo"),
    event("10:40", "bridge.turn", "WAITING", "queue"),
    event("10:40", "roles.receipt", null, null, "clean"),
  ];
  const finding = (thread, body) => ({ id: Number(thread), thread, body, path: "src/a.rs", line: 4, at: stamp("09:01") });
  const reviews = [
    { id: 1, verdict: "changes-requested", at: "2026-12-23T09:01:30Z", findings: [finding("7", "P1: a value is lost"), finding("7", "Mended.")] },
    { id: 1, verdict: "changes-requested", at: "2026-12-23T09:01:30Z", findings: [finding("9", "P2: no test")] },
    { id: 2, verdict: "approved", at: "2026-12-23T10:41:00Z", body: "clean" },
  ];
  const { rounds, spent } = model.story(rows, reviews, NOW);
  assert.deepEqual(rounds.map((r) => told(r.steps)), [[
    ["Written", "", "1 h 47 min", "3 min for its next turn to start"],
    ["Built", "passed", "9 min", "5 min for a build"],
    ["Reviewed", "changes asked for", "31 min", "16 min for a review"],
  ], [
    ["Corrected", "", "39 min", "20 min for its next turn to start"],
    ["Built", "failed", null, ""],
    ["Reviewed", "nothing found", "30 min", "10 min for a review"],
    ["Waits for its turn to land", "", "1 h 20 min", ""],
  ]]);
  assert.deepEqual(rounds.flatMap((r) => r.steps.filter((s) => s.now).map((s) => s.name)), ["WAITING"]);
  // The replies to a finding are not findings, and a review can be in two parts.
  assert.deepEqual(rounds[0].steps[2].reviews.map((r) => r.findings.map((f) => `${f.says} ${f.where}`)),
    [["P1: a value is lost src/a.rs:4", "P2: no test src/a.rs:4"]]);
  assert.deepEqual(rounds[1].steps.flatMap((s) => s.reviews), []);
  assert.deepEqual(spent.map((s) => [s.what, model.length(s.ms)]),
    [["Writing", "2 h 26 min"], ["Waiting", "2 h 14 min"], ["Review", "1 h 1 min"], ["Build and test", "9 min"]]);
});

test("a story ends with the landing, and one without events is empty", () => {
  const rows = [event("06:10", "bridge.turn", "LANDING"), event("06:20", "lander.landed", "DONE")];
  assert.deepEqual(model.story(rows, [], NOW).rounds.map((r) => told(r.steps)), [[["Landing tried", "", "10 min", ""], ["Landed", "", null, ""]]]);
  assert.deepEqual(model.story([], [], NOW), { rounds: [], spent: [] });
});

test("a question has its options, what it holds up and what came of its answer", () => {
  const ask = (id, more) => [`doc.owner.thread.${id}`, {
    id, kind: "question", title: `Title of ${id}`, state: "open", seat: "impl-demo#7", created_at: "20261223T100000Z", updated_at: "20261223T100000Z", ...more,
  }];
  const options = [{ label: "a", line: "Keep it", consequence: "Nothing changes." }, { label: "b", line: "Drop it" }];
  const answer = { choice: "accept", at: "20261223T110000Z", note: "but slowly" };
  const all = {
    ...docs(task(7, { name: "WAITING", for: "owner", since: "20261223T100000Z" }, { workers: WORKERS }), task(8, { name: "CODING", since: "20261223T100000Z" })),
    "doc.state.thread.demo.7": { issue_text: { title: "v3 kit: a clock" } },
    ...Object.fromEntries([
      ask("q-1", { created_at: "20261223T080000Z", issue: "demo#8" }),
      ask("q-2", { issue: "demo#7", question: "Keep `it`?", options, suggested: "a", reason: "It works." }),
      ask("q-3", { state: "answered", updated_at: "20261223T113000Z", options, suggested: "b",
        answer: { ...answer, taken_by: "impl-demo#7", taken_at: "20261223T110200Z" },
        messages: [{ sender: "owner", at: "20261223T110000Z", body: "b" }, { sender: "impl-demo#7", at: "20261223T113000Z", body: "It is gone.", outcome: true }] }),
      ask("q-4", { state: "answered", answer: { choice: "option", option: "a", at: "20261223T110000Z", dropped: "the seat was cleared" }, options }),
      ask("q-5", { state: "withdrawn", updated_at: "20261223T090000Z" }),
      ask("q-6", { state: "answered", updated_at: "20261223T080000Z", answer: { choice: "other", text: "Ask me later", at: "20261223T080000Z" } }),
      ask("c-7", { kind: "conversation" }),
    ]),
  };
  const { open, over } = model.questions(all, STATUS);
  // The one that holds up a task comes before the older one.
  assert.deepEqual(open.map((q) => [q.id, q.holds]), [["q-2", true], ["q-1", false]]);
  assert.deepEqual([open[0].asks, open[0].about.says, open[0].about.key], ["Keep `it`?", "A clock", "demo.7"]);
  assert.deepEqual(open[0].options.map((o) => [o.label, o.best]), [["a", true], ["b", false]]);
  assert.deepEqual(over.map((q) => [q.id, q.answer, q.ended, q.became.map((b) => b.says)]), [
    ["q-3", "b: Drop it. but slowly", "", ["Received", "Taken by impl-demo#7", "It is gone."]],
    ["q-4", "a: Keep it", "", ["Received", "Nobody takes it: the seat was cleared"]],
    ["q-5", "", "Withdrawn by the seat that asked", []],
    ["q-6", "Ask me later", "", ["Received", "Still on its way to who asked"]],
  ]);
  // The option is named, also the recommended one, and half an answer is none.
  const sent = (draft) => model.reply(open[0], draft);
  assert.deepEqual(sent({ choice: "option a", text: "left over", note: " but slowly " }), { send: { choice: "option", option: "a", note: "but slowly" }, says: "a" });
  assert.deepEqual(sent({ choice: "reject" }).send, { choice: "reject" });
  assert.deepEqual(sent({ choice: "other", text: " Ask me later ", note: "left over" }).send, { choice: "other", text: "Ask me later" });
  assert.deepEqual([undefined, { choice: "option z" }, { choice: "other", text: " " }].map((d) => sent(d).send), [undefined, undefined, undefined]);
  assert.deepEqual(model.found(over, " GONE  drop ").map((q) => q.id), ["q-3"]);
  assert.equal(model.found(over, "").length, 4);
});

test("an account in short has its even pace, its workers and whether it is spent", () => {
  const bucket = (window, used_pct, resets_at, scope = "all") => ({ scope, window, used_pct, ...(resets_at && { resets_at }) });
  const account = (login, buckets, more) => [`doc.usage.account.${login}`, { runtime: "claude", account: login, login, host: "host-a", observed_at: "20261223T115900Z", buckets, ...more }];
  const works = (n, account, state = "CODING") => task(n, { name: state, since: "20261223T100000Z" }, { workers: [{ worker: { role: "impl" }, account, model: "m" }] });
  const all = {
    ...docs(works(1, "a"), works(2, "a"), works(3, "a", "DONE"), works(4, "b")),
    ...Object.fromEntries([
      // The week ends in 42 of its 168 hours.
      account("a", [bucket("5h", 20, "20261223T140000Z"), bucket("week", 50, "20261225T060000Z")], { forecast: [{ scope: "all", window: "week", spent_at: "20261226T000000Z" }] }),
      account("b", [bucket("5h", 100, "20261223T140000Z"), bucket("week", 60, "20261225T060000Z"), bucket("week", 100, "20261225T060000Z", "opus")]),
      account("c", [bucket("month", 90)], { forecast: [{ scope: "all", window: "month", spent_at: "20261224T000000Z" }] }),
      account("d", [], { limit_reached: "primary" }),
      account("e", [bucket("week", 100, "20261223T110000Z")]),
    ]),
  };
  const rows = model.allowances(all, NOW);
  assert.deepEqual(rows.map((x) => [x.name, x.main?.name, x.pace, x.workers, x.spent, x.until, x.soon]), [
    // It lasts beyond its reset, so nothing is said of the forecast.
    ["a", "Week", 75, 2, false, null, null],
    // One model's window does not spend the account.
    ["b", "Week", 75, 1, true, "20261223T140000Z", null],
    ["c", "Month", null, 0, false, null, "20261224T000000Z"],
    ["d", undefined, null, 0, true, null, null],
    // Read before its reset, which has passed.
    ["e", "Week", null, 0, false, null, null],
  ]);
  assert.deepEqual(rows[1].others.map((w) => w.name), ["5 hours", "Week, opus"]);
  // Without doc.coordinator.accounts, eligibility is not stated.
  assert.ok(rows.every((x) => x.work === null));
  assert.ok(model.accounts(all).every((x) => x.work === null));
  // A second later the mark is where it was.
  assert.deepEqual(model.allowances(all, NOW + 1000), rows);
});

test("each account has its work eligibility and refusal cause from doc.coordinator.accounts", () => {
  const usage = (id, runtime, login, more = {}) => [
    `doc.usage.account.${id}`,
    {
      runtime, account: id.split(".").at(-1), login, host: "build-1",
      observed_at: "20261223T115900Z",
      buckets: [{ scope: "all", window: "week", used_pct: 40, resets_at: "20261225T060000Z" }],
      ...more,
    },
  ];
  const all = {
    ...Object.fromEntries([
      usage("claude.111111111111", "claude", "claude-ok"),
      usage("claude.0123456789ab", "claude", "claude-a"),
      usage("claude.3456789abcde", "claude", "claude-b", { host: "build-2" }),
      usage("claude.999999999999", "claude", "claude-unlisted"),
      usage("codex.123456789abc", "codex", "codex-a", { host: "build-2" }),
      usage("codex.456789abcdef", "codex", "codex-b", { label: "Second" }),
      usage("codex.56789abcdef0", "codex", "codex-c", { host: "build-2" }),
      usage("agy.23456789abcd", "agy", "agy-a"),
      usage("kimi.6789abcdef01", "kimi", "kimi-b", { host: "build-2" }),
    ]),
    "doc.coordinator.accounts": {
      accounts: {
        "claude-ok": {
          host: "build-1", runtime: "claude", usage: "claude.111111111111", open: true, workers: 1, limit: 4,
          models: { "claude-haiku-5-5": { open: true, workers: 1, limit: 2, stops: [{ scope: "all", window: "week", stop_at_pct: 80 }] } },
        },
        "claude-a": {
          host: "build-1", runtime: "claude", usage: "claude.0123456789ab", open: true, workers: 3, limit: 5,
          models: {
            "claude-opus-5-6": {
              open: false, cause: "stop", until: "20261225T060000Z", detail: "all week is 66% used (rotation limit 65%)",
              scope: "all", window: "week", stop_at_pct: 65, workers: 2,
              stops: [{ scope: "all", window: "5h", stop_at_pct: 90 }, { scope: "all", window: "week", stop_at_pct: 65 }],
            },
            "claude-haiku-5-5": { open: true, workers: 1, limit: 2, stops: [{ scope: "all", window: "week", stop_at_pct: 80 }] },
          },
        },
        "claude-b": {
          host: "build-2", runtime: "claude", usage: "claude.3456789abcde", open: false, cause: "off",
          detail: "no row of the mix offers it", workers: 1, models: {},
        },
        "codex-a": {
          host: "build-2", runtime: "codex", usage: "codex.123456789abc", open: false, cause: "full",
          detail: "account limit", workers: 4, limit: 4,
          models: { "gpt-6.2-sol": { open: false, cause: "full", detail: "account limit", workers: 4 } },
        },
        "codex-b": {
          host: "build-1", runtime: "codex", usage: "codex.456789abcdef", open: false, cause: "hold",
          until: "20261223T200000Z", detail: "disk check", workers: 1,
          models: { "gpt-6.2-sol": { open: false, cause: "hold", until: "20261223T200000Z", detail: "disk check", workers: 1 } },
        },
        "codex-c": {
          host: "build-2", runtime: "codex", usage: "codex.56789abcdef0", open: false, cause: "reserved",
          until: "20261224T000000Z", detail: "account reserved", workers: 0, models: {},
        },
        "agy-a": {
          host: "build-1", runtime: "agy", usage: "agy.23456789abcd", open: false, cause: "spent",
          until: "20261223T180000Z", detail: "account spent", scope: "gemini", window: "5h", workers: 0,
          models: { "gemini-4-neon": { open: false, cause: "spent", until: "20261223T180000Z", detail: "account spent", scope: "gemini", window: "5h", workers: 0 } },
        },
        "kimi-a": {
          host: "build-1", runtime: "kimi", open: false, cause: "unread", detail: "no collected usage", workers: 0,
          models: { "kimi-code/k3.1-pro": { open: false, cause: "unread", detail: "no collected usage", workers: 0 } },
        },
        "kimi-b": {
          host: "build-2", runtime: "kimi", usage: "kimi.6789abcdef01", open: false, cause: "signed-out",
          detail: "signed-out", workers: 0,
          models: { "kimi-code/k3.1-pro": { open: false, cause: "signed-out", detail: "signed-out", workers: 0 } },
        },
      },
    },
  };
  const by = Object.fromEntries(model.accounts(all).map((x) => [x.name, x]));
  const summary = (name) => {
    const w = by[name].work;
    return [w.open, w.cause, w.says, w.mark, w.until, w.reason, w.workers, w.limit];
  };
  assert.deepEqual(summary("claude-ok"), [true, null, "Takes work", "good", null, "", 1, 4]);
  assert.deepEqual(summary("claude-a"), [true, null, "Takes work (1 of 2 models)", "good", null, "claude-opus-5-6: stopped by rules", 3, 5]);
  assert.deepEqual(by["claude-a"].work.models.map((m) => [m.name, m.open, m.says, m.mark, m.until, m.reason, m.workers, m.limit, m.stops]), [
    ["claude-haiku-5-5", true, "Takes work", "good", null, "", 1, 2, [{ name: "Week", stop: 80 }]],
    ["claude-opus-5-6", false, "Stopped by rules", "warn", "20261225T060000Z", "all week is 66% used (rotation limit 65%)", 2, null, [{ name: "5 hours", stop: 90 }, { name: "Week", stop: 65 }]],
  ]);
  assert.deepEqual(summary("claude-b"), [false, "off", "Off", "", null, "no row of the mix offers it", 1, null]);
  assert.deepEqual(summary("codex-a"), [false, "full", "Full", "", null, "account limit", 4, 4]);
  // Label stays on the card while login is preserved on `work`.
  assert.equal(by.Second.login, "codex-b");
  assert.equal(by.Second.work.name, "codex-b");
  assert.deepEqual(summary("Second"), [false, "hold", "Held", "warn", "20261223T200000Z", "disk check", 1, null]);
  assert.deepEqual(summary("codex-c"), [false, "reserved", "Reserved", "warn", "20261224T000000Z", "account reserved", 0, null]);
  assert.deepEqual(summary("agy-a"), [false, "spent", "Spent", "bad", "20261223T180000Z", "5 hours, gemini: account spent", 0, null]);
  // An account in doc.coordinator.accounts with no usage reading yet is still surfaced.
  assert.deepEqual([by["kimi-a"].runtime, by["kimi-a"].host, by["kimi-a"].read, by["kimi-a"].windows], ["kimi", "build-1", null, []]);
  assert.deepEqual(summary("kimi-a"), [false, "unread", "No current reading", "warn", null, "no collected usage", 0, null]);
  assert.deepEqual(summary("kimi-b"), [false, "signed-out", "Signed out", "bad", null, "Sign kimi-b in again on build-2", 0, null]);
  assert.equal(by["kimi-b"].work.models[0].reason, "");
  assert.equal(by["claude-unlisted"].work, null);
  // Lost sign-ins remain in the top "For a person" section.
  assert.deepEqual(forPerson(all).signIns, [{ name: "kimi-b", act: "Sign kimi-b in again on build-2" }]);

  // Allowances carries eligibility, login for labelled accounts, coordinator worker counts, and accounts with no reading yet.
  const short = Object.fromEntries(model.allowances(all, NOW).map((x) => [x.name, x]));
  assert.deepEqual([short["claude-a"].workers, short["claude-a"].work.limit, short["claude-a"].work.says], [3, 5, "Takes work (1 of 2 models)"]);
  assert.deepEqual([short["codex-a"].workers, short["codex-a"].work.limit, short["codex-a"].work.says], [4, 4, "Full"]);
  assert.deepEqual([short.Second.login, short.Second.work.name, short.Second.work.cause], ["codex-b", "codex-b", "hold"]);
  assert.deepEqual([short["agy-a"].work.until, short["agy-a"].work.says], ["20261223T180000Z", "Spent"]);
  assert.deepEqual([short["kimi-a"].main, short["kimi-a"].read, short["kimi-a"].workers, short["kimi-a"].work.cause], [null, null, 0, "unread"]);
});

test("both coordinator logins show the shared vendor windows regardless of the writer", () => {
  const usage = "claude.aaaaaaaaaaaa";
  const key = `doc.usage.account.${usage}`;
  const resets = "20261225T060000Z";
  const spent = "20261224T000000Z";
  const reading = {
    runtime: "claude", account: "aaaaaaaaaaaa", label: "Shared", observed_at: "20261223T115900Z",
    buckets: [{ scope: "all", window: "week", used_pct: 75, resets_at: resets }],
    forecast: [{ scope: "all", window: "week", spent_at: spent }],
  };
  const entry = (host, open, workers, stop) => ({
    host, runtime: "claude", usage, open, workers, ...(open ? {} : { cause: "stop" }),
    models: { opus: { open, workers, stops: [{ scope: "all", window: "week", stop_at_pct: stop }] } },
  });
  const docs = {
    "doc.coordinator.accounts": { accounts: {
      "login-a": entry("build-1", true, 1, 85),
      "login-b": entry("build-2", false, 2, 70),
      "login-c": { host: "build-3", runtime: "claude", usage: "claude.bbbbbbbbbbbb", open: true },
    } },
    "doc.usage.account.claude.bbbbbbbbbbbb": {
      ...reading, account: "bbbbbbbbbbbb", label: "unrelated", login: "login-c", host: "build-3",
      buckets: [{ scope: "all", window: "week", used_pct: 10 }], forecast: [],
    },
  };
  let ids;
  for (const [login, host] of [["login-a", "build-1"], ["login-b", "build-2"]]) {
    docs[key] = { ...reading, login, host };
    const rows = model.accounts(docs);
    assert.deepEqual(rows.map((row) => row.name), ["login-a", "login-b", "unrelated"]);
    const [a, b, other] = rows;
    assert.equal(new Set(rows.map((row) => row.id)).size, rows.length);
    const sharedIds = [a.id, b.id];
    ids ??= sharedIds;
    assert.deepEqual(sharedIds, ids);
    const window = { name: "Week", used: 75, resets, spent };
    for (const row of [a, b]) {
      assert.deepEqual(row.windows, [window]);
      assert.equal(row.work.name, row.name);
    }
    assert.deepEqual([a.host, a.work.open, a.work.models[0].stops], ["build-1", true, [{ name: "Week", stop: 85 }]]);
    assert.deepEqual([b.host, b.work.cause, b.work.models[0].stops], ["build-2", "stop", [{ name: "Week", stop: 70 }]]);
    assert.deepEqual([other.work.name, other.windows[0].used], ["login-c", 10]);
    const short = model.allowances(docs, NOW).slice(0, 2);
    assert.deepEqual(short.map((row) => [row.main.used, row.soon, row.workers]), [[75, spent, 1], [75, spent, 2]]);
  }
  docs[key].replaced_by = "bbbbbbbbbbbb";
  const [a, b, other] = model.accounts(docs);
  assert.deepEqual([a.id, b.id], ids);
  assert.deepEqual([a.read, a.windows, a.work.open, b.read, b.windows, b.work.cause], [null, [], true, null, [], "stop"]);
  assert.equal(other.windows[0].used, 10);
  assert.deepEqual(model.allowances(docs, NOW).slice(0, 2).map((row) => row.main), [null, null]);
});

test("conflicting or unreferenced readings stay separate, past end times drop on Now, and unknown causes stay as stated", () => {
  const all = {
    // Shared vendor document whose reading now belongs to login-b on build-2 while login-a still points at it.
    "doc.usage.account.claude.aaaaaaaaaaaa": {
      runtime: "claude", account: "aaaaaaaaaaaa", login: "login-b", label: "Shared", host: "build-2",
      observed_at: "20261223T115900Z", buckets: [{ scope: "all", window: "week", used_pct: 20, resets_at: "20261225T060000Z" }],
    },
    // Old reading on another host for an account whose coordinator entry omits `usage`.
    "doc.usage.account.codex.bbbbbbbbbbbb": {
      runtime: "codex", account: "bbbbbbbbbbbb", login: "codex-z", label: "Label Z", host: "build-1",
      observed_at: "20261223T115900Z", buckets: [],
    },
    // Usage key matches by runtime.account with matching login, host and runtime; also preserves limit_reached and forecast.
    "doc.usage.account.codex.custom": {
      runtime: "codex", account: "cccccccccccc", login: "codex-f", host: "build-2",
      observed_at: "20261223T115900Z", limit_reached: "primary", buckets: [],
    },
    "doc.usage.account.codex.dddddddddddd": {
      runtime: "codex", account: "dddddddddddd", login: "codex-h", label: "codex-h", host: "build-2",
      observed_at: "20261223T115900Z",
      buckets: [{ scope: "all", window: "week", used_pct: 80, resets_at: "20261225T060000Z" }],
      forecast: [{ scope: "all", window: "week", spent_at: "20261224T000000Z" }],
    },
    // Replaced usage doc whose key matches a coordinator account name must not leak into it.
    "doc.usage.account.kimi-a": {
      runtime: "kimi", account: "000000000000", login: "kimi-a", host: "build-1",
      observed_at: "20261223T115900Z", replaced_by: "111111111111",
      buckets: [{ scope: "all", window: "week", used_pct: 99 }],
    },
    "doc.coordinator.accounts": {
      accounts: {
        "login-a": { host: "build-1", runtime: "claude", usage: "claude.aaaaaaaaaaaa", open: false, cause: "hold", detail: "maintenance", workers: 0, models: {} },
        "codex-z": { host: "build-2", runtime: "codex", open: false, cause: "signed-out", workers: 0, models: {} },
        "codex-f": { host: "build-2", runtime: "codex", usage: "codex.cccccccccccc", open: false, cause: "full", detail: "account limit", workers: 2, limit: 2, models: {} },
        "codex-h": { host: "build-2", runtime: "codex", usage: "codex.dddddddddddd", open: false, cause: "hold", detail: "check", workers: 1, models: {} },
        "kimi-a": { host: "build-1", runtime: "kimi", open: false, cause: "stop", until: "20261223T110000Z", scope: "all", window: "week", stop_at_pct: 65, workers: 0, models: {} },
        "other-a": { host: "build-1", runtime: "claude", open: false, cause: "cooldown", detail: "cooling down", workers: 0, models: {} },
      },
    },
  };
  const rows = model.accounts(all);
  const by = Object.fromEntries(rows.map((x) => [x.name, x]));
  // login-a's hold is not attached to login-b's shared usage document.
  assert.deepEqual([by.Shared.login, by.Shared.host, by.Shared.work], ["login-b", "build-2", null]);
  assert.deepEqual([by["login-a"].host, by["login-a"].read, by["login-a"].windows, by["login-a"].work.cause], ["build-1", null, [], "hold"]);
  // Absent `usage` does not attach to an unreferenced reading on another host.
  assert.deepEqual([by["Label Z"].login, by["Label Z"].host, by["Label Z"].work], ["codex-z", "build-1", null]);
  assert.deepEqual([by["codex-z"].host, by["codex-z"].read, by["codex-z"].work.reason], ["build-2", null, "Sign codex-z in again on build-2"]);
  // runtime.account match pairs when login, host and runtime agree; identical label and login are not duplicated.
  assert.deepEqual([by["codex-f"].work.cause, by["codex-f"].limit], ["full", "primary"]);
  assert.deepEqual([by["codex-h"].login, by["codex-h"].work.cause], ["", "hold"]);
  assert.deepEqual([by["kimi-a"].read, by["kimi-a"].windows, by["kimi-a"].work.until, by["kimi-a"].work.reason], [null, [], "20261223T110000Z", "Week, stop at 65%"]);
  assert.deepEqual([by["other-a"].work.says, by["other-a"].work.mark, by["other-a"].work.reason], ["cooldown", "", "cooling down"]);

  const short = Object.fromEntries(model.allowances(all, NOW).map((x) => [x.name, x]));
  // Usage spent/forecast warnings stay available alongside closed work causes.
  assert.deepEqual([short["codex-f"].spent, short["codex-f"].work.cause], [true, "full"]);
  assert.deepEqual([short["codex-h"].soon, short["codex-h"].work.cause], ["20261224T000000Z", "hold"]);
  // End time that has already passed is not shown on Now, and replaced usage buckets are ignored.
  assert.deepEqual([short["kimi-a"].main, short["kimi-a"].work.until], [null, null]);
});

test("a host with builder records alone shows its running and finished builds", () => {
  const docs = {
    "doc.builder.build.running": build("running", { host: "build-only", unit: "kit" }),
    "doc.builder.build.finished": build("finished", {
      host: "build-only", unit: "forge", purpose: "ready", status: "pass", ended_at: "20261223T115900Z",
    }),
  };
  const [machine] = model.machines(docs, NOW);
  assert.equal(machine.host, "build-only");
  assert.deepEqual(machine.activity.map((a) => [a.id, a.kind, a.status, a.current]), [
    ["running", "Build", "Runs", true],
    ["finished", "Build", "pass", false],
  ]);
  assert.deepEqual(machine.activity.map((a) => [a.of, a.why]), [["demo, kit", "to land"], ["demo, forge", "for a review"]]);
  assert.deepEqual(model.runs(docs, STATUS).map((r) => r.id), ["running"]);
  assert.deepEqual([machine.at, machine.silent, machine.usage], [undefined, true, false]);
});

test("a machine without history_every_s keeps its current figures and draws no history", () => {
  const load = {
    host: "a", at: "20261223T120000Z", every_s: 30, now: { cpu_pct: 37 },
    history: [
      { at: "20261223T100000Z", cpu_pct: 10 },
      { at: "20261223T110000Z", cpu_pct: 80 },
    ],
  };
  const [machine] = model.machines({ "doc.bridge.load.a": load }, NOW);
  assert.equal(machine.cpu.share, 37);
  assert.deepEqual(machine.past, []);
});

test("a machine has its last figures, and none once it is silent", () => {
  const load = (host, at, more) => [`doc.bridge.load.${host}`, { host, at, every_s: 30, ...more }];
  const GB = 1e9;
  const past = (hour, more) => ({ at: `20261223T${hour}00Z`, ...more });
  const all = Object.fromEntries([
    load("b", "20261223T115830Z", {
      now: { cpu_pct: 37.5, cores: 128, load_1: 51.25, load_5: 48, load_15: 40, mem_used_bytes: 70 * GB, mem_total_bytes: 196 * GB,
        disk_used_bytes: 1500 * GB, disk_total_bytes: 3900 * GB, disk_bytes_per_s: 73_400_320 },
      history_every_s: 600,
      history: [past("1000", { cpu_pct: 10, mem_used_bytes: 98 * GB }), past("1010", { cpu_pct: 80 }), past("1020", { mem_used_bytes: 49 * GB }),
        past("1030", { cpu_pct: 30 }), past("1100", { cpu_pct: 20 })],
    }),
    load("a", "20261223T115829Z", { now: { cpu_pct: 99, load_1: 1, load_5: 1, load_15: 1 } }),
    load("c", "20261223T120000Z", {}),
  ]);
  const [a, b, c] = model.machines(all, NOW);
  assert.deepEqual([a.host, a.silent, a.cpu, a.loads], ["a", true, null, ""]);
  assert.deepEqual([b.silent, b.cpu, b.memory.says, b.disks, b.named, b.loads],
    [false, { share: 37.5, says: "of 128 cores" }, "70 of 196 GB", [{ name: "Disk", used: { share: (100 * 1500) / 3900, says: "1.5 of 3.9 TB" }, busy: null, rate: "73 MB/s" }], false, "51.3, 48.0, 40.0"]);
  assert.deepEqual([c.silent, c.cpu, c.memory, c.past], [false, null, null, []]);
  // A row without the figure and a row that is not there both break the line.
  const [cpu, memory] = b.past;
  assert.deepEqual(cpu.pieces.map((x) => x.map((p) => p.share)), [[10, 80], [30], [20]]);
  assert.deepEqual([cpu.most.share, memory.points.map((p) => p.share)], [80, [50, 25]]);
  assert.equal(model.nearest(cpu.points, 0.2).share, 80);
  assert.deepEqual([model.bytes(0), model.bytes(0, 5 * GB), model.bytes(999)], ["0 B", "0.0 of 5.0 GB", "999 B"]);
});

test("each volume that a machine names has its own figures and its own past", () => {
  const volume = (name, used_bytes, busy_pct, more) => ({ name, used_bytes, busy_pct, bytes_per_s: 2e6, ...more });
  const load = (at, volumes) => ({ "doc.bridge.load.a": {
    host: "a", at, every_s: 30, now: { disk_used_bytes: 1, disk_total_bytes: 2, disk_busy_pct: 3, volumes }, history_every_s: 600,
    history: [
      { at: "20261223T113000Z", disk_busy_pct: 50 },
      { at: "20261223T114000Z", disk_busy_pct: 50, volumes: [volume("system", 10e9, 1), volume("builds", 400e9, 60)] },
      { at: "20261223T115000Z", disk_busy_pct: 50, volumes: [volume("builds", 600e9, 80), volume("system", 10e9, 2)] },
    ],
  } });
  const named = [volume("system", 10e9, 4, { total_bytes: 100e9 }), { name: "builds", used_bytes: 700e9, total_bytes: 1000e9 }];
  const [m] = model.machines(load("20261223T120000Z", named), NOW);
  assert.equal(m.named, true);
  assert.deepEqual(m.disks, [
    { name: "system", used: { share: 10, says: "10 of 100 GB" }, busy: 4, rate: "2.0 MB/s" },
    { name: "builds", used: { share: 70, says: "0.7 of 1.0 TB" }, busy: null, rate: "" },
  ]);
  assert.deepEqual(m.past.map((line) => [line.id, line.name, line.points.map((p) => p.share)]), [
    ["used-system", "system, in use", [10, 10]], ["busy-system", "system, busy", [1, 2]],
    ["used-builds", "builds, in use", [40, 60]], ["busy-builds", "builds, busy", [60, 80]],
  ]);
  // One that names none, as before there were names, has the work root's.
  for (const none of [undefined, []]) {
    const [old] = model.machines(load("20261223T120000Z", none), NOW);
    assert.deepEqual([old.named, old.disks.map((d) => [d.name, d.used.share, d.busy]), old.past.map((line) => line.name)],
      [false, [["Disk", 50, 3]], ["Disk busy"]]);
  }
  const [silent] = model.machines(load("20261223T110000Z", named), NOW);
  assert.deepEqual([silent.silent, silent.named, silent.disks], [true, false, []]);
});

test("the hub's store has the level that its machine states, and stays, as old, once that is silent", () => {
  const NEW = "20261223T120000Z";
  const OLD = "20261223T115829Z";
  const store = (hub_store, at = NEW) => model.machines({ "doc.bridge.load.a": { host: "a", at, every_s: 30, hub_store } }, NOW)[0].store;
  const of = (level, used_bytes = 14_700_000_000) => ({ used_bytes, limit_bytes: 68_719_476_736, level });
  assert.deepEqual(store(of("ok")), { share: 21, says: "15 of 69 GB", mark: "", level: "ok", old: null });
  // Not by the figures: with other limits in force the same use has another level.
  assert.deepEqual(["ok", "warn", "fail"].map((level) => store(of(level))).map((s) => [s.share, s.mark, s.level]),
    [[21, "", "ok"], [21, "warn", "▲ Getting full"], [21, "bad", "✕ Too full: a full hub refuses every write"]]);
  // Under a limit is not shown as at it, and more than all is said.
  assert.deepEqual([store(of("warn", 58_400_000_000)).share, store(of("fail", 70_000_000_000)).share], [84, 101]);
  assert.equal(store(undefined), null);
  assert.equal(store(undefined, OLD), null);
  const [silent] = model.machines({ "doc.bridge.load.a": { host: "a", at: OLD, every_s: 30, now: { cpu_pct: 9 }, hub_store: of("fail") } }, NOW);
  assert.deepEqual([silent.silent, silent.cpu, silent.store.share, silent.store.mark, silent.store.old], [true, null, 21, "bad", OLD]);
});

test("each way of working has whom it is for, its thread and its earlier versions", () => {
  const line = (text, more = {}) => ({ text, roles: ["all"], ...more });
  const [first, second] = [line("Short."), line("Short: the decision first.", { roles: ["deputy", "architect"], thread: "c-39830001", at: "20261223T100000Z" })];
  const all = {
    "doc.rules.rules": { ways: { short: second, plain: line("Plain words.") } },
    "doc.owner.thread.c-39830001": { id: "c-39830001", kind: "conversation", title: "How to write" },
  };
  const past = {
    short: [{ at: "20261221T100000Z", line: first }, { at: "20261223T100100Z", line: second }],
    old: [{ at: "20261220T100000Z", line: line("No tables.") }, { at: "20261222T100000Z", line: null }],
  };
  const { lines, gone, full } = model.ways(all, past);
  assert.deepEqual(lines.map((l) => [l.id, l.roles, l.thread?.title, l.earlier.map((v) => [v.text, v.from])]), [
    ["short", ["deputy", "architect"], "How to write", [["Short.", Date.UTC(2026, 11, 21, 10)]]],
    ["plain", ["every role that writes to you"], undefined, []],
  ]);
  assert.deepEqual(gone.map((g) => [g.id, g.out, g.earlier.map((v) => v.text)]), [["old", Date.UTC(2026, 11, 22, 10), ["No tables."]]]);
  assert.equal(full, false);
  // The archive can be one change behind the rules.
  const behind = model.ways({ "doc.rules.rules": { ways: {} } }, { short: past.short });
  assert.deepEqual(behind.gone.map((g) => [g.out, g.earlier.map((v) => v.text)]), [[null, ["Short: the decision first.", "Short."]]]);
  // A removed line with an open draft or notice stays under Taken out without archive history.
  const kept = model.ways({ "doc.rules.rules": { ways: { plain: line("Plain words.") } } }, undefined, ["short", "plain", "short"]);
  assert.deepEqual(kept.gone, [{ id: "short", masked: false, out: null, earlier: [] }]);
  const most = Object.fromEntries(Array.from({ length: model.MOST_WAYS }, (_, i) => [`w${i}`, first]));
  assert.equal(model.ways({ "doc.rules.rules": { ways: most } }).full, true);
  assert.deepEqual(model.ways({}), { lines: [], gone: [], full: false });
  // Masked way ids stay aligned between live and archive regardless of which id is removed.
  const [idA, idB] = ["[redacted]#111111111111", "[redacted]#222222222222"];
  const [firstA, firstB] = [line("A."), line("Other.")];
  for (const keepFirst of [true, false]) {
    const [keptId, keptInit, goneId, goneInit] = keepFirst
      ? [idA, firstA, idB, firstB]
      : [idB, firstB, idA, firstA];
    const joined = model.ways(
      { "doc.rules.rules": { ways: { [keptId]: second, short: first } } },
      {
        [keptId]: [{ at: "20261221T100000Z", line: keptInit }, { at: "20261222T100000Z", line: second }],
        [goneId]: [{ at: "20261221T100000Z", line: goneInit }, { at: "20261222T100000Z", line: null }],
        old: past.old,
      },
    );
    assert.deepEqual(
      joined.lines.map((l) => [l.id, l.masked, l.earlier.map((v) => v.text)]),
      [[keptId, true, [keptInit.text]], ["short", false, []]],
    );
    assert.deepEqual(
      joined.gone.map((g) => [g.id, g.masked, g.earlier.map((v) => v.text)]),
      [[goneId, true, [goneInit.text]], ["old", false, ["No tables."]]],
    );
  }
});

test("a line is one line, for somebody, and keeps the thread where it began", () => {
  const shown = { text: "Short.", roles: ["architect", "deputy"], thread: "c-39830001", at: "20261223T100000Z" };
  assert.deepEqual(model.way({ text: " Short,\n and  plain. ", roles: ["deputy"], shown }).line, { text: "Short, and plain.", roles: ["deputy"], thread: "c-39830001" });
  assert.deepEqual(model.way({ text: "New.", roles: ["deputy", "all"] }).line, { text: "New.", roles: ["all"] });
  const none = [undefined, { text: " ", roles: ["all"] }, { text: "x", roles: [] }, { text: "x".repeat(201), roles: ["all"] }, { text: "Short.", roles: ["deputy", "architect"], shown }];
  assert.deepEqual(none.map((d) => model.way(d).why), ["Write the line first.", "Write the line first.", "Choose whom it is for.", "A line has at most 200 characters. This one has 201.", "Nothing is changed yet."]);
});

test("a tap on Send compares what is written with the line that stands", () => {
  const old = { text: "Short.", roles: ["deputy"], thread: "c-39830001", at: "20261223T100000Z" };
  const other = { ...old, text: "Other." };
  const draft = { text: " Mine. ", roles: ["deputy"], shown: old };
  const line = { text: "Mine.", roles: ["deputy"], thread: "c-39830001" };
  assert.deepEqual(model.sending(draft, old), { line });
  // The reply was lost, and the change was made.
  assert.deepEqual(model.sending(draft, { ...line, at: "20261224T100000Z" }), { taken: true });
  const after = (d, stands) => {
    const { keep, why, ...rest } = model.sending(d, stands);
    assert.deepEqual(rest, {});
    return [why, model.sending({ ...d, ...keep }, stands).line];
  };
  const [changed, again] = after(draft, other);
  assert.match(changed, /changed meanwhile/);
  assert.deepEqual(again, line);
  // Taken out meanwhile: it is added again with its thread, if there is room.
  const [out, added] = after(draft, null);
  assert.match(out, /taken out meanwhile/);
  assert.deepEqual(added, line);
  assert.match(model.sending({ ...draft, shown: null }, null, true).why, /All 60 lines are in use/);

  // A new line whose first try was made, with a lost reply, and which was then corrected.
  const stands = { text: "Mine.", roles: ["deputy"], at: "20261224T100000Z" };
  const fresh = { id: "w-1", text: "Mine.", roles: ["deputy"], shown: null };
  assert.deepEqual(model.sending(fresh, stands), { taken: true });
  const [did, correct] = after({ ...fresh, text: "Mine, corrected." }, stands);
  assert.match(did, /did add this line/);
  assert.deepEqual(correct, { text: "Mine, corrected.", roles: ["deputy"] });
});

const proposed = (id, act, more) => ({ id, act, at: "20261223T100000Z", sentence: `Do ${id}.`, note: "n-1", state: "waiting", ...more });
const talk = (id, proposals, more) => ({ [`doc.owner.thread.${id}`]: {
  id, kind: "conversation", title: id, state: "open", seat: "deputy", created_at: "20261223T100000Z", updated_at: "20261223T100000Z", proposals, ...more,
} });
const ruled = (id, now, then, more) => proposed(id, "rule", { shows: { key: "tasks_in_hand", now, then }, request: { kind: "req.rules.set", body: { key: "tasks_in_hand", value: then } }, ...more });
const ended = (at, more) => ({ state: "done", by: "tap", ended_at: at, ...more });
const said = (card) => card.facts.map((f) => [f.name, f.says]);

test("a card has the sentence, and what unit owner read itself", () => {
  const forge = (body) => ({ request: { kind: "req.forge.write", body: { repo: "demo", ...body } } });
  const all = talk("c-1", [
    ruled("rule", 6, 8),
    proposed("map", "rule", { shows: { key: "powers.task", now: null, then: { asked: "tap", alone: "never" } } }),
    proposed("task", "task", { ...forge({ op: "create_issue" }), shows: { title: "Keep the log", text: "It is gone." } }),
    proposed("words", "task", { ...forge({ op: "post_comment", number: 12 }), shows: { text: "More." } }),
    proposed("land", "land", { shows: { repo: "demo", pr: 16, head: "1f0d3c4b5a69788796a5b4c3d2e1f00112233445", title: "The new day" } }),
    proposed("first", "priority", { ...forge({ op: "add_label", number: 12 }), shows: { now: false } }),
    proposed("last", "priority", forge({ op: "remove_label", number: 12 })),
    proposed("stop", "end_run", { request: { kind: "req.bridge.run", body: { turn: "t-1", decision: { action: "end" } } } }),
    proposed("on", "end_run", { request: { kind: "req.bridge.run", body: { turn: "t-1", decision: { action: "go-on", after_secs: 600 } } } }),
    proposed("unread", "rule", { request: { kind: "req.rules.set", body: { key: "k", value: 5 } } }),
    proposed("pass", "pass", { to: "architect", message: "m-1" }),
  ], { messages: [{ id: "m-1", sender: "owner", at: "20261223T100000Z", body: "Has it a zone?" }] });
  const { open } = model.proposals(all, STATUS, NOW);
  const by = Object.fromEntries(open.map((p) => [p.id, p]));
  assert.deepEqual([by.rule.sentence, said(by.rule)], ["Do rule.", [["Key", "tasks_in_hand"], ["Now", "6"], ["Then", "8"]]]);
  assert.deepEqual(said(by.map), [["Key", "powers.task"], ["Now", "not set"], ["Then", '{\n  "asked": "tap",\n  "alone": "never"\n}']]);
  assert.deepEqual(said(by.task), [["In", "demo"], ["Title", "Keep the log"], ["Text", "It is gone."]]);
  assert.deepEqual(said(by.words), [["Added to", "demo#12"], ["Text", "More."]]);
  assert.deepEqual(said(by.land), [["Pull request", "demo#16"], ["Title", "The new day"], ["Commit", "1f0d3c4b5a"]]);
  assert.equal(by.land.facts[0].url, "https://forge.example/o/demo/pulls/16");
  assert.deepEqual(said(by.first), [["Task", "demo#12"], ["Now", "no priority"], ["Then", "has priority"]]);
  // Which way it goes is there also where unit owner knows nothing of the issue.
  assert.deepEqual(said(by.last), [["Task", "demo#12"], ["Now", "not stated"], ["Then", "no priority"]]);
  assert.deepEqual(said(by.stop), [["Of", "t-1"], ["Then", "the run ends"]]);
  assert.deepEqual(said(by.on), [["Of", "t-1"], ["Then", "goes on, with the next limit in 600 s"]]);
  assert.deepEqual(said(by.unread), [["Key", "k"], ["Now", "not stated"], ["Then", "5"]]);
  assert.deepEqual(said(by.pass), [["To", "architect"], ["Your words", "Has it a zone?"]]);
  // Only the table of powers asks for a new touch.
  assert.deepEqual(open.filter((p) => p.touch).map((p) => p.id), ["map"]);
});

test("a card says what became of it, and leaves the first screen after a day", () => {
  const all = { ...talk("c-1", [
    ruled("wait", 6, 8, { at: "20261223T110000Z" }), ruled("older", 6, 8),
    proposed("goes", "again", { state: "doing" }),
    proposed("filed", "task", ended("20261223T110000Z", { by: "table", change: "chg-1" })),
    proposed("asked", "pass", ended("20261223T105000Z", { by: "table", to: "architect", message: "m", taken_by: "architect" })),
    proposed("no", "land", { state: "refused", by: "tap", reason: "Its build failed.", ended_at: "20261223T104000Z" }),
    proposed("left", "deploy", { state: "declined", ended_at: "20261223T103000Z" }),
    proposed("newer", "priority", { state: "replaced", ended_at: "20261223T102000Z" }),
    proposed("shut", "end_run", { state: "closed", ended_at: "20261223T101000Z" }),
    proposed("long ago", "land", ended("20261222T115900Z")),
  ], { changes: [{ id: "chg-1", at: "20261223T110000Z", kind: "task", what: "Filed demo#20", by: "table", repo: "demo", issue: 20 }] }), ...asks("q-1") };
  const { open, doing, over } = model.proposals(all, STATUS, NOW);
  assert.deepEqual([open, doing].map((rows) => rows.map((p) => p.id)), [["older", "wait"], ["goes"]]);
  assert.deepEqual(over.map((p) => [p.id, p.became.says]), [
    ["filed", "✓ Done"], ["asked", "✓ Done, taken by architect"], ["no", "✕ Refused: Its build failed."],
    ["left", "Left as it is"], ["newer", "Not done: a newer proposal took its place"], ["shut", "Not done: its conversation was closed"],
  ]);
  assert.deepEqual(over[0].became.did, { says: "Filed demo#20", url: "https://forge.example/o/demo/issues/20" });
  assert.equal(over[0].by, "table");
  const waits = (docs) => model.calls(model.forPerson(docs, [], model.questions(docs, STATUS).open, open));
  assert.equal(waits(all), "1 question and 2 proposals wait for you.");
});

test("a thread keeps its older cards, and none of them is taken back", () => {
  const all = talk("c-1", [ruled("late", 8, 9), ruled("old", 6, 8, ended("20261222T115900Z", { at: "20261222T110000Z" }))]);
  const { all: cards, over } = model.proposals(all, STATUS, NOW);
  assert.deepEqual([cards.map((p) => [p.id, p.back]), over], [[["old", false], ["late", false]], []]);
  assert.equal(cards[0].became.says, "✓ Done");
});

test("the card of a way of working has the line as its own page shows it", () => {
  const line = { text: "Short: the decision first.", roles: ["architect", "deputy"], thread: "c-1", at: "20261223T100000Z" };
  const way = (id, now, then) => proposed(id, "way", { shows: { key: "ways.short", now, then }, request: { kind: "req.rules.set", body: { key: "ways.short", value: then } } });
  const docs = { ...talk("c-1", [
    way("add", null, line), way("out", line, null),
    proposed("unread", "way", { request: { kind: "req.rules.set", body: { key: "ways.short", value: line } } }),
    proposed("whole", "way", { shows: { key: "ways", now: null, then: {} } }),
  ]), "doc.rules.rules": { ways: { short: line } } };
  const by = Object.fromEntries(model.proposals(docs, STATUS, NOW).open.map((p) => [p.id, p]));
  assert.deepEqual(said(by.add), [["Key", "ways.short"], ["Now", "no such line"], ["Then", line.text]]);
  assert.deepEqual(said(by.out), [["Key", "ways.short"], ["Now", line.text], ["Then", "taken out"]]);
  assert.deepEqual(said(by.unread), [["Key", "ways.short"], ["Now", "not stated"], ["Then", line.text]]);
  assert.deepEqual(said(by.whole), [["Key", "ways"], ["Now", "not set"], ["Then", "{}"]]);
  const [{ text, roles, thread, at }] = model.ways(docs).lines;
  assert.deepEqual(by.add.facts[2].line, { text, roles, thread, at });
});

test("a waiting card that shows something else is another one for a tap", () => {
  const mark = (now, more) => model.proposals(talk("c-1", [ruled("one", now, 8, more)]), STATUS, NOW).open[0].mark;
  assert.equal(mark(6), mark(6));
  assert.notEqual(mark(6), mark(7));
  assert.notEqual(mark(6), mark(6, { sentence: "Another one." }));
});

test("only the last change of a rule is taken back", () => {
  const back = (...proposals) => model.proposals(talk("c-1", proposals), STATUS, NOW).over.filter((p) => p.back).map((p) => p.id);
  const [one, two] = [ruled("one", 6, 8, ended("20261223T100000Z")), ruled("two", 8, 6, ended("20261223T110000Z", { by: "table" }))];
  assert.deepEqual(back(one), ["one"]);
  assert.deepEqual(back(one, two), ["two"]);
  assert.deepEqual(back(one, ruled("three", 8, 9, { state: "doing" })), []);
  // A section and a key in it change each other.
  const of = (id, key, at) => ruled(id, 1, 2, ended(at, { shows: { key, now: 1, then: 2 }, request: { kind: "req.rules.set", body: { key, value: 2 } } }));
  assert.deepEqual(back(of("part", "powers.task", "20261223T100000Z"), of("whole", "powers", "20261223T110000Z")), ["whole"]);
  assert.deepEqual(back(of("whole", "powers", "20261223T100000Z"), of("part", "powers.task", "20261223T110000Z")), ["part"]);
  assert.deepEqual(back(of("one", "ways.a", "20261223T100000Z"), of("other", "ways.ab", "20261223T110000Z")), ["other", "one"]);
  // One that was refused changed nothing, and one that did not say the value before has none.
  assert.deepEqual(back(one, ruled("four", 8, 9, ended("20261223T113000Z", { state: "refused" }))), ["one"]);
  assert.deepEqual(back(proposed("five", "rule", ended("20261223T100000Z", { shows: { key: "k", then: 1 } }))), []);
  // What comes of the change back makes the card another one, so its button is on again.
  const marks = (...more) => model.proposals(talk("c-1", [one, ...more]), STATUS, NOW).over.find((p) => p.id === "one").mark;
  assert.notEqual(marks(), marks(ruled("back", 8, 6, ended("20261223T113000Z", { state: "refused" }))));
  assert.deepEqual(back(proposed("six", "task", ended("20261223T100000Z", { shows: { title: "t" } }))), []);
});

const deputyWith = (rules, rows, days) => ({ "doc.rules.rules": rules, ...(rows && { "doc.owner.acts": { rows } }), ...(days && { "doc.usage.seat.control.deputy": { days } }) });
const enough = (act) => ({ act, cards: 20, unchanged: 20, declined: 0, replaced: 0, undone: 0, offer: true });

test("the table of powers is in words, and an act without a row is never done", () => {
  const powers = { task: { asked: "at_once", alone: "tap" }, pass: { asked: "at_once", alone: "at_once" }, way: { asked: "at_once", alone: "tap" }, rule: { asked: "at_once", alone: "tap" } };
  const { acts } = model.deputy(deputyWith({ powers, deputy: { limits: { task: 20, pass: 0 } } }));
  const row = (act) => { const { asked, alone, cards, note } = acts.find((r) => r.act === act); return [asked, alone, cards, note]; };
  assert.deepEqual(acts.map((r) => r.act), Object.keys(model.POWERS));
  assert.deepEqual(row("task"), ["at once, up to 20 a day", "on your tap", "not counted yet", ""]);
  // With a limit of 0 none is done at once.
  assert.deepEqual(row("pass"), ["on your tap", "on your tap", "not counted yet", ""]);
  assert.deepEqual(row("way"), ["on your tap, always", "on your tap, always", "not counted yet", ""]);
  assert.deepEqual(row("rule"), ["at once", "on your tap", "not counted yet", "Some rules always wait for your tap."]);
  assert.deepEqual(row("land"), ["never", "never", "not counted yet", ""]);
  assert.equal(model.deputy({}).powers, false);
});

test("a row has enough where its cards say so and a tap is still needed", () => {
  const ready = (row, cards = enough("task")) => model.deputy(deputyWith({ powers: { task: row } }, [cards])).acts[0].ready;
  assert.equal(ready({ asked: "at_once", alone: "tap" }), true);
  assert.equal(ready({ asked: "at_once", alone: "at_once" }), false);
  // What waits only when it was asked for is no act of its own.
  assert.equal(ready({ asked: "tap", alone: "never" }), false);
  assert.equal(ready({ asked: "tap", alone: "at_once" }), false);
  const limited = (task) => model.deputy(deputyWith({ powers: { task: { asked: "tap", alone: "tap" } }, deputy: { limits: { task } } }, [enough("task")])).acts[0].ready;
  assert.deepEqual([limited(0), limited(1)], [false, true]);
  assert.equal(ready({ asked: "never", alone: "never" }), false);
  assert.equal(ready({ asked: "tap", alone: "tap" }, { ...enough("task"), offer: false }), false);
  assert.equal(ready({ asked: "tap", alone: "tap" }, enough("rule")), false);
  const [task, pass] = model.deputy(deputyWith({ powers: {} }, [{ act: "task", cards: 1, offer: false }])).acts;
  assert.deepEqual([task.cards, pass.cards], ["1 card", "no card yet"]);
});

test("the deputy's turns are summed by day, with what is known of their cost", () => {
  const said = { day: "2026-12-24", for: "said", model: "a", turns: 3, cost: { input_tokens: 410000, output_tokens: 9200, cost: 1.84, currency: "USD" } };
  const of = (...days) => model.deputy(deputyWith({}, null, days), "en-GB").days;
  assert.deepEqual(of(
    { day: "2026-12-23", for: "answer", model: "a", turns: 2, cost: { input_tokens: 98000, output_tokens: 2400 } },
    said,
    { day: "2026-12-24", for: "said", model: "b", turns: 1, unknown: 1 },
    { day: "2026-12-24", for: "wake", turns: 1 },
  ), [
    { day: "2026-12-24", said: 4, woken: 1, other: 0, turns: 5, cost: { says: "at least 1.84 USD", tokens: "410,000 tokens in, 9,200 out, 1 turn without a full figure" } },
    { day: "2026-12-23", said: 0, woken: 0, other: 2, turns: 2, cost: { says: "not stated", tokens: "98,000 tokens in, 2,400 out" } },
  ]);
  assert.equal(of(said)[0].cost.says, "1.84 USD");
  assert.deepEqual(of({ day: "2026-12-24", for: "wake", turns: 1 })[0].cost, { says: "none", tokens: "" });
  assert.deepEqual(of(), []);
});

test("the deputy's turns are found by its name as the hub's key has it", () => {
  const days = [{ day: "2026-12-24", for: "said", turns: 1 }];
  for (const [name, key] of [[undefined, "deputy"], ["seat_a", "seat_5fa"], ["aide-2", "aide-2"]]) {
    const all = { "doc.rules.rules": { deputy: { host: "host-a", name } }, [`doc.usage.seat.control.${key}`]: { days } };
    assert.equal(model.deputy(all).days.length, 1, key);
  }
});

test("a change of the table is asked of the deputy only where it can propose one", () => {
  const asks = (rules) => { const { there, asks } = model.deputy(deputyWith(rules)); return [there, asks]; };
  const [host, tap] = [{ host: "host-a" }, { rule: { asked: "tap", alone: "never" } }];
  assert.deepEqual(asks({ deputy: host, powers: tap }), [true, true]);
  assert.deepEqual(asks({ deputy: host, powers: { rule: { asked: "never", alone: "never" } } }), [true, false]);
  assert.deepEqual(asks({ deputy: host }), [true, false]);
  assert.deepEqual(asks({ powers: tap }), [false, false]);
});

test("the cards of an act are shown without a table of powers", () => {
  const [task] = model.deputy(deputyWith({}, [enough("task")])).acts;
  assert.deepEqual([task.asked, task.alone, task.cards, task.ready], ["never", "never", "20 cards: 20 taken unchanged", false]);
});

test("each row of what wakes the deputy is in words", () => {
  const rows = [
    { event: "evt.a.b", stage: "count" },
    { event: "evt.c.d", when: { kind: ["x", "y"], host: ["h"] }, stage: "beside", per_day: 10 },
    { event: "evt.a.b", stage: "instead", minutes: 9, per_day: 1 },
  ];
  const { wakes, gather } = model.deputy(deputyWith({ wakes: { rows } }));
  assert.equal(gather, 5);
  assert.equal(model.deputy(deputyWith({ wakes: { rows, gather_minutes: 0 } })).gather, 0);
  // Notifier takes at most what its record states, and a day where it states nothing.
  const rules = deputyWith({ wakes: { rows: [{ ...rows[2], minutes: 4000 }], gather_minutes: 3000 } });
  for (const [record, gather, waits] of [[undefined, 1440, 1440], [{ days: {} }, 1440, 1440], [{ days: {}, most_minutes: 60 }, 60, 60], [{ days: {}, most_minutes: 3600 }, 3000, 3600]]) {
    const long = model.deputy({ ...rules, "doc.notifier.wakes": record });
    assert.equal(long.gather, gather);
    assert.ok(long.wakes[0].does.includes(`waits up to ${waits} min`), long.wakes[0].does);
  }
  assert.deepEqual(wakes.map((w) => w.when), ["", 'kind is "x" or "y", and host is "h"', ""]);
  assert.match(wakes[0].does, /starts nothing/);
  assert.match(wakes[1].does, /Can send the deputy a note for a wake, at most 10 notes a day/);
  assert.match(wakes[2].does, /at most 1 note a day\. Where it sends the note, .*waits up to 9 min.*P1 never waits/);
});

const countsOf = (days) => model.counts({ "doc.notifier.wakes": { days } });
const wake = (event, stage, [wakes, events, notes], when) => ({ event, ...(when && { when }), stage, wakes, events, notes });
const figures = ({ wakes, events, notes }) => [wakes, events, notes];

test("what each row counted is by day, the newest first, and a row at another stage is another row", () => {
  const days = countsOf({
    20261223: [wake("evt.a.b", "count", [2, 3, 0])],
    20261224: [
      wake("evt.c.d", "instead", [4, 6, 3], { priority: ["p2", "p3"], type: ["question"] }),
      wake("evt.a.b", "beside", [1, 4, 1]),
      wake("evt.a.b", "count", [2, 2, 0]),
    ],
  });
  assert.deepEqual(days.map((d) => d.day), ["2026-12-24", "2026-12-23"]);
  assert.deepEqual(days[0].rows.map((r) => [r.event, r.stage, r.when, ...figures(r)]), [
    ["evt.a.b", "count", "", "2", "2", "0"],
    ["evt.a.b", "beside", "", "1", "4", "1"],
    ["evt.c.d", "instead", 'priority is "p2" or "p3", and type is "question"', "4", "6", "3"],
  ]);
  assert.deepEqual(figures(days[1].rows[0]), ["2", "3", "0"]);
  const keys = days.flatMap((d) => d.rows.map((r) => r.key));
  assert.equal(new Set(keys).size, keys.length);
});

test("rows counted together are a sum, and a single row beside it has at least its own count", () => {
  const [today, before] = countsOf({
    20261223: [wake("evt.a.b", "beside", [1, 1, 1], { kind: ["x"] })],
    20261224: [
      wake("evt.a.b", "beside", [40, 52, 10], { "(rows)": ["others"] }),
      wake("evt.a.b", "beside", [1, 2, 1], { kind: ["x"] }),
      wake("evt.a.b", "count", [3, 3, 0]),
    ],
  });
  const [count, own, sum] = today.rows;
  assert.deepEqual([own.sum, own.when, ...figures(own)], [false, 'kind is "x"', "at least 1", "at least 2", "at least 1"]);
  assert.deepEqual([sum.sum, sum.when, ...figures(sum)], [true, "", "40", "52", "10"]);
  assert.match(sum.note, /counted together.*sum/);
  // Another stage, and another day.
  assert.deepEqual(figures(count), ["3", "3", "0"]);
  assert.deepEqual(figures(before.rows[0]), ["1", "1", "1"]);
});

test("rows whose values read alike are told apart", () => {
  const [{ rows }] = countsOf({ 20261224: [
    wake("evt.a.b", "count", [1, 1, 0], { title: ["Build or release"] }),
    wake("evt.a.b", "count", [2, 2, 0], { title: ["Build", "release"] }),
  ] });
  assert.deepEqual(rows.map((r) => [r.when, r.wakes]).sort(), [['title is "Build or release"', "1"], ['title is "Build" or "release"', "2"]].sort());
  assert.notEqual(rows[0].key, rows[1].key);
});

test("the stage instead promises neither a note nor a wait", () => {
  const [{ rows: [row] }] = countsOf({ 20261224: [wake("evt.a.b", "instead", [3, 3, 0])] });
  assert.equal(row.means, "can send a note, and your event can wait for the answer");
});

test("a row kept by its digest is named so", () => {
  const [{ rows: [row] }] = countsOf({ 20261224: [wake("evt.a.b", "count", [1, 1, 0], { "(row)": [`sha256:${"3f9a1c07".repeat(8)}`] })] });
  assert.equal(row.when, "");
  assert.match(row.note, /too long to keep whole: sha256:3f9a1c073f9a…$/);
});

test("without a count there is no day", () => {
  assert.deepEqual([model.counts({}), countsOf({}), countsOf({ 20261224: [] })], [[], [], []]);
});

test("an active task matches its usual step duration by unit, falling back to the repository row", () => {
  const usual = {
    "doc.state.usual.demo": {
      rows: [
        { state: "CODING", usual_s: 2400, count: 5, recent_s: [1800, 2100, 2400, 3000, 5400] },
        { state: "CODING", unit: "console", usual_s: 1800, count: 3, recent_s: [1200, 1800, 2400] },
        { state: "CODING", unit: "state", usual_s: 1200, count: 2, recent_s: [900, 1500] },
        { state: "WAITING", for: "review", usual_s: 900, count: 2, recent_s: [600, 1200] },
        { state: "WAITING", for: "review", unit: "console", usual_s: 1200, count: 2, recent_s: [1000, 1400] },
        { state: "WAITING", for: "room", usual_s: 600, count: 1, recent_s: [600] },
        { state: "WAITING", for: "hold", usual_s: 600, count: 1, recent_s: [600] },
        { state: "WAITING", for: "owner", usual_s: 1800, count: 2, recent_s: [1800, 1800] },
        { state: "BUILDING", unit: "console", usual_s: 0, count: 1, recent_s: [0] },
        { state: "BUILDING", usual_s: 600, count: 2, recent_s: [600, 600] },
      ],
    },
  };
  const all = {
    ...usual,
    ...docs(
      // 35 min in CODING: late against console's 30 min, though within demo's 40 min.
      task(1, { name: "CODING", since: "20261223T112500Z" }, { labels: ["unit:console"] }),
      // Exactly 30 min in CODING: on time against console's 30 min (strictly longer is late).
      task(2, { name: "CODING", since: "20261223T113000Z" }, { labels: ["unit:console"] }),
      // Builder has no unit row: falls back to demo's 40 min -> 35 min is on time.
      task(3, { name: "CODING", since: "20261223T112500Z" }, { labels: ["unit:builder", "theme:console"] }),
      // Two matching units use the repository row. A title alone supplies no unit.
      task(4, { name: "CODING", since: "20261223T111500Z" }, { labels: ["unit:console", "unit:state"] }),
      task(13, { name: "CODING", since: "20261223T112500Z" }),
      // WAITING matches by (state, for, unit): console review usual is 20 min -> 15 min is on time.
      task(5, { name: "WAITING", for: "review", since: "20261223T114500Z" }, { labels: ["unit:console", "unit:state"] }),
      // WAITING fallback: builder review usual is 15 min -> 20 min is late.
      task(6, { name: "WAITING", for: "review", since: "20261223T114000Z" }, { labels: ["unit:builder", "theme:console"] }),
      // Even with an owner row, a reported block has no usual duration.
      task(7, { name: "WAITING", for: "owner", detail: "blocked", since: "20261223T112000Z" }),
      // Unit row with usual_s 0 is preserved (does not fall back); hour-old task is late, 0s is on time.
      task(8, { name: "BUILDING", since: "20261223T110000Z" }, { labels: ["unit:console"] }),
      task(11, { name: "BUILDING", since: "20261223T120000Z" }, { labels: ["unit:console"] }),
      // Non-active tasks (queue, landed) get no usual duration and are never late.
      task(9, { name: "WAITING", for: "room", since: "20261223T100000Z" }),
      task(12, { name: "WAITING", for: "hold", paused: true, since: "20261223T100000Z" }),
      task(10, { name: "DONE", since: "20261223T100000Z" }, { landed: { place: 10 } }),
    ),
    "doc.state.thread.demo.1": { issue_text: { title: "Mark late tasks" } },
    "doc.state.thread.demo.2": { issue_text: { title: "v3 state: show usual time" } },
    "doc.state.thread.demo.3": { issue_text: { title: "v3 console: keep logs" } },
    "doc.state.thread.demo.13": { issue_text: { title: "v3 console: show usual time" } },
    "doc.state.thread.demo.4": { issue_text: { title: "v3 kit, forge: share clock" } },
    "doc.state.thread.demo.5": { issue_text: { title: "v3 console: review wait" } },
    "doc.state.thread.demo.6": { issue_text: { title: "v3 builder: review wait" } },
    "doc.state.thread.demo.8": { issue_text: { title: "v3 console: build fast" } },
    "doc.state.thread.demo.11": { issue_text: { title: "v3 console: build just started" } },
  };
  const { active, queue, landed } = model.tasks(all, STATUS, NOW);
  const by = (rows) => Object.fromEntries(rows.map((r) => [r.name, [r.usual, r.usualMs, r.late]]));
  assert.deepEqual(by(active), {
    "demo#1": ["30 min", 1_800_000, true],
    "demo#2": ["30 min", 1_800_000, false],
    "demo#3": ["40 min", 2_400_000, false],
    "demo#4": ["40 min", 2_400_000, true],
    "demo#5": ["20 min", 1_200_000, false],
    "demo#6": ["15 min", 900_000, true],
    "demo#7": ["", null, false],
    "demo#8": ["less than a minute", 0, true],
    "demo#11": ["less than a minute", 0, false],
    "demo#13": ["40 min", 2_400_000, false],
  });
  assert.deepEqual(by(queue), { "demo#9": ["", null, false], "demo#12": ["", null, false] });
  assert.deepEqual(by(landed), { "demo#10": ["", null, false] });

  // Single-task lookup returns usual duration, and marks late when given `now`.
  const single = model.task(all, "demo.1", STATUS, [], NOW);
  assert.deepEqual([single.usual, single.usualMs, single.late], ["30 min", 1_800_000, true]);
  const withoutNow = model.task(all, "demo.1", STATUS);
  assert.deepEqual([withoutNow.usual, withoutNow.usualMs, withoutNow.late], ["30 min", 1_800_000, false]);
});

test("owner waits and blocked tasks without a turn show the reason instead of a usual duration", () => {
  const detail = "Waiting for access to the review queue";
  const all = {
    ...docs(
      task(1, stopped(detail)),
      task(2, stopped("blocked")),
      task(3, { name: "WAITING", for: "review", detail, since: "20261223T100000Z" }, { labels: ["blocked"] }),
      task(4, { name: "CODING", since: "20261223T100000Z" }, { labels: ["blocked"] }),
      task(5, stopped("blocked"), { labels: ["blocked"] }),
      task(6, stopped("blocked"), { labels: ["blocked"] }),
      task(7, stopped("rules r7: merge conflict"), { labels: ["blocked"] }),
    ),
    ...asks("q-1", "demo#2"),
    ...asks("q-2", "demo#6"),
    "doc.state.seat.worker.impl.demo.4": { turn: { started_at: "20261223T100000Z" } },
    "doc.state.usual.demo": { rows: [
      { state: "WAITING", for: "owner", usual_s: 1800 },
      { state: "WAITING", for: "review", usual_s: 900 },
      { state: "CODING", usual_s: 1800 },
    ] },
  };
  const rows = model.tasks(all, STATUS, NOW).active;
  const by = (r) => [r.detail, r.usual, r.usualMs, r.late];
  assert.deepEqual(Object.fromEntries(rows.map((r) => [r.name, by(r)])), {
    "demo#1": [detail, "", null, false],
    "demo#2": ["blocked", "", null, false],
    "demo#3": [detail, "", null, false],
    "demo#4": ["", "30 min", 1_800_000, true],
    "demo#5": ["", "", null, false],
    "demo#6": ["blocked", "", null, false],
    "demo#7": ["rules r7: merge conflict", "", null, false],
  });
  assert.deepEqual(by(model.task(all, "demo.1", STATUS, [], NOW)), [detail, "", null, false]);
  const status = (r) => [r.step, r.blocked, r.person, r.act, r.detail];
  for (const [key, expected] of [
    ["demo.5", ["Reported as blocked", true, false, "", ""]],
    ["demo.6", ["Waits for the owner’s answer", false, true, "Answer its question", "blocked"]],
    ["demo.7", ["Waits for a person", false, true, "Read why it stopped and decide", "rules r7: merge conflict"]],
  ]) {
    assert.deepEqual(status(rows.find((r) => r.key === key)), expected);
    assert.deepEqual(status(model.task(all, key, STATUS, [], NOW)), expected);
  }
  assert.deepEqual(forPerson(all).tasks.map((r) => r.name), ["demo#1", "demo#7"]);
});

test("a task has the time of its present turn and the limit, not of its whole state", () => {
  const coding = { name: "CODING", since: "20261223T080000Z" };
  const seat = (at) => ({ turn: { started_at: at } });
  const all = {
    ...docs(task(1, coding), task(2, coding), task(12, coding), task(3, { name: "DONE", since: "20261223T110000Z" }, { landed: { place: 9 } })),
    "doc.state.seat.worker.review-x.demo.1": seat("20261223T115000Z"),
    "doc.state.seat.worker.review-y.demo.1": seat("20261223T115500Z"),
    "doc.state.seat.worker.impl.demo.1": seat("20261223T111300Z"),
    "doc.state.seat.worker.impl.demo.3": seat("20261223T111300Z"),
    "doc.state.seat.worker.impl.demo.12": seat("not a time"),
  };
  const status = { ...STATUS, turn_minutes: 120 };
  const { active, landed } = model.tasks(all, status, NOW);
  const says = Object.fromEntries([...active, ...landed].map((r) => [r.name, r.turns.map((t) => [t.who, t.says, t.most])]));
  assert.deepEqual(says, {
    "demo#1": [["writes", "47 min", "2 h"], ["reviews (x)", "10 min", "2 h"], ["reviews (y)", "5 min", "2 h"]],
    "demo#2": [],
    "demo#12": [],
    "demo#3": [],
  });
  assert.deepEqual(model.task(all, "demo.1", status, [], NOW).turns, active.find((r) => r.name === "demo#1").turns);
  // A console from before the setting states no limit.
  assert.equal(model.task(all, "demo.1", STATUS, [], NOW).turns[0].most, "");
});

test("a task says how many of its turns ended at the time limit", () => {
  const says = (told, why) => model.limited("demo.1", { key: "demo.1", told, why });
  assert.deepEqual(says({ ended: 5, limited: 2, unread: 0 }), { says: "2 of 5", bad: true, more: "" });
  assert.deepEqual(says({ ended: 5, limited: 0, unread: 1 }),
    { says: "0 of the 5 that can be read", bad: false, more: "1 record of a turn cannot be read" });
  assert.deepEqual(says({ ended: 0, limited: 0, unread: 0 }), { says: "0, no turn has ended yet", bad: false, more: "" });
  assert.deepEqual(says({ ended: 0, limited: 0, unread: 2 }), { says: "not known", bad: false, more: "2 records of turns cannot be read" });
  assert.deepEqual(says(undefined, "refused"), { says: "not known", bad: false, more: "refused" });
  assert.equal(says(undefined), null);
  assert.equal(model.limited("demo.2", { key: "demo.1", told: { ended: 1, limited: 1, unread: 0 } }), null);
});

test("turns are counted again for other turn events or after a failure, and for nothing else", () => {
  const turn = (place, id = `e-${place}`) => ({ kind: "evt.bridge.turn", place, id });
  const build = { kind: "evt.builder.progress", place: 5, id: "b" };
  const told = { ended: 1, limited: 0, unread: 0 };
  const rows = [turn(3), turn(4)];
  const first = model.recount(null, "demo.1", rows, NOW);
  assert.deepEqual([first.key, first.told], ["demo.1", undefined]);
  const held = { ...first, told, again: NOW };
  assert.equal(model.recount(held, "demo.1", [...rows, build], NOW + 9), null);
  // A new one, and a timeline made again with the same last event. The last count stands until the new one is there.
  for (const other of [[...rows, turn(6)], [turn(4)], [turn(2), ...rows], [turn(3, "e-x"), turn(4)]]) {
    const wanted = model.recount(held, "demo.1", other, NOW);
    assert.equal(wanted.told, told);
    assert.equal(model.recount(wanted, "demo.1", other, NOW), null);
  }
  assert.equal(model.recount(held, "demo.2", rows, NOW).told, undefined);
  assert.equal(model.recount(model.recount(null, "demo.2", [], NOW), "demo.2", [build], NOW), null);
  const failed = { ...held, why: "offline" };
  assert.equal(model.recount(failed, "demo.1", rows, NOW), null);
  assert.deepEqual(model.recount(failed, "demo.1", rows, NOW + 1), { ...first, told });
});

test("missing or empty doc.state.usual leaves active tasks unmarked, and repo names are tokenised", () => {
  const coding = { name: "CODING", since: "20261223T100000Z" };
  const absent = docs(task(1, coding));
  assert.deepEqual(model.tasks(absent, STATUS, NOW).active.map((r) => [r.usual, r.usualMs, r.late]), [["", null, false]]);

  const empty = { ...absent, "doc.state.usual.demo": { rows: [] } };
  assert.deepEqual(model.tasks(empty, STATUS, NOW).active.map((r) => [r.usual, r.usualMs, r.late]), [["", null, false]]);

  const encoded = {
    "doc.state.task.my_5frepo_2e1.7": { repo: "my_repo.1", issue: 7, state: coding },
    "doc.state.usual.my_5frepo_2e1": { rows: [{ state: "CODING", usual_s: 3600, count: 4, recent_s: [3600] }] },
  };
  const [row] = model.tasks(encoded, STATUS, NOW).active;
  assert.deepEqual([row.usual, row.usualMs, row.late], ["1 h", 3_600_000, true]);
});

test("rules extracts populated schedules in all forms", () => {
  const oneShot = Math.floor(Date.UTC(2026, 11, 25, 14, 30, 0) / 1000);
  const all = {
    "doc.rules.rules": {
      schedules: {
        watch: { name: "watch", spec: { schedule: { every: { period: 300, offset: 0 } }, not_after: 300, grace: 0 }, by: "seat-ctl", at: "20261206T120000Z" },
        shifted: { name: "shifted", spec: { schedule: { every: { period: 3600, offset: 90 } }, not_after: 600, grace: 120 }, by: "owner", at: "20261206T120000Z" },
        nightly: { name: "nightly", spec: { schedule: { cron: { expr: "0 2 * * *", tz: "UTC" } }, not_after: 3600, grace: 7200 }, by: "owner", at: "20261206T120000Z" },
        once: { name: "once", spec: { schedule: { at: { at: oneShot } }, not_after: 60, grace: 30 }, by: "owner", at: "20261206T120000Z" },
        peak: {
          name: "peak",
          spec: {
            schedule: {
              window: {
                tz: "UTC",
                spans: [
                  { days: 0x1f, start: 60, end: 240 },
                  { days: 0x60, start: 540, end: 1020 },
                ],
                except: ["2026-12-25"],
              },
            },
            not_after: 86400,
            grace: 300,
          },
          by: "owner",
          at: "20261206T120000Z",
        },
        alldays: {
          spec: {
            schedule: {
              window: {
                tz: "Asia/Dubai",
                spans: [{ days: 0x7f, start: 0, end: 1440 }],
              },
            },
          },
        },
      },
    },
  };
  const { schedules } = model.rules(all, NOW);
  assert.deepEqual(schedules.map((s) => [s.name, s.kind, s.schedule, s.notAfter, s.grace, s.by]), [
    ["alldays", "window", "window daily 00:00-24:00 (Asia/Dubai)", "", "", ""],
    ["nightly", "cron", "cron 0 2 * * * UTC", "1h", "2h", "owner"],
    ["once", "at", "at 2026-12-25T14:30:00Z", "1m", "30s", "owner"],
    ["peak", "window", "window Mon-Fri 01:00-04:00; Sat-Sun 09:00-17:00 (UTC), except 2026-12-25", "1d", "5m", "owner"],
    ["shifted", "every", "every 1h +90s", "10m", "2m", "owner"],
    ["watch", "every", "every 5m", "5m", "0s", "seat-ctl"],
  ]);
});

test("rules formats out-of-range one-shot schedules as raw seconds without throwing", () => {
  const all = {
    "doc.rules.rules": {
      schedules: {
        boundary: { name: "boundary", spec: { schedule: { at: { at: 8640000000000 } }, not_after: 60, grace: 0 }, by: "owner", at: "20261206T120000Z" },
        far_future: { name: "far_future", spec: { schedule: { at: { at: 8640000000001 } }, not_after: 60, grace: 0 }, by: "owner", at: "20261206T120000Z" },
        far_past: { name: "far_past", spec: { schedule: { at: { at: -8640000000001 } }, not_after: 60, grace: 0 }, by: "owner", at: "20261206T120000Z" },
        missing: { name: "missing", spec: { schedule: { at: {} }, not_after: 60, grace: 0 }, by: "owner", at: "20261206T120000Z" },
      },
    },
  };
  const { schedules } = model.rules(all, NOW);
  assert.deepEqual(schedules.map((s) => [s.name, s.kind, s.schedule]), [
    ["boundary", "at", "at +275760-09-13T00:00:00Z"],
    ["far_future", "at", "at 8640000000001s"],
    ["far_past", "at", "at -8640000000001s"],
    ["missing", "at", "at"],
  ]);
});

test("rules extracts screen rules across active, shadow, expired and retired states", () => {
  const base = {
    kinds: ["ready"],
    roles: ["implementor"],
    when: "A Ready arrives.",
    action: "review",
    cites: "hgl-ai#1751",
    expires: "20270630T000000Z",
  };
  const all = {
    "doc.rules.rules": {
      screen_rules: {
        r6: { ...base, id: "r6", mode: "act", act_thread: "q-00000006", expires: "20261201T000000Z", retired_at: "20261220T000000Z" },
        r5: { ...base, id: "r5", mode: "act", act_thread: "q-00000005", retired_at: "20261220T000000Z" },
        r4: { ...base, id: "r4", mode: "act", act_thread: "q-00000004", expires: "20261223T120000Z" },
        r3: { ...base, id: "r3", mode: "shadow", shadow_reason: "false positive", checks: "open PR", does: "routes review", escalate: "round 3" },
        r2: { ...base, id: "r2", action: "answer", reply: "Name the PR." },
        r1: { ...base, id: "r1", mode: "act", act_thread: "q-48e3329e" },
      },
    },
  };
  const { screen, counts } = model.rules(all, NOW);
  assert.deepEqual(counts, { active: 1, shadow: 2, expired: 1, retired: 2 });
  assert.deepEqual(screen.map((r) => [r.id, r.status, r.says, r.mark, r.mode]), [
    ["r1", "active", "Active", "good", "act"],
    ["r2", "shadow", "Shadow", "work", "shadow"],
    ["r3", "shadow", "Shadow", "work", "shadow"],
    ["r4", "expired", "Expired", "warn", "act"],
    ["r5", "retired", "Retired", "", "act"],
    ["r6", "retired", "Retired", "", "act"],
  ]);
  assert.equal(screen[0].actThread, "q-48e3329e");
  assert.equal(screen[1].reply, "Name the PR.");
  assert.deepEqual([screen[2].shadowReason, screen[2].checks, screen[2].does, screen[2].escalate], ["false positive", "open PR", "routes review", "round 3"]);
});

test("rules extracts repository and fleet limits cleanly", () => {
  const all = {
    "doc.rules.rules": {
      repos: ["hgl_spec", "hgl-ai"],
      queue_priority: ["hgl-ai", "extra-repo"],
      start_labels: { "hgl-ai": ["unit:console"] },
      freezes: {
        hgl_spec: { reason: "release freeze", by: "owner", at: "20261223T100000Z", until: "20261224T000000Z" },
        alpha: { reason: "old freeze", by: "owner", at: "20261220T100000Z", until: "20261222T000000Z" },
      },
      tasks_in_hand: 6,
      fleet: {
        open_prs: { "hgl-ai": 4, hgl_spec: 0, alpha: 2 },
        nightly_repos: ["hgl-ai"],
        feature_intake: false,
        idle_intake_minutes: 30,
        priority_idle_minutes: 15,
        status_post_every: "3h",
        builder_drains: { "build-1": "disk maintenance" },
      },
      triage: { repos: ["hgl-ai"], new_issues: 10, schedule: "watch" },
      stall_limits: { turn_timeout: "2h", min_free_gb: 200, not_run_tries: 3, custom_limit: "45m" },
    },
  };
  const { repos, limits } = model.rules(all, NOW);
  assert.deepEqual(repos.map((r) => [r.name, r.priority, r.openPrs, r.nightly, r.triage, r.startLabels, r.freeze?.active ?? null]), [
    ["hgl_spec", null, 0, false, false, [], true],
    ["hgl-ai", 1, 4, true, true, ["unit:console"], null],
    ["alpha", null, 2, false, false, [], false],
    ["extra-repo", 2, null, false, false, [], null],
  ]);
  assert.deepEqual(limits.map((l) => [l.key, l.name, l.value]), [
    ["tasks_in_hand", "Tasks in hand", "6"],
    ["fleet.feature_intake", "Feature intake", "off"],
    ["fleet.idle_intake_minutes", "Idle intake", "30 min"],
    ["fleet.priority_idle_minutes", "Priority idle intake", "15 min"],
    ["fleet.status_post_every", "Status post every", "3h"],
    ["triage.new_issues", "Triage after new issues", "10"],
    ["triage.schedule", "Triage schedule", "watch"],
    ["fleet.builder_drains.build-1", "Builder drain: build-1", "disk maintenance"],
    ["stall_limits.custom_limit", "custom_limit", "45m"],
    ["stall_limits.min_free_gb", "Minimum free disk", "200 GB"],
    ["stall_limits.not_run_tries", "Not-run retries", "3"],
    ["stall_limits.turn_timeout", "Turn timeout", "2h"],
  ]);
});

test("rules joins a masked repository across lists and maps into one row", () => {
  const maskedRepo = "[redacted]#abcdef012345";
  const otherMasked = "[redacted]#fedcba987654";
  const queued = (repo, issue) => ({
    repo,
    issue,
    state: { name: "QUEUED", since: "20261223T100000Z" },
    queue: { priority: false, created_at: "2026-12-23T10:00:00Z" },
  });
  const all = {
    "doc.state.task.masked.1": queued(maskedRepo, 1),
    "doc.state.task.demo.2": queued("demo", 2),
    "doc.state.task.other.3": queued(otherMasked, 3),
    "doc.rules.rules": {
      repos: ["demo", maskedRepo],
      queue_priority: [maskedRepo, "demo"],
      start_labels: { [maskedRepo]: ["unit:rules"] },
      freezes: {
        [maskedRepo]: { reason: "hold", by: "owner", at: "20261223T100000Z" },
      },
      fleet: {
        open_prs: { demo: 4, [maskedRepo]: 2 },
        nightly_repos: [maskedRepo],
      },
      triage: { repos: [maskedRepo] },
    },
  };
  const { repos } = model.rules(all, NOW);
  assert.deepEqual(
    repos.map((r) => [r.name, r.priority, r.openPrs, r.nightly, r.triage, r.startLabels, r.freeze?.reason ?? null]),
    [
      ["demo", 2, 4, false, false, [], null],
      [maskedRepo, 1, 2, true, true, ["unit:rules"], "hold"],
    ],
  );
  const { queue } = model.tasks(all, STATUS, NOW);
  assert.deepEqual(queue.map((r) => r.name), [`${maskedRepo}#1`, "demo#2", `${otherMasked}#3`]);
});

test("rules handles missing, empty and partial sections without errors", () => {
  const empty = { schedules: [], screen: [], repos: [], limits: [], counts: { active: 0, shadow: 0, expired: 0, retired: 0 } };
  assert.deepEqual(model.rules({}, NOW), empty);
  assert.deepEqual(model.rules({ "doc.rules.rules": {} }, NOW), empty);
  assert.deepEqual(model.rules({ "doc.rules.rules": { schedules: {}, screen_rules: {}, repos: [], fleet: {}, stall_limits: {}, triage: {} } }, NOW), empty);
  const partial = model.rules({
    "doc.rules.rules": {
      schedules: { bare: {} },
      screen_rules: { s1: {} },
    },
  }, NOW);
  assert.deepEqual(partial.schedules, [{ name: "bare", kind: "", schedule: "", notAfter: "", grace: "", by: "", at: null }]);
  assert.deepEqual(partial.screen[0], {
    id: "s1", mode: "shadow", status: "shadow", says: "Shadow", mark: "work",
    kinds: [], roles: [], when: "", action: "", does: "", checks: "", reply: "", escalate: "", cites: "",
    expires: null, retiredAt: null, actThread: null, shadowReason: "",
  });
});

test("rules redacts secrets and home paths while preserving ordinary prose", () => {
  const linuxHome = ["", "ho" + "me", "alice", ".ssh", "id_rsa"].join("/");
  const macHome = ["", "Us" + "ers", "bob", "secrets.txt"].join("/");
  const winHome = ["C:", "Us" + "ers", "carol", "token.json"].join("\\");
  const all = {
    "doc.rules.rules": {
      schedules: {
        watch: { name: "watch", spec: { schedule: { every: { period: 300, offset: 0 } }, not_after: 300, grace: 300 }, by: "token=hunter22", at: "20261206T120000Z" },
      },
      screen_rules: {
        r1: {
          id: "r1",
          kinds: ["note"],
          roles: ["implementor"],
          when: `Uses ghp_abcdefghijklmnop at ${linuxHome}`,
          action: "answer",
          reply: "Authorization: Bearer secret123456",
          shadow_reason: `Check ${macHome} and nats://admin:pass@hub.example`,
          cites: "hgl-ai#1",
          expires: "20270630T000000Z",
        },
      },
      freezes: {
        demo: { reason: `Key at ${winHome} with sk-ant-1234567890abcdef`, by: "owner", at: "20261223T100000Z" },
      },
      fleet: {
        builder_drains: {
          "build-1": "-----BEGIN RSA PRIVATE KEY-----\nabc\n-----END RSA PRIVATE KEY-----",
        },
      },
    },
  };
  const out = model.rules(all, NOW);
  assert.equal(out.schedules[0].by, "[redacted]");
  assert.equal(out.screen[0].when, "Uses [redacted] at [redacted]");
  assert.equal(out.screen[0].reply, "[redacted]");
  assert.equal(out.screen[0].shadowReason, "Check [redacted] and [redacted]hub.example");
  assert.equal(out.repos[0].freeze.reason, "Key at [redacted] with [redacted]");
  assert.equal(out.limits[0].value, "[redacted]");
  const prose = "Basic checks pass with random_seed=42 and ghs_foo.";
  assert.equal(model.redact(prose), prose);
});

test("a task and its workers have their formatted cost and token totals where recorded", () => {
  assert.deepEqual(
    [model.figure(undefined), model.figure(null), model.figure({})],
    [null, null, null],
  );
  assert.deepEqual(
    model.figure({ input_tokens: 0, output_tokens: 0, cost: 0, currency: "USD" }, "en-GB"),
    { says: "0.00 USD", money: "0.00 USD", tokens: "0 tokens in, 0 out" },
  );
  assert.deepEqual(
    model.figure({ input_tokens: 98000, output_tokens: 2400 }, "en-GB"),
    { says: "98,000 tokens in, 2,400 out", money: "", tokens: "98,000 tokens in, 2,400 out" },
  );

  const all = docs(
    task(1, { name: "BUILDING", since: "20261223T100000Z" }, {
      cost: { input_tokens: 222100, output_tokens: 29200, cost: 5.31, currency: "USD" },
      workers: [
        {
          worker: { role: "impl" }, model: "claude-opus-5-5", account: "claude-b", host: "host-a",
          cost: { input_tokens: 182000, output_tokens: 24100, cost: 4.82, currency: "USD" },
        },
        {
          worker: { role: "review" }, model: "gpt-6.2-sol", account: "codex-b", host: "host-b",
          cost: { input_tokens: 40100, output_tokens: 5100 },
        },
        { worker: { role: "pin" }, host: "host-a" },
      ],
    }),
    task(2, { name: "CODING", since: "20261223T100000Z" }, {
      cost: { input_tokens: 98000, output_tokens: 2400 },
      workers: [
        {
          worker: { role: "impl" }, model: "gemini-4-neon", account: "agy-a", host: "host-a",
          cost: { input_tokens: 98000, output_tokens: 2400 },
        },
      ],
    }),
    task(3, { name: "CODING", since: "20261223T100000Z" }, { workers: WORKERS }),
  );

  const priced = model.task(all, "demo.1", STATUS, "en-GB");
  assert.deepEqual(priced.cost, {
    says: "5.31 USD",
    money: "5.31 USD",
    tokens: "222,100 tokens in, 29,200 out",
  });
  assert.deepEqual(priced.workers, [
    {
      who: "claude-opus-5-5 @ claude-b", does: "writes", host: "host-a",
      cost: { says: "4.82 USD", money: "4.82 USD", tokens: "182,000 tokens in, 24,100 out" },
    },
    {
      who: "gpt-6.2-sol @ codex-b", does: "reviews", host: "host-b",
      cost: { says: "40,100 tokens in, 5,100 out", money: "", tokens: "40,100 tokens in, 5,100 out" },
    },
    { who: "updates pins", does: "", host: "host-a", cost: null },
  ]);

  const tokensOnly = model.task(all, "demo.2", STATUS, "en-GB");
  assert.deepEqual(tokensOnly.cost, {
    says: "98,000 tokens in, 2,400 out",
    money: "",
    tokens: "98,000 tokens in, 2,400 out",
  });
  assert.deepEqual(tokensOnly.workers[0].cost, {
    says: "98,000 tokens in, 2,400 out",
    money: "",
    tokens: "98,000 tokens in, 2,400 out",
  });

  const unpriced = model.task(all, "demo.3", STATUS, "en-GB");
  assert.equal(unpriced.cost, null);
  assert.equal(unpriced.workers[0].cost, null);
});

test("landed rows carry their formatted cost or token totals where recorded", () => {
  const done = (issue, since, cost) => task(issue, { name: "DONE", since }, { landed: { place: issue }, ...(cost && { cost }) });
  const all = docs(
    done(1, "20261223T112000Z", { input_tokens: 222100, output_tokens: 29200, cost: 5.31, currency: "USD" }),
    done(2, "20261223T111000Z", { input_tokens: 98000, output_tokens: 2400 }),
    done(3, "20261223T110000Z"),
  );
  const zone = process.env.TZ;
  process.env.TZ = "UTC";
  try {
    const { landed } = model.tasks(all, STATUS, NOW, "en-GB");
    const [day] = model.days(landed, NOW, "en-US");
    assert.deepEqual(day.projects[0].rows.map((r) => [r.name, r.cost]), [
      ["demo#1", { says: "5.31 USD", money: "5.31 USD", tokens: "222,100 tokens in, 29,200 out" }],
      ["demo#2", { says: "98,000 tokens in, 2,400 out", money: "", tokens: "98,000 tokens in, 2,400 out" }],
      ["demo#3", null],
    ]);
  } finally {
    if (zone === undefined) delete process.env.TZ;
    else process.env.TZ = zone;
  }
});

test("machines show both queues during a slot decrease, even without load", () => {
  const row = {host:"a", used:3, waiting:1, in_force:{figures:{slots:2, step_jobs:8}}};
  const [m] = model.machines({"doc.builder.resources.a":row, "doc.tester.resources.a":row}, NOW);
  assert.deepEqual(m.resources, ["builder","tester"].map(unit => ({unit, slots:2, used:3, waiting:1, jobs:8})));
  assert.equal(m.loads, "");
});

const WEEK = { ...STATUS, landed_hours: 168 };
const QUEUE = { priority: false, created_at: "2026-12-20T00:00:00Z" };
const idle = (issue, labels, more = {}) => task(issue, { name: "QUEUED" }, { ...(labels && { labels }), ...more });
const works = (issue, labels) => task(issue, { name: "CODING", since: "20261223T100000Z" }, labels && { labels });
const lands = (issue, since, labels, more = {}) => task(issue, { name: "DONE", since }, { landed: { place: issue }, ...(labels && { labels }), ...more });
/** Each theme by its name: in work, in the queue, not started, blocked, landed, of these in a day, and the mark. */
const counted = ({ themes }) => themes.map((x) => [x.name, x.active.length, x.queue.length, x.open.length, x.blocked, x.landed.length, x.lately, x.nobody]);

test("a theme with nobody on it stands first, then those with the most in work", () => {
  const all = docs(
    works(1, ["theme:feature-a"]),
    works(2, ["theme:refactor"]), works(3, ["theme:refactor"]),
    idle(5, ["blocked", "theme:rust-runtime"]), idle(4, ["theme:rust-runtime"]),
    idle(6, ["ready", "theme:waits"], { queue: QUEUE }), idle(7, ["theme:waits"]),
  );
  const { hours, repos: [demo, ...others] } = model.themes(all, WEEK, NOW);
  assert.deepEqual([hours, others], [168, []]);
  assert.deepEqual(counted(demo), [
    ["Rust runtime", 0, 0, 2, 1, 0, 0, true],
    ["Refactor", 2, 0, 0, 0, 0, 0, false],
    ["Feature a", 1, 0, 0, 0, 0, 0, false],
    ["Waits", 0, 1, 1, 0, 0, 0, false],
  ]);
  assert.deepEqual([demo.repo, demo.working, demo.nobody], ["demo", 3, 1]);
  // The oldest first.
  assert.deepEqual(demo.themes[0].open.map((r) => [r.name, r.stopped]), [["demo#4", false], ["demo#5", true]]);
});

test("a landing counts for its theme for 7 days, and apart for 24 hours", () => {
  const all = docs(
    lands(1, "20261223T110000Z", ["theme:kit"], { headline: "A clock no longer stops." }),
    lands(2, "20261222T120000Z", ["theme:kit"]),
    lands(3, "20261216T120001Z", ["theme:kit"]),
    lands(4, "20261216T120000Z", ["theme:kit"]),
    idle(5, ["theme:kit"]),
    lands(6, "20261215T120000Z", ["theme:old"]), idle(7, ["theme:old"]),
  );
  all["doc.state.thread.demo.2"] = { issue_text: { title: "[P2] v3 kit: a bell is late" } };
  const { repos: [demo] } = model.themes(all, WEEK, NOW);
  assert.deepEqual(counted(demo), [["Old", 0, 0, 1, 0, 0, 0, true], ["Kit", 0, 0, 1, 0, 3, 1, false]]);
  assert.deepEqual(demo.themes[1].landed.map((r) => r.title), ["A clock no longer stops.", "Fixed: A bell is late", "demo#3"]);
  // A longer time on the page "Landed" changes no count.
  const long = model.themes(all, { ...STATUS, landed_hours: 720 }, NOW);
  assert.deepEqual([long.hours, counted(long.repos[0])], [168, counted(demo)]);
});

test("where the page is told of less than a week, no theme is said to have nobody on it", () => {
  const all = docs(idle(1, ["theme:kit"]), lands(2, "20261220T120000Z", ["theme:kit"]), lands(3, "20261223T110000Z", ["theme:zoo"]));
  const told = (landed_hours) => {
    const { hours, repos: [demo] } = model.themes(all, { ...STATUS, landed_hours }, NOW);
    return [hours, demo.nobody, counted(demo)];
  };
  assert.deepEqual(told(48), [48, null, [["Kit", 0, 0, 1, 0, 0, 0, false], ["Zoo", 0, 0, 0, 0, 1, 1, false]]]);
  // A part of a day is not given as the day.
  assert.deepEqual(told(12), [12, null, [["Kit", 0, 0, 1, 0, 0, null, false], ["Zoo", 0, 0, 0, 0, 1, null, false]]]);
  assert.deepEqual(told(24)[2][1], ["Zoo", 0, 0, 0, 0, 1, 1, false]);
});

test("what has no theme is in the last row, and an issue of unknown labels only while it moves", () => {
  const all = docs(
    idle(1, []), idle(2, ["bug", "theme:"]), idle(3),
    works(4), idle(5, null, { queue: QUEUE }), lands(6, "20261223T110000Z"), lands(7, "20261201T110000Z"),
    works(8, ["theme:zoo"]),
  );
  const { repos: [demo] } = model.themes(all, WEEK, NOW);
  assert.deepEqual(counted(demo), [["Zoo", 1, 0, 0, 0, 0, 0, false], ["No theme yet", 1, 1, 2, 0, 1, 1, false]]);
  assert.deepEqual(demo.themes[1].open.map((r) => r.name), ["demo#1", "demo#2"]);
  // It is no theme, so nobody is missed there.
  const { repos: [alone] } = model.themes(docs(idle(1, [])), WEEK, NOW);
  assert.deepEqual([counted(alone), alone.nobody], [[["No theme yet", 0, 0, 1, 0, 0, 0, false]], 0]);
  assert.deepEqual(model.themes(docs(idle(3)), WEEK, NOW).repos, []);
});

test("an issue with two themes counts in the first by name, and a closed one that did not land in none", () => {
  const closed = { closed_at: "2026-12-23T10:00:00Z" };
  const all = docs(
    works(1, ["theme:zoo", "bug", "theme:ant"]),
    task(2, { name: "DONE", since: "20261223T100000Z" }, { labels: ["theme:gone"], ...closed }),
    idle(3, ["theme:gone"], closed), idle(4, ["theme:gone"], { ...closed, queue: QUEUE }),
  );
  assert.deepEqual(counted(model.themes(all, WEEK, NOW).repos[0]), [["Ant", 1, 0, 0, 0, 0, 0, false]]);
});

test("the repositories of the themes are in the order of their newest landing, then by name", () => {
  const of = (repo, t) => ({ ...t, repo });
  const all = docs(of("alpha", idle(1, ["theme:a"])), of("beta", works(1, ["theme:a"])),
    of("gamma", lands(1, "20261222T100000Z", ["theme:a"])), of("omega", lands(1, "20261223T100000Z", ["theme:a"])));
  const order = (more, status = WEEK) => model.themes({ ...all, ...more }, status, NOW).repos.map((r) => r.repo);
  assert.deepEqual(order(), ["omega", "gamma", "alpha", "beta"]);
  // As "Landed" has it, also by a landing that is too old to count here.
  const older = docs(of("zeta", lands(1, "20261215T100000Z", ["theme:a"])), of("zeta", idle(2, ["theme:a"])));
  assert.deepEqual(order(older), ["omega", "gamma", "alpha", "beta", "zeta"]);
  assert.deepEqual(order(older, { ...STATUS, landed_hours: 336 }), ["omega", "gamma", "zeta", "alpha", "beta"]);
  // One of the rules is there with nothing to show.
  const rules = { "doc.rules.rules": { repos: ["omega", "bare"] } };
  assert.deepEqual(order(rules), ["omega", "gamma", "alpha", "bare", "beta"]);
  assert.deepEqual(model.themes(rules, WEEK, NOW).repos[0], { repo: "bare", themes: [], working: 0, nobody: 0 });
});

test("triage sums passes and computes per-day and per-pass cost and tokens", () => {
  const all = {
    "doc.usage.seat.control.triage": {
      days: [
        { day: "2026-12-23", for: "triage", model: "a", turns: 2, cost: { input_tokens: 98000, output_tokens: 2400 } },
        { day: "2026-12-24", for: "triage", model: "a", turns: 3, cost: { input_tokens: 300000, output_tokens: 6000, cost: 1.8, currency: "USD" } },
        { day: "2026-12-24", for: "triage", model: "b", turns: 1, unknown: 1 },
        { day: "2026-12-22", for: "triage", turns: 1 },
      ],
    },
    "doc.usage.seat.control.deputy": {
      days: [{ day: "2026-12-24", for: "said", model: "a", turns: 5, cost: { input_tokens: 1000, output_tokens: 100, cost: 9.99, currency: "USD" } }],
    },
  };
  const { keys, seats, days, total } = model.triage(all, "en-GB");
  assert.deepEqual(keys, ["triage"]);
  assert.deepEqual(seats, []);
  assert.deepEqual(days, [
    {
      day: "2026-12-24",
      passes: 4,
      cost: { says: "at least 1.80 USD", tokens: "300,000 tokens in, 6,000 out, 1 pass without a full figure" },
      perPass: { says: "at least 0.45 USD", tokens: "at least 75,000 tokens in, 1,500 out" },
    },
    {
      day: "2026-12-23",
      passes: 2,
      cost: { says: "not stated", tokens: "98,000 tokens in, 2,400 out" },
      perPass: { says: "not stated", tokens: "49,000 tokens in, 1,200 out" },
    },
    {
      day: "2026-12-22",
      passes: 1,
      cost: { says: "none", tokens: "" },
      perPass: { says: "none", tokens: "" },
    },
  ]);
  assert.deepEqual(total, {
    passes: 7,
    cost: { says: "at least 1.80 USD", tokens: "398,000 tokens in, 8,400 out, 1 pass without a full figure" },
    perPass: { says: "at least 0.26 USD", tokens: "at least 56,857 tokens in, 1,200 out" },
  });
});

test("triage computes exact per-day and per-pass figures when every pass is priced", () => {
  const all = {
    "doc.usage.seat.control.triage": {
      days: [
        { day: "2026-12-24", for: "triage", model: "a", turns: 2, cost: { input_tokens: 200000, output_tokens: 4000, cost: 1.0, currency: "USD" } },
        { day: "2026-12-24", for: "triage", model: "b", turns: 2, cost: { input_tokens: 100000, output_tokens: 2000, cost: 0.2, currency: "USD" } },
      ],
    },
  };
  const { days, total } = model.triage(all, "en-GB");
  assert.deepEqual(days, [{
    day: "2026-12-24",
    passes: 4,
    cost: { says: "1.20 USD", tokens: "300,000 tokens in, 6,000 out" },
    perPass: { says: "0.30 USD", tokens: "75,000 tokens in, 1,500 out" },
  }]);
  assert.deepEqual(total, {
    passes: 4,
    cost: { says: "1.20 USD", tokens: "300,000 tokens in, 6,000 out" },
    perPass: { says: "0.30 USD", tokens: "75,000 tokens in, 1,500 out" },
  });
});

test("triage finds custom-named triage seats via control seat state and fallback", () => {
  const days = [{ day: "2026-12-24", for: "triage", model: "a", turns: 2, cost: { input_tokens: 20000, output_tokens: 1000, cost: 0.4, currency: "USD" } }];
  const withState = model.triage({
    "doc.state.seat.control.triage_5f1": {
      role: "triage",
      state: "held",
      held: { reason: "check token=secret123" },
      activity: { last_turn_ended_at: "20261224T080000Z" },
    },
    "doc.state.seat.control.deputy": { role: "deputy", state: "idle" },
    "doc.usage.seat.control.triage_5f1": { days },
    "doc.usage.seat.control.triage": { days: [{ day: "2026-12-20", for: "triage", model: "a", turns: 9 }] },
  }, "en-GB");
  assert.deepEqual(withState.keys, ["triage_5f1"]);
  assert.deepEqual(withState.seats, [{
    key: "triage_5f1",
    name: "triage_1",
    state: "held",
    says: "Held",
    mark: "warn",
    since: null,
    lastEnded: "20261224T080000Z",
    heldReason: "check [redacted]",
  }]);
  assert.equal(withState.days.length, 1);
  assert.equal(withState.days[0].passes, 2);

  // Without control seat state, a non-default key whose rows are for triage is still found,
  // while a seat known to have another role is excluded.
  const byCause = model.triage({
    "doc.state.seat.control.other": { role: "controller", state: "idle" },
    "doc.usage.seat.control.other": { days },
    "doc.usage.seat.control.triage-2": { days },
  }, "en-GB");
  assert.deepEqual(byCause.keys, ["triage-2"]);
  assert.equal(byCause.total.passes, 2);
});

test("triage handles missing, empty and malformed usage documents cleanly", () => {
  const empty = { keys: [], seats: [], days: [], total: null };
  assert.deepEqual(model.triage(), empty);
  assert.deepEqual(model.triage({}), empty);
  assert.deepEqual(model.triage({
    "doc.usage.seat.control.triage": { days: [{ day: "", turns: 1 }, { day: "2026-12-24", turns: 0 }, null] },
  }), { keys: ["triage"], seats: [], days: [], total: null });
});

test("each open task takes its wait fields from doc.coordinator.wait.task.<key>, or reports none", () => {
  const at = "20261223T100000Z";
  const wait = (issue, more) => ({
    [`doc.coordinator.wait.task.demo.${issue}`]: {
      item: { task: { repo: "demo", issue } },
      on: "landing",
      says: "Waits for the lander to take the land ask",
      owed_by: { unit: { name: "lander" } },
      since: "20261223T095000Z",
      until: "20261223T122000Z",
      then: "retry",
      tries: 1,
      ...more,
    },
  });
  const all = {
    ...docs(
      task(1, { name: "LANDING", since: at }, { round: 2 }),
      task(2, { name: "BUILDING", since: at }),
      task(3, { name: "REVIEWING", since: at }),
      task(4, { name: "WAITING", for: "review", since: at }),
      task(5, { name: "WAITING", for: "review", since: at }),
      task(6, { name: "WAITING", for: "owner", since: at }),
      task(7, { name: "WAITING", for: "hold", since: at }),
      task(8, { name: "CODING", since: at }),
      task(9, { name: "CODING", since: at }),
      task(10, { name: "QUEUED", since: at }, { queue: { priority: false, created_at: "2026-12-20T00:00:00Z" } }),
      task(11, { name: "QUEUED", since: at }),
      task(12, { name: "DONE", since: at }, { landed: { place: 9 } }),
    ),
    ...wait(1, {}),
    ...wait(2, { owed_by: { unit: { name: "builder", host: "host-b" } }, until: "20261223T113000Z", then: "alarm" }),
    ...wait(3, { owed_by: { seat: { kind: "worker", role: "review", repo: "demo", issue: 3 } } }),
    ...wait(4, { owed_by: { seat: { kind: "control", name: "architect" } } }),
    ...wait(5, { owed_by: { seat: { kind: "topic", name: "designer", repo: "demo", issue: 5 } } }),
    ...wait(6, { owed_by: { owner: {} } }),
    ...wait(7, { owed_by: { operator: {} }, way: "hgl-ai land override skip evt-1 --reason TEXT" }),
    ...wait(8, { owed_by: { forge: { name: "demo" } } }),
  };

  const view = model.tasks(all, STATUS, NOW);
  const byName = Object.fromEntries([...view.active, ...view.queue, ...view.landed].map((r) => [r.name, r]));

  // Task 1: unit debtor without host, not late, existing row.says (rounds) preserved.
  assert.equal(byName["demo#1"].says, ", round\u00a02");
  assert.deepEqual(byName["demo#1"].wait, {
    says: "Waits for the lander to take the land ask",
    owes: "lander",
    since: "20261223T095000Z",
    until: "20261223T122000Z",
    then: "retry",
    way: null,
    late: false,
    missing: false,
  });

  // Task 2: unit debtor with host, past until -> late.
  assert.equal(byName["demo#2"].wait.owes, "builder on host-b");
  assert.equal(byName["demo#2"].wait.then, "alarm");
  assert.equal(byName["demo#2"].wait.late, true);

  // Seat, owner, operator (with way) and unknown debtor kinds.
  assert.equal(byName["demo#3"].wait.owes, "review-demo#3");
  assert.equal(byName["demo#4"].wait.owes, "architect");
  assert.equal(byName["demo#5"].wait.owes, "designer, topic demo#5");
  assert.equal(byName["demo#6"].wait.owes, "owner");
  assert.equal(byName["demo#7"].wait.owes, "operator");
  assert.equal(byName["demo#7"].wait.way, "hgl-ai land override skip evt-1 --reason TEXT");
  assert.equal(byName["demo#8"].wait.owes, "other");

  // Open tasks (active or queued) without a wait record say so explicitly.
  for (const name of ["demo#9", "demo#10"]) {
    assert.deepEqual(byName[name].wait, {
      says: "Nothing says what this task waits for",
      owes: "",
      since: null,
      until: null,
      then: null,
      way: null,
      late: false,
      missing: true,
    });
  }

  // Unready and ended tasks have no wait line.
  assert.equal(model.task(all, "demo.11", STATUS, [], NOW).wait, null);
  assert.equal(byName["demo#12"].wait, null);
});
