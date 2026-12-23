import * as model from "./model.js";

/** An element. Text goes in as text, so a document's content is never read as HTML. */
function h(tag, attributes, ...children) {
  const e = document.createElement(tag);
  for (const [name, value] of Object.entries(attributes ?? {})) {
    if (value !== null && value !== undefined && value !== false) e.setAttribute(name, value);
  }
  e.append(...children.flat().filter((c) => c !== null && c !== undefined && c !== ""));
  return e;
}

const state = { docs: {}, status: null, offset: 0, heard: 0, lost: null, timeline: null };
const now = () => Date.now() + state.offset;
const clock = (stamp) => {
  const at = model.time(stamp);
  return at === null ? "" : new Date(at).toLocaleString([], { dateStyle: "medium", timeStyle: "medium" });
};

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
    draw();
  };
  // The browser connects again by itself, unless the answer was no stream at all.
  source.onerror = () => {
    state.lost ??= state.heard || Date.now();
    if (source.readyState === EventSource.CLOSED) setTimeout(connect, 5_000);
    draw();
  };
}

/** A connection can die without an error, as when a laptop sleeps. */
function listen() {
  const beat = (state.status?.beat_seconds ?? 10) * 1000;
  if (state.heard && Date.now() - state.heard > 3 * beat) state.lost ??= state.heard;
  draw();
}

