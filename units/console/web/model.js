// What the page says, from the documents as they are. No document's field is worked out
// here: a row is put in a group by its state, sorted by its own fields, and put in words.

const TASK = "doc.state.task.";
const RULES = "doc.rules.rules";

/** The step in words, by `state.name`. */
const STEPS = {
  QUEUED: "In the queue",
  CODING: "Writing the change",
  FIXING: "Correcting the change",
  REVIEWING: "Under review",
  DEBUGGING: "Looking for the cause of a failure",
  BUILDING: "Building",
  TESTING: "Testing",
  LANDING: "Landing",
  DONE: "Done",
};

/** What a WAITING task waits for, by `state.for`. */
const WAITS = {
  review: "Waits for a review",
  signoff: "Waits for a sign-off",
  build: "Waits for a build",
  test: "Waits for a test run",
  queue: "Waits for its turn to land",
  owner: "Waits for a person",
  hold: "Held back by a hold",
  room: "Waits for a free place",
  allowance: "Waits until an account may work again",
  family: "Waits for a model family that may review it",
  push: "Waits for the push of a finished turn",
  change: "Waits for another change",
  turn: "Waits for its next turn to start",
};

/** `state.detail` of a wait for a turn is the kind of its note. */
const NOTES = {
  assign: "to begin the work",
  sendback: "to correct what was sent back",
  review: "to review",
  signoff: "to sign off",
  debug: "to look for the cause of a failure",
  test: "to test",
  "write-tests": "to write tests",
  build: "with the result of a build",
  report: "with the answer to its question",
  answer: "with an answer",
};

export const ROLES = {
  impl: "writes",
  review: "reviews",
  debug: "debugs",
  test: "tests",
  pin: "updates pins",
};

/** A stamp of the hub, `YYYYMMDDTHHMMSSZ`, or a forge time, in milliseconds. */
export function time(stamp) {
  const m = /^(\d{4})(\d\d)(\d\d)T(\d\d)(\d\d)(\d\d)Z$/.exec(stamp ?? "");
  const at = m ? Date.UTC(m[1], m[2] - 1, m[3], m[4], m[5], m[6]) : Date.parse(stamp);
  return Number.isNaN(at) ? null : at;
}

/** A length of time in words, its two largest parts. */
export function length(ms) {
  const minutes = Math.floor(ms / 60_000);
  if (minutes < 1) return "less than a minute";
  const [days, hours, rest] = [Math.floor(minutes / 1440), Math.floor((minutes % 1440) / 60), minutes % 60];
  const parts = [[days, "d"], [hours, "h"], [rest, "min"]].filter(([n]) => n > 0);
  return parts.slice(0, 2).map(([n, unit]) => `${n} ${unit}`).join(" ");
}

export const ago = (stamp, now) => {
  const at = time(stamp);
  return at === null ? "" : length(Math.max(0, now - at));
};

/** A state, or a change of a timeline, in words. `reason` is `state.for`. */
export function step(name, reason) {
  if (name === "WAITING") return WAITS[reason] ?? (reason ? `Waits: ${reason}` : "Waits");
  return STEPS[name] ?? name ?? "";
}

function detail(state) {
  if (!state?.detail) return "";
  return (state.for === "turn" && NOTES[state.detail]) || state.detail;
}

/** The address with `{repo}` and `{n}` filled in; `null` without a template. */
export function link(template, repo, n) {
  if (!template || !n) return null;
  return template.replace("{repo}", encodeURIComponent(repo)).replace("{n}", encodeURIComponent(n));
}

const role = (r) => ROLES[r] ?? (r?.startsWith("review-") ? `reviews (${r.slice(7)})` : r);

/** Each worker of the task as its binding has it: the model, the account, what it does. */
const workers = (task) =>
  (task.workers ?? []).map((w) => ({
    who: w.model ? `${w.model} @ ${w.account}` : role(w.worker.role),
    does: w.model ? role(w.worker.role) : "",
    host: w.host,
  }));

/** The queue's order, as `hgl-ai status` has it (units/state/src/command.rs, `prioritise`). */
export function inOrder(tasks, first) {
  const rank = (t) => (first.includes(t.repo) ? first.indexOf(t.repo) : first.length);
  const opened = (t) => time(t.queue?.created_at) ?? 0;
  const text = (a, b) => (a < b ? -1 : a > b ? 1 : 0);
  return [...tasks].sort((a, b) =>
    !a.queue - !b.queue ||
    !a.priority - !b.priority ||
    rank(a) - rank(b) ||
    opened(a) - opened(b) ||
    text(a.repo, b.repo) ||
    a.issue - b.issue);
}

const since = (t) => time(t.state?.since) ?? 0;

