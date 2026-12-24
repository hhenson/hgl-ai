// Who is signed in, in the page's header. The page is read without a sign-in.
import { dropPageKey, keepTicket, pageKey, withPageKey } from "./key.js";
import { prove } from "./proof.js";

let info = null;
/** The page key that `info` was read with. What is sent has this one, so the console refuses it
 *  once the browser is signed in otherwise. */
let bound = null;
/** The last user that the page has shown. */
let last = null;

/** The signed-in user, or null: `user` is their handle. */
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

/** Call `act` when the user has signed out by the button, or another one is signed in, before
 *  the page is drawn without them. A sign-in that ended by itself calls nothing. */
export const onSignOut = (act) => leavers.push(act);

/** Act for `who`, the user that the page showed when they decided: post `said` as JSON, and
 *  give the JSON of the answer. A refusal is an Error with the console's words. Where another
 *  user is signed in by now nothing is done, and the Error has the status 409. */
export async function send(path, said, who = signedIn()?.user) {
  const answer = await act(path, who, {
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(said),
  });
  return await answer.json();
}

/** Refuse what `who` decided, unless they are the one who is signed in. */
function mustBe(who) {
  const is = signedIn()?.user;
  if (!is || !who) throw Object.assign(new Error("not signed in"), { status: 401 });
  if (is === who) return;
  throw Object.assign(new Error(`Nothing was done: this page showed ${who}, and now ${is} is signed in. Decide again.`), { status: 409 });
}

async function act(path, who, request) {
  mustBe(who);
  // Another tab has signed in or out. The same user goes on.
  if (pageKey() !== bound) {
    await ask();
    mustBe(who);
  }
  try {
    return await post(path, request);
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
export async function touch(who = signedIn()?.user) {
  const { started, publicKey } = await send("auth/passkey/touch/start", {}, who);
  return { started, credential: await prove(publicKey) };
}

async function post(path, { headers, body } = {}) {
  const request = { method: "POST", credentials: "same-origin", headers: withPageKey(headers, bound), body };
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
    act().catch((e) => { b.textContent = `${label}: ${e.message}`; b.disabled = false; });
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
    const { user } = info;
    who.replaceChildren(user, " ");
    if (info.may_enrol) {
      who.append(button("Add a passkey for this device", async () => {
        const { redirect, ticket } = await (await act("auth/passkey/enrol", user)).json();
        keepTicket(ticket);
        location.assign(redirect);
      }), " ");
    }
    who.append(link("Passkeys", "auth/passkeys"), " ");
    who.append(button("Sign out", async () => {
      try {
        await act("auth/signout", user);
      } catch (e) {
        // One that is over already leaves nothing here either.
        if (signedIn()) throw e;
      }
      dropPageKey();
      leave();
      await ask();
    }));
  } else if (info?.sign_in) {
    who.replaceChildren(link("Sign in", "signin"));
  } else {
    who.replaceChildren();
  }
}

function leave() {
  last = null;
  for (const act of leavers) act();
}

async function ask() {
  const key = pageKey();
  const answer = await fetch("api/session", { credentials: "same-origin", headers: withPageKey({}, key) });
  const said = await answer.json();
  [info, bound] = [said, key];
  const user = signedIn()?.user;
  if (user && last && user !== last) leave();
  last = user ?? last;
  show();
  for (const act of watchers) act();
}

// Without an answer the page is as it is for a reader.
ask().catch(() => {});
