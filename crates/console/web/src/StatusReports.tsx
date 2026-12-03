import { useQuery } from "@tanstack/react-query";
import { createContext, useContext, useEffect } from "react";
import Markdown, { type Components } from "react-markdown";
import remarkGfm from "remark-gfm";
import { getReports } from "./api";
import { Stamp } from "./OwnerTime";

const elements = ["h1", "h2", "h3", "h4", "h5", "h6", "p", "br", "ul", "ol", "li",
  "strong", "em", "code", "pre", "a", "table", "thead", "tbody", "tr", "th", "td", "input"];

// GFM alignment otherwise becomes inline style, which the console CSP forbids.
const cells: Components = {
  th: ({ children }) => <th>{children}</th>,
  td: ({ children }) => <td>{children}</td>,
};

/** `[github] web_url`: owner text links only to the configured forge. */
export const ForgeWeb = createContext<string | undefined>(undefined);

function forgeRoot(web: string | undefined): URL | null {
  if (!web) return null;
  try {
    const url = new URL(web);
    if ((url.protocol === "https:" || url.protocol === "http:") && !url.username && !url.password) return url;
  } catch { /* A malformed base allows no link. */ }
  return null;
}

/** `value` when it is an http(s) URL under the forge's root, else no href. */
function forgeUrl(value: string, root: URL | null): string | undefined {
  if (!root) return undefined;
  try {
    const url = new URL(value);
    if (url.protocol !== root.protocol || url.origin !== root.origin || url.username || url.password) return undefined;
    const base = root.pathname.replace(/\/+$/, "");
    if (base && url.pathname !== base && !url.pathname.startsWith(`${base}/`)) return undefined;
    return url.href;
  } catch { /* Relative and malformed destinations have no href. */ }
  return undefined;
}

export function OwnerMarkdown({ children }: { children: string }) {
  const root = forgeRoot(useContext(ForgeWeb));
  return (
    <Markdown
      remarkPlugins={[remarkGfm]}
      allowedElements={elements}
      components={cells}
      unwrapDisallowed
      urlTransform={(value) => forgeUrl(value, root)}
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
