import { expect, it } from "vitest";
import type { ForgeLinks } from "./forge";
import { forgeLinks, forgeRoots, forgeUrl } from "./forge";

const links: ForgeLinks = {
  widgets: { owner: "acme", web_base: "https://forge.example/root" },
  gadgets: { owner: "beta", web_base: "https://public.example/base/" },
};

it("builds each repository's links from its own resolved owner and web root", () => {
  const gh = forgeLinks(links);
  expect(gh.issue("widgets", 7)).toBe("https://forge.example/root/acme/widgets/issues/7");
  expect(gh.pull("widgets", 7)).toBe("https://forge.example/root/acme/widgets/pull/7");
  expect(gh.commit("widgets", "0123abcd")).toBe("https://forge.example/root/acme/widgets/commit/0123abcd");
  // Another provider, owner and path prefix: the entry decides, not the page.
  expect(gh.issue("gadgets", 9)).toBe("https://public.example/base/beta/gadgets/issues/9");
  // Repository names are case-insensitive, as the issue tokens may be.
  expect(gh.issue("Widgets", 7)).toBe("https://forge.example/root/acme/widgets/issues/7");
});

it("links nothing without an entry, an owner or a valid web root", () => {
  expect(forgeLinks(undefined).issue("widgets", 7)).toBeNull();
  expect(forgeLinks({}).issue("widgets", 7)).toBeNull();
  expect(forgeLinks({ widgets: { owner: "", web_base: "https://forge.example" } }).issue("widgets", 7)).toBeNull();
  expect(forgeLinks({ widgets: { owner: "acme", web_base: "" } }).issue("widgets", 7)).toBeNull();
  expect(forgeLinks({ widgets: { owner: "acme", web_base: "javascript:alert(1)" } }).issue("widgets", 7)).toBeNull();
  expect(forgeLinks({ widgets: { owner: "acme", web_base: "https://user@forge.example" } }).issue("widgets", 7)).toBeNull();
});

it("allows owner Markdown links only under a configured root", () => {
  const roots = forgeRoots(links);
  expect(roots.sort()).toEqual(["https://forge.example/root", "https://public.example/base"].sort());
  for (const ok of [
    "https://forge.example/root/acme/widgets/pull/7",
    "https://forge.example/root",
    "https://public.example/base/beta/gadgets/issues/9#note",
  ]) expect(forgeUrl(ok, roots)).toBe(new URL(ok).href);
  for (const bad of [
    "https://forge.example/other",
    "https://forge.example/rootbound",
    "http://forge.example/root/x",
    "https://forge.example.invalid/root/x",
    "https://forge.example@elsewhere.invalid/root/x",
    "https://public.example/other",
    "/root/x",
    "javascript:alert(1)",
  ]) expect(forgeUrl(bad, roots)).toBeUndefined();
  expect(forgeUrl("https://forge.example/root/x", [])).toBeUndefined();
});
