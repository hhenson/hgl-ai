import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { expect, it } from "vitest";
import { UsageMeters } from "./Charts";
import { OwnerTimeZone } from "./OwnerTime";
import { Store } from "./store";
import { staleRow } from "./tables";

it("shows overall windows for distinct labels and one shared account", () => {
  const s = new Store({ staleAfterMs: 1000, hostsTtlMs: 1000 }, () => Date.UTC(2026, 10, 30), 1);
  const add = (runtime: string, account: string, host: string, label: string) => {
    s.put("HGL_USAGE", `${runtime}.${account}`, JSON.stringify({ runtime, account, host, observed_at: "20261130T000000Z", buckets: [
      { scope: "all", window: "5h", used_pct: 10 },
      { scope: "all", window: "week", used_pct: 95, resets_at: "20261204T020000Z" },
    ] }));
    s.put("HGL_USAGE", `label.${account}`, JSON.stringify({ label }));
  };
  add("claude", "aaaaaaaaaaaa", "hub", "Claude, hub");
  add("claude", "bbbbbbbbbbbb", "mac", "Claude, MacBook");
  add("codex", "cccccccccccc", "hub", "Codex shared");
  add("codex", "cccccccccccc", "mac", "Codex shared");
  s.flush();
  const html = renderToStaticMarkup(createElement(OwnerTimeZone.Provider, { value: "Asia/Dubai" }, createElement(UsageMeters, { store: s })));
  for (const label of ["Claude, hub", "Claude, MacBook", "Codex shared"]) expect(html.match(new RegExp(label, "g"))).toHaveLength(1);
  expect(html).toContain("Near limit");
  expect(html).toContain("2026-12-04 06:00 +04:00");
  expect(html).not.toContain("5h window");
  expect(html).not.toContain("aaaaaaaaaaaa");
  expect(s.rows("usage")).toHaveLength(6);
  expect(s.rows("usage").map((r) => r.login)).toEqual(["Claude, hub", "Claude, hub", "Claude, MacBook", "Claude, MacBook", "Codex shared", "Codex shared"]);
});

it("names an unlabelled account by runtime and hides its fingerprint", () => {
  const s = new Store({ staleAfterMs: 1000, hostsTtlMs: 1000 }, () => 0, 1);
  s.put("HGL_USAGE", "claude.0123456789ab", JSON.stringify({ runtime: "claude", account: "0123456789ab", buckets: [{ scope: "all", window: "week", used_pct: 10 }] }));
  s.flush();
  expect(s.rows("usage")[0].login).toBe("claude");
  expect(renderToStaticMarkup(createElement(UsageMeters, { store: s }))).not.toContain("0123456789ab");
});

it("labels each agy pool and keeps its longest window separate", () => {
  const s = new Store({ staleAfterMs: 1000, hostsTtlMs: 1000 }, () => Date.UTC(2026, 11, 1), 1);
  s.put("HGL_USAGE", "agy.0123456789ab", JSON.stringify({
    runtime: "agy", account: "0123456789ab", observed_at: "20261201T000000Z",
    buckets: [
      { scope: "gemini", window: "5h", used_pct: 2 },
      { scope: "claude+gpt", window: "week", used_pct: 10, resets_at: "20261204T101428Z" },
      { scope: "claude+gpt", window: "5h", used_pct: 100, resets_at: "20261204T101428Z" },
      { scope: "kimi", window: "week", used_pct: 20, resets_at: "20261204T000000Z" },
    ],
  }));
  s.flush();
  expect(s.rows("usage").map((r) => r.login)).toEqual(["agy: Gemini", "agy: Claude+GPT", "agy: Claude+GPT", "agy: Kimi"]);
  const html = renderToStaticMarkup(createElement(UsageMeters, { store: s }));
  expect(html).toContain("agy: Gemini");
  expect(html).toContain("agy: Claude+GPT");
  expect(html).toContain("agy: Kimi");
  expect(html).toContain("10% used");
  expect(html).toContain("Limit reached (5h window)");
  expect(html).toContain("2026-12-04");
  expect(html).not.toContain("5h window; resets");
  expect(html).not.toContain("0123456789ab");
});

it("shows independent active-limit and weekly resets", () => {
  const s = new Store({ staleAfterMs: 1000, hostsTtlMs: 1000 }, () => Date.UTC(2026, 11, 1), 1);
  s.put("HGL_USAGE", "agy.0123456789ab", JSON.stringify({
    runtime: "agy", account: "0123456789ab", observed_at: "20261201T000000Z",
    buckets: [
      { scope: "claude+gpt", window: "week", used_pct: 10, resets_at: "20261204T101428Z" },
      { scope: "claude+gpt", window: "5h", used_pct: 100, resets_at: "20261201T060000Z" },
    ],
  }));
  s.flush();
  const html = renderToStaticMarkup(createElement(UsageMeters, { store: s }));
  expect(html).toContain("10% used");
  expect(html).toContain("Limit reached (5h window; resets ");
  expect(html).toContain("2026-12-01 06:00 UTC");
  expect(html).toContain("2026-12-04 10:14 UTC");
});

