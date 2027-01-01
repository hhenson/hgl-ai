// The console's page in a real browser, with a stream that the test writes. For
// smooth.test.mjs. It waits for what the browser and the page say. A wait that has no end is
// stopped after `HANG_MS`, and the browser with it, so that each later one fails at once.
import { spawn } from "node:child_process";
import { accessSync, closeSync, constants, mkdtempSync, openSync, readFileSync, rmSync } from "node:fs";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { delimiter, join } from "node:path";

/** A hang guard around each wait, never what a test looks at. Far below the 300 s without
 *  output after which a runner stops the whole step. */
export const HANG_MS = 60_000;

const NAMES = ["google-chrome", "google-chrome-stable", "chromium", "chromium-browser", "chrome"];

/** The browser: `HGL_AI_TEST_BROWSER`, or the first Chrome on `PATH` that this run may
 *  open; `null` without one. In cap's sandbox `access` allows one that cannot be started
 *  (hgl-ai#4314), so it is opened too. */
export function browser() {
  if (process.env.HGL_AI_TEST_BROWSER) return process.env.HGL_AI_TEST_BROWSER;
  for (const dir of (process.env.PATH ?? "").split(delimiter)) {
    for (const name of NAMES) {
      try {
        accessSync(join(dir, name), constants.X_OK);
        closeSync(openSync(join(dir, name), "r"));
        return join(dir, name);
      } catch { /* the next one */ }
    }
  }
  return null;
}

const KINDS = { html: "text/html; charset=utf-8", css: "text/css; charset=utf-8", js: "text/javascript; charset=utf-8" };
// As src/web.rs has it: the page must do with it.
const POLICY = "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'";

/** The page's files from `web`, and `api/live` as `say` writes it. `past`: what `api/ways` gives.
 *  `find` answers a search, and `say` a message: each gives a status and a body, or a promise of
 *  them. */
async function serve(web, session, past, find, say, thread) {
  const streams = new Set();
  const [posted, answers, taps] = [[], [], []];
  const server = createServer((request, response) => {
    const path = new URL(request.url, "http://page").pathname;
    if (path === "/api/live/v2") {
      response.writeHead(200, { "Content-Type": "text/event-stream" });
      response.flushHeaders();
      streams.add(response);
      server.emit("reader");
      return;
    }
    if (path === "/api/session") {
      response.writeHead(200, { "Content-Type": "application/json" });
      response.end(JSON.stringify(session.user ? { id: `console:${session.user}`, ...session } : session));
      return;
    }
    if (path === "/auth/signout") {
      session = { sign_in: true };
      response.end("{}");
      return;
    }
    if (path === "/api/find" || path === "/api/chat") {
      let body = "";
      request.setEncoding("utf8");
      request.on("data", (more) => { body += more; });
      request.on("end", async () => {
        const [status, said] = await (path === "/api/find" ? find : say)(JSON.parse(body));
        response.writeHead(status, { "Content-Type": "application/json" });
        response.end(JSON.stringify(said));
      });
      return;
    }
    // Unit owner has it and has not recorded it, as src/answer.rs tells that.
    if (/^\/api\/threads\/[^/]+\/answer$/.test(path)) {
      response.writeHead(202, { "Content-Type": "application/json" });
      response.end(JSON.stringify({ error: "It is not recorded yet" }));
      return;
    }
    if (thread && /^\/api\/threads\/[^/]+$/.test(path)) {
      response.writeHead(200, { "Content-Type": "application/json" });
      response.end(JSON.stringify(thread(path.split("/").at(-1))));
      return;
    }
    if (path === "/api/ways") {
      Promise.resolve(typeof past === "function" ? past() : [200, { lines: past }]).then(([status, body]) => {
        if (response.destroyed) return;
        response.writeHead(status, { "Content-Type": "application/json" });
        response.end(JSON.stringify(body));
      });
      return;
    }
    // Unit owner has made the change, unless the test has another answer for it.
    if (path.startsWith("/api/ways/")) {
      const parts = [];
      request.on("data", (part) => parts.push(part));
      request.on("end", () => {
        posted.push({ id: decodeURIComponent(path.slice(10)), ...JSON.parse(Buffer.concat(parts)) });
        const [status, body] = answers.shift() ?? [200, {}];
        response.writeHead(status, { "Content-Type": "application/json" });
        response.end(JSON.stringify(body));
      });
      return;
    }
    // Unit owner has recorded the tap. Its document comes over the stream.
    if (/^\/api\/threads\/[^/]+\/proposals\/[^/]+\/[a-z]+$/.test(path)) {
      let said = "";
      request.setEncoding("utf8");
      request.on("data", (more) => { said += more; });
      request.on("end", () => {
        taps.push({ path, said: JSON.parse(said) });
        response.writeHead(200, { "Content-Type": "application/json" });
        response.end("{}");
      });
      return;
    }
    const name = path === "/" ? "index.html" : path.slice(1);
    if (!/^[a-z]+\.(html|css|js)$/.test(name)) return response.writeHead(404).end();
    response.writeHead(200, { "Content-Type": KINDS[name.split(".")[1]], "Content-Security-Policy": POLICY });
    response.end(readFileSync(join(web, name)));
  });
  await new Promise((listening) => { server.listen(0, "127.0.0.1", listening); });
  return {
    posted, answers, taps,
    url: `http://127.0.0.1:${server.address().port}/`,
    reader: () => new Promise((there) => { server.once("reader", there); }),
    /** The updates, in one piece: they reach the page together. */
    say: (...updates) => { for (const s of streams) s.write(updates.map((u) => `data: ${JSON.stringify(u)}\n\n`).join("")); },
    close: () => { server.closeAllConnections(); server.close(); },
  };
}

