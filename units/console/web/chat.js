// The chat with the system: what is sent, once, what of it is not recorded yet, who is to answer
// and what a message waits for. It knows no element, so node tests it.
import { keyOf, list, time, token, under } from "./model.js";

const THREAD = "doc.owner.thread.";
const RULES = "doc.rules.rules";
const SEAT = "doc.state.seat.control.";
const ACCOUNTS = "doc.coordinator.accounts";

/** What the other side is called. */
export const SYSTEM = "System";

// ---- Who answers ----------------------------------------------------------------------

const nameOf = (docs) => docs[RULES]?.deputy?.name ?? "deputy";
/** The deputy's seat, also under a name that it had before the rules gave it another. */
const isDeputy = (docs, seat) => seat === nameOf(docs) || seat === "deputy";

/** Who said a message, or answers in a thread, by its seat. */
export const speaker = (docs, seat) => (seat === "owner" ? "You" : isDeputy(docs, seat) ? SYSTEM : seat);

/** Whether a thread takes a message: not one of the terminal's words, which is a record, nor a
 *  question of unit release, which reads the answer alone. Unit owner refuses both. */
export const takes = (t) => !t.day && t.seat !== "release";

/**
 * The conversation that a message from the first screen goes on with: the one with the newest
 * word, if that is less than `hours` old. `null`: the message starts a thread. So it does where
 * the rules name no deputy: a thread of another seat is none of System's.
 */
export function latest(docs, now, hours) {
  if (!docs[RULES]?.deputy) return null;
  const last = (t) => time(t.messages.at(-1).at);
  const [t = null] = under(docs, THREAD).map(([, t]) => t)
    .filter((t) => t.kind === "conversation" && t.state === "open" && takes(t) && isDeputy(docs, t.seat))
    .filter((t) => t.messages?.some((m) => m.sender === "owner"))
    .sort((a, b) => last(b) - last(a));
  return t && now - last(t) < hours * 3_600_000 ? t : null;
}

// ---- The menu of models ---------------------------------------------------------------

/**
 * Why no turn starts under an account for a model now, with its end where one is stated; `null`
 * where one may. As the deputy's bridge reads the document (units/bridge/src/deputy.rs): a full or
 * a reserved place is a worker's and keeps no answer back. A hold on the account does.
 */
function shut(account, model, now) {
  const whole = account && (["signed-out", "hold"].includes(account.cause) || (account.cause === "spent" && account.scope === "all"));
  const said = account?.models?.[model] ?? (whole ? account : null);
  if (!["spent", "stop", "signed-out", "hold"].includes(said?.cause)) return null;
  const until = said.until ? time(said.until) : null;
  return until !== null && until <= now ? null : { until };
}

/** The rows of the menu: each with its model, whether an account of it is `free`, and else
 *  `until` when none is, `null` where that is not stated. `standard`: the one for a message that
 *  names none. */
export function menu(docs, now) {
  const { models = {}, default: standard = null } = docs[RULES]?.deputy ?? {};
  const accounts = docs[ACCOUNTS]?.accounts ?? {};
  const rows = Object.entries(models).map(([name, row]) => {
    const all = row.accounts.map((a) => shut(accounts[a], row.model, now));
    const ends = all.map((s) => s?.until).filter(Boolean);
    return { name, model: row.model, free: all.includes(null), until: ends.length ? Math.min(...ends) : null };
  });
  return { rows, standard };
}

/** That no account of `row` is free, until when, and what is free instead; empty where one is. */
export function noAccount({ rows }, name, clock) {
  const row = rows.find((r) => r.name === name);
  if (!row || row.free) return "";
  const others = rows.filter((r) => r.free).map((r) => r.name);
  return `No account for ${name} is free${row.until ? ` until ${clock(row.until)}` : ", and nothing states until when"}. ${others.length ? `Free now: ${list(others)}.` : "No other model is free either."}`;
}

// ---- What a message waits for ---------------------------------------------------------

/** Whether a message of the owner's is one that a seat is told of. A decision, the end of the
 *  thread and the answer to a question are written there too: the card tells of the last. */
const told = (t, m) => m.sender === "owner"
  && !m.record
  && !(t.answer && m.at === t.answer.at)
  && !(t.state === "closed" && m.body === "closed")
  && !t.decisions?.some((d) => m.body?.startsWith(`Decision ${d.id}`));

/**
 * Whether what a seat said after the message at `at` answers it: the turn that said it began, with
 * the note of some message, once this one was there. A turn reads its thread as it begins, so the
 * answer to the message before can be none to this one, though it stands below it. The times are
 * whole seconds: of two in one second nobody knows the first, and then it is not taken as answered.
 */
