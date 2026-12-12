import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { expect, it } from "vitest";
import { routeInfo, Shell } from "./Shell";

function shell(path: string, openCount: number | null = 3) {
  return renderToStaticMarkup(
    createElement(Shell, {
      path,
      user: "This Dude",
      csrf: "csrf-test",
      openCount,
      children: createElement("p", null, "Content"),
    }),
  );
}

it("gives every page the shell landmarks, the skip link and the account", () => {
  const html = shell("/questions");
  expect(html).toContain('<a class="skip" href="#main">Skip to content</a>');
  expect(html).toContain('<nav aria-label="Main"');
  expect(html).toContain('<nav class="breadcrumb" aria-label="Breadcrumb"');
  expect(html).toContain('<aside id="sidebar"');
  expect(html).toContain('<main id="main" class="page" tabindex="-1">');
  expect(html).toContain("This Dude");
  expect(html).toContain('action="/auth/signout"');
  expect(html).toContain('name="csrf" value="csrf-test"');
  expect(html).toContain('aria-controls="sidebar"');
  expect(html).toContain('aria-expanded="false"');
  expect(html).toContain('aria-label="Theme"');
  for (const href of ['href="/"', 'href="/status"', 'href="/questions"', 'href="/conversations"', 'href="/decisions"', 'href="/runbook"', 'href="/screen-rules"', 'href="/schedules"', 'href="/telemetry"']) {
    expect(html).toContain(href);
  }
});

it("marks the current page and shows the open-question count", () => {
  const html = shell("/questions");
  expect(html).toContain('aria-current="page"');
  expect(html).toContain('aria-label="3 open"');
  expect(html).toContain(">3</span>");
  const thread = shell("/t/q-0123abcd", null);
  expect(thread).toContain('class="nav-link" aria-current="page" href="/conversations"');
  expect(thread).not.toContain('aria-label="3 open"');
});

it("names the breadcrumb section and page", () => {
  expect(routeInfo("/")).toEqual({ section: "Overview", title: "Overview" });
  expect(routeInfo("/status")).toEqual({ section: "Owner", title: "Status" });
  expect(routeInfo("/decisions")).toEqual({ section: "Operations", title: "Controller log" });
  expect(routeInfo("/runbook")).toEqual({ section: "Operations", title: "Runbook" });
  expect(routeInfo("/screen-rules")).toEqual({ section: "Operations", title: "Screen rules" });
  expect(routeInfo("/schedules")).toEqual({ section: "Operations", title: "Schedules" });
  expect(routeInfo("/telemetry")).toEqual({ section: "Operations", title: "Telemetry" });
  expect(routeInfo("/t/c-0123abcd")).toEqual({ section: "Owner", title: "Thread" });
  expect(routeInfo("/nope")).toEqual({ section: "Console", title: "Not found" });
});
