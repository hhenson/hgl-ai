// Builders table with nested running builds (hgl-ai#23 interim slice).

import { Fragment, useEffect, useState } from "react";
import { OwnerTimeZone, Stamp } from "./OwnerTime";
import { stampMs, utcStamp, when } from "./parse";
import type { Store } from "./store";
import type { NestedRunningBuild } from "./tables";
import { Badge } from "./ui";

function elapsedText(startedAt: string, now: number): string {
  const start = stampMs(startedAt);
  if (start === null) return "–";
  const sec = Math.max(0, Math.floor((now - start) / 1000));
  if (sec < 60) return `${sec}s`;
  const min = Math.floor(sec / 60);
  const remSec = sec % 60;
  if (min < 60) return `${min}m ${String(remSec).padStart(2, "0")}s`;
  const hr = Math.floor(min / 60);
  const remMin = min % 60;
  return `${hr}h ${String(remMin).padStart(2, "0")}m`;
}

function stateTone(state: string, power: string): "ok" | "p1" | "p2" | "accent" | "neutral" | "closed" {
  if (state === "unreachable") return "p1";
  if (power !== "awake") return "neutral";
  if (state === "draining" || state === "expected restart") return "p2";
  if (state === "active") return "ok";
  if (state === "comparison") return "accent";
  if (state === "retired") return "closed";
  return "neutral";
}

function displayState(state: string, power: string): string {
  if (state === "unreachable") return "unreachable";
  if (power !== "awake") return `${state} (${power})`;
  return state;
}

export function BuildersTable({ store, timezone, caption = "Builders and running builds" }: {
  store: Store;
  timezone: string;
  caption?: string;
}) {
  const [rows, setRows] = useState(() => store.rows("builders"));
  const [now, setNow] = useState(() => Date.now());

  useEffect(() => {
    const sub = store.subscribe("builders", () => {
      setRows([...store.rows("builders")]);
      setNow(Date.now());
    });
    setRows([...sub.rows]);
    return sub.unsubscribe;
  }, [store]);

  useEffect(() => {
    const t = setInterval(() => setNow(Date.now()), 10_000);
    return () => clearInterval(t);
  }, []);

  const queued = new Map<string, number>();
  for (const row of rows) {
    const platform = String(row.platform ?? "unknown");
    queued.set(platform, (queued.get(platform) ?? 0) + Number(row.queue_depth ?? 0));
  }

  return (
    <OwnerTimeZone.Provider value={timezone}>
      <section aria-label={caption} className="builders-section">
        <p className="caption">{caption}</p>
        {queued.size > 0 && (
          <p className="meta tabular-nums">
            Queued builds by platform {" · "}{[...queued].map(([platform, n]) => `${platform} ${n}`).join(" · ")}
          </p>
        )}
        {!rows.length ? (
          <p className="empty">No live builder.</p>
        ) : (
          <div className="table-wrap">
            <table className="data-table builders-table">
              <thead>
                <tr>
                  <th>Builder</th>
                  <th>Platform</th>
                  <th>State</th>
                  <th>Busy</th>
                  <th>Queue</th>
                  <th>Updated</th>
                </tr>
              </thead>
              <tbody>
                {rows.map((r) => {
                  const state = String(r.state ?? "unknown");
                  const power = String(r.power ?? "awake");
                  const reachableStr = String(r.reachable ?? "yes");
                  const reason = reachableStr.startsWith("no: ") ? reachableStr.slice(4) : null;
                  const running = (Array.isArray(r.running) ? r.running : []) as NestedRunningBuild[];
                  const updated = typeof r.updated === "string" && stampMs(r.updated) !== null ? r.updated : null;
                  return (
                    <Fragment key={r.id}>
                      <tr className={state === "unreachable" ? "builder-row-unreachable" : undefined}>
                        <td>
                          <strong>{String(r.builder ?? "")}</strong>
                          {r.executor && String(r.executor) !== "local" ? (
                            <span className="meta ml-2">{String(r.executor)}</span>
                          ) : null}
                        </td>
                        <td>
                          {String(r.platform ?? "")}
                          {r.arch ? <span className="meta ml-1">({String(r.arch)})</span> : null}
                        </td>
                        <td>
                          <Badge tone={stateTone(state, power)}>{displayState(state, power)}</Badge>
                          {reason ? <span className="meta ml-2">{reason}</span> : null}
                          {typeof r.restart_starts_at === "string" && state === "draining" ? (
                            <span className="meta ml-2">Restart {r.restart_starts_at}</span>
                          ) : null}
                          {typeof r.remote_boot === "string" ? (
                            <span className="meta ml-2">{r.remote_reboot ? "Reboot" : "Boot"} {r.remote_boot}</span>
                          ) : null}
                        </td>
                        <td className="tabular-nums">{String(r.busy_slots ?? `${r.busy ?? 0}/${r.slots ?? 0}`)}</td>
                        <td className="tabular-nums">{String(r.queue_depth ?? 0)}</td>
                        <td>{updated ? <Stamp at={updated} /> : <span className="meta">–</span>}</td>
                      </tr>
                      {running.length ? (
                        <tr className="builder-runs-row">
                          <td colSpan={6}>
                            <table className="builder-runs" aria-label={`Running builds on ${String(r.builder ?? "")}`}>
                              <thead>
                                <tr>
                                  <th>Change</th>
                                  <th>Build</th>
                                  <th>Head</th>
                                  <th>Step</th>
                                  <th>Elapsed</th>
                                  <th>Requested by</th>
                                </tr>
                              </thead>
                              <tbody>
                                {running.map((b) => {
                                  const utc = utcStamp(b.started_at);
                                  const tip = utc ? `${when(b.started_at, timezone)} (${utc})` : b.started_at;
                                  return (
                                    <tr key={b.id}>
                                      <td>
                                        {b.url ? (
                                          <a href={b.url} target="_blank" rel="noreferrer">{b.label}</a>
                                        ) : (
                                          b.label
                                        )}
                                      </td>
                                      <td className="font-mono text-[0.875em]">{b.short_id}</td>
                                      <td className="font-mono text-[0.875em]">
                                        {b.head_url && b.head_short ? (
                                          <a href={b.head_url} target="_blank" rel="noreferrer">{b.head_short}</a>
                                        ) : (
                                          b.head_short || "–"
                                        )}
                                      </td>
                                      <td>{b.step_text}</td>
                                      <td className="tabular-nums" title={tip}>{elapsedText(b.started_at, now)}</td>
                                      <td>{b.requester ?? "–"}</td>
                                    </tr>
                                  );
                                })}
                              </tbody>
                            </table>
                          </td>
                        </tr>
                      ) : null}
                    </Fragment>
                  );
                })}
              </tbody>
            </table>
          </div>
        )}
      </section>
    </OwnerTimeZone.Provider>
  );
}
