import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { expect, it } from "vitest";
import { Overview } from "./Overview";
import { OwnerTimeZone } from "./OwnerTime";

const question = {
  id: "q-00000001", kind: "question" as const, title: "Which runbook?", issue: "hgl-ai#721",
  priority: "p1", state: "open" as const, seat: "controller", created_at: "20261201T120000Z",
};

function render(data: {
  questions: unknown;
  reports: unknown;
  decisions: unknown;
}) {
  const client = new QueryClient();
  client.setQueryData(["questions"], data.questions);
  client.setQueryData(["reports"], data.reports);
  client.setQueryData(["decisions"], data.decisions);
  return renderToStaticMarkup(
    createElement(QueryClientProvider, { client },
      createElement(OwnerTimeZone.Provider, { value: "Asia/Dubai" },
        createElement(Overview))),
  );
}

const decisions = {
  total: 2,
  page: 0,
  pages: 1,
  limit: 3,
  entries: [
    { ordinal: 1, at: "20261201T030000Z", source: "owner" as const, author: "HPH", thread: "q-00000001", issue: "hgl-ai#721", body: "newer" },
    { ordinal: 0, at: "20261130T020000Z", source: "controller" as const, author: "controller", body: "older" },
  ],
};

it("shows what needs the owner, with links to the full pages", () => {
  const html = render({
    questions: { open: [question], done: [] },
    reports: [{ seq: "7", at: "20261130T020000Z", sender: "controller", body: "**Landed** #712" }],
    decisions,
  });
  expect(html).toContain("Overview");
  expect(html).toContain("Which runbook?");
  expect(html).toContain('href="/t/q-00000001"');
  expect(html).toContain("P1");
  expect(html).toContain("Open questions");
  expect(html).toContain("<strong>Landed</strong>");
  expect(html).toContain('href="/decisions"');
  // The log's tail arrives newest first.
  expect(html.indexOf("newer")).toBeLessThan(html.indexOf("older"));
  // Fleet links into the telemetry page's groups and tabs.
  expect(html).toContain("Fleet");
  expect(html).toContain('href="/telemetry"');
  expect(html).toContain('href="/telemetry#hosts"');
  expect(html).toContain('href="/telemetry#landings"');
  expect(html).toContain('href="/telemetry#usage"');
  expect(html).toContain("Delivery");
  expect(html).toContain("Insight");
  // The moved owner views are not telemetry tabs.
  expect(html).not.toContain('href="/telemetry#conversations"');
  expect(html).not.toContain('href="/telemetry#reports"');
});

it("has empty states before any data arrives", () => {
  const html = render({
    questions: { open: [], done: [] },
    reports: [],
    decisions: { total: 0, page: 0, pages: 0, limit: 3, entries: [] },
  });
  expect(html).toContain("No open question.");
  expect(html).toContain("No status report in the last 30 days.");
  expect(html).toContain("No decision recorded yet.");
});
