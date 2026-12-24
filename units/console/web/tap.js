// The owner's tap on a proposal's card (src/tap.rs): what is sent, once, and what the card says
// of it. It knows no element, so node tests it.
import { differs } from "./model.js";

const OUT = "You are no longer signed in. Nothing was done.";
const LATE = "Your tap did nothing: this card no longer waits for it.";
const GONE = "Your tap did nothing: the sign-in has changed since. Decide again.";
const CHANGED = "Your tap did nothing: the card has changed since you saw it. Look at it again.";

/**
 * `send`, `touch` and `signedIn` are the session's: a tap is of the user it began with. `find`
 * gives a card by its row as the documents have it now, `draw` draws the page and `now` is the
 * hub's time.
 */
export function tapping({ send, touch, signedIn, find, draw, now }) {
  /** The last tap on each card, and each thing that a card has shown, as text. */
  const taps = new Map();
  const faces = new Map();
  /** One more with each `clear`: what was begun before it is not the next user's. */
  let era = 0;

  /** What `card` says of the last tap: `busy` while it is sent, `why` it did nothing, `at`
   *  which time it was taken, `changed` since the reader saw it; `off`: no button is on. */
  function of(card) {
    const t = taps.get(card.row) ?? {};
    const first = JSON.parse(faces.get(card.row)?.[0] ?? "null");
    const saw = t.saw ?? first;
    return {
      busy: t.busy ?? "",
      off: Boolean(t.busy) || t.taken === card.mark,
      at: t.at ?? null,
      // What nobody knew is settled once the record goes on.
      why: t.why && (t.stays || t.state === card.state) ? t.why : "",
      changed: saw && card.state === "waiting" ? differs(saw, card) : [],
    };
  }

  /** The number of what `card` shows now. A button has it, so a tap says what it was on. */
  function face(card) {
    const all = faces.get(card.row) ?? [];
    const says = JSON.stringify(card.saw);
    if (!all.includes(says)) faces.set(card.row, [...all, says]);
    return faces.get(card.row).indexOf(says);
  }

  /** `what`: `accept`, `decline` or `back`. */
  async function tap(what, row, number) {
    const card = find(row);
    const seen = JSON.parse(faces.get(row)?.[number] ?? "null");
    if (!card || !seen || of(card).off) return;
    const say = (t) => { taps.set(row, { state: card.state, ...t }); draw(); };
    if (!(what === "back" ? card.back : card.state === "waiting")) return say({ why: LATE, stays: true });
    if (differs(seen, card).length) return say({ why: CHANGED, saw: seen });
    const who = signedIn();
    if (!who) return say({ why: OUT });
    const began = era;
    /** The user has changed: only that nothing was done is said, and not over a newer tap. */
    const over = (why) => { if (why && !taps.has(row)) say({ why }); };
    const said = { seen };
    if (card.touch && what !== "decline") {
      say({ busy: "Waiting for your passkey…" });
      try {
        said.touch = await touch(who);
      } catch (e) {
        if (began !== era) return over(e.changed ? e.message : GONE);
        if (e.status === 409) return say({ why: e.message });
        return say({ why: e.status === 401 ? OUT : `Nothing was done, since your passkey was not touched: ${e.message}` });
      }
    }
    if (began !== era) return over(GONE);
    say({ busy: "Sending…" });
    try {
      const { error } = await send(`api/threads/${card.thread}/proposals/${encodeURIComponent(card.id)}/${what}`, said, who);
      if (began !== era) return;
      // Taken and not recorded yet: it can still be refused.
      if (error) return say({ why: error });
      // The buttons stay off until the proposal's own record goes on.
      say({ taken: card.mark, at: what === "accept" ? now() : null });
    } catch (e) {
      if (began !== era) over(e.changed && e.message);
      else if (e.status === 401) say({ why: OUT });
      // A refusal is an end, whatever the card says by then.
      else if (e.status) say({ why: e.message, stays: e.status === 409, saw: seen });
      else say({ why: `The console did not reply, so it is not known whether your tap was recorded (${e.message}). If this card stays as it is, tap again.` });
    }
  }

  return { of, face, tap, clear: () => { taps.clear(); era += 1; } };
}
