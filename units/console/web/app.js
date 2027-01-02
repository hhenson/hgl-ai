import { listen } from "./live.js";
import * as chats from "./chat.js";
import { desk } from "./drafts.js";
import * as threads from "./find.js";
import * as model from "./model.js";
import { change, holding, pace, released } from "./smooth.js";
import { canSignIn, onSession, onSignOut, send, signedIn, touch } from "./session.js";
import { tapping } from "./tap.js";

/** An element. Text goes in as text, so a document's content is never read as HTML. */
function h(tag, attributes, ...children) {
  const e = document.createElement(tag);
  for (const [name, value] of Object.entries(attributes ?? {})) {
    if (value !== null && value !== undefined && value !== false) e.setAttribute(name, value);
  }
  e.append(...children.flat(Infinity).filter((c) => c !== null && c !== undefined && c !== ""));
  return e;
}

const BAR = document.createElement("template");
BAR.innerHTML = `<svg class="bar" viewBox="0 0 100 10" preserveAspectRatio="none" aria-hidden="true"><rect class="all" y="2" width="100" height="6"/><rect class="used" y="2" height="6"/><rect class="pace" width="1" height="10"/></svg>`;

/** A bar of `used` percent, with a mark at `pace`. The page's policy allows no inline style. */
function bar(used, pace, full) {
  const e = BAR.content.firstElementChild.cloneNode(true);
  if (full) e.classList.add("full");
  e.querySelector(".used").setAttribute("width", Math.min(100, used));
  if (pace === null) e.querySelector(".pace").remove();
  else e.querySelector(".pace").setAttribute("x", Math.min(99, pace));
  return e;
}

const state = { docs: {}, firsts: null, mains: null, status: null, offset: 0, lost: null, timeline: null, turns: null, past: null, words: "", box: "", thread: null, aim: null, next: null, sought: "", listAt: 0 };
const now = () => Date.now() + state.offset;
const { list, some } = model;
const timed = (ms, from) => model.clock(ms, from, state.status?.weekday_days ?? 6);
const clock = (stamp) => timed(typeof stamp === "number" ? stamp : model.time(stamp), now());

// ---- The connection -------------------------------------------------------------------

function receive(update) {
  const away = !state.status || state.status.lost || state.lost;
  if (update.all) [state.docs, state.firsts, state.mains, state.past] = [{}, null, null, null];
  state.offset = model.time(update.now) - Date.now();
  state.lost = null;
  if (update.status) state.status = update.status;
  if (update.first_tests) state.firsts = update.first_tests;
  if (update.main_tests) state.mains = update.main_tests;
  for (const [name, doc] of Object.entries(update.docs ?? {})) {
    if (doc === null) delete state.docs[name];
    else state.docs[name] = doc;
  }
  chat.settle();
  // The hub is back, or the page is new: what was not recorded goes out again.
  if (away && !state.status?.lost) chat.run();
  drawing.soon();
}

function tick() {
  checkStream();
  // The times count on. A change that waits for its turn brings them along.
  if (!drawing.waits()) draw();
}

function alerts() {
  const at = (ms) => timed(ms, Date.now());
  const { status, lost } = state;
  const out = [];
  if (lost) out.push(`Lost the console at ${at(lost)}. This is what it showed then. Trying again.`);
  if (status?.lost) {
    const since = at(model.time(status.lost) - state.offset);
    out.push(`The console has lost the hub since ${since}. This is what the hub said then.`);
  }
  if (!status?.lost) {
    const wrong = Object.entries(status?.sources ?? {}).filter(([, why]) => why && why !== "not read yet");
    // One for each unit: they fail together, as before the hub gives the right.
    const [signs, others] = [wrong.filter(([of]) => of.endsWith(".alive.")), wrong.filter(([of]) => !of.endsWith(".alive."))];
    for (const [of, why] of others) out.push(`Cannot read ${of}: ${why}`);
    if (signs.length) out.push(`Cannot read whether these run: ${signs.map(([of]) => of.split(".")[1]).join(", ")}. ${signs[0][1]}`);
  }
  if (status?.refused.length) {
    out.push(`Not shown, as they are not what their contract says: ${status.refused.join(", ")}`);
  }
  return out;
}

const reading = () =>
  !state.status || Object.values(state.status.sources).some((why) => why === "not read yet");

// ---- The views ------------------------------------------------------------------------

const a = (url, ...text) => (url ? h("a", { href: url, target: "_blank", rel: "noreferrer" }, ...text) : h("span", null, ...text));
const MARKS = { work: "work", good: "good", warn: "warn", bad: "bad" };
const badge = (mark, text) => h("span", { class: `badge ${MARKS[mark] ?? ""}` }, text);
const cell = (label, attributes, ...children) => h("td", { "data-label": label, ...attributes }, ...children);
const table = (heads, rows, kind) =>
  h("div", { class: "card" }, h("table", { class: kind },
    h("thead", null, h("tr", null, heads.map((t) => h("th", { scope: "col" }, t)))),
    h("tbody", null, rows)));

/** Where a time counts in a column: it stays in its line. */
const LEAST = "< 1 min";

/** Its text gives way to a new one with a short transition. */
const figure = (tag, ...text) => h(tag, { class: "figure" }, ...text);

const workerCost = (c) => (c ? h("small", null, [c.money, c.tokens].filter(Boolean).join(", ")) : null);

const workers = (row) =>
  row.workers.map((w) => h("div", null, w.who,
    h("small", null, [w.does, w.host && `on ${w.host}`].filter(Boolean).join(", ")),
    workerCost(w.cost)));

/** Text with what stands in backticks set as code. */
const prose = (says) => says.split("`").map((t, i, all) => (i % 2 && i < all.length - 1 ? h("code", null, t) : t));

