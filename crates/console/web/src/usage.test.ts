import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { expect, it } from "vitest";
import { UsageMeters } from "./Charts";
import { OwnerTimeZone } from "./OwnerTime";
import { Store } from "./store";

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

it("hides an unlabelled fingerprint", () => {
  const s = new Store({ staleAfterMs: 1000, hostsTtlMs: 1000 }, () => 0, 1);
  s.put("HGL_USAGE", "claude.0123456789ab", JSON.stringify({ runtime: "claude", account: "0123456789ab", buckets: [{ scope: "all", window: "week", used_pct: 10 }] }));
  s.flush();
  expect(s.rows("usage")[0].login).toBe("Unlabelled subscription");
  expect(renderToStaticMarkup(createElement(UsageMeters, { store: s }))).not.toContain("0123456789ab");
});
