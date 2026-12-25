// What belongs to the user at the page, and what the next one finds of it. Run by
// tests/integration.rs with node.
import assert from "node:assert/strict";
import { test } from "node:test";
import { desk } from "./drafts.js";

/** One tab's storage, which outlives the page. */
function tab() {
  const kept = new Map();
  const storage = { getItem: (k) => kept.get(k) ?? null, setItem: (k, v) => kept.set(k, v), removeItem: (k) => kept.delete(k) };
  return { kept, page: () => desk(() => storage) };
}

test("a draft is there again after a reload for its own user alone", () => {
  const { kept, page } = tab();
  const first = page();
  assert.equal(first.belongs("a"), true);
  first.drafted("q-1", { choice: "other" });
  first.drafted("q-1", { text: "not before noon" });
  const same = page();
  assert.equal(same.belongs("a"), false);
  assert.deepEqual(same.drafts, { "q-1": { choice: "other", text: "not before noon" } });
  const other = page();
  assert.equal(other.belongs("b"), true);
  assert.deepEqual([other.drafts, kept.size], [{}, 0]);
});

test("a draft whose user is not stated is nobody's", () => {
  const { kept, page } = tab();
  kept.set("drafts", JSON.stringify({ "q-1": { choice: "other" } }));
  assert.deepEqual(page().drafts, {});
  kept.set("drafts", "{");
  assert.deepEqual(page().drafts, {});
});

test("a sign-out leaves nothing", () => {
  const { kept, page } = tab();
  const one = page();
  one.belongs("a");
  one.drafted("q-1", { choice: "other" });
  one.begin("q-1").ended({ why: "no" });
  one.clear();
  assert.deepEqual([one.drafts, one.tries.size, kept.size], [{}, 0, 0]);
});

test("a browser that keeps no site data has the drafts in memory", () => {
  const one = desk(() => { throw new Error("The operation is insecure."); });
  one.belongs("a");
  one.drafted("q-1", { choice: "other" });
  assert.deepEqual(one.drafts, { "q-1": { choice: "other" } });
  one.drafted("q-1");
  assert.deepEqual(one.drafts, {});
});

test("a reply that comes after the user changed is nothing to the next one", () => {
  const one = tab().page();
  one.belongs("a");
  const before = one.begin("new-way");
  before.ended({ busy: true });
  assert.equal(before.holds(), true);
  one.belongs("b");
  one.drafted("new-way", { text: "of b" });
  before.ended({ taken: true });
  assert.deepEqual([before.holds(), one.tries.size, one.drafts["new-way"].text], [false, 0, "of b"]);
  // Also once the first one is back.
  one.belongs("a");
  assert.equal(before.holds(), false);
});

test("that nothing was done since the user changed is said, but not over the next one's try", () => {
  const one = tab().page();
  one.belongs("a");
  const [first, second] = [one.begin("q-1"), one.begin("q-2")];
  one.belongs("b");
  const changed = Object.assign(new Error("Nothing was done"), { changed: true });
  first.ended({ why: changed.message }, changed);
  assert.equal(one.tries.get("q-1").why, "Nothing was done");
  one.begin("q-2").ended({ busy: true });
  second.ended({ why: changed.message }, changed);
  assert.deepEqual(one.tries.get("q-2"), { busy: true });
});
