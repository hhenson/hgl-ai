import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { createElement, type ReactElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { afterEach, expect, it, vi } from "vitest";
import { postOwner, type ThreadDetail } from "./api";
import { OwnerTimeZone } from "./OwnerTime";
import { OwnerDrafts } from "./OwnerDrafts";
import { ConversationList, ThreadPage } from "./OwnerPages";
import { TABS } from "./tables";

const design: ThreadDetail = {
  thread: { id: "c-00000001", kind: "conversation", title: "<Design>", issue: null, priority: null, state: "open", seat: "architect", created_at: "20261129T235959Z" },
  context: "", question: "", options: [], suggested: null, answer: null,
  messages: [{ author: "Owner", at: "20261129T235959Z", owner: true, signed_answer: false, source: "Slack", body: "**Review** <img src=x>" }],
  slack: "https://team.slack.com/archives/CDESIGN/p1",
};

function render(element: ReactElement, key: string[], data: unknown) {
  const client = new QueryClient();
  client.setQueryData(key, data);
  return renderToStaticMarkup(createElement(QueryClientProvider, { client }, createElement(OwnerTimeZone.Provider, { value: "Asia/Dubai" }, createElement(OwnerDrafts, { children: element }))));
}

it("shows architect conversations in the monitor and renders their Slack messages safely", () => {
  // Conversations moved to the Owner pages (hgl-ai#728 phase 5): the telemetry
  // tabs no longer carry it; the owner page still renders the list below.
  expect(TABS.map((t) => t.id)).not.toContain("conversations");
  const list = render(createElement(ConversationList, { filters: "kind=conversation" }), ["conversations", "kind=conversation"], { count: 1, threads: [design.thread] });
  expect(list).toContain('href="/t/c-00000001">&lt;Design&gt;</a>');
  expect(list).toContain("architect");
  const html = render(createElement(ThreadPage, { id: design.thread.id, csrf: "csrf-test" }), ["thread", design.thread.id], design);
  for (const want of ["Open in Slack", "Slack", "Message to architect", "Close the conversation", "<strong>Review</strong>", "&lt;img"]) expect(html).toContain(want);
  expect(html).not.toContain("<img");
  expect(html).not.toContain("Send the answer");
  const closed = { ...design, thread: { ...design.thread, state: "closed" } };
  expect(render(createElement(ThreadPage, { id: design.thread.id, csrf: "csrf-test" }), ["thread", design.thread.id], closed)).not.toContain("<form");
});

it("renders the filed answer signature in the owner zone across midnight", () => {
  const at = "20261130T220000Z";
  const answer = { body: "other: <script>", author: "HPH", at };
  const detail = { ...design, answer, messages: [{ ...design.messages[0], at, body: "Answer: " + answer.body, signed_answer: true }] };
  const html = render(createElement(ThreadPage, { id: design.thread.id, csrf: "csrf-test" }), ["thread", design.thread.id], detail);
  const signature = ' [HPH, <time dateTime="2026-11-30T22:00:00.000Z" title="2026-11-30T22:00:00.000Z">2026-12-01 02:00 +04:00</time>]';
  expect(html).toContain("<p>other: &lt;script&gt;" + signature);
  expect(html).toContain("<p>Answer: other: &lt;script&gt;" + signature);
});

it("uses the session token in a same-origin JSON POST", async () => {
  const fetch = vi.fn().mockResolvedValue(Response.json({ id: design.thread.id, filed: true }));
  vi.stubGlobal("fetch", fetch);
  const path = "/api/threads/c-00000001/message";
  await expect(postOwner(path, "current", { body: "Reply", csrf: "stale" })).resolves.toEqual({ id: design.thread.id, filed: true });
  expect(fetch).toHaveBeenCalledWith(path, expect.objectContaining({
    method: "POST", credentials: "same-origin", headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ body: "Reply", csrf: "current" }),
  }));
});

afterEach(() => vi.unstubAllGlobals());