/** Text of several lines, with blocks of code. */
const rich = (says, inline = prose) => says.split(/^```.*\n?/m).map((t, i) => (!t.trim() ? null : i % 2 ? h("pre", null, t.trimEnd()) : h("p", null, inline(t.trim()))));

/** The page's own address, without what is after the `#`. */
const here = () => location.href.split("#")[0];
/** A link to a record: on this page where it is shown here. Text alone where no address is known. */
function recordLink(to, says) {
  const place = chats.inside(to, state.docs, here());
  return place ? h("a", { href: place }, says) : a(threads.record(to, state.status), says);
}
/** A text of the chat: as `prose`, with its links as links. */
const linked = (says) => says.split("`").map((t, i, all) => (i % 2 && i < all.length - 1 ? h("code", null, t)
  : chats.pieces(t).map((p) => (p.to ? recordLink(p.to, p.text) : p.text))));

/** What is open stays so when the page is drawn again. */
const unfolded = new Set();
const fold = (key, label, ...inside) =>
  h("details", { "data-key": key, open: unfolded.has(key) ? "" : null }, h("summary", null, label), ...inside);
document.addEventListener("toggle", (e) => {
  const key = e.target.dataset?.key;
  if (key) unfolded[e.target.open ? "add" : "delete"](key);
  if (key?.startsWith("thread ") && threads.missing(ownDoc(key.slice(7)))) drawing.soon();
}, true);

/** The parts of the way, those behind the task and the one it is on marked. */
const way = (row) =>
  h("span", { class: "way", role: "img", "aria-label": row.part === null ? "Its place on the way is not stated" : `Part ${row.part + 1} of ${model.WAY.length}: ${model.WAY[row.part]}` },
    model.WAY.map((_, i) => h("i", { class: row.part === null || i > row.part ? null : i < row.part ? "done" : "on" })));

/** What a person does about a task, or where to look for a missing reason. */
const asksFor = (row) => [
  row.act ? h("small", null, row.act) : null,
  row.blocked && !row.detail ? h("small", null, "Why is not stated here", row.issue ? [", see ", a(row.issue, "its issue")] : "") : null,
];

/** What the task waits for, in one line from its `wait.v1` record. */
function waitLine(w) {
  if (!w) return null;
  if (w.missing) return h("small", { class: "wait warn", title: w.says }, w.says);
  const ago = w.since ? model.ago(w.since, now(), LEAST) : "";
  const since = w.since ? `since ${clock(w.since)}${ago ? ` (${ago})` : ""}` : "";
  const until = w.until ? `${w.then === "retry" ? "looks again" : "alarm due"} ${clock(w.until)}` : "";
  const text = [w.says, w.owes, since, until].filter(Boolean).join(" · ");
  const full = w.way ? `${text} · ${w.way}` : text;
  return h("small", { class: w.late ? "wait warn" : "wait", title: full },
    w.late ? "▲ " : "", text, w.way ? [" · ", h("code", null, w.way)] : null);
}

const taskRow = (row) =>
  h("li", { class: [row.person && "person", row.late && "overdue"].filter(Boolean).join(" ") || null, "data-row": row.key },
    h("div", null, h("a", { href: `#task/${row.key}` }, prose(row.title)), " ", h("small", null, row.area || row.repo)),
    h("div", null, way(row),
      figure("b", row.person ? "● " : "", row.step, row.says),
      waitLine(row.wait),
      asksFor(row),
      row.detail ? h("small", { title: row.detail }, row.detail) : null),
    h("span", { title: clock(row.since) },
      row.late ? "▲ " : "", model.ago(row.since, now(), LEAST),
      row.usual ? h("small", null, row.late ? `late, usually ${row.usual}` : `usually ${row.usual}`) : null,
      row.turns.length ? h("small", { title: clock(row.turns[0].since) }, `this turn ${row.turns[0].says}${row.turns[0].most ? `, limit set for its model ${row.turns[0].most}` : ""}`) : null));

const activeList = (rows, kind) =>
  rows.length
    ? h("ol", { class: `card list tasks ${kind}` },
      h("li", { class: "heads", "aria-hidden": "true" }, h("span"), h("span", { class: "way" }, model.WAY.map((w) => h("span", null, w))), h("span", null, "so far")),
      rows.map(taskRow))
    : h("p", { class: "empty card" }, "No task is in work.");

/** No document says yet what a landing changed for its reader (hgl-ai#3881). */
const landedNote = () => h("p", { class: "quiet" }, h("small", null, "Each line is the title of its issue. “Fixed” stands before a fault that is mended, where its title has a priority."));

const landedList = (day, most = Infinity) =>
  // It has columns: a row more in one project can move the others across.
  h("div", { class: "card landed", "data-still": "" }, day.projects.map((p) =>
    h("div", { "data-row": p.repo }, h("h3", null, p.repo, " ", h("small", null, String(p.rows.length))),
      h("ul", null, p.rows.slice(0, most).map((r) => h("li", { title: `${r.name}, ${clock(r.since)}`, "data-row": r.name },
        a(r.pr?.url ?? r.issue, prose(r.title)),
        r.cost ? [" ", h("small", { class: "quiet", title: r.cost.money && r.cost.tokens ? r.cost.tokens : null }, r.cost.says)] : null)),
        p.rows.length > most ? h("li", null, h("a", { href: "#landed" }, `${p.rows.length - most} more`)) : null))));

const queued = (r) => [r.area || r.repo, r.priority && "priority", r.waits && r.step.toLowerCase()].filter(Boolean).join(", ");

const links = (rows) => rows.map((r) => h("div", { "data-row": r.key }, h("a", { href: `#task/${r.key}` }, prose(r.title))));

/** What the landings of the day were about, the parts with the most of them first. */
function landedSays(day, most = 5) {
  const all = model.about(day.rows);
  const rest = all.slice(most).reduce((n, [, m]) => n + m, 0);
  const parts = all.slice(0, most).map(([what, n]) => `${what} (${n})`);
  return `${some(day.rows.length, "change")} landed ${day.day}: ${list(rest ? [...parts, `${rest} more`] : parts)}.`;
}

/** The status, from the documents alone: what moves, what waits, what is next, and you. */
function statusView(tasks, day, open, proposed) {
  const { active, queue } = tasks;
  const calls = model.forPerson(state.docs, active, open, proposed);
  const { signIns, tasks: persons } = calls;
  const { total, reasons } = model.statusWaits(tasks);
  const working = active.filter((r) => !r.person && !r.waits).length;
  const runs = model.runs(state.docs, state.status).filter((r) => r.live).length;
  const silent = model.services(state.docs, now()).filter((s) => s.silent);
  const fact = (name, ...value) => [h("dt", null, name), h("dd", null, value)];
  return h("section", { id: "status" },
    h("h2", null, working ? "Work is moving. " : "No task is being worked on. ",
      model.calls(calls)),
    h("dl", null,
      fact("Moving", `${some(working, "task")} in work, ${some(runs, "build or test run", "builds and test runs")} going. `, day ? landedSays(day) : "Nothing has landed lately."),
      total ? fact("Waiting", `${some(total, "task")}: ${list(reasons.map(([what, n]) => `${n} ${what}`))}.`) : null,
      fact("Next", queue.length ? [links(queue.slice(0, 1)), queue.length > 1 ? `Then ${queue.length - 1} more in the queue.` : ""] : "The queue is empty."),
      open.length ? fact("You", `${some(open.length, "question")}. `,
        open.some((q) => q.holds) ? `${some(open.filter((q) => q.holds).length, "of them holds", "of them hold")} up a task. ` : "",
        // Last, so that nothing stands behind a time that counts.
        `The oldest was asked ${model.when(open.map((q) => q.since).sort()[0], now())}.`) : null,
      proposed.length ? fact("Proposals", `${some(proposed.length, "waits", "wait")} for your tap. The oldest came ${model.when(proposed[0].since, now())}.`) : null,
      signIns.length ? fact("Sign-in", signIns.map((s) => h("div", { "data-row": s.name }, `${s.act}.`))) : null,
      persons.length ? fact("For a person", persons.slice(0, 3).map((r) => h("div", { "data-row": r.key }, h("a", { href: `#task/${r.key}` }, prose(r.title)), " ", h("small", null, r.act))), persons.length > 3 ? `And ${persons.length - 3} more.` : "") : null,
      silent.length ? fact("Silent", h("a", { href: "#health" }, some(silent.length, "service")), ": ",
        list([...silent.slice(0, 3).map((s) => `${s.unit} on ${s.host} since ${clock(s.silent)}`), ...(silent.length > 3 ? [`${silent.length - 3} more`] : [])]), ".") : null));
}

/** What the reader has chosen and written, and what became of their last tries. It outlives a
 *  sign-in of the same user in this tab, and ends with a sign-out or another user. */
const mine = desk(() => sessionStorage);
const { drafts, drafted, tries } = mine;

const pick = (q, value, ...says) => {
  const id = `${value} ${q.id}`.replaceAll(" ", "-");
  return h("label", { for: id }, h("input", { type: "radio", id, name: q.id, value, "data-draft": q.id, "data-field": "choice", checked: drafts[q.id]?.choice === value ? "" : null }), " ", ...says);
};

/** Its text is a property and not in the markup, so writing does not draw the page again. */
function field(q, name, label) {
  const box = h("textarea", { id: `${name}-${q.id}`, rows: "2", "data-draft": q.id, "data-field": name });
  box.value = drafts[q.id]?.[name] ?? "";
  return h("label", { class: "field" }, label, box);
}

const LEFT = "You are no longer signed in. What you wrote is kept in this tab.";

/** The end of an open question's card: the button, or how it is answered without one. */
function answering(q) {
  const { busy, why } = tries.get(q.id) ?? {};
  const failed = why ? h("p", { class: "failed", role: "alert" }, "▲ ", why) : null;
  if (!signedIn()) {
    return h("div", { class: "answer quiet" }, failed, canSignIn() ? [h("a", { href: "signin" }, "Sign in"), " to answer it here."]
      : h("small", null, "This page cannot take an answer: no sign-in is set up. Give it to the operator with the question's name, ", h("code", null, q.id), "."));
  }
  const { choice } = drafts[q.id] ?? {};
  const { says } = model.reply(q, drafts[q.id]);
  return h("div", { class: "answer" },
    choice === "other" ? field(q, "text", "Your answer") : choice ? field(q, "note", "A note with it, if you like") : null,
    h("button", { type: "button", id: `send-${q.id}`, "data-send": q.id, disabled: busy ? "" : null }, busy ? "Sending…" : says ? `Send: ${says}` : "Send"),
    " ", h("small", null, "It cannot be taken back."), failed);
}

async function reply(id) {
  const q = model.questions(state.docs, state.status).open.find((x) => x.id === id);
  if (!q || tries.get(id)?.busy) return;
  const { send: said, why } = model.reply(q, drafts[id]);
  const tried = mine.begin(id);
  const ended = (what, e) => { tried.ended(what, e); draw(true); };
  if (why) return ended({ why });
  const out = { why: LEFT };
  if (!signedIn()) return ended(out);
  ended({ busy: true });
  try {
    const { error } = await send(`api/threads/${id}/answer`, said);
    if (!tried.holds()) return;
    // Taken and not recorded yet: it can still be refused, so what was written stays.
    if (error) return ended({ why: error });
    // The button stays off until the question's own record says that it is answered.
    drafted(id);
    state.answered = { id, asks: q.asks };
    draw(true);
  } catch (e) {
    if (e.status === 401) ended(out);
    else if (e.status) ended({ why: e.message }, e);
    else ended({ why: `The console did not reply, so it is not known whether your answer was recorded (${e.message}). If this card stays open, send it again.` });
  }
}

/** One question as a card. A signed-in reader answers an open one on it. `alone`: its thread
 *  stands below it. */
function questionCard(q, alone = false, searching = false) {
  const expanded = unfolded.has("thread " + q.id);
  const outcome = ownDoc(q.id)?.messages?.some((m) => m.outcome);
  const words = !alone && (expanded || (outcome && !searching)) ? loadWords(q.id) : null;
  const asks = q.open && signedIn();
  const says = (o) => [h("b", null, `${o.label}. `, prose(o.line)), o.best ? h("small", null, " ✓ recommended") : null,
    o.consequence ? h("span", { class: "more" }, prose(o.consequence)) : null,
    o.best && q.reason ? h("span", { class: "more quiet" }, "Why: ", prose(q.reason)) : null];
  const tags = [q.priority && q.priority.toUpperCase(), `by ${q.seat}`, `asked ${model.when(q.since, now())}`].filter(Boolean).join(", ");
  return h("article", { class: `card ask${q.open ? " open" : ""}`, "data-row": q.id },
    h("p", { class: "tags" }, q.open ? h("b", null, "● Question for you") : null, " ", h("small", null, tags)),
    q.holds ? h("p", { class: "tags" }, h("b", null, "▲ A task waits for the answer")) : null,
    h("h3", null, prose(q.asks)),
    q.about ? h("p", { class: "quiet" }, "About ", q.about.key ? h("a", { href: `#task/${q.about.key}` }, prose(q.about.says)) : a(q.about.url, prose(q.about.says))) : null,
    rich(q.context),
    q.example ? [h("p", { class: "quiet" }, "For example"), h("div", { class: "example" }, rich(q.example))] : null,
    q.options.length ? h("ul", { class: "options" }, q.options.map((o) =>
      h("li", { class: o.best ? "best" : null }, asks ? pick(q, `option ${o.label}`, says(o)) : says(o)))) : null,
    asks ? h("ul", { class: "options" }, q.options.length ? h("li", null, pick(q, "reject", "None of these")) : null, h("li", null, pick(q, "other", "Something else"))) : null,
    q.answer ? h("p", null, h("b", null, "Your answer: "), prose(q.answer)) : null,
    q.became.length ? h("ol", { class: "became" }, q.became.map((b) => h("li", { class: b.bad ? "bad" : null }, b.bad ? "▲ " : "", prose(b.says), b.at === null ? "" : h("small", null, ` ${clock(b.at)}`)))) : null,
    !expanded ? words : null,
    q.ended ? h("p", null, h("b", null, q.ended)) : null,
    q.messages.length && !alone ? fold(`thread ${q.id}`, `The thread, ${some(q.messages.length + q.older, "message")}`,
      q.older ? h("p", null, threadLink(q.id, null, `${q.older} older, in the whole thread`)) : null,
      words ? (expanded ? words : null) : h("ol", { class: "thread" }, q.messages.map((m) => h("li", { class: m.who === "You" ? "you" : null }, h("small", null, `${m.who}, ${clock(m.at)}`), rich(m.says))))) : null,
    q.open ? answering(q) : null);
}

const cards = () => model.proposals(state.docs, state.status, now());
const taps = tapping({
  send, touch, signedIn, now, draw: () => draw(true),
  find: (row) => cards().all.find((p) => p.row === row),
});

const factView = (f) => [h("dt", null, f.name),
  h("dd", null, f.line ? lineView(f.line) : f.long ? h("div", { class: "long", tabindex: "0" }, rich(f.says)) : f.block ? h("pre", null, f.says)
    : f.code ? h("code", null, f.says) : f.url ? a(f.url, f.says) : prose(f.says))];

/** The end of a proposal's card: its buttons, or how one gets them. */
function deciding(p, { busy, off, why }) {
  const failed = why ? h("p", { class: "failed", role: "alert" }, "▲ ", why) : null;
  const waits = p.state === "waiting";
  if (!waits && !p.back) return failed;
  if (!signedIn()) {
    return h("div", { class: "answer quiet" }, failed, !waits ? null : canSignIn() ? [h("a", { href: "signin" }, "Sign in"), " to decide it here."]
      : h("small", null, "This page cannot take a tap: no sign-in is set up."));
  }
  const face = taps.face(p);
  const press = (what, kind, label) => h("button", { type: "button", class: kind, "data-tap": what, "data-card": p.row, "data-face": face, "aria-label": `${label}: ${p.sentence}`, disabled: off ? "" : null }, label);
  return h("div", { class: "answer" },
    h("div", { class: "press" }, waits ? [press("accept", null, busy || "Do it"), press("decline", "plain", "Leave it")] : press("back", "plain", busy || "Take it back")),
    p.touch ? h("small", null, "It changes what the deputy may do, so you touch your passkey again first.") : null, failed);
}

/** What the deputy proposed or did, as a card. A signed-in reader decides one that waits. `row`:
 *  the mark of its row. In a thread the row is the item of the list, which the card is in. */
function proposalCard(p, row = { "data-row": p.row }) {
  const waits = p.state === "waiting";
  // Also without a sign-in: a card that changes under the reader says so.
  taps.face(p);
  const tap = taps.of(p);
  const head = waits ? "● Proposal for you" : p.by === "table" && p.state === "done" ? "Done by the deputy itself" : p.deputy ? "Proposal of the deputy" : "Your change";
  const tags = [p.act, waits && p.deputy && "by the deputy", `${p.deputy ? "proposed" : "asked"} ${model.when(p.since, now())}`].filter(Boolean).join(", ");
  return h("article", { class: `card ask${waits ? " open" : ""}`, ...row, "data-whole": "" },
    h("p", { class: "tags" }, h("b", null, head), " ", h("small", null, tags)),
    h("h3", null, prose(p.sentence)),
    p.facts.length ? h("dl", { class: "shows" }, p.facts.map(factView)) : null,
    tap.changed.length ? h("div", { class: "failed", role: "alert" }, h("b", null, "▲ It has changed since you first saw it"), h("ul", null, tap.changed.map((x) => h("li", null, x)))) : null,
    p.state === "doing" ? h("p", null, h("b", null, tap.at ? `Still under way since your tap, ${clock(tap.at)}` : `Still under way, proposed ${clock(p.at)}`)) : null,
    p.became ? h("p", { class: p.became.bad ? "bad" : null }, h("b", null, p.became.says), p.by === "tap" ? " after your tap" : "", " ", h("small", null, clock(p.became.at)),
      p.became.did ? [". ", a(p.became.did.url, prose(p.became.did.says))] : null) : null,
    (waits || p.back) && tap.off && !tap.busy ? h("p", { role: "status" }, "✓ Your tap is recorded.", waits ? "" : " What comes of it is on a card of its own.") : null,
    p.needsWords ? loadWords(p.thread) : deciding(p, tap));
}

/** An answered card leaves the first screen, so that says where it went. */
const answeredNote = () =>
  state.answered ? h("p", { class: "quiet", role: "status" }, "✓ Your answer is recorded: ", prose(state.answered.asks), " ", h("a", { href: "#questions" }, "What comes of it")) : null;

function questionsView() {
  const { open, over } = model.questions(state.docs, state.status);
  const { left, failed } = bodies.search(state.words.trim() ? over : [], state.status.question_reads ?? 4);
  const progress = left ? h("p", { class: failed.length ? "failed" : "quiet", role: "status" },
    "Partial results. ", left > failed.length ? "Reading the remaining threads… " : "",
    failed.length ? [some(failed.length, "thread"), " could not be read. ",
      h("button", { type: "button", "data-retry-search": "" }, "Try again")] : null) : null;
  const shown = model.found(over, state.words);
  return [
    h("section", { class: "cards" }, h("h2", null, "Open questions ", h("small", null, open.length ? `${open.length}, those that hold up a task first` : "")),
      open.length ? open.map((q) => questionCard(q)) : h("p", { class: "empty card" }, "No question waits for you.")),
    h("section", { class: "cards" }, h("h2", null, "Answered and closed ", h("small", null, String(over.length))),
      over.length ? h("input", { id: "words", type: "search", placeholder: "Find by words", "aria-label": "Find by words", value: state.words }) : null,
      progress,
      shown.length ? shown.map((q) => questionCard(q, false, Boolean(progress))) : progress ? null : h("p", { class: "empty card" }, over.length ? "None has these words." : "None yet.")),
  ];
}

// ---- How you work

const RULES = "doc.rules.rules";
/** The draft of a line that is not there yet. A line's own draft is `way-` and its id. */
const NEW = "new-way";
const draftOf = (id) => (id ? `way-${id}` : NEW);

/** The earlier versions are read again when the lines change. What was read stays until then. */
async function readPast() {
  const of = JSON.stringify([state.status?.archive, state.docs[RULES]?.ways ?? {}]);
  const held = state.past;
  if (held?.of === of && !(held.why && Date.now() > held.again)) return;
  const wanted = { ...held, of, again: Infinity };
  state.past = wanted;
  try {
    const answer = await fetch("api/ways");
    const body = await answer.json();
    if (!answer.ok) throw new Error(body.why);
    Object.assign(wanted, { lines: body.lines, why: null });
  } catch (e) {
    Object.assign(wanted, { why: String(e.message ?? e), again: Date.now() + 5_000 });
  }
  draw();
}

/** Ask for one change of a line. `shown`: the line as it stood on the page; null for none. */
async function changeWay(id, shown, line, key = draftOf(id)) {
  const tried = mine.begin(key);
  const ended = (what, e) => { tried.ended(what, e); draw(true); };
  if (!signedIn()) return ended({ why: LEFT });
  ended({ busy: true });
  try {
    const { error } = await send(`api/ways/${encodeURIComponent(id)}`, { shown, line });
    if (!tried.holds()) return;
    // Unit owner has it and can still refuse it, so what was written stays.
    if (error) return ended({ why: error });
    drafted(key);
    ended({ taken: true });
  } catch (e) {
    if (e.status === 401) ended({ why: LEFT });
    else if (e.status) ended({ why: e.message }, e);
    else ended({ why: `The console did not reply, so it is not known whether your change was made (${e.message}). If the line stays as it was, try again.` });
  }
}

/** Send what is written, or say why not, against the line that stands in the rules now. */
function sendWay(id) {
  const key = draftOf(id);
  const now = state.docs[RULES]?.ways ?? {};
  // A line's card can be held while the reader writes, and a new line has no card yet.
  const stands = now[id || drafts[key].id] ?? null;
  const { line, taken, keep, why } = model.sending(drafts[key], stands, Object.keys(now).length >= model.MOST_WAYS);
  if (line) return changeWay(id || drafts[key].id, stands, line, key);
  if (taken) drafted(key);
  else if (keep) drafted(key, keep);
  tries.set(key, taken ? { taken } : { why });
  draw(true);
}

/** A tap on one of the page's buttons. What the card showed is what the change is made of. */
function wayTap(button) {
  const { way: what, line } = button.dataset;
  const card = button.closest("[data-shown]");
  const { id } = card.dataset;
  const shown = JSON.parse(card.dataset.shown);
  const key = draftOf(id);
  if (tries.get(key)?.busy) return;
  if (what === "send") return sendWay(id);
  if (what === "out") return changeWay(id, shown, null);
  if (what === "back") return changeWay(id, shown, JSON.parse(line));
  tries.delete(key);
  if (what === "cancel") drafted(key);
  else if (id) drafted(key, { text: shown.text, roles: shown.roles, shown });
  // Its id is chosen once, so that a second try adds no second line.
  else drafted(key, { text: "", roles: [], shown: null, id: `w-${[...crypto.getRandomValues(new Uint8Array(6))].map((b) => b.toString(16).padStart(2, "0")).join("")}` });
  draw(true);
  document.getElementById(`text-${key}`)?.focus();
}

const wayButton = (id, what, label, { busy, off = false, main = false, of = "", line = null } = {}) =>
  h("button", { type: "button", class: main ? null : "plain", id: `${what}-${draftOf(id)}${line ? `-${of}` : ""}`, "data-way": what, "data-line": line && JSON.stringify(line), "data-busy": busy ? "" : null, disabled: busy || off ? "" : null }, label);

/** What is written of a line, and whom it is for. */
function wayForm(id, busy) {
  const key = draftOf(id);
  const { roles } = drafts[key];
  return [
    field({ id: key }, "text", `The line, at most ${model.MOST_CHARS} characters`),
    h("fieldset", { class: "whom" }, h("legend", null, "It is for"), model.FOR.map((role) =>
      h("label", { for: `${role}-${key}` }, h("input", { type: "checkbox", id: `${role}-${key}`, "data-draft": key, "data-role": role, checked: roles.includes(role) ? "" : null }), model.forWhom(role)))),
    wayButton(id, "send", busy ? "Sending…" : "Send", { busy, main: true }), " ", wayButton(id, "cancel", "Leave it", { busy }),
  ];
}

/** The end of a line's card: its buttons or its form, and what became of the last tap. */
function wayEnd(id, ...buttons) {
  const key = draftOf(id);
  const { busy, why, taken } = tries.get(key) ?? {};
  return h("div", { class: "answer" },
    signedIn() ? (drafts[key] ? wayForm(id, busy) : buttons) : null,
    why ? h("p", { class: "failed", role: "alert" }, "▲ ", why) : null,
    taken ? h("p", { class: "taken", role: "status", "data-free": "" }, "✓ Taken. It holds from each role's next turn.") : null);
}

const wayFacts = ({ roles, thread, at }) => h("p", { class: "quiet" }, `For ${list(roles)}. `,
  thread ? ["Said in ", h("a", { href: threads.address(thread.id) }, prose(thread.title || thread.id)), thread.title ? h("small", null, ` ${thread.id}`) : "", at === null ? "" : `, ${clock(at)}`, "."]
    : `The thread is not stated${at === null ? "" : `, said ${clock(at)}`}.`);

/** A line, on its own card and on the card of a proposal to change it. */
const lineView = ({ text, ...facts }) => [h("h3", null, prose(text)), wayFacts(facts)];

const MASKED_WAY = "This line's id is masked on this page, so it cannot be changed here. Give any change to the operator.";

/** The earlier versions of a line. Each can be put back with a tap, unless `off` or `masked`. */
const versions = (id, all, busy, off = false, masked = false) => h("ol", { class: "versions" }, all.map((v, i) =>
  h("li", null, h("b", null, prose(v.text)), wayFacts(v), v.from === null ? null : h("small", null, `Held from ${clock(v.from)}`),
    signedIn() && !v.same && !masked ? h("div", { class: "answer" }, wayButton(id, "back", "Put it back", { busy, off, line: v.line, of: i })) : null)));

const shownAs = (id, line) => ({ "data-id": id, "data-shown": JSON.stringify(line) });

function wayCard({ id, masked, line, earlier, ...says }) {
  const { busy } = tries.get(draftOf(id)) ?? {};
  return h("li", { class: "card ask", "data-row": id, ...shownAs(id, line) },
    lineView(says),
    masked
      ? (signedIn() ? h("p", { class: "quiet" }, MASKED_WAY) : null)
      : wayEnd(id, wayButton(id, "edit", "Correct it", { busy }), " ", wayButton(id, "out", "Take it out", { busy })),
    earlier.length ? fold(`way ${id}`, some(earlier.length, "earlier version"), versions(id, earlier, busy, false, masked)) : null);
}

function goneCard({ id, masked, out, earlier }, full) {
  const { busy } = tries.get(draftOf(id)) ?? {};
  return h("li", { class: "card ask", "data-row": id, ...shownAs(id, null) },
    h("p", null, h("small", null, out === null ? "Taken out" : `Taken out ${clock(out)}`)),
    earlier.length ? versions(id, earlier, busy, full, masked) : null,
    masked ? (signedIn() ? h("p", { class: "quiet" }, MASKED_WAY) : null) : wayEnd(id));
}

function waysView() {
  readPast();
  const { status, past } = state;
  const wrong = status.sources[RULES] || (status.refused.includes(RULES) && "they are not what their contract says");
  if (wrong) return [h("section", { class: "cards" }, h("h2", null, "How you work"), h("p", { class: "empty card" }, `The lines cannot be shown: ${wrong}`))];
  const keep = [...(signedIn() ? Object.keys(drafts) : []), ...tries.keys()]
    .filter((k) => k.startsWith("way-") && k.length > 4).map((k) => k.slice(4));
  const { lines, gone, full } = model.ways(state.docs, past?.lines, keep);
  const cap = full ? `All ${model.MOST_WAYS} lines are in use. Take one out before you add another or put one back.` : `${lines.length} of at most ${model.MOST_WAYS} lines are in use.`;
  // A line moves between the two lists with its form, so neither changes while a row is held.
  return [
    h("div", { "data-still": "" },
      h("section", { class: "cards", "data-part": "lines" }, h("h2", null, "How you work ", h("small", null, String(lines.length))),
        h("p", { class: "quiet" }, "Each line goes whole into every turn of the roles that it is for. A change is one tap. It holds from each role's next turn, and you can take it back here."),
        signedIn() ? null : h("p", { class: "quiet" }, canSignIn() ? [h("a", { href: "signin" }, "Sign in"), " to change a line."] : "This page cannot take a change: no sign-in is set up."),
        lines.length ? h("ul", { class: "ways" }, lines.map(wayCard)) : h("p", { class: "empty card" }, "There is no line yet.")),
      h("section", { class: "cards", "data-part": "new", ...shownAs("", null) }, h("h2", null, "Add a line"), h("p", { class: full ? null : "quiet" }, full ? "▲ " : "", cap),
        wayEnd("", wayButton("", "new", "Add a line", { off: full, main: true }))),
      gone.length ? h("section", { class: "cards", "data-part": "gone" }, h("h2", null, "Taken out ", h("small", null, String(gone.length))),
        h("ul", { class: "ways" }, gone.map((g) => goneCard(g, full)))) : null,
      past?.why ? h("p", { class: "empty card" }, `The earlier versions cannot be read: ${past.why}`) : past?.lines ? null : h("p", { class: "quiet" }, "Reading the earlier versions…")),
  ];
}

// ---- The deputy

/** How many days of its turns, and of what was counted, stand open. */
const DAYS = 14;

const powerRow = (r) =>
  h("tr", { "data-row": r.act },
    cell("", null, r.says),
    cell("when you asked for it", null, r.asked),
    cell("by itself", null, r.alone, r.note ? h("small", null, r.note) : null),
    cell("last cards", null, r.cards, r.ready ? h("small", { class: "ready" }, "✓ Enough to let it do this by itself") : null));

/** A day of the hub, which is one in UTC. */
const dayName = (day) => new Date(`${day}T00:00:00Z`).toLocaleDateString([], { timeZone: "UTC", weekday: "short", day: "numeric", month: "short", year: "numeric" });

const dayRow = (d) =>
  h("tr", { "data-row": d.day },
    cell("", { class: "nowrap", title: d.day }, dayName(d.day)),
    cell("for your messages", null, String(d.said)),
    cell("for events", null, String(d.woken)),
    cell("for other things", null, String(d.other)),
    cell("turns in all", null, String(d.turns)),
    cell("cost", null, d.cost.says, d.cost.tokens ? h("small", null, d.cost.tokens) : null));

const dayTable = (days) => table(["Day", "For your messages", "For events", "For other things", "Turns in all", "Cost"], days.map(dayRow), "turns");

/** How the table is changed, where it can be, and what makes a row have enough. */
const changing = ({ acts, there, asks }) => {
  const ready = acts.find((r) => r.ready);
  return h("p", { class: "quiet" },
    asks ? "To change a row, or to take a change back, ask the deputy for it and tap the card that comes. That tap needs a new touch of your passkey."
      : `${there ? "The deputy cannot propose a change of this table: it may never change a rule when you ask for it." : "The rules have no deputy, so none can propose a change of this table."} The operator can change it by command.`,
    ready ? ` A row has enough when you took each of its last ${ready.sample} cards unchanged, none was undone within a week, and what came of each is known.` : "");
};

/** What one wake is, which the rows count and the notes are for. */
const wakeSays = ({ gather, there }) => h("p", { class: "quiet" },
  gather ? `Events of one subject within ${gather} min are one wake of a row.` : "Each event is a wake of its own.",
  " Each row that an event matches counts it, but one note at most tells of it: one that already gathers its subject, or else that of the first row here with a note left for the day. A row counts on without a note.",
  there ? "" : " The rules have no deputy, so no note is sent and no event waits.");

const countRow = (day) => (r) =>
  h("tr", { "data-row": r.key },
    cell("", { class: "nowrap", title: day }, dayName(day)),
    cell("", null, h("code", null, r.event), r.when ? ` where ${r.when}` : "", r.note ? h("small", null, r.note) : null),
    cell("stage", null, h("code", null, r.stage), r.means ? h("small", null, r.means) : null),
    cell("wakes", null, r.wakes),
    cell("events", null, r.events),
    cell("notes", null, r.notes));

const countTable = (days) => table(["Day", "Row", "Stage", "Wakes", "Events", "Notes"], days.flatMap((d) => d.rows.map(countRow(d.day))), "counts");

/** What the notifier counted, also for a row that the rules no longer have. */
function countsPart() {
  const { status } = state;
  const wrong = status.sources[model.COUNTS] || (status.refused.includes(model.COUNTS) && "they are not what their contract says");
  const days = model.counts(state.docs);
  return h("section", { "data-part": "counts" }, h("h2", null, "How often each row counted ", h("small", null, "by day in UTC")),
    wrong ? h("p", { class: "empty card" }, `The counts cannot be shown: ${wrong}`)
      : !days.length ? h("p", { class: "empty card" }, "No wake is counted yet.") : [
        h("p", { class: "quiet" }, "A wake is on the day of its first event. Events are how many the wakes gathered, notes how many were sent to the deputy. A row whose stage changed is counted as another row.",
          days.some((d) => d.rows.some((r) => r.sum)) ? " Where rows were counted together, a single row of that event and stage has at least what it shows, and one that is missing can be in the sum." : "",
          " An old day can be missing because it is no longer kept."),
        countTable(days.slice(0, DAYS)),
        days.length > DAYS ? fold("deputy counts", some(days.length - DAYS, "older day"), countTable(days.slice(DAYS))) : null]);
}

/** It has no button yet. Unit owner takes a plain `act` for a `rule` (reading what the page showed
 *  from `if_revision`, with `touched_at` for `powers`), but this page stays read-only: a card of
 *  the deputy's changes `powers`, with the touch of the passkey (tap.js). */
function deputyView() {
  const { status } = state;
  const wrong = status.sources[RULES] || (status.refused.includes(RULES) && "they are not what their contract says");
  const all = model.deputy(state.docs);
  const { acts, powers, days, wakes } = all;
  const unread = () => h("p", { class: "empty card" }, `The rules cannot be shown: ${wrong}`);
  return [
    h("section", { "data-part": "powers" }, h("h2", null, "What the deputy may do"),
      wrong ? unread() : [
        powers ? null : h("p", null, "The rules have no table of powers, so the deputy may do none of its acts."),
        table(["Act", "When you asked for it", "By itself", "Its last cards"], acts.map(powerRow), "powers"),
        changing(all)]),
    h("section", { "data-part": "turns" }, h("h2", null, "What it costs ", h("small", null, "turns of the deputy, by day in UTC")),
      days.length ? [dayTable(days.slice(0, DAYS)), days.length > DAYS ? fold("deputy days", some(days.length - DAYS, "older day"), dayTable(days.slice(DAYS))) : null]
        : h("p", { class: "empty card" }, "No turn of the deputy is counted yet.")),
    h("section", { class: "cards", "data-part": "wakes" }, h("h2", null, "What wakes it"),
      wrong ? unread() : !wakes.length ? h("p", { class: "empty card" }, "No event does.") : [
        wakeSays(all),
        h("ul", { class: "card list wakes" }, wakes.map((w) =>
          h("li", { "data-row": w.key }, h("code", null, w.event), w.when ? ` where ${w.when}` : "", h("small", null, w.does))))]),
    countsPart(),
  ];
}

// ---- Rules

const stampText = (stamp) => (stamp ? clock(stamp) || stamp : "—");

const scheduleRow = (s) =>
  h("tr", { "data-row": s.name },
    cell("", null, h("code", null, s.name)),
    cell("spec", null, s.schedule ? h("code", null, s.schedule) : h("span", { class: "quiet" }, "not stated")),
    cell("fresh for", { class: "nowrap" }, s.notAfter || "—"),
    cell("grace", { class: "nowrap" }, s.grace || "—"),
    cell("set by", null, s.by || "—", s.at ? h("small", { title: stampText(s.at) }, stampText(s.at)) : null));

const screenRow = (r) => {
  const thread = r.actThread && /^[qc]-[0-9a-f]{8}$/.test(r.actThread)
    ? h("small", null, "Thread ", threadLink(r.actThread, null, r.actThread))
    : r.actThread ? h("small", null, `Thread ${r.actThread}`) : null;
  return h("tr", { "data-row": r.id },
    cell("", null, h("code", null, r.id), r.cites ? h("small", null, `Cites ${r.cites}`) : null),
    cell("state", null, badge(r.mark, r.says), thread,
      r.shadowReason ? h("small", null, r.shadowReason) : null,
      r.retiredAt ? h("small", { title: stampText(r.retiredAt) }, `Retired ${stampText(r.retiredAt)}`) : null),
    cell("applies to", null, r.kinds.join(", ") || "—", r.roles.length ? h("small", null, `from ${r.roles.join(", ")}`) : null),
    cell("when and does", null,
      r.when ? h("div", null, prose(r.when)) : null,
      r.action ? h("small", null, h("b", null, r.action), r.does ? `: ${r.does}` : "") : null,
      r.reply ? h("small", null, `Reply: ${r.reply}`) : null,
      r.checks ? h("small", null, `Checks: ${r.checks}`) : null,
      r.escalate ? h("small", null, `Escalate: ${r.escalate}`) : null),
    cell("expires", { class: "nowrap", title: r.expires ? stampText(r.expires) : null }, stampText(r.expires)));
};

const repoRow = (r) => {
  const flags = [r.nightly && "nightly", r.triage && "triage"].filter(Boolean).join(", ");
  return h("tr", { "data-row": r.name },
    cell("", null, h("code", null, r.name)),
    cell("queue priority", { class: "nowrap" }, r.priority !== null ? `#${r.priority}` : "—"),
    cell("open PR cap", { class: "nowrap" }, r.openPrs !== null ? String(r.openPrs) : "—"),
    cell("flags", null, flags || "—"),
    cell("start labels", null, r.startLabels.length ? r.startLabels.map((l, i) => [i ? ", " : "", h("code", null, l)]) : "—"),
    cell("freeze", null, r.freeze ? [
      badge(r.freeze.active ? "warn" : "", r.freeze.active ? "Frozen" : "Freeze ended"),
      r.freeze.reason ? h("small", null, r.freeze.reason) : null,
      r.freeze.until ? h("small", { title: stampText(r.freeze.until) }, `until ${stampText(r.freeze.until)}`) : null,
      r.freeze.by ? h("small", null, `by ${r.freeze.by}`) : null,
    ] : "—"));
};

const limitRow = (l) =>
  h("tr", { "data-row": l.key },
    cell("", null, l.name),
    cell("value", { class: "nowrap" }, h("code", null, l.value)),
    cell("key", null, h("code", { class: "quiet" }, l.key)));

const triageDayRow = (d) =>
  h("tr", { "data-row": d.day },
    cell("", { class: "nowrap", title: d.day }, dayName(d.day)),
    cell("passes", null, String(d.passes)),
    cell("cost", null, d.cost.says, d.cost.tokens ? h("small", null, d.cost.tokens) : null),
    cell("per pass", null, d.perPass.says, d.perPass.tokens ? h("small", null, d.perPass.tokens) : null));

const triageTable = (days) => table(["Day", "Passes", "Cost", "Per pass"], days.map(triageDayRow), "triage-costs");

function triagePart() {
  const { status } = state;
  const { keys, seats, days, total } = model.triage(state.docs);
  const watch = keys.length ? keys : ["triage"];
  const wrong = status.sources[model.SEAT_USAGE]
    || (watch.some((k) => status.refused.includes(`${model.SEAT_USAGE}control.${k}`)) && "it is not what its contract says");
  const fact = (name, ...value) => h("div", null, h("dt", null, name), h("dd", null, value));
  const seatFacts = seats.map((s) => {
    const running = s.since ? model.ago(s.since, now(), LEAST) : "";
    const last = !running && s.lastEnded ? clock(s.lastEnded) : "";
    return fact(seats.length > 1 ? `Seat ${s.name}` : "Seat",
      h("code", null, s.name), " ", badge(s.mark, s.says),
      running ? h("small", { title: clock(s.since) }, `running for ${running}`) : null,
      s.heldReason ? h("small", null, s.heldReason) : null,
      last ? h("small", { title: last }, `last pass ${last}`) : null);
  });
  const summary = seats.length || total ? h("dl", { class: "facts" },
    seatFacts,
    total ? [
      fact("Passes", String(total.passes), h("small", null, some(days.length, "day"))),
      fact("Total cost", total.cost.says, total.cost.tokens ? h("small", null, total.cost.tokens) : null),
      fact("Per pass", total.perPass.says, total.perPass.tokens ? h("small", null, total.perPass.tokens) : null),
    ] : null) : null;
  return h("section", { "data-part": "triage" },
    h("h2", null, "What triage costs ", h("small", null, "passes by day in UTC")),
    wrong ? [
      seatFacts.length ? h("dl", { class: "facts" }, seatFacts) : null,
      h("p", { class: "empty card" }, `The triage usage cannot be shown: ${wrong}`),
    ] : [
      summary,
      days.length ? [
        triageTable(days.slice(0, DAYS)),
        days.length > DAYS ? fold("triage days", some(days.length - DAYS, "older day"), triageTable(days.slice(DAYS))) : null,
      ] : h("p", { class: "empty card" }, "No triage pass is counted yet."),
    ]);
}

function rulesView() {
  const { status } = state;
  const wrong = status.sources[RULES] || (status.refused.includes(RULES) && "they are not what their contract says");
  const unread = () => h("p", { class: "empty card" }, `The rules cannot be shown: ${wrong}`);
  const { schedules, screen, repos, limits, counts } = model.rules(state.docs, now());
  const screenSummary = [
    counts.active && `${counts.active} active`,
    counts.shadow && `${counts.shadow} shadow`,
    counts.expired && `${counts.expired} expired`,
    counts.retired && `${counts.retired} retired`,
  ].filter(Boolean).join(", ");
  return [
    h("section", { "data-part": "schedules" }, h("h2", null, "Schedules ", h("small", null, schedules.length ? String(schedules.length) : "")),
      wrong ? unread() : schedules.length
        ? table(["Schedule", "Spec", "Fresh for", "Grace", "Set by"], schedules.map(scheduleRow), "schedules")
        : h("p", { class: "empty card" }, "No schedule is configured.")),
    h("section", { "data-part": "screen" }, h("h2", null, "Screen rules ", h("small", null, screenSummary)),
      wrong ? unread() : screen.length
        ? table(["Rule", "State", "Applies to", "When and does", "Expires"], screen.map(screenRow), "screen-rules")
        : h("p", { class: "empty card" }, "No screen rule is configured.")),
    h("section", { "data-part": "repos" }, h("h2", null, "Repository limits ", h("small", null, repos.length ? String(repos.length) : "")),
      wrong ? unread() : repos.length
        ? table(["Repository", "Queue priority", "Open PR cap", "Flags", "Start labels", "Freeze"], repos.map(repoRow), "repos")
        : h("p", { class: "empty card" }, "No repository limit is configured.")),
    h("section", { "data-part": "limits" }, h("h2", null, "Fleet limits ", h("small", null, limits.length ? String(limits.length) : "")),
      wrong ? unread() : limits.length
        ? table(["Limit", "Value", "Key"], limits.map(limitRow), "limits")
        : h("p", { class: "empty card" }, "No fleet limit is configured.")),
    triagePart(),
  ];
}

const WORK_MARKS = { good: "✓ ", warn: "▲ ", bad: "✕ " };

const workersLine = (count, limit) =>
  limit !== null && limit !== undefined ? `${count} of ${some(limit, "worker")}`
    : count ? some(count, "worker") : "no worker";

const allowance = (x) => {
  const w = x.work;
  const login = x.login || (w && w.name !== x.name ? w.name : "");
  return h("li", { class: "card", "data-row": x.id },
    h("div", { class: "ends" }, h("b", null, x.name), figure("strong", x.main ? `${Math.round(x.main.used)}%` : "")),
    login ? h("small", null, login) : null,
    x.main ? [
      bar(x.main.used, x.pace, x.spent || w?.cause === "spent"),
      h("small", null, [x.main.name, x.pace !== null && `${x.pace}% would last`].filter(Boolean).join(", ")),
      h("small", null, x.main.resets ? `resets ${clock(x.main.resets)}` : "reset not stated"),
    ] : h("small", null, x.read ? "No window is stated." : "No usage reading."),
    x.others.length ? h("small", null, x.others.map((o) => `${o.name} ${Math.round(o.used)}%`).join(", ")) : null,
    w ? [
      h("small", { class: w.mark || null }, `${WORK_MARKS[w.mark] ?? ""}${w.says}${w.until ? ` until ${clock(w.until)}` : ""}`),
      w.reason ? h("small", { title: w.reason }, w.reason) : null,
    ] : null,
    x.spent && w?.cause !== "spent" ? h("small", { class: "bad" }, x.until ? `✕ Spent until ${clock(x.until)}` : "✕ Its limit is reached")
      : !x.spent && x.soon ? h("small", { class: "warn" }, `▲ Spent by ${clock(x.soon)} at this pace`) : null,
    h("small", null, workersLine(x.workers, w?.limit)));
};

function allowancesView() {
  const all = model.allowances(state.docs, now());
  return h("section", { class: "late", "data-part": "accounts" }, h("h2", null, "AI accounts ", h("small", null, "the line marks the use that lasts until the reset ", h("a", { href: "#accounts" }, "all windows"))),
    all.length ? h("ul", { class: "strip" }, all.map(allowance)) : h("p", { class: "empty card" }, "No account has been read."));
}

const LINE = document.createElement("template");
LINE.innerHTML = `<svg class="line" viewBox="0 0 100 32" preserveAspectRatio="none" role="img"><path class="grid" d="M0 1H100M0 31H100"/><path class="past"/></svg>`;

const share = (x) => `${Math.round(x)}%`;
const at = ({ at, share: x }) => `${share(x)}, ${clock(at)}`;

/** The past of one figure, 0 to 100 percent. What the pointer is on is said below it. */
function line(host, { id, name, pieces, points, most }) {
  const [from, to] = [points[0].at, points.at(-1).at];
  const e = LINE.content.firstElementChild.cloneNode(true);
  const place = (p) => `${((100 * (p.at - from)) / (to - from)).toFixed(1)} ${(31 - 0.3 * p.share).toFixed(1)}`;
  e.querySelector(".past").setAttribute("d", pieces.map((x) => `M${x.map(place).join("L")}${x.length > 1 ? "" : "h.4"}`).join(""));
  const says = `highest ${at(most)}`;
  e.setAttribute("aria-label", `${name} of ${host} since ${clock(from)}, ${says}`);
  e.dataset.line = `${host} ${id}`;
  return h("div", { class: "past" }, h("div", { class: "ends" }, h("b", null, name), h("small", { "data-says": says }, says)), e,
    h("div", { class: "ends" }, h("small", null, clock(from)), h("small", null, clock(to))));
}
/** What the pointer is on, also after the page was drawn under it. */
function read({ x, y } = { x: -1, y: -1 }) {
  const on = document.elementFromPoint(x, y)?.closest(".line");
  for (const says of document.querySelectorAll("[data-says]")) {
    if (!on?.parentElement.contains(says) && says.textContent !== says.dataset.says) says.textContent = says.dataset.says;
  }
  if (!on) return;
  const [host, id] = on.dataset.line.split(" ");
  const found = model.machines(state.docs, now()).find((m) => m.host === host)?.past.find((p) => p.id === id);
  if (!found) return;
  const { left, width } = on.getBoundingClientRect();
  on.parentElement.querySelector("[data-says]").textContent = at(model.nearest(found.points, (x - left) / width));
}

const silence = (m) => h("small", { class: "warn" }, m.at ? `▲ Silent since ${clock(m.at)}` : "No load reading");

/** Below the figure of the hub's store: its level, and its time where it is old. */
const storeSays = (s) => [h("small", { class: s.mark || null }, s.level), s.old ? h("small", { class: "warn" }, `▲ Old, read ${clock(s.old)}`) : null];

const slots = (m) => m.resources.map((r) =>
  h("div", null, `${r.unit} ${r.used ?? "–"}/${r.slots ?? "–"} slots in use · ${r.waiting ?? "–"} waiting · ${r.jobs ?? "–"} CPUs/step`));

const activity = (m) => [
  m.activity.length ? m.activity.map((a) => h("div", null, h("small", null, [
    `${a.kind} ${a.id}`, a.of, a.why, a.status,
    a.current && a.started ? `started ${clock(a.started)}` : "",
    !a.current && a.ended ? `finished ${clock(a.ended)}` : "",
  ].filter(Boolean).join(" · ")))) : h("small", null, "No build or test activity reported."),
  !m.usage ? h("small", null, "No AI worker usage report.") : null,
];

const machine = (m) => {
  const used = (name, x) => x ? h("div", null, h("div", { class: "ends" }, h("small", null, name, x.says ? ` ${x.says}` : ""), figure("span", share(x.share))), bar(x.share, null, false)) : null;
  const figures = [used("CPU", m.cpu), used("Memory", m.memory), ...m.disks.map((d) => used(d.name, d.used))].filter(Boolean);
  return h("li", { class: "card", "data-row": m.host }, h("b", null, m.host),
    activity(m), slots(m), m.loads ? h("small", null, "Load (1, 5, 15 min) ", m.loads) : null,
    m.silent ? silence(m) : figures.length || m.store ? figures : h("small", null, "It states no figure."),
    m.store ? [h("div", { class: "ends" }, h("small", null, `Hub's store ${m.store.says}`), figure("span", share(m.store.share))),
      bar(m.store.share, null, m.store.mark === "bad"), storeSays(m.store)] : null);
};

function machinesView() {
  const all = model.machines(state.docs, now());
  return h("section", { class: "late", "data-part": "machines" }, h("h2", null, "Machines ", h("small", null, all.length ? h("a", { href: "#health" }, "all figures, and the past") : "")),
    all.length ? h("ul", { class: "strip" }, all.map(machine)) : h("p", { class: "empty card" }, "No machine has reported load, usage, build or test activity."));
}

const machineRow = (m, stores) => {
  const quiet = () => h("span", { class: "quiet" }, "not stated");
  const says = (x) => [share(x.share), x.says ? h("small", null, x.says) : null];
  const used = (label, x) => cell(label, null, x ? says(x) : m.silent ? "" : quiet());
  // Each volume under its name, in the same order in both cells.
  const each = (label, of) => cell(label, null, m.named ? m.disks.map((d) => h("div", { class: "volume" }, h("b", null, d.name), of(d))) : m.disks.map(of));
  return h("tr", { "data-row": m.host },
    cell("", null, m.host, m.silent ? silence(m) : null),
    used("CPU", m.cpu), used("memory", m.memory),
    each("disk", (d) => d.used ? [says(d.used), m.named ? bar(d.used.share, null, false) : null] : quiet()),
    each("disk busy", (d) => [d.busy === null ? "" : share(d.busy), d.rate ? h("small", null, d.rate) : null]),
    stores ? cell("hub's store", null, m.store ? [share(m.store.share), h("small", null, m.store.says), storeSays(m.store)] : "") : null,
    cell("slots", null, slots(m)),
    cell("activity", null, activity(m)),
    cell("load of 1, 5, 15 min", null, m.loads),
    cell("read", { class: "nowrap" }, m.at ? clock(m.at) : "–"));
};

function loadView() {
  const all = model.machines(state.docs, now());
  // Only the hub's machine has it: no column where none states it.
  const stores = all.some((m) => m.store);
  return h("section", null, h("h2", null, "Machines"),
    all.length ? table(["Machine", "CPU", "Memory", "Disk", "Disk busy", ...(stores ? ["Hub's store"] : []), "Slots", "Activity", "Load of 1, 5, 15 min", "Read"], all.map((m) => machineRow(m, stores)), "machines")
      : h("p", { class: "empty card" }, "No machine has reported load, usage, build or test activity."),
    all.filter((m) => m.past.length).map((m) => h("div", { class: "pasts", "data-part": m.host }, h("h3", null, m.host, " ", h("small", null, "each line from 0 to 100%")),
      h("div", { class: "strip" }, m.past.map((x) => line(m.host, x))))));
}

const MOST = 5;
/** The proposals that ended lately and stand open on the first screen. */
const LATELY = 3;

/** A build or test run that is going: what it is for, its time against the usual one, its step. */
const runItem = (r) => {
  const ms = Math.max(0, now() - (model.time(r.since) ?? now()));
  const what = r.title ? prose(r.title) : r.of;
  const kind = `${r.kind === "Build" ? "Build" : "Tests"} ${r.why}`.trim();
  return h("li", { "data-row": r.id },
    h("div", { class: "ends" }, h("span", null, r.key ? h("a", { href: `#task/${r.key}` }, what) : h("b", null, what), " ", h("small", null, r.title ? r.area : "")),
      h("span", { class: "count", title: clock(r.since) }, model.length(ms, LEAST))),
    r.usualMs ? h("progress", { max: Math.max(r.usualMs, ms), value: ms, "aria-label": "Time so far against the usual time" }) : null,
    h("div", { class: "ends" }, h("small", null, [kind, r.host, r.now.join(", "), r.done].filter(Boolean).join(", ")),
      r.usual ? h("small", null, ms > r.usualMs ? `▲ longer than its usual ${r.usual}` : `usually ${r.usual}`) : null));
};

/** On the first screen: up to where each main is tested, and which units that holds for. */
const mainsNote = () => model.mainTests(state.mains).map(({ repo, tested, others, further, newest }) =>
  h("p", { class: "quiet", "data-row": `main ${repo}` }, `Main of ${repo}: `,
    tested.length ? tested.map((t, i) => [i ? "; " : "tested up to ", h("span", { title: `${t.head}: ${t.ran.join("; ")}` }, `${t.commit} (${t.brief}), ${t.later}`)]) : "no commit is tested in full",
    tested.some((t) => t.unordered) ? `. ${UNORDERED}` : null,
    further ? h("span", { title: others.map((o) => `${o.head}: ${o.units}`).join("\n") }, `. Further tested commits of unknown order: ${further}`) : null,
    newest.map((n) => h("span", { title: n.head }, `. ${n.says}${n.lacks ? `, ${n.lacks}` : ""}`)), ". ", h("a", { href: "#health" }, "More")));

const UNORDERED = "Not all of these commits are known to be newer or older than the others";

function runsView() {
  const runs = model.runs(state.docs, state.status);
  const [going, waiting] = [runs.filter((r) => r.live), runs.filter((r) => !r.live)];
  const says = [going.length && `${going.length} going`, waiting.length && `${waiting.length} waiting`].filter(Boolean);
  return h("section", null, h("h2", null, "Builds and tests ", h("small", null, says.join(", "))),
    runs.length ? h("ul", { class: "card list runs" }, going.map(runItem),
      waiting.map((r) => h("li", { "data-row": r.id }, r.key ? h("a", { href: `#task/${r.key}` }, prose(r.title || r.of)) : h("b", null, r.title ? prose(r.title) : r.of), " ",
        h("small", null, [r.status.toLowerCase(), r.place && `number ${r.place} on ${r.host}`, r.why, r.place ? "" : r.host, r.reason].filter(Boolean).join(", ")))))
      : h("p", { class: "empty card" }, "No build and no test run is going."),
    mainsNote());
}

function tasksView() {
  const all = model.tasks(state.docs, state.status, now());
  const [day] = model.days(all.landed, now());
  const { active, queue, unready } = all;
  const { open } = model.questions(state.docs, state.status);
  const { open: proposed, doing, over } = cards();
  const status = statusView(all, day, open, proposed);
  // In one list, so that a card which goes on keeps its element.
  const shown = [...proposed, ...doing, ...over.slice(0, LATELY)];
  const older = over.slice(LATELY);
  return [
    answeredNote(),
    chatView(),
    h("div", { class: open.length || shown.length ? "beside even" : null, "data-part": "status" }, status, open.length || shown.length ? h("section", null,
      open.length ? questionCard(open[0]) : null,
      open.length > 1 ? h("p", null, h("a", { href: "#questions" }, some(open.length - 1, "more question"))) : null,
      h("div", { "data-part": "proposals" }, shown.map((p) => proposalCard(p))),
      older.length ? fold("proposals", `${some(older.length, "more proposal")} of the last day`, older.map((p) => proposalCard(p))) : null) : null),
    h("div", { class: "beside", "data-part": "work" },
      h("section", null, h("h2", null, "Active tasks ", h("small", null, active.length ? `${active.length}, ${active[0].person ? "those that wait for a person, then " : ""}the nearest to landing first` : "")),
        activeList(active, "short"),
        active.length > MOST ? h("p", { class: "narrow" }, h("a", { href: "#active" }, `Show all ${active.length}`)) : null),
      h("div", null, runsView(), h("section", null, h("h2", null, "Queue ", h("small", null, queue.length ? `${queue.length}, in the order of their turn` : "")),
        queue.length
          ? h("ol", { class: "card list queue" }, queue.slice(0, MOST).map((r) => h("li", { "data-row": r.key }, h("a", { href: `#task/${r.key}` }, prose(r.title)), " ",
            h("small", { title: r.detail || null }, queued(r)), waitLine(r.wait))),
          queue.length > MOST ? h("li", null, h("a", { href: "#queue" }, `Show all ${queue.length}`)) : null)
          : h("p", { class: "empty card" }, "The queue is empty."),
        unready ? h("p", { class: "quiet" }, `${some(unready, "more open issue is", "more open issues are")} not labelled ready.`) : null))),
    allowancesView(),
    machinesView(),
    h("section", { "data-part": "landed" }, h("h2", null, `Landed ${day?.day ?? ""} `, h("small", null, day ? `${day.rows.length}, the newest first` : "", " ", h("a", { href: "#landed" }, "all days"))),
      day ? [landedList(day, MOST), landedNote()] : h("p", { class: "empty card" }, "Nothing has landed lately.")),
  ];
}

const back = () => h("p", null, h("a", { href: "#" }, "← Everything"));

function activeView() {
  const { active } = model.tasks(state.docs, state.status, now());
  return [back(), h("h2", null, "Active tasks"), activeList(active, "")];
}

function queueView() {
  const { queue } = model.tasks(state.docs, state.status, now());
  return [back(), h("h2", null, "Queue"), h("ol", { class: "card list queue" }, queue.map((r) =>
    h("li", { "data-row": r.key }, h("a", { href: `#task/${r.key}` }, prose(r.title)), " ", h("small", null, queued(r)), waitLine(r.wait), r.detail ? h("div", { class: "quiet" }, h("small", null, r.detail)) : null)))];
}

function landedView() {
  const days = model.days(model.tasks(state.docs, state.status, now()).landed, now());
  return [back(), days.length
    ? days.map((d) => h("section", { "data-part": d.day }, h("h2", null, `Landed ${d.day} `, h("small", null, String(d.rows.length))), landedList(d))).concat(landedNote())
    : h("p", { class: "empty card" }, "Nothing has landed lately.")];
}

/** So many tasks of each kind are listed in a theme. */
const MOST_OF_THEME = 20;

/** One kind of a theme's tasks, as `show` lists them, with the number of those left out. */
const themePart = (id, name, rows, show) => (rows.length
  ? h("div", { "data-part": id }, h("h3", null, name, " ", h("small", null, String(rows.length))),
    show(rows.slice(0, MOST_OF_THEME)),
    rows.length > MOST_OF_THEME ? h("p", { class: "quiet" }, h("small", null, `And ${rows.length - MOST_OF_THEME} more.`)) : null)
  : null);

const taskLink = (r) => h("a", { href: `#task/${r.key}` }, prose(r.title));

const themeRow = (repo, x, span) => {
  const count = (n, says, more) => h("span", null, figure("b", String(n)), ` ${says}`, more ? h("small", null, more) : null);
  // No label is "none": those of the themes have their prefix here.
  return h("li", { "data-row": x.id === null ? "none" : `theme:${x.id}` }, fold(`theme/${repo}/${x.id ?? ""}`,
    [h("span", { class: "name" }, x.name, x.nobody ? [" ", badge("warn", "Nobody on it")] : null),
      count(x.active.length, "in work"),
      count(x.queue.length, "in the queue"),
      count(x.open.length, "not started", `${x.blocked} blocked`),
      count(x.landed.length, `landed in ${span}`, x.lately === null ? "" : `${x.lately} in 24 hours`)],
    themePart("active", "In work", x.active, (rows) => activeList(rows, "")),
    themePart("landed", "Landed", x.landed, (rows) => h("ul", { class: "list" }, rows.map((r) =>
      h("li", { "data-row": r.key }, a(r.pr?.url ?? r.issue, prose(r.title)), " ", h("small", null, clock(r.since)))))),
    themePart("queue", "In the queue", x.queue, (rows) => h("ol", { class: "list" }, rows.map((r) =>
      h("li", { "data-row": r.key }, taskLink(r), " ", h("small", null, queued(r)))))),
    themePart("open", "Not started", x.open, (rows) => h("ul", { class: "list" }, rows.map((r) =>
      h("li", { "data-row": r.key }, taskLink(r), " ", h("small", null, r.area), r.stopped ? [" ", badge("warn", "blocked")] : null))))));
};

function themesView() {
  const { hours, repos } = model.themes(state.docs, state.status, now());
  const span = hours % 24 ? some(hours, "hour") : some(hours / 24, "day");
  if (!repos.length) return [back(), h("p", { class: "empty card" }, "No task is known.")];
  return [
    back(),
    h("ul", { class: "card list" }, repos.map((r) => h("li", { "data-row": r.repo }, h("b", null, r.repo), ": ",
      `${r.working} in work${r.nobody === null ? "" : `, ${some(r.nobody, "theme has nobody on it", "themes have nobody on them")}`}.`))),
    repos.some((r) => r.nobody === null) ? h("p", { class: "quiet" }, `“Nobody on it” is not shown: it needs the landings of 7 days, and this page has those of ${span} only.`) : null,
    repos.map((r) => h("section", { "data-part": r.repo }, h("h2", null, r.repo),
      r.themes.length
        ? h("ol", { class: "card list themes" }, r.themes.map((x) => themeRow(r.repo, x, span)))
        : h("p", { class: "empty card" }, "No open issue is known, and nothing has landed lately."))),
  ];
}

/** Reads `path` into `wanted`: what it `told` or `why` it did not, and when it may be asked for `again`. */
async function readInto(wanted, path) {
  try {
    const answer = await fetch(path);
    const body = await answer.json();
    if (!answer.ok) throw new Error(body.why);
    wanted.told = body;
  } catch (e) {
    wanted.why = String(e.message ?? e);
  }
  wanted.again = Date.now() + 5_000;
  draw();
}

/** The timeline is read again when the task's document changes: state writes both. */
async function readTimeline(key) {
  const held = model.taskTimeline(state.docs, key, state.timeline);
  if (held && !(held.why && Date.now() > held.again)) return;
  const wanted = { key, place: model.folded(state.docs, key) };
  state.timeline = wanted;
  await readInto(wanted, `api/timeline/${encodeURIComponent(key)}`);
}

/** The count of a task's turns is read beside its timeline, which does not wait for it. */
async function readTurns(key) {
  const rows = model.taskTimeline(state.docs, key, state.timeline)?.told?.rows;
  const wanted = rows && model.recount(state.turns, key, rows, Date.now());
  if (!wanted) return;
  state.turns = wanted;
  await readInto(wanted, `api/turns/${encodeURIComponent(key)}`);
}

const findingView = (f) =>
  h("li", { class: f.resolved ? "quiet" : null }, prose(f.says), f.where ? h("small", null, f.where, f.resolved ? ", resolved" : "") : null);

const reviewView = (r) =>
  r.findings.length
    ? h("ul", { class: "findings" }, r.findings.map(findingView))
    : h("p", { class: "findings" }, prose(r.body));

const stepView = (s) => {
  const waited = s.waits.map((w) => `${model.length(w.ms)} ${w.for}`);
  const took = s.took === null ? "" : s.now ? `for ${model.length(s.took)}` : model.length(s.took);
  return h("li", { class: s.now ? "now" : null },
    h("time", null, clock(s.from)),
    h("div", null, h("b", null, s.says, s.outcome ? `: ${s.outcome}` : ""),
      h("small", null, [took, waited.length && `${took ? "after" : "After"} waiting ${list(waited)}`].filter(Boolean).join(", ")),
      s.reviews.map(reviewView)));
};

const eventsTable = (rows) =>
  table(["When", "Event", "What it says", "Step after it", "From"], model.timeline(rows).map((r) =>
    h("tr", { "data-row": r.place },
      cell("", { class: "nowrap" }, clock(r.at)),
      cell("", { title: r.kind }, r.event),
      cell("", null, r.says),
      cell("", { class: "step" }, r.change ? r.change.to : ""),
      cell("from", { class: "quiet" }, r.sender))));

function storyView(key, { rows, reviews, no_reviews: without }, row) {
  const { rounds, spent } = model.story(rows, reviews, now(), row);
  const most = Math.max(1, ...spent.map((s) => s.ms));
  return [
    without ? h("p", { class: "empty card" }, `What the reviews found cannot be shown: ${without}`) : null,
    h("div", { class: "beside" },
      h("section", null, rounds.length ? rounds.toReversed().map((r) => [
        rounds.length > 1 ? h("h3", null, `Round ${r.n}`) : null,
        h("ol", { class: "story" }, r.steps.toReversed().map(stepView)),
      ]) : h("p", { class: "empty card" }, "Nothing has happened to it yet.")),
      spent.length ? h("section", null, h("h2", null, "Where the time went"), h("div", { class: "card spent" }, spent.map((s) =>
        h("div", null, h("span", null, s.what), h("span", { class: "quiet" }, model.length(s.ms)),
          h("progress", { max: most, value: s.ms, "aria-label": s.what }))))) : null),
    fold(`events ${key}`, `All ${some(rows.length, "event")}`, eventsTable(rows)),
  ];
}

function taskView(key) {
  const row = model.task(state.docs, key, state.status, [], now());
  const { told, why } = model.taskTimeline(state.docs, key, state.timeline) ?? {};
  const fact = (name, ...value) => h("div", null, h("dt", null, name), h("dd", null, ...value));
  const cut = model.limited(key, state.turns);
  const cutFact = cut ? fact("Turns ended at the time limit", h("span", { class: cut.bad ? "warn" : null }, cut.says), cut.more ? h("small", null, cut.more) : null) : null;
  return [
    back(),
    row ? [
      h("h2", { class: "title" }, a(row.issue, prose(row.title)), " ", h("small", null, row.title === row.name ? "" : row.name)),
      h("dl", { class: "facts" },
        fact("Step", way(row), h("b", null, row.step), waitLine(row.wait), asksFor(row), row.detail ? h("small", null, row.detail) : null),
        row.since ? fact("Since", clock(row.since),
          row.usual ? h("small", { class: row.late ? "warn" : null }, row.late ? `▲ late, usually ${row.usual}` : `usually ${row.usual}`) : null) : null,
        row.turns.length ? fact("Present turn", row.turns.map((t) => h("div", { title: clock(t.since) }, t.says, " ", h("small", null, t.who))),
          row.turns[0].most ? h("small", null, `Limit set for the model’s run: ${row.turns[0].most}. That run begins a little after the turn.`) : null) : null,
        cutFact,
        row.workers.length ? fact("Who", workers(row)) : null,
        row.cost ? fact("Cost", row.cost.says, row.cost.money && row.cost.tokens ? h("small", null, row.cost.tokens) : null) : null,
        row.round ? fact("Rounds of review", String(row.round)) : null,
        row.pr ? fact("Pull request", a(row.pr.url, row.pr.name)) : null),
    ] : [h("h2", null, key), cutFact ? h("dl", { class: "facts" }, cutFact) : null],
    why ? h("p", { class: "empty card" }, `The timeline cannot be shown: ${why}`) : null,
    told ? storyView(key, told, row) : null,
    !told && !why ? h("p", { class: "quiet" }, "Reading the timeline…") : null,
  ];
}

const names = (label, list) => (list.length ? h("small", null, `${label}: ${list.join(", ")}`) : null);

const runRow = (r) =>
  h("tr", { "data-row": r.id },
    cell("", null, r.kind, h("small", null, r.id)),
    cell("of", null, r.of, h("small", null, r.why)),
    cell("task", null, r.issue ? a(r.issue.url, r.issue.name) : ""),
    cell("", null, badge(r.live ? "work" : "", r.status), r.place ? h("small", null, `number ${r.place} on ${r.host}`) : null, r.reason ? h("small", null, r.reason) : null),
    cell("for", { class: "nowrap", title: clock(r.since) }, h("span", { class: "count" }, model.ago(r.since, now(), LEAST)), r.usual ? h("small", null, `usually ${r.usual}`) : null),
    cell("now", null, r.now.join(", ") || (r.live ? h("span", { class: "quiet" }, "not stated") : ""), r.done ? h("small", null, r.done) : null,
      names("Left out, not needed", r.unneeded), names("Tests left out, not needed", r.untested)),
    cell("on", null, r.host, h("small", null, r.platform)));

const serviceRow = (s) =>
  h("tr", { "data-row": `${s.unit} ${s.host}` },
    cell("", null, s.unit),
    cell("on", null, s.host),
    cell("", null, badge(s.mark, s.says), s.silent ? h("small", null, `since ${clock(s.silent)}`) : null, s.reason ? h("small", null, s.reason) : null),
    cell("started", { class: "nowrap", title: clock(s.started) }, model.when(s.started, now())),
    cell("version", null, s.version));

const shareOf = ({ share, ended }) => (ended ? `${share} of ${ended}` : "none ended");

/** Its platforms stand below the whole, where there are several. */
const firstCell = (r, span, label) =>
  cell(label, null, h("span", { class: "count" }, shareOf(r[span])),
    r.platforms.length > 1 ? r.platforms.map((p) => h("small", null, `${p.platform}: ${shareOf(p[span])}`)) : h("small", null, r.platforms[0]?.platform));

function firstTestsView() {
  const days = state.status?.first_days ?? model.FIRST_TEST_DAYS;
  const earlier = days - 1;
  const before = earlier === 1 ? "1 day before" : `${earlier} days before`;
  const rows = model.firstTests(state.firsts, now(), days);
  return [
    h("h3", null, "First tests that failed"),
    rows.length ? table(["Repository", "Last 24 hours", ...(earlier ? [before] : [])], rows.map((r) =>
      h("tr", { "data-row": `first ${r.repo}` }, cell("", null, r.repo, r.undated ? h("small", null, `${r.undated} not counted, no end stated`) : null), firstCell(r, "day", "Last 24 hours"), earlier ? firstCell(r, "before", before) : null)), "firsts")
      : h("p", { class: "empty card" }, state.firsts ? `No first test has ended in the last ${days === 1 ? "24 hours" : `${days} days`}.` : "Not read yet."),
    h("p", { class: "quiet" }, "Of each task the first test of a change that was handed in, on each platform: how many failed, of how many that ended. Repeats, results taken over from another run, landing checks, artifact tests and runs that ended without a result are left out."),
  ];
}

function mainTestsView() {
  const rows = model.mainTests(state.mains);
  const each = (list) => list.map((says) => h("small", null, says));
  return [
    h("h3", null, "Main tested in full"),
    rows.length ? table(["Repository", "Tested up to", "Newest run"], rows.map((r) =>
      h("tr", { "data-row": `main ${r.repo}` }, cell("", null, r.repo),
        cell("tested up to", null, r.tested.length ? r.tested.map((t) => h("div", { title: t.head }, h("code", null, t.commit), `, ${t.later}`, each(t.ran), t.unordered ? h("small", null, "not known whether it is the newest here") : null)) : "No commit yet",
          r.others.length ? fold(`main ${r.repo}`, `Further tested commits of unknown order: ${r.further}`, r.others.map((o) => h("small", null, h("code", null, o.head), ` ${o.units}`))) : null),
        cell("newest run", null, r.newest.length ? r.newest.map((n) => h("div", { title: n.head }, badge(n.mark, n.says), each(n.of), each(n.missing.map((m) => `No record of ${m}`)))) : r.tested.length ? "Passed" : ""))), "mains")
      : h("p", { class: "empty card" }, state.mains ? "No full run of a main is recorded." : "Not read yet."),
    h("p", { class: "quiet" }, "A commit counts once every build of its run has passed, and the tests of each. Its requests list every build that it should hold: one without a record is named as missing, and a run without that list never counts. Landings are counted from the events that this console could read: “at least” and “known” say that another can be missing."),
  ];
}

function healthView() {
  const [runs, services] = [model.runs(state.docs, state.status), model.services(state.docs, now())];
  return [
    h("section", null, h("h2", null, "Builds and tests"),
      runs.length ? table(["What", "Of", "Task", "State", "For", "Step now", "Host"], runs.map(runRow), "runs")
        : h("p", { class: "empty card" }, "No build and no test runs or waits."),
      mainTestsView(), firstTestsView()),
    h("section", null, h("h2", null, "Services"),
      services.length ? table(["Service", "Host", "State", "Started", "Version"], services.map(serviceRow), "services")
        : h("p", { class: "empty card" }, "No service has said that it started."),
      h("p", { class: "quiet" }, "“Runs” and “Silent” are by the service's own sign of life: it runs and reaches the hub. That does not say that its work goes on. Of one without a sign this is what was last said.")),
    loadView(),
  ];
}

const windowRow = (w) =>
  h("tr", { "data-row": w.name },
    cell("", null, w.name),
    cell("used", null, h("progress", { max: 100, value: w.used, class: w.used >= 100 ? "full" : null, "aria-label": `${w.name} used` }), ` ${Math.round(w.used)}%`),
    cell("resets", { class: "nowrap", title: clock(w.resets) }, w.resets ? model.when(w.resets, now()) : "not stated"),
    cell("forecast to be spent", { class: "nowrap", title: clock(w.spent) }, model.when(w.spent, now())));

const modelRow = (m, hasStops) => {
  const until = m.until && model.time(m.until) > now() ? m.until : null;
  return h("tr", { "data-row": m.name },
    cell("", null, m.name),
    cell("work", null, badge(m.mark, m.says), until ? h("small", { title: clock(until) }, `until ${clock(until)}`) : null),
    cell("reason", null, m.reason),
    cell("workers", null, m.limit !== null ? `${m.workers} of ${m.limit}` : String(m.workers)),
    hasStops ? cell("rules stop", null, m.stops.length ? m.stops.map((s) => `${s.name} ${s.stop}%`).join(", ") : "") : null);
};

function accountsView() {
  const accounts = model.accounts(state.docs);
  if (!accounts.length) return [h("p", { class: "empty card" }, "No account has been read.")];
  return accounts.map((x) => {
    const w = x.work;
    const until = w?.until && model.time(w.until) > now() ? w.until : null;
    const hasStops = w?.models.some((m) => m.stops.length);
    return h("section", { "data-part": x.id },
      h("h2", null, x.name, " ", h("small", { class: "quiet" }, [x.runtime, x.login, x.plan, x.host && `on ${x.host}`, x.read ? `read ${model.when(x.read, now())}` : "not read yet"].filter(Boolean).join(", "))),
      w ? h("p", { class: "eligibility", "data-part": "work" },
        badge(w.mark, w.says),
        until ? [" ", h("span", { title: clock(until) }, `until ${clock(until)}`)] : null,
        w.reason ? [" — ", w.reason] : null,
        " ", h("small", { class: "quiet" }, workersLine(w.workers, w.limit))) : null,
      x.limit ? h("p", null, badge("bad", `Limit reached: ${x.limit}`)) : null,
      x.windows.length ? table(["Window", "Used", "Resets", "Forecast to be spent"], x.windows.map(windowRow), "windows")
        : h("p", { class: "empty card" }, x.read ? "No window is stated." : "No usage reading yet."),
      w?.models.length ? table(["Model", "Work", "Reason", "Workers", ...(hasStops ? ["Rules stop"] : [])], w.models.map((m) => modelRow(m, hasStops)), "models") : null);
  });
}

// ---- The chat -------------------------------------------------------------------------

const chat = chats.chatting({
  storage: () => localStorage, tab: () => sessionStorage, send, signedIn, now, docs: () => state.docs, draw: () => draw(true),
  went(m, thread) {
    // To its thread, unless the reader is elsewhere by now, or writes on.
    if (!thread || m.from !== location.hash || threads.addressed(m.from) || (m.own && chat.draft(m.where).text)) return;
    state.next = m.id;
    location.hash = threads.address(thread);
  },
});

/** The name of a box in an element's id: `home`, a thread, or `new/` and the thread it is about. */
const boxId = (where) => where.replace("/", "-");

/** The menu beside the button: who answers, for this message or for the thread from now on. */
function menuView(where, to) {
  const { rows, standard } = chats.menu(state.docs, now());
  const { model: picked, keep } = chat.draft(where);
  const on = chat.row(to, picked);
  if (!on) return null;
  const id = boxId(where);
  return fold(`menu ${where}`, `Answered by ${on}`, h("fieldset", { class: "menu" }, h("legend", null, "Which model answers"),
    rows.map((r) => h("label", { for: `model-${id}-${r.name}` },
      h("input", { type: "radio", id: `model-${id}-${r.name}`, name: `model-${id}`, value: r.name, "data-model": where, checked: r.name === on ? "" : null }),
      h("span", null, h("b", null, r.name), " ", h("small", null, [r.model, r.name === standard && "the standard one", !r.free && (r.until ? `no account is free until ${clock(r.until)}` : "no account is free")].filter(Boolean).join(", "))))),
    h("label", { for: `keep-${id}` }, h("input", { type: "checkbox", id: `keep-${id}`, "data-keep": where, checked: keep ? "" : null }), "For this thread from now on, not for this message alone")));
}

/** The one box to type in. Its text is a property and not in the markup, as in `field`. The box is
 *  a row of its own, so that it stays where it is while its owner writes. */
function chatBox(where, to, label, about = "") {
  if (!signedIn()) return canSignIn() ? h("p", { class: "quiet", "data-part": "box" }, h("a", { href: "signin" }, "Sign in"), ` to write to ${chats.SYSTEM}.`) : null;
  const { text, model: picked } = chat.draft(where);
  const box = h("textarea", { id: `say-${boxId(where)}`, rows: "3", "data-say": where });
  box.value = text;
  const why = chat.refused(where);
  const none = chats.noAccount(chats.menu(state.docs, now()), chat.row(to, picked), clock);
  return h("div", { "data-part": "box" }, h("div", { class: "answer say", "data-row": `box ${where}` },
    h("label", { class: "field" }, label, box),
    why ? h("p", { class: "failed", role: "alert" }, "▲ ", why) : null,
    chat.loose(where) ? h("p", { class: "failed", role: "status" }, "▲ This browser has no room to keep what you write. It is gone if you leave or reload the page.") : null,
    none ? h("p", { class: "quiet" }, none) : null,
    h("div", { class: "press" }, h("button", { type: "button", "data-put": where, "data-to": to ?? "", "data-about": about || null }, "Send"), menuView(where, to))));
}

/** The messages that unit owner has not said to be recorded, of the thread `to`, or all of them. */
function unsentView(to = null) {
  const all = chat.unsent().filter((m) => to === null || m.to === to);
  if (!all.length) return null;
  return h("ol", { class: "thread", "data-part": "unsent" }, all.map((m) => h("li", { class: "you", "data-row": m.id },
    h("small", { "data-free": "" }, m.busy ? "You, sending…" : m.refused ? "● You, not taken" : "● You, not recorded yet", !to && m.to ? [", in ", threadLink(m.to, null, prose(ownDoc(m.to)?.title ?? m.to))] : ""),
    rich(m.text, linked),
    m.busy ? null : [
      h("p", { class: "failed", role: "status" }, "▲ ", [m.refused, m.why].filter(Boolean).join(" ") || "It goes out after the one before it."),
      h("div", { class: "answer press" }, m.refused ? null : h("button", { type: "button", "data-resend": "" }, "Send again"),
        h("button", { type: "button", class: "plain", "data-unsend": m.id, title: m.refused ? null : "It may be recorded all the same, if its reply was lost" }, "Put it back in the box"))])));
}

/** What the last message of a thread waits for. */
function standing(t, where) {
  const w = chats.waits(state.docs, t, now(), (m) => chat.asked(m, t.id), clock);
  if (!w) return null;
  return h("p", { class: w.bad ? "failed" : "quiet", role: "status", "data-part": "standing" }, w.bad ? "▲ " : "", w.says, " ",
    w.again && signedIn() ? h("button", { type: "button", "data-ask-again": where, "data-of": t.id }, "Ask again") : null);
}

/** The chat on the first screen. It goes on with the last conversation until that is quiet. */
function chatView() {
  if (!signedIn() && !canSignIn()) return null;
  const t = chats.latest(state.docs, now(), state.status.quiet_hours ?? 4);
  const last = t?.messages.at(-1);
  return h("section", { class: "cards chat", "data-part": "chat" }, h("h2", null, `Chat with ${chats.SYSTEM}`),
    unsentView(),
    t ? h("p", { "data-part": "goes on" }, "Goes on with ", threadLink(t.id, last.id, prose(t.title)), ". ", h("small", null, `${chats.speaker(state.docs, last.sender)}, ${model.when(last.at, now())}. `), h("a", { href: "#new" }, "New")) : null,
    t ? standing(t, "home") : null,
    chatBox("home", t?.id ?? null, t ? "Your message" : "Your message. It starts a new thread."));
}

/** A box that starts a thread, whatever was said last. `about`: the thread that it is about. */
function newView(about) {
  const of = about && ownDoc(about);
  const where = about ? `new/${about}` : "home";
  return [
    h("p", null, h("a", { href: about ? threads.address(about) : "#" }, about ? "← The thread" : "← Everything")),
    h("section", { class: "cards chat", "data-part": "chat" }, h("h2", { class: "title" }, "New chat"),
      about ? h("p", null, "About ", threadLink(about, null, prose(of?.title ?? about)), ". The link goes with your message.") : null,
      unsentView(),
      chatBox(where, null, "Your message. It starts a new thread.", about ? `About: ${of?.title ?? about}, ${here()}${threads.address(about)}` : "")
        ?? h("p", { class: "quiet" }, "This page cannot take a message: no sign-in is set up.")),
  ];
}

/** The end of a thread: what its last message waits for, and the box, or why it has none. */
function chatEnd(t) {
  if (!chats.takes(t)) {
    if (!signedIn() && !canSignIn()) return null;
    return h("p", { "data-part": "box" }, t.day ? "This is a record of the terminal, and nobody reads a message in it. " : "Unit release asks this and reads the answer alone. ",
      h("a", { href: `#new/${t.id}` }, "New chat about this"));
  }
  const who = chats.speaker(state.docs, t.seat);
  return [standing(t, t.id), unsentView(t.id), chatBox(t.id, t.id, t.kind === "question" ? `Ask ${who} back, or add something` : `Write to ${who}`)];
}

/** The way from a search to the chat: a question is asked, and so is what was not found. */
function askView(nothing) {
  const { sought } = state;
  if (!sought || !(nothing || chats.isQuestion(sought)) || (!signedIn() && !canSignIn())) return null;
  return h("div", { class: "card ask", "data-part": "ask" }, h("p", null, h("b", null, "Ask the chat: "), sought),
    signedIn() ? h("div", { class: "answer" }, h("button", { type: "button", "data-ask": "" }, "Ask"), " ", h("small", null, "It starts a new thread."))
      : h("p", { class: "quiet" }, h("a", { href: "signin" }, "Sign in"), " to ask it."));
}

/** A box has its text as a property, which drawing compares only where the markup differs. */
function syncBoxes() {
  for (const box of document.querySelectorAll("[data-say]")) {
    const { text } = chat.draft(box.dataset.say);
    if (box.value !== text) box.value = text;
  }
}

/** Send what is in the box of `button`, where the reader saw that it goes. */
function put({ put: where, to, about = "" }) {
  const box = document.getElementById(`say-${boxId(where)}`);
  // What the reader sees is what goes.
  if (box.value !== chat.draft(where).text) chat.change(where, { text: box.value });
  if (!box.value.trim()) return box.focus();
  chat.say(where, to || null, { about, from: location.hash });
}

/** Have the last message of a thread in the box once more. */
async function askAgain(where, id) {
  const again = chats.waits(state.docs, ownDoc(id), now(), (m) => chat.asked(m, id), clock)?.again;
  const user = signedIn()?.id;
  if (!again || !user) return;
  let whole;
  try {
    whole = await threads.wholeText(ownDoc(id), again, bodies, ask);
  } catch (e) {
    if (signedIn()?.id === user) chat.fail(where, `Your message cannot be read whole, so it is not in the box: ${e.message}`);
    return;
  }
  // Meanwhile the page can be another user's.
  if (signedIn()?.id !== user) return;
  chat.fail(where, "");
  const { text } = chat.draft(where);
  if (!text.includes(whole)) chat.change(where, { text: [whole, text].filter(Boolean).join("\n\n") });
  draw(true);
  document.getElementById(`say-${boxId(where)}`)?.focus();
}

/** Ask what was searched for. The button goes with the tap, so a second one finds none. */
function askSought() {
  const text = state.sought;
  state.sought = "";
  chat.say("home", null, { text, from: location.hash });
}

// ---- The threads ----------------------------------------------------------------------

/** Ask unit owner, through the console: the result, or an Error with the reason. */
async function ask(body) {
  let answer;
  try {
    answer = await fetch("api/find", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body) });
  } catch {
    throw new Error("The console did not reply.");
  }
  const said = await answer.json().catch(() => null);
  if (answer.ok && said) return said;
  const why = said?.error || `The console's answer cannot be read (HTTP ${answer.status}).`;
  throw Object.assign(new Error(why), { refused: answer.status === 409 });
}

