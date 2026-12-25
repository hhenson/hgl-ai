// A browser that ends or hangs is a failure that says where, and leaves nothing that keeps node
// from its end (hgl-ai#4314). Run by tests/integration.rs with node. It needs no browser.
import assert from "node:assert/strict";
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { delimiter, dirname, join } from "node:path";
import { mock, test } from "node:test";
import { HANG_MS, browser, open, start } from "./browser.mjs";

/** A script in the browser's place. */
function script(t, text, name = "browser") {
  const dir = mkdtempSync(join(tmpdir(), "no-browser-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const program = join(dir, name);
  writeFileSync(program, `#!/bin/sh\n${text}\n`, { mode: 0o755 });
  return program;
}

/** Whether a server of this process still listens, once what was closed is gone. */
async function listens() {
  await new Promise(setImmediate);
  await new Promise(setImmediate);
  return process.getActiveResourcesInfo().includes("TCPServerWrap");
}

test("a browser that this run may not open is none, but one that is named is taken", { skip: process.getuid() === 0 && "root may open all" }, (t) => {
  const { PATH, HGL_AI_TEST_BROWSER } = process.env;
  t.after(() => {
    process.env.PATH = PATH;
    if (HGL_AI_TEST_BROWSER) process.env.HGL_AI_TEST_BROWSER = HGL_AI_TEST_BROWSER;
    else delete process.env.HGL_AI_TEST_BROWSER;
  });
  delete process.env.HGL_AI_TEST_BROWSER;
  const [closed, good] = [script(t, "", "google-chrome"), script(t, "", "chromium")];
  chmodSync(closed, 0o111);
  process.env.PATH = dirname(closed);
  assert.equal(browser(), null);
  process.env.PATH = [closed, good].map(dirname).join(delimiter);
  assert.equal(browser(), good);
  process.env.HGL_AI_TEST_BROWSER = closed;
  assert.equal(browser(), closed);
});

test("a browser that ends at once is reported with its words", async (t) => {
  const chrome = start(script(t, "echo 'no socket for you' >&2; exit 3"));
  await assert.rejects(open(chrome, "."), /the browser ended: 3\nno socket for you/);
  assert.equal(await listens(), false);
  await chrome.close();
});

test("a browser has room for its socket however long TMPDIR is, and leaves nothing there", { skip: process.platform !== "linux" && "the short path is Linux's" }, async (t) => {
  // The directory that Chrome makes for its socket. The tester's sandbox allows no socket.
  const program = script(t, 'mkdir "$TMPDIR/com.google.Chrome.abcdef" && echo "at $TMPDIR" >&2; exit 3');
  const far = join(dirname(program), "d".repeat(120));
  mkdirSync(far);
  const { TMPDIR } = process.env;
  t.after(() => {
    if (TMPDIR === undefined) delete process.env.TMPDIR;
    else process.env.TMPDIR = TMPDIR;
  });
  process.env.TMPDIR = far;
  const chrome = start(program);
  const said = await chrome.call("Browser.getVersion").then(() => "", (e) => e.message);
  assert.match(said, /^at .+$/m);
  const [, given] = /^at (.+)$/m.exec(said);
  assert.ok(`${given}/com.google.Chrome.abcdef/SingletonSocket`.length <= 107, given);
  const [profile] = readdirSync(far);
  assert.ok(existsSync(join(far, profile, "com.google.Chrome.abcdef")));
  await chrome.close();
  assert.deepEqual(readdirSync(far), []);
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
