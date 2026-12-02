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

it("shows what needs the owner, with links to the full pages", () => {
  const html = render({
    questions: { open: [question], done: [] },
    reports: [{ seq: "7", at: "20261130T020000Z", sender: "controller", body: "**Landed** #712" }],
    decisions: ["20261130T020000Z controller: older", "20261201T030000Z q-00000001 hgl-ai#721 HPH (owner): newer"],
  });
  expect(html).toContain("Overview");
  expect(html).toContain("Which runbook?");
  expect(html).toContain('href="/t/q-00000001"');
  expect(html).toContain("P1");
  expect(html).toContain("Open questions");
  expect(html).toContain("<strong>Landed</strong>");
  expect(html).toContain('href="/status#decisions"');
  // The log's tail is shown newest first.
  expect(html.indexOf("newer")).toBeLessThan(html.indexOf("controller: older"));
});

it("has empty states before any data arrives", () => {
  const html = render({ questions: { open: [], done: [] }, reports: [], decisions: [] });
  expect(html).toContain("No open question.");
  expect(html).toContain("No status report in the last 30 days.");
  expect(html).toContain("No decision recorded yet.");
});
