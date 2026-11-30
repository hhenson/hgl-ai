import { useQuery } from "@tanstack/react-query";
import Markdown, { type Components } from "react-markdown";
import remarkGfm from "remark-gfm";
import { getReports } from "./api";
import { utcStamp, when } from "./parse";

const elements = ["h1", "h2", "h3", "h4", "h5", "h6", "p", "br", "ul", "ol", "li",
  "strong", "em", "code", "pre", "a", "table", "thead", "tbody", "tr", "th", "td", "input"];

// GFM alignment otherwise becomes inline style, which the console CSP forbids.
const cells: Components = {
  th: ({ children }) => <th>{children}</th>,
  td: ({ children }) => <td>{children}</td>,
};

function githubUrl(value: string): string | undefined {
  try {
    const url = new URL(value);
    if (url.origin === "https://github.com" && url.protocol === "https:" && !url.username && !url.password) return url.href;
  } catch { /* Relative and malformed destinations have no href. */ }
  return undefined;
}

export function StatusReports({ timezone }: { timezone: string }) {
  const reports = useQuery({ queryKey: ["reports"], queryFn: getReports, refetchInterval: 60_000 });
  if (reports.isError) return <p role="alert">Could not read the status reports.</p>;
  if (!reports.data) return <p role="status">Loading status reports…</p>;
  if (!reports.data.length) return <p>No status report in the last 30 days.</p>;
  return reports.data.map(({ seq, sender, at, body }) => {
    const stamp = at ?? "";
    const utc = utcStamp(stamp);
    return (
      <article key={seq} id={`status-${seq}`} className="report">
        <h2>{utc ? <time dateTime={utc} title={utc}>{when(stamp, timezone)}</time> : "Unknown time"} from {sender}</h2>
        <Markdown remarkPlugins={[remarkGfm]} allowedElements={elements} components={cells} unwrapDisallowed urlTransform={githubUrl}>
          {body}
        </Markdown>
      </article>
    );
  });
}
