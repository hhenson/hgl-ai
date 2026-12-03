import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { expect, it } from "vitest";
import type { RunbookPage } from "./api";
import { OwnerTimeZone } from "./OwnerTime";
import { Runbook } from "./Runbook";

const current = {
  key: "controller.runbook",
  revision: 2,
  author: "controller",
  date: "20261202T140000Z",
  source: "hgl-ai@0123abcd skill/controller-runbook.md",
  reason: "add phase tracking",
  status_post_secs: 10_800,
  text: "# Controller runbook\n\n- run the tick checklist\n",
  truncated: false,
};

const page: RunbookPage = {
  current,
  history: [
    { key: "controller.runbook.r2", revision: 2, author: "controller", date: current.date, source: current.source, reason: "add phase tracking", status_post_secs: 10_800 },
    { key: "controller.runbook.r1", revision: 1, author: "controller", date: "20261201T090000Z", source: "hgl-ai@9abc skill/controller-runbook.md", reason: "first runbook" },
  ],
};

function render(data: RunbookPage) {
  const client = new QueryClient();
  client.setQueryData(["runbook"], data);
  return renderToStaticMarkup(
    createElement(QueryClientProvider, { client },
      createElement(OwnerTimeZone.Provider, { value: "Asia/Dubai" },
        createElement(Runbook))),
  );
}

it("shows the current runbook, its metadata and the revision history", () => {
  const html = render(page);
  expect(html).toContain("Current runbook");
  expect(html).toContain("Revision 2");
  expect(html).toContain("add phase tracking");
  expect(html).toContain("hgl-ai@0123abcd skill/controller-runbook.md");
  expect(html).toContain("Status cadence: every 3h.");
  expect(html).toContain("<h1>Controller runbook</h1>");
  expect(html).toContain("<li>run the tick checklist</li>");
  expect(html).toContain("Revision history");
  expect(html).toContain("r2 · add phase tracking");
  expect(html).toContain("r1 · first runbook");
  expect(html).toContain("Edits go through a pull request");
  // The history is not fetched until a revision is expanded.
  expect(html).not.toContain("Loading revision");
});

it("says when there is no runbook yet and when one cannot be read", () => {
  const empty = render({ current: null, history: [], error: null });
  expect(empty).toContain("No runbook has been published yet.");
  const broken = render({ current: null, history: [], error: "revision 7: date is not a UTC stamp" });
  expect(broken).toContain('role="alert"');
  expect(broken).toContain("date is not a UTC stamp");
});
