// The figures above the Usage and Backlog tables: a meter per limit of each login, and
// open issues per label as bars, one group per repository. Widths are SVG attributes (the
// console's CSP allows no inline style); each mark's <title> is its hover text, and the
// tables below are the same data as a table.

import { useSyncExternalStore } from "react";
import { stampMs } from "./parse";
import { Stamp } from "./OwnerTime";
import type { Store } from "./store";
import { forgeLinks } from "./forge";
import { windowMinutes, type Severity } from "./tables";

const WORD = { ok: "On track", warn: "Watch", crit: "At risk", none: "No forecast", reset: "Window reset" } as const;
const ICON = { ok: "✓", warn: "⚠", crit: "✗", none: "?", reset: "↺" } as const;

export function UsageMeters({ store }: { store: Store }) {
  useSyncExternalStore(store.onMeta, store.getMeta, store.getMeta);
  // A replaced or not-seen login is no subscription in use: left out of the meters, greyed in the table.
  const all = store.rows("usage").filter((r) => r.used_pct != null && r.state == null);
  // IDs are internal record keys plus scope/window. A shared account has one record.
  const pool = (r: (typeof all)[number]) => `${String(r.id).split("/")[0]}/${String(r.scope)}`;
  const longest = new Map<string, number>();
  for (const r of all) {
    const minutes = windowMinutes(String(r.window));
    if (minutes !== null) longest.set(pool(r), Math.max(longest.get(pool(r)) ?? 0, minutes));
  }
  const rows = all.filter((r) => {
    const minutes = windowMinutes(String(r.window));
    const max = longest.get(pool(r));
    return max === undefined || minutes === max;
  });
  if (!rows.length) return <p className="meta mt-3">No usage record.</p>;
  return (
    <>
      <p className="caption">
        Overall utilisation: percent used of the longest known window for each subscription pool; unknown windows are shown when no duration is known. The tick marks where the window's burn rate so far puts it at the reset.
      </p>
      <ul className="meters">
        {rows.map((r) => {
          const used = Number(r.used_pct);
          const activeLimit = all.find((l) => l.id !== r.id && pool(l) === pool(r) && l.limit_status === "Limit reached");
          const activeResets = activeLimit ? stampMs(String(activeLimit.resets ?? "")) : null;
          const sev = activeLimit ? "crit" : (r.severity ?? "none") as Severity;
          const projected = r.projected == null ? null : Math.min(100, Number(r.projected));
          const resets = stampMs(String(r.resets ?? ""));
          // A reading from before the window reset: what it said, not what is used now.
          const reset = r.severity === "reset";
          const usedText = reset ? `${used}% at the last reading` : `${used}% used`;
          return (
            <li key={r.id} className={`meter sev-${sev}`}>
              <div className="flex flex-wrap items-baseline justify-between gap-x-3">
                <span className="font-semibold">{String(r.login)}</span>
                <span className="text-sm text-muted">
                  {String(r.runtime)} · {String(r.scope)} · {String(r.window)} window
                </span>
              </div>
              <svg className="meter-bar" width="100%" height="14" role="img" aria-label={usedText}>
                <title>{`${usedText}${projected === null ? "" : `; on pace for ${r.projected}% by the reset`}`}</title>
                <rect className="track" x="0" y="1" width="100%" height="12" rx="4" />
                {used > 0 ? <rect className="fill" x="0" y="1" width={`${Math.min(100, used)}%`} height="12" rx="4" /> : null}
                {projected !== null && projected > used ? (
                  <rect className="pace" x={`${Math.min(projected, 99.4)}%`} y="0" width="2" height="14" />
                ) : null}
              </svg>
              <p className="m-0 text-sm">
                <span className="font-semibold">{usedText}</span>
                {resets !== null ? <> · {reset ? "reset" : "resets"} <Stamp at={resets} /></> : null}
                {" · "}
                <span className={`status sev-${sev}`}>
                  <span aria-hidden="true">{ICON[sev]}</span>{" "}
                  {activeLimit ? (
                    <>
                      {`Limit reached (${String(activeLimit.window)} window`}
                      {activeResets !== null && activeResets !== resets ? <>; resets <Stamp at={activeResets} /></> : null}
                      )
                    </>
                  ) : String(r.limit_status ?? WORD[sev])}
                </span>
                {r.limit_status === "Limit reached" && r.risk === "limit reached" ? null : <>{": "}{String(r.risk ?? "")}</>}
              </p>
            </li>
          );
        })}
      </ul>
    </>
  );
}

export function BacklogBars({ store }: { store: Store }) {
  useSyncExternalStore(store.onMeta, store.getMeta, store.getMeta);
  const labels = store.rows("labels");
  const open = store.openByRepo();
  const links = store.forgeLinks();
  if (!labels.length && !open.size) return <p className="meta mt-3">No backlog reading yet.</p>;
  const repos = [...new Set([...open.keys(), ...labels.map((l) => String(l.repo))])].sort();
  const max = Math.max(1, ...labels.map((l) => Number(l.open)));
  return (
    <>
      <p className="caption">Open issues per label, one group per repository (an issue with two labels counts in both).</p>
      <div className="bars">
        {repos.map((repo) => {
          const rows = labels.filter((l) => l.repo === repo).sort((a, b) => Number(b.open) - Number(a.open));
          const base = forgeLinks(links).issue(repo, "");
          return (
            <section key={repo} className="bar-group" aria-label={`${repo}: open issues by label`}>
              <p className="m-0 mb-1 font-semibold">
                {base ? (
                  <a href={base.replace(/\/issues\/$/, "/issues")} target="_blank" rel="noreferrer">
                    {repo}
                  </a>
                ) : (
                  repo
                )}{" "}
                <span className="font-normal text-muted">· {open.get(repo) ?? "?"} open</span>
              </p>
              {rows.map((l) => (
                <div key={String(l.id)} className="bar-row">
                  <span className="bar-label" title={String(l.label)}>
                    {String(l.label)}
                  </span>
                  <svg width="100%" height="16" role="img" aria-label={`${l.label}: ${l.open} open`}>
                    <title>{`${repo} · ${l.label}: ${l.open} open`}</title>
                    <rect className="bar" x="0" y="2" width={`${(Number(l.open) / max) * 100}%`} height="12" rx="4" />
                    {/* Square at the baseline, round at the data end. */}
                    <rect className="bar" x="0" y="2" width="4" height="12" />
                  </svg>
                  <span className="bar-value">{String(l.open)}</span>
                </div>
              ))}
            </section>
          );
        })}
      </div>
    </>
  );
}
