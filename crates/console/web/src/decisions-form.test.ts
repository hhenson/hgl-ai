// @vitest-environment happy-dom
// The controller log's filter form follows the URL, not its own first render: Clear and
// browser history navigation must not leave stale values (r14 receipt 15033, PC-4's
// sibling finding on hgl-ai#728).

import { act, createElement } from "react";
import { createRoot } from "react-dom/client";
import { notifyManager, QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { DecisionPage, Session } from "./api";
import { Decisions } from "./Decisions";
import { navigate, usePage } from "./navigation";
import { OwnerTimeZone } from "./OwnerTime";

const session: Session = {
  user: "HPH", csrf: "csrf-test", open_questions: null,
  stale_after_secs: 3 * 86_400, hosts_ttl_secs: 120,
  timezone: "UTC", github_owner: "hhenson", github_repos: ["hgl-ai"],
};

const page: DecisionPage = { total: 0, page: 0, pages: 0, limit: 50, entries: [] };

function Page() {
  const search = usePage().split("?")[1] ?? "";
  return createElement(Decisions, { search, session });
}

let client: QueryClient;
let root: ReturnType<typeof createRoot>;

function keyFor(search: string) {
  const params = new URLSearchParams(search);
  return [
    "decisions", params.get("source") ?? "", 0,
    params.get("q") ?? "", params.get("issue") ?? "", params.get("since") ?? "", params.get("until") ?? "",
  ];
}

function mount(path: string) {
  const search = path.split("?")[1] ?? "";
  client.setQueryData(keyFor(search), page);
  history.replaceState(null, "", path);
  act(() => root.render(createElement(QueryClientProvider, { client },
    createElement(OwnerTimeZone.Provider, { value: "UTC" }, createElement(Page)))));
}

function input(name: string): HTMLInputElement {
  const el = document.querySelector<HTMLInputElement>(`input[name=${name}]`);
  if (!el) throw new Error(`Missing input ${name}`);
  return el;
}

beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  notifyManager.setScheduler((callback) => callback());
  vi.stubGlobal("fetch", vi.fn(async () => Response.json(page)));
  client = new QueryClient({ defaultOptions: { queries: { retry: false, staleTime: Infinity } } });
  root = createRoot(document.body.appendChild(document.createElement("div")));
});

afterEach(() => {
  act(() => root.unmount());
  client.clear();
  document.body.replaceChildren();
  notifyManager.setScheduler((callback) => setTimeout(callback, 0));
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

it("keeps the filter inputs in sync with Clear and history navigation", () => {
  mount("/decisions?q=old&issue=repo%2342&since=2026-12-01");
  expect(input("q").value).toBe("old");
  expect(input("issue").value).toBe("repo#42");
  expect(input("since").value).toBe("2026-12-01");

  // The Clear link navigates to the unfiltered page: the form remounts empty.
  act(() => navigate("/decisions"));
  expect(input("q").value).toBe("");
  expect(input("issue").value).toBe("");
  expect(input("since").value).toBe("");

  // Back and forward, as a browser history entry would: the form follows the URL.
  act(() => navigate("/decisions?q=second"));
  expect(input("q").value).toBe("second");
  act(() => navigate("/decisions?q=old&issue=repo%2342&since=2026-12-01"));
  expect(input("q").value).toBe("old");
  expect(input("issue").value).toBe("repo#42");
  expect(input("since").value).toBe("2026-12-01");
});