it("shows Kimi's monthly limits with separate overall and code scopes", () => {
  const s = new Store({ staleAfterMs: 1000, hostsTtlMs: 1000 }, () => Date.UTC(2026, 10, 30), 1);
  s.put("HGL_USAGE", "kimi.0123456789ab", JSON.stringify({
    runtime: "kimi", account: "0123456789ab", host: "fixture", observed_at: "20261130T000000Z",
    buckets: [
      { scope: "all", window: "month", used_pct: 40, resets_at: "20261201T000000Z" },
      { scope: "code", window: "month", used_pct: 30, resets_at: "20261201T000000Z" },
    ],
  }));
  s.flush();
  expect(s.rows("usage").map(({runtime, scope, window, used_pct}) => [runtime, scope, window, used_pct]))
    .toEqual([["kimi", "all", "month", 40], ["kimi", "code", "month", 30]]);
  expect(s.rows("usage").map((r) => r.login)).toEqual(["kimi", "kimi"]);
  expect(renderToStaticMarkup(createElement(UsageMeters, { store: s }))).toContain("month window");
});

it("shows unknown windows when no duration is known and classifies before rounding", () => {
  const s = new Store({ staleAfterMs: 1000, hostsTtlMs: 1000 }, () => Date.UTC(2026, 10, 30), 1);
  const add = (account: string, label: string, window: string, used: number) => {
    s.put("HGL_USAGE", `agy.${account}`, JSON.stringify({ runtime: "agy", account, observed_at: "20261130T000000Z", buckets: [{ scope: "all", window, used_pct: used }] }));
    s.put("HGL_USAGE", `label.${account}`, JSON.stringify({ label }));
  };
  add("aaaaaaaaaaaa", "Daily", "daily", 89.96);
  add("bbbbbbbbbbbb", "Monthly", "monthly", 99.96);
  add("cccccccccccc", "Full", "week", 100);
  s.flush();
  const html = renderToStaticMarkup(createElement(UsageMeters, { store: s }));
  expect(html).toContain("daily window");
  expect(html).toContain("monthly window");
  expect(html.match(/Near limit/g)).toHaveLength(1);
  expect(html.match(/Limit reached/g)).toHaveLength(1);
  expect(html).not.toContain("Limit reached: limit reached");
  expect(s.rows("usage").map((r) => r.limit_status)).toEqual([null, "Near limit", "Limit reached"]);
});

it("greys and leaves out a replaced login and one unseen for longer than its shortest window", () => {
  const now = Date.UTC(2026, 11, 6, 12);
  const s = new Store({ staleAfterMs: 1000, hostsTtlMs: 1000 }, () => now, 1);
  const put = (account: string, extra: Record<string, unknown>, observed_at: string, windows = ["5h", "week"]) =>
    s.put("HGL_USAGE", `agy.${account}`, JSON.stringify({
      runtime: "agy", account, host: "hub", observed_at, ...extra,
      buckets: windows.map((window) => ({ scope: "gemini", window, used_pct: 10 })),
    }));
  put("aaaaaaaaaaaa", {}, "20261206T110000Z");
  // Replaced by the host's current login, however fresh.
  put("bbbbbbbbbbbb", { replaced_by: "aaaaaaaaaaaa" }, "20261206T115000Z");
  // Older than its 5h window though inside the week.
  put("cccccccccccc", {}, "20261206T060000Z");
  // No window of a known length: nothing to judge by.
  put("dddddddddddd", {}, "20250101T000000Z", ["odd"]);
  s.flush();
  const byAccount = (account: string) => s.rows("usage").filter((r) => String(r.id).startsWith(`agy.${account}`)).map((r) => r.state);
  expect(byAccount("aaaaaaaaaaaa")).toEqual([null, null]);
  expect(byAccount("bbbbbbbbbbbb")).toEqual(["replaced", "replaced"]);
  expect(byAccount("cccccccccccc")).toEqual(["not seen", "not seen"]);
  expect(byAccount("dddddddddddd")).toEqual([null]);
  const html = renderToStaticMarkup(createElement(UsageMeters, { store: s }));
  // One meter per live login pool: the current and the unjudgeable one.
  expect(html.match(/class="meter /g)).toHaveLength(2);
});

it("greys only usage rows: another table's state field is not staleness", () => {
  expect(staleRow("usage", { state: "replaced" })).toBe(true);
  expect(staleRow("usage", { state: null })).toBe(false);
  // Pull requests, train cars and landings carry a state of their own.
  for (const table of ["prs", "train", "scheduled", "admission", "landings"]) expect(staleRow(table, { state: "open" })).toBe(false);
  expect(staleRow("usage", undefined)).toBe(false);
});
