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
