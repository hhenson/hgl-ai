// What the page says, from the documents as they are. No document's field is worked out
// here: a row is put in a group by its state, sorted by its own fields, and put in words.

const TASK = "doc.state.task.";
const USUAL = "doc.state.usual.";
const RULES = "doc.rules.rules";
const THREAD = "doc.state.thread.";
const BUILD = "doc.builder.build.";
const RUN = "doc.tester.run.";
const DEPLOYED = "doc.deploy.host.";
const HOST = "doc.state.host.";
const ACCOUNT = "doc.usage.account.";
const USAGE_HOST = "doc.usage.host.";
const ASKED = "doc.owner.thread.";
const LOAD = "doc.bridge.load.";
const OPEN = "doc.coordinator.accounts";
const WAIT = "doc.coordinator.wait.task.";
const CARDS = "doc.owner.acts";
const SEAT = "doc.usage.seat.control.";
const CONTROL_SEAT = "doc.state.seat.control.";
const WORKER = "doc.state.seat.worker.";
export const COUNTS = "doc.notifier.wakes";
export const SEAT_USAGE = "doc.usage.seat.";

/** The documents under a prefix, each with the rest of its name. */
export const under = (docs, prefix) =>
  Object.entries(docs).filter(([name]) => name.startsWith(prefix)).map(([name, doc]) => [name.slice(prefix.length), doc]);
const text = (a, b) => (a < b ? -1 : a > b ? 1 : 0);

