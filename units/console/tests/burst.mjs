// What the page is told: a whole fleet, and then messages that come close together, as when a
// change lands and the next work starts. For smooth.test.mjs.

const NOW = Date.UTC(2026, 11, 23, 12);
const stamp = (minutes) => `${new Date(NOW - minutes * 60_000 - 20_000).toISOString().slice(0, 19).replaceAll(/[-:]/g, "")}Z`;
const TITLES = [
  "keep a build's log when its host is lost", "ask for a review once for each head", "say why a task waits",
  "read the usage of each account again after a reset", "land two changes that touch different units at once",
  "stop a test that writes nothing", "name the unit of a failed check", "show the owner's answer on its card",
];
const UNITS = ["builder", "state", "lander"];
const SOURCES = { "doc.state.task.": null };

const task = (issue, name, minutes, more = {}) => ({
  [`doc.state.task.demo.${issue}`]: {
    repo: "demo", issue, labels: [`unit:${UNITS[issue % 3]}`], state: { name, since: stamp(minutes), ...(more.for && { for: more.for }) }, round: 1,
    workers: name === "QUEUED" ? [] : [{ worker: { role: "impl" }, host: "host-a", account: "a" }],
    ...(name === "QUEUED" && { queue: { priority: false, created_at: `2026-12-2${issue % 3}T00:00:00Z` } }),
    ...(name === "DONE" && { landed: { place: issue } }),
  },
});
const title = (issue) => ({
  [`doc.state.thread.demo.${issue}`]: { issue_text: { title: `v3 ${UNITS[issue % 3]}: ${TITLES[issue % TITLES.length]} (${issue})` } },
});
const build = (id, issue, status, more = {}) => ({
  [`doc.builder.build.${id}`]: { id, repo: "demo", unit: "state", purpose: "ready", issue, host: "host-a", status, started_at: stamp(9), total_steps: 5, steps: [{ name: "clippy", status: "running" }], ...more },
});
const account = (id, used) => ({
  [`doc.usage.account.${id}`]: { runtime: "claude", account: id, label: `Account ${id}`, host: "host-a", observed_at: stamp(1), buckets: [{ scope: "all", window: "week", used_pct: used, resets_at: stamp(-3000) }] },
});
const load = (host, cpu) => ({
  [`doc.bridge.load.${host}`]: { host, at: stamp(0), every_s: 3600, now: { cpu_pct: cpu, mem_used_bytes: cpu * 1e9, mem_total_bytes: 1e11 }, history_every_s: 600, history: [] },
});
const range = (from, to) => Array.from({ length: to - from + 1 }, (_, i) => from + i);

const now = `${new Date(NOW).toISOString().slice(0, 19).replaceAll(/[-:]/g, "")}Z`;
export const update = (...docs) => ({ now, docs: Object.assign({}, ...docs) });

/** All there is. `tuning` is what the page is told of its settings. */
export const whole = (tuning = {}) => ({
  ...update(
    ...range(1, 60).map(title),
    ...range(1, 8).map((n) => task(n, ["CODING", "BUILDING", "REVIEWING"][n % 3], 10 * n)),
    ...range(21, 32).map((n) => task(n, "QUEUED", 60)),
    ...range(41, 52).map((n) => task(n, "DONE", n)),
    build("b1", 1, "running"), build("b2", 2, "running"), build("b3", 3, "queued", { queue_position: 1 }),
    ...["a", "b", "c"].map((id, i) => account(id, 20 + 20 * i)),
    ...["host-a", "host-b"].map((host, i) => load(host, 30 + 30 * i)),
  ),
  all: true,
  status: { lost: null, sources: SOURCES, refused: [], landed_hours: 168, beat_seconds: 300, draw_ms: 1000, glide_ms: 300, weekday_days: 6, ...tuning },
});

/** An open question to the owner. One about a task that waits for a person comes first. */
export const question = (id, minutes, issue) => ({
  [`doc.owner.thread.${id}`]: {
    id, kind: "question", state: "open", title: id, question: `What about ${id}?`, seat: "operator", created_at: stamp(minutes), updated_at: stamp(minutes),
    options: [{ label: "a", line: "The one" }, { label: "b", line: "The other" }], suggested: "a", ...(issue && { issue: `demo#${issue}` }),
  },
});

/** The rules with these ways of working, by their ids. */
export const ways = (lines) => ({ "doc.rules.rules": { ways: lines } });

/** What the deputy may do, with `more` rows, how its cards did, its turns, what wakes it and what was counted. The
 *  figures are invented. */
