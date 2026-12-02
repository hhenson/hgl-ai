// One list of threads: questions and conversations share it on the owner pages.

import type { ThreadSummary } from "./api";
import { Link } from "./navigation";
import { Stamp } from "./OwnerTime";
import { KindBadge, PriorityBadge, StateBadge } from "./ui";

export const threadPath = (id: string) => `/t/${encodeURIComponent(id)}`;

export function ThreadList({ rows, empty }: { rows: ThreadSummary[]; empty: string }) {
  if (!rows.length) return <p className="empty">{empty}</p>;
  return (
    <ul className="rows">
      {rows.map((t) => (
        <li key={t.id} className="row">
          <Link className="row-title" href={threadPath(t.id)}>{t.title}</Link>
          <p className="row-meta">
            <PriorityBadge priority={t.priority} />
            <StateBadge state={t.state} />
            <KindBadge kind={t.kind} />
            {t.issue ? <span>{t.issue}</span> : null}
            <span>{t.seat}</span>
            <Stamp at={t.created_at} />
          </p>
        </li>
      ))}
    </ul>
  );
}