function answered(said, at) {
  const took = said.map((m) => m.taken_at).filter(Boolean);
  return said.slice(at + 1).filter((x) => x.sender !== "owner" && x.sender !== "operator")
    // The turn that took this very message had it, whatever the clocks of two machines say.
    .some((x) => took.some((began) => began < x.at && (began > said[at].at || began === said[at].taken_at)));
}

/**
 * What the owner's last message in a thread waits for: `says`, whether that is `bad`, and `again`,
 * the message to send once more where nothing goes on by itself. `null`: it is answered, or nobody
 * is to. `rowOf` gives the row of the menu that is to answer a message.
 */
export function waits(docs, t, now, rowOf, clock) {
  if (!takes(t)) return null;
  const said = t.messages ?? [];
  const at = said.findLastIndex((m) => told(t, m));
  if (at < 0) return null;
  const m = said[at];
  const deputy = isDeputy(docs, t.seat);
  if (answered(said, at)) return null;
  // An old thread of another seat does not say who took what.
  if (!deputy && !m.taken_by && !m.dropped && said.length > at + 1) return null;
  const who = speaker(docs, t.seat);
  const seat = docs[SEAT + token(deputy ? nameOf(docs) : t.seat)];
  const works = seat?.state === "busy" && seat.turn ? time(seat.turn.started_at) : null;
  const again = m;
  if (m.dropped) return { says: `Nobody takes it: ${m.dropped}`, bad: true, again };
  if (m.taken_by) {
    const taken = time(m.taken_at);
    if (!(time(seat?.activity?.last_turn_ended_at) > taken)) {
      return { says: works === null ? `${who} took it at ${clock(taken)}. No answer has come yet.` : `${who} works on it since ${clock(taken)}.` };
    }
    // A turn that died before it said anything runs once more.
    if (works !== null) return { says: `The turn that took it has ended without an answer. ${who} works again since ${clock(works)}.` };
    return { says: `${who} took it at ${clock(taken)}, and that turn has ended without an answer.`, bad: true, again };
  }
  const waiting = (why) => ({ says: `It is recorded. ${why}` });
  if (seat?.held) return waiting(`${who} is held: ${seat.held.reason}`);
  if (deputy) {
    const all = menu(docs, now);
    const none = noAccount(all, rowOf(m), clock);
    // The last message of a thread that names a model picks for those before it.
    if (none) return waiting(`${none}${all.rows.some((r) => r.free) ? " Send another message with one of them, and it answers this one too." : ""}`);
  }
  if (seat?.state === "limited") return waiting(`${who} waits for an account that may work.`);
  if (works !== null) return waiting(`${who} works on something else since ${clock(works)}, and this comes after it.`);
  return waiting(`No bridge has taken it since ${clock(time(m.at))}.`);
}

// ---- Words ----------------------------------------------------------------------------

/** Whether what somebody looks for is a question. */
export const isQuestion = (text) => /\?["”»)]*\s*$/.test(text)
  || /^\s*(?:who|whom|whose|what|when|where|why|which|how|is|are|was|were|do|does|did|can|could|should|will|would|has|have|had)\s+\S+\s+\S/i.test(text);

const LINKS = /\[([^\]\n]+)\]\((https?:\/\/[^\s)]+)\)|https?:\/\/[^\s<>"'`]+|(?<![\w/#.-])[qc]-[0-9a-f]{8}(?![\w-])|(?<![\w/#.-])\w[\w.-]*#[1-9]\d*(?!\w)/g;

/** A text in pieces: each has its `text`, and what it is a link `to` where it is one: an address,
 *  a thread's id or `repo#n`. */
export function pieces(says) {
  const out = [];
  let from = 0;
  const plain = (to) => { if (to > from) out.push({ text: says.slice(from, to) }); };
  for (const found of says.matchAll(LINKS)) {
    // What ends the sentence is not of the address.
    const whole = found[1] ? found[0] : found[0].replace(/[.,;:!?)\]*]+$/, "");
    plain(found.index);
    out.push({ text: found[1] ?? whole, to: found[2] ?? whole });
    from = found.index + whole.length;
  }
  plain(says.length);
  return out;
}

/** Where on this page a record is shown, as the part of its address from `#` on; `null` for one
 *  that is elsewhere. `here` is the page's own address. */
