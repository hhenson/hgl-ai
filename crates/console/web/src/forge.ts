// Resolved public link metadata for the fleet's repositories (hgl-ai#839). The console
// never sees `[forge]` or legacy `[github]` settings: the server projects one entry per
// repository, and every link is built under that repository's own owner and web root.

import type { ForgeLink } from "./api";

/** `<repo>` (lower case, as configured) -> its resolved public link metadata. */
export type ForgeLinks = Record<string, ForgeLink>;

/** The web root without trailing slashes; null when absent, not http(s), or with credentials. */
function webRoot(web: string | undefined): string | null {
  if (!web) return null;
  try {
    const url = new URL(web);
    if ((url.protocol === "https:" || url.protocol === "http:") && !url.username && !url.password)
      return url.origin + url.pathname.replace(/\/+$/, "");
  } catch { /* A malformed base links nothing. */ }
  return null;
}

/** Builds a repository's forge links from its resolved public metadata; none while the
 *  repository, owner or a valid web root is not known. */
export function forgeLinks(links: ForgeLinks | undefined) {
  const base = (repo: string) => {
    const name = repo.toLowerCase();
    const meta = links?.[name];
    const root = webRoot(meta?.web_base);
    return meta && meta.owner && name && root ? `${root}/${meta.owner}/${name}` : null;
  };
  return {
    /** An issue, or a pull request: the forge sends an issue link of a pull request on. */
    issue: (repo: string, n: number | string) => (base(repo) ? `${base(repo)}/issues/${n}` : null),
    pull: (repo: string, n: number | string) => (base(repo) ? `${base(repo)}/pull/${n}` : null),
    commit: (repo: string, sha: string) => (base(repo) && sha ? `${base(repo)}/commit/${sha}` : null),
  };
}

/** The distinct valid web roots of the metadata, for owner Markdown's link check. */
export function forgeRoots(links: ForgeLinks | undefined): string[] {
  const roots = Object.values(links ?? {}).map((l) => webRoot(l.web_base));
  return [...new Set(roots.filter((r): r is string => r !== null))];
}

/** `value` when it is an http(s) URL under one of `roots`; else no href. */
export function forgeUrl(value: string, roots: readonly string[]): string | undefined {
  try {
    const url = new URL(value);
    if (url.username || url.password) return undefined;
    for (const root of roots) {
      const base = new URL(root);
      if (url.protocol !== base.protocol || url.origin !== base.origin) continue;
      const path = base.pathname.replace(/\/+$/, "");
      if (!path || url.pathname === path || url.pathname.startsWith(`${path}/`)) return url.href;
    }
  } catch { /* Relative and malformed destinations have no href. */ }
  return undefined;
}
