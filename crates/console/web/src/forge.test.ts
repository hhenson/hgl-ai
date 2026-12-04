import { expect, it } from "vitest";
import type { ForgeLinks } from "./forge";
import { forgeLinks, forgeRepoRoots, forgeUrl } from "./forge";

const links: ForgeLinks = {
  widgets: { owner: "acme", web_base: "https://forge.example/root" },
  // A same-origin sibling with another owner: only configured repositories link.
  sprockets: { owner: "other", web_base: "https://forge.example/root/" },
  gadgets: { owner: "beta", web_base: "https://public.example/base" },
};

it("builds each repository's links from its own resolved owner and web root", () => {
  const gh = forgeLinks(links);
  expect(gh.issue("widgets", 7)).toBe("https://forge.example/root/acme/widgets/issues/7");
  expect(gh.pull("widgets", 7)).toBe("https://forge.example/root/acme/widgets/issues/7");
  expect(gh.commit("widgets", "0123abcd")).toBe("https://forge.example/root/acme/widgets/commit/0123abcd");
  // Another provider, owner and path prefix: the entry decides, not the page.
  expect(gh.issue("gadgets", 9)).toBe("https://public.example/base/beta/gadgets/issues/9");
  expect(gh.pull("sprockets", 3)).toBe("https://forge.example/root/other/sprockets/issues/3");
  // Repository names are case-insensitive, as the issue tokens may be.
  expect(gh.issue("Widgets", 7)).toBe("https://forge.example/root/acme/widgets/issues/7");
});

it("links nothing without an entry, an owner or a valid HTTPS web root", () => {
  expect(forgeLinks(undefined).issue("widgets", 7)).toBeNull();
  expect(forgeLinks({}).issue("widgets", 7)).toBeNull();
  expect(forgeLinks({ widgets: { owner: "", web_base: "https://forge.example" } }).issue("widgets", 7)).toBeNull();
  expect(forgeLinks({ widgets: { owner: "acme", web_base: "" } }).issue("widgets", 7)).toBeNull();
  expect(forgeLinks({ widgets: { owner: "acme", web_base: "http://forge.example" } }).issue("widgets", 7)).toBeNull();
  expect(forgeLinks({ widgets: { owner: "acme", web_base: "javascript:alert(1)" } }).issue("widgets", 7)).toBeNull();
  expect(forgeLinks({ widgets: { owner: "acme", web_base: "https://user@forge.example" } }).issue("widgets", 7)).toBeNull();
  expect(forgeLinks({ widgets: { owner: "..", web_base: "https://forge.example" } }).issue("widgets", 7)).toBeNull();
  expect(forgeLinks({ widgets: { owner: "acme/other", web_base: "https://forge.example" } }).issue("widgets", 7)).toBeNull();
});

it("allows owner Markdown links only at or below a complete repository root", () => {
  const roots = forgeRepoRoots(links);
  expect(roots.sort()).toEqual([
    "https://forge.example/root/acme/widgets",
    "https://forge.example/root/other/sprockets",
    "https://public.example/base/beta/gadgets",
  ].sort());
  for (const ok of [
    "https://forge.example/root/acme/widgets",
    "https://forge.example/root/acme/widgets/pull/7",
    "https://forge.example/root/other/sprockets/issues/3#note",
    "https://public.example/base/beta/gadgets/issues/9",
    // Ordinary escaped text stays linkable.
    "https://forge.example/root/acme/widgets/branch%20name",
    "https://forge.example/root/acme/widgets/caf%C3%A9",
  ]) expect(forgeUrl(ok, roots)).toBe(new URL(ok).href);
  for (const bad of [
    "https://forge.example/root",
    "https://forge.example/root/acme",
    "https://forge.example/root/acme/widgets-evil/issues/1",
    "https://forge.example/root/acme/other/issues/1",
    "https://forge.example/root/other/unknown/issues/1",
    "https://forge.example/other",
    "http://forge.example/root/acme/widgets/pull/7",
    "https://forge.example.invalid/root/acme/widgets/pull/7",
    "https://user@forge.example/root/acme/widgets/pull/7",
    "https://public.example/other",
    "/root/acme/widgets/pull/7",
    "javascript:alert(1)",
    // Decoding must not change a segment boundary or normalize a dot segment.
    "https://forge.example/root/acme/widgets/%2e%2e/other/issues/1",
    "https://forge.example/root/acme/widgets/%2E%2E/other/issues/1",
    "https://forge.example/root/acme/widgets/.%2e/other/issues/1",
    "https://forge.example/root/acme/widgets/a%2Fb",
    "https://forge.example/root/acme/widgets/a%5Cb",
    "https://forge.example/root/acme/widgets/bad%zz",
  ]) expect(forgeUrl(bad, roots)).toBeUndefined();
  expect(forgeUrl("https://forge.example/root/acme/widgets/pull/7", [])).toBeUndefined();
});
