// Resolved public link metadata for the fleet's repositories (hgl-ai#839). The console
// never sees `[forge]` or legacy `[github]` settings: the server projects one entry per
// repository, and every link is built under that repository's own owner and web root.

import type { ForgeLink } from "./api";

/** `<repo>` (lower case, as configured) -> its resolved public link metadata. */
export type ForgeLinks = Record<string, ForgeLink>;

/** A URL path segment an owner or repository name may occupy. */
function segment(value: string | undefined): string | null {
  return value && value !== "." && value !== ".." && /^[A-Za-z0-9_.-]+$/.test(value) ? value : null;
}

/** The public HTTPS deployment root without trailing slashes: origin and path only. */
function webRoot(web: string | undefined): string | null {
  if (!web) return null;
  try {
    const url = new URL(web);
    if (url.protocol === "https:" && !url.username && !url.password)
      return url.origin + url.pathname.replace(/\/+$/, "");
  } catch { /* A malformed base links nothing. */ }
  return null;
}

/** One repository's complete root: its deployment root, owner and name. */
function repoRoot(links: ForgeLinks | undefined, repo: string): string | null {
  const name = segment(repo.toLowerCase());
  const meta = name ? links?.[name] : undefined;
  const owner = segment(meta?.owner);
  const root = webRoot(meta?.web_base);
  return name && owner && root ? `${root}/${owner}/${name}` : null;
}

/** Builds a repository's forge links from its resolved public metadata; none while the
 *  repository, owner or a valid web root is not known. */
export function forgeLinks(links: ForgeLinks | undefined) {
  const base = (repo: string) => repoRoot(links, repo);
  return {
    /** An issue, or a pull request: the forge sends an issue link of a pull request on. */
    issue: (repo: string, n: number | string) => (base(repo) ? `${base(repo)}/issues/${n}` : null),
    /** Pull requests share the issue route: GitHub and Forgejo both redirect it to their
     *  own pull route, which differs (`/pull/N` and `/pulls/N`). */
    pull: (repo: string, n: number | string) => (base(repo) ? `${base(repo)}/issues/${n}` : null),
    commit: (repo: string, sha: string) => (base(repo) && sha ? `${base(repo)}/commit/${sha}` : null),
  };
}

/** The distinct complete repository roots of the metadata, for owner Markdown's link
 *  check. A link must be one of these or below it, never a sibling on the same origin. */
export function forgeRepoRoots(links: ForgeLinks | undefined): string[] {
  const roots = Object.entries(links ?? {}).flatMap(([repo, meta]) => {
    const root = webRoot(meta.web_base);
    const owner = segment(meta.owner);
    const name = segment(repo.toLowerCase());
    return root && owner && name ? [`${root}/${owner}/${name}`] : [];
  });
  return [...new Set(roots)];
}

/** Whether every path segment keeps its boundary after percent-decoding. A proxy that
 *  unescapes separators before normalizing must not move a link outside its configured
 *  root; ordinary escaped text such as a space or a unicode letter stays linkable. */
function stablePath(pathname: string): boolean {
  for (const raw of pathname.split("/")) {
    let decoded: string;
    try {
      decoded = decodeURIComponent(raw);
    } catch {
      return false; // A malformed escape can be read differently elsewhere.
    }
    if (decoded === "." || decoded === ".." || decoded.includes("/") || decoded.includes("\\")) return false;
  }
  return true;
}

/** `value` when it is an HTTPS URL at or below one of `roots`; else no href. */
export function forgeUrl(value: string, roots: readonly string[]): string | undefined {
  try {
    const url = new URL(value);
    if (url.protocol !== "https:" || url.username || url.password || !stablePath(url.pathname)) return undefined;
    for (const root of roots) {
      const base = new URL(root);
      if (url.origin !== base.origin) continue;
      const path = base.pathname.replace(/\/+$/, "");
      if (path && (url.pathname === path || url.pathname.startsWith(`${path}/`))) return url.href;
    }
  } catch { /* Relative and malformed destinations have no href. */ }
  return undefined;
}
