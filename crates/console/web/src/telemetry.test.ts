import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { afterEach, expect, it, vi } from "vitest";
import Telemetry, { resolveHash } from "./Telemetry";
import { BuildersTable } from "./Builders";
import { columnDefs } from "./Grid";
import { OwnerTimeZone } from "./OwnerTime";
import { Store } from "./store";
import { GROUPS, TABS, TABLES } from "./tables";

it("groups the tabs Fleet, Delivery, Insight in that order, each non-empty", () => {
  expect(GROUPS).toEqual(["Fleet", "Delivery", "Insight"]);
  for (const t of TABS) expect(GROUPS).toContain(t.group);
  const order = GROUPS.map((g) => TABS.filter((t) => t.group === g).length);
  expect(order.every((n) => n > 0)).toBe(true);
  // The strip order is the group order: tabs of one group never interleave.
  const groups = TABS.map((t) => t.group);
  expect([...groups].sort((a, b) => GROUPS.indexOf(a) - GROUPS.indexOf(b))).toEqual(groups);
});

it("keeps the moved owner views out of the telemetry tabs", () => {
  expect(TABS.some((t) => t.id === "conversations" || t.id === "reports")).toBe(false);
  expect(TABLES.some((t) => t.id === "conversations" || t.id === "reports")).toBe(false);
});

it("redirects the moved fragments to the owner pages and keeps the rest", () => {
  expect(resolveHash("conversations")).toEqual({ path: "/conversations" });
  expect(resolveHash("reports")).toEqual({ path: "/status" });
  expect(resolveHash("hosts")).toEqual({ tab: "hosts" });
  expect(resolveHash("usage")).toEqual({ tab: "usage" });
  expect(resolveHash("")).toEqual({ tab: TABS[0].id });
  expect(resolveHash("nope")).toEqual({ tab: TABS[0].id });
});

it("pins the identity column of every table while it scrolls sideways", () => {
  for (const t of TABLES) {
    const cols = columnDefs(t, [], "UTC");
    expect(cols[0].pinned, t.id).toBe("left");
    for (const c of cols.slice(1)) expect(c.pinned, `${t.id}.${c.field}`).toBeUndefined();
  }
});

it("renders the grouped strip, each label before its tabs, without the moved views", () => {
  vi.stubGlobal("window", { location: { hash: "" } });
  const client = new QueryClient();
  const store = new Store({ staleAfterMs: 1000, hostsTtlMs: 1000 }, () => Date.UTC(2026, 10, 30), 1);
  const html = renderToStaticMarkup(
    createElement(QueryClientProvider, { client },
      createElement(OwnerTimeZone.Provider, { value: "UTC" },
        createElement(Telemetry, { store, sessionValid: false }))),
  );
  const at = (needle: string) => {
    const i = html.indexOf(needle);
    expect(i, needle).toBeGreaterThan(-1);
    return i;
  };
  const fleet = at('class="tab-group" role="presentation">Fleet</span>');
  const delivery = at('class="tab-group" role="presentation">Delivery</span>');
  const insight = at('class="tab-group" role="presentation">Insight</span>');
  expect(fleet).toBeLessThan(delivery);
  expect(delivery).toBeLessThan(insight);
  // Every tab of a group sits after its label and before the next label.
  for (const t of TABS.filter((t) => t.group === "Fleet")) expect(at(`id="tab-${t.id}"`)).toBeGreaterThan(fleet);
  expect(at('id="tab-landings"')).toBeGreaterThan(delivery);
  expect(at('id="tab-usage"')).toBeGreaterThan(insight);
  expect(html).not.toContain('id="tab-conversations"');
  expect(html).not.toContain('id="tab-reports"');
  expect(html).toContain("Builders and running builds");
});

it("renders the builders table with nested running builds", () => {
  const now = Date.UTC(2026, 11, 7, 18, 5, 0);
  vi.spyOn(Date, "now").mockReturnValue(now);
  const store = new Store({ staleAfterMs: 1000, hostsTtlMs: 120_000 }, () => now, 1);
  store.setContext({
    forgeLinks: { "hgl-ai": { owner: "hhenson", web_base: "https://forge.example" } },
    buildersSnapshot: {
      builders: [{
        label: "linux192",
        platform: "linux",
        arch: "x86_64",
        executor: "local",
        proxy: null,
        state: "active",
        advertised_state: "active",
        reachable: true,
        reason: null,
        power: "awake",
        busy: 1,
        slots: 7,
        queue_depth: 2,
        free_gb: 500,
        toolchains: {},
        updated_at: "20261207T180400Z",
        running: [{
          id: "20261207-171823-a2aad9",
          repo: "hgl-ai",
          issue: 23,
          pr: 1389,
          title: "Show builder status",
          head: "abcdef1234567890",
          base: null,
          host: "linux192",
          platform: "linux",
          status: "running",
          started_at: "20261207T180000Z",
          requester: "w20",
          current_step: "test",
          step_index: 9,
          total_steps: 59,
        }],
      }],
      queued: ["20261207-180000-aaa111", "20261207-180001-bbb222"].map((id) => ({
        id, host: "linux192", platform: "linux", repo: "hgl-ai", status: "queued",
        started_at: "20261207T180400Z", issue: null, pr: null, title: null,
        head: null, base: null, requester: null, current_step: null, step_index: null, total_steps: null,
      })),
    },
  });
  store.flush();
  const html = renderToStaticMarkup(createElement(BuildersTable, { store, timezone: "UTC" }));
  expect(html).toContain("linux192");
  expect(html).toContain("1/7");
  expect(html).toContain("Queued builds by platform");
  expect(html).toContain("linux 2");
  expect(html).toContain("test 9/59");
  expect(html).toContain("171823-a2aad9");
  expect(html).toContain("hgl-ai#1389 Show builder status");
  expect(html).toContain("https://forge.example/hhenson/hgl-ai/issues/1389");
  expect(html).toContain("https://forge.example/hhenson/hgl-ai/commit/abcdef1234567890");
  expect(html).toContain("w20");
  expect(html).toContain(">5m 00s<");

  // The watch moves one job while the snapshot still shows both at source.
  store.put("HGL_HOSTS", "builder.peer", JSON.stringify({
    label: "peer", platform: "linux", executor: "local", state: "active",
    reachable: true, slots: 1, busy: 0, updated_at: "20261207T180400Z",
  }));
  const id = "20261207-180000-aaa111";
  store.put("HGL_BUILD", "run." + id, JSON.stringify({
    id, repo: "hgl-ai", host: "peer", platform: "linux", status: "queued",
  }));
  store.flush();
  expect(store.rows("builders").map((b) => b.queue_depth)).toEqual([1, 1]);
  const moved = renderToStaticMarkup(createElement(BuildersTable, { store, timezone: "UTC" }));
  expect(moved).toContain("linux 2");
});

afterEach(() => { vi.unstubAllGlobals(); vi.restoreAllMocks(); });
