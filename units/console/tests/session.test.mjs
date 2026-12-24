// What the page's parts that act for the user get of the sign-in. Run by
// tests/integration/signin.rs with node.
import assert from "node:assert/strict";
import { test } from "node:test";

const who = { replaceChildren(...parts) { this.parts = parts; }, append(...parts) { this.parts.push(...parts); } };
globalThis.document = {
  getElementById: () => who,
  createElement: () => ({ addEventListener(_, act) { this.click = act; }, setAttribute(name, value) { this[name] = value; } }),
};
/** What a browser keeps for one origin. */
const storage = () => {
  const kept = new Map();
  return { getItem: (k) => kept.get(k) ?? null, setItem: (k, v) => kept.set(k, v), removeItem: (k) => kept.delete(k) };
};
globalThis.localStorage = storage();
globalThis.sessionStorage = storage();
const gone = [];
globalThis.location = { assign: (to) => gone.push(to) };
const header = () => who.parts.map((p) => p.textContent ?? p).join("");

/** The console: what it answers next, and what it was asked. */
const answers = [];
const asked = [];
globalThis.fetch = async (path, request) => {
  asked.push([path, request]);
  const [status, body] = answers.shift();
  return { ok: status < 300, status, json: async () => (typeof body === "string" ? JSON.parse(body) : body) };
};

const OUT = [401, { error: "not signed in", sign_in: true }];
const signed = (user, may_enrol = false, id = `id of ${user}`) => [200, { id, user, may_enrol }];
/** The page key of the last request, or of the one at `i`. */
const keyOf = (i = -1) => asked.at(i)[1].headers["X-HGL-Page-Key"];

const { keepPageKey, keptTicket } = await import("./key.js");
keepPageKey("one");
answers.push(signed("Owner"));
const { onSession, send, signedIn, touch } = await import("./session.js");
const seen = [];
const early = [];
onSession(() => early.push(signedIn()?.user ?? null));
await new Promise((heard) => onSession(heard));
onSession(() => seen.push(signedIn()?.user ?? null));
const said = { choice: "option", option: "a" };

test("a watcher hears of the sign-in, whether it came before it or after", () => {
  assert.deepEqual(early, ["Owner"]);
  assert.deepEqual(seen, ["Owner"]);
  assert.equal(keyOf(), "one");
  assert.equal(header(), "Owner Passkeys Sign out");
});

test("what is sent has the page key, and the answer comes back", async () => {
  answers.push([200, { taken: true }]);
  assert.deepEqual(await send("api/x", said), { taken: true });
  const [path, request] = asked.at(-1);
  assert.deepEqual([path, request.method, request.headers["Content-Type"]], ["api/x", "POST", "application/json"]);
  assert.deepEqual(JSON.parse(request.body), said);
  assert.equal(keyOf(), "one");
});

test("a refusal says why, and the sign-in stands", async () => {
  const before = asked.length;
  answers.push([409, { error: "It was refused: answered already" }]);
  await assert.rejects(send("api/x", said), { message: "It was refused: answered already" });
  answers.push([502, "<html>"]);
  await assert.rejects(send("api/x", said), { message: "HTTP 502" });
  assert.equal(asked.length, before + 2);
  assert.equal(signedIn().user, "Owner");
});

test("a new touch is asked for in the session, and its proof goes back", async () => {
  const bytes = new Uint8Array([1, 2]).buffer;
  const wanted = [];
  const get = async ({ publicKey }) => {
    wanted.push(publicKey);
    return { id: "AQI", rawId: bytes, type: "public-key", response: { authenticatorData: bytes, clientDataJSON: bytes, signature: bytes } };
  };
  Object.defineProperty(globalThis, "navigator", { value: { credentials: { get } }, configurable: true });
  answers.push([200, { started: "s1", publicKey: { challenge: "AQI", allowCredentials: [{ id: "AQI" }] } }]);
  const { started, credential } = await touch();
  assert.deepEqual([asked.at(-1)[0], keyOf()], ["auth/passkey/touch/start", "one"]);
  assert.deepEqual([started, credential.rawId, credential.response.signature], ["s1", "AQI", "AQI"]);
  assert.deepEqual([...new Uint8Array(wanted[0].allowCredentials[0].id)], [1, 2]);
});

test("the key of a sign-in in another tab is taken at once", async () => {
  const before = asked.length;
  keepPageKey("two");
  answers.push(signed("Owner"), [200, {}]);
  await send("api/x", said);
  assert.deepEqual(asked.slice(before).map(([path]) => path), ["api/session", "api/x"]);
  assert.deepEqual([keyOf(-2), keyOf()], ["two", "two"]);
});