/** How many times in a row the list goes on by itself to fill the window. The many landings of
 *  a day come one by one and are one row here. */
const MOST_FILLS = 10;
let fills = 0;

const finding = threads.finder(ask, () => {
  // To the line that was tapped without a glide, so that it is where the page scrolls to.
  draw(true, state.aim ? 0 : undefined);
  fill();
}, () => ({ at: now(), newest: threads.newest(state.docs) }));

/** How far down the page an element is, whatever moves just now. */
const depth = (e) => (e ? e.offsetTop + depth(e.offsetParent) : 0);
const inWindow = (e) => {
  const top = depth(e) - scrollY;
  return top < innerHeight && top + e.offsetHeight > 0;
};

/** Read on while the end of the list is in the window. Around a time the rows come on both
 *  sides, so there the reader asks for them. */
function fill() {
  const end = document.querySelector("[data-more]");
  if (drawn !== "#threads" || !end || finding.held.why || finding.held.shown.around || fills >= MOST_FILLS || !inWindow(end)) return;
  fills += 1;
  goOn();
}

function goOn() {
  finding.more();
  draw(true);
}

function search(wanted) {
  fills = 0;
  finding.search(wanted);
  draw(true);
}

/** Take what is in the box: a time in it becomes a filter, and the rest stays as words. */
function submit() {
  state.sought = state.box.trim();
  const { words, from, to } = threads.parse(state.box, now());
  state.box = words;
  // It can be the text that the page was drawn with, and then drawing does not change it.
  document.getElementById("box").value = words;
  search({ ...finding.held.wanted, words, ...(from !== null && { from, to, around: null }) });
}

