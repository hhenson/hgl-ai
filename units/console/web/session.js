// Who is signed in, in the page's header. The page is read without a sign-in.

let info = null;

/** The signed-in user, or null: `user`, their handle, and `csrf`, which each request that
 *  acts for them carries. */
export const signedIn = () => (info?.csrf ? info : null);

/** Whether someone could sign in: not where no sign-in is set up. */
export const canSignIn = () => info?.sign_in === true;

const watchers = [];

/** Call `act` each time it was read who is signed in: soon after the page is loaded, and
 *  when a sign-in has ended. At once if it is known, which can be before `act` is here. */
export function onSession(act) {
  watchers.push(act);
  if (info) act();
}

/** Act for the signed-in user: post `said` as JSON, and give the JSON of the answer. A
 *  refusal is an Error with the console's words. */
export async function send(path, said) {
  if (!signedIn()) throw new Error("not signed in");
  try {
    const answer = await post(path, {
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ ...said, csrf: info.csrf }),
    });
    return await answer.json();
  } catch (e) {
    // The sign-in has ended, or another tab began a new one.
    if (e.status === 401 || e.status === 403) await ask().catch(() => {});
    throw e;
  }
}

async function post(path, request) {
  const answer = await fetch(path, { method: "POST", credentials: "same-origin", ...request });
  if (answer.ok) return answer;
  const { error } = await answer.json().catch(() => ({}));
  throw Object.assign(new Error(error || `HTTP ${answer.status}`), { status: answer.status });
}

/** What the header's own buttons send. */
const form = (path) => post(path, { body: new URLSearchParams({ csrf: info.csrf }) });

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
        const { redirect } = await (await form("auth/passkey/enrol")).json();
        location.assign(redirect);
      }), " ");
    }
    who.append(link("Passkeys", "auth/passkeys"), " ");
    who.append(button("Sign out", async () => { await form("auth/signout"); await ask(); }));
  } else if (info?.sign_in) {
    who.replaceChildren(link("Sign in", "signin"));
  } else {
    who.replaceChildren();
  }
}

async function ask() {
  const answer = await fetch("api/session", { credentials: "same-origin" });
  info = await answer.json();
  show();
  for (const act of watchers) act();
}

// Without an answer the page is as it is for a reader.
ask().catch(() => {});
