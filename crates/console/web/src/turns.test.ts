import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { expect, it } from "vitest";
import {
  normalizeTurn,
  type Session,
  type TurnPage,
  type TurnRecord,
  type TurnRecordWire,
} from "./api";
import { OwnerTimeZone } from "./OwnerTime";
import { TurnDetail, turnDuration, Turns, targetText, thinkingSize } from "./Turns";

const session: Session = {
  user: "HPH", csrf: "csrf-test", open_questions: null,
  stale_after_secs: 3 * 86_400, hosts_ttl_secs: 120,
  timezone: "Asia/Dubai",
  forge_links: { "hgl-ai": { owner: "acme", web_base: "https://forge.example/root" } },
};

const record: TurnRecord = {
  v: 1,
  id: "20261202T143100Z-build-1-controller-4242-7",
  host: "build-1",
  seat: "controller",
  role: "controller",
  runtime: "claude",
  family: "claude",
  model: "claude-opus-5-5",
  effort: "high",
  target: { kind: "tree", repo: "hgl-ai", issue: 728, review: false },
  started_at: "20261202T143100Z",
  ended_at: "20261202T143512Z",
  duration_ms: 252_000,
  outcome: "clean",
  trigger: [{
    seq: 12711, delivery: 1, kind: "answer", from: "owner", to: "controller",
    repo: "hgl-ai", issue: 728, at: "20261202T143050Z", preview: "Use a stream, not a bucket",
  }],
  actions: [
    { kind: "note", at: "20261202T143205Z", note_kind: "receipt", to: "architect", repo: "hgl-ai", issue: 728 },
    { kind: "github", at: "20261202T143206Z", op: "label", repo: "hgl-ai", issue: 728 },
    { kind: "command", at: "20261202T143300Z", argv: "cargo test -p hgl-ai-console", exit: 0 },
    { kind: "decision", at: "20261202T143400Z", text: "Keep turn records 14 days" },
    { kind: "status", at: "20261202T143500Z" },
  ],
  summary: "Landed #712; asked the architect to look.",
  thinking: {
    kind: "summary",
    runtime: "claude",
    text: "Weighed the two landings; the second had the cleaner receipt.",
    truncated: false,
  },
  runbook: { key: "controller.runbook", revision: 7 },
};

const page: TurnPage = {
  total: 120, page: 0, pages: 3, limit: 50, window: "24h", truncated: false, scan_limit: 1000,
  entries: [record, { ...record, id: "20261202T140000Z-build-1-controller-4242-6", outcome: "failed", error: "exit 1", summary: undefined }],
};

function renderTurns(search: string, data: TurnPage) {
  const params = new URLSearchParams(search);
  const window = params.get("window") === "7d" || params.get("window") === "14d" ? params.get("window") : "24h";
  const n = Number(params.get("page") ?? 0);
  const page = Number.isSafeInteger(n) && n > 0 ? n : 0;
  const client = new QueryClient();
  client.setQueryData(
    ["turns", window, page, params.get("seat") ?? "", params.get("outcome") ?? "", params.get("task") ?? "", params.get("q") ?? ""],
    data,
  );
  return renderToStaticMarkup(
    createElement(QueryClientProvider, { client },
      createElement(OwnerTimeZone.Provider, { value: "Asia/Dubai" },
        createElement(Turns, { search, session }))),
  );
}

function renderTurn(r: TurnRecord) {
  const client = new QueryClient();
  client.setQueryData(["turn", r.id], r);
  return renderToStaticMarkup(
    createElement(QueryClientProvider, { client },
      createElement(OwnerTimeZone.Provider, { value: "Asia/Dubai" },
        createElement(TurnDetail, { id: r.id, session }))),
  );
}

it("formats a turn's duration in seconds, minutes and hours", () => {
  expect(turnDuration(1_000)).toBe("1s");
  expect(turnDuration(59_400)).toBe("59s");
  expect(turnDuration(252_000)).toBe("4m12s");
  expect(turnDuration(3_720_000)).toBe("1h02m");
  expect(turnDuration(-5)).toBe("0s");
});

it("lists turns newest first with their seat, outcome, task and summary", () => {
  const html = renderTurns("", page);
  expect(html).toContain("Agent activity");
  expect(html).toContain("120 turns");
  expect(html).toContain('href="/turns/20261202T143100Z-build-1-controller-4242-7"');
  expect(html).toContain("controller");
  expect(html).toContain("Landed #712");
  expect(html).toContain("4m12s");
  expect(html).toContain(">clean</span>");
  expect(html).toContain(">failed</span>");
  expect(html).toContain("exit 1");
  expect(html).toContain("1 trigger · 5 actions");
  expect(html).toContain("thinking");
  expect(html).toContain('href="https://forge.example/root/acme/hgl-ai/issues/728"');
  expect(html).toContain("1–50 of 120");
  expect(html).toContain('href="/turns?page=1"');
});

it("keeps the window and filters in the URL", () => {
  const html = renderTurns("?window=7d&seat=controller&outcome=clean&q=landed&page=1", { ...page, page: 1 });
  expect(html).toContain('class="seg current"');
  expect(html).toContain('href="/turns?window=7d&amp;seat=controller&amp;outcome=clean&amp;q=landed&amp;page=2"');
  expect(html).toContain("51–100 of 120");
});

