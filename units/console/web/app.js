import * as model from "./model.js";
import { change, holding, pace, released } from "./smooth.js";
import { canSignIn, onSession, onSignOut, send, signedIn } from "./session.js";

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

const state = { docs: {}, status: null, offset: 0, heard: 0, lost: null, timeline: null, past: null, words: "" };
const now = () => Date.now() + state.offset;
const { list, some } = model;
const timed = (ms, from) => model.clock(ms, from, state.status?.weekday_days ?? 6);
const clock = (stamp) => timed(typeof stamp === "number" ? stamp : model.time(stamp), now());

// ---- The connection -------------------------------------------------------------------

function connect() {
  const source = new EventSource("api/live");
  source.onmessage = (e) => {
    const update = JSON.parse(e.data);
    if (update.all) state.docs = {};
    state.offset = model.time(update.now) - Date.now();
    [state.heard, state.lost] = [Date.now(), null];
    if (update.status) state.status = update.status;
    for (const [name, doc] of Object.entries(update.docs ?? {})) {
      if (doc === null) delete state.docs[name];
      else state.docs[name] = doc;
    }
    drawing.soon();
  };
  // The browser connects again by itself, unless the answer was no stream at all.
  source.onerror = () => {
    state.lost ??= state.heard || Date.now();
    if (source.readyState === EventSource.CLOSED) setTimeout(connect, 5_000);
    drawing.soon();
  };
}