function alerts() {
  const at = (ms) => new Date(ms).toLocaleTimeString();
  const { status, lost } = state;
  const out = [];
  if (lost) out.push(`Lost the console at ${at(lost)}. This is what it showed then. Trying again.`);
  if (status?.lost) {
    const since = at(model.time(status.lost) - state.offset);
    out.push(`The console has lost the hub since ${since}. This is what the hub said then.`);
  }
  if (!status?.lost) {
    for (const [of, why] of Object.entries(status?.sources ?? {})) {
      if (why && why !== "not read yet") out.push(`Cannot read ${of}: ${why}`);
    }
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
const MARKS = { work: "work", person: "person asks", landed: "good", good: "good", bad: "bad" };
const badge = (mark, text) => h("span", { class: `badge ${MARKS[mark] ?? ""}` }, text);
const cell = (label, attributes, ...children) => h("td", { "data-label": label, ...attributes }, ...children);
const table = (heads, rows, kind) =>
  h("div", { class: "card" }, h("table", { class: kind },
    h("thead", null, h("tr", null, heads.map((t) => h("th", { scope: "col" }, t)))),
    h("tbody", null, rows)));

const workers = (row) =>
  row.workers.map((w) => h("div", null, w.who, h("small", null, [w.does, w.host && `on ${w.host}`].filter(Boolean).join(", "))));

const taskRow = (row) =>
  h("tr", null,
    cell("", null, a(row.issue, row.title || row.name), h("small", null, row.title ? row.name : "", row.priority ? " priority" : "")),
    cell("", null, badge(row.group, row.step), row.detail ? h("small", null, row.detail) : null),
    cell("for", { class: "nowrap", title: clock(row.since) }, model.ago(row.since, now())),
    cell("", null, workers(row)),
    cell("review round", null, row.round ? String(row.round) : ""),
    cell("pull request", null, row.pr ? a(row.pr.url, row.pr.name) : ""),
    cell("", null, h("a", { href: `#task/${row.key}`, "aria-label": `Timeline of ${row.name}` }, "Timeline")));

const HEADS = ["Task", "Step", "For", "Who", "Rounds", "Pull request", ""];

function tasksView() {
  const { groups, unready } = model.tasks(state.docs, state.status, now());
  return [
    h("ul", { class: "counts" }, groups.map((g) =>
      h("li", null, h("a", { href: `#${g.id}`, class: g.id === "person" && g.rows.length ? "person" : null }, h("b", null, String(g.rows.length)), g.title)))),
    groups.map((g) =>
      h("section", { id: g.id }, h("h2", null, g.title),
        g.rows.length ? table(HEADS, g.rows.map(taskRow), "tasks") : h("p", { class: "empty card" }, g.empty))),
    unready ? h("p", { class: "quiet" }, `${unready} more open issues are not labelled ready, so they are not in the queue.`) : null,
  ];
}

/** The timeline is read again when the task's document changes: state writes both. */
async function readTimeline(key) {
  const place = model.folded(state.docs, key);
  const held = state.timeline;
  if (held?.key === key && held.place === place && !(held.why && Date.now() > held.again)) return;
  const before = state.timeline?.key === key ? state.timeline : { rows: null };
  state.timeline = { ...before, key, place };
  const wanted = state.timeline;
  try {
    const answer = await fetch(`api/timeline/${encodeURIComponent(key)}`);
    const body = await answer.json();
    if (!answer.ok) throw new Error(body.why);
    Object.assign(wanted, { rows: model.timeline(body.rows), why: null });
  } catch (e) {
    Object.assign(wanted, { why: String(e.message ?? e), again: Date.now() + 5_000 });
  }
  draw();
}

function taskView(key) {
  const row = model.task(state.docs, key, state.status, now());
  const { rows, why } = state.timeline?.key === key ? state.timeline : {};
  const fact = (name, ...value) => h("div", null, h("dt", null, name), h("dd", null, ...value));
  return [
    h("p", null, h("a", { href: "#" }, "← All tasks")),
    row ? [
      h("h2", null, a(row.issue, row.title ? `${row.name} ${row.title}` : row.name)),
      h("dl", { class: "facts" },
        fact("Step", badge(row.group, row.step), " ", row.detail),
        fact("Since", clock(row.since)),
        row.workers.length ? fact("Who", workers(row)) : null,
        row.round ? fact("Rounds of review", String(row.round)) : null,
        row.pr ? fact("Pull request", a(row.pr.url, row.pr.name)) : null),
    ] : h("h2", null, key),
    why ? h("p", { class: "empty card" }, `The timeline cannot be shown: ${why}`) : null,
    rows ? table(["When", "Event", "What it says", "Step after it", "From"], rows.map((r) =>
      h("tr", null,
        cell("", { class: "nowrap" }, clock(r.at)),
        cell("", { title: r.kind }, r.event),
        cell("", null, r.says),
        cell("", { class: "step" }, r.change ? r.change.to : ""),
        cell("from", { class: "quiet" }, r.sender)))) : null,
    !rows && !why ? h("p", { class: "empty card" }, "Reading the timeline…") : null,
  ];
}

const names = (label, list) => (list.length ? h("small", null, `${label}: ${list.join(", ")}`) : null);

const runRow = (r) =>
  h("tr", null,
    cell("", null, r.kind, h("small", null, r.id)),
    cell("of", null, r.of, h("small", null, r.why)),
    cell("task", null, r.issue ? a(r.issue.url, r.issue.name) : ""),
    cell("", null, badge(r.live ? "work" : "", r.status), r.reason ? h("small", null, r.reason) : null),
    cell("for", { class: "nowrap", title: clock(r.since) }, model.ago(r.since, now()), r.usual ? h("small", null, `usually ${r.usual}`) : null),
    cell("now", null, r.now.join(", ") || (r.live ? h("span", { class: "quiet" }, "not stated") : ""),
      names("Left out, not needed", r.unneeded), names("Tests left out, not needed", r.untested)),
    cell("on", null, r.host, h("small", null, r.platform)));

const serviceRow = (s) =>
  h("tr", null,
    cell("", null, s.unit),
    cell("on", null, s.host),
    cell("", null, badge(s.mark, s.says), s.reason ? h("small", null, s.reason) : null),
    cell("started", { class: "nowrap", title: clock(s.started) }, model.when(s.started, now())),
    cell("version", null, s.version));

function healthView() {
  const [runs, services] = [model.runs(state.docs, state.status), model.services(state.docs)];
  return [
    h("section", null, h("h2", null, "Builds and tests"),
      runs.length ? table(["What", "Of", "Task", "State", "For", "Step now", "Host"], runs.map(runRow), "runs")
        : h("p", { class: "empty card" }, "No build and no test runs or waits.")),
    h("section", null, h("h2", null, "Services"),
      services.length ? table(["Service", "Host", "Last said", "Started", "Version"], services.map(serviceRow), "services")
        : h("p", { class: "empty card" }, "No service has said that it started."),
      h("p", { class: "quiet" }, "This is what was last said of each service. No document says yet whether it runs now.")),
  ];
}

const windowRow = (w) =>
  h("tr", null,
    cell("", null, w.name),
    cell("used", null, h("progress", { max: 100, value: w.used, class: w.used >= 100 ? "full" : null, "aria-label": `${w.name} used` }), ` ${Math.round(w.used)}%`),
    cell("resets", { class: "nowrap", title: clock(w.resets) }, w.resets ? model.when(w.resets, now()) : "not stated"),
    cell("forecast to be spent", { class: "nowrap", title: clock(w.spent) }, model.when(w.spent, now())));

function accountsView() {
  const accounts = model.accounts(state.docs);
  if (!accounts.length) return [h("p", { class: "empty card" }, "No account has been read.")];
  return accounts.map((x) =>
    h("section", null,
      h("h2", null, x.name, " ", h("small", { class: "quiet" }, [x.runtime, x.login, x.plan, `on ${x.host}`, `read ${model.when(x.read, now())}`].filter(Boolean).join(", "))),
      x.limit ? h("p", null, badge("bad", `Limit reached: ${x.limit}`)) : null,
      x.windows.length ? table(["Window", "Used", "Resets", "Forecast to be spent"], x.windows.map(windowRow), "windows")
        : h("p", { class: "empty card" }, "No window is stated.")));
}

/** The view that the address names. */
function view(hash) {
  const key = /^#task\/(.+)$/.exec(hash)?.[1];
  if (key) {
    readTimeline(decodeURIComponent(key));
    return taskView(decodeURIComponent(key));
  }
  return { "#health": healthView, "#accounts": accountsView }[hash]?.() ?? tasksView();
}

// ---- Drawing --------------------------------------------------------------------------

let drawn = "";
let pending = false;

/** Draw once for a burst of changes, and only what is not there already. */
function draw() {
  if (pending) return;
  pending = true;
  requestAnimationFrame(() => {
    pending = false;
    const wrong = alerts();
    const live = document.getElementById("live");
    const ok = !wrong.length && !reading();
    live.dataset.ok = ok ? "yes" : wrong.length ? "no" : "wait";
    const said = ok ? "Live" : wrong.length ? "Not live" : "Reading the hub…";
    if (live.textContent !== said) live.textContent = said;
    const list = wrong.map((text) => h("p", null, text));
    if (document.getElementById("alerts").textContent !== wrong.join("")) {
      document.getElementById("alerts").replaceChildren(...list);
    }
    if (!state.status || (reading() && !drawn)) return;

    const page = ["#health", "#accounts"].includes(location.hash) ? location.hash : "#";
    for (const link of document.querySelectorAll("nav a")) {
      if (link.getAttribute("href") === page) link.setAttribute("aria-current", "page");
      else link.removeAttribute("aria-current");
    }
    const next = h("main", { id: "main" }, view(location.hash).flat(2));
    if (next.outerHTML === drawn) return;
    drawn = next.outerHTML;
    // The link that has the focus keeps it.
    const focus = document.activeElement?.getAttribute("href");
    const main = document.getElementById("main");
    main.replaceChildren(...next.childNodes);
    if (focus) main.querySelector(`a[href="${CSS.escape(focus)}"]`)?.focus({ preventScroll: true });
  });
}

window.addEventListener("hashchange", () => {
  draw();
  if (/^(#(task\/.*|health|accounts))?$/.test(location.hash)) window.scrollTo(0, 0);
});
setInterval(listen, 1000);
connect();
