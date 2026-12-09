import { expect, it } from "vitest";
import { Store } from "./store";

it("shows live and staged capabilities and clears a deleted staging revision", () => {
  const store = new Store();
  const worker = { v: 1, seat: "w2", role: "implementor", complexity: "any", risk: "any" };
  const reviewer = { v: 1, seat: "w2", role: "reviewer", complexity: "standard", risk: "low", family: "kimi" };
  store.put("HGL_CAPS", "cap.w2.reviewer", JSON.stringify(reviewer));
  store.put("HGL_CAPS", "cap.r3.implementor", JSON.stringify(worker));
  store.put("HGL_CAPS", "migration.pools", JSON.stringify({
    v: 1,
    controller: {
      cells: [worker],
      implementor_pool: { seats: ["w1", "w2"] },
      prefer: [{ models: ["small-model"], hours: "23:00-07:00" }],
      timezone: "UTC",
    },
    lander: {
      cells: [reviewer],
      review_pools: { demo: { tier1: [], tier3: ["w2"], manual: true } },
    },
  }));
  store.flush();

  expect(store.rows("capabilities")).toMatchObject([
    { seat: "w2", source: "Live", family: "kimi" },
    { seat: "w2", source: "Staged controller", pools: "Worker #2" },
    { seat: "w2", source: "Staged lander", pools: "demo tier 3 (manual)" },
  ]);
  expect(store.rows("pool-preferences")).toMatchObject([
    { source: "Staged controller", rank: 1, models: "small-model", hours: "23:00-07:00 UTC" },
  ]);

  store.put("HGL_CAPS", "migration.pools", null);
  store.flush();
  expect(store.rows("capabilities")).toMatchObject([{ source: "Live" }]);
  expect(store.rows("pool-preferences")).toEqual([]);
});
