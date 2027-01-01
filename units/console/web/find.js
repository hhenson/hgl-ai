// The search of the owner's threads: what the reader wrote as a request to unit owner, and its
// result as rows by day. Each row is as unit owner gives it; none is chosen or left out here.
import { keyOf, link, list, time, under } from "./model.js";

const THREADS = "doc.owner.thread.";

// ---- A time in words ------------------------------------------------------------------

const MONTHS = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
const WEEKDAYS = ["sunday", "monday", "tuesday", "wednesday", "thursday", "friday", "saturday"];
const MONTH = "(jan(?:uary)?|feb(?:ruary)?|mar(?:ch)?|apr(?:il)?|may|june?|july?|aug(?:ust)?|sep(?:t(?:ember)?)?|oct(?:ober)?|nov(?:ember)?|dec(?:ember)?)\\.?";
const DAY = "(\\d{1,2})(?:st|nd|rd|th)?\\.?";
const YEAR = "(20\\d\\d)";
const monthOf = (name) => MONTHS.indexOf(name.slice(0, 3).toLowerCase());

/** Whole days in the reader's zone, whose day can have 23 or 25 hours: `to` is not in it. */
const span = (y, m, d, days = 1) => ({ from: new Date(y, m, d).getTime(), to: new Date(y, m, d + days).getTime() });
const month = (y, m) => ({ from: new Date(y, m, 1).getTime(), to: new Date(y, m + 1, 1).getTime() });

/** A date as it is written; `null` for one that no calendar has, such as 31 February. */
function dated(y, m, d) {
  const at = new Date(y, m, d);
  return at.getMonth() === m && at.getDate() === d ? span(y, m, d) : null;
}

/** The last year in which `of` gives a time that has begun: a thread is never of the future. */
function latest(of, { y, now }) {
  // A 29 February can be eight years back.
  for (let year = y; year >= y - 8; year -= 1) {
    const found = of(year);
    if (found && found.from <= now) return found;
  }
  return null;
}

/** Each form of a time, and what it means on the day `t`. The longer form comes first. */
const FORMS = [
  [`${YEAR}-(\\d\\d)-(\\d\\d)`, ([, y, m, d]) => dated(+y, m - 1, +d)],
  [`${DAY} ${MONTH},? ${YEAR}`, ([, d, m, y]) => dated(+y, monthOf(m), +d)],
  [`${MONTH} ${DAY},? ${YEAR}`, ([, m, d, y]) => dated(+y, monthOf(m), +d)],
  [`${DAY} ${MONTH}`, ([, d, m], t) => latest((y) => dated(y, monthOf(m), +d), t)],
  [`${MONTH} ${DAY}`, ([, m, d], t) => latest((y) => dated(y, monthOf(m), +d), t)],
  [`${MONTH} ${YEAR}`, ([, m, y]) => month(+y, monthOf(m))],
  // A month alone can be a common word, as "may" is.
  [`in ${MONTH}`, ([, m], t) => latest((y) => month(y, monthOf(m)), t)],
  ["today", (_, t) => span(t.y, t.m, t.d)],
  ["yesterday", (_, t) => span(t.y, t.m, t.d - 1)],
  ["(\\d{1,3}) days? ago", ([, n], t) => span(t.y, t.m, t.d - n)],
  ["(?:the )?(?:last|past) (\\d{1,3}) days", ([, n], t) => (+n ? span(t.y, t.m, t.d + 1 - n, +n) : null)],
  // A week begins on Monday.
  ["(this|last) week", ([, which], t) => span(t.y, t.m, t.d - ((t.weekday + 6) % 7) - (which.toLowerCase() === "last" ? 7 : 0), 7)],
  ["(this|last) month", ([, which], t) => month(t.y, t.m - (which.toLowerCase() === "last" ? 1 : 0))],
  ["(this|last) year", ([, which], t) => {
    const y = t.y - (which.toLowerCase() === "last" ? 1 : 0);
    return { from: new Date(y, 0, 1).getTime(), to: new Date(y + 1, 0, 1).getTime() };
  }],
  [`(last )?(${WEEKDAYS.join("|")})`, ([, last, name], t) => {
    const back = (t.weekday - WEEKDAYS.indexOf(name.toLowerCase()) + 7) % 7;
    return span(t.y, t.m, t.d - (last && !back ? 7 : back));
  }],
].map(([form, means]) => [new RegExp(`(?<![\\w-])(?:(?:on|in|from) )?${form}(?![\\w-])`.replaceAll(" ", "\\s+"), "gi"), means]);