it("says so when no turn matches", () => {
  const html = renderTurns("?seat=nobody", { ...page, total: 0, pages: 0, entries: [] });
  expect(html).toContain("No turn matches these filters.");
});

it("reports the scan limit only when the window held more records", () => {
  expect(renderTurns("", page)).not.toContain("were scanned");
  const html = renderTurns("", { ...page, truncated: true, scan_limit: 1000 });
  expect(html).toContain("newest 1000 records in this window were scanned");
  expect(html).toContain("older matches may be missing");
});

it("shows one turn's trigger, actions, summary, thinking and runbook revision", () => {
  const html = renderTurn(record);
  expect(html).toContain("controller turn");
  expect(html).toContain("Use a stream, not a bucket");
  expect(html).toContain("note");
  expect(html).toContain("receipt");
  expect(html).toContain("cargo test -p hgl-ai-console");
  expect(html).toContain("exit 0");
  expect(html).toContain("Keep turn records 14 days");
  expect(html).toContain("status report posted");
  expect(html).toContain("Landed #712");
  expect(html).toContain("Revision 7");
  expect(html).toContain('href="/runbook#r7"');
  // Thinking is collapsed until opened, and names its provenance.
  expect(html).toContain('<details class="turn-thinking">');
  expect(html).not.toContain("<details class=\"turn-thinking\" open");
  expect(html).toContain("Thinking summary");
  expect(html).toContain("runtime-provided summary, not the full chain of thought");
  expect(html).toContain("Weighed the two landings");
  expect(html).toContain("Copy text");
  expect(html).not.toContain("the runtime exposed more");
});

it("names a runtime that exposed no thinking and marks truncated text", () => {
  const none = renderTurn({
    ...record,
    thinking: { kind: "none", runtime: "kimi", text: "", truncated: false },
  });
  expect(none).toContain("Not exposed by this runtime.");
  expect(none).not.toContain('<details class="turn-thinking">');
  // An older phase-3 record has no thinking field at all: same honest state.
  expect(renderTurn({ ...record, thinking: undefined })).toContain(
    "Not exposed by this runtime.",
  );

  const cut = renderTurn({
    ...record,
    thinking: { kind: "full", runtime: "claude", text: "x".repeat(2048), truncated: true },
  });
  expect(cut).toContain("runtime-provided thinking");
  expect(cut).toContain("truncated");
  expect(cut).toContain("the runtime exposed more");
  expect(cut).toContain("2.0 KB");
});

it("renders a turn whose wire form omits empty actions and triggers", () => {
  // Rust omits empty vectors; the API boundary restores the arrays both views read.
  const wire: TurnRecordWire = { ...record, trigger: undefined, actions: undefined };
  const normalized = normalizeTurn(wire);
  expect(normalized.trigger).toEqual([]);
  expect(normalized.actions).toEqual([]);

  const list = renderTurns("", {
    ...page,
    total: 1,
    pages: 1,
    entries: [normalized],
  });
  expect(list).toContain("0 triggers · 0 actions");
  expect(list).toContain("thinking");

  const detail = renderTurn(normalized);
  expect(detail).toContain("No trigger recorded.");
  expect(detail).toContain("No action recorded.");
  expect(detail).toContain("Thinking summary");
  expect(detail).toContain("Weighed the two landings");
});

it("keeps the thinking badge and explains a truncated summary with no text", () => {
  // Serialized record: omitted vectors, empty text, truncated summary.
  const wire: TurnRecordWire = {
    ...record,
    trigger: undefined,
    actions: undefined,
    thinking: { kind: "summary", runtime: "claude", text: "", truncated: true },
  };
  const normalized = normalizeTurn(wire);
  const list = renderTurns("", {
    ...page,
    total: 1,
    pages: 1,
    entries: [normalized],
  });
  expect(list).toContain("thinking");

  const detail = renderTurn(normalized);
  expect(detail).toContain("Thinking summary");
  expect(detail).toContain("truncated");
  expect(detail).toContain("no text is stored");
  expect(detail).not.toContain("Not exposed by this runtime.");
  expect(detail).not.toContain("Copy text");
});

it("renders thinking as text, never as markup", () => {
  const html = renderTurn({
    ...record,
    thinking: {
      kind: "summary",
      runtime: "claude",
      text: "<b>not bold</b>\n<script>alert(1)</script>",
      truncated: false,
    },
  });
  expect(html).toContain("&lt;b&gt;not bold&lt;/b&gt;");
  expect(html).not.toContain("<b>not bold</b>");
  expect(html).not.toContain("<script>alert(1)</script>");
  expect(thinkingSize("abc")).toBe("3 B");
  expect(thinkingSize("x".repeat(2048))).toBe("2.0 KB");
});

it("names the inbox and renders the built-in runbook", () => {
  expect(targetText({ ...record, target: { kind: "inbox" } })).toBe("inbox");
  const html = renderTurn({ ...record, target: { kind: "inbox" }, runbook: { key: "controller.runbook", revision: 0 } });
  expect(html).toContain("Built-in fallback (revision 0)");
  expect(html).toContain("inbox");
});
