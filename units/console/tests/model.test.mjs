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
const docs = (...tasks) =>
  Object.fromEntries(tasks.map((t) => [`doc.state.task.${t.repo}.${t.issue}`, t]));
const shown = (d) => Object.fromEntries(
  model.tasks(d, STATUS, NOW).groups.map((g) => [g.id, g.rows.map((r) => r.name)]));

test("each task is in one group, by its state", () => {
  const at = "20261223T100000Z";
  const waiting = (reason) => ({ name: "WAITING", since: at, for: reason });
  const all = docs(
    task(1, { name: "CODING", since: at }),
    task(2, { name: "LANDING", since: "20261223T090000Z" }),
    task(3, waiting("owner")),
    task(4, waiting("review")),
    task(5, waiting("room")),
    task(6, { name: "QUEUED", since: at }, { queue: { priority: false, created_at: "2026-12-20T00:00:00Z" } }),
    task(7, { name: "QUEUED", since: at }),
    task(8, { name: "DONE", since: at }, { landed: { place: 9 } }),
    task(9, { name: "DONE", since: "20261222T100000Z" }, { landed: { place: 8 } }),
    task(10, { name: "DONE", since: at }, { closed_at: "2026-12-23T10:00:00Z" }),
  );
  assert.deepEqual(shown(all), {
    work: ["demo#2", "demo#1"],
    person: ["demo#3"],
    waits: ["demo#4"],
    // A task that only waits for a free place is no question to a person.
    queue: ["demo#6", "demo#5"],
    landed: ["demo#8"],
  });
  assert.equal(model.tasks(all, STATUS, NOW).unready, 1);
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
  assert.deepEqual(row.pr, { name: "#40", url: "https://forge.example/o/demo/pulls/40" });
  // A state or a reason that this version does not know is shown as it is stated.
  assert.equal(model.step("WAITING", "moon"), "Waits: moon");
  assert.equal(model.step("SLEEPING"), "SLEEPING");
  assert.equal(model.link(null, "demo", 7), null);
});

test("a row has the title that the task's thread states", () => {
  const all = {
    ...docs(task(7, { name: "CODING", since: "20261223T100000Z" }), task(8, { name: "CODING", since: "20261223T100000Z" })),
    "doc.state.thread.demo.7": { issue_text: { title: "v3 kit: a clock" } },
  };
  assert.deepEqual(model.tasks(all, STATUS, NOW).groups[0].rows.map((r) => r.title), ["v3 kit: a clock", ""]);
  assert.equal(model.task(all, "demo.7", STATUS, NOW).title, "v3 kit: a clock");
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
  assert.deepEqual(seat.change, { from: "In the queue", to: "Waits for its next turn to start" });
});

const at = "20261223T110000Z";
const build = (id, more = {}) => ({
  id, repo: "demo", unit: "kit", purpose: "gate", host: "build-a", platform: "linux", arch: "x86_64",
  status: "running", started_at: at, steps: [], ...more,
});

test("a build says what runs and what the change does not need, and no count", () => {
  const fields = [{ name: "steps", value: 2, total: 75 }, { name: "step", value: "lint" }, { name: "usual_s", value: 840 }];
  const all = {
    ...docs(task(7, { name: "BUILDING", since: at }, { progress: [{ unit: "builder", place: 9, work: { kind: "build", id: "b-1" }, fields }] })),
    "doc.builder.build.b-1": build("b-1", { test_plan: [{ name: "unit" }, { name: "docs", selection: "unrelated" }, { name: "night", trigger_skip: "trigger-mismatch" }] }),
    "doc.builder.build.b-2": build("b-2", {
      unit: "repository", started_at: "20261223T100000Z",
      steps: [{ name: "fmt", status: "pass" }, { name: "test", status: "running" }, { name: "web", status: "skipped", selection: "unrelated" }, { name: "pack", status: "skipped", reason: "a step before it failed" }],
    }),
    "doc.builder.build.b-3": build("b-3", { status: "queued", started_at: "20261223T090000Z" }),
    "doc.tester.run.r-1": build("r-1", { purpose: undefined, kind: "rehearsal" }),
  };
  const rows = model.runs(all, STATUS);
  // The longest first, and what only waits after what runs.
  assert.deepEqual(rows.map((r) => r.id), ["b-2", "b-1", "r-1", "b-3"]);
  const [whole, one, run, queued] = rows;
  assert.deepEqual([one.now, one.usual, one.issue.name, one.of, one.why], [["lint"], "14 min", "demo#7", "demo, kit", "to land"]);
  assert.deepEqual([one.unneeded, one.untested], [[], ["docs", "night"]]);
  assert.deepEqual([whole.now, whole.unneeded, whole.of, whole.issue], [["test"], ["web"], "demo", null]);
  assert.deepEqual([run.kind, run.why, run.now], ["Tests", "rehearsal", []]);
  assert.equal(queued.status, "In the queue");
  assert.ok(!JSON.stringify(rows).includes("75"));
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
  });
  assert.deepEqual(rows.map((r) => `${r.unit} ${r.host}: ${r.says}`), [
    "builder host-a: Started, and was not ready", "rules host-a: Broken",
    "lander host-a: Its new version is tried",
    "bridge host-a: Started, and was ready", "bridge host-b: Has started",
    "cap host-a: Installed", "usage host-a: Not installed",
  ]);
  // Its own last start is newer than what deploy saw.
  assert.equal(rows[3].version, "ccccccccc");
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
    const at = (stamp) => model.clock(model.time(stamp), now, "en-US");
    assert.equal(at("20261223T133000Z"), "17:30");
    // Midnight is the zone's own, and it is 00, not 24.
    assert.equal(at("20261222T201500Z"), "00:15");
    assert.equal(at("20261222T195900Z"), "Dec 22, 2026, 23:59");
    assert.equal(at("20261223T201500Z"), "Dec 24, 2026, 00:15");
    assert.equal(at(null), "");
  } finally {
    if (zone === undefined) delete process.env.TZ;
    else process.env.TZ = zone;
  }
});
