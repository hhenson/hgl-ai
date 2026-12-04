import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { expect, it } from "vitest";
import type { ForgeLinks } from "./forge";
import { OwnerTimeZone } from "./OwnerTime";
import { ForgeLinksContext, StatusReports } from "./StatusReports";
import { TABS } from "./tables";

const LINKS: ForgeLinks = {
  widgets: { owner: "acme", web_base: "https://forge.example/root" },
  // A same-origin sibling with another owner: only the configured repository root links.
  sprockets: { owner: "other", web_base: "https://forge.example/root" },
  gadgets: { owner: "beta", web_base: "https://public.example/base" },
};

function renderReport(body: string, links: ForgeLinks | null = LINKS) {
  const client = new QueryClient();
  client.setQueryData(["reports"], [{ seq: "7", at: "20261130T020000Z", sender: "controller", body }]);
  return renderToStaticMarkup(createElement(QueryClientProvider, { client }, createElement(OwnerTimeZone.Provider, { value: "Asia/Dubai" }, createElement(ForgeLinksContext.Provider, { value: links ?? undefined }, createElement(StatusReports)))));
}

it("renders status Markdown, including GFM tables and disabled tasks", () => {
  // Status reports moved to the Owner pages (hgl-ai#728 phase 5); the reports
  // themselves still render the same Markdown below.
  expect(TABS.map((tab) => tab.id)).not.toContain("reports");
  const html = renderReport("## Ready\n\n**Landed** [PR](https://forge.example/root/acme/widgets/pull/7)\n\n- [x] Test\n\n|a|b|\n|:-|-:|\n|1|2|");
  expect(html).toContain('title="2026-11-30T02:00:00.000Z">2026-11-30 06:00 +04:00</time>');
  expect(html).not.toContain(" style=");
  for (const want of ['id="status-7"', "<h2>Ready</h2>", "<strong>Landed</strong>", 'href="https://forge.example/root/acme/widgets/pull/7"', "<table>", "<td>2</td>", 'type="checkbox"', 'disabled=""']) {
    expect(html).toContain(want);
  }
});

it("renders raw HTML as text and only links at or below a complete repository root", () => {
  const html = renderReport('<script>x</script>\n\n<style>x</style>\n\n<img src=x onerror=x>\n\n[ok](https://forge.example/root/acme/widgets/issues/7) [same](https://forge.example/root/other/sprockets/issues/3) [second](https://public.example/base/beta/gadgets/issues/9) [space](https://forge.example/root/acme/widgets/branch%20name) [root](https://forge.example/root) [owner](https://forge.example/root/acme) [sibling](https://forge.example/root/acme/other/issues/1) [dot](https://forge.example/root/acme/widgets/%2e%2e/other/issues/1) [slash](https://forge.example/root/acme/widgets/a%2Fb) [back](https://forge.example/root/acme/widgets/a%5Cb) [outside](https://forge.example/other) [rootbound](https://forge.example/rootbound) [other-root](https://public.example/other) [web](http://forge.example/root/acme/widgets/issues/7) [other](https://forge.example.invalid/root/acme/widgets/issues/7) [user](https://forge.example@elsewhere.invalid/root/acme/widgets/issues/7) [relative](/x) [bad](javascript:alert(1)) ![img](https://forge.example/root/acme/widgets/x)');
  for (const bad of ["<script", "<style", "<img", "javascript:", 'href="https://forge.example/root"', 'href="https://forge.example/root/acme"', 'href="https://forge.example/root/acme/other/issues/1"', "%2e%2e", "%2Fb", "%5Cb", 'href="https://forge.example/other"', 'href="https://forge.example/rootbound"', 'href="https://public.example/other"', "http://forge.example", "forge.example.invalid", "elsewhere.invalid", 'href="/x"']) expect(html).not.toContain(bad);
  for (const ok of ['href="https://forge.example/root/acme/widgets/issues/7"', 'href="https://forge.example/root/other/sprockets/issues/3"', 'href="https://public.example/base/beta/gadgets/issues/9"', 'href="https://forge.example/root/acme/widgets/branch%20name"']) expect(html).toContain(ok);
  for (const literal of ["&lt;script&gt;", "&lt;style&gt;", "&lt;img", "outside", "other", "space", "relative"]) expect(html).toContain(literal);
});

it("drops every link when no repository has resolved link metadata", () => {
  const html = renderReport("[PR](https://forge.example/root/acme/widgets/pull/7)", null);
  expect(html).toContain("PR");
  expect(html).not.toContain("href=");
});

it("shows the full report when it exceeds Slack's payload budget", () => {
  const html = renderReport("a".repeat(12_001) + "\n\n**End**");
  expect(html).toContain("<strong>End</strong>");
});