/** A connection can die without an error, as when a laptop sleeps. */
function listen() {
  const beat = (state.status?.beat_seconds ?? 10) * 1000;
  if (state.heard && Date.now() - state.heard > 3 * beat) state.lost ??= state.heard;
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
const MARKS = { work: "work", good: "good", bad: "bad" };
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

const workers = (row) =>
  row.workers.map((w) => h("div", null, w.who, h("small", null, [w.does, w.host && `on ${w.host}`].filter(Boolean).join(", "))));

/** Text with what stands in backticks set as code. */
const prose = (says) => says.split("`").map((t, i, all) => (i % 2 && i < all.length - 1 ? h("code", null, t) : t));

/** Text of several lines, with blocks of code. */
const rich = (says) => says.split(/^```.*\n?/m).map((t, i) => (!t.trim() ? null : i % 2 ? h("pre", null, t.trimEnd()) : h("p", null, prose(t.trim()))));

/** What is open stays so when the page is drawn again. */
const unfolded = new Set();
const fold = (key, label, ...inside) =>
  h("details", { "data-key": key, open: unfolded.has(key) ? "" : null }, h("summary", null, label), ...inside);
document.addEventListener("toggle", (e) => {
  const key = e.target.dataset?.key;
  if (key) unfolded[e.target.open ? "add" : "delete"](key);
}, true);

/** The parts of the way, those behind the task and the one it is on marked. */
const way = (row) =>
  h("span", { class: "way", role: "img", "aria-label": row.part === null ? "Its place on the way is not stated" : `Part ${row.part + 1} of ${model.WAY.length}: ${model.WAY[row.part]}` },
    model.WAY.map((_, i) => h("i", { class: row.part === null || i > row.part ? null : i < row.part ? "done" : "on" })));

/** What a person does about a task. Why one is blocked is in no document: its issue may say it. */
const asksFor = (row) => [
  row.act ? h("small", null, row.act) : null,
  row.blocked ? h("small", null, "Why is not stated here", row.issue ? [", see ", a(row.issue, "its issue")] : "") : null,
];

const taskRow = (row) =>
  h("li", { class: row.person ? "person" : null, "data-row": row.key },
    h("div", null, h("a", { href: `#task/${row.key}` }, prose(row.title)), " ", h("small", null, row.area || row.repo)),
    h("div", null, way(row),
      figure("b", row.person ? "● " : "", row.step, row.says),
      asksFor(row),
      row.detail ? h("small", { title: row.detail }, row.detail) : null),
    h("span", { title: clock(row.since) }, model.ago(row.since, now(), LEAST)));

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
      h("ul", null, p.rows.slice(0, most).map((r) => h("li", { title: `${r.name}, ${clock(r.since)}`, "data-row": r.name }, a(r.pr?.url ?? r.issue, prose(r.title)))),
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
function statusView({ active, queue }, day, open) {
  const calls = model.forPerson(state.docs, active, open);
  const { signIns, tasks: persons } = calls;
  const waiting = active.filter((r) => !r.person && r.waits);
  const working = active.filter((r) => !r.person && !r.waits).length;
  const runs = model.runs(state.docs, state.status).filter((r) => r.live).length;
  const silent = model.services(state.docs, now()).filter((s) => s.silent);
  const fact = (name, ...value) => [h("dt", null, name), h("dd", null, value)];
  return h("section", { id: "status" },
    h("h2", null, working ? "Work is moving. " : "No task is being worked on. ",
      model.calls(calls)),
    h("dl", null,
      fact("Moving", `${some(working, "task")} in work, ${some(runs, "build or test run", "builds and test runs")} going. `, day ? landedSays(day) : "Nothing has landed lately."),
      waiting.length ? fact("Waiting", `${some(waiting.length, "task")}: ${list(model.waits(waiting).map(([what, n]) => `${n} ${what}`))}.`) : null,
      fact("Next", queue.length ? [links(queue.slice(0, 1)), queue.length > 1 ? `Then ${queue.length - 1} more in the queue.` : ""] : "The queue is empty."),
      open.length ? fact("You", `${some(open.length, "question")}. `,
        open.some((q) => q.holds) ? `${some(open.filter((q) => q.holds).length, "of them holds", "of them hold")} up a task. ` : "",
        // Last, so that nothing stands behind a time that counts.
        `The oldest was asked ${model.when(open.map((q) => q.since).sort()[0], now())}.`) : null,
      signIns.length ? fact("Sign-in", signIns.map((s) => h("div", { "data-row": s.name }, `${s.act}.`))) : null,
      persons.length ? fact("For a person", persons.slice(0, 3).map((r) => h("div", { "data-row": r.key }, h("a", { href: `#task/${r.key}` }, prose(r.title)), " ", h("small", null, r.act))), persons.length > 3 ? `And ${persons.length - 3} more.` : "") : null,
      silent.length ? fact("Silent", h("a", { href: "#health" }, some(silent.length, "service")), ": ",
        list([...silent.slice(0, 3).map((s) => `${s.unit} on ${s.host} since ${clock(s.silent)}`), ...(silent.length > 3 ? [`${silent.length - 3} more`] : [])]), ".") : null));
}

/** What the reader has chosen and written, by question. It outlives a sign-in in this
 *  tab, and ends with a sign-out: the next one to sign in here can be somebody else. */
const drafts = JSON.parse(sessionStorage.getItem("drafts") ?? "{}");
function drafted(id, change) {
  if (change) drafts[id] = { ...drafts[id], ...change };
  else delete drafts[id];
  sessionStorage.setItem("drafts", JSON.stringify(drafts));
}
/** What became of the last try, by question: `busy`, or `why` it failed. */
const tries = new Map();

const pick = (q, value, ...says) => {
  const id = `${value} ${q.id}`.replaceAll(" ", "-");
  return h("label", { for: id }, h("input", { type: "radio", id, name: q.id, value, "data-draft": q.id, "data-field": "choice", checked: drafts[q.id]?.choice === value ? "" : null }), " ", ...says);
};

/** Its text is a property and not in the markup, so writing does not draw the page again. */
function field(q, name, label, most = null) {
  const box = h("textarea", { id: `${name}-${q.id}`, rows: "2", maxlength: most, "data-draft": q.id, "data-field": name });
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
  const ended = (what) => { tries.set(id, what); draw(true); };
  if (why) return ended({ why });
  const out = { why: LEFT };
  if (!signedIn()) return ended(out);
  ended({ busy: true });
  try {
    const { error } = await send(`api/threads/${id}/answer`, said);
    // Taken and not recorded yet: it can still be refused, so what was written stays.
    if (error) return ended({ why: error });
    // The button stays off until the question's own record says that it is answered.
    drafted(id);
    state.answered = { id, asks: q.asks };
    draw(true);
  } catch (e) {
    if (e.status === 401) ended(out);
    else if (e.status) ended({ why: e.message });
    else ended({ why: `The console did not reply, so it is not known whether your answer was recorded (${e.message}). If this card stays open, send it again.` });
  }
}

/** One question as a card. A signed-in reader answers an open one on it. */
function questionCard(q) {
  const mine = q.open && signedIn();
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
      h("li", { class: o.best ? "best" : null }, mine ? pick(q, `option ${o.label}`, says(o)) : says(o)))) : null,
    mine ? h("ul", { class: "options" }, q.options.length ? h("li", null, pick(q, "reject", "None of these")) : null, h("li", null, pick(q, "other", "Something else"))) : null,
    q.answer ? h("p", null, h("b", null, "Your answer: "), prose(q.answer)) : null,
    q.became.length ? h("ol", { class: "became" }, q.became.map((b) => h("li", { class: b.bad ? "bad" : null }, b.bad ? "▲ " : "", prose(b.says), b.at === null ? "" : h("small", null, ` ${clock(b.at)}`)))) : null,
    q.ended ? h("p", null, h("b", null, q.ended)) : null,
    q.messages.length ? fold(`thread ${q.id}`, `The thread, ${some(q.messages.length + q.older, "message")}`,
      q.older ? h("p", { class: "quiet" }, `${q.older} older not shown.`) : null,
      h("ol", { class: "thread" }, q.messages.map((m) => h("li", { class: m.who === "You" ? "you" : null }, h("small", null, `${m.who}, ${clock(m.at)}`), rich(m.says))))) : null,
    q.open ? answering(q) : null);
}

