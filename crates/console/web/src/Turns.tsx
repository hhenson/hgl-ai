// Agent activity (hgl-ai#728): completed controller, architect and triage turns from
// `HGL_TURNS`, newest first, filtered by seat, outcome, task and text; one turn's
// trigger, actions, summary, thinking summary and runbook revision on its own page.
// Thinking is the runtime's own text, shown as plain text in a collapsed panel; a
// runtime that exposes none says so.

import type { ReactNode } from "react";
import { useQuery } from "@tanstack/react-query";
import {
  getTurn,
  getTurns,
  type Session,
  type TurnAction,
  type TurnRecord,
  type TurnTrigger,
} from "./api";
import { LiveList } from "./newentries";
import { Link, navigate } from "./navigation";
import { Stamp } from "./OwnerTime";
import { forgeLinks } from "./forge";
import { Badge, PageHeader, type BadgeTone } from "./ui";

const PAGE = 50;
const WINDOWS = [
  { value: "24h", label: "24 h" },
  { value: "7d", label: "7 d" },
  { value: "14d", label: "14 d" },
] as const;
type Window = (typeof WINDOWS)[number]["value"];

function windowValue(value: string | null): Window {
  return WINDOWS.some((w) => w.value === value) ? (value as Window) : "24h";
}

/** `search` with `changes` applied; an empty value removes the parameter. */
function withParams(search: string, changes: Record<string, string | number | null>): string {
  const params = new URLSearchParams(search);
  for (const [key, value] of Object.entries(changes)) {
    if (value === null || value === "") params.delete(key);
    else params.set(key, String(value));
  }
  const next = params.toString();
  return next ? `?${next}` : "";
}

function pageParam(value: string | null): number {
  const n = Number(value ?? 0);
  return Number.isSafeInteger(n) && n > 0 ? n : 0;
}

/** A turn's wall time: seconds under a minute, then minutes and hours. */
export function turnDuration(ms: number): string {
  const s = Math.max(0, Math.round(ms / 1000));
  if (s < 60) return `${s}s`;
  const m = Math.floor(s / 60);
  if (m < 60) return s % 60 ? `${m}m${String(s % 60).padStart(2, "0")}s` : `${m}m`;
  const h = Math.floor(m / 60);
  return m % 60 ? `${h}h${String(m % 60).padStart(2, "0")}m` : `${h}h`;
}

function outcomeTone(outcome: string): BadgeTone {
  switch (outcome) {
    case "clean":
      return "ok";
    case "quota":
    case "failed":
    case "cannot-start":
      return "p1";
    case "blocked":
    case "prep-failed":
      return "p2";
    default:
      return "neutral";
  }
}

export function targetText(r: Pick<TurnRecord, "target">): string {
  return r.target.kind === "inbox" ? "inbox" : `${r.target.repo}#${r.target.issue}`;
}

function RepoIssue({ repo, issue, session }: { repo: string; issue: number; session?: Session }) {
  const label = `${repo}#${issue}`;
  const href = issue ? forgeLinks(session?.forge_links).issue(repo, issue) : null;
  if (!href) return <span className="turn-issue">{label}</span>;
  return (
    <a className="turn-issue" href={href}>
      {label} <span aria-hidden="true">↗</span>
    </a>
  );
}

function Target({ record, session }: { record: TurnRecord; session?: Session }) {
  if (record.target.kind === "inbox") return <span className="turn-issue">inbox</span>;
  return <RepoIssue repo={record.target.repo} issue={record.target.issue} session={session} />;
}

function modelLine(r: TurnRecord): string {
  const effort = r.effort ? ` · ${r.effort}` : "";
  return `${r.runtime} · ${r.model}${effort}`;
}

function hasThinking(r: TurnRecord): boolean {
  // A summary cut at the capture bound can hold no text; it is still a summary.
  return r.thinking !== undefined && r.thinking.kind !== "none";
}