const hour = (ms) => h("time", { title: clock(ms) }, model.clock(ms, ms, 0));

/** A hit in its sentence. One with a secret in it comes masked, with nothing to mark, or empty. */
const sentence = (hit) => {
  if (hit.before || hit.hit || hit.after) return [hit.before, hit.hit ? h("mark", null, hit.hit) : null, hit.after];
  return hit.decision?.line ?? "Open the message. Its text is not shown here: it may have a secret in it, or could not be checked.";
};

const threadLink = (thread, message, ...text) => h("a", { href: threads.address(thread, message) }, ...text);

/** What became of a decision: the newer one in its place, or that it was struck out. */
function decisionNotes(d) {
  const newer = d.replaced_by && threads.decision(state.docs, d.replaced_by);
  return [
    d.replaced_by ? h("small", { class: "warn" }, "▲ Replaced by a newer decision: ", threadLink(d.replaced_by.thread, newer?.message, newer?.line ?? "read it")) : null,
    d.struck_at ? h("small", { class: "warn" }, `✕ Struck out ${clock(d.struck_at)}`) : null,
  ];
}

const hitView = (t, hit) => {
  const d = hit.decision;
  return h("li", null,
    d ? [h("b", null, "Decided: "), threadLink(t.id, d.message, sentence(hit))] : threadLink(t.id, hit.message, sentence(hit)),
    " ", h("small", null, clock(d?.at ?? hit.at)), d ? decisionNotes(d) : null);
};