/** An answered card leaves the first screen, so that says where it went. */
const answeredNote = () =>
  state.answered ? h("p", { class: "quiet", role: "status" }, "✓ Your answer is recorded: ", prose(state.answered.asks), " ", h("a", { href: "#questions" }, "What comes of it")) : null;

function questionsView() {
  const { open, over } = model.questions(state.docs, state.status);
  const shown = model.found(over, state.words);
  return [
    h("section", { class: "cards" }, h("h2", null, "Open questions ", h("small", null, open.length ? `${open.length}, those that hold up a task first` : "")),
      open.length ? open.map(questionCard) : h("p", { class: "empty card" }, "No question waits for you.")),
    h("section", { class: "cards" }, h("h2", null, "Answered and closed ", h("small", null, String(over.length))),
      over.length ? h("input", { id: "words", type: "search", placeholder: "Find by words", "aria-label": "Find by words", value: state.words }) : null,
      shown.length ? shown.map(questionCard) : h("p", { class: "empty card" }, over.length ? "None has these words." : "None yet.")),
  ];
}

// ---- How you work

const RULES = "doc.rules.rules";
/** The draft of a line that is not there yet. A line's own draft is `way-` and its id. */
const NEW = "new-way";
const draftOf = (id) => (id ? `way-${id}` : NEW);

/** The earlier versions are read again when the lines change. What was read stays until then. */
async function readPast() {
  const of = JSON.stringify(state.docs[RULES]?.ways ?? {});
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
  const ended = (what) => { tries.set(key, what); draw(true); };
  if (!signedIn()) return ended({ why: LEFT });
  ended({ busy: true });
  try {
    const { error } = await send(`api/ways/${encodeURIComponent(id)}`, { shown, line });
    // Unit owner has it and can still refuse it, so what was written stays.
    if (error) return ended({ why: error });
    drafted(key);
    ended({ taken: true });
  } catch (e) {
    if (e.status === 401) ended({ why: LEFT });
    else if (e.status) ended({ why: e.message });
    else ended({ why: `The console did not reply, so it is not known whether your change was made (${e.message}). If the line stays as it was, try again.` });
  }
}

/** Send what is written. What was changed meanwhile is shown first: `shown` is what stands now. */
function sendWay(id, shown) {
  const key = draftOf(id);
  const draft = drafts[key];
  const ended = (what) => { tries.set(key, what); draw(true); };
  if (!id) {
    // A try whose reply was lost can have made it.
    if (!state.docs[RULES]?.ways?.[draft.id]) return written(draft.id, null);
    drafted(key);
    return ended({ taken: true });
  }
  if (JSON.stringify(shown) !== JSON.stringify(draft.shown)) {
    drafted(key, { shown });
    return ended({ why: "Nothing was sent: somebody changed this line meanwhile. It is shown above as it is now. Send again if your words are to replace it." });
  }
  return written(id, shown);

  function written(to, was) {
    const { line, why } = model.way(draft);
    return why ? ended({ why }) : changeWay(to, was, line, key);
  }
}

