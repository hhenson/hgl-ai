// What needs the owner now: open questions by priority, the newest status report and
// the newest decisions. Fleet and turn detail stay on their own pages.

import { useQuery } from "@tanstack/react-query";
import type { ReactNode } from "react";
import { getDecisions, getQuestions, getReports } from "./api";
import { Link } from "./navigation";
import { Stamp } from "./OwnerTime";
import { realStamp } from "./parse";
import { OwnerMarkdown } from "./StatusReports";
import { ThreadList } from "./ThreadList";
import { PageHeader } from "./ui";

function splitDecision(line: string): { at: string; text: string } {
  const space = line.indexOf(" ");
  if (space > 0 && realStamp(line.slice(0, space))) {
    return { at: line.slice(0, space), text: line.slice(space + 1) };
  }
  return { at: "", text: line };
}

function Stat({ href, label, value, detail }: {
  href: string;
  label: string;
  value: ReactNode;
  detail: string;
}) {
  return (
    <Link className="stat" href={href}>
      <span className="stat-label">{label}</span>
      <span className="stat-value">{value}</span>
      <span className="stat-detail">{detail}</span>
    </Link>
  );
}

export function Overview() {
  const questions = useQuery({ queryKey: ["questions"], queryFn: getQuestions, refetchInterval: 30_000 });
  const reports = useQuery({ queryKey: ["reports"], queryFn: getReports, refetchInterval: 60_000 });
  const decisions = useQuery({ queryKey: ["decisions"], queryFn: getDecisions, refetchInterval: 60_000 });

  const open = questions.data?.open ?? [];
  const byPriority = (p: string) => open.filter((t) => (t.priority ?? "").toLowerCase() === p).length;
  const latest = reports.data?.[0];
  // The API returns the tail of the log oldest first: show its newest lines newest first.
  const recent = (decisions.data ?? []).slice(-3).reverse();

  return (
    <>
      <PageHeader title="Overview" subtitle="What needs your attention now." />
      <div className="overview-stats">
        <Stat
          href="/questions"
          label="Open questions"
          value={questions.isError ? "–" : questions.data ? String(open.length) : "…"}
          detail={questions.data
            ? `P1 ${byPriority("p1")} · P2 ${byPriority("p2")} · P3 ${byPriority("p3")}`
            : "Questions for you"}
        />
        <Stat
          href="/status"
          label="Latest status"
          value={latest ? (latest.at ? <Stamp at={latest.at} /> : "Unknown time") : reports.isError ? "–" : reports.data ? "None" : "…"}
          detail={latest ? `from ${latest.sender}` : "Status reports"}
        />
        <Stat
          href="/status#decisions"
          label="Recent decisions"
          value={decisions.isError ? "–" : decisions.data ? String(decisions.data.length) : "…"}
          detail="Newest first"
        />
      </div>

      <div className="overview-grid">
        <section className="card" aria-labelledby="overview-questions">
          <div className="card-heading">
            <h2 id="overview-questions">Open questions</h2>
            <Link href="/questions">All questions</Link>
          </div>
          {questions.isError ? <p role="alert">Could not read the questions.</p> : null}
          {!questions.data && !questions.isError ? <p className="empty">Loading questions…</p> : null}
          {questions.data ? <ThreadList rows={open.slice(0, 3)} empty="No open question." /> : null}
        </section>

        <section className="card" aria-labelledby="overview-status">
          <div className="card-heading">
            <h2 id="overview-status">Latest status</h2>
            <Link href="/status">All reports</Link>
          </div>
          {reports.isError ? <p role="alert">Could not read the status reports.</p> : null}
          {!reports.data && !reports.isError ? <p className="empty">Loading status reports…</p> : null}
          {reports.data && !latest ? <p className="empty">No status report in the last 30 days.</p> : null}
          {latest ? (
            <article className="report overview-report">
              <p className="meta">{latest.sender} · <Stamp at={latest.at ?? ""} /></p>
              <OwnerMarkdown>{latest.body}</OwnerMarkdown>
            </article>
          ) : null}
        </section>

        <section className="card card-wide" aria-labelledby="overview-decisions">
          <div className="card-heading">
            <h2 id="overview-decisions">Recent decisions</h2>
            <Link href="/status#decisions">Open the log</Link>
          </div>
          {decisions.isError ? <p role="alert">Could not read the recent decisions.</p> : null}
          {!decisions.data && !decisions.isError ? <p className="empty">Loading decisions…</p> : null}
          {decisions.data && !recent.length ? <p className="empty">No decision recorded yet.</p> : null}
          {recent.length ? (
            <ul className="decision-lines">
              {recent.map((line, index) => {
                const { at, text } = splitDecision(line);
                return <li key={index}>{at ? <><Stamp at={at} /> </> : null}{text}</li>;
              })}
            </ul>
          ) : null}
        </section>
      </div>
    </>
  );
}