const about = (t) => [t.kind === "question" ? `Question, ${t.state}` : t.state === "open" ? "Conversation" : `Conversation, ${t.state}`, ...(t.projects ?? [])].join(", ");

const threadRow = ({ key, kind, at, thread: t }) => {
  const [hit] = t.hits ?? [];
  return h("li", { "data-row": key }, hour(at), kind === "decision"
    ? h("div", null, threadLink(t.id, hit.decision.message, sentence(hit)), decisionNotes(hit.decision), h("small", null, "In ", prose(t.title)))
    : h("div", null, threadLink(t.id, null, prose(t.title)), h("small", null, about(t)),
      t.hits?.length ? h("ul", { class: "hits" }, t.hits.map((x) => hitView(t, x))) : null));
};

const LINES = { release: "Release", landing: "Landed", deploy: "Deploy", rule: "Rule" };

/** What stands behind a line of the day: its pull request, or the thread that a rule rests on. */
function behind({ repo, pr, thread }) {
  const url = pr && model.link(state.status?.pr_url, repo, pr);
  if (url) return a(url, `${repo}#${pr}`);
  return /^[qc]-[0-9a-f]{8}$/.test(thread ?? "") ? threadLink(thread, null, "its thread") : null;
}

const lineRow = ({ key, at, line }) =>
  h("li", { class: finding.held.shown.around === line.at ? "event on" : "event", "data-row": key }, hour(at),
    h("div", null, h("button", { type: "button", "data-around": line.at, "data-line": key, title: "Show the list around this time" }, `${LINES[line.kind] ?? line.kind}: `, prose(line.text)), " ", h("small", null, behind(line))));

