// @vitest-environment happy-dom
// The polled lists hold still while scrolled and offer the new rows behind a pill
// (hgl-ai#728 phase 6). The observer is stubbed: a real viewport is the smoke test.

import { act, createElement } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { LiveList, newerCount } from "./newentries";

it("counts only the leading keys newer than the one seen", () => {
  expect(newerCount([], null)).toBe(0);
  expect(newerCount([5, 4, 3], null)).toBe(0);
  expect(newerCount([5, 4, 3], 3)).toBe(2);
  expect(newerCount([5, 4, 3], 5)).toBe(0);
  expect(newerCount([5, 4, 3], 4)).toBe(1);
  // Turn stamps compare as strings: same-format stamps sort to the second.
  expect(newerCount(["20261202T150000Z-a", "20261202T140000Z-b"], "20261202T140000Z-b")).toBe(1);
  expect(newerCount(["20261202T150000Z-a"], "20261202T150000Z-a")).toBe(0);
});

class FakeIO {
  static instances: FakeIO[] = [];
  callback: IntersectionObserverCallback;
  constructor(callback: IntersectionObserverCallback) {
    this.callback = callback;
    FakeIO.instances.push(this);
  }
  observe() {}
  unobserve() {}
  disconnect() {}
  takeRecords(): IntersectionObserverEntry[] {
    return [];
  }
}

function fire(isIntersecting: boolean) {
  const io = FakeIO.instances[FakeIO.instances.length - 1];
  const entry = { isIntersecting } as IntersectionObserverEntry;
  io.callback([entry], io as unknown as IntersectionObserver);
}

type Entry = { id: string | number; text: string };

beforeEach(() => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
  FakeIO.instances = [];
  vi.stubGlobal("IntersectionObserver", FakeIO);
  if (!Element.prototype.scrollIntoView) vi.spyOn(Element.prototype, "scrollIntoView").mockImplementation(() => {});
  document.body.innerHTML = '<div id="root"></div>';
});

afterEach(() => {
  vi.unstubAllGlobals();
  document.body.innerHTML = "";
});

function list(entries: readonly Entry[], enabled = true) {
  return createElement(LiveList<Entry>, {
    entries,
    enabled,
    children: (shown) => createElement("div", { className: "rows" }, ...shown.map((e) => createElement("p", { key: String(e.id) }, e.text))),
  });
}

async function render(entries: Entry[], enabled = true) {
  const container = document.getElementById("root")!;
  const root = createRoot(container);
  await act(async () => {
    root.render(list(entries, enabled));
  });
  return { container, root };
}

it("shows new rows at once at the top and never jumps", async () => {
  const { container, root } = await render([{ id: 3, text: "c" }]);
  fire(true);
  expect(container.textContent).toContain("c");
  await act(async () => {
    root.render(list([{ id: 4, text: "d" }, { id: 3, text: "c" }]));
  });
  expect(container.textContent).toContain("d");
  expect(container.querySelector(".new-entries-pill")).toBeNull();
  root.unmount();
});

it("holds still while scrolled and offers the new rows behind the pill", async () => {
  const { container, root } = await render([{ id: 3, text: "c" }]);
  fire(false); // scrolled down
  await act(async () => {
    root.render(list([{ id: 5, text: "e" }, { id: 4, text: "d" }, { id: 3, text: "c" }]));
  });
  // The list still shows only what the reader had; the pill counts the two new rows.
  const rows = () => Array.from(container.querySelectorAll(".rows p"), (p) => p.textContent);
  expect(rows()).toEqual(["c"]);
  const pill = container.querySelector<HTMLButtonElement>(".new-entries-pill")!;
  expect(pill.textContent).toContain("2 new entries");
  // Scrolling back up (or clicking the pill) reveals them.
  await act(async () => {
    pill.click();
  });
  await act(async () => {
    fire(true);
  });
  expect(rows()).toEqual(["e", "d", "c"]);
  expect(container.querySelector(".new-entries-pill")).toBeNull();
  root.unmount();
});

it("counts consecutive polls from the last reveal, never twice", async () => {
  const { container, root } = await render([{ id: 3, text: "c" }]);
  fire(false); // scrolled down
  await act(async () => {
    root.render(list([{ id: 5, text: "e" }, { id: 4, text: "d" }, { id: 3, text: "c" }]));
  });
  expect(container.querySelector<HTMLButtonElement>(".new-entries-pill")!.textContent).toContain("2 new entries");
  await act(async () => {
    root.render(list([{ id: 6, text: "f" }, { id: 5, text: "e" }, { id: 4, text: "d" }, { id: 3, text: "c" }]));
  });
  // One more row arrived: 3 in total since the last reveal, not 2 + 3.
  expect(container.querySelector<HTMLButtonElement>(".new-entries-pill")!.textContent).toContain("3 new entries");
  await act(async () => {
    fire(true);
  });
  expect(container.querySelector(".new-entries-pill")).toBeNull();
  root.unmount();
});

it("renders plain rows when disabled (an older page)", async () => {
  const { container, root } = await render([{ id: 3, text: "c" }], false);
  expect(container.textContent).toContain("c");
  expect(container.querySelector(".new-entries-pill")).toBeNull();
  root.unmount();
});