function Row({ record, session }: { record: TurnRecord; session?: Session }) {
  return (
    <li className="turn-row">
      <p className="turn-meta">
        <span className="turn-time"><Stamp at={record.started_at} /></span>
        <Badge tone="accent">{record.seat}</Badge>
        <span className="meta">{record.role} · {modelLine(record)}</span>
        <Badge tone={outcomeTone(record.outcome)}>{record.outcome}</Badge>
        {hasThinking(record) ? <Badge>thinking</Badge> : null}
        <Target record={record} session={session} />
        <span className="meta turn-duration">{turnDuration(record.duration_ms)}</span>
      </p>
      <p className="turn-summary">
        <Link href={`/turns/${encodeURIComponent(record.id)}`}>
          {record.summary ?? record.error ?? "No summary."}
        </Link>
      </p>
      <p className="meta">
        {record.trigger.length} trigger{record.trigger.length === 1 ? "" : "s"} ·{" "}
        {record.actions.length} action{record.actions.length === 1 ? "" : "s"}
        {record.files_changed ? ` · ${record.files_changed} file${record.files_changed === 1 ? "" : "s"}` : ""}
      </p>
    </li>
  );
}

export function Turns({ search, session }: { search: string; session?: Session }) {
  const params = new URLSearchParams(search);
  const window = windowValue(params.get("window"));
  const page = pageParam(params.get("page"));
  const filters = {
    seat: params.get("seat") ?? "",
    outcome: params.get("outcome") ?? "",
    task: params.get("task") ?? "",
    q: params.get("q") ?? "",
  };
  const query = useQuery({
    queryKey: ["turns", window, page, filters.seat, filters.outcome, filters.task, filters.q],
    queryFn: () => getTurns({ ...filters, window, page, limit: PAGE }),
    refetchInterval: 15_000,
    placeholderData: (previous) => previous,
  });
  const data = query.data;
  const shown = data ? Math.min(data.total, (data.page + 1) * data.limit) : 0;
  const first = data && data.total ? data.page * data.limit + 1 : 0;

  return (
    <>
      <PageHeader
        title="Agent activity"
        subtitle="Completed controller, architect and triage turns: what woke them, what they did, and what they said at the end."
        actions={data ? <span className="meta">{data.total} turns</span> : undefined}
      />
      <section className="card" aria-label="Turn filters">
        <nav className="segmented" aria-label="Window">
          {WINDOWS.map((w) => (
            <Link
              key={w.value}
              className={w.value === window ? "seg current" : "seg"}
              href={`/turns${withParams(search, { window: w.value === "24h" ? null : w.value, page: null })}`}
              aria-current={w.value === window ? "page" : undefined}
            >
              {w.label}
            </Link>
          ))}
        </nav>
        <form
          key={search}
          className="owner-form filters"
          onSubmit={(event) => {
            event.preventDefault();
            const fields = Object.fromEntries(
              Array.from(new FormData(event.currentTarget), ([name, value]) => [name, String(value)]),
            );
            navigate(
              `/turns${withParams(search, {
                window: window === "24h" ? null : window,
                seat: fields.seat ?? "",
                outcome: fields.outcome ?? "",
                task: fields.task ?? "",
                q: fields.q ?? "",
                page: null,
              })}`,
            );
          }}
        >
          <label>Seat<input name="seat" defaultValue={filters.seat} placeholder="controller" /></label>
          <label>
            Outcome
            <select name="outcome" defaultValue={filters.outcome}>
              <option value="">Any</option>
              {["clean", "quota", "failed", "blocked", "prep-failed", "cannot-start", "stopped", "shutdown"].map((o) => (
                <option key={o} value={o}>{o}</option>
              ))}
            </select>
          </label>
          <label>Task<input name="task" defaultValue={filters.task} placeholder="repo#number" /></label>
          <label>Text<input name="q" defaultValue={filters.q} /></label>
          <button className="btn" type="submit">Filter</button>
          {filters.seat || filters.outcome || filters.task || filters.q ? (
            <Link className="btn-quiet" href={`/turns${window === "24h" ? "" : `?window=${window}`}`}>Clear</Link>
          ) : null}
        </form>
      </section>

      <section className="card" aria-label="Turns">
        {query.isError ? <p role="alert">Could not read the turn records.</p> : null}
        {!data && !query.isError ? <p role="status">Loading turns…</p> : null}
        {data && !data.total ? <p className="empty">No turn matches these filters.</p> : null}
        {data && data.total ? (
          <LiveList
            key={`${window}|${page}|${filters.seat}|${filters.outcome}|${filters.task}|${filters.q}`}
            entries={data.entries}
            enabled={page === 0}
          >
            {(shown) => (
              <ol className="turn-list">
                {shown.map((record) => (
                  <Row key={record.id} record={record} session={session} />
                ))}
              </ol>
            )}
          </LiveList>
        ) : null}
        {data && data.truncated ? (
          <p role="status" className="banner">
            Only the newest {data.scan_limit} records in this window were scanned; older
            matches may be missing. Narrow the window.
          </p>
        ) : null}
        {data && data.total > data.limit ? (
          <nav className="pager" aria-label="Turn pages">
            {data.page > 0 ? (
              <Link href={`/turns${withParams(search, { page: data.page - 1 || null })}`}>Newer</Link>
            ) : <span />}
            <span className="meta">{first}–{shown} of {data.total}</span>
            {data.page + 1 < data.pages ? (
              <Link href={`/turns${withParams(search, { page: data.page + 1 })}`}>Older</Link>
            ) : <span />}
          </nav>
        ) : null}
      </section>
    </>
  );
}