/** A browser of its own, by its debugging pipe. It ends when the pipe does. */
export function start(program) {
  const profile = mkdtempSync(join(tmpdir(), "browser-"));
  // A file and no pipe: a process that outlives the browser would keep a pipe open.
  const words = join(profile, "stderr");
  const stderr = openSync(words, "w");
  // Chrome binds a socket below its TMPDIR, whose path has room for 107 bytes, and a builder's
  // is longer. So it gets its profile by this process's descriptor, a short path that its own
  // processes can follow too. What it leaves there goes with the profile.
  const held = process.platform === "linux" ? openSync(profile, constants.O_RDONLY | constants.O_DIRECTORY) : null;
  const env = held === null ? process.env : { ...process.env, TMPDIR: `/proc/${process.pid}/fd/${held}` };
  const child = spawn(program, [
    "--headless=new", "--remote-debugging-pipe", `--user-data-dir=${profile}`, "--no-first-run",
    // It opens the test's own page alone, and a builder's container has no right to a sandbox.
    "--no-sandbox", "--disable-gpu",
    // It looks for a proxy for half a minute where the host names none.
    "--no-proxy-server", "--disable-background-networking", "--disable-component-update", "--disable-sync",
    "--disable-dev-shm-usage", "--disable-extensions", "--hide-scrollbars", "about:blank",
  ], { stdio: ["ignore", "ignore", stderr, "pipe", "pipe"], env });
  closeSync(stderr);
  const [to, from] = [child.stdio[3], child.stdio[4]];
  const [asked, heard] = [new Map(), new Set()];
  let [id, text] = [0, ""];
  let [stop, stuck] = [null, null];
  const ended = new Promise((_, fail) => {
    stop = fail;
    child.once("error", (e) => fail(new Error(`the browser did not start: ${e.message}`)));
    child.once("exit", (code, signal) => fail(new Error(`the browser ended: ${code ?? signal}\n${readFileSync(words, "utf8").slice(-2000)}`)));
  });
  // One that did not start has no exit.
  const over = new Promise((done) => { child.once("exit", done); child.once("error", done); });
  const halt = (step) => {
    stuck ??= new Error(`the browser was stopped: no end within ${HANG_MS / 1000} s of: ${step}`);
    stop(stuck);
    child.kill("SIGKILL");
  };
  /** What `event` gives, or a failure that names `step` where the browser ends or hangs. */
  const wait = (step, event) => {
    const guard = setTimeout(halt, HANG_MS, step);
    return Promise.race([event, ended]).finally(() => clearTimeout(guard));
  };
  ended.catch(() => {});
  to.on("error", () => {});
  from.on("error", () => {});
  from.setEncoding("utf8");
  from.on("data", (more) => {
    const parts = (text + more).split("\0");
    text = parts.pop();
    for (const said of parts.map((p) => JSON.parse(p))) {
      if (!said.id) { for (const act of heard) act(said); continue; }
      const { give, fail } = asked.get(said.id);
      asked.delete(said.id);
      if (said.error) fail(new Error(said.error.message));
      else give(said.result);
    }
  });
  const call = (method, params = {}, sessionId = undefined, step = method) => {
    id += 1;
    const answer = new Promise((give, fail) => { asked.set(id, { give, fail }); });
    to.write(`${JSON.stringify({ id, method, params, sessionId })}\0`);
    return wait(step, answer);
  };
  return {
    call, wait,
    /** Call `act` with each event, until what this gives is called. */
    hear: (act) => { heard.add(act); return () => heard.delete(act); },
    close: async () => {
      // Asked to, it ends the processes that write in its profile first.
      if (child.exitCode === null && child.signalCode === null) call("Browser.close").catch(() => {});
      const guard = setTimeout(halt, HANG_MS, "the browser's own end");
      await over;
      clearTimeout(guard);
      // A process that outlives it may hold the other ends.
      to.destroy();
      from.destroy();
      if (held !== null) closeSync(held);
      // One that was killed may leave processes that still write there for a moment.
      rmSync(profile, { recursive: true, force: true, maxRetries: 5 });
      if (stuck) throw stuck;
    },
  };
}

