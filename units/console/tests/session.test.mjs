// What the page's parts that act for the user get of the sign-in. Run by
// tests/integration/signin.rs with node.
import assert from "node:assert/strict";
import { test } from "node:test";

const who = { replaceChildren(...parts) { this.parts = parts; }, append(...parts) { this.parts.push(...parts); } };
globalThis.document = {
  getElementById: () => who,
  createElement: () => ({ addEventListener() {} }),
};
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
const signed = (csrf) => [200, { user: "Owner", csrf, may_enrol: false }];

answers.push(signed("one"));
const { onSession, send, signedIn } = await import("./session.js");
const seen = [];
const early = [];
onSession(() => early.push(signedIn()?.csrf ?? null));
await new Promise((heard) => onSession(heard));
onSession(() => seen.push(signedIn()?.csrf ?? null));
const said = { choice: "option", option: "a" };

test("a watcher hears of the sign-in, whether it came before it or after", () => {
  assert.deepEqual(early, ["one"]);
  assert.deepEqual(seen, ["one"]);
  assert.equal(header(), "Owner Passkeys Sign out");
});

test("what is sent has the token, and the answer comes back", async () => {
  answers.push([200, { taken: true }]);
  assert.deepEqual(await send("api/x", said), { taken: true });
  const [path, request] = asked.at(-1);
  assert.deepEqual([path, request.method, request.headers["Content-Type"]], ["api/x", "POST", "application/json"]);
  assert.deepEqual(JSON.parse(request.body), { ...said, csrf: "one" });
});

test("a refusal says why, and the sign-in stands", async () => {
  const before = asked.length;
  answers.push([409, { error: "It was refused: answered already" }]);
  await assert.rejects(send("api/x", said), { message: "It was refused: answered already" });
  answers.push([502, "<html>"]);
  await assert.rejects(send("api/x", said), { message: "HTTP 502" });
  assert.equal(asked.length, before + 2);
  assert.equal(signedIn().csrf, "one");
});

test("a sign-in of another tab is taken over, and nothing is sent twice", async () => {
  const before = asked.length;
  answers.push([403, { error: "Invalid origin or session token." }], signed("two"));
  await assert.rejects(send("api/x", said), /Invalid origin/);
  assert.deepEqual(asked.slice(before).map(([path]) => path), ["api/x", "api/session"]);
  assert.equal(seen.at(-1), "two");
});

test("when the sign-in has ended the watcher hears it, and nothing more is sent", async () => {
  answers.push([401, { error: "not signed in" }], OUT);
  await assert.rejects(send("api/x", said), /not signed in/);
  assert.deepEqual([seen.at(-1), signedIn(), header()], [null, null, "Sign in"]);
  const before = asked.length;
  await assert.rejects(send("api/x", said), /not signed in/);
  assert.equal(asked.length, before);
});
