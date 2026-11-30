// @vitest-environment happy-dom
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";
import { notifyManager, QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { App } from "./App";
import type { ThreadDetail } from "./api";
import { navigate } from "./navigation";
import { Store } from "./store";

const session = { csrf: "session-one", user: "Owner", open_questions: null, stale_after_secs: 60, hosts_ttl_secs: 60 };
const question: ThreadDetail = {
  thread: { id: "q-00000001", kind: "question", title: "What next?", issue: null, priority: "p1", state: "open", seat: "architect", created_at: "20261129T235959Z" },
  context: "", question: "Choose", options: [{ label: "a", line: "First" }, { label: "b", line: "Second" }],
  suggested: "a", answer: null, messages: [], slack: null,
};
const emptyList = { count: 0, threads: [] };
let client: QueryClient;
let root: ReturnType<typeof createRoot>;

beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  notifyManager.setScheduler(callback => callback());
  client = new QueryClient({ defaultOptions: { queries: { retry: false, staleTime: Infinity } } });
  client.setQueryData(["session"], session);
  client.setQueryData(["thread", question.thread.id], question);
  client.setQueryData(["conversations", "kind=conversation"], emptyList);
  root = createRoot(document.body.appendChild(document.createElement("div")));
});

afterEach(() => {
  act(() => root.unmount());
  client.clear();
  document.body.replaceChildren();
  notifyManager.setScheduler(callback => setTimeout(callback, 0));
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

function mount(path: string) {
  history.replaceState(null, "", path);
  act(() => root.render(createElement(QueryClientProvider, { client }, createElement(App, { store: new Store() }))));
}

type Field = HTMLInputElement | HTMLTextAreaElement | HTMLSelectElement;
function field(selector: string) {
  const el = document.querySelector<Field>(selector);
  if (!el) throw new Error("Missing form field " + selector);
  return el;
}

function type(selector: string, value: string) {
  const el = field(selector);
  // A browser edit changes the native value before dispatching input/change.
  Object.getOwnPropertyDescriptor(Object.getPrototypeOf(el), "value")!.set!.call(el, value);
  act(() => el.dispatchEvent(new Event(el.tagName === "SELECT" ? "change" : "input", { bubbles: true })));
  return el;
}

async function refresh(key: string) {
  await act(() => client.refetchQueries({ queryKey: [key], type: "active" }));
}

it("keeps conversation fields mounted and focused across a failed session refresh, then restores them on remount", async () => {
  const fetch = vi.fn().mockRejectedValueOnce(new Error("timeout")).mockResolvedValueOnce(Response.json(session));
  vi.stubGlobal("fetch", fetch);
  mount("/conversations");
  type("input[name=title]", "Release");
  type("input[name=issue][maxlength]", "repo#42");
  const body = type("textarea[name=body]", "Unsent conversation");
  body.focus();
  await refresh("session");
  expect(fetch.mock.calls[0][0]).toBe("/api/session");
  expect(field("textarea[name=body]")).toBe(body);
  expect(document.body.textContent).toContain("Reconnecting to the console");
  expect(document.activeElement).toBe(body);
  expect(body.value).toBe("Unsent conversation");
  await refresh("session");
  expect(document.body.textContent).not.toContain("Reconnecting");
  expect(field("textarea[name=body]")).toBe(body);

  act(() => navigate("/t/" + question.thread.id));
  act(() => navigate("/conversations"));
  expect(field("textarea[name=body]")).not.toBe(body);
  expect(field("textarea[name=body]").value).toBe("Unsent conversation");
  expect(field("input[name=title]").value).toBe("Release");
  expect(field("input[name=issue][maxlength]").value).toBe("repo#42");
});

it("keeps separate answer and reply drafts when a thread refresh fails and clears only the accepted reply", async () => {
  let failThread = true;
  let failPost = true;
  const fetch = vi.fn(async (path: string, init: RequestInit) => {
    if (init.method === "POST") return failPost ? Response.json({ error: "Try again" }, { status: 503 })
      : Response.json({ id: question.thread.id, filed: true });
    if (path === "/api/session") return Response.json(session);
    if (path.startsWith("/api/threads/")) return failThread ? Response.json({}, { status: 503 }) : Response.json(question);
    return Response.json(emptyList);
  });
  vi.stubGlobal("fetch", fetch);
  mount("/t/" + question.thread.id);
  type("select[name=choice]", "other");
  type("textarea[name=text]", "My answer");
  type("textarea[name=note]", "My note");
  const reply = type("textarea[name=body]", "My reply");
  await refresh("thread");
  expect(field("textarea[name=body]")).toBe(reply);
  expect(document.body.textContent).toContain("Reconnecting to the thread");
  expect(field("textarea[name=text]").value).toBe("My answer");
  failThread = false;
  const second = "q-00000002";
  client.setQueryData(["thread", second], { ...question, thread: { ...question.thread, id: second } });
  act(() => navigate("/t/" + second));
  expect(field("textarea[name=body]").value).toBe("");
  expect(field("select[name=choice]").value).toBe("accept");
  act(() => navigate("/t/" + question.thread.id));
  expect(field("textarea[name=text]").value).toBe("My answer");
  expect(field("textarea[name=note]").value).toBe("My note");
  expect(field("textarea[name=body]").value).toBe("My reply");
  const form = field("textarea[name=body]").form!;
  await act(async () => form.requestSubmit());
  expect(document.body.textContent).toContain("Try again");
  expect(field("textarea[name=body]").value).toBe("My reply");
  failPost = false;
  await act(async () => form.requestSubmit());
  expect(field("textarea[name=body]").value).toBe("");
  expect(field("textarea[name=text]").value).toBe("My answer");
});

it("unmounts owner forms on a 401 and starts a fresh session with empty drafts", async () => {
  vi.spyOn(window.location, "assign").mockImplementation(() => {});
  vi.stubGlobal("fetch", vi.fn().mockResolvedValueOnce(Response.json({}, { status: 401 })));
  mount("/conversations");
  type("textarea[name=body]", "Private draft");
  await refresh("session");
  expect(window.location.assign).toHaveBeenCalledWith("/signin");
  expect(document.querySelector("textarea")).toBeNull();
  act(() => { client.setQueryData(["session"], { ...session, csrf: "session-two" }); });
  expect(field("textarea[name=body]").value).toBe("");
});
