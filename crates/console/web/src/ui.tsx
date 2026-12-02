// Small shared pieces of the console's pages: the page heading and the badges that
// carry priority, state and kind. Status is never colour alone: every badge has text.

import type { ReactNode } from "react";

export function PageHeader({ title, subtitle, actions }: {
  title: ReactNode;
  subtitle?: ReactNode;
  actions?: ReactNode;
}) {
  return (
    <header className="page-header">
      <div className="page-heading">
        <h1 className="page-title">{title}</h1>
        {subtitle ? <p className="page-subtitle">{subtitle}</p> : null}
      </div>
      {actions ? <div className="page-actions">{actions}</div> : null}
    </header>
  );
}

export type BadgeTone = "neutral" | "accent" | "p1" | "p2" | "p3" | "ok" | "closed";

export function Badge({ tone = "neutral", children }: { tone?: BadgeTone; children: ReactNode }) {
  return <span className={`badge badge-${tone}`}>{children}</span>;
}

export function PriorityBadge({ priority }: { priority: string | null | undefined }) {
  if (!priority) return null;
  const p = priority.toLowerCase();
  return <Badge tone={p === "p1" ? "p1" : p === "p2" ? "p2" : "p3"}>{p.toUpperCase()}</Badge>;
}

export function StateBadge({ state }: { state: string }) {
  const tone: BadgeTone = state === "open"
    ? "accent"
    : state === "answered" || state === "closed" || state === "done"
      ? "ok"
      : "closed";
  return <Badge tone={tone}>{state}</Badge>;
}

export function KindBadge({ kind }: { kind: string }) {
  return <Badge>{kind}</Badge>;
}
