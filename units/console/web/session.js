// Who is signed in, in the page's header. The page is read without a sign-in.
import { dropPageKey, keepTicket, withPageKey } from "./key.js";
import { prove } from "./proof.js";

let info = null;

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

/** Call `act` when the user has signed out by the button, before the page is drawn without
 *  them. A sign-in that ended by itself calls nothing. */
export const onSignOut = (act) => leavers.push(act);

/** Act for the signed-in user: post `said` as JSON, and give the JSON of the answer. A
 *  refusal is an Error with the console's words. */
export async function send(path, said) {
  if (!signedIn()) throw new Error("not signed in");
  try {
    const answer = await post(path, {
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(said),
    });
    return await answer.json();
  } catch (e) {
    // The sign-in has ended.
    if (e.status === 401 || e.status === 403) await ask().catch(() => {});
    throw e;
  }
}

/** Have the signed-in user touch the passkey anew. What a tap brings along as its proof. */
export async function touch() {
  const { started, publicKey } = await send("auth/passkey/touch/start", {});
  return { started, credential: await prove(publicKey) };
}

async function post(path, { headers, body } = {}) {
  const request = { method: "POST", credentials: "same-origin", headers: withPageKey(headers), body };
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
    who.replaceChildren(info.user, " ");
    if (info.may_enrol) {
      who.append(button("Add a passkey for this device", async () => {
        const { redirect, ticket } = await (await post("auth/passkey/enrol")).json();
        keepTicket(ticket);
        location.assign(redirect);
      }), " ");
    }
    who.append(link("Passkeys", "auth/passkeys"), " ");
    who.append(button("Sign out", async () => {
      await post("auth/signout");
      dropPageKey();
      for (const act of leavers) act();
      await ask();
    }));
  } else if (info?.sign_in) {
    who.replaceChildren(link("Sign in", "signin"));
  } else {
    who.replaceChildren();
  }
}

async function ask() {
  const answer = await fetch("api/session", { credentials: "same-origin", headers: withPageKey() });
  info = await answer.json();
  show();
  for (const act of watchers) act();
}

// Without an answer the page is as it is for a reader.
ask().catch(() => {});
