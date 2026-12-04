// @vitest-environment happy-dom
// The drawer's scroll lock is body state, not layout state: widening across the
// breakpoint must close the drawer and release it, even though the close controls
// are now hidden (r13 on hgl-ai#730).

import { act, createElement } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { DESKTOP_QUERY, Shell } from "./Shell";

let wide = false;
let listeners: Array<() => void> = [];

function mediaQuery(query: string): MediaQueryList {
  return {
    get matches() {
      return query === DESKTOP_QUERY ? wide : false;
    },
    media: query,
    onchange: null,
    addEventListener: (_type: string, listener: EventListenerOrEventListenerObject) => {
      if (query === DESKTOP_QUERY && typeof listener === "function") listeners.push(listener as () => void);
    },
    removeEventListener: (_type: string, listener: EventListenerOrEventListenerObject) => {
      if (typeof listener === "function") listeners = listeners.filter((l) => l !== listener);
    },
    addListener: (listener: () => void) => {
      if (query === DESKTOP_QUERY) listeners.push(listener);
    },
    removeListener: (listener: () => void) => {
      listeners = listeners.filter((l) => l !== listener);
    },
    dispatchEvent: () => true,
  } as MediaQueryList;
}

beforeEach(() => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
  wide = false;
  listeners = [];
  vi.spyOn(window, "matchMedia").mockImplementation(mediaQuery);
  document.body.className = "";
  document.body.innerHTML = '<div id="root"></div>';
});

afterEach(() => {
  vi.restoreAllMocks();
  document.body.className = "";
  document.body.innerHTML = "";
});

it("closes an open drawer and releases the page when the viewport widens", async () => {
  const container = document.getElementById("root")!;
  const root = createRoot(container);
  await act(async () => {
    root.render(createElement(Shell, { path: "/", children: createElement("p", null, "Content") }));
  });

  const menu = container.querySelector<HTMLButtonElement>(".menu-btn")!;
  await act(async () => {
    menu.click();
  });
  expect(menu.getAttribute("aria-expanded")).toBe("true");
  expect(document.body.classList.contains("drawer-open")).toBe(true);

  wide = true;
  await act(async () => {
    listeners.forEach((listener) => listener());
  });

  expect(menu.getAttribute("aria-expanded")).toBe("false");
  expect(document.body.classList.contains("drawer-open")).toBe(false);

  await act(async () => {
    root.unmount();
  });
});

it("keeps Tab focus inside the open drawer and Escape returns it to the menu", async () => {
  const container = document.getElementById("root")!;
  const root = createRoot(container);
  await act(async () => {
    root.render(createElement(Shell, { path: "/", csrf: "csrf-test", children: createElement("p", null, "Content") }));
  });
  const menu = container.querySelector<HTMLButtonElement>(".menu-btn")!;
  await act(async () => {
    menu.click();
  });

  // Tab from the last focusable (the sign-out button) wraps to the first link.
  const focusables = container.querySelectorAll<HTMLElement>("#sidebar a[href], #sidebar button");
  const first = focusables[0];
  const last = focusables[focusables.length - 1];
  last.focus();
  document.dispatchEvent(new KeyboardEvent("keydown", { key: "Tab", bubbles: true, cancelable: true }));
  expect(document.activeElement).toBe(first);

  // Shift+Tab from the first wraps back to the last.
  first.focus();
  document.dispatchEvent(new KeyboardEvent("keydown", { key: "Tab", shiftKey: true, bubbles: true, cancelable: true }));
  expect(document.activeElement).toBe(last);

  // Escape closes the drawer and returns focus to the menu button.
  await act(async () => {
    document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
  });
  expect(menu.getAttribute("aria-expanded")).toBe("false");
  expect(document.activeElement).toBe(menu);

  await act(async () => {
    root.unmount();
  });
});