/** Which group a task is in, by its own fields; `null`: it is not shown. */
function group(t, now, landedHours) {
  const state = t.state?.name;
  if (state === "DONE") {
    return t.landed && now - since(t) < landedHours * 3_600_000 ? "landed" : null;
  }
  if (t.closed_at) return null;
  if (state === "WAITING") {
    if (t.state.for === "owner") return "person";
    return t.state.for === "room" ? "queue" : "waits";
  }
  if (state && state !== "QUEUED") return "work";
  return t.queue ? "queue" : "unready";
}

export function row(key, t, status) {
  return {
    key,
    name: `${t.repo}#${t.issue}`,
    // Unit state does not state it yet (hgl-ai#3825).
    title: t.title ?? "",
    issue: link(status.issue_url, t.repo, t.issue),
    group: null,
    step: t.landed && t.state?.name === "DONE" ? "Landed" : step(t.state?.name ?? "QUEUED", t.state?.for),
    detail: detail(t.state),
    since: t.state?.since ?? null,
    workers: workers(t),
    round: t.round ?? null,
    priority: t.priority === true,
    pr: t.pr ? { name: `#${t.pr.number}`, url: link(status.pr_url, t.repo, t.pr.number) } : null,
  };
}

export const GROUPS = [
  { id: "work", title: "In work", empty: "No task is in work." },
  { id: "person", title: "Waits for a person", empty: "Nothing waits for a person." },
  { id: "waits", title: "Waits for something else", empty: "No other task waits." },
  { id: "queue", title: "Queue", empty: "The queue is empty." },
  { id: "landed", title: "Landed", empty: "Nothing landed in this time." },
];

/** The groups with their rows, and how many open issues are in none of them. */
export function tasks(docs, status, now) {
  const of = Object.fromEntries(GROUPS.map((g) => [g.id, []]));
  let unready = 0;
  const keys = new Map();
  for (const [name, t] of Object.entries(docs)) {
    if (!name.startsWith(TASK)) continue;
    const id = group(t, now, status.landed_hours);
    if (id === "unready") unready += 1;
    if (!of[id]) continue;
    keys.set(t, name.slice(TASK.length));
    of[id].push(t);
  }
  of.queue = inOrder(of.queue, docs[RULES]?.queue_priority ?? []);
  for (const id of ["work", "person", "waits"]) of[id].sort((a, b) => since(a) - since(b));
  of.landed.sort((a, b) => since(b) - since(a));
  const groups = GROUPS.map((g) => ({
    ...g,
    title: g.id === "landed" ? `Landed in the last ${status.landed_hours} h` : g.title,
    rows: of[g.id].map((t) => ({ ...row(keys.get(t), t, status), group: g.id })),
  }));
  return { groups, unready };
}

export const task = (docs, key, status, now) => {
  const t = docs[TASK + key];
  return t ? { ...row(key, t, status), group: group(t, now, status.landed_hours) } : null;
};

/** The place in the hub of the last event folded into a task: its timeline has it too. */
export const folded = (docs, key) => docs[TASK + key]?.folded?.place ?? 0;

const EVENTS = {
  "evt.bridge.seat": "Worker",
  "evt.bridge.turn": "Turn",
  "evt.bridge.note": "Note",
  "evt.coordinator.decision": "Decision",
  "evt.builder.built": "Build ended",
  "evt.builder.not_run": "Build not run",
  "evt.builder.progress": "Build",
  "evt.tester.verdict": "Tests ended",
  "evt.tester.not_run": "Tests not run",
  "evt.tester.run": "Test run",
  "evt.tester.progress": "Test run",
  "evt.roles.ready": "Ready for review",
  "evt.roles.receipt": "Review",
  "evt.roles.signoff": "Sign-off",
  "evt.roles.blocked": "Blocked",
  "evt.lander.landed": "Landed",
  "evt.lander.refused": "Landing refused",
  "evt.lander.status": "Landing",
  "evt.forge.issue": "Issue",
  "evt.forge.pr": "Pull request",
  "evt.usage.cost": "Cost",
};

const seat = (s) => {
  if (!s || typeof s === "string") return s ?? "";
  if (s.kind === "control") return s.name;
  return s.kind === "topic" ? `${s.name}, topic ${s.repo}#${s.issue}` : `${s.role}-${s.repo}#${s.issue}`;
};

function note(n) {
  if (!n) return "";
  const what = (n.kind ?? "note").replace(/^note\./, "");
  const to = n.seat ? ` to ${seat(n.seat)}` : "";
  const from = n.sender ? ` from ${seat(n.sender)}` : "";
  return `${what}${from}${to}: ${n.state === "ended" ? `ended, ${n.end}` : n.state}`;
}

/** A timeline, newest first. */
export const timeline = (rows) =>
  rows.map((r) => ({
    place: r.place,
    at: r.at,
    event: EVENTS[r.kind] ?? r.kind,
    kind: r.kind,
    says: r.summary ?? note(r.note),
    change: r.change ? { from: step(r.change.from), to: step(r.change.to, r.change.for) } : null,
    sender: r.sender,
  })).reverse();
