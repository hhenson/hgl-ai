// The page's watches against a real hub, as the `viewer` user. Skipped unless the Rust
// live test (crates/install/tests/users_live/viewer.rs, `the_page_watches_as_the_viewer`) runs it
// with HGL_AI_LIVE_WS (the hub's WebSocket listener) and HGL_AI_LIVE_SEED (the viewer's seed).

import { writeFileSync } from "node:fs";
import { nkeyAuthenticator, wsconnect } from "@nats-io/nats-core";
import { describe, expect, it } from "vitest";
import { INBOX_PREFIX, watch } from "./hub";
import { Store } from "./store";
import { SOURCES } from "./tables";

const url = process.env.HGL_AI_LIVE_WS;
const seed = process.env.HGL_AI_LIVE_SEED;

describe.skipIf(!url || !seed)("the page against a live hub", () => {
  it("watches every source as the viewer, refused nothing", async () => {
    const nc = await wsconnect({
      servers: url!,
      authenticator: nkeyAuthenticator(new TextEncoder().encode(seed!)),
      inboxPrefix: INBOX_PREFIX,
    });
    const errors: string[] = [];
    void (async () => {
      for await (const s of nc.status()) if (s.type === "error") errors.push(String(s.error));
    })();
    const store = new Store(undefined, Date.now, 0);
    let stop = false;
    const watches = SOURCES.map((src) => watch(nc, store, src, () => stop));
    // onMeta fires at the end of each flush, once all derived tables agree.
    const until = (ok: () => boolean) => new Promise<void>((resolve) => {
      const check = () => {
        if (ok()) {
          unsubscribe();
          resolve();
        }
      };
      const unsubscribe = store.onMeta(check);
      check();
    });
    const fleet = () => {
      return Object.fromEntries(store.rows("fleet").map((r) => [r.id, r.value]));
    };
    try {
      // What the hub held before: a value of a key the page reads, and a host.
      await until(() => fleet().mode === "drain");
      await until(() => store.rows("hosts").some((r) => r.host === "lab1"));
      await until(() => {
        const rows = store.rows("capabilities");
        return rows.some((r) => r.seat === "w1" && r.source === "Live" && r.risk === "low") &&
          rows.some((r) => r.seat === "w1" && r.source === "Staged controller") &&
          rows.some((r) => r.seat === "w2" && r.source === "Staged lander") &&
          store.rows("pool-preferences").some((r) => r.seats === "w1");
      });
      // Ask for exactly one live write after the initial snapshot arrives.
      expect(fleet().hold).not.toBe("landing");
      if (process.env.HGL_AI_LIVE_READY) writeFileSync(process.env.HGL_AI_LIVE_READY, "ready\n");
      await until(() => fleet().hold === "landing");
      expect(errors).toEqual([]);
    } finally {
      stop = true;
      await nc.close();
      await Promise.allSettled(watches);
    }
  }, 30_000);
});
