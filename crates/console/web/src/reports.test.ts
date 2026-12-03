import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { expect, it } from "vitest";
import { OwnerTimeZone } from "./OwnerTime";
import { ForgeWeb, StatusReports } from "./StatusReports";
import { TABS } from "./tables";

const WEB = "https://forge.example/root";

function renderReport(body: string, web: string | null = WEB) {
  const client = new QueryClient();
  client.setQueryData(["reports"], [{ seq: "7", at: "20261130T020000Z", sender: "controller", body }]);
  return renderToStaticMarkup(createElement(QueryClientProvider, { client }, createElement(OwnerTimeZone.Provider, { value: "Asia/Dubai" }, createElement(ForgeWeb.Provider, { value: web ?? undefined }, createElement(StatusReports)))));
}

it("renders status Markdown, including GFM tables and disabled tasks", () => {
  expect(TABS.map((tab) => tab.id)).toContain("reports");
  const html = renderReport("## Ready\n\n**Landed** [PR](https://forge.example/root/acme/widgets/pull/7)\n\n- [x] Test\n\n|a|b|\n|:-|-:|\n|1|2|");
  expect(html).toContain('title="2026-11-30T02:00:00.000Z">2026-11-30 06:00 +04:00</time>');
  expect(html).not.toContain(" style=");
  for (const want of ['id="status-7"', "<h2>Ready</h2>", "<strong>Landed</strong>", 'href="https://forge.example/root/acme/widgets/pull/7"', "<table>", "<td>2</td>", 'type="checkbox"', 'disabled=""']) {
    expect(html).toContain(want);
  }
});

it("renders raw HTML as text and only links under the configured forge web root", () => {
  const html = renderReport('<script>x</script>\n\n<style>x</style>\n\n<img src=x onerror=x>\n\n[ok](https://forge.example/root/acme/widgets/pull/7) [root](https://forge.example/root) [outside](https://forge.example/other) [sibling](https://forge.example/rootbound) [web](http://forge.example/root/x) [other](https://forge.example.invalid/root/x) [user](https://forge.example@elsewhere.invalid/root/x) [public](https://public.example/) [relative](/x) [bad](javascript:alert(1)) ![img](https://forge.example/root/x)');
  for (const bad of ["<script", "<style", "<img", "javascript:", 'href="https://forge.example/other"', 'href="https://forge.example/rootbound"', "http://forge.example", "forge.example.invalid", "elsewhere.invalid", "public.example", 'href="/x"']) expect(html).not.toContain(bad);
  for (const ok of ['href="https://forge.example/root/acme/widgets/pull/7"', 'href="https://forge.example/root"']) expect(html).toContain(ok);
  for (const literal of ["&lt;script&gt;", "&lt;style&gt;", "&lt;img", "outside", "other", "public", "relative"]) expect(html).toContain(literal);
});

it("drops every link when no forge web root is configured", () => {
  const html = renderReport("[PR](https://forge.example/root/acme/widgets/pull/7)", null);
  expect(html).toContain("PR");
  expect(html).not.toContain("href=");
});

it("shows the full report when it exceeds Slack's payload budget", () => {
  const html = renderReport("a".repeat(12_001) + "\n\n**End**");
  expect(html).toContain("<strong>End</strong>");
});