const listRow = (r) => {
  if (r.kind === "line") return lineRow(r);
  if (r.kind !== "landings") return threadRow(r);
  return h("li", { class: "event", "data-row": r.key }, hour(r.at),
    fold(r.key, some(r.lines.length, "landing"), h("ul", { class: "rows" }, r.lines.map(lineRow))));
};

const choice = (field, value, on, label) =>
  h("label", null, h("input", { type: "checkbox", "data-filter": field, value, checked: on ? "" : null }), " ", label);

function searchBox() {
  const { wanted } = finding.held;
  const repos = threads.projects(state.docs, wanted.projects);
  const chosen = threads.filters(wanted, now(), clock);
  return h("form", { id: "find", role: "search" },
    h("div", { class: "box" },
      h("input", { id: "box", type: "search", placeholder: "Words, “a phrase”, or a time: last week, 22 Dec", "aria-label": "Search the threads by words or a time", autocomplete: "off", value: state.box }),
      h("button", { type: "submit" }, "Find")),
    chosen.length ? h("p", { class: "chips" }, chosen.map((f) => h("button", { type: "button", "data-row": f.id, "data-drop": f.id, "aria-label": `Remove the filter: ${f.says}` }, f.says, " ✕"))) : null,
    fold("filters", "Filters",
      repos.length ? h("fieldset", { "data-part": "projects" }, h("legend", null, "Project"), repos.map((p) => choice("projects", p, wanted.projects.includes(p), p))) : null,
      h("fieldset", { "data-part": "changes" }, h("legend", null, "What it changed"), Object.entries(threads.CHANGES).map(([kind, label]) => choice("changes", kind, wanted.changes.includes(kind), label))),
      h("fieldset", { "data-part": "decided" }, h("legend", null, "Decisions"), choice("decided", "decided", wanted.decided, "Decisions only"))));
}