test("after another user signed in in another tab nothing is sent until they decide", async () => {
  const owner = signedIn();
  const before = asked.length;
  keepPageKey("others");
  answers.push(signed("Other"));
  await assert.rejects(send("api/x", said), { status: 409, message: /showed Owner, and now Other is signed in/ });
  assert.deepEqual(asked.slice(before).map(([path]) => path), ["api/session"]);
  assert.equal(header(), "Other Passkeys Sign out");
  // What Owner began before the header changed is not Other's either.
  await assert.rejects(send("api/x", said, owner), { status: 409, changed: true });
  await assert.rejects(touch(owner), { status: 409, changed: true });
  assert.equal(asked.length, before + 1);
  answers.push([200, {}]);
  await send("api/x", said);
  assert.equal(keyOf(), "others");
  keepPageKey("two");
  answers.push(signed("Owner"));
  await assert.rejects(send("api/x", said), { status: 409 });
});

test("two users of one name are two", async () => {
  const [before, owner] = [asked.length, signedIn()];
  keepPageKey("others");
  answers.push(signed("Owner", false, "another id"));
  await assert.rejects(send("api/x", said), { status: 409, changed: true, message: /another user of that name is signed in/ });
  await assert.rejects(touch(owner), { status: 409 });
  assert.deepEqual(asked.slice(before).map(([path]) => path), ["api/session"]);
  // The same user under another name is the same.
  keepPageKey("two");
  answers.push(signed("Renamed", false, "another id"), [200, {}]);
  await send("api/x", said);
  assert.equal(asked.at(-1)[0], "api/x");
  keepPageKey("one");
  answers.push(signed("Owner"));
  await assert.rejects(send("api/x", said), { status: 409 });
  keepPageKey("two");
  answers.push(signed("Owner"), [200, {}]);
  await send("api/x", said);
});

test("where it cannot be read who is signed in nothing is sent", async () => {
  const before = asked.length;
  keepPageKey("three");
  answers.push([503, { error: "try again" }]);
  await assert.rejects(send("api/x", said), { status: 503, message: "try again" });
  assert.deepEqual([asked.length, signedIn().user], [before + 1, "Owner"]);
  keepPageKey("two");
});

test("a sign-in that changes while a send is under way does not get it", async () => {
  // The other tab's key comes after this page looked: the console is asked with the page's own.
  const before = asked.length;
  const { fetch } = globalThis;
  globalThis.fetch = (path, request) => {
    if (path === "api/x") keepPageKey("others");
    return fetch(path, request);
  };
  answers.push([401, { error: "not signed in" }], signed("Other"));
  await assert.rejects(send("api/x", said), { status: 409, message: /now Other is signed in/ });
  globalThis.fetch = fetch;
  assert.deepEqual(asked.slice(before).map(([path]) => path), ["api/x", "api/session"]);
  assert.deepEqual([keyOf(-2), keyOf()], ["two", "others"]);
  keepPageKey("two");
  answers.push(signed("Owner"));
  await assert.rejects(send("api/x", said), { status: 409 });
});

test("a refusal of the sign-in is looked into, and nothing is sent twice", async () => {
  const before = asked.length;
  answers.push([403, { error: "not from the console's page" }], signed("Owner"));
  const heard = seen.length;
  await assert.rejects(send("api/x", said), /not from the console/);
  assert.deepEqual(asked.slice(before).map(([path]) => path), ["api/x", "api/session"]);
  assert.deepEqual(seen.slice(heard), ["Owner"]);
});

test("when the sign-in has ended the watcher hears it, and nothing more is sent", async () => {
  answers.push([401, { error: "not signed in" }], OUT);
  await assert.rejects(send("api/x", said), /not signed in/);
  assert.deepEqual([seen.at(-1), signedIn(), header()], [null, null, "Sign in"]);
  const before = asked.length;
  await assert.rejects(send("api/x", said), /not signed in/);
  assert.equal(asked.length, before);
});

test("a browser that keeps no site data is still offered the sign-in", async () => {
  const kept = globalThis.localStorage;
  globalThis.localStorage = { getItem() { throw new Error("The operation is insecure."); } };
  answers.push(OUT);
  const page = await import("./session.js?refusing");
  await new Promise((heard) => page.onSession(heard));
  assert.deepEqual([page.signedIn(), header(), keyOf()], [null, "Sign in", undefined]);
  globalThis.localStorage = kept;
});

/** Press the header's button of this name, and let its requests end. */
async function press(label) {
  who.parts.find((p) => p.textContent === label).click();
  await new Promise((done) => setImmediate(done));
}