/** The step in words, by `state.name`. */
const STEPS = {
  QUEUED: "Idle",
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
  blocked: "Reported as blocked",
  hold: "Held back by a hold",
  paused: "Dispatch paused",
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
export function length(ms, least = "less than a minute") {
  const minutes = Math.floor(ms / 60_000);
  if (minutes < 1) return least;
  const [days, hours, rest] = [Math.floor(minutes / 1440), Math.floor((minutes % 1440) / 60), minutes % 60];
  const parts = [[days, "d"], [hours, "h"], [rest, "min"]].filter(([n]) => n > 0);
  return parts.slice(0, 2).map(([n, unit]) => `${n} ${unit}`).join(" ");
}

export const ago = (stamp, now, least = undefined) => {
  const at = time(stamp);
  return at === null ? "" : length(Math.max(0, now - at), least);
};

/** A state, or a change of a timeline, in words. `reason` is `state.for`. */
export function step(name, reason) {
  if (name === "WAITING") return WAITS[reason] ?? (reason ? `Waits: ${reason}` : "Waits");
  return STEPS[name] ?? name ?? "";
}

const labelledBlocked = (t) => t.labels?.some((l) => l.toLowerCase() === "blocked");

/**
 * Whether the wait is a reported block. `state.origin` tells, where it is stated: a report and a
 * decision can have the same label and text. A row from before that field has only the marker.
 */
const reported = (t) => t.state?.name === "WAITING" && t.state.for === "owner"
  && (t.state.origin ? t.state.origin === "report" : t.state.detail === "blocked");

/**
 * The task's state, with a reported block by a word of its own. `asked`: a question about the
 * task is open, so a block waits for the answer.
 */
function stateOf(t, asked = false) {
  if (reported(t) && !asked) return { ...t.state, for: "blocked" };
  if (t.state?.paused) return { ...t.state, for: "paused" };
  return t.state;
}

/** Whether a person has to do something before the task goes on. */
const person = (t, asked) => stateOf(t, asked)?.for === "owner";

/** The key of a task by its name, `demo.7` of `demo#7`; `null` for another text. */
export const keyOf = (name) => (/^[\w.-]+#\d+$/.test(name ?? "") ? name.replace("#", ".") : null);

/** The tasks that an open question is about, by their keys. */
const asking = (docs) =>
  new Set(under(docs, ASKED).filter(([, q]) => q.kind === "question" && q.state === "open").map(([, q]) => keyOf(q.issue)));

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

const moneyOf = (n, currency) => `${n.toFixed(2)} ${currency}`;
const tokensOf = (input, output, locale) =>
  `${input.toLocaleString(locale)} tokens in, ${output.toLocaleString(locale)} out`;

/** A `figure.v1` cost and token total in words, or `null` where none is recorded. */
export function figure(c, locale = []) {
  if (!c || typeof c !== "object") return null;
  const money = Number.isFinite(c.cost) && c.currency ? moneyOf(c.cost, c.currency) : "";
  const hasTokens = Number.isFinite(c.input_tokens) || Number.isFinite(c.output_tokens);
  if (!money && !hasTokens) return null;
  const tokens = hasTokens ? tokensOf(c.input_tokens ?? 0, c.output_tokens ?? 0, locale) : "";
  return { says: money || tokens, money, tokens };
}

/** Each worker of the task as its binding has it: the model, the account, what it does and what it cost. */
const workers = (task, locale) =>
  (task.workers ?? []).map((w) => ({
    who: w.model ? `${w.model} @ ${w.account}` : role(w.worker.role),
    does: w.model ? role(w.worker.role) : "",
    host: w.host,
    cost: figure(w.cost, locale),
  }));

/** The queue's order, as `hgl-ai status` has it (units/state/src/command.rs, `prioritise`). */
export function inOrder(tasks, first) {
  const rank = (t) => (first.includes(t.repo) ? first.indexOf(t.repo) : first.length);
  const opened = (t) => time(t.queue?.created_at) ?? 0;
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
function group(t, now, landedHours, asked) {
  const { name: state, for: reason } = stateOf(t, asked) ?? {};
  if (state === "DONE") {
    return t.landed && now - since(t) < landedHours * 3_600_000 ? "landed" : null;
  }
  if (t.closed_at) return null;
  // A dispatch pause and a full pool both leave the task in queue order.
  if (activeTask(state, reason)) return "active";
  if (state === "WAITING") return "queue";
  return t.queue ? "queue" : "unready";
}

/** Its parts on the way from the first line to `main`. */
export const WAY = ["Write", "Build", "Test", "Review", "Land"];

/** The part of the way that a state belongs to. A state that does not tell has none. */
const PART = {
  CODING: 0, FIXING: 0, DEBUGGING: 0, BUILDING: 1, TESTING: 2, REVIEWING: 3, LANDING: 4,
  push: 0, build: 1, test: 2, review: 3, signoff: 3, family: 3, queue: 4,
};
/** The same for a wait for a turn, by the kind of its note. */
const TURN = { assign: 0, sendback: 0, debug: 0, build: 0, report: 0, answer: 0, "write-tests": 2, test: 2, review: 3, signoff: 3 };

/** Where on the way a task is, as an index of `WAY`; `null` where its state does not tell. */
export function part(state) {
  if (state?.name !== "WAITING") return PART[state?.name] ?? null;
  return (state.for === "turn" ? TURN[state.detail] : PART[state.for]) ?? null;
}

/** A priority in front of a title: `[P2]`, `[P2/P3]`, `P2:` or `P2 —`. Only a fault has one. */
const PRIORITY = /^(?:\[P\d(?:\/P\d)*\]\s*|P\d\s*(?::|—)\s*)+/;

/**
 * An issue's title as a sentence, and the part of the project that it names in front:
 * `[P2] v3 builder: a retry loses its error (#7)` is `A retry loses its error`, of `builder`.
 */
export function sentence(title) {
  const plain = title.replace(PRIORITY, "").replace(/\s*\([^()]*#\d+[^()]*\)$/, "").trim();
  const m = /^(?:v\d\s+)?([a-z][\w-]*(?:,\s*[a-z][\w-]*)*)?\s*(?::|—)\s+(.+)$/.exec(plain);
  const [area, says] = m && m[1] !== "unit" ? [m[1] ?? "", m[2]] : ["", plain];
  // A name stays as it is written, such as `ok_value` or `isOpen`.
  const first = says.split(/\s/)[0];
  const name = /[^a-z'’,;-]/.test(first) || /^h(gl|graph)$/.test(first);
  return { area, says: name ? says : says.charAt(0).toUpperCase() + says.slice(1) };
}

const titled = (docs, key) => docs[THREAD + key]?.issue_text?.title ?? "";

/** The round, behind the step in words. A correction belongs to no review yet. */
function rounds({ round, state }) {
  if (!round) return "";
  if (state?.name === "FIXING") return `, after review\u00a0${round}`;
  return round > 1 ? `, round\u00a0${round}` : "";
}

/** What a person does about a task that waits for one. */
function act(state, asked) {
  if (asked) return "Answer its question";
  return state.detail ? "Read why it stopped and decide" : "Look why it stopped";
}

/** Whether an open task is in work or waiting outside the dispatch queue. */
function activeTask(state, reason) {
  return Boolean(state && state !== "DONE" && state !== "QUEUED" && reason !== "room" && reason !== "paused");
}

/**
 * The usual duration in whole seconds for an active task's current step from
 * `doc.state.usual.<repo>`. Use the repository row unless one unit row matches.
 */
function usualFor(docs, t) {
  const rows = docs[USUAL + token(t.repo)]?.rows;
  if (!rows?.length) return null;
  const state = t.state;
  const same = (r) => r.state === state.name && (r.for ?? null) === (state.for ?? null);
  const units = rows.filter((r) => same(r) && r.unit && t.labels?.includes(`unit:${r.unit}`));
  const matched = units.length === 1 ? units[0] : rows.find((r) => same(r) && !r.unit);
  return typeof matched?.usual_s === "number" && matched.usual_s >= 0 ? matched.usual_s : null;
}

/** The turns that run now, by the key of their task, the longest first. A seat's name is its role and its task. */
export function turning(docs) {
  const of = new Map();
  for (const [seat, { turn }] of under(docs, WORKER)) {
    const [by, key] = [seat.slice(0, seat.indexOf(".")), seat.slice(seat.indexOf(".") + 1)];
    if (time(turn?.started_at) === null) continue;
    of.set(key, [...(of.get(key) ?? []), { by, since: turn.started_at }].sort((a, b) => time(a.since) - time(b.since)));
  }
  return of;
}

/**
 * Each turn with how long it has run. `most` is the limit of its model's run as the console's
 * setting has it. That run begins after the turn, so the two are not one clock.
 */
const lasting = (turns, { turn_minutes: most }, now) => (now === null ? [] : turns).map(({ by, since: at }) => ({
  who: role(by),
  since: at,
  says: ago(at, now),
  most: most ? length(most * 60_000) : "",
}));

/**
 * What to hold while the turns of a task are counted, or `null`: `held` still stands. The count
 * is asked for again when `rows` names other turn events, and some time after it failed.
 */
export function recount(held, key, rows, now) {
  // A timeline that was made again can differ before its last event too.
  const events = rows.filter((r) => r.kind === "evt.bridge.turn").map((r) => `${r.place} ${r.id}`).join("\n");
  const same = held?.key === key;
  if (same && held.events === events && !(held.why && now > held.again)) return null;
  return { key, events, told: same ? held.told : undefined };
}

/** How many of the task's turns ended at the time limit, from what is held of its count. */
export function limited(key, held) {
  if (held?.key !== key) return null;
  if (held.why) return { says: "not known", bad: false, more: held.why };
  if (!held.told) return null;
  const { ended, limited: n, unread } = held.told;
  const more = unread ? `${unread} ${unread === 1 ? "record of a turn" : "records of turns"} cannot be read` : "";
  if (!ended) return { says: unread ? "not known" : "0, no turn has ended yet", bad: false, more };
  return { says: `${n} of ${unread ? `the ${ended} that can be read` : ended}`, bad: n > 0, more };
}

/** What an open task with no wait record reads on the monitor. */
const MISSING_WAIT = "Nothing says what this task waits for";

/** Who must move next for a `wait.v1` record, in words. Unknown kinds read as "other". */
function owes(owed) {
  if (!owed || typeof owed !== "object") return "";
  if (owed.unit) return owed.unit.host ? `${owed.unit.name} on ${owed.unit.host}` : owed.unit.name ?? "";
  if (owed.seat) return seat(owed.seat);
  if ("owner" in owed) return "owner";
  if ("operator" in owed) return "operator";
  return Object.keys(owed).length ? "other" : "";
}

/** The task's `wait.v1` record as the monitor shows it, or `null` for an ended/unready task. */
function waitOf(docs, key, stateName, t, now) {
  if (!docs || stateName === "DONE" || t.closed_at) return null;
  const w = docs[WAIT + key];
  if (w && typeof w === "object") {
    const untilMs = time(w.until);
    return {
      says: w.says ?? "",
      owes: owes(w.owed_by),
      since: w.since ?? null,
      until: w.until ?? null,
      then: w.then ?? null,
      way: w.way ?? null,
      late: Boolean(untilMs !== null && now !== null && now > untilMs),
      missing: false,
    };
  }
  if (stateName === "QUEUED" && !t.queue) return null;
  return {
    says: MISSING_WAIT,
    owes: "",
    since: null,
    until: null,
    then: null,
    way: null,
    late: false,
    missing: true,
  };
}

/** `title` is the issue's, from the task's thread. `asked`: a question about it is open. `busy`: `turning`. */
export function row(key, t, status, title = "", asked = false, locale = [], docs = null, now = null, busy = new Map()) {
  const name = `${t.repo}#${t.issue}`;
  const { area, says } = sentence(title);
  const state = stateOf(t, asked);
  const stateName = state?.name ?? "QUEUED";
  const blocked = state?.for === "blocked";
  const landed = t.landed && stateName === "DONE";
  // The title of a fault says what was wrong, so alone it reads as if that had landed.
  const fixed = landed && PRIORITY.test(title) ? "Fixed: " : "";
  const stopped = t.state?.for === "owner" || (labelledBlocked(t) && !busy.has(key));
  const usualSec = docs && !stopped && !t.closed_at && activeTask(stateName, state?.for)
    ? usualFor(docs, t) : null;
  const usualMs = usualSec === null ? null : usualSec * 1000;
  // Eligibility can change without a change of state.
  const since = stateName === "QUEUED" ? null : state?.since ?? null;
  const started = time(since);
  return {
    key,
    name,
    repo: t.repo,
    title: says ? fixed + says : name,
    area,
    issue: link(status.issue_url, t.repo, t.issue),
    state: stateName,
    step: landed ? "Landed"
      : stateName === "QUEUED" ? (t.queue ? "In the queue" : "Not ready")
      : asked && state?.for === "owner" ? "Waits for the owner’s answer"
      : step(stateName, state?.for),
    part: part(state),
    waits: stateName === "WAITING",
    wait: waitOf(docs, key, stateName, t, now),
    // The bare marker says no more than the step does.
    detail: blocked && state.detail === "blocked" ? "" : detail(state),
    blocked,
    person: person(t, asked),
    act: person(t, asked) ? act(state, asked) : "",
    since,
    usual: usualMs === null ? "" : length(usualMs),
    usualMs,
    late: Boolean(usualMs !== null && started !== null && now !== null && now - started > usualMs),
    turns: stateName === "DONE" ? [] : lasting(busy.get(key) ?? [], status, now),
    workers: workers(t, locale),
    cost: figure(t.cost, locale),
    round: t.round || null,
    says: rounds(t),
    priority: t.priority === true,
    pr: t.pr ? { name: `#${t.pr.number}`, url: link(status.pr_url, t.repo, t.pr.number) } : null,
  };
}

/**
 * The tasks: those on their way, the queue in its order, and what landed, the newest
 * first. Of those on their way, first what waits for a person, then the nearest to `main`.
 */
export function tasks(docs, status, now, locale = []) {
  const of = { active: [], queue: [], landed: [] };
  let unready = 0;
  const named = new Map();
  const asked = asking(docs);
  const busy = turning(docs);
  for (const [key, t] of under(docs, TASK)) {
    const id = group(t, now, status.landed_hours, asked.has(key));
    if (id === "unready") unready += 1;
    if (!of[id]) continue;
    named.set(t, row(key, t, status, titled(docs, key), asked.has(key), locale, docs, now, busy));
    of[id].push(t);
  }
  const [first, place] = [(t) => named.get(t).person, (t) => named.get(t).part ?? -1];
  of.active.sort((a, b) => first(b) - first(a) || place(b) - place(a) || since(a) - since(b));
  of.landed.sort((a, b) => since(b) - since(a));
  of.queue = inOrder(of.queue, docs[RULES]?.queue_priority ?? []);
  const rows = Object.fromEntries(Object.entries(of).map(([id, list]) => [id, list.map((t) => named.get(t))]));
  return { ...rows, unready };
}

/** The label that puts an issue in a theme has this before the id of the theme. */
const THEME = "theme:";
/** The hours for which a landing counts for its theme: a week, and the last day of it. */
const [WEEK, LAST_DAY] = [168, 24];

/** The id of the task's theme, the first by name of several; `null` without one. */
const themeOf = (t) =>
  (t.labels ?? []).filter((l) => l.startsWith(THEME) && l.length > THEME.length).sort(text)[0]?.slice(THEME.length) ?? null;

/** An id as words: `rust-runtime` is `Rust runtime`. */
function worded(id) {
  const words = id.replace(/[-_]+/g, " ").trim() || id;
  return words.charAt(0).toUpperCase() + words.slice(1);
}

/**
 * What is in work, landed, in the queue and not started, by repository and theme. The repositories
 * are in the order of their newest landing, as on the page "Landed", then by name, with those that
 * the rules name. In each, first the themes with nobody on them, then those with the most in work,
 * and last (`id` is `null`) what has no theme. `hours`: how far back a landing counts, less than a
 * week where the page is told less. Then nobody can say on which themes there is nobody: `nobody`
 * of a repository is `null`. So is `lately` of a theme where the page is told less than a day.
 */
export function themes(docs, status, now, locale = []) {
  const hours = Math.min(WEEK, status.landed_hours);
  const { active, queue, landed } = tasks(docs, status, now, locale);
  const asked = asking(docs);
  // A record without labels says nothing about its issue, which may have been closed long ago.
  const open = under(docs, TASK)
    .filter(([key, t]) => t.labels && group(t, now, hours, asked.has(key)) === "unready")
    // In one repository the lower number is the older issue.
    .sort(([, a], [, b]) => a.issue - b.issue)
    .map(([key, t]) => ({
      ...row(key, t, status, titled(docs, key), asked.has(key), locale, docs, now),
      stopped: labelledBlocked(t),
    }));
  const within = (r, most) => now - time(r.since) < most * 3_600_000;
  const told = landed.filter((r) => within(r, WEEK)).map((r) => ({ ...r, title: docs[TASK + r.key].headline ?? r.title }));

  const repos = new Map(landed.map((r) => [r.repo, new Map()]));
  for (const repo of [...(docs[RULES]?.repos ?? []), ...[...active, ...queue, ...open].map((r) => r.repo)].sort(text)) {
    if (!repos.has(repo)) repos.set(repo, new Map());
  }
  for (const [part, rows] of Object.entries({ active, landed: told, queue, open })) {
    for (const r of rows) {
      const [of, id] = [repos.get(r.repo), themeOf(docs[TASK + r.key])];
      if (!of.has(id)) of.set(id, { id, name: id === null ? "No theme yet" : worded(id), active: [], landed: [], queue: [], open: [] });
      of.get(id)[part].push(r);
    }
  }
  return {
    hours,
    repos: [...repos].map(([repo, of]) => {
      const rows = [...of.values()].map((x) => ({
        ...x,
        blocked: x.open.filter((r) => r.stopped).length,
        lately: hours < LAST_DAY ? null : x.landed.filter((r) => within(r, LAST_DAY)).length,
        nobody: hours === WEEK && x.id !== null && x.open.length > 0 && !x.active.length && !x.queue.length && !x.landed.length,
      })).sort((a, b) => (a.id === null) - (b.id === null) || b.nobody - a.nobody || b.active.length - a.active.length || text(a.id, b.id));
      return { repo, themes: rows, working: rows.reduce((n, x) => n + x.active.length, 0), nobody: hours < WEEK ? null : rows.filter((x) => x.nobody).length };
    }),
  };
}

/** How many of each, the most first: `[["builder", 3], ["lander", 1]]`. */
function count(names) {
  const of = new Map();
  for (const n of names) of.set(n, (of.get(n) ?? 0) + 1);
  return [...of].sort((a, b) => b[1] - a[1]);
}

/** What the rows are about: the part that each title names, or else its project. */
export const about = (rows) => count(rows.map((r) => r.area.split(",")[0] || r.repo));

/** What the rows wait for, in the words of their steps. */
export const waits = (rows) => count(rows.map((r) => r.step.replace(/^Waits:? /, "").replace(/^(?:Held|Reported)/, (word) => word.toLowerCase())));

/** The status counts waits in both lists. A question is counted separately. */
export function statusWaits({ active, queue }) {
  const waiting = [...active, ...queue].filter((r) => !r.person && r.waits);
  return { total: waiting.length, reasons: waits(waiting) };
}

/** The rows by the day on which they landed, in the reader's zone, and by project. */
export function days(rows, now, locale = []) {
  const [today, yesterday] = [new Date(now), new Date(now)];
  yesterday.setDate(today.getDate() - 1);
  const names = { [today.toDateString()]: "today", [yesterday.toDateString()]: "yesterday" };
  const out = new Map();
  for (const r of rows) {
    const at = new Date(time(r.since));
    const key = at.toDateString();
    if (!out.has(key)) {
      const date = at.toLocaleDateString(locale, { weekday: "long", day: "numeric", month: "long" });
      out.set(key, { day: names[key] ?? `on ${date}`, rows: [], of: new Map() });
    }
    const day = out.get(key);
    day.rows.push(r);
    if (!day.of.has(r.repo)) day.of.set(r.repo, []);
    day.of.get(r.repo).push(r);
  }
  return [...out.values()].map((d) => ({
    day: d.day,
    rows: d.rows,
    projects: [...d.of].map(([repo, list]) => ({ repo, rows: list })),
  }));
}

export const task = (docs, key, status, locale = [], now = null) => {
  const t = docs[TASK + key];
  return t ? row(key, t, status, titled(docs, key), asking(docs).has(key), locale, docs, now, turning(docs)) : null;
};

/** The place in the hub of the last event folded into a task: its timeline has it too. */
export const folded = (docs, key) => docs[TASK + key]?.folded?.place ?? 0;

/** The task stream and the timeline request can arrive in either order. */
export function taskTimeline(docs, key, held) {
  const place = folded(docs, key);
  if (held?.key !== key || held.place !== place) return null;
  if (held.why) return { why: held.why, again: held.again };
  const last = held.told?.rows.at(-1);
  // The initial feed omits old DONE tasks before their timelines expire.
  const history = !docs[TASK + key] && last?.state === "DONE";
  if (held.told && !history && last?.place !== place) {
    return { why: "The timeline and task are out of sync. Trying again.", again: held.again };
  }
  return held;
}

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

const changeReason = (r) => r.paused ? "paused" : r.change?.for;

/** A timeline, newest first. */
export const timeline = (rows) =>
  rows.map((r) => ({
    place: r.place,
    at: r.at,
    event: EVENTS[r.kind] ?? r.kind,
    kind: r.kind,
    says: r.summary ?? note(r.note),
    change: r.change ? { from: step(r.change.from), to: step(r.change.to, changeReason(r)) } : null,
    sender: r.sender,
  })).reverse();

// ---- Questions ------------------------------------------------------------------------

const ENDED = { withdrawn: "Withdrawn by the seat that asked", closed: "Closed by the operator" };

/** What was answered, in the words of the option that it took. */
function answered(q) {
  const { choice, option, text: own, note: more } = q.answer;
  const label = choice === "accept" ? option ?? q.suggested : option;
  const line = q.options?.find((o) => o.label === label)?.line;
  const said = choice === "reject" ? "None of these" : [label, line].filter(Boolean).join(": ");
  return [said, own, more].filter(Boolean).join(". ") || choice;
}

/** What became of the answer, in its order: received, taken, what came of it. */
function became({ answer, messages = [] }) {
  const out = [{ at: time(answer.at), says: answer.relayed ? "Received, through the operator" : "Received" }];
  if (answer.taken_by) out.push({ at: time(answer.taken_at), says: `Taken by ${answer.taken_by}` });
  else if (answer.dropped) out.push({ at: null, says: `Nobody takes it: ${answer.dropped}`, bad: true });
  else out.push({ at: null, says: "Still on its way to who asked" });
  const came = messages.findLast((m) => m.outcome);
  if (came) out.push({ at: time(came.at), says: came.body ?? "See the thread for the outcome." });
  return out;
}

/**
 * The questions to the owner: the open ones, those that hold up a task first and then the
 * oldest; and those that are over, the newest first.
 */
export function questions(docs, status) {
  const rows = under(docs, ASKED).filter(([, q]) => q.kind === "question").map(([, q]) => {
    const key = keyOf(q.issue);
    const [repo, n] = key ? q.issue.split("#") : [];
    const t = docs[TASK + key];
    return {
      id: q.id,
      title: q.title,
      open: q.state === "open",
      asks: q.question || q.title,
      context: q.context ?? "",
      example: q.example ?? "",
      reason: q.reason ?? "",
      options: (q.options ?? []).map((o) => ({ ...o, best: o.label === q.suggested })),
      about: repo ? { key: t ? key : null, url: link(status.issue_url, repo, n), says: sentence(titled(docs, key)).says || q.issue } : null,
      // The task itself says that it waits for an answer.
      holds: Boolean(t && !t.closed_at && person(t, q.state === "open")),
      priority: q.priority ?? "",
      seat: q.seat,
      since: q.created_at,
      last: q.updated_at,
      answer: q.answer ? answered(q) : "",
      became: q.answer ? became(q) : [],
      ended: ENDED[q.state] ?? "",
      messages: (q.messages ?? []).map((m) => ({ who: m.sender === "owner" ? "You" : m.sender, at: time(m.at), says: m.body ?? "" })),
      older: q.older ?? 0,
    };
  });
  return {
    open: rows.filter((q) => q.open).sort((a, b) => b.holds - a.holds || text(a.since, b.since)),
    over: rows.filter((q) => !q.open).sort((a, b) => text(b.last, a.last)),
  };
}

/**
 * What is sent for `draft`, the reader's choice and words so far, or why it is no answer yet.
 * The option is always named, also the recommended one: what was tapped is what is recorded.
 */
export function reply(q, draft) {
  const { choice = "", text = "", note = "" } = draft ?? {};
  const more = note.trim() ? { note: note.trim() } : {};
  if (choice === "other") {
    return text.trim() ? { send: { choice, text: text.trim() }, says: "your own answer" } : { why: "Write your answer first." };
  }
  if (choice === "reject") return { send: { choice, ...more }, says: "none of these" };
  const option = q.options.find((o) => `option ${o.label}` === choice);
  if (!option) return { why: "Choose an answer first." };
  return { send: { choice: "option", option: option.label, ...more }, says: option.label };
}

/** Those that have every word of `words`, in any part of them. */
export function found(rows, words) {
  const all = words.toLowerCase().split(/\s+/).filter(Boolean);
  return rows.filter((q) => {
    const said = [q.id, q.title, q.asks, q.context, q.answer, q.about?.says, ...q.options.map((o) => o.line), ...q.messages.map((m) => m.says)].join(" ").toLowerCase();
    return all.every((w) => said.includes(w));
  });
}

// ---- How you work ---------------------------------------------------------------------

/** Whom a line can be for, as `doc.rules.v2` lists them; tests/contracts.rs compares the two. */
export const FOR = ["all", "deputy", "controller", "architect", "designer", "triage", "implementor", "reviewer", "debugger", "test-writer", "pin-updater", "screen"];
/** The caps of the rules (units/rules/src/ways.rs), said here before a tap. */
export const MOST_WAYS = 60;
export const MOST_CHARS = 200;

export const forWhom = (role) => (role === "all" ? "every role that writes to you" : role);
const equal = (a, b) => JSON.stringify(a) === JSON.stringify(b);
/** The roles in one order. `all` has the others in it. */
const whom = (roles) => (roles.includes("all") ? ["all"] : FOR.filter((r) => roles.includes(r)));

/** A line as each card of it shows it: whom it is for, and where and when it was said. */
const told = (docs, line) => ({
  text: line.text, roles: line.roles.map(forWhom), thread: line.thread ? { id: line.thread, title: docs[ASKED + line.thread]?.title ?? "" } : null, at: time(line.at),
});

/**
 * The owner's ways of working, each with its earlier versions, the newest first; and the lines
 * that were taken out, the last one first. `past` has the versions of each line by its id, the
 * oldest first, as `api/ways` gives them. It can be one change behind the lines themselves.
 * `keep` names ids whose card must stay under "Taken out" even before `past` has them.
 */
export function ways(docs, past = {}, keep = []) {
  const now = docs[RULES]?.ways ?? {};
  const said = (line) => ({ line, ...told(docs, line) });
  const masked = (id) => id.includes("[redacted]");
  const before = (id, line) => {
    const all = (past[id] ?? []).toReversed();
    return (line && equal(all[0]?.line, line) ? all.slice(1) : all).filter((v) => v.line).map((v) => ({ ...said(v.line), from: time(v.at), same: equal(v.line, line) }));
  };
  const lines = Object.entries(now).map(([id, line]) => ({ id, masked: masked(id), ...said(line), earlier: before(id, line) }));
  const seen = new Set(Object.keys(now));
  const gone = Object.entries(past).filter(([id, all]) => !seen.has(id) && all.some((v) => v.line))
    .map(([id, all]) => {
      seen.add(id);
      return { id, masked: masked(id), out: all.at(-1).line ? null : time(all.at(-1).at), earlier: before(id, null) };
    });
  for (const id of keep) {
    if (!seen.has(id)) {
      seen.add(id);
      gone.push({ id, masked: masked(id), out: null, earlier: [] });
    }
  }
  gone.sort((a, b) => (b.out ?? Infinity) - (a.out ?? Infinity) || text(a.id, b.id));
  return { lines, gone, full: lines.length >= MOST_WAYS };
}

const plain = (words) => words.replace(/\s+/g, " ").trim();

/** The line that `draft` makes of the one that was `shown`, or why it is none yet. */
export function way({ text: own = "", roles = [], shown = null, thread = shown?.thread } = {}) {
  const says = plain(own);
  const to = whom(roles);
  if (!says) return { why: "Write the line first." };
  if ([...says].length > MOST_CHARS) return { why: `A line has at most ${MOST_CHARS} characters. This one has ${[...says].length}.` };
  if (!to.length) return { why: "Choose whom it is for." };
  if (shown && says === shown.text && equal(to, whom(shown.roles))) return { why: "Nothing is changed yet." };
  // It stays in the thread where it began. The console states when it is said.
  return { line: { text: says, roles: to, ...(thread && { thread }) } };
}

/**
 * What a tap on Send does with `draft`, where `stands` is the line as it is now, null for none:
 * `line` is sent; or it is `taken` already, as when the reply to an earlier try was lost; or `why`
 * nothing is sent, with `keep`, what the draft is a change of from then on.
 */
export function sending(draft, stands, full) {
  const was = draft.shown ?? null;
  if (!equal(stands, was)) {
    if (stands && plain(draft.text) === stands.text && equal(whom(draft.roles), whom(stands.roles))) return { taken: true };
    // Its thread stays with the draft, though no line has it any more.
    if (!stands) return { keep: { shown: null, thread: was.thread }, why: "Nothing was sent: this line was taken out meanwhile. Send again to add it with your words." };
    const keep = { shown: stands, thread: stands.thread };
    if (draft.id && !was) return { keep, why: "An earlier try did add this line, as it is shown above. What you changed after that was not sent. Send again to correct the line." };
    return { keep, why: "Nothing was sent: this line was changed meanwhile. It is shown above as it is now. Send again if your words are to replace it." };
  }
  if (!stands && full) return { why: `All ${MOST_WAYS} lines are in use. Take one out first.` };
  return way(draft);
}

// ---- The deputy -----------------------------------------------------------------------

/** Each act of the table of powers in words, in the order of design/v3/9-chat.md.
 *  tests/contracts.rs compares them with `doc.owner.acts.v1`. */
export const POWERS = {
  task: "File a task, or add words to one",
  pass: "Pass a question to the architect or a designer",
  decision: "Record a decision of yours in one line",
  priority: "Set a priority",
  rule: "Change a rule or a hold",
  way: "Keep a way of working, or change one",
  again: "Build or test again",
  end_run: "End a run or a wait",
  land: "Land a change",
  deploy: "Deploy a version",
};

/** One column of a row of `powers`. `most`: how many a day may be done at once. */
function leave(act, said, most) {
  if (said !== "at_once" && said !== "tap") return "never";
  // It waits for a tap whatever the row says.
  if (act === "way") return "on your tap, always";
  if (said === "tap" || most === 0) return "on your tap";
  return most === undefined ? "at once" : `at once, up to ${most} a day`;
}

/** How the last cards of an act did, as unit owner counted them. */
function did(row) {
  if (!row?.cards) return "no card yet";
  const undone = row.undone ? ` (${row.undone} undone within a week)` : "";
  const parts = [row.unchanged && `${row.unchanged} taken unchanged${undone}`, row.declined && `${row.declined} declined`, row.replaced && `${row.replaced} replaced by a better one`].filter(Boolean);
  return `${some(row.cards, "card")}${parts.length ? `: ${parts.join(", ")}` : ""}`;
}

/** Sum money, tokens and unknown counts across `days` rows of a seat. */
function costParts(rows) {
  const ran = rows.filter((r) => r.model);
  const known = ran.map((r) => r.cost).filter(Boolean);
  const sums = {};
  for (const c of known) {
    if (Number.isFinite(c.cost) && c.currency) sums[c.currency] = (sums[c.currency] ?? 0) + c.cost;
  }
  const part = ran.some((r) => r.unknown || !Number.isFinite(r.cost?.cost) || !r.cost?.currency);
  const input = known.reduce((n, c) => n + (c.input_tokens ?? 0), 0);
  const output = known.reduce((n, c) => n + (c.output_tokens ?? 0), 0);
  const unread = ran.reduce((n, r) => n + (r.unknown ?? 0), 0);
  return { ran: ran.length, known: known.length, sums: Object.entries(sums), part, input, output, unread };
}

/** What some rows of `days` cost. A row without a model ran none, so it lacks nothing. */
function cost(rows, locale, one = "turn", many = `${one}s`) {
  const { ran, known, sums, part, input, output, unread } = costParts(rows);
  const money = sums.map(([currency, n]) => moneyOf(n, currency));
  return {
    says: money.length ? `${part ? "at least " : ""}${money.join(" and ")}` : ran ? "not stated" : "none",
    tokens: [known && tokensOf(input, output, locale), unread && `${some(unread, one, many)} without a full figure`].filter(Boolean).join(", "),
  };
}

/** Average cost and tokens per pass across `rows`. */
function perPass(rows, passes, locale) {
  if (!passes) return { says: "none", tokens: "" };
  const { ran, known, sums, part, input, output, unread } = costParts(rows);
  const money = sums.map(([currency, n]) => moneyOf(n / passes, currency));
  return {
    says: money.length ? `${part ? "at least " : ""}${money.join(" and ")}` : ran ? "not stated" : "none",
    tokens: known ? `${unread ? "at least " : ""}${tokensOf(Math.round(input / passes), Math.round(output / passes), locale)}` : "",
  };
}

/** A part of a document's name, as `key_token` of kit/src/hub/seat.rs writes a seat's. */
export const token = (name) => name.replace(/[^A-Za-z0-9-]/g, (c) => `_${c.charCodeAt(0).toString(16).padStart(2, "0")}`);
const untoken = (key) => key.replace(/_([0-9a-f]{2})/gi, (_, hex) => String.fromCharCode(parseInt(hex, 16)));

/** The longest that notifier gathers events or has one wait, in minutes, whatever the rules say:
 *  its setting, as its record states it. */
const mostMinutes = (docs) => docs[COUNTS]?.most_minutes ?? 1440;

/** Another row can have the note of a wake, so none is promised for each. */
const notes = (r) => `Can send the deputy a note for a wake, at most ${some(r.per_day, "note")} a day.`;

/** What a row of `wakes` does with its event. `most`: the longest wait. */
const WAKES = {
  count: () => "Counts its wakes only: it starts nothing.",
  beside: (r) => `${notes(r)} You get the event as without this row.`,
  instead: (r, most) => `${notes(r)} Where it sends the note, an event that goes to you waits up to ${Math.min(r.minutes, most)} min for the deputy's message, but one of priority P1 never waits.`,
};

/** The `when` of a row in words. Each value is quoted: one can have " or " in it. */
const where = (when) => Object.entries(when ?? {}).map(([field, values]) => `${field} is ${values.map((v) => JSON.stringify(v)).join(" or ")}`).join(", and ");

/** The stages of a row in words, in their order. */
const STAGES = { count: "counts only", beside: "can send a note, beside your event", instead: "can send a note, and your event can wait for the answer" };

/** The rows of one day as the notifier counted them. Two values of `when` are its own and no field
 *  of an event: `(rows)`, several rows counted together, and `(row)`, one too long to keep whole. */
function counted(day, rows) {
  const together = (r) => Boolean(r.when?.["(rows)"]);
  const sums = new Set(rows.filter(together).map((r) => `${r.event} ${r.stage}`));
  const order = Object.keys(STAGES);
  return rows.map((r) => {
    const [sum, long] = [together(r), r.when?.["(row)"]];
    // What else this row counted that day is in the sum.
    const least = !sum && sums.has(`${r.event} ${r.stage}`);
    const says = (n) => `${least ? "at least " : ""}${n}`;
    const when = sum || long ? "" : where(r.when);
    return {
      key: `${day} ${r.event} ${r.stage} ${JSON.stringify(r.when ?? {})}`,
      event: r.event, when, sum, stage: r.stage,
      note: sum ? "Several rows counted together: the figures are their sum." : long ? `A row too long to keep whole: ${long.join(" ").slice(0, 19)}…` : "",
      means: STAGES[r.stage] ?? "",
      wakes: says(r.wakes), events: says(r.events), notes: says(r.notes),
    };
  }).sort((a, b) => text(a.event, b.event) || order.indexOf(a.stage) - order.indexOf(b.stage) || a.sum - b.sum || text(a.key, b.key));
}

/** What the notifier counted for each row of `wakes`, by day in UTC, the newest first. A day of the
 *  document is `YYYYMMDD`. */
export const counts = (docs) =>
  Object.entries(docs[COUNTS]?.days ?? {}).filter(([, rows]) => rows.length).sort(([a], [b]) => text(b, a)).map(([name, rows]) => {
    const day = name.replace(/^(\d{4})(\d\d)(\d\d)$/, "$1-$2-$3");
    return { day, rows: counted(day, rows) };
  });

/**
 * What the deputy may do, act by act, with how its cards did; its turns of each day, the newest
 * first; and what wakes it. `powers`: whether there is a table at all. `there`: whether the rules
 * have a deputy. `asks`: whether it can propose a change of the table when the owner asks.
 */
export function deputy(docs, locale = []) {
  const { powers, wakes, deputy: section } = docs[RULES] ?? {};
  const { name = "deputy", limits = {} } = section ?? {};
  const counted = docs[CARDS]?.rows;
  const most = mostMinutes(docs);
  const acts = [...new Set([...Object.keys(POWERS), ...Object.keys(powers ?? {})])].map((act) => {
    const [row, cards] = [powers?.[act], counted?.find((r) => r.act === act)];
    const columns = [row?.asked, row?.alone];
    const [asked, alone] = columns.map((said) => leave(act, said, limits[act]));
    return {
      act, asked, alone,
      says: POWERS[act] ?? act,
      cards: counted ? did(cards) : "not counted yet",
      // Unit owner does not look at the table. The offer is of what the deputy does unasked: not
      // where that is at once already or never, nor where the limit of a day lets none through.
      ready: Boolean(cards?.offer) && row?.alone === "tap" && limits[act] !== 0,
      sample: cards?.cards ?? 0,
      // Unit rules knows which.
      note: act === "rule" && columns.includes("at_once") ? "Some rules always wait for your tap." : "",
    };
  });
  const rows = docs[SEAT + token(name)]?.days ?? [];
  const turns = (some) => some.reduce((n, r) => n + r.turns, 0);
  return {
    acts,
    powers: Boolean(powers),
    there: Boolean(section),
    asks: Boolean(section) && ["at_once", "tap"].includes(powers?.rule?.asked),
    gather: Math.min(wakes?.gather_minutes ?? 5, most),
    days: [...new Set(rows.map((r) => r.day))].sort((a, b) => text(b, a)).map((day) => {
      const its = rows.filter((r) => r.day === day);
      const [said, woken, all] = [turns(its.filter((r) => r.for === "said")), turns(its.filter((r) => r.for === "wake")), turns(its)];
      return { day, said, woken, other: all - said - woken, turns: all, cost: cost(its, locale) };
    }),
    wakes: (wakes?.rows ?? []).map((r, i) => ({
      key: `${i} ${r.event}`,
      event: r.event,
      when: where(r.when),
      does: WAKES[r.stage]?.(r, most) ?? r.stage,
    })),
  };
}

// ---- Proposals ------------------------------------------------------------------------

const DAY = 86_400_000;

const ACTS = {
  task: "Task", pass: "Question passed on", decision: "Decision", priority: "Priority", rule: "Rule", way: "Way of working",
  again: "Build or test again", end_run: "End of a run", land: "Landing", deploy: "Deploy",
};

/** A value of a rule as text: `block` where it has parts. */
const value = (v) =>
  v === null || v === undefined ? { says: "not set" } : typeof v === "object" ? { says: JSON.stringify(v, null, 2), block: true } : { says: String(v), code: true };

/** A line of the page "How you work" as a value: `line` is what its card there shows. */
function lineValue(docs, v, none) {
  if (v === null) return { says: none };
  return typeof v?.text === "string" && Array.isArray(v.roles) ? { says: v.text, line: told(docs, v) } : value(v);
}

/** What stands under the sentence of a proposal: what unit owner read itself, and what the
 *  request names. Each has its name and what it `says`. */
function facts(p, t, docs, status) {
  const [shows, body] = [p.shows ?? {}, p.request?.body ?? {}];
  const out = [];
  const add = (name, says, more) => { if (says) out.push({ name, says: String(says), ...more }); };
  const over = p.state === "done";
  const change = (now, then) => out.push({ name: over ? "Before" : "Now", ...now }, { name: over ? "After" : "Then", ...then });
  const issue = (name) => {
    if (body.repo && body.number) add(name, `${body.repo}#${body.number}`, { url: link(status.issue_url, body.repo, body.number) });
  };
  if (p.act === "rule" || p.act === "way") {
    const key = shows.key ?? body.key;
    const one = p.act === "way" && key?.startsWith("ways.");
    const has = (v, none) => (one ? lineValue(docs, v, none) : value(v));
    add("Key", key, { code: true });
    if ("now" in shows || "then" in shows) change(has(shows.now, "no such line"), has(shows.then, "taken out"));
    else change({ says: "not stated" }, has(body.value, "taken out"));
  } else if (p.act === "deploy") {
    add("Unit", shows.unit ?? body.unit);
    if ("now" in shows || "then" in shows) change(value(shows.now), value(shows.then));
    else change({ says: "not stated" }, value(body.version));
  } else if (p.act === "land") {
    const { repo, pr, head } = { ...p.request?.about, ...shows };
    if (repo && pr) add("Pull request", `${repo}#${pr}`, { url: link(status.pr_url, repo, pr) });
    add("Title", shows.title);
    add("Commit", head?.slice(0, 10), { code: true });
  } else if (p.act === "task") {
    issue("Added to");
    if (!body.number) add("In", body.repo);
    add("Title", shows.title ?? body.title);
    add("Text", shows.text ?? body.body, { long: true });
  } else if (p.act === "priority") {
    issue("Task");
    add("Title", shows.title || sentence(titled(docs, `${body.repo}.${body.number}`)).says);
    // The request alone says which way it goes, also where nothing is known of the issue.
    const has = (first) => ({ says: first === undefined ? "not stated" : first ? "has priority" : "no priority" });
    change(has(shows.now), has({ add_label: true, remove_label: false }[body.op]));
  } else if (p.act === "pass") {
    add("To", p.to);
    add("Your words", t.messages?.find((m) => m.id === p.message)?.body, { long: true });
  } else if (p.act === "decision") {
    add("Recorded", p.line);
    const [repo, n] = (p.issue ?? "").split("#");
    add("About", p.issue, { url: link(status.issue_url, repo, n) });
    if (p.instead_of) add("Replaces", "an earlier decision");
  } else if (p.act === "end_run") {
    const { action, after_secs: secs } = body.decision ?? {};
    const goes = action === "go-on" ? `goes on, with the next limit in ${secs} s` : action === "end" ? (body.wait ? "the wait ends" : "the run ends") : "not stated";
    add("Of", body.turn ?? body.wait?.ask, { code: true });
    add("Then", goes);
  } else {
    add("What", { "req.builder.again": "a build", "req.tester.again": "a test run" }[p.request?.kind]);
    add("Of", body.id, { code: true });
  }
  return out;
}

/** What became of a proposal, as its record says it, with a link to what was changed. */
function outcome(p, t, status) {
  const at = time(p.ended_at);
  if (p.state === "done") {
    const did = t.changes?.find((c) => c.id === p.change);
    const url = did?.pr ? link(status.pr_url, did.repo, did.pr) : did?.issue ? link(status.issue_url, did.repo, did.issue) : null;
    const taken = p.taken_by ? `, taken by ${p.taken_by}` : "";
    return { says: `✓ Done${taken}`, at, did: did ? { says: did.what, url } : null };
  }
  if (p.state === "refused") return { says: `✕ Refused: ${p.reason ?? "no reason is stated"}`, at, bad: true };
  if (p.state === "declined") return { says: "Left as it is", at };
  if (p.state === "replaced") return { says: "Not done: a newer proposal took its place", at };
  if (p.state === "closed") return { says: "Not done: its conversation was closed", at };
  return null;
}

const ofPowers = (key) => key === "powers" || Boolean(key?.startsWith("powers."));

/**
 * The proposals of every thread: those that wait for the owner's tap, the oldest first; those
 * on their way; and those that ended within a day, the newest first. `all` has the older ones
 * too, in the order in which they came: a thread keeps its cards.
 */
export function proposals(docs, status, now) {
  const rows = under(docs, ASKED).flatMap(([, t]) => (t.proposals ?? []).map((p) => {
    // What a tap says that the card had.
    const saw = { sentence: p.sentence, shows: p.shows ?? null };
    const key = p.request?.body?.key ?? p.shows?.key;
    return {
      row: `${t.id}/${p.id}`,
      thread: t.id,
      id: p.id,
      state: p.state,
      act: ACTS[p.act] ?? p.act,
      sentence: p.sentence,
      saw,
      // Without a note it began with a button of the owner's own.
      deputy: Boolean(p.note),
      by: p.by ?? "",
      since: p.at,
      at: time(p.at),
      ended: time(p.ended_at),
      needsWords: p.act === "pass" && t.messages?.some((m) => m.id === p.message && m.body === undefined),
      facts: facts(p, t, docs, status),
      became: outcome(p, t, status),
      // It changes what the deputy may do.
      touch: ofPowers(key),
      rule: p.act === "rule" || p.act === "way" ? key : null,
      had: ["key", "now", "then"].every((part) => part in (p.shows ?? {})),
      back: false,
      // It is another one once something came of a tap, or once a waiting one shows something
      // else: the tap was on what it showed before.
      mark: p.state === "waiting" ? `${p.state} ${JSON.stringify(saw)}` : p.state,
    };
  }));
  // Only the last change of a key is taken back: before an older one it had another value. A
  // section and a key in it change each other. What was not changed by a proposal is not known
  // here: src/tap.rs looks into the rules themselves.
  const rules = rows.filter((r) => r.rule);
  const lately = (r) => now - (r.ended ?? r.at) < DAY;
  const place = (r) => (r.state === "doing" ? Infinity : r.state === "done" ? r.ended ?? r.at : -Infinity);
  const touches = (a, b) => a.rule === b.rule || a.rule.startsWith(`${b.rule}.`) || b.rule.startsWith(`${a.rule}.`);
  for (const [i, r] of rules.entries()) {
    const others = rules.filter((o) => o !== r && touches(o, r));
    r.back = r.state === "done" && r.had && lately(r) && !others.some((o) => place(o) > place(r) || (place(o) === place(r) && rules.indexOf(o) > i));
    // What became of the change back is on a card of its own.
    if (r.state === "done") r.mark = [r.state, ...others.map((o) => `${o.row} ${o.state}`)].join(", ");
  }
  const old = (a, b) => a.at - b.at || text(a.row, b.row);
  return {
    all: rows.toSorted(old),
    open: rows.filter((r) => r.state === "waiting").sort(old),
    doing: rows.filter((r) => r.state === "doing").sort(old),
    over: rows.filter((r) => r.became && lately(r)).sort((a, b) => (b.ended ?? b.at) - (a.ended ?? a.at) || text(a.row, b.row)),
  };
}

const PARTS = {
  key: "the key", now: "its value now", then: "its value then", repo: "the repository", pr: "the pull request",
  head: "the commit", unit: "the unit", title: "the title", text: "the text",
};

/** What a card says otherwise than when it had `saw`, each in a line. */
export function differs(saw, { saw: has }) {
  const out = [];
  const short = (v) => { const { says } = value(v); return says.length > 80 ? `${says.slice(0, 80)}…` : says; };
  const look = (name, was, is) => { if (JSON.stringify(was) !== JSON.stringify(is)) out.push(`${name} was ${short(was)}, and is ${short(is)}`); };
  look("the sentence", saw.sentence, has.sentence);
  const [was, is] = [saw.shows ?? {}, has.shows ?? {}];
  for (const part of new Set([...Object.keys(was), ...Object.keys(is)])) look(PARTS[part] ?? part, was[part], is[part]);
  return out;
}

// ---- For a person ---------------------------------------------------------------------

/** The accounts whose sign-in ran out, as the coordinator states it, with what to do. */
const signIns = (docs) =>
  Object.entries(docs[OPEN]?.accounts ?? {})
    .filter(([, a]) => a.cause === "signed-out")
    .map(([name, a]) => ({ name, act: `Sign ${name} in again on ${a.host}` }))
    .sort((a, b) => text(a.name, b.name));

/**
 * What a person can act on now: the open questions, the `cards` that wait for a tap, the
 * sign-ins that ran out, and the tasks of `active` that stopped for a person. One that waits
 * for an answer is told by its question.
 * Beside them `blocked`, the tasks of which nobody knows here whether they need a person.
 */
export function forPerson(docs, active, open, cards = []) {
  const asked = new Set(open.map((q) => q.about?.key));
  return { open, cards, signIns: signIns(docs), tasks: active.filter((r) => r.person && !asked.has(r.key)), blocked: active.filter((r) => r.blocked) };
}

/** `one` or `many` with their number: `1 task`, `2 tasks`. */
export const some = (n, one, many = `${one}s`) => `${n} ${n === 1 ? one : many}`;
export const list = (parts) => (parts.length > 1 ? `${parts.slice(0, -1).join(", ")} and ${parts.at(-1)}` : parts.join(""));

/** How many wait for a person, for the line at the top. A reported block is not counted as one,
 *  but with it nobody can say that nothing waits. */
export function calls({ open, cards, signIns: ended, tasks: stopped, blocked }) {
  const all = [[open.length, "question"], [cards.length, "proposal"], [ended.length, "sign-in"], [stopped.length, "task"]].filter(([n]) => n);
  if (!all.length && blocked.length) return `Nothing is known to wait for a person, but ${some(blocked.length, "task is", "tasks are")} reported as blocked.`;
  if (!all.length) return "Nothing waits for a person.";
  const one = all.length === 1 && all[0][0] === 1;
  return `${list(all.map(([n, what]) => some(n, what)))} ${one ? "waits" : "wait"} for ${ended.length || stopped.length ? "a person" : "you"}.`;
}

// ---- A task's story -------------------------------------------------------------------

/** A step that is over, in words, and what its time is counted as. */
const DID = {
  CODING: ["Written", "Writing"],
  FIXING: ["Corrected", "Writing"],
  DEBUGGING: ["The cause of a failure was looked for", "Writing"],
  BUILDING: ["Built", "Build and test"],
  TESTING: ["Tested", "Build and test"],
  REVIEWING: ["Reviewed", "Review"],
  LANDING: ["Landing tried", "Landing"],
};

/** The events that say how a step ended: the step, and the words for their status. */
const RESULT = { pass: "passed", fail: "failed" };
const VERDICT = { clean: "nothing found", findings: "changes asked for" };
const OUTCOME = {
  "evt.builder.built": ["BUILDING", RESULT],
  "evt.builder.not_run": ["BUILDING", {}, "not run"],
  "evt.tester.verdict": ["TESTING", RESULT],
  "evt.tester.not_run": ["TESTING", {}, "not run"],
  "evt.roles.receipt": ["REVIEWING", VERDICT],
  "evt.lander.refused": ["LANDING", {}, "refused"],
};

/** One entry for each review, its findings in one list, without the replies to them. */
function whole(reviews) {
  const of = new Map();
  for (const r of reviews) {
    if (!of.has(r.id)) of.set(r.id, { at: time(r.at), verdict: r.verdict, body: r.body ?? "", findings: new Map() });
    for (const [i, f] of (r.findings ?? []).entries()) {
      const key = f.thread ?? f.id ?? `${r.id} ${i}`;
      const { findings } = of.get(r.id);
      if (!findings.has(key)) findings.set(key, { where: [f.path, f.line].filter(Boolean).join(":"), says: f.body, resolved: f.resolved === true });
    }
  }
  return [...of.values()].map((r) => ({ ...r, findings: [...r.findings.values()] }));
}

/**
 * A task's timeline as its story: the rounds, each with its steps, how long each took, what
 * it waited for before it, and what the reviews found. A round ends where the change is
 * corrected after a review that asked for it. The lengths are between the hub's own times.
 * The current task row tells whether it is ready or reported as blocked, unlike the timeline.
 */
export function story(rows, reviews, now, current = null) {
  const steps = [];
  let [open, waits] = [null, []];
  const close = (at) => {
    if (open) open.to = at;
    if (open?.name === "WAITING") {
      waits.push({ for: step("WAITING", open.for).replace(/^Waits:? /, ""), ms: at - open.from });
      steps.pop();
    }
    open = null;
  };
  let asked = false;
  for (const r of rows) {
    const at = time(r.at);
    const reason = changeReason(r);
    const [name, words, fixed] = OUTCOME[r.kind] ?? [];
    if (name) {
      const says = fixed ?? words[r.summary?.split(" ")[0]] ?? "";
      const before = steps.at(open ? -2 : -1);
      if (open?.name === "WAITING" && before?.name === name && !before.outcomes.length) {
        // The turn's end came first.
        before.outcomes.push(says);
      } else if (open?.name !== name) {
        // It ran beside another step, which the task's state was.
        steps.push({ name, from: at, to: at, beside: true, outcomes: [says], waits: [] });
        if (open) steps.push(steps.splice(steps.indexOf(open), 1)[0]);
      } else if (says) open.outcomes.push(says);
      asked ||= name === "REVIEWING" && says === VERDICT.findings;
    }
    if (!r.change || (open && open.name === r.change.to && open.for === reason)) continue;
    close(at);
    const to = r.change.to;
    const next = to === "FIXING" && asked;
    if (next) asked = false;
    open = { name: to, for: reason, from: at, to: null, outcomes: [], waits: [], next };
    if (to !== "WAITING") [open.waits, waits] = [waits, []];
    steps.push(open);
  }
  if (open?.name === "WAITING") open.waits = waits;
  const landed = rows.some((r) => r.kind === "evt.lander.landed");

  const rounds = [];
  const spent = new Map();
  const spend = (what, ms) => spent.set(what, (spent.get(what) ?? 0) + ms);
  for (const s of steps) {
    if (!rounds.length || s.next) rounds.push({ n: rounds.length + 1, begins: s.from, steps: [] });
    const done = s.name === "DONE";
    // QUEUED covers both eligible and withdrawn issues. Only explicit waits are timed.
    const timed = !done && !s.beside && s.name !== "QUEUED";
    const took = timed ? (s.to ?? now) - s.from : null;
    const [did, counts] = DID[s.name] ?? [step(s.name, s.for), "Waiting"];
    if (timed) spend(counts, took);
    for (const w of s.waits) spend("Waiting", w.ms);
    const live = current?.state === s.name ? current.step : step(s.name, s.for);
    rounds.at(-1).steps.push({
      name: s.name,
      now: s.to === null && !done,
      says: done ? (landed ? "Landed" : "Closed") : s.to === null ? live : did,
      outcome: [...new Set(s.outcomes.filter(Boolean))].join(", "),
      from: s === open && s.name === "QUEUED" ? null : s.from,
      took,
      waits: s.waits.filter((w) => w.ms >= 60_000),
      reviews: [],
    });
  }
  for (const r of whole(reviews)) {
    if (r.at === null || r.verdict === "approved" || !(r.findings.length || r.body)) continue;
    // It is on the forge soon after the review's end, and before the correction begins.
    const round = rounds.findLast((x) => x.begins <= r.at) ?? rounds[0];
    const at = round?.steps.findLast((s) => s.name === "REVIEWING" && s.from <= r.at) ?? round?.steps.at(-1);
    at?.reviews.push(r);
  }
  return { rounds, spent: [...spent].map(([what, ms]) => ({ what, ms })).filter((s) => s.ms >= 60_000).sort((a, b) => b.ms - a.ms) };
}

// ---- Health ---------------------------------------------------------------------------

const PURPOSES = {
  iterate: "TEST",
  ready: "for a review",
  gate: "to land",
  custom: "as asked by a role",
  release: "for a release",
  artifact: "to install",
  nightly: "for the night",
  main: "of a fixed main",
};
const STATUS = { queued: "In the queue", paused: "Paused", running: "Runs" };

/** The last progress of each piece of work, by its id, and its task: state has both. */
function progress(docs) {
  const of = new Map();
  for (const [, t] of under(docs, TASK)) {
    for (const p of t.progress ?? []) {
      const said = (name) => p.fields?.find((f) => f.name === name)?.value;
      of.set(p.work.id, { task: t, step: said("step") ?? said("suite") ?? null, usual: said("usual_s") ?? null });
    }
  }
  return of;
}

const leftOut = (row) => row.selection === "unrelated" || Boolean(row.trigger_skip);

export const FIRST_TEST_DAYS = 8;

/**
 * How many first tests of a task failed: a line for each repository, with its platforms. `rows`
 * are the first tests, as the console found them; `null`: it has not read them all yet. One
 * whose record states no end is in neither span and is counted as `undated`.
 */
export function firstTests(rows, now, days = FIRST_TEST_DAYS) {
  const start = now - days * DAY;
  const spans = [["day", now - DAY, now], ["before", start, now - DAY]];
  const share = (of) => Object.fromEntries(spans.map(([name, from, to]) => {
    const ended = of.filter((r) => time(r.at) > from && time(r.at) <= to);
    const failed = ended.filter((r) => r.failed).length;
    return [name, { failed, ended: ended.length, share: ended.length ? `${Math.round((100 * failed) / ended.length)}%` : "" }];
  }));
  const by = (of, field) => [...new Set(of.map((r) => r[field]))].sort(text).map((name) => [name, of.filter((r) => r[field] === name)]);
  const shown = (rows ?? []).filter((r) => !r.at || (time(r.at) > start && time(r.at) <= now));
  return by(shown, "repo").map(([repo, all]) => [repo, all, all.filter((r) => r.at)]).map(([repo, all, of]) => ({
    repo,
    ...share(of),
    undated: all.length - of.length,
    platforms: by(of, "platform").map(([platform, on]) => ({ platform, ...share(on) })),
  }));
}

const MAINS = { failed: "failed", "not-run": "gave no whole result", running: "is being tested", "no-tests": "had no test to run", incomplete: "is not complete", unknown: "does not say what it should hold", passed: "passed" };
const MAIN_MARKS = { failed: "bad", running: "work", passed: "good" };

/** The values of each key, of `rows` of a key and a value. */
const byKey = (rows) => {
  const all = new Map();
  for (const [key, value] of rows) {
    if (all.has(key)) all.get(key).push(value);
    else all.set(key, [value]);
  }
  return all;
};

/** The units by name, or of more than `most` how many. */
const unitsOf = (units, most) => units.length > most ? some(units.length, "unit") : units.join(", ");

/** Each unit that ran, with its platforms: "cli on linux-x86_64". Of more than `most` units how many. */
const ranOn = (ran, most = Infinity) => {
  const units = byKey(ran.map((r) => [r.unit, r.platform]));
  const on = byKey([...units].map(([unit, platforms]) => [platforms.sort(text).join(", "), unit]));
  return [...on].map(([platforms, of]) => `${unitsOf(of, most)} on ${platforms}`);
};

/** How many commits each unit has beyond those with a row of it: "2 for cli, kit". "" for none. */
const furtherFor = (others) => {
  const units = count(others.flatMap((o) => o.units)).sort(([a], [b]) => text(a, b));
  const by = byKey(units.map(([unit, commits]) => [commits, unit]));
  return list([...by].map(([commits, of]) => `${commits} for ${unitsOf(of, 3)}`));
};

/**
 * Up to which commit the main of each repository is tested in full, and how many landings ago
 * that was. `rows` are as the console found them; `null`: it has not read all builds yet.
 */
export function mainTests(rows) {
  return (rows ?? []).map(({ repo, tested, others, newest }) => ({
    repo,
    others: (others ?? []).map(({ head, units }) => ({ head, units: units.join(", ") })),
    further: furtherFor(others ?? []),
    tested: tested.map(({ head, later, more, unordered, ran }) => ({
      head,
      commit: head.slice(0, 12),
      later: later === null ? "landings since not known"
        : more && !later ? "no later landing known"
        : more ? `at least ${some(later, "landing")} ago`
          : later ? `${some(later, "landing")} ago` : "no landing since",
      ran: ranOn(ran),
      brief: list(ranOn(ran, 3)),
      unordered: Boolean(unordered),
    })),
    // More than one where they are of the same second.
    newest: (newest ?? []).map(({ head, state, of, missing }) => ({
      mark: MAIN_MARKS[state] ?? "warn",
      head,
      says: `${head ? head.slice(0, 12) : "A run of several commits"} ${MAINS[state] ?? state}`,
      of: ranOn(of),
      missing: ranOn(missing),
      lacks: missing.length ? `no record of ${list(ranOn(missing, 3))}` : "",
    })),
  }));
}

/** Each build and test run that has not ended, the longest first. */
export function runs(docs, status) {
  const said = progress(docs);
  const row = (kind) => ([id, r]) => {
    const p = said.get(id);
    const steps = r.steps ?? [];
    const issue = p?.task.issue ?? r.issue;
    const running = steps.filter((s) => s.status === "running").map((s) => s.name);
    const ended = steps.filter((s) => s.status !== "running" && !leftOut(s)).length;
    // A build's total is of those that it runs. A test run's has those left out too, and which
    // they are is known from its first row on.
    const tests = kind === "Tests";
    const total = tests && !steps.length ? 0 : (r.total_steps ?? 0) - (tests ? steps.filter(leftOut).length : 0);
    const key = `${p?.task.repo ?? r.repo}.${issue}`;
    const { says, area } = sentence(titled(docs, key));
    return {
      id,
      key: docs[TASK + key] ? key : null,
      title: says,
      area,
      kind,
      // The first unit of hgl-ai has the name of the whole repository.
      of: r.unit && r.unit !== "repository" && r.unit !== r.repo ? `${r.repo}, ${r.unit}` : r.repo,
      why: PURPOSES[r.purpose] ?? r.purpose ?? r.kind ?? "",
      issue: issue ? { name: `${r.repo}#${issue}`, url: link(status.issue_url, r.repo, issue) } : null,
      status: STATUS[r.status] ?? r.status,
      live: r.status === "running",
      reason: r.reason ?? "",
      // Of those that it runs. The count in the task's progress has the others too.
      done: r.status === "running" && total > 0 ? `${Math.min(ended, total)} of ${total} steps done` : "",
      place: r.status === "queued" ? r.queue_position ?? null : null,
      now: running.length ? running : p?.step ? [p.step] : [],
      usual: p?.usual ? length(p.usual * 1000) : "",
      usualMs: p?.usual ? p.usual * 1000 : null,
      unneeded: steps.filter((s) => s.status === "skipped" && leftOut(s)).map((s) => s.name),
      untested: (r.test_plan ?? []).filter(leftOut).map((s) => s.name),
      host: r.host,
      platform: [r.platform, r.arch].filter(Boolean).join("-"),
      since: r.started_at,
    };
  };
  const current = ([, r]) => ["queued", "paused", "running"].includes(r.status);
  return [...under(docs, BUILD).filter(current).map(row("Build")), ...under(docs, RUN).filter(current).map(row("Tests"))]
    .sort((a, b) => b.live - a.live || (a.place ?? Infinity) - (b.place ?? Infinity) || text(a.since, b.since) || text(a.id, b.id));
}

const ROUNDS = {
  building: "Its new version is built",
  checking: "Its new version is checked",
  installing: "Its new version is installed",
  verifying: "Its new version is tried",
  rolling_back: "Goes back to the version before",
  restoring: "Goes back to the version before",
  broken: "Broken",
};

/** A unit on a host: what it says itself, and what deploy (`u`) and its start (`up`) last said. */
function unitSays(u, up, alive) {
  if (ROUNDS[u?.state]) return [u.state === "broken" ? "bad" : "work", ROUNDS[u.state]];
  if (u && !u.installed) return ["", "Not installed"];
  if (alive) return alive.silent ? ["bad", "Silent"] : ["good", "Runs"];
  // Deploy looks at a service once, after it has installed it.
  const daemon = u?.status?.daemon;
  if (daemon) return daemon.ready ? ["good", "Started, and was ready"] : ["bad", "Started, and was not ready"];
  if (up) return ["good", "Has started"];
  return ["", "Installed"];
}

/** Whether a record that is written each `every_s` is so old that its writer is silent. The writer
 *  states after how many times; three where it does not. */
const overdue = ({ at, every_s, silent_after = 3 }, now) => now - time(at) > 1000 * silent_after * every_s;

/**
 * Each unit on each host, those that need a look first. A service whose last sign of life is
 * older than `silent_after` of its beats is `silent`, since that sign: it has stopped, or
 * cannot reach the hub.
 */
export function services(docs, now) {
  const rows = new Map();
  const at = (host, unit) => {
    const key = `${unit} ${host}`;
    if (!rows.has(key)) rows.set(key, { unit, host });
    return rows.get(key);
  };
  for (const [host, d] of under(docs, DEPLOYED)) {
    for (const [unit, u] of Object.entries(d.units)) at(host, unit).deployed = u;
  }
  for (const [, h] of under(docs, HOST)) {
    for (const up of h.units ?? []) at(h.host, up.unit).up = up;
  }
  for (const [name, a] of Object.entries(docs)) {
    if (!/^doc\.[^.]+\.alive\./.test(name)) continue;
    at(a.host, a.unit).alive = { ...a, silent: overdue(a, now) };
  }
  const first = { bad: 0, work: 1 };
  return [...rows.values()].map(({ unit, host, deployed: u, up, alive }) => {
    const [mark, says] = unitSays(u, up, alive);
    const daemon = u?.status?.daemon;
    return {
      unit, host, mark, says,
      reason: u?.reason ?? "",
      silent: says === "Silent" ? alive.at : null,
      version: (alive?.version ?? up?.version ?? daemon?.running_version ?? u?.installed ?? "").slice(0, 9),
      started: alive?.started_at ?? daemon?.started_at ?? null,
    };
  }).sort((a, b) => (first[a.mark] ?? 2) - (first[b.mark] ?? 2) || text(a.unit, b.unit) || text(a.host, b.host));
}

// ---- Accounts -------------------------------------------------------------------------

const WINDOWS = { "5h": "5 hours", week: "Week", month: "Month" };

const windowName = (window, scope) =>
  [WINDOWS[window] ?? window, !scope || scope === "all" ? "" : scope].filter(Boolean).join(", ");

/** Why an account or a model gets no work from the coordinator, in the contract's order.
 *  tests/contracts.rs compares them with `doc.coordinator.accounts.v1`. */
export const CAUSES = {
  full: "Full",
  stop: "Stopped by rules",
  spent: "Spent",
  reserved: "Reserved",
  unread: "No current reading",
  "signed-out": "Signed out",
  hold: "Held",
  off: "Off",
};

const CAUSE_MARKS = {
  full: "",
  stop: "warn",
  spent: "bad",
  reserved: "warn",
  unread: "warn",
  "signed-out": "bad",
  hold: "warn",
  off: "",
};

/** One account's or model's work eligibility from `doc.coordinator.accounts`. */
function standing(entry, name = "", host = "") {
  const workers = entry.workers ?? 0;
  const limit = entry.limit ?? null;
  if (entry.open) {
    return { open: true, cause: null, says: "Takes work", mark: "good", until: null, reason: "", detail: "", window: "", stop: null, workers, limit };
  }
  const cause = entry.cause ?? "";
  const window = windowName(entry.window, entry.scope);
  const stop = entry.stop_at_pct ?? null;
  const detail = entry.detail ?? "";
  let reason = "";
  if (cause === "signed-out") {
    const extra = detail && detail !== "signed-out" ? detail : "";
    if (name) {
      const act = host ? `Sign ${name} in again on ${host}` : `Sign ${name} in again`;
      reason = extra ? `${act} (${extra})` : act;
    } else reason = extra;
  } else if (cause === "spent" && window) {
    reason = detail ? `${window}: ${detail}` : window;
  } else if (detail) {
    reason = detail;
  } else if (window) {
    reason = stop !== null ? `${window}, stop at ${stop}%` : window;
  }
  return {
    open: false,
    cause,
    says: CAUSES[cause] ?? (cause || "Not open"),
    mark: CAUSE_MARKS[cause] ?? "",
    until: entry.until ?? null,
    reason,
    detail,
    window,
    stop,
    workers,
    limit,
  };
}

/** An account's eligibility and its offered models from `doc.coordinator.accounts`. */
function workOf(name, entry) {
  const base = standing(entry, name, entry.host);
  const models = Object.entries(entry.models ?? {})
    .map(([model, m]) => ({
      name: model,
      ...standing(m),
      stops: (m.stops ?? []).map((s) => ({ name: windowName(s.window, s.scope), stop: s.stop_at_pct })),
    }))
    .sort((a, b) => text(a.name, b.name));
  const closed = models.filter((m) => !m.open);
  if (base.open && closed.length) {
    return {
      name,
      ...base,
      says: `Takes work (${models.length - closed.length} of ${models.length} models)`,
      reason: closed.map((m) => `${m.name}: ${m.says.toLowerCase()}`).join("; "),
      models,
    };
  }
  return { name, ...base, models };
}

/**
 * Each account with its windows as they were last read and its work eligibility from
 * `doc.coordinator.accounts` where present. One that another replaced is left out.
 */
export function accounts(docs) {
  const allUsage = under(docs, ACCOUNT);
  const usageDocs = allUsage.filter(([, a]) => !a.replaced_by);
  const coordEntries = Object.entries(docs[OPEN]?.accounts ?? {});
  const sharedByLogin = new Map();
  const sharedIds = new Set();
  // A usage key named by multiple logins identifies their shared vendor reading.
  for (const [name, c] of coordEntries) {
    if (!c.usage || !coordEntries.some(([other, o]) =>
      other !== name && o.usage === c.usage && o.runtime === c.runtime)) continue;
    const hit = usageDocs.find(([id, a]) => id === c.usage && a.runtime === c.runtime)
      ?? usageDocs.find(([, a]) => `${a.runtime}.${a.account}` === c.usage && a.runtime === c.runtime);
    if (!hit) continue;
    sharedByLogin.set(name, hit);
    sharedIds.add(hit[0]);
  }
  const byUsageId = new Map();
  const matched = new Set();
  const pair = (id, name, c) => { byUsageId.set(id, [name, c]); matched.add(name); };
  // For a single reference, pair where the coordinator names a reading and it still belongs
  // to the same login, host and runtime (units/coordinator/src/rotation.rs). Absent `usage`
  // means no reading was used; conflicting or unreferenced readings stay separate.
  const sameAccount = (a, name, c) => a.login === name && a.host === c.host && a.runtime === c.runtime;
  for (const [name, c] of coordEntries) {
    if (!c.usage || sharedByLogin.has(name)) continue;
    const hit = usageDocs.find(([id, a]) => id === c.usage && !byUsageId.has(id) && sameAccount(a, name, c));
    if (hit) pair(hit[0], name, c);
  }
  for (const [name, c] of coordEntries) {
    if (matched.has(name) || !c.usage || sharedByLogin.has(name)) continue;
    const hit = usageDocs.find(([id, a]) => `${a.runtime}.${a.account}` === c.usage && !byUsageId.has(id) && sameAccount(a, name, c));
    if (hit) pair(hit[0], name, c);
  }
  const usedIds = new Set(allUsage.map(([id]) => id));
  const reading = (usageId, a) => ({
    usageId,
    plan: a.plan ?? "",
    read: a.observed_at,
    limit: a.limit_reached ?? "",
    windows: a.buckets.map((b) => ({
      name: windowName(b.window, b.scope),
      used: b.used_pct,
      resets: b.resets_at ?? null,
      spent: a.forecast?.find((f) => f.scope === b.scope && f.window === b.window)?.spent_at ?? null,
    })),
  });
  const rows = usageDocs.filter(([id]) => !sharedIds.has(id) || byUsageId.has(id)).map(([id, a]) => {
    const coord = byUsageId.get(id);
    return {
      id,
      ...reading(id, a),
      name: a.label ?? a.login ?? a.account,
      login: a.label && a.login && a.label !== a.login ? a.login : "",
      runtime: a.runtime,
      host: a.host,
      work: coord ? workOf(coord[0], coord[1]) : null,
    };
  });
  for (const [name, c] of coordEntries) {
    if (matched.has(name)) continue;
    const shared = sharedByLogin.get(name);
    rows.push({
      id: usedIds.has(name) ? `coordinator.${name}` : name,
      ...(shared ? reading(...shared) : { usageId: null, plan: "", read: null, limit: "", windows: [] }),
      name,
      login: "",
      runtime: c.runtime ?? "",
      host: c.host ?? "",
      work: workOf(name, c),
    });
  }
  return rows.sort((a, b) => text(a.runtime, b.runtime) || text(a.name, b.name) || text(a.id, b.id));
}

/** How long a window is, by its name; `null` for one whose name does not say it. */
function span(window) {
  const minutes = /^(\d+)m$/.exec(window)?.[1];
  return { "5h": 5 * 3_600_000, week: 7 * 86_400_000 }[window] ?? (minutes ? minutes * 60_000 : null);
}

/**
 * Each account in short: its longest window with the use that would last until the reset
 * at an even pace, its other windows, the workers bound to it, whether it is spent, and
 * its work eligibility from `doc.coordinator.accounts` where present.
 * The pace is in whole percents, so the page does not change with each second.
 */
export function allowances(docs, now) {
  const bound = new Map();
  for (const [, t] of under(docs, TASK)) {
    if (t.closed_at || t.state?.name === "DONE") continue;
    for (const w of t.workers ?? []) if (w.account) bound.set(w.account, (bound.get(w.account) ?? 0) + 1);
  }
  return accounts(docs).map((x) => {
    const a = x.usageId !== null ? docs[ACCOUNT + x.usageId] : null;
    const windows = (a?.buckets ?? []).map((b, i) => ({ ...x.windows[i], scope: b.scope, long: span(b.window) }));
    const all = windows.filter((w) => w.scope === "all");
    const [main = null] = [...(all.length ? all : windows)].sort((p, q) => (q.long ?? Infinity) - (p.long ?? Infinity));
    const left = main?.long && main.resets ? time(main.resets) - now : null;
    const pace = left === null || left < 0 || left > main.long ? null : Math.round(100 * (1 - left / main.long));
    // Spent for all its models. Of several windows the last reset counts.
    const spent = [...all.filter((w) => w.used >= 100).map((w) => w.resets),
      ...(a?.exhaustion ?? []).filter((e) => e.scope === "all").map((e) => e.resets_at)]
      .filter((r) => r === null || time(r) > now).sort().at(-1);
    const soon = windows.filter((w) => w.spent && time(w.spent) > now && (!w.resets || time(w.spent) < time(w.resets))).map((w) => w.spent).sort()[0];
    const work = x.work ? { ...x.work, until: x.work.until && time(x.work.until) > now ? x.work.until : null } : null;
    return {
      id: x.id, name: x.name, login: x.login, runtime: x.runtime, read: x.read, main, pace,
      others: windows.filter((w) => w !== main),
      workers: work ? work.workers : bound.get(a?.login) ?? 0,
      spent: Boolean(x.limit) || spent !== undefined,
      until: spent ?? null,
      soon: soon ?? null,
      work,
    };
  });
}

// ---- Machines -------------------------------------------------------------------------

const SIZES = [["TB", 1e12], ["GB", 1e9], ["MB", 1e6], ["kB", 1e3]];

/** A number of bytes, or two in the unit of the second: `70 of 196 GB`. */
export function bytes(n, of = n) {
  const [unit, size] = SIZES.find(([, s]) => of >= s) ?? ["B", 1];
  const say = (x) => (x / size).toFixed(of / size < 10 && size > 1 ? 1 : 0);
  return `${of === n ? "" : `${say(n)} of `}${say(of)} ${unit}`;
}

/**
 * What the page draws of a machine's past: `of` a row of it, and `all`, which is the top. Each
 * volume that the bridge names has its own; without names there is the work root's as "Disk".
 */
function lines({ now = {} }) {
  const volumes = now.volumes?.length ? now.volumes.flatMap(({ name, total_bytes }) => {
    const its = (row) => row.volumes?.find((v) => v.name === name);
    return [
      { id: `used-${name}`, name: `${name}, in use`, of: (row) => its(row)?.used_bytes, all: total_bytes },
      { id: `busy-${name}`, name: `${name}, busy`, of: (row) => its(row)?.busy_pct, all: 100 },
    ];
  }) : [{ id: "busy", name: "Disk busy", of: (row) => row.disk_busy_pct, all: 100 }];
  return [
    { id: "cpu", name: "CPU", of: (row) => row.cpu_pct, all: 100 },
    { id: "memory", name: "Memory", of: (row) => row.mem_used_bytes, all: now.mem_total_bytes },
    ...volumes,
  ];
}

/** Pieces of one line, each a list of `{ at, share }`: none where a figure is not known. */
function pieces(load, { of, all }) {
  const rows = all && load.history_every_s > 0 ? (load.history ?? []) : [];
  const out = [];
  let last = null;
  for (const row of rows) {
    const [at, n] = [time(row.at), of(row)];
    if (n === undefined) { last = null; continue; }
    // A row that is missing: the machine, or its bridge, did not run.
    if (last === null || at - last > 1500 * load.history_every_s) out.push([]);
    out.at(-1).push({ at, share: Math.min(100, (100 * n) / all) });
    last = at;
  }
  return out;
}

/** `hub_store.level` in words, with the mark of its line. */
const LEVELS = {
  ok: ["", "ok"],
  warn: ["warn", "▲ Getting full"],
  fail: ["bad", "✕ Too full: a full hub refuses every write"],
};

/**
 * How full the hub's store is, for the machine that states it. The level is the bridge's: none
 * is worked out here. The percent is rounded down, as `doctor` does. `old` is the time of a
 * figure that a silent machine left.
 */
function store(load, silent) {
  const s = load.hub_store;
  if (!s) return null;
  const [mark, level] = LEVELS[s.level] ?? ["", s.level];
  return { share: Math.floor((100 * s.used_bytes) / s.limit_bytes), says: bytes(s.used_bytes, s.limit_bytes), mark, level, old: silent ? load.at : null };
}

/**
 * Each machine with its load as its bridge last wrote it. One that is silent has no figures
 * of now: `silent` says since when. Only the hub's store stays, marked as old: a full hub
 * refuses the record that would tell of it.
 */
export function machines(docs, now) {
  const hosts = new Map(under(docs, LOAD).map(([, load]) => [load.host, load]));
  const resources = new Map();
  const activity = new Map();
  const usage = new Set();
  const host = (name) => {
    if (!hosts.has(name)) hosts.set(name, { host: name, history: [] });
    return name;
  };
  for (const unit of ["builder", "tester"]) {
    for (const [, row] of under(docs, `doc.${unit}.resources.`)) {
      const { host: name, used, waiting } = row;
      const { slots, step_jobs: jobs } = row.in_force?.figures ?? {};
      host(name);
      if (!resources.has(name)) resources.set(name, []);
      resources.get(name).push({ unit, slots, used, waiting, jobs });
    }
  }
  for (const [prefix, kind] of [[BUILD, "Build"], [RUN, "Tests"]]) {
    for (const [id, row] of under(docs, prefix)) {
      const name = host(row.host);
      if (!activity.has(name)) activity.set(name, []);
      const current = ["queued", "paused", "running"].includes(row.status);
      activity.get(name).push({
        id, kind, current,
        status: STATUS[row.status] ?? row.status,
        of: row.unit && row.unit !== "repository" && row.unit !== row.repo ? `${row.repo}, ${row.unit}` : row.repo,
        why: PURPOSES[row.purpose] ?? row.purpose ?? row.kind ?? "",
        started: row.started_at,
        ended: row.ended_at,
      });
    }
  }
  for (const [, row] of under(docs, USAGE_HOST)) {
    host(row.host);
    usage.add(row.host);
  }
  return Array.from(hosts.values(), (load) => {
    const n = load.now ?? {};
    const silent = !load.at || overdue(load, now);
    const part = (used, all) => (used === undefined || !all ? null : { share: Math.min(100, (100 * used) / all), says: bytes(used, all) });
    const volumes = n.volumes?.length ? n.volumes
      : [{ name: "Disk", used_bytes: n.disk_used_bytes, total_bytes: n.disk_total_bytes, busy_pct: n.disk_busy_pct, bytes_per_s: n.disk_bytes_per_s }];
    const loads = [n.load_1, n.load_5, n.load_15];
    return {
      host: load.host,
      resources: resources.get(load.host) ?? [],
      activity: (activity.get(load.host) ?? []).sort((a, b) => Number(b.current) - Number(a.current)
        || (a.current ? text(a.started, b.started) : text(b.ended, a.ended)) || text(a.id, b.id)),
      usage: usage.has(load.host),
      at: load.at,
      silent,
      cpu: silent || n.cpu_pct === undefined ? null : { share: n.cpu_pct, says: n.cores ? `of ${n.cores} cores` : "" },
      memory: silent ? null : part(n.mem_used_bytes, n.mem_total_bytes),
      // `named`: by the bridge. Else it is the work root's volume alone.
      named: !silent && Boolean(n.volumes?.length),
      disks: silent ? [] : volumes.map((v) => ({
        name: v.name,
        used: part(v.used_bytes, v.total_bytes),
        busy: v.busy_pct ?? null,
        rate: v.bytes_per_s === undefined ? "" : `${bytes(v.bytes_per_s)}/s`,
      })),
      store: store(load, silent),
      loads: silent || n.load_1 === undefined ? "" : loads.map((x) => x?.toFixed(1) ?? "–").join(", "),
      past: lines(load).map((line) => {
        const all = pieces(load, line);
        const points = all.flat();
        return { id: line.id, name: line.name, pieces: all, points, most: points.reduce((m, p) => (m && m.share >= p.share ? m : p), null) };
      }).filter((line) => line.points.length > 1),
    };
  }).sort((p, q) => text(p.host, q.host));
}

/** The point of a line that is nearest to `part`, 0 to 1, of its width. */
export function nearest(points, part) {
  const at = points[0].at + part * (points.at(-1).at - points[0].at);
  return points.reduce((m, p) => (Math.abs(p.at - at) < Math.abs(m.at - at) ? p : m));
}

/** When a time is, seen from now. */
export function when(stamp, now) {
  const at = time(stamp);
  if (at === null) return "";
  return at > now ? `in ${length(at - now)}` : `${length(now - at)} ago`;
}

/**
 * A time in the browser's zone, 24 hours. On another day the weekday comes before it, and the
 * date instead from `days` days away on.
 */
export function clock(ms, now, days, locale = []) {
  if (ms === null) return "";
  const [at, today] = [new Date(ms), new Date(now)];
  const time = at.toLocaleTimeString(locale, { hour: "2-digit", minute: "2-digit", hourCycle: "h23" });
  if (at.toDateString() === today.toDateString()) return time;
  if (Math.abs(ms - now) < days * 86_400_000) return `${at.toLocaleDateString(locale, { weekday: "short" })} ${time}`;
  return `${at.toLocaleDateString(locale, { dateStyle: "medium" })}, ${time}`;
}

// ---- Rules (schedules, screen rules, repository and fleet limits) ---------------------

const REDACT_PATTERNS = [
  /-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[\s\S]*?(?:-----END [A-Z0-9 ]*PRIVATE KEY-----|$)/gi,
  /\b(?:github_pat_|sk-(?:proj-|ant-)?|AIza)[A-Za-z0-9_-]{12,}/g,
  /\bgh[pousr]_[A-Za-z0-9_-](?:[A-Za-z0-9_-]|\.[A-Za-z0-9_-]){11,}/g,
  /\b(?:(?:AKIA|ASIA)[A-Z0-9]{16}|S[UAON][A-Z2-7]{54,56})\b/g,
  /\b(?:https?|nats|tls):\/\/[^\s/:@]+:[^\s/@]+@/gi,
  /\b(?:(?:[A-Za-z0-9_-]*[_-])?(?:password|passwd|api[_-]?key|(?:access[_-]?)?token|secret(?:[_-]access[_-]key)?|authorization)|seed)["']?[ \t]*[:=]{1,2}>?[ \t]*(?:(?:Bearer|Basic|Digest|Negotiate|token)[ \t]+)*(?:"[^"\r\n]*"|'[^'\r\n]*'|[^\s,;)\]}]+)/gi,
  /\b(?:Bearer|Basic)[ \t]+[^\s,;)\]}]{12,}/gi,
  new RegExp(["(?:/(?:", "ho", "me|Us", "ers)/|[A-Z]:\\\\Us", "ers\\\\)[^\\s\"'<>]+"].join(""), "gi"),
];

/** Defense-in-depth redaction of known secrets and home paths in rule text. */
export function redact(value) {
  if (typeof value !== "string" || !value) return "";
  let out = value;
  for (const pattern of REDACT_PATTERNS) out = out.replace(pattern, "[redacted]");
  return out;
}

const WEEKDAYS = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];

function duration(secs) {
  if (typeof secs !== "number" || !Number.isFinite(secs)) return "";
  const sign = secs < 0 ? "-" : "";
  const n = Math.abs(secs);
  if (n === 0) return "0s";
  if (n % 86_400 === 0) return `${sign}${n / 86_400}d`;
  if (n % 3_600 === 0) return `${sign}${n / 3_600}h`;
  if (n % 60 === 0) return `${sign}${n / 60}m`;
  return `${sign}${n}s`;
}

function dayMask(bits) {
  if (typeof bits !== "number" || bits <= 0) return "";
  const active = WEEKDAYS.map((_, i) => (bits & (1 << i) ? i : -1)).filter((i) => i >= 0);
  if (!active.length) return "";
  if (active.length === 7) return "daily";
  const ranges = [];
  let [start, end] = [active[0], active[0]];
  for (const i of active.slice(1)) {
    if (i === end + 1) end = i;
    else {
      ranges.push(start === end ? WEEKDAYS[start] : `${WEEKDAYS[start]}-${WEEKDAYS[end]}`);
      [start, end] = [i, i];
    }
  }
  ranges.push(start === end ? WEEKDAYS[start] : `${WEEKDAYS[start]}-${WEEKDAYS[end]}`);
  return ranges.join(", ");
}

const minuteOfDay = (m) =>
  typeof m === "number" && Number.isFinite(m)
    ? `${String(Math.floor(m / 60)).padStart(2, "0")}:${String(m % 60).padStart(2, "0")}`
    : "";

function scheduleSpec(spec) {
  const s = spec?.schedule;
  if (!s || typeof s !== "object") return { kind: "", text: "" };
  if (s.every && typeof s.every === "object") {
    const { period, offset = 0 } = s.every;
    const base = `every ${duration(period)}`;
    const shift = offset > 0 ? ` +${duration(offset)}` : offset < 0 ? ` ${duration(offset)}` : "";
    return { kind: "every", text: `${base}${shift}`.trim() };
  }
  if (s.cron && typeof s.cron === "object") {
    const parts = ["cron", redact(s.cron.expr), redact(s.cron.tz)].filter(Boolean);
    return { kind: "cron", text: parts.join(" ") };
  }
  if (s.at && typeof s.at === "object") {
    const secs = s.at.at;
    if (typeof secs !== "number" || !Number.isFinite(secs)) return { kind: "at", text: "at" };
    const date = new Date(secs * 1000);
    const stamp = Number.isNaN(date.getTime()) ? `${secs}s` : date.toISOString().replace(".000Z", "Z");
    return { kind: "at", text: `at ${stamp}` };
  }
  if (s.window && typeof s.window === "object") {
    const spans = (Array.isArray(s.window.spans) ? s.window.spans : []).map((sp) => {
      const days = dayMask(sp?.days);
      const span = [minuteOfDay(sp?.start), minuteOfDay(sp?.end)].filter(Boolean).join("-");
      return [days, span].filter(Boolean).join(" ");
    }).filter(Boolean);
    const tz = redact(s.window.tz);
    const except = (Array.isArray(s.window.except) ? s.window.except : [])
      .map((d) => redact(String(d).trim()))
      .filter(Boolean);
    const body = spans.join("; ");
    const zone = tz ? ` (${tz})` : "";
    const skip = except.length ? `, except ${except.join(", ")}` : "";
    return { kind: "window", text: `window ${body}${zone}${skip}`.trim() };
  }
  return { kind: "", text: redact(JSON.stringify(s)) };
}

const SCREEN_STATES = {
  active: { order: 0, says: "Active", mark: "good" },
  shadow: { order: 1, says: "Shadow", mark: "work" },
  expired: { order: 2, says: "Expired", mark: "warn" },
  retired: { order: 3, says: "Retired", mark: "" },
};

function screenStatus(rule, now) {
  if (rule?.retired_at) return "retired";
  const exp = time(rule?.expires);
  if (exp !== null && exp <= now) return "expired";
  return rule?.mode === "act" ? "active" : "shadow";
}

const STALL_LABELS = {
  stale_after: "Stale task tree",
  turn_timeout: "Turn timeout",
  disk_alert_every: "Disk alert repeat",
  controller_inbox_overdue: "Controller inbox overdue",
  controller_inbox_alert_every: "Controller inbox alert repeat",
  operator_silent: "Operator silent",
  idle_intake_controller: "Idle intake (controller)",
  idle_intake_owner: "Idle intake (owner)",
  table_stale: "State table stale",
  build_request_grace: "Build request grace",
  backlog_max_age: "Backlog max age",
  stale_bridge: "Bridge heartbeat stale",
  stuck_bridge: "Bridge drain stuck",
  queued_build: "Build queued",
  shutdown_requeues: "Shutdown requeues window",
  ready_stalled: "Ready stalled",
  nightly: "Nightly overdue",
  min_free_gb: "Minimum free disk",
  scheduler_stale: "Scheduler heartbeat stale",
  target_budget_gb: "Build directory budget",
  schedule_missed: "Schedule missed",
  restart_hold: "Restart hold",
  reboot_pending: "Reboot pending",
  not_run_wait: "Not-run wait",
  not_run_tries: "Not-run retries",
  forge_aside: "Forge record set aside",
  handover: "Worker handover",
  unbound_work: "Unbound ready work",
  bound_after_task: "Worker bound after task",
  round_end_owed: "Round end owed",
};

function limitValue(key, raw) {
  if (raw === null || raw === undefined) return "";
  if (typeof raw === "number") return key.endsWith("_gb") ? `${raw} GB` : String(raw);
  return redact(String(raw).trim());
}

/**
 * Schedules, screen rules, repository limits and fleet limits from `doc.rules.rules`.
 * Absent or empty sections yield empty lists without assuming optional fields are present.
 */
export function rules(docs, now = Date.now()) {
  const doc = docs?.[RULES];
  if (!doc || typeof doc !== "object") {
    return { schedules: [], screen: [], repos: [], limits: [], counts: { active: 0, shadow: 0, expired: 0, retired: 0 } };
  }

  const schedules = Object.entries(doc.schedules ?? {})
    .filter(([, entry]) => entry && typeof entry === "object")
    .map(([key, entry]) => {
      const name = redact(entry.name || key);
      const spec = scheduleSpec(entry.spec);
      return {
        name,
        kind: spec.kind,
        schedule: spec.text,
        notAfter: duration(entry.spec?.not_after),
        grace: duration(entry.spec?.grace),
        by: redact(entry.by),
        at: entry.at ?? null,
      };
    })
    .sort((a, b) => text(a.name, b.name));

  const counts = { active: 0, shadow: 0, expired: 0, retired: 0 };
  const screen = Object.entries(doc.screen_rules ?? {})
    .filter(([, r]) => r && typeof r === "object")
    .map(([key, r]) => {
      const status = screenStatus(r, now);
      counts[status] += 1;
      const meta = SCREEN_STATES[status];
      return {
        id: redact(r.id || key),
        mode: r.mode === "act" ? "act" : "shadow",
        status,
        says: meta.says,
        mark: meta.mark,
        kinds: Array.isArray(r.kinds) ? r.kinds.map(redact).filter(Boolean) : [],
        roles: Array.isArray(r.roles) ? r.roles.map(redact).filter(Boolean) : [],
        when: redact(r.when),
        action: redact(r.action),
        does: redact(r.does),
        checks: redact(r.checks),
        reply: redact(r.reply),
        escalate: redact(r.escalate),
        cites: redact(r.cites),
        expires: r.expires ?? null,
        retiredAt: r.retired_at ?? null,
        actThread: typeof r.act_thread === "string" ? redact(r.act_thread) : null,
        shadowReason: redact(r.shadow_reason),
      };
    })
    .sort((a, b) => SCREEN_STATES[a.status].order - SCREEN_STATES[b.status].order || text(a.id, b.id));

  const fleet = doc.fleet && typeof doc.fleet === "object" ? doc.fleet : {};
  const triage = doc.triage && typeof doc.triage === "object" ? doc.triage : {};
  const openPrs = fleet.open_prs && typeof fleet.open_prs === "object" ? fleet.open_prs : {};
  const nightly = new Set(Array.isArray(fleet.nightly_repos) ? fleet.nightly_repos : []);
  const triageRepos = new Set(Array.isArray(triage.repos) ? triage.repos : []);
  const startLabels = doc.start_labels && typeof doc.start_labels === "object" ? doc.start_labels : {};
  const freezes = doc.freezes && typeof doc.freezes === "object" ? doc.freezes : {};
  const queuePriority = Array.isArray(doc.queue_priority) ? doc.queue_priority : [];
  const configured = Array.isArray(doc.repos) ? [...new Set(doc.repos)] : [];
  const seen = new Set(configured);
  const extras = [...new Set([
    ...queuePriority,
    ...Object.keys(openPrs),
    ...nightly,
    ...triageRepos,
    ...Object.keys(startLabels),
    ...Object.keys(freezes),
  ])].filter((name) => !seen.has(name)).sort(text);
  const repos = [...configured, ...extras].map((raw) => {
    const rank = queuePriority.indexOf(raw);
    const f = freezes[raw] && typeof freezes[raw] === "object" ? freezes[raw] : null;
    const untilMs = f?.until ? time(f.until) : null;
    return {
      name: redact(raw),
      priority: rank >= 0 ? rank + 1 : null,
      openPrs: typeof openPrs[raw] === "number" ? openPrs[raw] : null,
      nightly: nightly.has(raw),
      triage: triageRepos.has(raw),
      startLabels: Array.isArray(startLabels[raw]) ? startLabels[raw].map(redact).filter(Boolean) : [],
      freeze: f ? {
        reason: redact(f.reason),
        by: redact(f.by),
        at: f.at ?? null,
        until: f.until ?? null,
        active: untilMs === null || untilMs > now,
      } : null,
    };
  });

  const limits = [];
  if (typeof doc.tasks_in_hand === "number") {
    limits.push({ key: "tasks_in_hand", name: "Tasks in hand", value: String(doc.tasks_in_hand), scope: "fleet" });
  }
  if (typeof fleet.feature_intake === "boolean") {
    limits.push({ key: "fleet.feature_intake", name: "Feature intake", value: fleet.feature_intake ? "on" : "off", scope: "fleet" });
  }
  if (typeof fleet.idle_intake_minutes === "number") {
    limits.push({ key: "fleet.idle_intake_minutes", name: "Idle intake", value: `${fleet.idle_intake_minutes} min`, scope: "fleet" });
  }
  if (typeof fleet.priority_idle_minutes === "number") {
    limits.push({ key: "fleet.priority_idle_minutes", name: "Priority idle intake", value: `${fleet.priority_idle_minutes} min`, scope: "fleet" });
  }
  if (typeof fleet.status_post_every === "string" && fleet.status_post_every.trim()) {
    limits.push({ key: "fleet.status_post_every", name: "Status post every", value: redact(fleet.status_post_every.trim()), scope: "fleet" });
  }
  if (typeof triage.new_issues === "number") {
    limits.push({ key: "triage.new_issues", name: "Triage after new issues", value: String(triage.new_issues), scope: "triage" });
  }
  if (typeof triage.schedule === "string" && triage.schedule.trim()) {
    limits.push({ key: "triage.schedule", name: "Triage schedule", value: redact(triage.schedule.trim()), scope: "triage" });
  }
  const drains = fleet.builder_drains && typeof fleet.builder_drains === "object" ? fleet.builder_drains : {};
  for (const [label, reason] of Object.entries(drains).sort(([a], [b]) => text(a, b))) {
    limits.push({ key: `fleet.builder_drains.${redact(label)}`, name: `Builder drain: ${redact(label)}`, value: redact(String(reason ?? "")), scope: "fleet" });
  }
  const stalls = doc.stall_limits && typeof doc.stall_limits === "object" ? doc.stall_limits : {};
  for (const [key, raw] of Object.entries(stalls).sort(([a], [b]) => text(a, b))) {
    if (raw === null || raw === undefined) continue;
    limits.push({
      key: `stall_limits.${redact(key)}`,
      name: STALL_LABELS[key] ?? redact(key),
      value: limitValue(key, raw),
      scope: "stall",
    });
  }

  return { schedules, screen, repos, limits, counts };
}

const SEAT_STATES = {
  idle: { says: "Idle", mark: "" },
  busy: { says: "Running a pass", mark: "work" },
  waiting: { says: "Waiting", mark: "warn" },
  held: { says: "Held", mark: "warn" },
  stopped: { says: "Stopped", mark: "bad" },
  limited: { says: "Limited", mark: "warn" },
  off: { says: "Off", mark: "" },
};

/**
 * Triage's control seat status and its passes and cost (per day and per pass, newest day first)
 * from `doc.state.seat.control.<triage>` and `doc.usage.seat.control.<triage>`.
 */
export function triage(docs, locale = []) {
  const safe = docs && typeof docs === "object" ? docs : {};
  const seats = under(safe, CONTROL_SEAT)
    .filter(([, doc]) => doc && typeof doc === "object" && doc.role === "triage")
    .sort(([a], [b]) => text(a, b))
    .map(([key, doc]) => ({
      key,
      name: redact(untoken(key)),
      state: typeof doc.state === "string" ? doc.state : "",
      says: SEAT_STATES[doc.state]?.says ?? (typeof doc.state === "string" && doc.state ? redact(doc.state) : "Unknown"),
      mark: SEAT_STATES[doc.state]?.mark ?? "",
      since: doc.turn?.started_at ?? null,
      lastEnded: doc.activity?.last_turn_ended_at ?? null,
      heldReason: typeof doc.held?.reason === "string" ? redact(doc.held.reason) : "",
    }));
  const keys = seats.length
    ? seats.map((s) => s.key)
    : under(safe, SEAT)
      .filter(([key, doc]) => {
        const role = safe[CONTROL_SEAT + key]?.role;
        if (role && role !== "triage") return false;
        return key === "triage" || (Array.isArray(doc?.days) && doc.days.some((r) => r?.for === "triage"));
      })
      .map(([key]) => key)
      .sort(text);
  const rows = keys.flatMap((key) =>
    (Array.isArray(safe[SEAT + key]?.days) ? safe[SEAT + key].days : [])
      .filter((r) => r && typeof r.day === "string" && r.day && typeof r.turns === "number" && r.turns > 0));
  const turns = (someRows) => someRows.reduce((n, r) => n + r.turns, 0);
  const days = [...new Set(rows.map((r) => r.day))].sort((a, b) => text(b, a)).map((day) => {
    const its = rows.filter((r) => r.day === day);
    const passes = turns(its);
    return { day, passes, cost: cost(its, locale, "pass", "passes"), perPass: perPass(its, passes, locale) };
  });
  const totalPasses = turns(rows);
  const total = totalPasses
    ? { passes: totalPasses, cost: cost(rows, locale, "pass", "passes"), perPass: perPass(rows, totalPasses, locale) }
    : null;
  return { keys, seats, days, total };
}