/**
 * What the reader wrote: the first time in it as `from` and `to`, in milliseconds and `null`
 * without one, and all else as `words`. Of two forms that begin together the longer counts, and
 * a date that no calendar has is no time. What stands in quotes is a phrase and never a time.
 */
export function parse(text, now) {
  const at = new Date(now);
  const today = { now, y: at.getFullYear(), m: at.getMonth(), d: at.getDate(), weekday: at.getDay() };
  // As long as the text, so that a place in one is the same place in the other.
  const open = text.replace(/["“”„][^"“”„]*(?:["“”„]|$)/g, (quoted) => "\0".repeat(quoted.length));
  let first = null;
  for (const [form, means] of FORMS) {
    for (const found of open.matchAll(form)) {
      const when = means(found, today);
      if (!when) continue;
      const [at, long] = [found.index, found[0].length];
      if (!first || at < first.at || (at === first.at && long > first.long)) first = { at, long, when };
      break;
    }
  }
  if (!first) return { words: text.trim(), from: null, to: null };
  const rest = [text.slice(0, first.at), text.slice(first.at + first.long)];
  return { words: rest.map((part) => part.trim()).filter(Boolean).join(" "), ...first.when };
}

// ---- What is searched for -------------------------------------------------------------

/** No filter: the list by time. `around` is the hub's stamp, `from` and `to` milliseconds. */
export const ALL = Object.freeze({ words: "", from: null, to: null, around: null, projects: [], changes: [], decided: false });

/** What was changed from a thread, by `changes.kind` of its document. */
export const CHANGES = {
  rule: "a rule", hold: "a hold", task: "an issue", comment: "a comment", priority: "a priority",
  land: "a landing", deploy: "a deploy", again: "a build or test run again", end_run: "a run that was ended",
};

const stamp = (ms) => `${new Date(ms).toISOString().slice(0, 19).replaceAll(/[-:]/g, "")}Z`;

/** The body of `req.owner.find`: a field that narrows nothing is not in it. */
export function query({ words, from, to, around, projects, changes, decided }) {
  return {
    ...(words && { words }),
    ...(from !== null && { from: stamp(from) }),
    ...(to !== null && { to: stamp(to) }),
    ...(around && { around }),
    ...(projects.length && { projects }),
    ...(changes.length && { changes }),
    ...(decided && { decided }),
  };
}

/** The days of a filter in words, with the year where it is not this one. */
function dates({ from, to }, now, locale) {
  const last = to - 1;
  const year = [from, last].some((ms) => new Date(ms).getFullYear() !== new Date(now).getFullYear());
  const one = new Date(from).toDateString() === new Date(last).toDateString();
  const say = (ms) => new Date(ms).toLocaleDateString(locale, { ...(one && { weekday: "short" }), day: "numeric", month: "short", ...(year && { year: "numeric" }) });
  return one ? say(from) : `${say(from)} to ${say(last)}`;
}

/** Each filter but the words, which stand in the box, and the search without it. `clock` puts a
 *  stamp in words. */
export function filters(of, now, clock, locale = []) {
  const less = (name, value) => ({ ...of, [name]: of[name].filter((x) => x !== value) });
  return [
    of.from !== null && { id: "time", says: dates(of, now, locale), without: { ...of, from: null, to: null } },
    of.around && { id: "around", says: `around ${clock(of.around)}`, without: { ...of, around: null } },
    ...of.projects.map((p) => ({ id: `project ${p}`, says: p, without: less("projects", p) })),
    ...of.changes.map((c) => ({ id: `change ${c}`, says: `changed ${CHANGES[c] ?? c}`, without: less("changes", c) })),
    of.decided && { id: "decided", says: "decisions only", without: { ...of, decided: false } },
  ].filter(Boolean);
}

/** What was searched for, in words; empty where nothing narrows the list. */
export const says = (of, now, clock, locale = []) =>
  list([of.words && `the words ${of.words}`, ...filters(of, now, clock, locale).map((f) => f.says)].filter(Boolean));

/** The projects that there are, from the threads and the tasks, and those that are chosen. */
export const projects = (docs, chosen) =>
  [...new Set([...chosen, ...under(docs, THREADS).flatMap(([, t]) => t.projects ?? []), ...under(docs, "doc.state.task.").map(([, t]) => t.repo)])].sort();

/** When a thread last changed, of all of them: later than a list, that is no longer the newest. */
export const newest = (docs) => under(docs, THREADS).reduce((last, [, t]) => (t.updated_at > last ? t.updated_at : last), "");

/**
 * The search that is `wanted` and the one that is `shown`, with its `pages`. `ask` gives the
 * result of a request, `mark` what is kept with the first page. Only the last request counts:
 * the answer to an older one is dropped, whenever it comes. One that fails leaves the list as it
 * was, with `why`. An Error with `refused` is unit owner's own no. `changed` is called when an answer has been taken, never at the start.
 */
export function finder(ask, changed, mark = () => null) {
  const held = { wanted: ALL, shown: null, pages: [], mark: null, busy: false, why: null, begun: false };
  let last = 0;
  let retry = null;
  async function run(body, take) {
    last += 1;
    const mine = last;
    Object.assign(held, { begun: true, busy: true, why: null });
    // Before it: what changes while unit owner searches may not be in its result.
    const marked = mark();
    try {
      const result = await ask(body);
      if (mine !== last) return;
      take(result, marked);
    } catch (e) {
      if (mine !== last) return;
      held.why = String(e.message ?? e);
      if (e.refused && body.after) {
        // The list cannot go on, as after a restart of unit owner: only a new search helps.
        held.pages = held.pages.map(({ next, ...page }) => page);
        retry = () => act.search();
      }
    }
    held.busy = false;
    changed();
  }
  /** Whether the list goes on. Not while another search is wanted than the one shown. */
  const goesOn = () => held.wanted === held.shown && Boolean(held.pages.at(-1)?.next);
  const act = {
    held, goesOn,
    /** Try what failed once more. */
    again: () => retry?.(),
    search(wanted = held.wanted) {
      held.wanted = wanted;
      retry = () => act.search();
      return run(query(wanted), (result, marked) => Object.assign(held, { shown: wanted, pages: [result], mark: marked }));
    },
    async more() {
      if (held.busy || !goesOn()) return;
      retry = act.more;
      await run({ ...query(held.shown), after: held.pages.at(-1).next }, (result) => { held.pages = [...held.pages, result]; });
    },
  };
  return act;
}

// ---- The list -------------------------------------------------------------------------

/**
 * When a thread stands in the list: by the rule of unit owner's search, the newest time in it that
 * the filter lets through, or the nearest to `around`. A result does not state it (`updated_at` can be
 * after the days that were asked for), so it is looked up in the thread's document. That has only
 * the newest messages: `null` where the time can be that of a message which it leaves out.
 */
function stands(t, of, doc, until) {
  if (of.decided) return time(t.hits?.[0]?.decision?.at);
  const said = [...(doc?.messages ?? []), ...(doc?.decisions ?? []), ...(doc?.changes ?? []), ...(t.hits ?? []).map((h) => h.decision ?? h)];
  const all = [doc?.created_at, ...said.map((x) => x.at)].filter(Boolean).map(time)
    .filter((at) => at <= until && (of.from === null || at >= of.from) && (of.to === null || at < of.to));
  // From here on the document has every message.
  const kept = doc?.older ? time(doc.messages?.[0]?.at ?? doc.updated_at) : null;
  if (!of.around) {
    const newest = Math.max(...all);
    if (all.length && (kept === null || newest >= kept)) return newest;
    const last = time(t.updated_at);
    return (of.from === null || last >= of.from) && (of.to === null || last < of.to) ? last : null;
  }
  const around = time(of.around);
  if (!all.length || (kept !== null && around < kept)) return null;
  return all.reduce((a, b) => (Math.abs(b - around) < Math.abs(a - around) ? b : a));
}

/**
 * The times at which `threads`, in the order of the list, stand. Their order is unit owner's, so one whose
 * time is not known stands with its neighbour: the one before it, or the next where it is the
 * first. None is outside the filter.
 */
function places(threads, of, docs, until) {
  const all = threads.map((t) => stands(t, of, docs[THREADS + t.id], until));
  let next = null;
  for (let i = all.length - 1; i >= 0; i -= 1) {
    if (all[i] === null) continue;
    // The document may lack a newer message of these days: it is not older than the next one.
    all[i] = Math.max(all[i], next ?? all[i]);
    next = all[i];
  }
  let last = Infinity;
  return threads.map((t, i) => {
    // Without any neighbour: as near to its last change as the filter lets it be.
    const alone = () => (of.around ? time(of.around) : Math.min(time(t.updated_at), (of.to ?? Infinity) - 1));
    last = Math.min(last, all[i] ?? (Number.isFinite(last) ? last : next ?? alone()));
    return last;
  });
}

const two = (n) => String(n).padStart(2, "0");

/**
 * The pages of a search as days of the reader's zone, the newest first, each with its rows. The
 * threads keep the order in which unit owner gave them; the lines of the day stand between them
 * by their times, and the landings of a day are one row. `until` is when it was searched.
 */
export function rows(pages, of, docs, until, now, locale = []) {
  const all = new Map();
  const parts = pages.map((page) => page.threads ?? []);
  // Around a time each part has rows on both sides of those before it. Else the parts are one list.
  const times = (of.around ? parts : [parts.flat()]).flatMap((part) => places(part, of, docs, until));
  let n = 0;
  for (const page of pages) {
    for (const t of page.threads ?? []) {
      const at = times[n];
      n += 1;
      const decision = of.decided ? t.hits?.[0]?.decision : null;
      const key = decision ? `${t.id}/${decision.id}` : t.id;
      if (!all.has(key)) all.set(key, { key, kind: decision ? "decision" : "thread", at, thread: t });
    }
    for (const line of page.days ?? []) {
      const key = [line.at, line.kind, line.repo, line.pr ?? line.issue, line.text].join(" ");
      all.set(key, { key, kind: "line", at: time(line.at), line });
    }
  }
  const [today, yesterday] = [new Date(now), new Date(now)];
  yesterday.setDate(today.getDate() - 1);
  const names = { [today.toDateString()]: "Today", [yesterday.toDateString()]: "Yesterday" };
  const days = new Map();
  for (const row of [...all.values()].sort((a, b) => b.at - a.at)) {
    const at = new Date(row.at);
    const id = `${at.getFullYear()}-${two(at.getMonth() + 1)}-${two(at.getDate())}`;
    if (!days.has(id)) {
      const year = at.getFullYear() === today.getFullYear() ? {} : { year: "numeric" };
      const day = names[at.toDateString()] ?? at.toLocaleDateString(locale, { weekday: "long", day: "numeric", month: "long", ...year });
      days.set(id, { id, day, rows: [] });
    }
    const day = days.get(id).rows;
    if (row.line?.kind !== "landing") day.push(row);
    else {
      const landings = day.find((r) => r.kind === "landings");
      if (landings) landings.lines.push(row);
      else day.push({ key: `landings ${id}`, kind: "landings", at: row.at, lines: [row] });
    }
  }
  return [...days.values()];
}

// ---- One thread -----------------------------------------------------------------------

/** The address of a thread on the page, at `message` if one is given. */
export const address = (thread, message) => `#thread/${thread}${message ? `/${message}` : ""}`;

/** The thread and the message that an address names; `null` for another address. */
export function addressed(hash) {
  const [, thread, message = null] = /^#thread\/([qc]-[0-9a-f]{8})(?:\/([\w-]+))?$/.exec(hash) ?? [];
  return thread ? { thread, message } : null;
}

/** The decision that `{ thread, id }` names, if its thread's document has it. */
export const decision = (docs, { thread, id }) => docs[THREADS + thread]?.decisions?.find((d) => d.id === id) ?? null;

/** Where a record that a message rests on is read; `null` where the page knows no address. */
export function record(to, status) {
  if (/^https?:\/\//.test(to)) return to;
  const [repo, n] = keyOf(to) ? to.split("#") : [];
  return repo ? link(status?.issue_url, repo, n) : null;
}

/** The messages that are shown: those that were `read` so far, with what the thread's document
 *  has after them. */
export function joined(read, doc) {
  if (!read) return { messages: doc?.messages ?? [], older: doc?.older ?? 0, newer: 0 };
  // A document can have shortened a long message, which unit owner gives whole.
  if (!doc || (read.newer && doc.cut)) return read;
  // The feed can lag behind the owner's reply. Count only the messages it adds.
  const append = (more) => ({
    ...read, messages: [...read.messages, ...more], newer: Math.max(0, read.newer - more.length),
  });
  const id = read.messages.at(-1)?.id;
  const at = id ? (doc.messages ?? []).findIndex((m) => m.id === id) : -1;
  if (at >= 0) return append(doc.messages.slice(at + 1));
  // With one message kept, even the next reply displaces the anchor. Both
  // windows count from the start of the thread. Never splice across a gap.
  const start = doc.older ?? 0;
  const end = read.older + read.messages.length;
  if (!doc.messages?.length || start < end) return read;
  if (start === end && !doc.cut) return append(doc.messages);
  return { ...read, newer: Math.max(read.newer, start + doc.messages.length - end) };
}

/** The message from which more is read, `older` or `newer`: the outermost that has an id. */
export const edge = ({ messages }, way) => (way === "older" ? messages.find((m) => m.id) : messages.findLast((m) => m.id))?.id ?? null;

/**
 * The messages that are shown and the `cards` of the thread, in the order of their times: a card
 * stands after the messages of its second. One from a time whose messages can still be read
 * comes with them, or it would stand beside a message that it does not belong to.
 */
export function placed(shown, cards) {
  const { messages } = shown;
  const [older, newer] = ["older", "newer"].map((way) => shown[way] > 0 && edge(shown, way) !== null);
  const after = new Map();
  for (const card of cards) {
    const i = messages.findLastIndex((m) => time(m.at) <= card.at);
    if ((older && i < 0) || (newer && i === messages.length - 1)) continue;
    after.set(i, [...(after.get(i) ?? []), { card }]);
  }
  return [...(after.get(-1) ?? []), ...messages.flatMap((message, i) => [{ message }, ...(after.get(i) ?? [])])];
}

/** The body of `req.owner.find` for the messages around `message`, or on one side of it. */
export const place = (thread, message, way = null) => ({
  thread, message, ...(way === "older" && { after: 0 }), ...(way === "newer" && { before: 0 }),
});

/** `shown` with the messages of `got` on that side of `message`. */
export function grown(shown, got, message, way) {
  const [has, had] = [shown, got].map(({ messages }) => messages.findIndex((m) => m.id === message));
  if (has < 0 || had < 0) return shown;
  return way === "older"
    ? { ...shown, messages: [...got.messages.slice(0, had), ...shown.messages.slice(has)], older: got.older }
    : { ...shown, messages: [...shown.messages.slice(0, has + 1), ...got.messages.slice(had + 1)], newer: got.newer };
}

export const missing = (doc) => doc?.messages?.some((m) => m.body === undefined);

/** Share a read for one summary. A reply for a superseded document cannot
 * replace the new one, even when a reconnect reused its sequence number. */
export function bodies(docs, get, changed) {
  const attempts = new WeakMap();
  const current = (id) => docs()[THREADS + id];
  function read(doc) {
    if (attempts.has(doc)) return attempts.get(doc);
    const attempt = { why: null };
    attempts.set(doc, attempt);
    attempt.ready = get(doc.id).then((full) => {
      if (current(doc.id) !== doc || full.id !== doc.id || full.seq !== doc.seq || missing(full)) {
        throw new Error("The thread changed.");
      }
      docs()[THREADS + doc.id] = full;
      return full;
    }).catch((e) => {
      attempt.why = e.message || "The thread could not be read.";
      return null;
    }).finally(changed);
    return attempt;
  }

  // A draw replaces the remaining work. Each completion starts the next read
  // independently of when the page next draws. Failed reads await a retry.
  let queue = [], active = 0, limit = 0;
  function next() {
    while (active < limit && queue.length) {
      const doc = queue.pop();
      if (current(doc.id) !== doc || attempts.has(doc)) continue;
      active++;
      read(doc).ready.then(() => {
        active--;
        next();
      });
    }
  }
  function search(rows, count) {
    const left = rows.map((q) => current(q.id)).filter(missing);
    queue = left.filter((doc) => !attempts.has(doc)).reverse();
    limit = count;
    next();
    return { left: left.length, failed: left.filter((doc) => attempts.get(doc)?.why) };
  }
  function retry(doc) {
    if (attempts.get(doc)?.why) attempts.delete(doc);
  }
  return { read, search, retry };
}

/** The uncut document and its summary have the same message order, including
 * messages written before ids were recorded. Only cut text needs unit owner. */
export async function wholeText(doc, message, bodies, ask) {
  if (!doc.cut) {
    if (message.body !== undefined) return message.body;
    const index = doc.messages.indexOf(message);
    bodies.retry(doc);
    const attempt = bodies.read(doc);
    const full = await attempt.ready;
    if (!full) throw new Error(attempt.why);
    const found = full.messages?.[index];
    if (found && found.id === message.id && found.at === message.at && found.sender === message.sender) return found.body;
  }
  const read = message.id ? await ask(place(doc.id, message.id)) : null;
  const whole = read?.messages?.find((x) => x.id === message.id)?.body;
  if (whole === undefined) throw new Error("Unit owner did not give it.");
  return whole;
}