export const deputy = (more = {}) => ({
  "doc.rules.rules": {
    deputy: { host: "host-a", name: "aide_1", limits: { task: 20 } },
    powers: {
      task: { asked: "at_once", alone: "tap" }, pass: { asked: "at_once", alone: "at_once" }, decision: { asked: "at_once", alone: "never" },
      priority: { asked: "tap", alone: "tap" }, rule: { asked: "tap", alone: "tap" }, way: { asked: "tap", alone: "tap" },
      again: { asked: "tap", alone: "tap" }, end_run: { asked: "tap", alone: "tap" }, land: { asked: "tap", alone: "tap" }, ...more,
    },
    wakes: { rows: [
      { event: "evt.deploy.rolled_back", stage: "count" },
      { event: "evt.watcher.stall", when: { kind: ["stuck_bridge"] }, stage: "beside", per_day: 10 },
    ] },
  },
  "doc.owner.acts": { rows: [
    { act: "task", cards: 20, unchanged: 20, declined: 0, replaced: 0, undone: 0, offer: true },
    { act: "rule", cards: 7, unchanged: 4, declined: 2, replaced: 1, undone: 1, offer: false },
  ] },
  "doc.notifier.wakes": { days: {
    20261222: [{ event: "evt.watcher.stall", when: { "(rows)": ["others"] }, stage: "beside", wakes: 31, events: 44, notes: 10 },
      { event: "evt.watcher.stall", when: { kind: ["stuck_bridge"] }, stage: "beside", wakes: 2, events: 3, notes: 1 }],
    20261223: [{ event: "evt.deploy.rolled_back", stage: "count", wakes: 2, events: 5, notes: 0 },
      { event: "evt.watcher.stall", when: { kind: ["stuck_bridge"] }, stage: "beside", wakes: 12, events: 17, notes: 10 }],
  } },
  "doc.usage.seat.control.aide_5f1": { days: range(1, 16).flatMap((n) => {
    const day = `2026-12-${String(24 - n).padStart(2, "0")}`;
    return [
      { day, for: "said", model: "model-a", turns: n, cost: { input_tokens: 41_000 * n, output_tokens: 920 * n, cost: 0.5 * n, currency: "USD" } },
      { day, for: "wake", model: "model-a", turns: 2, unknown: 1, cost: { input_tokens: 12_000, output_tokens: 110 } },
    ];
  }) },
});

/** Triage rules, seat status and 16 days of triage passes. The figures are invented. */
export const triage = (seat = {}) => ({
  "doc.rules.rules": {
    repos: ["hgl-ai"],
    triage: { repos: ["hgl-ai"], new_issues: 50, schedule: "triage" },
  },
  "doc.state.seat.control.triage_5f1": {
    role: "triage",
    state: "idle",
    activity: { observed_since: "20261201T000000Z", last_turn_ended_at: "20261223T100000Z" },
    ...seat,
  },
  "doc.usage.seat.control.triage_5f1": { days: range(1, 16).map((n) => ({
    day: `2026-12-${String(24 - n).padStart(2, "0")}`,
    for: "triage",
    model: "model-a",
    turns: 2,
    cost: { input_tokens: 80_000, output_tokens: 2_400, cost: 0.6, currency: "USD" },
  })) },
});

/** A conversation with one proposal of the deputy, to change a rule. */
export const proposal = (id, minutes, more = {}) => ({
  [`doc.owner.thread.${id}`]: {
    id, kind: "conversation", state: "open", title: id, seat: "deputy", created_at: stamp(minutes), updated_at: stamp(minutes),
    proposals: [{
      id: "p1", at: stamp(minutes), act: "rule", note: "n1", sentence: "Work on eight tasks at once.", state: "waiting",
      request: { kind: "req.rules.set", body: { key: "tasks_in_hand", value: 8 } },
      shows: { key: "tasks_in_hand", now: 6, then: 8 }, ...more,
    }],
  },
});

/** The messages, in their order. The last one alone gives task 60 a place. */
export const burst = () => [
  update(task(1, "BUILDING", 0)),
  update({ "doc.builder.build.b2": null }),
  update(task(2, "REVIEWING", 0)),
  update(task(8, "DONE", 0)),
  update(account("a", 64), load("host-a", 71)),
  update(task(21, "CODING", 0)),
  update(build("b3", 3, "running")),
  update(task(24, "CODING", 0)),
  update(build("b4", 21, "queued", { queue_position: 1 })),
  update(task(5, "WAITING", 0, { for: "owner" })),
  update(load("host-b", 12)),
  update(task(60, "LANDING", 0)),
];