export function inside(to, docs, here) {
  if (to.startsWith(`${here}#`)) return to.slice(here.length);
  const [, thread] = /^(?:doc\.owner\.thread\.)?([qc]-[0-9a-f]{8})$/.exec(to) ?? [];
  if (thread) return `#thread/${thread}`;
  const task = keyOf(to) ?? /^doc\.state\.(?:task|thread|timeline)\.([\w.-]+\.\d+)$/.exec(to)?.[1];
  return task && docs[`doc.state.task.${task}`] ? `#task/${task}` : null;
}

// ---- What the browser keeps -----------------------------------------------------------

const PREFIX = "hgl_v3_chat ";

/** Each thing under a name of its own, so that no tab writes over what another one keeps. What
 *  the browser does not take is in memory until the page is left. */
function keeper(storage) {
  const memory = new Map();
  return {
    get(name) {
      if (memory.has(name)) return memory.get(name);
      try { return JSON.parse(storage().getItem(PREFIX + name)); } catch { return null; }
    },
    /** Whether the browser has it now. With `only`, what it does not take is not kept at all. */
    set(name, value, only = false) {
      const text = JSON.stringify(value);
      try {
        storage().setItem(PREFIX + name, text);
        if (storage().getItem(PREFIX + name) === text) {
          memory.delete(name);
          return true;
        }
      } catch { /* It is full, or keeps nothing for this page. */ }
      if (!only) memory.set(name, value);
      return false;
    },
    /** Whether `name` would be gone with the page. */
    loose: (name) => memory.has(name),
    drop(name) {
      memory.delete(name);
      try { storage().removeItem(PREFIX + name); } catch { /* It has none. */ }
    },
    names() {
      const names = new Set(memory.keys());
      try {
        const all = storage();
        for (let i = 0; i < all.length; i += 1) if (all.key(i).startsWith(PREFIX)) names.add(all.key(i).slice(PREFIX.length));
      } catch { /* It has none. */ }
      return [...names];
    },
  };
}

const hex = () => [...crypto.getRandomValues(new Uint8Array(16))].map((b) => b.toString(16).padStart(2, "0")).join("");

const EMPTY = Object.freeze({ text: "", model: null, keep: false });
const FULL = "It was not sent: this browser has no room to keep it until it is recorded. Your text is still here. Make room in the browser's site data, or shorten it.";
const LOST = "It was refused. This browser had no room to keep the reason.";
const NO_ROOM = "This tab has no room to keep it in the box, so it stays here.";
const OUT = "You are no longer signed in. It is kept here, and goes out once you have signed in again.";
/** With these the console says that a message is not recorded and will not be (src/chat.rs). */
const REFUSED = [400, 403, 409, 413, 422];
/** Of how many messages it is known here which model was asked. */
const MOST_ASKED = 50;

/**
 * The owner's side of the chat. `storage` is the browser's, for what every tab has to know, and
 * `tab` this tab's alone: each has drafts of its own, and what it shows is what it sends. `send`
 * and `signedIn` are the session's, `docs` gives the documents, `now` the hub's time, `draw` draws the page. `went(message, thread)` is called once a
 * message is recorded that this page has sent.
 *
 * A message has its id from the tap on. It is kept, and sent again under that id, until unit
 * owner has said that it is recorded or its thread shows it. So it is recorded once, and a page
 * that is loaded again goes on with it. They go out one after another, in their order.
 */
