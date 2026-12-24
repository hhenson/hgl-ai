// Passkey ceremonies for the server-rendered sign-in pages.
import { dropTicket, keepPageKey, keptTicket, mustKeep, withPageKey } from "./key.js";

function b64urlToBuf(s) {
  s = s.replace(/-/g, "+").replace(/_/g, "/");
  while (s.length % 4) s += "=";
  const bin = atob(s);
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
  return out.buffer;
}

function bufToB64url(buf) {
  const bytes = new Uint8Array(buf);
  let bin = "";
  for (const b of bytes) bin += String.fromCharCode(b);
  return btoa(bin).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

function say(text) {
  const el = document.getElementById("auth-status");
  if (el) el.textContent = text;
}

async function ask(url, request) {
  const r = await fetch(url, { credentials: "same-origin", ...request });
  const data = await r.json().catch(() => ({}));
  if (!r.ok) throw Object.assign(new Error(data.error || ("HTTP " + r.status)), { status: r.status });
  return data;
}

const post = (url, body = {}) => ask(url, {
  method: "POST",
  headers: withPageKey({ "Content-Type": "application/json" }),
  body: JSON.stringify(body),
});

/** The ticket to register with: in the page after a provider, else brought along in the tab. */
const ticket = () => document.getElementById("passkey-register")?.dataset.ticket || keptTicket();

/** Signed in: the answer has the page key, and nothing gives it again. */
function enter({ page_key, redirect }) {
  keepPageKey(page_key);
  window.location.assign(redirect || "/");
}

async function register() {
  mustKeep();
  say("Waiting for your passkey…");
  const opts = await post("/auth/passkey/register/start", { ticket: ticket() });
  const pk = opts.publicKey;
  pk.challenge = b64urlToBuf(pk.challenge);
  pk.user.id = b64urlToBuf(pk.user.id);
  (pk.excludeCredentials || []).forEach((c) => { c.id = b64urlToBuf(c.id); });
  const cred = await navigator.credentials.create({ publicKey: pk });
  const resp = cred.response;
  const credential = {
    id: cred.id,
    rawId: bufToB64url(cred.rawId),
    type: cred.type,
    response: {
      attestationObject: bufToB64url(resp.attestationObject),
      clientDataJSON: bufToB64url(resp.clientDataJSON),
      transports: resp.getTransports ? resp.getTransports() : undefined,
    },
    extensions: cred.getClientExtensionResults ? cred.getClientExtensionResults() : {},
  };
  const done = await post("/auth/passkey/register/finish", { ticket: ticket(), credential });
  dropTicket();
  enter(done);
}

async function signin() {
  mustKeep();
  say("Waiting for your passkey…");
  const opts = await post("/auth/passkey/login/start");
  const pk = opts.publicKey;
  pk.challenge = b64urlToBuf(pk.challenge);
  (pk.allowCredentials || []).forEach((c) => { c.id = b64urlToBuf(c.id); });
  const cred = await navigator.credentials.get({ publicKey: pk });
  const resp = cred.response;
  const credential = {
    id: cred.id,
    rawId: bufToB64url(cred.rawId),
    type: cred.type,
    response: {
      authenticatorData: bufToB64url(resp.authenticatorData),
      clientDataJSON: bufToB64url(resp.clientDataJSON),
      signature: bufToB64url(resp.signature),
      userHandle: resp.userHandle ? bufToB64url(resp.userHandle) : null,
    },
    extensions: cred.getClientExtensionResults ? cred.getClientExtensionResults() : {},
  };
  enter(await post("/auth/passkey/login/finish", { started: opts.started, credential }));
}

function wire(id, fn) {
  const b = document.getElementById(id);
  if (!b) return;
  if (!window.PublicKeyCredential) {
    say("This browser has no passkey support.");
    b.disabled = true;
    return;
  }
  b.addEventListener("click", () => {
    b.disabled = true;
    fn().catch((e) => { say("Not signed in: " + e.message); b.disabled = false; });
  });
}

/** One passkey of the list, with a way to take a lost device's off. That can be the one in
 *  use here too. */
function row(p) {
  const li = document.createElement("li");
  li.append(`Added ${p.added_at}, last used ${p.last_used ?? "never"} `);
  if (p.in_use) {
    const mark = document.createElement("strong");
    mark.textContent = "You are signed in with this one.";
    li.append(mark, " ");
  }
  const b = document.createElement("button");
  b.type = "button";
  b.textContent = "Remove";
  b.addEventListener("click", () => {
    const ask = p.in_use
      ? "Remove the passkey that you are signed in with? This device is signed out too. To get in again you need another passkey, or GitHub, Apple or Google where it is set up."
      : "Remove this passkey? Every device that signed in with it is signed out at once.";
    if (!window.confirm(ask)) return;
    b.disabled = true;
    post("/auth/passkey/remove", { id: p.id })
      .then(() => window.location.reload())
      .catch((e) => { say("Not removed: " + e.message); b.disabled = false; });
  });
  li.append(b);
  return li;
}

/** The user's passkeys. Only a request with the page key gets them. */
async function list(into) {
  try {
    const { passkeys } = await ask("/api/passkeys", { headers: withPageKey() });
    into.replaceChildren(...passkeys.map(row));
  } catch (e) {
    if (e.status === 401) window.location.replace("/signin");
    else say("The list could not be read: " + e.message);
  }
}

// A module runs once the page is read.
const passkeys = document.querySelector(".passkeys");
if (passkeys) list(passkeys);
if (document.getElementById("passkey-register") && !ticket()) window.location.replace("/signin");
wire("passkey-register", register);
wire("passkey-signin", signin);
