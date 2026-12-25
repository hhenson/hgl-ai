// What the sign-in pages' script keeps and sends: the page key and the ticket. Run by
// tests/integration/signin.rs with node.
import assert from "node:assert/strict";
import { test } from "node:test";

/** What a browser keeps for one origin. */
const storage = () => {
  const kept = new Map();
  return { getItem: (k) => kept.get(k) ?? null, setItem: (k, v) => kept.set(k, v), removeItem: (k) => kept.delete(k) };
};
globalThis.localStorage = storage();
globalThis.sessionStorage = storage();

const element = () => ({
  dataset: {}, parts: [], disabled: false,
  addEventListener(_, act) { this.click = act; },
  append(...parts) { this.parts.push(...parts); },
  replaceChildren(...parts) { this.parts = parts; },
});
/** The page that is open: its elements by id, and the list of passkeys. */
let page = {};
globalThis.document = {
  getElementById: (id) => page[id] ?? null,
  querySelector: () => page.passkeys ?? null,
  createElement: () => element(),
};
const gone = [];
const confirmed = [];
globalThis.window = {
  PublicKeyCredential: {},
  confirm: (ask) => { confirmed.push(ask); return true; },
  location: { assign: (to) => gone.push(to), replace: (to) => gone.push(to), reload: () => gone.push("again") },
};

const bytes = new Uint8Array([1, 2]).buffer;
const response = { attestationObject: bytes, clientDataJSON: bytes, authenticatorData: bytes, signature: bytes };
const credential = async () => ({ id: "AQI", rawId: bytes, type: "public-key", response });
Object.defineProperty(globalThis, "navigator", {
  value: { credentials: { create: credential, get: credential } }, configurable: true,
});

/** The console: what it answers next, and what it was asked. */
const answers = [];
const asked = [];
globalThis.fetch = async (path, request) => {
  asked.push({ path, key: request.headers["X-HGL-Page-Key"], body: request.body && JSON.parse(request.body) });
  const [status, body] = answers.shift();
  return { ok: status < 300, status, json: async () => body };
};

let opened = 0;
/** Open a page with these elements, as a browser that runs the script anew. */
async function open(elements) {
  page = elements;
  await import(`./passkey.js?${opened += 1}`);
  await settled();
}
/** The answers here are all at hand, so what they set off is over by then. */
const settled = () => new Promise((done) => setImmediate(done));
const press = async (b) => { b.click(); await settled(); };
const create = () => [200, { publicKey: { challenge: "AQI", user: { id: "AQI" } } }];
const key = () => localStorage.getItem("hgl_v3_page_key");

test("a sign-in keeps the page key that its answer gives", async () => {
  const button = element();
  await open({ "passkey-signin": button });
  answers.push([200, { publicKey: { challenge: "AQI" }, started: "s1" }], [200, { redirect: "/", page_key: "k1" }]);
  await press(button);
  const { started, credential } = asked.at(-1).body;
  assert.deepEqual([started, credential.id], ["s1", "AQI"]);
  assert.deepEqual([key(), gone.pop()], ["k1", "/"]);
});

test("after a provider the ticket is the page's, and goes with both requests", async () => {
  sessionStorage.setItem("hgl_v3_ticket", "an older one");
  const button = Object.assign(element(), { dataset: { ticket: "t1" } });
  await open({ "passkey-register": button });
  answers.push(create(), [200, { redirect: "/", page_key: "k2" }]);
  await press(button);
  const [start, finish] = asked.slice(-2);
  assert.deepEqual([start.body, start.key], [{ ticket: "t1" }, "k1"]);
  assert.deepEqual([finish.body.ticket, finish.body.credential.id, finish.key], ["t1", "AQI", "k1"]);
  assert.deepEqual([key(), gone.pop()], ["k2", "/"]);
  assert.equal(sessionStorage.getItem("hgl_v3_ticket"), null);
});