function TriggerRow({ trigger, session }: { trigger: TurnTrigger; session?: Session }) {
  return (
    <li className="turn-event">
      <p className="turn-event-meta">
        <Stamp at={trigger.at} />
        <Badge>{trigger.kind}</Badge>
        <span className="meta">seq {trigger.seq} · {trigger.from} → {trigger.to}</span>
        {trigger.repo && trigger.issue ? (
          <RepoIssue repo={trigger.repo} issue={trigger.issue} session={session} />
        ) : null}
      </p>
      <p className="turn-event-body">{trigger.preview}</p>
    </li>
  );
}

function actionText(action: TurnAction, session?: Session): ReactNode {
  switch (action.kind) {
    case "note":
      return (
        <>
          note <strong>{action.note_kind}</strong> → {action.to}
          {action.repo && action.issue ? <> · <RepoIssue repo={action.repo} issue={action.issue} session={session} /></> : null}
        </>
      );
    case "github":
      return (
        <>
          GitHub <strong>{action.op}</strong>
          {action.repo && action.issue ? <> · <RepoIssue repo={action.repo} issue={action.issue} session={session} /></> : null}
        </>
      );
    case "command":
      return (
        <>
          <code className="turn-argv">{action.argv}</code>
          {action.exit !== undefined ? (
            <Badge tone={action.exit === 0 ? "ok" : "p1"}>exit {action.exit}</Badge>
          ) : null}
        </>
      );
    case "decision":
      return <>decision: {action.text}</>;
    case "status":
      return <>status report posted</>;
  }
}

function ActionRow({ action, session }: { action: TurnAction; session?: Session }) {
  return (
    <li className={`turn-event turn-action-${action.kind}`}>
      <p className="turn-event-meta">
        <Stamp at={action.at} />
        <Badge>{action.kind}</Badge>
      </p>
      <p className="turn-event-body">{actionText(action, session)}</p>
    </li>
  );
}

/** The record's byte count, as the design's "1.8 KB" provenance. */
export function thinkingSize(text: string): string {
  const bytes = new TextEncoder().encode(text).length;
  return bytes < 1024 ? `${bytes} B` : `${(bytes / 1024).toFixed(1)} KB`;
}

function Thinking({ record }: { record: TurnRecord }) {
  const t = record.thinking;
  return (
    <section className="card" aria-labelledby="turn-thinking">
      <div className="card-heading"><h2 id="turn-thinking">Thinking</h2></div>
      {t && t.kind !== "none" ? (
        <details className="turn-thinking">
          <summary>
            <span className="turn-thinking-title">Thinking summary</span>
            <span className="meta">
              {t.kind === "full" ? "runtime-provided thinking" : "runtime-provided summary"}
              {t.text ? ` · ${thinkingSize(t.text)}` : ""}
              {t.truncated ? " · truncated" : ""}
            </span>
          </summary>
          <div className="turn-thinking-body">
            <p className="meta">
              {modelLine(record)} ·{" "}
              {t.kind === "full"
                ? "thinking text the runtime exposed, not a verified transcript"
                : "runtime-provided summary, not the full chain of thought"}
            </p>
            {t.text ? (
              <>
                <button
                  type="button"
                  className="btn-quiet"
                  onClick={() => {
                    void navigator.clipboard?.writeText(t.text);
                  }}
                >
                  Copy text
                </button>
                <pre className="turn-thinking-text">{t.text}</pre>
              </>
            ) : null}
            {t.truncated ? (
              <p className="meta">
                {t.text
                  ? `The record kept ${thinkingSize(t.text)}; the runtime exposed more.`
                  : "The runtime's text was cut at the 16 KiB bound before a complete value could be kept, so no text is stored."}
              </p>
            ) : !t.text ? (
              <p className="meta">The runtime exposed no thinking text.</p>
            ) : null}
          </div>
        </details>
      ) : (
        <p className="empty">Not exposed by this runtime.</p>
      )}
    </section>
  );
}

