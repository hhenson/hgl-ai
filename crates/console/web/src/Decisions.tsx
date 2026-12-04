// The controller log (hgl-ai#728): `decisions.log` newest first, filterable by source,
// date, issue and text. Rows keep two lines and expand; owner rulings link to their
// thread and every issue-like token links to the configured forge. Filters live in the URL.

import { useContext } from "react";
import { useQuery } from "@tanstack/react-query";
import { getDecisions, type DecisionEntry, type Session } from "./api";
import { LiveList } from "./newentries";
import { Link, navigate } from "./navigation";
import { OwnerTimeZone } from "./OwnerTime";
import { forgeLinks } from "./forge";
import { ownerClock, ownerDay, stampMs } from "./parse";
import { Badge, PageHeader, type BadgeTone } from "./ui";

const PAGE = 50;
const SOURCES = [
  { value: "", label: "All" },
  { value: "owner", label: "Owner rulings" },
  { value: "controller", label: "Controller judgements" },
  { value: "other", label: "Other" },
] as const;
type Source = (typeof SOURCES)[number]["value"];

function source(value: string | null): Source {
  return SOURCES.some((s) => s.value === value) ? (value as Source) : "";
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

const decisionKey = (entry: DecisionEntry) => entry.ordinal;

function tone(source: DecisionEntry["source"]): BadgeTone {
  return source === "owner" ? "accent" : source === "controller" ? "ok" : "neutral";
}

function sourceLabel(source: DecisionEntry["source"]): string {
  return source === "owner" ? "Owner" : source === "controller" ? "Judgement" : "Other";
}

/** A basic-stamp time in the owner's zone, with the exact UTC instant on hover. */
function Clock({ at }: { at: string }) {
  const timezone = useContext(OwnerTimeZone);
  const ms = stampMs(at);
  if (ms === null) return <>{at}</>;
  const utc = new Date(ms).toISOString();
  return <time dateTime={utc} title={utc}>{ownerClock(ms, timezone)}</time>;
}

function IssueLink({ issue, session }: { issue: string; session: Session | undefined }) {
  const match = /^([A-Za-z0-9_.-]+)#([1-9]\d*)$/.exec(issue);
  const repo = match?.[1];
  const n = match?.[2];
  const href = match && repo && n ? forgeLinks(session?.forge_links).issue(repo, n) : null;
  if (!href) return <span className="decision-issue">{issue}</span>;
  return (
    <a className="decision-issue" href={href}>
      {issue} <span aria-hidden="true">↗</span>
    </a>
  );
}

function Row({ entry, session }: { entry: DecisionEntry; session: Session | undefined }) {
  return (
    <li className="decision">
      <p className="decision-meta">
        <span className="decision-time">{entry.at ? <Clock at={entry.at} /> : "—"}</span>
        <Badge tone={tone(entry.source)}>{sourceLabel(entry.source)}</Badge>
        {entry.author ? <span className="decision-author">{entry.author}</span> : null}
        {entry.thread ? <Link className="decision-thread" href={`/t/${encodeURIComponent(entry.thread)}`}>{entry.thread}</Link> : null}
        {entry.issue ? <IssueLink issue={entry.issue} session={session} /> : null}
      </p>
      <details className="decision-detail">
        <summary><span className="decision-preview">{entry.body}</span></summary>
        <div className="decision-full">{entry.body}</div>
      </details>
    </li>
  );
}

export interface DecisionGroup {
  /** The first entry's stable ordinal: a label can repeat non-consecutively. */
  key: number;
  label: string;
  entries: DecisionEntry[];
}

/** Consecutive entries grouped by their owner-time day. A label may repeat when an
 *  undated line sits between dated ones or a stamp goes backwards, so a group is keyed
 *  by its first entry, never by the label. */
export function decisionGroups(entries: readonly DecisionEntry[], timezone: string): DecisionGroup[] {
  const groups: DecisionGroup[] = [];
  for (const entry of entries) {
    const ms = entry.at ? stampMs(entry.at) : null;
    const label = ms === null ? "Undated" : ownerDay(ms, timezone);
    const last = groups[groups.length - 1];
    if (last?.label === label) last.entries.push(entry);
    else groups.push({ key: entry.ordinal, label, entries: [entry] });
  }
  return groups;
}

function Grouped({ entries, session }: { entries: readonly DecisionEntry[]; session: Session | undefined }) {
  const timezone = useContext(OwnerTimeZone);
  return (
    <>
      {decisionGroups(entries, timezone).map((group) => (
        <section key={group.key} className="decision-group" aria-label={group.label}>
          <h2 className="decision-day">{group.label}</h2>
          <ol className="decision-list">
            {group.entries.map((entry) => <Row key={entry.ordinal} entry={entry} session={session} />)}
          </ol>
        </section>
      ))}
    </>
  );
}

export function Decisions({ search, session }: { search: string; session: Session | undefined }) {
  const params = new URLSearchParams(search);
  const selected = source(params.get("source"));
  const page = pageParam(params.get("page"));
  const filters = {
    q: params.get("q") ?? "",
    issue: params.get("issue") ?? "",
    since: params.get("since") ?? "",
    until: params.get("until") ?? "",
  };
  const query = useQuery({
    queryKey: ["decisions", selected, page, filters.q, filters.issue, filters.since, filters.until],
    queryFn: () => getDecisions({ ...filters, source: selected, page, limit: PAGE }),
    refetchInterval: 15_000,
    placeholderData: (previous) => previous,
  });
  const data = query.data;
  const shown = data ? Math.min(data.total, (data.page + 1) * data.limit) : 0;
  const first = data && data.total ? data.page * data.limit + 1 : 0;

  return (
    <>
      <PageHeader
        title="Controller log"
        subtitle="Every owner ruling, controller judgement and other decision, newest first."
        actions={data ? <span className="meta">{data.total} decisions</span> : undefined}
      />
      <section className="card" aria-label="Decision filters">
        <nav className="segmented" aria-label="Source">
          {SOURCES.map((s) => (
            <Link
              key={s.value}
              className={s.value === selected ? "seg current" : "seg"}
              href={`/decisions${withParams(search, { source: s.value, page: null })}`}
              aria-current={s.value === selected ? "page" : undefined}
            >
              {s.label}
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
            const next: Record<string, string | null> = {
              source: selected,
              since: fields.since ?? "",
              until: fields.until ?? "",
              issue: fields.issue ?? "",
              q: fields.q ?? "",
              page: null,
            };
            navigate(`/decisions${withParams(search, next)}`);
          }}
        >
          <label>From<input name="since" type="date" defaultValue={filters.since} /></label>
          <label>To<input name="until" type="date" defaultValue={filters.until} /></label>
          <label>Issue<input name="issue" defaultValue={filters.issue} placeholder="repo#number" /></label>
          <label>Text<input name="q" defaultValue={filters.q} /></label>
          <button className="btn" type="submit">Filter</button>
          {filters.q || filters.issue || filters.since || filters.until ? (
            <Link className="btn-quiet" href="/decisions">Clear</Link>
          ) : null}
        </form>
      </section>

      <section className="card" aria-label="Decisions">
        {query.isError ? <p role="alert">Could not read the decision log.</p> : null}
        {!data && !query.isError ? <p role="status">Loading decisions…</p> : null}
        {data && !data.total ? (
          <p className="empty">No decision matches these filters.</p>
        ) : null}
        {data && data.total ? (
          <LiveList
            key={`${selected}|${page}|${filters.q}|${filters.issue}|${filters.since}|${filters.until}`}
            entries={data.entries}
            keyOf={decisionKey}
            enabled={page === 0}
          >
            {(shown) => <Grouped entries={shown} session={session} />}
          </LiveList>
        ) : null}
        {data && data.total && data.total > data.limit ? (
          <nav className="pager" aria-label="Decision pages">
            {data.page > 0 ? (
              <Link href={`/decisions${withParams(search, { page: data.page - 1 || null })}`}>Newer</Link>
            ) : <span />}
            <span className="meta">{first}–{shown} of {data.total}</span>
            {data.page + 1 < data.pages ? (
              <Link href={`/decisions${withParams(search, { page: data.page + 1 })}`}>Older</Link>
            ) : <span />}
          </nav>
        ) : null}
      </section>
    </>
  );
}
