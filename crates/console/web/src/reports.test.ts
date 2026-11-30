import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { expect, it } from "vitest";
import { StatusReports } from "./StatusReports";
import { TABS } from "./tables";

it("shows the Status page's formatted fragment in the reports tab", () => {
  const client = new QueryClient();
  const html = '<article id="status-7"><h2>Landed</h2><p><strong>Done</strong> &lt;script&gt;</p></article>';
  client.setQueryData(["reports"], { html });
  expect(TABS.map((tab) => tab.id)).toContain("reports");
  const page = renderToStaticMarkup(createElement(QueryClientProvider, { client }, createElement(StatusReports)));
  expect(page).toContain(html);
});
