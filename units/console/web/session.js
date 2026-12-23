// Who is signed in, in the page's header. The page is read without a sign-in.

let info = null;

/** The signed-in user, or null: `user`, their handle, and `csrf`, which each request that
 *  acts for them carries. */
export const signedIn = () => (info?.csrf ? info : null);

/** Whether someone could sign in: not where no sign-in is set up. */
export const canSignIn = () => info?.sign_in === true;

async function send(path) {
  const answer = await fetch(path, {
    method: "POST",
    credentials: "same-origin",
    body: new URLSearchParams({ csrf: info.csrf }),
  });
  if (answer.ok) return answer;
  const { error } = await answer.json().catch(() => ({}));
  throw new Error(error || `HTTP ${answer.status}`);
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

function show() {
  const who = document.getElementById("who");
  if (signedIn()) {
    who.replaceChildren(info.user, " ");
    if (info.may_enrol) {
      who.append(button("Add a passkey for this device", async () => {
        const { redirect } = await (await send("auth/passkey/enrol")).json();
        location.assign(redirect);
      }), " ");
    }
    who.append(button("Sign out", async () => { await send("auth/signout"); await ask(); }));
  } else if (info?.sign_in) {
    const link = document.createElement("a");
    link.href = "signin";
    link.textContent = "Sign in";
    who.replaceChildren(link);
  } else {
    who.replaceChildren();
  }
}

/** Ask who is signed in. The page hears `session` when that is known. */
export async function ask() {
  const answer = await fetch("api/session", { credentials: "same-origin" });
  info = await answer.json();
  show();
  document.dispatchEvent(new Event("session"));
}

// Without an answer the page is as it is for a reader.
ask().catch(() => {});