test("the header's buttons send the page key, also to sign out", async () => {
  keepPageKey("three");
  answers.push(signed("Owner", true));
  const page = await import("./session.js?another");
  await new Promise((heard) => page.onSession(heard));

  answers.push([200, { redirect: "/auth/device", ticket: "t1" }]);
  await press("Add a passkey for this device");
  assert.deepEqual([asked.at(-1)[0], keyOf()], ["auth/passkey/enrol", "three"]);
  assert.deepEqual([gone, keptTicket()], [["/auth/device"], "t1"]);

  // One that fails leaves the sign-in as it is, and what was written.
  const left = [];
  page.onSignOut(() => left.push(asked.at(-1)[0]));
  answers.push([500, {}]);
  await press("Sign out");
  assert.equal(localStorage.getItem("hgl_v3_page_key"), "three");
  assert.deepEqual(left, []);
  assert.equal(header(), "Owner Add a passkey for this device Passkeys Sign out Sign out: HTTP 500");
  assert.equal(who.parts.at(-1).role, "alert");
  answers.push([200, {}], OUT);
  await press("Sign out");
  assert.deepEqual(asked.slice(-2).map(([path]) => path), ["auth/signout", "api/session"]);
  // Before the page is drawn anew.
  assert.deepEqual(left, ["auth/signout"]);
  assert.deepEqual([keyOf(-2), keyOf()], ["three", "three"]);
  assert.deepEqual([page.signedIn(), header()], [null, "Sign in"]);
});

/** A page of its own, on which Owner is signed in with the page key `key`. */
async function ownPage(key) {
  keepPageKey(key);
  answers.push(signed("Owner", true));
  const page = await import(`./session.js?${key}`);
  await new Promise((heard) => page.onSession(heard));
  const left = [];
  page.onSignOut(() => left.push(page.signedIn()?.user ?? null));
  return { page, left };
}

test("the header's buttons do nothing for another user, and say so", async () => {
  const { page, left } = await ownPage("four");
  for (const [label, key, user] of [["Add a passkey for this device", "five", "Other"], ["Sign out", "six", "Owner"]]) {
    const before = asked.length;
    keepPageKey(key);
    answers.push(signed(user, true));
    await press(label);
    assert.deepEqual(asked.slice(before).map(([path]) => path), ["api/session"], label);
    assert.equal(page.signedIn().user, user);
    assert.match(header(), new RegExp(`${label}: Nothing was done: .* now ${user} is signed in`));
  }
  assert.deepEqual([left, localStorage.getItem("hgl_v3_page_key")], [[], "six"]);
  // The same user signed in anew, and then the request fails.
  keepPageKey("seven");
  answers.push(signed("Owner", true), [500, {}]);
  await press("Sign out");
  assert.match(header(), /Sign out: HTTP 500$/);
  // What was said goes once the header is read again.
  keepPageKey("eight");
  answers.push(signed("Owner", true), [200, {}]);
  await page.send("api/x", said);
  assert.equal(header(), "Owner Add a passkey for this device Passkeys Sign out");
});

test("a sign-out of a sign-in that is over leaves nothing of its user", async () => {
  const { left } = await ownPage("nine");
  answers.push(OUT, OUT, OUT);
  await press("Sign out");
  assert.deepEqual([left, header()], [[null], "Sign in"]);
});

test("a sign-out deletes no page key, so none of a newer sign-in", async (t) => {
  // Between a look at the key and its removal another tab can keep its own.
  const { removeItem } = localStorage;
  const removed = [];
  localStorage.removeItem = (name) => { removed.push(name); removeItem(name); };
  t.after(() => { localStorage.removeItem = removeItem; });
  const { fetch } = globalThis;
  /** Another tab signs in while `at` is asked. */
  const during = (at, key) => {
    globalThis.fetch = (path, request) => {
      if (path === at) {
        globalThis.fetch = fetch;
        keepPageKey(key);
      }
      return fetch(path, request);
    };
  };
  // While the page reads that its own sign-in is over.
  const { page, left } = await ownPage("ten");
  during("api/session", "newer");
  answers.push(OUT, OUT, signed("Other", true));
  await press("Sign out");
  assert.deepEqual([localStorage.getItem("hgl_v3_page_key"), page.signedIn().user, left], ["newer", "Other", []]);
  assert.match(header(), /now Other is signed in/);
  // While its own sign-in is signed out.
  const next = await ownPage("eleven");
  during("auth/signout", "newest");
  answers.push([200, {}], signed("Other", true));
  await press("Sign out");
  assert.deepEqual([localStorage.getItem("hgl_v3_page_key"), next.page.signedIn().user, next.left], ["newest", "Other", ["Owner"]]);
  assert.deepEqual(removed, []);
});