/** Whether a thread has changed since the list was read, and could be in it. */
const isOld = ({ shown, mark }) => threads.newest(state.docs) > mark.newest && (shown.to === null || shown.to > mark.at);

function threadsView() {
  const { held } = finding;
  if (!held.begun) finding.search();
  const { shown, pages, busy, why, wanted } = held;
  const days = shown ? threads.rows(pages, shown, state.docs, held.mark.at, now()) : [];
  const other = shown && shown !== wanted;
  const asked = shown ? threads.says(shown, now(), clock) : "";
  return [
    h("h2", null, "Threads ", h("small", null, "every question and conversation, the newest first"), " ", signedIn() ? h("small", null, h("a", { href: "#new" }, "New chat")) : null),
    searchBox(),
    askView(shown && !busy && !why && !days.length),
    unsentView(),
    chat.refused("home") ? h("p", { class: "failed", role: "alert", "data-part": "refused" }, "▲ ", chat.refused("home"), " ", h("a", { href: "#new" }, "Your text is kept")) : null,
    why ? h("p", { class: "failed", role: "alert", "data-part": "why" }, "▲ ", why, other ? " This is still the list of the search before. " : " ", h("button", { type: "button", "data-again": "" }, "Try again")) : null,
    h("p", { class: "quiet busy", role: "status", "data-part": "busy" }, busy ? "Searching…" : ""),
    shown && !busy && !why && isOld(held) ? h("p", { "data-part": "new" }, h("button", { type: "button", "data-again": "" }, "Something has changed since. Show it")) : null,
    days.map((d) => h("section", { class: "day", "data-part": d.id }, h("h3", null, d.day), h("ol", { class: "card list rows" }, d.rows.map(listRow)))),
    shown && !days.length ? h("p", { class: "empty card", "data-part": "none" }, asked ? `Nothing was found. Searched for: ${asked}.` : "There is no thread yet.") : null,
    finding.goesOn() ? h("p", { "data-part": "more" }, h("button", { type: "button", "data-more": "", disabled: busy ? "" : null }, shown.around ? "Show more around it" : "Show more")) : null,
  ];
}

const ownDoc = (id) => state.docs[`doc.owner.thread.${id}`];

const bodies = threads.bodies(() => state.docs, async (id) => {
  const answer = await fetch(`api/threads/${id}`);
  if (!answer.ok) throw new Error("The thread could not be read.");
  return answer.json();
}, () => drawing.soon());

function loadWords(id) {
  const doc = ownDoc(id);
  if (!threads.missing(doc)) return null;
  const { why } = bodies.read(doc);
  return why ? h("p", { class: "failed" }, why, " ", h("button", { type: "button", "data-words": id }, "Try again"))
    : h("p", { class: "quiet" }, "Reading the thread…");
}

/** The thread that is open, with what was read of it beyond its document. */
function opened(id, goal) {
  if (state.thread?.id !== id || state.thread.goal !== goal) state.thread = { id, goal, read: null, busy: null, why: null, begun: false };
  const t = state.thread;
  if (drawn !== location.hash) {
    [state.aim, state.next] = [goal ?? state.next, null];
    // Opened again, what could not be read is asked for again.
    if (t.why && !t.read) Object.assign(t, { begun: false, why: null });
  }
  const doc = ownDoc(id);
  const words = loadWords(id);
  if (words) {
    t.shown = threads.joined(t.pending ?? t.read, null);
    return { t, doc, words, shown: t.shown };
  }
  const has = doc && !doc.cut && (!goal || doc.messages?.some((m) => m.id === goal));
  // Its document has only the newest messages, and a long text in it can be cut.
  const from = goal ?? (doc ? threads.edge(threads.joined(null, doc), "newer") : null);
  if (!has && from && !t.begun) {
    t.begun = true;
    readPlace(t, from);
  }
  t.shown = threads.joined(t.read, doc);
  return { t, doc, shown: t.shown };
}

