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
    // Legacy HTTP has the same heartbeat second as the older awake PUTs.
    // The initial host watch also contains two explicit purge markers.
    const updated_at = "20261128T000000Z";
    const bridges = ["lab1", "mobile", "gone"];
    store.setContext({ buildersSnapshot: {
      queued: [],
      bridge_power: Object.fromEntries(bridges.map(host => [host, { host, updated_at, power: "sleeping" }])),
      builders: [...bridges, "lane", "retired", "new-first", "new-last"].map(label => ({
        label, updated_at, power: bridges.includes(label) ? "awake" : "sleeping",
        platform: "linux", arch: "x86_64", executor: "local", proxy: null,
        state: "active", advertised_state: "active", reachable: true, reason: null,
        busy: 1, slots: 1, queue_depth: 0, free_gb: null, toolchains: {},
        running: [{
          id: label, host: label, builder_job: !bridges.includes(label), revision: 12,
          repo: "alpha", platform: "linux", status: "paused", started_at: updated_at,
          issue: null, pr: null, title: null, head: null, base: null, requester: null,
          current_step: "test", step_index: 1, total_steps: 2,
        }],
      })),
    } });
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
      await until(() => store.rows("hosts").some((r) => r.host === "mobile"));
      for (const label of ["new-first", "new-last"]) {
        expect(store.rows("builders").find(r => r.builder === label)).toMatchObject({
          power: "awake", running: [{ id: label, status: "running" }],
        });
      }
      expect(Object.fromEntries(store.rows("runs").map(r => [String(r.run), r.status]))).toMatchObject({
        lab1: "paused", mobile: "paused", lane: "paused", gone: "running", retired: "running",
        "new-first": "running", "new-last": "running",
      });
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