/** A tap on one of the page's buttons. What the card showed is what the change is made of. */
function wayTap(button) {
  const { way: what, line } = button.dataset;
  const card = button.closest("[data-shown]");
  const { id } = card.dataset;
  const shown = JSON.parse(card.dataset.shown);
  const key = draftOf(id);
  if (tries.get(key)?.busy) return;
  if (what === "send") return sendWay(id, shown);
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
  h("button", { type: "button", class: main ? null : "plain", id: `${what}-${draftOf(id)}${line ? `-${of}` : ""}`, "data-way": what, "data-line": line && JSON.stringify(line), disabled: busy || off ? "" : null }, label);

/** What is written of a line, and whom it is for. */
function wayForm(id, busy) {
  const key = draftOf(id);
  const { roles } = drafts[key];
  return [
    field({ id: key }, "text", `The line, at most ${model.MOST_CHARS} characters`, model.MOST_CHARS),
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
  thread ? ["Said in ", thread.question ? h("a", { href: "#questions" }, prose(thread.title || thread.id)) : prose(thread.title || thread.id), thread.title ? h("small", null, ` ${thread.id}`) : "", at === null ? "" : `, ${clock(at)}`, "."]
    : `The thread is not stated${at === null ? "" : `, said ${clock(at)}`}.`);

/** The earlier versions of a line. Each can be put back with a tap, unless `off`. */
const versions = (id, all, busy, off = false) => h("ol", { class: "versions" }, all.map((v, i) =>
  h("li", null, h("b", null, prose(v.text)), wayFacts(v), v.from === null ? null : h("small", null, `Held from ${clock(v.from)}`),
    signedIn() && !v.same ? h("div", { class: "answer" }, wayButton(id, "back", "Put it back", { busy, off, line: v.line, of: i })) : null)));

const shownAs = (id, line) => ({ "data-id": id, "data-shown": JSON.stringify(line) });

function wayCard({ id, line, text, earlier, ...facts }) {
  const { busy } = tries.get(draftOf(id)) ?? {};
  return h("li", { class: "card ask", "data-row": id, ...shownAs(id, line) },
    h("h3", null, prose(text)), wayFacts(facts),
    wayEnd(id, wayButton(id, "edit", "Correct it", { busy }), " ", wayButton(id, "out", "Take it out", { busy })),
    earlier.length ? fold(`way ${id}`, some(earlier.length, "earlier version"), versions(id, earlier, busy)) : null);
}

function goneCard({ id, out, earlier }, full) {
  const { busy } = tries.get(draftOf(id)) ?? {};
  return h("li", { class: "card ask", "data-row": id, ...shownAs(id, null) },
    h("p", null, h("small", null, out === null ? "Taken out" : `Taken out ${clock(out)}`)),
    versions(id, earlier, busy, full), wayEnd(id));
}

function waysView() {
  readPast();
  const { status, past } = state;
  const wrong = status.sources[RULES] || (status.refused.includes(RULES) && "they are not what their contract says");
  if (wrong) return [h("section", { class: "cards" }, h("h2", null, "How you work"), h("p", { class: "empty card" }, `The lines cannot be shown: ${wrong}`))];
  const { lines, gone, full } = model.ways(state.docs, past?.lines);
  const cap = full ? `All ${model.MOST_WAYS} lines are in use. Take one out before you add another or put one back.` : `${lines.length} of at most ${model.MOST_WAYS} lines are in use.`;
  return [
    h("section", { class: "cards", "data-part": "lines" }, h("h2", null, "How you work ", h("small", null, String(lines.length))),
      h("p", { class: "quiet" }, "Each line goes whole into every turn of the roles that it is for. A change is one tap. It holds from each role's next turn, and you can take it back here."),
      signedIn() ? null : h("p", { class: "quiet" }, canSignIn() ? [h("a", { href: "signin" }, "Sign in"), " to change a line."] : "This page cannot take a change: no sign-in is set up."),
      lines.length ? h("ul", { class: "ways" }, lines.map(wayCard)) : h("p", { class: "empty card" }, "There is no line yet.")),
    h("section", { class: "cards", "data-part": "new", ...shownAs("", null) }, h("h2", null, "Add a line"), h("p", { class: full ? null : "quiet" }, full ? "▲ " : "", cap),
      wayEnd("", wayButton("", "new", "Add a line", { off: full, main: true }))),
    gone.length ? h("section", { class: "cards", "data-part": "gone" }, h("h2", null, "Taken out ", h("small", null, String(gone.length))),
      h("ul", { class: "ways" }, gone.map((g) => goneCard(g, full)))) : null,
    past?.why ? h("p", { class: "empty card" }, `The earlier versions cannot be read: ${past.why}`) : past?.lines ? null : h("p", { class: "quiet" }, "Reading the earlier versions…"),
  ];
}

const allowance = (x) =>
  h("li", { class: "card", "data-row": x.id },
    h("div", { class: "ends" }, h("b", null, x.name), figure("strong", x.main ? `${Math.round(x.main.used)}%` : "")),
    x.main ? [
      bar(x.main.used, x.pace, x.spent),
      h("small", null, [x.main.name, x.pace !== null && `${x.pace}% would last`].filter(Boolean).join(", ")),
      h("small", null, x.main.resets ? `resets ${clock(x.main.resets)}` : "reset not stated"),
    ] : h("small", null, "No window is stated."),
    x.others.length ? h("small", null, x.others.map((w) => `${w.name} ${Math.round(w.used)}%`).join(", ")) : null,
    x.spent ? h("small", { class: "bad" }, x.until ? `✕ Spent until ${clock(x.until)}` : "✕ Its limit is reached")
      : x.soon ? h("small", { class: "warn" }, `▲ Spent by ${clock(x.soon)} at this pace`) : null,
    h("small", null, x.workers ? some(x.workers, "worker") : "no worker"));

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

const silence = (m) => h("small", { class: "warn" }, `▲ Silent since ${clock(m.at)}`);

/** Below the figure of the hub's store: its level, and its time where it is old. */
const storeSays = (s) => [h("small", { class: s.mark || null }, s.level), s.old ? h("small", { class: "warn" }, `▲ Old, read ${clock(s.old)}`) : null];

const machine = (m) => {
  const used = (name, x) => x ? h("div", null, h("div", { class: "ends" }, h("small", null, name, x.says ? ` ${x.says}` : ""), figure("span", share(x.share))), bar(x.share, null, false)) : null;
  const figures = [used("CPU", m.cpu), used("Memory", m.memory), ...m.disks.map((d) => used(d.name, d.used))].filter(Boolean);
  return h("li", { class: "card", "data-row": m.host }, h("b", null, m.host),
    m.silent ? silence(m) : figures.length || m.store ? figures : h("small", null, "It states no figure."),
    m.store ? [h("div", { class: "ends" }, h("small", null, `Hub's store ${m.store.says}`), figure("span", share(m.store.share))),
      bar(m.store.share, null, m.store.mark === "bad"), storeSays(m.store)] : null);
};

function machinesView() {
  const all = model.machines(state.docs, now());
  return h("section", { class: "late", "data-part": "machines" }, h("h2", null, "Machines ", h("small", null, all.length ? h("a", { href: "#health" }, "all figures, and the past") : "")),
    all.length ? h("ul", { class: "strip" }, all.map(machine)) : h("p", { class: "empty card" }, "No machine has stated its load."));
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
    cell("load of 1, 5, 15 min", null, m.loads),
    cell("read", { class: "nowrap" }, clock(m.at)));
};

function loadView() {
  const all = model.machines(state.docs, now());
  // Only the hub's machine has it: no column where none states it.
  const stores = all.some((m) => m.store);
  return h("section", null, h("h2", null, "Machines"),
    all.length ? table(["Machine", "CPU", "Memory", "Disk", "Disk busy", ...(stores ? ["Hub's store"] : []), "Load of 1, 5, 15 min", "Read"], all.map((m) => machineRow(m, stores)), "machines")
      : h("p", { class: "empty card" }, "No machine has stated its load."),
    all.filter((m) => m.past.length).map((m) => h("div", { class: "pasts", "data-part": m.host }, h("h3", null, m.host, " ", h("small", null, "each line from 0 to 100%")),
      h("div", { class: "strip" }, m.past.map((x) => line(m.host, x))))));
}

const MOST = 5;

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

function runsView() {
  const runs = model.runs(state.docs, state.status);
  const [going, waiting] = [runs.filter((r) => r.live), runs.filter((r) => !r.live)];
  const says = [going.length && `${going.length} going`, waiting.length && `${waiting.length} waiting`].filter(Boolean);
  return h("section", null, h("h2", null, "Builds and tests ", h("small", null, says.join(", "))),
    runs.length ? h("ul", { class: "card list runs" }, going.map(runItem),
      waiting.map((r) => h("li", { "data-row": r.id }, r.key ? h("a", { href: `#task/${r.key}` }, prose(r.title || r.of)) : h("b", null, r.title ? prose(r.title) : r.of), " ",
        h("small", null, [r.status.toLowerCase(), r.place && `number ${r.place} on ${r.host}`, r.why, r.place ? "" : r.host, r.reason].filter(Boolean).join(", ")))))
      : h("p", { class: "empty card" }, "No build and no test run is going."));
}

function tasksView() {
  const all = model.tasks(state.docs, state.status, now());
  const [day] = model.days(all.landed, now());
  const { active, queue, unready } = all;
  const { open } = model.questions(state.docs, state.status);
  const status = statusView(all, day, open);
  return [
    answeredNote(),
    h("div", { class: open.length ? "beside even" : null, "data-part": "status" }, status, open.length ? h("section", null, questionCard(open[0]),
      open.length > 1 ? h("p", null, h("a", { href: "#questions" }, some(open.length - 1, "more question"))) : null) : null),
    h("div", { class: "beside", "data-part": "work" },
      h("section", null, h("h2", null, "Active tasks ", h("small", null, active.length ? `${active.length}, ${active[0].person ? "those that wait for a person, then " : ""}the nearest to landing first` : "")),
        activeList(active, "short"),
        active.length > MOST ? h("p", { class: "narrow" }, h("a", { href: "#active" }, `Show all ${active.length}`)) : null),
      h("div", null, runsView(), h("section", null, h("h2", null, "Queue ", h("small", null, queue.length ? `${queue.length}, in the order of their turn` : "")),
        queue.length
          ? h("ol", { class: "card list queue" }, queue.slice(0, MOST).map((r) => h("li", { "data-row": r.key }, h("a", { href: `#task/${r.key}` }, prose(r.title)), " ",
            h("small", { title: r.detail || null }, queued(r)))),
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
    h("li", { "data-row": r.key }, h("a", { href: `#task/${r.key}` }, prose(r.title)), " ", h("small", null, queued(r)), r.detail ? h("div", { class: "quiet" }, h("small", null, r.detail)) : null)))];
}

function landedView() {
  const days = model.days(model.tasks(state.docs, state.status, now()).landed, now());
  return [back(), days.length
    ? days.map((d) => h("section", { "data-part": d.day }, h("h2", null, `Landed ${d.day} `, h("small", null, String(d.rows.length))), landedList(d))).concat(landedNote())
    : h("p", { class: "empty card" }, "Nothing has landed lately.")];
}

/** The timeline is read again when the task's document changes: state writes both. */
async function readTimeline(key) {
  const place = model.folded(state.docs, key);
  const held = state.timeline;
  if (held?.key === key && held.place === place && !(held.why && Date.now() > held.again)) return;
  const before = state.timeline?.key === key ? state.timeline : { told: null };
  state.timeline = { ...before, key, place };
  const wanted = state.timeline;
  try {
    const answer = await fetch(`api/timeline/${encodeURIComponent(key)}`);
    const body = await answer.json();
    if (!answer.ok) throw new Error(body.why);
    Object.assign(wanted, { told: body, why: null });
  } catch (e) {
    Object.assign(wanted, { why: String(e.message ?? e), again: Date.now() + 5_000 });
  }
  draw();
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

function storyView(key, { rows, reviews, no_reviews: without }, blocked) {
  const { rounds, spent } = model.story(rows, reviews, now(), blocked);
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
  const row = model.task(state.docs, key, state.status);
  const { told, why } = state.timeline?.key === key ? state.timeline : {};
  const fact = (name, ...value) => h("div", null, h("dt", null, name), h("dd", null, ...value));
  return [
    back(),
    row ? [
      h("h2", { class: "title" }, a(row.issue, prose(row.title)), " ", h("small", null, row.title === row.name ? "" : row.name)),
      h("dl", { class: "facts" },
        fact("Step", way(row), h("b", null, row.step), asksFor(row), row.detail ? h("small", null, row.detail) : null),
        fact("Since", clock(row.since)),
        row.workers.length ? fact("Who", workers(row)) : null,
        row.round ? fact("Rounds of review", String(row.round)) : null,
        row.pr ? fact("Pull request", a(row.pr.url, row.pr.name)) : null),
    ] : h("h2", null, key),
    why ? h("p", { class: "empty card" }, `The timeline cannot be shown: ${why}`) : null,
    told ? storyView(key, told, row?.blocked) : null,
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

function healthView() {
  const [runs, services] = [model.runs(state.docs, state.status), model.services(state.docs, now())];
  return [
    h("section", null, h("h2", null, "Builds and tests"),
      runs.length ? table(["What", "Of", "Task", "State", "For", "Step now", "Host"], runs.map(runRow), "runs")
        : h("p", { class: "empty card" }, "No build and no test runs or waits.")),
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

function accountsView() {
  const accounts = model.accounts(state.docs);
  if (!accounts.length) return [h("p", { class: "empty card" }, "No account has been read.")];
  return accounts.map((x) =>
    h("section", { "data-part": x.id },
      h("h2", null, x.name, " ", h("small", { class: "quiet" }, [x.runtime, x.login, x.plan, `on ${x.host}`, `read ${model.when(x.read, now())}`].filter(Boolean).join(", "))),
      x.limit ? h("p", null, badge("bad", `Limit reached: ${x.limit}`)) : null,
      x.windows.length ? table(["Window", "Used", "Resets", "Forecast to be spent"], x.windows.map(windowRow), "windows")
        : h("p", { class: "empty card" }, "No window is stated.")));
}

const VIEWS = {
  "#questions": questionsView, "#active": activeView, "#queue": queueView, "#landed": landedView, "#health": healthView, "#accounts": accountsView, "#ways": waysView,
};

/** The view that the address names. */
function view(hash) {
  const key = /^#task\/(.+)$/.exec(hash)?.[1];
  if (key) {
    readTimeline(decodeURIComponent(key));
    return taskView(decodeURIComponent(key));
  }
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

/** Draw at once, and only what is not there already. `own`: the reader did it, and waits for it. */
function draw(own = false) {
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
  const page = ["#questions", "#landed", "#health", "#accounts", "#ways"].includes(location.hash) ? location.hash : "#";
  for (const link of document.querySelectorAll("nav a")) {
    if (link.getAttribute("href") === page) link.setAttribute("aria-current", "page");
    else link.removeAttribute("aria-current");
  }
  if (!next || drawn !== location.hash) {
    warn();
    if (next) {
      main.replaceChildren(...next.childNodes);
      [drawn, held] = [location.hash, null];
    }
  } else if (said && warned) held = null;
  else {
    document.documentElement.style.setProperty("--glide", `${glide()}ms`);
    const focus = document.activeElement;
    const hold = own ? null : holding(main, pointer);
    held = change(main, next, hold, glide(), warn) ? hold : null;
    // An element that had to be moved lost it.
    if (focus !== document.activeElement && focus?.isConnected) focus.focus({ preventScroll: true });
    if (pointer) read(pointer);
  }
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
  if (e.target.id !== "words") return;
  state.words = e.target.value;
  draw(true);
});
document.addEventListener("click", (e) => {
  const id = e.target.dataset?.send;
  if (id) reply(id);
  else if (e.target.dataset?.way) wayTap(e.target);
});
onSession(() => draw(true));
onSignOut(() => {
  for (const id of Object.keys(drafts)) drafted(id);
  tries.clear();
});
for (const [name, on] of [["compositionstart", true], ["compositionend", false]]) {
  document.addEventListener(name, () => { composing = on; draw(); });
}
window.addEventListener("hashchange", () => {
  draw(true);
  if ((!location.hash || VIEWS[location.hash] || location.hash.startsWith("#task/"))) window.scrollTo(0, 0);
});
setInterval(listen, 1000);
connect();