/** Read the messages around `message`, or those on one side of it. */
async function readPlace(t, message, way = null, before = null) {
  // Keep the anchor visible while the document's words load. Only a successful
  // reply commits history, so a failed first read still follows the live document.
  Object.assign(t, { busy: way ?? "all", pending: before, why: null, failed: null });
  try {
    const got = await ask(threads.place(t.id, message, way));
    t.read = way ? threads.grown(before, got, message, way) : got;
    if (way && t.read[way] && t.read.messages.length === before.messages.length) {
      t.why = `The next message is too long to be shown here. The command hgl-ai thread show ${t.id} shows it.`;
    }
  } catch (e) {
    t.why = String(e.message ?? e);
    t.failed = [message, way, before];
  }
  t.pending = null;
  t.busy = null;
  if (state.thread !== t) return;
  if (way === "older") drawAbove();
  else draw(true, state.aim ? 0 : undefined);
}

function readOn(way) {
  const t = state.thread;
  const from = t.shown && threads.edge(t.shown, way);
  if (t.busy || !from) return;
  readPlace(t, from, way, t.shown);
  draw(true);
}

/** Draw older messages above the first one, which stays where the reader has it. */
function drawAbove() {
  const first = document.querySelector("#messages > [data-row]");
  const at = depth(first) - scrollY;
  draw(true, 0);
  if (first?.isConnected) scrollBy({ top: depth(first) - scrollY - at, behavior: "instant" });
}

/** Why a thread has no message here. That it is not there is said only where that is known. */
function noMessage(t, doc) {
  if (t.busy) return "Reading the thread…";
  if (doc) return "It has no message.";
  const { lost, sources } = state.status;
  return t.why || lost || sources["doc.owner.thread."] ? "The thread could not be read." : "The hub has no such thread.";
}

const VIA = { page: "on this page", slack: "in Slack", terminal: "in the terminal" };

// It holds no list under the pointer (smooth.js): what is said next comes below it.
const messageView = (m, goal) =>
  h("li", { class: [m.sender === "owner" && "you", goal && m.id === goal && "goal"].filter(Boolean).join(" ") || null, "data-row": m.id ?? `${m.at} ${m.sender}` },
    h("small", { "data-free": "" }, [chats.speaker(state.docs, m.sender), m.model, VIA[m.via], clock(m.at)].filter(Boolean).join(", ")),
    m.unknown ? h("p", null, badge("", "I don't know")) : m.asks_back ? h("p", null, badge("", "Asks you back")) : null,
    rich(m.body, linked),
    m.left_out ? h("small", null, "Pasted text was left out here.") : null,
    m.links?.length ? h("small", null, "From: ", m.links.map((x, i) => [i ? ", " : "", recordLink(x.to, x.text || x.to)])) : null);

/** A proposal's card between the messages. As a message it holds no list under the pointer. */
const cardInThread = (p) => h("li", { class: "act", "data-row": p.row }, proposalCard(p, { "data-free": "" }));

const further = (t, shown, way) => {
  if (!shown[way]) return null;
  if (!threads.edge(shown, way)) return h("p", { class: "quiet", "data-part": way }, `${shown[way]} ${way} not shown.`);
  return h("p", { "data-part": way }, h("button", { type: "button", "data-read": way, disabled: t.busy ? "" : null }, t.busy === way ? "Reading…" : `${some(shown[way], `${way} message`)}: show more`));
};

function threadView({ thread: id, message: goal }) {
  const { t, doc, shown, words } = opened(id, goal);
  const { open, over } = model.questions(state.docs, state.status);
  const q = [...open, ...over].find((x) => x.id === id);
  const decisions = doc?.decisions ?? [];
  const rows = threads.placed(shown, cards().all.filter((p) => p.thread === id));
  return [
    h("p", null, h("a", { href: "#threads" }, "← Threads")),
    q ? h("div", { class: "cards" }, questionCard(q, true)) : h("h2", { class: "title" }, doc ? prose(doc.title) : id, " ", h("small", null, doc ? about(doc) : "")),
    decisions.length ? h("section", { class: "cards", "data-part": "decisions" }, h("h2", null, "Decided here"),
      h("ul", { class: "card list" }, decisions.map((d) => h("li", { "data-row": `decision ${d.id}` }, d.message ? threadLink(id, d.message, d.line) : d.line, " ", h("small", null, clock(d.at)), decisionNotes(d))))) : null,
    h("section", { class: "cards", "data-part": "messages" }, h("h2", null, "Messages"),
      t.why ? h("p", { class: "failed", role: "alert", "data-part": "why" }, "▲ ", t.why, " ", t.failed ? h("button", { type: "button", "data-retry": "" }, "Try again") : null) : null,
      words,
      further(t, shown, "older"),
      rows.length ? h("ol", { class: "thread", id: "messages" }, rows.map((r) => (r.card ? cardInThread(r.card) : messageView(r.message, goal))))
        : words ? null : h("p", { class: "empty card" }, noMessage(t, doc)),
      further(t, shown, "newer"),
      doc ? chatEnd(doc) : null),
  ];
}

const VIEWS = {
  "#themes": themesView, "#threads": threadsView,
  "#questions": questionsView, "#active": activeView, "#queue": queueView, "#landed": landedView, "#health": healthView, "#accounts": accountsView, "#rules": rulesView, "#ways": waysView, "#deputy": deputyView,
};

/** The view that the address names. */
function view(hash) {
  if (hash !== "#questions") bodies.search([], 0);
  const key = /^#task\/(.+)$/.exec(hash)?.[1];
  if (key) {
    readTimeline(decodeURIComponent(key));
    readTurns(decodeURIComponent(key));
    return taskView(decodeURIComponent(key));
  }
  const place = threads.addressed(hash);
  if (place) return threadView(place);
  const fresh = /^#new(?:\/([qc]-[0-9a-f]{8}))?$/.exec(hash);
  if (fresh) return newView(fresh[1] ?? null);
  return VIEWS[hash]?.() ?? tasksView();
}

// ---- Drawing --------------------------------------------------------------------------

/** The address whose view is drawn; `null` before the first. */
let drawn = null;
let composing = false;
let pointer = null;
/** What the reader was at when the last change left something for later. */
let held = null;

const drawing = pace(draw, () => state.status?.draw_ms ?? 1000);
const still = matchMedia("(prefers-reduced-motion: reduce)");
const glide = () => (still.matches ? 0 : state.status?.glide_ms ?? 300);

/** To the row that the reader asked for, once it is there. */
function aim() {
  // Until its answer has come the list is still the one before.
  if (!state.aim || (drawn === "#threads" && finding.held.busy)) return;
  const row = document.getElementById("main").querySelector(`[data-row="${CSS.escape(state.aim)}"]`);
  if (!row) return;
  state.aim = null;
  row.scrollIntoView({ block: "center", behavior: "instant" });
  scrolled = scrollY;
}

/** Another view begins at its top, but the list of threads where the reader left it. */
function begin() {
  window.scrollTo(0, location.hash === "#threads" ? state.listAt : 0);
  // The page did that: it is no step back of the reader.
  scrolled = scrollY;
}

/** Draw at once, and only what is not there already. `own`: the reader did it, and waits for it.
 *  `ms`: how long a movement takes. */
function draw(own = false, ms = glide()) {
  // What is being composed with an input method would be lost.
  if (composing) return;
  const main = document.getElementById("main");
  const wrong = alerts();
  const first = !state.status || (reading() && drawn === null);
  const next = first ? null : h("main", null, view(location.hash));
  const said = !next || (main.childNodes.length === next.childNodes.length && [...next.childNodes].every((n, i) => n.isEqualNode(main.childNodes[i])));
  const above = document.getElementById("alerts");
  const warned = above.textContent === wrong.join("");
  const warn = () => { if (!warned) above.replaceChildren(...wrong.map((text) => h("p", null, text))); };
  const page = threads.addressed(location.hash) ? "#threads"
    : ["#themes", "#questions", "#threads", "#landed", "#health", "#accounts", "#rules", "#ways", "#deputy"].includes(location.hash) ? location.hash : "#";
  for (const link of document.querySelectorAll("nav a")) {
    if (link.getAttribute("href") === page) link.setAttribute("aria-current", "page");
    else link.removeAttribute("aria-current");
  }
  if (!next || drawn !== location.hash) {
    warn();
    if (next) {
      const before = drawn;
      main.replaceChildren(...next.childNodes);
      [drawn, held] = [location.hash, null];
      // A page that is loaded again keeps its place by the browser.
      if (before !== null) begin();
    }
  } else if (said && warned) held = null;
  else {
    document.documentElement.style.setProperty("--glide", `${ms}ms`);
    const focus = document.activeElement;
    const hold = own ? null : holding(main, pointer);
    held = change(main, next, hold, ms, warn) ? hold : null;
    // An element that had to be moved lost it.
    if (focus !== document.activeElement && focus?.isConnected) focus.focus({ preventScroll: true });
    if (pointer) read(pointer);
  }
  syncBoxes();
  aim();
  connection(wrong);
  document.dispatchEvent(new CustomEvent("drawn"));
}

/** In the header: whether what is shown is what is. */
function connection(wrong) {
  const live = document.getElementById("live");
  const ok = !wrong.length && !reading();
  live.dataset.ok = ok ? "yes" : wrong.length ? "no" : "wait";
  const said = !ok ? (wrong.length ? "Not live" : "Reading the hub…") : held ? "Live, but where you are waits until you leave it" : "Live";
  if (live.textContent !== said) live.textContent = said;
  live.title = `Changes are drawn at most every ${(state.status?.draw_ms ?? 1000) / 1000} s`;
}

/** Draw what had to wait, once the reader has left it. */
function left() {
  if (held && released(held, holding(document.getElementById("main"), pointer))) drawing.now();
}
for (const kind of ["pointermove", "pointerdown", "pointerup", "pointercancel"]) {
  document.addEventListener(kind, (e) => {
    // A finger is somewhere only while it touches.
    const away = e.pointerType !== "mouse" && kind !== "pointermove" && kind !== "pointerdown";
    pointer = away ? null : { x: e.clientX, y: e.clientY };
    read(pointer ?? undefined);
    left();
  });
}
document.documentElement.addEventListener("pointerleave", () => { pointer = null; left(); });
document.addEventListener("selectionchange", left);
document.addEventListener("focusout", () => setTimeout(left));

document.addEventListener("input", (e) => {
  const { draft, field, role } = e.target.dataset;
  if (role) {
    const others = drafts[draft].roles.filter((r) => r !== role);
    drafted(draft, { roles: e.target.checked ? [...others, role] : others });
  } else if (draft) {
    drafted(draft, { [field]: e.target.value });
    if (field === "choice") { tries.delete(draft); draw(true); }
  }
  const { say, model: answers, keep } = e.target.dataset;
  if (say) {
    const was = chat.loose(say);
    chat.change(say, { text: e.target.value });
    if (chat.loose(say) !== was) draw(true);
  }
  if (answers || keep) {
    chat.change(answers ?? keep, answers ? { model: e.target.value } : { keep: e.target.checked });
    draw(true);
  }
  if (e.target.id === "box") {
    state.box = e.target.value;
    // Emptied, as by the browser's own button for that.
    if (!state.box && finding.held.wanted.words) submit();
  }
  const { filter } = e.target.dataset;
  if (filter) {
    const { wanted } = finding.held;
    const { value, checked } = e.target;
    search({ ...wanted, [filter]: filter === "decided" ? checked : checked ? [...wanted[filter], value] : wanted[filter].filter((x) => x !== value) });
  }
  if (e.target.id !== "words") return;
  state.words = e.target.value;
  draw(true);
});
document.addEventListener("click", (e) => {
  const { send: id, tap, card, face } = e.target.dataset ?? {};
  if (id) reply(id);
  else if (tap) taps.tap(tap, card, face);
  else if (e.target.dataset?.way) wayTap(e.target);
  const button = e.target.closest?.("button");
  if (!button) return;
  const { around, line, drop, again, more, retry, read: way } = button.dataset;
  const { put: where, resend, unsend, askAgain: into, of, ask: asks } = button.dataset;
  if (where) put(button.dataset);
  if (resend !== undefined) chat.run();
  if (unsend) chat.unsend(unsend);
  if (into) askAgain(into, of);
  if (asks !== undefined) askSought();
  if (around) {
    // All that happened then, so no other filter stays.
    [state.box, state.sought, state.aim] = ["", "", line];
    document.getElementById("box").value = "";
    search({ ...threads.ALL, around });
  }
  if (drop) search(threads.filters(finding.held.wanted, now(), clock).find((f) => f.id === drop).without);
  if (again !== undefined) {
    if (finding.held.why) finding.again();
    else finding.search();
    draw(true);
  }
  if (more !== undefined) goOn();
  if (way) readOn(way);
  const { words } = button.dataset;
  if (words) {
    bodies.retry(ownDoc(words));
    draw(true);
  }
  if (button.dataset.retrySearch !== undefined) {
    for (const q of model.questions(state.docs, state.status).over) bodies.retry(ownDoc(q.id));
    draw(true);
  }
  if (retry !== undefined && state.thread.failed) {
    readPlace(state.thread, ...state.thread.failed);
    draw(true);
  }
});
document.addEventListener("submit", (e) => {
  if (e.target.id !== "find") return;
  e.preventDefault();
  submit();
});
// A line break is a line break. With Ctrl or Cmd it sends.
document.addEventListener("keydown", (e) => {
  if (e.key !== "Enter" || !(e.ctrlKey || e.metaKey) || !e.target.dataset?.say) return;
  e.preventDefault();
  document.querySelector(`[data-put="${CSS.escape(e.target.dataset.say)}"]`)?.click();
});
let scrolled = 0;
document.addEventListener("scroll", () => {
  const [up, down] = [scrollY < scrolled, scrollY > scrolled];
  scrolled = scrollY;
  if (drawn === "#threads") state.listAt = scrollY;
  if (down) {
    fills = 0;
    fill();
  }
  // Older messages come as the reader goes back.
  const older = up && !state.thread?.why && document.querySelector('[data-read="older"]');
  if (older && inWindow(older)) readOn("older");
}, { passive: true });
/** What else the page has of a user who is gone. */
function forget() {
  taps.clear();
  state.answered = null;
}
onSession(() => {
  const user = signedIn();
  if (user && mine.belongs(user.id)) forget();
  if (user) chat.belongs(user.id);
  draw(true);
  chat.run();
});
onSignOut(() => {
  mine.clear();
  chat.clear();
  forget();
});
for (const [name, on] of [["compositionstart", true], ["compositionend", false]]) {
  document.addEventListener(name, () => { composing = on; draw(); });
}
window.addEventListener("hashchange", () => draw(true));
const checkStream = listen(() => new EventSource("api/live/v2"), Date.now, setTimeout,
  () => (state.status?.beat_seconds ?? 10) * 1000, receive, (since) => {
    state.lost ??= since;
    drawing.soon();
  });
setInterval(tick, 1000);
