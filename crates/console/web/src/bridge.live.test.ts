// The console integration test supplies its HTTP response and the same hub's
// viewer. The aggregate there still contains the pre-wake reservation.
import { nkeyAuthenticator, wsconnect } from "@nats-io/nats-core";
import { expect, it } from "vitest";
import type { BuildersSnapshot } from "./api";
import { INBOX_PREFIX, watch } from "./hub";
import { Store } from "./store";

const snapshot = process.env.HGL_AI_LIVE_SNAPSHOT;
it.skipIf(!snapshot)("keeps a foreground job running through a pre-wake bridge replay", async () => {
  const buildersSnapshot: BuildersSnapshot = JSON.parse(snapshot!);
  const job = buildersSnapshot.builders.flatMap(b => b.running).find(run => !run.builder_job)!;
  const store = new Store(undefined, Date.now, 0);
  store.setContext({ buildersSnapshot });
  store.put("HGL_STATE", "prs", `# car\t${JSON.stringify({
    repo: job.repo, pr: job.pr, position: 1, car: true, head: job.head, base: job.base,
    state: "waiting for build", since: job.started_at,
    builds: [{ platform: job.platform, state: "building", builder: job.host, job: job.id }],
  })}\n`);
  const check = () => {
    const lane = store.rows("builders").find(row => row.builder === job.host)!;
    expect(lane.power).toBe("awake");
    expect(lane.running).toContainEqual(expect.objectContaining({ id: job.id, status: "running" }));
    expect(store.rows("runs").find(row => row.run === job.id)?.status).toBe("running");
    expect(store.rows("scheduled")[0].state).toBe(`building on ${job.platform}`);
  };
  store.flush();
  check();
  const nc = await wsconnect({
    servers: process.env.HGL_AI_LIVE_WS!,
    authenticator: nkeyAuthenticator(new TextEncoder().encode(process.env.HGL_AI_LIVE_SEED!)),
    inboxPrefix: INBOX_PREFIX,
  });
  // The HTTP snapshot has no full host rows. Only the initial power entry
  // can deliver this bridge, so wait for that event before checking again.
  const replay = new Promise<void>(resolve => {
    const unsubscribe = store.onMeta(() => {
      if (store.rows("hosts").some(row => row.host === job.host)) {
        unsubscribe();
        resolve();
      }
    });
  });
  const watching = watch(nc, store, { bucket: "HGL_STATE", key: "power" }, () => nc.isClosed());
  try {
    await replay;
    expect(store.rows("hosts").find(row => row.host === job.host)?.power).toBe("awake");
    check();
  } finally {
    await nc.close();
    await watching;
  }
});
