import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { expect, it } from "vitest";
import type { DecisionEntry, DecisionPage, Session } from "./api";
import { decisionGroups, Decisions } from "./Decisions";
import { OwnerTimeZone } from "./OwnerTime";

const session: Session = {
  user: "HPH", csrf: "csrf-test", open_questions: null,
  stale_after_secs: 3 * 86_400, hosts_ttl_secs: 120,
  timezone: "Asia/Dubai",
  forge_links: {
    widgets: { owner: "acme", web_base: "https://forge.example/root" },
    gadgets: { owner: "beta", web_base: "https://public.example/base" },
  },
};

const page: DecisionPage = {
  total: 120, page: 0, pages: 3, limit: 50,
  entries: [
    {
      ordinal: 5, at: "20261201T030000Z", source: "owner", author: "HPH",
      user: "github:acme", thread: "q-00000001", issue: "widgets#728",
      body: "accept a: Use a stream, not a bucket",
    },
    {
      ordinal: 4, at: "20261130T210000Z", source: "controller", author: "controller",
      issue: "widgets#728", body: "Keep turn records 14 days",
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

function render(search: string, data: DecisionPage, s: Session = session) {
  const client = new QueryClient();
  client.setQueryData(keyFor(search), data);
  return renderToStaticMarkup(
    createElement(QueryClientProvider, { client },
      createElement(OwnerTimeZone.Provider, { value: "Asia/Dubai" },
        createElement(Decisions, { search, session: s }))),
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
  expect(html).toContain('href="https://forge.example/root/acme/widgets/issues/728"');
  expect(html).toContain("1–50 of 120");
  expect(html).toContain('href="/decisions?page=1"');
  expect(html).toContain("<details");
});

it("uses each repository's own resolved owner and web root", () => {
  const mixed: DecisionPage = {
    total: 1, page: 0, pages: 1, limit: 50,
    entries: [{ ordinal: 1, source: "other", issue: "gadgets#9", body: "x" }],
  };
  const html = render("", mixed);
  expect(html).toContain('href="https://public.example/base/beta/gadgets/issues/9"');
  expect(html).not.toContain("forge.example");
});

it("links only repositories with resolved public link metadata", () => {
  const unknown: DecisionPage = {
    total: 1, page: 0, pages: 1, limit: 50,
    entries: [{ ordinal: 1, source: "other", issue: "elsewhere#5", body: "x" }],
  };
  expect(render("", unknown)).not.toContain("forge.example");
  const unset = render("", page, { ...session, forge_links: undefined });
  expect(unset).not.toContain("forge.example");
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

it("keys separated groups with the same day label apart", () => {
  const entries: DecisionEntry[] = [
    { ordinal: 6, at: "20261202T100000Z", source: "owner", body: "a" },
    { ordinal: 5, at: "20261201T100000Z", source: "other", body: "b" },
    // A stamp inversion puts 2 Dec after 1 Dec: the label repeats, separated.
    { ordinal: 4, at: "20261202T090000Z", source: "controller", body: "c" },
    // So does an undated line between two dated ones.
    { ordinal: 3, source: "other", body: "undated" },
    { ordinal: 2, at: "20261202T080000Z", source: "owner", body: "d" },
  ];
  const groups = decisionGroups(entries, "UTC");
  expect(groups.map((g) => g.label)).toEqual([
    "2 Dec 2026", "1 Dec 2026", "2 Dec 2026", "Undated", "2 Dec 2026",
  ]);
  // The first entry's ordinal keys each group, so the repeated labels stay distinct.
  expect(groups.map((g) => g.key)).toEqual([6, 5, 4, 3, 2]);
  expect(new Set(groups.map((g) => g.key)).size).toBe(groups.length);

  // Consecutive entries of the same day still share one group.
  const same = decisionGroups([entries[0], { ...entries[0], ordinal: 7 }], "UTC");
  expect(same).toHaveLength(1);
  expect(same[0]).toMatchObject({ key: 6, label: "2 Dec 2026" });
  expect(same[0].entries).toHaveLength(2);
});
