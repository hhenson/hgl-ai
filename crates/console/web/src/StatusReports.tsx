import { useQuery } from "@tanstack/react-query";
import { createContext, useContext, useEffect } from "react";
import Markdown, { type Components } from "react-markdown";
import remarkGfm from "remark-gfm";
import { getReports } from "./api";
import { forgeRepoRoots, forgeUrl, type ForgeLinks } from "./forge";
import { Stamp } from "./OwnerTime";

const elements = ["h1", "h2", "h3", "h4", "h5", "h6", "p", "br", "ul", "ol", "li",
  "strong", "em", "code", "pre", "a", "table", "thead", "tbody", "tr", "th", "td", "input"];

// GFM alignment otherwise becomes inline style, which the console CSP forbids.
const cells: Components = {
  th: ({ children }) => <th>{children}</th>,
  td: ({ children }) => <td>{children}</td>,
};

/** Resolved public per-repository link metadata: owner text links only under its roots. */
export const ForgeLinksContext = createContext<ForgeLinks | undefined>(undefined);

export function OwnerMarkdown({ children }: { children: string }) {
  const roots = forgeRepoRoots(useContext(ForgeLinksContext));
  return (
    <Markdown
      remarkPlugins={[remarkGfm]}
      allowedElements={elements}
      components={cells}
      unwrapDisallowed
      urlTransform={(value) => forgeUrl(value, roots)}
    >
      {children}
    </Markdown>
  );
}

export function StatusReports() {
  const reports = useQuery({ queryKey: ["reports"], queryFn: getReports, refetchInterval: 60_000 });
  useEffect(() => {
    const id = window.location.hash.slice(1);
    if (reports.data && /^status-\d+$/.test(id)) document.getElementById(id)?.scrollIntoView();
  }, [reports.data]);
  if (reports.isError) return <p role="alert">Could not read the status reports.</p>;
  if (!reports.data) return <p role="status">Loading status reports…</p>;
  if (!reports.data.length) return <p>No status report in the last 30 days.</p>;
  return reports.data.map(({ seq, sender, at, body }) => (
    <article key={seq} id={`status-${seq}`} className="report">
      <h2>{at ? <Stamp at={at} /> : "Unknown time"} from {sender}</h2>
      <OwnerMarkdown>{body}</OwnerMarkdown>
    </article>
  ));
}
