import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { expect, it } from "vitest";
import { OwnerTimeZone } from "./OwnerTime";
import { StatusReports } from "./StatusReports";
import { TABS } from "./tables";

function renderReport(body: string) {
  const client = new QueryClient();
  client.setQueryData(["reports"], [{ seq: "7", at: "20261130T020000Z", sender: "controller", body }]);
  return renderToStaticMarkup(createElement(QueryClientProvider, { client }, createElement(OwnerTimeZone.Provider, { value: "Asia/Dubai" }, createElement(StatusReports))));
}

it("renders status Markdown, including GFM tables and disabled tasks", () => {
  expect(TABS.map((tab) => tab.id)).toContain("reports");
  const html = renderReport("## Ready\n\n**Landed** [PR](https://github.com/org/repo)\n\n- [x] Test\n\n|a|b|\n|:-|-:|\n|1|2|");
  expect(html).toContain('title="2026-11-30T02:00:00.000Z">2026-11-30 06:00 +04:00</time>');
  expect(html).not.toContain(" style=");
  for (const want of ['id="status-7"', "<h2>Ready</h2>", "<strong>Landed</strong>", 'href="https://github.com/org/repo"', "<table>", "<td>2</td>", 'type="checkbox"', 'disabled=""']) {
    expect(html).toContain(want);
  }
});

it("renders raw HTML as text and drops unsafe destinations and images", () => {
  const html = renderReport('<script>x</script>\n\n<style>x</style>\n\n<img src=x onerror=x>\n\n[bad](javascript:alert(1)) [web](http://github.com/) [relative](/x) [other](https://github.com.invalid/) [user](https://github.com@elsewhere.invalid/) ![img](https://github.com/x)');
  for (const bad of ["<script", "<style", "<img", "href=", "javascript:"]) expect(html).not.toContain(bad);
  for (const literal of ["&lt;script&gt;", "&lt;style&gt;", "&lt;img", "relative", "other"]) expect(html).toContain(literal);
});

it("shows the full report when it exceeds Slack's payload budget", () => {
  const html = renderReport("a".repeat(12_001) + "\n\n**End**");
  expect(html).toContain("<strong>End</strong>");
});
