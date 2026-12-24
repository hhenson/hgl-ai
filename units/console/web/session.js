// Who is signed in, in the page's header. The page is read without a sign-in.
import { dropPageKey, keepTicket, pageKey, withPageKey } from "./key.js";
import { prove } from "./proof.js";

let info = null;
/** The page key that `info` was read with. What is sent has this one, so the console refuses it
 *  once the browser is signed in otherwise. */
let bound = null;
/** Why the last press of a button in the header did nothing. */
let failed = "";

/** The signed-in user, or null: `user` is what the header calls them, and `id` alone says who
 *  they are. Two can have one name. */
export const signedIn = () => (info?.user ? info : null);

/** Whether someone could sign in: not where no sign-in is set up. */
export const canSignIn = () => info?.sign_in === true;

const watchers = [];

/** Call `act` each time it was read who is signed in: soon after the page is loaded, and
 *  when a sign-in has ended. At once if it is known, which can be before `act` is here. */
export function onSession(act) {
  watchers.push(act);
  if (info) act();
}

const leavers = [];

/** Call `act` when the user has signed out by the button, before the page is drawn without
 *  them. A sign-in that ended by itself calls nothing. */
export const onSignOut = (act) => leavers.push(act);

/** Act for `who`, whom `signedIn` gave when they decided: post `said` as JSON, and give the
 *  JSON of the answer. A refusal is an Error with the console's words. Where another user is
 *  signed in by now nothing is done, and the Error has the status 409 and `changed`. */
export async function send(path, said, who = signedIn()) {
  const { answer } = await act(path, who, {
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(said),
  });
  return await answer.json();
}

/** Refuse what `who` decided, unless they are the one who is signed in. */
function mustBe(who) {
  const is = signedIn();
  if (!is || !who) throw Object.assign(new Error("not signed in"), { status: 401 });
  if (is.id === who.id) return;
  const now = is.user === who.user ? "another user of that name" : is.user;
  throw Object.assign(new Error(`Nothing was done: this page showed ${who.user}, and now ${now} is signed in. Decide again.`), { status: 409, changed: true });
}

/** The `answer`, and the page `key` of the session that it was asked in. */
async function act(path, who, request) {
  mustBe(who);
  // Another tab has signed in or out. The same user goes on.
  if (pageKey() !== bound) {
    await ask();
    mustBe(who);
  }
  const key = bound;
  try {
    return { answer: await post(path, key, request), key };
  } catch (e) {
    if (e.status === 401 || e.status === 403) {
      // The sign-in has ended, or became another one just now.
      await ask().catch(() => {});
      if (signedIn()) mustBe(who);
    }
    throw e;
  }
}

/** Have `who` touch the passkey anew. What a tap brings along as its proof. */
export async function touch(who = signedIn()) {
  const { started, publicKey } = await send("auth/passkey/touch/start", {}, who);
  return { started, credential: await prove(publicKey) };
}

async function post(path, key, { headers, body } = {}) {
  const request = { method: "POST", credentials: "same-origin", headers: withPageKey(headers, key), body };
  const answer = await fetch(path, request);
  if (answer.ok) return answer;
  const { error } = await answer.json().catch(() => ({}));
  throw Object.assign(new Error(error || `HTTP ${answer.status}`), { status: answer.status });
}

function button(label, act) {
  const b = document.createElement("button");
  b.type = "button";
  b.textContent = label;
  b.addEventListener("click", () => {
    b.disabled = true;
    // The header can have been drawn anew by then, without this button.
    act().catch((e) => { failed = `${label}: ${e.message}`; show(); });
  });
  return b;
}

function link(label, href) {
  const a = document.createElement("a");
  a.href = href;
  a.textContent = label;
  return a;
}

function show() {
  const who = document.getElementById("who");
  if (signedIn()) {
    const me = info;
    who.replaceChildren(me.user, " ");
    if (info.may_enrol) {
      who.append(button("Add a passkey for this device", async () => {
        const { answer } = await act("auth/passkey/enrol", me);
        const { redirect, ticket } = await answer.json();
        keepTicket(ticket);
        location.assign(redirect);
      }), " ");
    }
    who.append(link("Passkeys", "auth/passkeys"), " ");
    who.append(button("Sign out", async () => {
      try {
        const { key } = await act("auth/signout", me);
        dropPageKey(key);
      } catch (e) {
        // One that is over already leaves nothing here either. A key that is there by now is
        // of a newer sign-in.
        if (signedIn()) throw e;
      }
      // Meanwhile the page can have become another user's.
      if (!signedIn() || signedIn().id === me.id) for (const act of leavers) act();
      await ask();
    }));
  } else if (info?.sign_in) {
    who.replaceChildren(link("Sign in", "signin"));
  } else {
    who.replaceChildren();
  }
  if (failed) {
    const why = document.createElement("span");
    why.className = "failed";
    why.setAttribute("role", "alert");
    why.textContent = failed;
    who.append(" ", why);
  }
}

async function ask() {
  const key = pageKey();
  const answer = await fetch("api/session", { credentials: "same-origin", headers: withPageKey({}, key) });
  const said = await answer.json();
  // Another tab has signed in or out since: this answer is of before.
  if (pageKey() !== key) return ask();
  // Only a 401 says that nobody is signed in.
  if (!answer.ok && answer.status !== 401) throw Object.assign(new Error(said.error || `HTTP ${answer.status}`), { status: answer.status });
  [info, bound, failed] = [said, key, ""];
  show();
  for (const act of watchers) act();
}

// Without an answer the page is as it is for a reader.
ask().catch(() => {});