export function chatting({ storage, tab, send, signedIn, docs, now, draw, went, fresh = hex }) {
  const kept = keeper(storage);
  const own = keeper(tab);
  const mine = (what) => `${signedIn()?.id} ${what}`;
  /** Why a message is not recorded yet, by its id, and why one was refused, by its box. */
  const why = new Map();
  const refused = new Map();
  /** What this page has sent. In memory alone: a tab that is duplicated takes `tab` along, and then
   *  nobody could say which of the two is the one that sent it. */
  const sent = new Map();
  let busy = null;
  let going = null;
  /** One more with each change of the user: an answer to an earlier one is nothing to the next. */
  let era = 0;

  const draft = (where) => ({ ...EMPTY, ...(signedIn() && own.get(mine(`draft ${where}`))) });

  function change(where, what) {
    const next = { ...draft(where), ...what };
    if (next.text || next.model || next.keep) own.set(mine(`draft ${where}`), next);
    else own.drop(mine(`draft ${where}`));
  }

  /** The row of the menu that answers in the thread `to`: `picked` for one message, else what was
   *  chosen here for the thread, also with a message that still waits, else what the thread was
   *  started with, else the standard one. A row that is no longer in the menu is passed over.
   *  `null` in a thread of another seat, which the menu is not for. */
  function row(to, picked = null) {
    const t = to && docs()[THREAD + to];
    if (t && !isDeputy(docs(), t.seat)) return null;
    const { rows, standard } = menu(docs(), now());
    const here = to && kept.get(mine(`model ${to}`));
    const waiting = to && sendable().findLast((m) => m.to === to && m.keep && m.model)?.model;
    const all = [picked, waiting, here && (here.row ?? standard), t?.model, standard];
    return all.find((name) => name && rows.some((r) => r.name === name)) ?? null;
  }

  /** What is not recorded yet, the oldest first. One with `refused` never will be: it waits to be
   *  put in a box again. */
  function unsent() {
    if (!signedIn()) return [];
    const its = mine("out ");
    return kept.names().filter((name) => name.startsWith(its)).map((name) => kept.get(name)).filter((m) => m?.id && m.text)
      .sort((a, b) => a.at - b.at || a.n - b.n)
      .map((m) => ({ ...m, busy: busy === m.id, why: why.get(m.id) ?? "", refused: refusal(m.id) }));
  }

  /** Whether a message was refused stands beside it: 0 from the tap on, then 1, which needs no more
   *  room. So it is never written over, and one that another tab has taken off stays off. */
  const refusal = (id) => (kept.get(mine(`shut ${id}`)) ? kept.get(mine(`reason ${id}`)) ?? LOST : "");
  function refuse(id, because) {
    kept.set(mine(`shut ${id}`), 1);
    kept.set(mine(`reason ${id}`), because, true);
  }

  const sendable = () => unsent().filter((m) => !m.refused);

  const has = (m) => kept.get(mine(`out ${m.id}`)) !== null;
  const drop = (m) => {
    for (const what of ["out", "shut", "reason"]) kept.drop(mine(`${what} ${m.id}`));
    why.delete(m.id);
  };
  /** What a refusal left beside a message that another tab had taken off just then. A mark of 0 may
   *  be the room that a tab has just taken for a message which it writes next, so it stays. Whether
   *  the message is there is asked last: it was written before its mark became 1, and since the
   *  names were read it can have come. */
  function sweep() {
    for (const name of kept.names()) {
      const [, user, id] = /^(\S+) (?:shut|reason) (\S+)$/.exec(name) ?? [];
      if (id && kept.get(name) !== 0 && kept.get(`${user} out ${id}`) === null) kept.drop(name);
    }
  }

  function recorded(m, thread) {
    // Its thread can show it before the reply comes, and the other way round. Another tab can
    // have seen it first.
    const first = has(m);
    drop(m);
    if (first && m.model) {
      kept.set(mine("asked"), [...(kept.get(mine("asked")) ?? []), [m.id, m.model]].slice(-MOST_ASKED));
      if (m.keep) kept.set(mine(`model ${thread}`), { row: m.model });
      // Unit owner takes the model of the first message for the whole thread.
      else if (!m.to && m.model !== m.stands) kept.set(mine(`model ${thread}`), { row: null });
    }
    if (sent.delete(m.id)) went(m, thread);
  }

  /** Put the text of a message in this tab's box again, before what was written there since. It is
   *  taken off the others only once the tab has it. Whether it is there. */
  function back(id) {
    const m = kept.get(mine(`out ${id}`));
    if (!m || busy === id) return false;
    const { text, model, keep } = draft(m.where);
    const next = { text: [m.text, text].filter(Boolean).join("\n\n"), model: model ?? (m.model === m.stands ? null : m.model), keep: keep || m.keep };
    if (!own.set(mine(`draft ${m.where}`), next, true)) {
      why.set(id, NO_ROOM);
      return false;
    }
    const because = refusal(id);
    drop(m);
    sent.delete(id);
    if (because) refused.set(m.where, because);
    return true;
  }

  /** What was refused goes back by itself in the page that sent it. Another one, also the same tab
   *  once it is loaded again, shows it, and has it in its box only where the reader asks for that. */
  function reclaim() {
    for (const m of unsent()) if (m.refused && sent.has(m.id)) back(m.id);
  }

  /** Send one. Whether the next one may go. */
  async function one(m) {
    const who = signedIn();
    const began = era;
    busy = m.id;
    why.delete(m.id);
    draw();
    let next = false;
    try {
      const said = await send("api/chat", { id: m.id, ...(m.to && { thread: m.to }), text: m.text, ...(m.model && { model: m.model }) }, who);
      if (began !== era) return false;
      busy = null;
      // Unit owner has it and has not finished: its thread shows it once it has.
      if (said.error && has(m)) why.set(m.id, said.error);
      else if (said.error) next = true;
      else {
        recorded(m, said.thread);
        next = true;
      }
    } catch (e) {
      if (began !== era) return false;
      busy = null;
      // Its thread has shown it meanwhile, so the reply says nothing more.
      if (!has(m)) next = true;
      else if (e.status === 401 || e.changed) why.set(m.id, OUT);
      else if (REFUSED.includes(e.status)) {
        // It outlives this page, and is not sent again.
        refuse(m.id, e.message);
        next = true;
      } else why.set(m.id, e.status ? e.message : `The console did not reply, so it is not known whether your message was recorded (${e.message}). It is kept here until it is.`);
    }
    reclaim();
    draw();
    return next;
  }

  async function all() {
    const tried = new Set();
    for (;;) {
      const m = signedIn() && sendable().find((x) => !tried.has(x.id));
      if (!m) return;
      tried.add(m.id);
      if (!(await one(m))) return;
    }
  }

  /** Send all that is not recorded yet, each under its own id. */
  function run() {
    if (going) return going;
    const its = all().finally(() => { if (going === its) going = null; });
    going = its;
    return its;
  }

  let count = 0;

  return {
    draft, change, row, unsent, run,
    /** Whether what is written in the box `where` would be gone with the page. */
    loose: (where) => own.loose(mine(`draft ${where}`)),
    /** Say at the box `where` why something did not go. */
    fail(where, because) { refused.set(where, because); draw(); },
    /** Have a message in its box again. Those after it go on. */
    unsend(id) {
      const gone = back(id);
      draw();
      if (gone && sendable().length) run();
    },
    refused: (where) => refused.get(where) ?? "",
    /** The row that was asked for a message, or that answers in its thread. */
    asked: (m, thread) => kept.get(mine("asked"))?.find(([id]) => id === m.id)?.[1] ?? row(thread),

    /**
     * Send what is written in the box `where`, or `text`, to the thread `to`, `null` for a new
     * one. `about` is added where the text does not have it. A second tap finds the box empty, or
     * the same `text` on its way.
     */
    say(where, to, { text = null, about = "", from = "" } = {}) {
      const written = draft(where);
      const words = (text ?? written.text).trim();
      if (!signedIn() || !words) return null;
      const typed = text === null;
      if (!typed && sendable().some((m) => !m.own && m.to === to && m.text === words)) return run();
      const stands = row(to);
      count += 1;
      const m = {
        id: `say-${fresh()}`, to, where, from, at: now(), n: count,
        text: about && !words.includes(about) ? `${words}\n\n${about}` : words,
        model: typed ? row(to, written.model) : stands, stands, own: typed, keep: typed && written.keep,
      };
      // Only what the browser has is taken out of the box. The message comes last: from then on
      // another tab can send it.
      if (!kept.set(mine(`shut ${m.id}`), 0, true) || !kept.set(mine(`out ${m.id}`), m, true)) {
        drop(m);
        if (!typed && !written.text.includes(words)) change(where, { text: [written.text, words].filter(Boolean).join("\n\n") });
        this.fail(where, FULL);
        return null;
      }
      sent.set(m.id, m);
      if (typed) change(where, EMPTY);
      refused.delete(where);
      draw();
      return run();
    },

    /** Take off what its thread shows by now. What stood behind it goes on. */
    settle() {
      sweep();
      const before = sendable().length;
      // Also what this page has sent and another one has taken off: its thread opens here.
      const waiting = new Map([...sent.values(), ...unsent()].map((m) => [m.id, m]));
      if (!waiting.size) return;
      const threads = under(docs(), THREAD);
      for (const m of waiting.values()) {
        const at = threads.find(([, t]) => t.messages?.some((x) => x.id === m.id));
        if (at) recorded(m, at[0]);
      }
      reclaim();
      const left = sendable().length;
      if (left && left < before) run();
    },

    /** The user `id` is signed in: what another one left in this browser goes. */
    belongs(id) {
      const others = [kept, own].flatMap((all) => all.names().filter((name) => !name.startsWith(`${id} `)).map((name) => [all, name]));
      for (const [all, name] of others) all.drop(name);
      if (others.length) this.forget();
    },

    forget() {
      era += 1;
      // What is on its way is the last user's. The next one does not wait for it.
      [busy, going] = [null, null];
      why.clear();
      refused.clear();
      sent.clear();
    },

    /** The user has signed out: nothing of theirs stays. */
    clear() {
      for (const all of [kept, own]) for (const name of all.names()) all.drop(name);
      this.forget();
    },
  };
}