export function TurnDetail({ id, session }: { id: string; session?: Session }) {
  const query = useQuery({
    queryKey: ["turn", id],
    queryFn: () => getTurn(id),
    retry: false,
    refetchInterval: 60_000,
  });
  const r = query.data;
  return (
    <>
      <PageHeader
        title={r ? `${r.seat} turn` : "Turn"}
        subtitle={r ? <>{r.role} · {modelLine(r)} · {turnDuration(r.duration_ms)} · <Stamp at={r.started_at} /></> : undefined}
        actions={r ? <Badge tone={outcomeTone(r.outcome)}>{r.outcome}</Badge> : undefined}
      />
      {query.isError ? (
        <p role="alert">Could not read that turn record. It may have passed the 14-day retention.</p>
      ) : null}
      {!r && !query.isError ? <p role="status">Loading the turn…</p> : null}
      {r ? (
        <>
          <section className="card" aria-labelledby="turn-facts">
            <div className="card-heading">
              <h2 id="turn-facts">Turn</h2>
              <span className="meta">{r.id}</span>
            </div>
            <dl className="turn-facts">
              <dt>Task</dt><dd><Target record={r} session={session} /></dd>
              <dt>Started</dt><dd><Stamp at={r.started_at} /></dd>
              <dt>Ended</dt><dd><Stamp at={r.ended_at} /></dd>
              <dt>Duration</dt><dd>{turnDuration(r.duration_ms)}</dd>
              <dt>Host</dt><dd>{r.host}</dd>
              <dt>Model</dt><dd>{modelLine(r)}</dd>
              <dt>Runbook</dt>
              <dd>
                {r.runbook === undefined
                  ? "Not recorded"
                  : r.runbook.revision === 0
                    ? "Built-in fallback (revision 0)"
                    : <Link href={`/runbook#r${r.runbook.revision}`}>Revision {r.runbook.revision}</Link>}
              </dd>
              {r.files_changed ? <><dt>Files changed</dt><dd>{r.files_changed}</dd></> : null}
            </dl>
          </section>

          <section className="card" aria-labelledby="turn-trigger">
            <div className="card-heading">
              <h2 id="turn-trigger">Trigger</h2>
              <span className="meta">{r.trigger.length} notes</span>
            </div>
            {r.trigger.length ? (
              <ol className="turn-events">
                {r.trigger.map((trigger) => (
                  <TriggerRow key={`${trigger.seq}-${trigger.delivery}`} trigger={trigger} session={session} />
                ))}
              </ol>
            ) : <p className="empty">No trigger recorded.</p>}
          </section>

          <section className="card" aria-labelledby="turn-actions">
            <div className="card-heading">
              <h2 id="turn-actions">Actions</h2>
              <span className="meta">{r.actions.length} actions</span>
            </div>
            {r.actions.length ? (
              <ol className="turn-events">
                {r.actions.map((action, i) => (
                  <ActionRow key={`${action.kind}-${i}`} action={action} session={session} />
                ))}
              </ol>
            ) : <p className="empty">No action recorded.</p>}
          </section>

          <section className="card" aria-labelledby="turn-summary">
            <div className="card-heading"><h2 id="turn-summary">Summary</h2></div>
            {r.summary ? <p className="turn-summary-full">{r.summary}</p> : <p className="empty">The runtime gave no summary.</p>}
            {r.error ? (
              <>
                <h3 className="turn-error-title">Error</h3>
                <p className="turn-error">{r.error}</p>
              </>
            ) : null}
          </section>

          <Thinking record={r} />
        </>
      ) : null}
    </>
  );
}
