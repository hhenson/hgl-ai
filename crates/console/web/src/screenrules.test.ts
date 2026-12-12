import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { expect, it } from "vitest";
import type { ScreenRulesPage } from "./api";
import { OwnerTimeZone } from "./OwnerTime";
import { ScreenRules } from "./ScreenRules";

const page: ScreenRulesPage = {
  text: "# First-stage controller rules\n\n## Always the main controller, at once\n\n1. A question for the owner.\n\n## Rules\n\n### R1 (shadow, active)\n\n- Does: close\n",
  truncated: false,
  rules: 1,
  at: "20261212T040000Z",
};

function render(data: ScreenRulesPage | undefined) {
  const client = new QueryClient();
  if (data) client.setQueryData(["screen-rules"], data);
  return renderToStaticMarkup(
    createElement(QueryClientProvider, { client },
      createElement(OwnerTimeZone.Provider, { value: "Asia/Dubai" },
        createElement(ScreenRules))),
  );
}

it("shows the generated listing, its rule count and that it is read-only", () => {
  const html = render(page);
  expect(html).toContain("Screen rules");
  expect(html).toContain("1 rule");
  expect(html).toContain("<h1>First-stage controller rules</h1>");
  expect(html).toContain("<h3>R1 (shadow, active)</h3>");
  expect(html).toContain("<li>A question for the owner.</li>");
  expect(html).toContain("the page is read-only");
  expect(html).toContain("<code>hgl-ai screen rule list --markdown</code> prints them");
  expect(html).toContain("hgl-ai#1826");
  expect(html).not.toContain("truncated");
});

it("says when the listing was cut and while it loads", () => {
  expect(render({ ...page, truncated: true, rules: 2 })).toContain("was truncated for display");
  expect(render({ ...page, truncated: true, rules: 2 })).toContain("2 rules");
  expect(render(undefined)).toContain("Loading the screen rules");
});
