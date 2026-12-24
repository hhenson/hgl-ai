// A browser that ends or hangs is a failure that says where, and leaves nothing that keeps node
// from its end (hgl-ai#4314). Run by tests/integration.rs with node. It needs no browser.
import assert from "node:assert/strict";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { mock, test } from "node:test";
import { HANG_MS, open, start } from "./browser.mjs";

/** A script in the browser's place. */
function script(t, text) {
  const dir = mkdtempSync(join(tmpdir(), "no-browser-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const program = join(dir, "browser");
  writeFileSync(program, `#!/bin/sh\n${text}\n`, { mode: 0o755 });
  return program;
}

/** Whether a server of this process still listens, once what was closed is gone. */
async function listens() {
  await new Promise(setImmediate);
  await new Promise(setImmediate);
  return process.getActiveResourcesInfo().includes("TCPServerWrap");
}

test("a browser that ends at once is reported with its words", async (t) => {
  const chrome = start(script(t, "echo 'no socket for you' >&2; exit 3"));
  await assert.rejects(open(chrome, "."), /the browser ended: 3\nno socket for you/);
  assert.equal(await listens(), false);
  await chrome.close();
});

test("a browser that does not start is reported", async (t) => {
  const chrome = start(join(script(t, ""), "../none"));
  await assert.rejects(open(chrome, "."), /the browser did not start/);
  assert.equal(await listens(), false);
  await chrome.close();
});

test("a browser that never answers is stopped, and the step is named", async (t) => {
  t.after(() => mock.timers.reset());
  mock.timers.enable({ apis: ["setTimeout"] });
  // It reads what it is asked, until the pipe ends.
  const chrome = start(script(t, "exec cat <&3 >/dev/null"));
  const asked = chrome.call("Target.createBrowserContext");
  mock.timers.tick(HANG_MS);
  await assert.rejects(asked, /no end within 60 s of: Target.createBrowserContext/);
  // The next one does not wait again.
  await assert.rejects(open(chrome, "."), /of: Target.createBrowserContext/);
  assert.equal(await listens(), false);
  await assert.rejects(chrome.close(), /of: Target.createBrowserContext/);
});
