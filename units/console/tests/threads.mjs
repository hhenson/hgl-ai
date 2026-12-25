// Invented threads, and the test in unit owner's place: it answers a search and a place in a
// thread as the contract has it. For threads.test.mjs.

const stamp = (day, hour, minute = 0) => `202612${day}T${String(hour).padStart(2, "0")}${String(minute).padStart(2, "0")}00Z`;

export const LONG = "c-0000000a";
export const ASKED = "q-0000000b";
export const OTHER = "c-0000000c";
const SAYS = [
  "How often do we release, and who decides it?",
  "Every week so far. The last four releases were each ready in a week.",
  "Weekly is too much work for what it gives. What would change with every two weeks?",
  "Two things. A fix waits longer, on average a week. And the notes are written half as often.\n\nA fix that cannot wait can go out by itself.",
];
const id = (n) => `m-${String(n).padStart(2, "0")}`;
/** Thirty messages of one thread, of which its document has the last ten. */
const ALL = Array.from({ length: 30 }, (_, i) => ({
  id: id(i + 1), sender: i % 2 ? "deputy" : "owner", at: stamp(i < 20 ? 21 : 23, 8, i), body: SAYS[i % SAYS.length],
  ...(i % 2 ? { model: "model-b", links: [{ to: "demo#12", text: "The release plan" }] } : { via: "page" }),
}));

const NEWER = { id: "d-2", at: stamp(23, 8, 29), line: "Release every two weeks.", by: "deputy", message: id(29), replaces: { thread: ASKED, id: "d-1" } };
const OLDER = { id: "d-1", at: stamp(18, 9), line: "Release every week.", by: "owner", message: "m-1", replaced_by: { thread: LONG, id: "d-2" } };

const thread = (key, kind, title, state, created_at, updated_at, more) => ({ id: key, kind, title, state, seat: "operator", created_at, updated_at, ...more });
export const docs = {
  [`doc.owner.thread.${LONG}`]: thread(LONG, "conversation", "The release cadence", "open", stamp(21, 8), stamp(23, 8, 29), { projects: ["demo", "example-repo"], messages: ALL.slice(20), older: 20, decisions: [NEWER] }),
  [`doc.owner.thread.${ASKED}`]: thread(ASKED, "question", "How often do we release?", "answered", stamp(18, 8), stamp(18, 9), {
    projects: ["demo"], question: "How often do we release?", options: [{ label: "a", line: "Every week" }, { label: "b", line: "Every month" }], suggested: "a",
    answer: { choice: "accept", at: stamp(18, 9), taken_by: "operator", taken_at: stamp(18, 9, 1) },
    messages: [{ id: "m-1", sender: "owner", at: stamp(18, 9), body: "Every week" }], decisions: [OLDER],
  }),
  [`doc.owner.thread.${OTHER}`]: thread(OTHER, "conversation", "Which builds go first at night?", "open", stamp(22, 9), stamp(22, 9), {
    projects: ["example-repo"], messages: [{ id: "m-1", sender: "owner", at: stamp(22, 9), body: "Which builds go first at night?" }],
  }),
};

const row = (key, hits) => {
  const { title, kind, state, updated_at, projects } = docs[`doc.owner.thread.${key}`];
  return { id: key, title, kind, state, updated_at, projects, ...(hits && { hits }) };
};
const line = (kind, text, day, hour, minute, more) => ({ day: `2026-12-${day}`, at: stamp(day, hour, minute), kind, text, ...more });
export const RULE = line("rule", "release.cadence: every two weeks.", 22, 16, 0, { key: "release.cadence", thread: LONG });
const DAYS = [
  RULE,
  ...["A lost build keeps its log", "The status names what waits", "A review is asked for once"].map((text, i) => line("landing", text, 22, 15 - i, 0, { repo: "demo", pr: 40 - i })),
  line("deploy", "The console, on host-a", 21, 11, 0, { repo: "demo", unit: "console" }),
];

function place({ thread: key, message, before = 5, after = 5 }) {
  const all = key === LONG ? ALL : docs[`doc.owner.thread.${key}`].messages;
  const at = all.findIndex((m) => m.id === message);
  const [from, to] = [Math.max(0, at - before), Math.min(all.length, at + after + 1)];
  return { thread: key, messages: all.slice(from, to), older: from, newer: all.length - to };
}

function search({ words, around, decided, after }) {
  if (words === "nothing") return { threads: [], days: [] };
  if (decided) return { threads: [row(LONG, [{ decision: NEWER }]), row(ASKED, [{ decision: OLDER }])], days: [] };
  if (words) return { threads: [row(LONG, [{ message: id(12), at: stamp(21, 8, 11), before: "What would change with ", hit: words, after: "?" }])], days: [] };
  if (around) return { threads: [row(OTHER)], days: DAYS };
  if (after) return { threads: [row(ASKED)], days: [] };
  return { threads: [row(LONG), row(OTHER)], days: DAYS, next: "n-1" };
}

/** Unit owner behind the console: what it was `asked`, and whether the hub is `lost`. */
export function owner() {
  const played = {
    asked: [], lost: false,
    find: (body) => {
      played.asked.push(body);
      if (played.lost) return [503, { error: "The hub did not take the search: it is lost" }];
      return [200, body.thread ? place(body) : search(body)];
    },
  };
  return played;
}
