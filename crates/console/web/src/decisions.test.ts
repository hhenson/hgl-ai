import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { expect, it } from "vitest";
import type { DecisionPage, Session } from "./api";
import { Decisions } from "./Decisions";
import { OwnerTimeZone } from "./OwnerTime";

const session: Session = {
  user: "HPH", csrf: "csrf-test", open_questions: null,
  stale_after_secs: 3 * 86_400, hosts_ttl_secs: 120,
  timezone: "Asia/Dubai", github_owner: "hhenson", github_repos: ["hgl-ai"],
};

const page: DecisionPage = {
  total: 120, page: 0, pages: 3, limit: 50,
  entries: [
    {
      ordinal: 5, at: "20261201T030000Z", source: "owner", author: "HPH",
      user: "github:hhenson", thread: "q-00000001", issue: "hgl-ai#728",
      body: "accept a: Use a stream, not a bucket",
    },
    {
      ordinal: 4, at: "20261130T210000Z", source: "controller", author: "controller",
      issue: "hgl-ai#728", body: "Keep turn records 14 days",
    },
    { ordinal: 3, at: "20261130T100000Z", source: "other", body: "screen rule add r-0001 (revision 1)" },
  ],
};

/** The key Decisions derives from `search`, so the prefilled page is the one it reads. */
function keyFor(search: string) {
  const params = new URLSearchParams(search);
  const source = params.get("source") ?? "";
  const n = Number(params.get("page") ?? 0);
  return [
    "decisions", source, Number.isSafeInteger(n) && n > 0 ? n : 0,
    params.get("q") ?? "", params.get("issue") ?? "", params.get("since") ?? "", params.get("until") ?? "",
  ];
}

function render(search: string, data: DecisionPage) {
  const client = new QueryClient();
  client.setQueryData(keyFor(search), data);
  return renderToStaticMarkup(
    createElement(QueryClientProvider, { client },
      createElement(OwnerTimeZone.Provider, { value: "Asia/Dubai" },
        createElement(Decisions, { search, session }))),
  );
}

it("lists decisions newest first, grouped by day, with sources and links", () => {
  const html = render("", page);
  expect(html).toContain("Controller log");
  expect(html).toContain("120 decisions");
  // Day separators are the owner's dates: 03:00Z and 21:00Z are both 1 Dec in Dubai.
  expect(html.match(/<h2 class="decision-day">1 Dec 2026<\/h2>/g)).toHaveLength(1);
  expect(html.match(/<h2 class="decision-day">30 Nov 2026<\/h2>/g)).toHaveLength(1);
  expect(html.indexOf("Use a stream")).toBeLessThan(html.indexOf("Keep turn records"));
  expect(html.indexOf("Keep turn records")).toBeLessThan(html.indexOf("screen rule add"));
  for (const source of ["Owner", "Judgement", "Other"]) expect(html).toContain(`>${source}</span>`);
  expect(html).toContain('href="/t/q-00000001"');
  expect(html).toContain('href="https://github.com/hhenson/hgl-ai/issues/728"');
  expect(html).toContain("1–50 of 120");
  expect(html).toContain('href="/decisions?page=1"');
  expect(html).toContain("<details");
});

it("passes the URL's filters to the source tabs and the pager", () => {
  const html = render("?source=owner&issue=hgl-ai%23728&page=1", { ...page, page: 1 });
  expect(html).toContain('class="seg current"');
  expect(html).toContain('aria-current="page"');
  expect(html).toContain('href="/decisions?source=owner&amp;issue=hgl-ai%23728"');
  expect(html).toContain('href="/decisions?source=owner&amp;issue=hgl-ai%23728&amp;page=2"');
});

it("says so when no decision matches", () => {
  const html = render("?source=other", { total: 0, page: 0, pages: 0, limit: 50, entries: [] });
  expect(html).toContain("No decision matches these filters.");
});