/** The page, open in a window of `chrome` of its own and connected. `media`: the reader's settings;
 *  `session`: what `api/session` says of who is signed in; `past`: the versions of each line;
 *  `find`: what answers a search; `say`: what answers a message; `first`: what runs in the page before its own scripts. */
export async function open(chrome, web, { session = { sign_in: false }, past = {}, thread, find = () => [503, { error: "no hub" }], say = () => [503, { error: "no hub" }], ...settings } = {}) {
  const site = await serve(web, session, past, find, say, thread);
  try {
    return await show(chrome, site, settings);
  } catch (e) {
    // A server that still listens keeps node from its end (hgl-ai#4314).
    site.close();
    throw e;
  }
}

async function show(chrome, site, { width = 1280, height = 900, media = [], first = null }) {
  const { browserContextId } = await chrome.call("Target.createBrowserContext");
  const { targetId } = await chrome.call("Target.createTarget", { url: "about:blank", browserContextId, newWindow: true });
  const { sessionId } = await chrome.call("Target.attachToTarget", { targetId, flatten: true });
  const call = (method, params, step) => chrome.call(method, params, sessionId, step);
  const errors = [];
  const quiet = chrome.hear((said) => {
    const { method, params } = said;
    if (said.sessionId !== sessionId) return;
    if (method === "Runtime.exceptionThrown") errors.push(params.exceptionDetails.exception?.description ?? params.exceptionDetails.text);
    if (method === "Log.entryAdded" && params.entry.level === "error" && !/favicon/.test(params.entry.url ?? "")) errors.push(params.entry.text);
  });
  await call("Runtime.enable");
  await call("Log.enable");
  await call("Page.enable");
  await call("Emulation.setDeviceMetricsOverride", { width, height, deviceScaleFactor: 1, mobile: false });
  await call("Emulation.setEmulatedMedia", { features: media });
  if (first) await call("Page.addScriptToEvaluateOnNewDocument", { source: `(${first})()` });
  const there = site.reader();
  await call("Page.navigate", { url: site.url });
  await chrome.wait("the page asks for api/live", there);
  /** What `act` gives in the page, with `args`, once it has it. */
  const run = async (act, ...args) => {
    const expression = `(${act})(...${JSON.stringify(args)})`;
    const { result, exceptionDetails } = await call("Runtime.evaluate", { expression, awaitPromise: true, returnByValue: true }, `in the page: ${expression.replace(/\s+/g, " ").slice(0, 300)}`);
    if (exceptionDetails) throw new Error(exceptionDetails.exception?.description ?? exceptionDetails.text);
    return result.value;
  };
  return {
    run, errors, call,
    posted: site.posted,
    answers: site.answers,
    say: site.say,
    taps: site.taps,
    type: (text) => call("Input.insertText", { text }),
    pointer: (x, y) => call("Input.dispatchMouseEvent", { type: "mouseMoved", x, y }),
    wheel: (x, y, deltaY) => call("Input.dispatchMouseEvent", { type: "mouseWheel", x, y, deltaX: 0, deltaY }),
    close: async () => {
      quiet();
      try {
        await chrome.call("Target.disposeBrowserContext", { browserContextId });
      } finally {
        site.close();
      }
    },
  };
}
