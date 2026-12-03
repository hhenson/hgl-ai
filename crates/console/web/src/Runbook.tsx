// The controller's runbook and fleet policy (hgl-ai#721, #728 phase 2). Read-only: the
// current revision, then the revision history with a diff of each change. Edits go
// through PRs on the runbook's source; `hgl-ai runbook publish` writes the document.

import { useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { getRunbook, getRunbookRevision, type RunbookDoc, type RunbookMeta } from "./api";
import { Link } from "./navigation";
import { Stamp } from "./OwnerTime";
import { span } from "./parse";
import { OwnerMarkdown } from "./StatusReports";
import { Badge, PageHeader } from "./ui";
import { counts, diffLines, hunks } from "./textdiff";

function cadence(secs: number): string {
  return span(Math.max(1, Math.round(secs / 60)));
}

function Current({ doc }: { doc: RunbookDoc }) {
  return (
    <section className="card" aria-labelledby="runbook-current">
      <div className="card-heading">
        <h2 id="runbook-current">Current runbook</h2>
        <Badge tone="accent">Revision {doc.revision}</Badge>
      </div>
      <p className="meta runbook-meta">
        {doc.author} · <Stamp at={doc.date} /> · <code>{doc.source}</code>
      </p>
      <p className="runbook-reason">{doc.reason}</p>
      {doc.status_post_secs ? (
        <p className="meta">Status cadence: every {cadence(doc.status_post_secs)}.</p>
      ) : null}
      {doc.truncated ? <p role="status" className="banner">The document is too long and was truncated for display.</p> : null}
      <div className="report runbook-text">
        <OwnerMarkdown>{doc.text}</OwnerMarkdown>
      </div>
    </section>
  );
}

/** One revision's change from the one before it, fetched only when expanded. */
function RevisionDiff({ meta }: { meta: RunbookMeta }) {
  const revision = useQuery({
    queryKey: ["runbook", meta.revision],
    queryFn: () => getRunbookRevision(meta.revision),
    retry: false,
  });
  const previous = useQuery({
    queryKey: ["runbook", meta.revision - 1],
    queryFn: () => getRunbookRevision(meta.revision - 1),
    enabled: meta.revision > 1,
    retry: false,
  });
  if (revision.isError) return <p role="alert">Could not read revision {meta.revision}.</p>;
  if (!revision.data) return <p className="status">Loading revision {meta.revision}…</p>;
  const full = <div className="report"><OwnerMarkdown>{revision.data.text}</OwnerMarkdown></div>;
  if (meta.revision === 1) {
    return <><p className="meta">Initial revision.</p>{full}</>;
  }
  if (previous.isError) {
    return <><p className="meta">Revision {meta.revision - 1} is not kept; showing this revision.</p>{full}</>;
  }
  if (!previous.data) return <p className="status">Loading revision {meta.revision - 1}…</p>;

  const lines = diffLines(previous.data.text, revision.data.text);
  if (!lines) return <><p className="meta">These revisions are too large to diff.</p>{full}</>;
  const parts = hunks(lines);
  const { added, removed } = counts(lines);
  return (
    <>
      <p className="meta">{added} added, {removed} removed since revision {meta.revision - 1}.</p>
      {parts.length === 0 ? <p className="empty">No textual change.</p> : (
        <div className="diff" role="group" aria-label={`Changes since revision ${meta.revision - 1}`}>
          {parts.map((part, i) => (
            <div className="diff-hunk" key={i}>
              {part.map((line, j) => (
                <div key={j} className={`diff-line diff-${line.kind}`}>
                  <span className="diff-mark">{line.kind === "add" ? "+" : line.kind === "del" ? "-" : " "}</span>{" "}
                  {line.text || " "}
                </div>
              ))}
            </div>
          ))}
        </div>
      )}
    </>
  );
}

function Revision({ meta }: { meta: RunbookMeta }) {
  const [open, setOpen] = useState(false);
  return (
    <li className="revision" id={`r${meta.revision}`}>
      <details onToggle={(event) => setOpen(event.currentTarget.open)}>
        <summary>
          <span className="revision-title">r{meta.revision} · {meta.reason}</span>
          <span className="meta">{meta.author} · <Stamp at={meta.date} /></span>
        </summary>
        {open ? <RevisionDiff meta={meta} /> : null}
      </details>
    </li>
  );
}

export function Runbook() {
  const query = useQuery({ queryKey: ["runbook"], queryFn: getRunbook, refetchInterval: 60_000 });
  const data = query.data;
  return (
    <>
      <PageHeader
        title="Runbook"
        subtitle="The controller's current runbook and fleet policy, and every revision it ran under. Read-only."
        actions={data?.current ? <Badge tone="accent">Revision {data.current.revision}</Badge> : undefined}
      />
      {query.isError ? <p role="alert">Could not read the controller's runbook.</p> : null}
      {!data && !query.isError ? <p role="status">Loading the runbook…</p> : null}
      {data?.error ? <p role="alert">{data.error}</p> : null}
      {data?.current ? <Current doc={data.current} /> : null}
      {data && !data.current && !data.error && !data.history.length ? (
        <section className="card">
          <p className="empty">No runbook has been published yet. The lander publishes one with <code>hgl-ai runbook publish</code>.</p>
        </section>
      ) : null}
      {data?.history.length ? (
        <section className="card" aria-labelledby="runbook-history">
          <div className="card-heading">
            <h2 id="runbook-history">Revision history</h2>
            <span className="meta">newest first</span>
          </div>
          <ol className="revision-list">
            {data.history.map((meta) => <Revision key={meta.revision} meta={meta} />)}
          </ol>
          <p className="meta">Edits go through a pull request on the runbook's source; the page is read-only.</p>
        </section>
      ) : null}
      {data && !data.history.length && data.current ? (
        <p className="meta">No earlier revision is kept yet. See <Link href="/decisions">the controller log</Link> for the judgements it records.</p>
      ) : null}
    </>
  );
}