test("by a known passkey the tab brings the ticket, until it has registered one", async () => {
  sessionStorage.setItem("hgl_v3_ticket", "t2");
  const [button, status] = [Object.assign(element(), { dataset: { ticket: "" } }), element()];
  await open({ "passkey-register": button, "auth-status": status });
  answers.push(create(), [400, { error: "the passkey did not register" }]);
  await press(button);
  assert.deepEqual([status.textContent, button.disabled], ["Not signed in: the passkey did not register", false]);
  answers.push(create(), [200, { redirect: "/", page_key: "k3" }]);
  await press(button);
  assert.equal(asked.at(-1).body.ticket, "t2");
  assert.deepEqual([key(), gone.pop()], ["k3", "/"]);

  // Without one there is nothing to register with.
  await open({ "passkey-register": button });
  assert.equal(gone.pop(), "/signin");
});

test("a browser that keeps no site data is told so, before it has a session", async () => {
  const kept = globalThis.localStorage;
  const refuse = () => { throw new Error("The operation is insecure."); };
  const refusing = { getItem: refuse, setItem: refuse, removeItem: refuse };
  const forgetting = { getItem: () => null, setItem() {}, removeItem() {} };
  for (const none of [refusing, forgetting]) {
    globalThis.localStorage = none;
    for (const id of ["passkey-signin", "passkey-register"]) {
      const [button, status] = [Object.assign(element(), { dataset: { ticket: "t3" } }), element()];
      await open({ [id]: button, "auth-status": status });
      const before = asked.length;
      await press(button);
      assert.match(status.textContent, /^Not signed in: the browser must keep site data for this page\./);
      assert.deepEqual([asked.length, button.disabled, gone.length], [before, false, 0]);
    }
  }
  globalThis.localStorage = kept;
  assert.equal(key(), "k3");
});

test("an answer without a page key is not kept as one", async () => {
  const [button, status] = [element(), element()];
  await open({ "passkey-signin": button, "auth-status": status });
  answers.push([200, { publicKey: { challenge: "AQI" } }], [200, { redirect: "/" }]);
  await press(button);
  assert.match(status.textContent, /has no page key/);
  assert.deepEqual([key(), gone.length], ["k3", 0]);
  assert.equal(localStorage.getItem("hgl_v3_probe"), null);
});

test("the list of passkeys is asked for with the key", async () => {
  const [passkeys, status] = [element(), element()];
  const row = (id, in_use) => ({ id, in_use, added_at: "then", last_used: null });
  answers.push([200, { passkeys: [row("a", false), row("b", true)] }]);
  await open({ passkeys, "auth-status": status });
  assert.deepEqual(asked.at(-1), { path: "/api/passkeys", key: "k3", body: undefined });
  const said = passkeys.parts.map((li) => li.parts.map((p) => p.textContent ?? p).join(""));
  assert.deepEqual(said, [
    "Added then, last used never Remove",
    "Added then, last used never You are signed in with this one. Remove",
  ]);
  answers.push([200, { removed: "a" }]);
  await press(passkeys.parts[0].parts[1]);
  assert.deepEqual(asked.at(-1), { path: "/auth/passkey/remove", key: "k3", body: { id: "a" } });
  assert.equal(gone.pop(), "again");
  answers.push([200, { removed: "b" }]);
  await press(passkeys.parts[1].parts.at(-1));
  assert.deepEqual([asked.at(-1).body, gone.pop()], [{ id: "b" }, "again"]);
  assert.match(confirmed[0], /Every device that signed in with it/);
  assert.match(confirmed[1], /This device is signed out too/);

  answers.push([500, { error: "no" }]);
  await open({ passkeys, "auth-status": status });
  assert.deepEqual([status.textContent, gone.length], ["The list could not be read: no", 0]);
  answers.push([401, { error: "not signed in" }]);
  await open({ passkeys });
  assert.equal(gone.pop(), "/signin");
});
