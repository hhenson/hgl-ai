import assert from "node:assert/strict";
import { test } from "node:test";
import { listen } from "./live.js";

test("silence before and after a beat, browser retry and a terminal error", () => {
  let now = 1;
  const sources = [], timers = [], updates = [], lost = [];
  const open = () => {
    const source = { CLOSED: 2, readyState: 0, close() { this.closed = true; } };
    sources.push(source);
    return source;
  };
  const tick = listen(open, () => now, (fn) => timers.push(fn), () => 100,
    (update) => updates.push(update), (at) => lost.push(at));
  now = 302;
  tick();
  assert.ok(sources[0].closed);
  assert.deepEqual(lost, [1]);
  sources[0].onmessage({ data: "0" });
  sources[1].onerror();
  assert.equal(timers.length, 0);
  now = 500;
  sources[1].onmessage({ data: "1" });
  now = 700;
  tick();
  assert.equal(sources.length, 2);
  now = 801;
  tick();
  assert.ok(sources[1].closed);
  assert.deepEqual(updates, [1]);
  sources[2].readyState = 2;
  sources[2].onerror();
  sources[2].onerror();
  now = 1200;
  tick();
  assert.equal(sources.length, 3);
  assert.equal(timers.length, 1);
  timers[0]();
  tick();
  assert.equal(sources.length, 4);
});
