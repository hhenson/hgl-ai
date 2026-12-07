// Schedules tab (design/components/scheduler.md, hgl-ai#1018): lists every registered
// schedule with its last ran and next due instants, shows the scheduler's heartbeat, and
// lets the owner trigger any schedule or add/remove dynamic schedules.

import { useState, type FormEvent } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import {
  addSchedule,
  getSchedules,
  removeSchedule,
  triggerSchedule,
  type ScheduleRow,
  type SchedulerHeartbeat,
} from "./api";
import { Stamp } from "./OwnerTime";
import { Badge, PageHeader } from "./ui";

export function heartbeatBadge(hb: SchedulerHeartbeat | null | undefined) {
  if (!hb) return <Badge tone="p2">Scheduler not running</Badge>;
  if (hb.stale) return <Badge tone="p1">Heartbeat stale</Badge>;
  if (hb.overdue > 0) return <Badge tone="p2">{hb.overdue} overdue</Badge>;
  return <Badge tone="ok">Running</Badge>;
}

export function SchedulesTable({
  schedules,
  busy,
  onTrigger,
  onRemove,
}: {
  schedules: ScheduleRow[];
  busy: string | null;
  onTrigger: (name: string) => void;
  onRemove: (name: string) => void;
}) {
  if (!schedules.length) {
    return (
      <section className="card">
        <p className="empty">No schedules are registered yet.</p>
      </section>
    );
  }
  return (
    <section className="card" aria-labelledby="schedules-list-heading">
      <div className="card-heading">
        <h2 id="schedules-list-heading">Registered schedules</h2>
        <span className="meta">{schedules.length} total</span>
      </div>
      <div className="table-wrap">
        <table className="data-table">
          <thead>
            <tr>
              <th>Schedule</th>
              <th>Spec</th>
              <th>Source</th>
              <th>Last ran</th>
              <th>Next</th>
              <th>Ticks</th>
              <th>Misses</th>
              <th>Actions</th>
            </tr>
          </thead>
          <tbody>
            {schedules.map((row) => (
              <tr key={row.name}>
                <td>
                  <code>{row.name}</code>{" "}
                  {row.overdue ? <Badge tone="p1">overdue</Badge> : null}
                  {row.pending ? <Badge tone="neutral">pending</Badge> : null}
                </td>
                <td><code>{row.schedule}</code></td>
                <td><Badge tone={row.source === "config" ? "neutral" : "accent"}>{row.source}</Badge></td>
                <td>{row.last_ran ? <Stamp at={row.last_ran} /> : <span className="meta">never</span>}</td>
                <td>{row.next ? <Stamp at={row.next} /> : <span className="meta">—</span>}</td>
                <td>{row.seq}</td>
                <td>{row.misses > 0 ? <Badge tone="p2">{row.misses}</Badge> : "0"}</td>
                <td>
                  <button
                    type="button"
                    className="btn-quiet"
                    disabled={busy === row.name}
                    onClick={() => onTrigger(row.name)}
                  >
                    Trigger
                  </button>
                  {row.source === "dynamic" ? (
                    <>
                      {" "}
                      <button
                        type="button"
                        className="btn-quiet"
                        disabled={busy === row.name}
                        onClick={() => onRemove(row.name)}
                      >
                        Remove
                      </button>
                    </>
                  ) : null}
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    </section>
  );
}

export function Schedules({ csrf }: { csrf: string }) {
  const client = useQueryClient();
  const query = useQuery({
    queryKey: ["schedules"],
    queryFn: getSchedules,
    refetchInterval: 15_000,
  });
  const [notice, setNotice] = useState<string | null>(null);
  const [errMsg, setErrMsg] = useState<string | null>(null);
  const [busy, setBusy] = useState<string | null>(null);

  const [name, setName] = useState("");
  const [kind, setKind] = useState<"every" | "cron" | "at">("every");
  const [value, setValue] = useState("5m");
  const [tz, setTz] = useState("UTC");
  const [grace, setGrace] = useState("5m");
  const [notAfter, setNotAfter] = useState("5m");

  const refresh = () => client.invalidateQueries({ queryKey: ["schedules"] });

  const triggerMut = useMutation({
    mutationFn: (target: string) => triggerSchedule(csrf, target),
    onMutate: (target) => {
      setBusy(target);
      setErrMsg(null);
      setNotice(null);
    },
    onSuccess: (res) => {
      setNotice(`Triggered ${res.name} (${res.trigger_id}).`);
      void refresh();
    },
    onError: (err: Error) => setErrMsg(err.message),
    onSettled: () => setBusy(null),
  });

  const removeMut = useMutation({
    mutationFn: (target: string) => removeSchedule(csrf, target),
    onMutate: (target) => {
      setBusy(target);
      setErrMsg(null);
      setNotice(null);
    },
    onSuccess: (res) => {
      setNotice(`Removed dynamic schedule ${res.name}.`);
      void refresh();
    },
    onError: (err: Error) => setErrMsg(err.message),
    onSettled: () => setBusy(null),
  });

  const addMut = useMutation({
    mutationFn: () =>
      addSchedule(csrf, {
        name: name.trim(),
        kind,
        value: value.trim(),
        tz: kind === "cron" ? tz.trim() : undefined,
        grace: grace.trim() || undefined,
        not_after: notAfter.trim() || undefined,
      }),
    onMutate: () => {
      setErrMsg(null);
      setNotice(null);
    },
    onSuccess: (res) => {
      setNotice(`Saved schedule ${res.name} (${res.schedule}).`);
      setName("");
      void refresh();
    },
    onError: (err: Error) => setErrMsg(err.message),
  });

  const onSubmit = (event: FormEvent) => {
    event.preventDefault();
    addMut.mutate();
  };

  const data = query.data;
  const hb = data?.heartbeat;

  return (
    <>
      <PageHeader
        title="Schedules"
        subtitle="Registered schedules, when each last ran and runs next, and manual triggers."
        actions={heartbeatBadge(hb)}
      />
      {notice ? <p role="status" className="banner">{notice}</p> : null}
      {errMsg ? <p role="alert" className="banner">{errMsg}</p> : null}
      {query.isError ? <p role="alert">Could not read schedules.</p> : null}
      {!data && !query.isError ? <p role="status">Loading schedules…</p> : null}
      {data?.error ? <p role="alert">{data.error}</p> : null}
      {hb ? (
        <p className="meta">
          Scheduler instance <code>{hb.instance}</code> · lease {hb.lease} · heartbeat <Stamp at={hb.at} /> · {hb.armed} armed
        </p>
      ) : null}
      {data ? (
        <SchedulesTable
          schedules={data.schedules}
          busy={busy}
          onTrigger={(n) => triggerMut.mutate(n)}
          onRemove={(n) => removeMut.mutate(n)}
        />
      ) : null}
      <section className="card" aria-labelledby="add-schedule-heading">
        <div className="card-heading">
          <h2 id="add-schedule-heading">Add dynamic schedule</h2>
        </div>
        <form className="stack" onSubmit={onSubmit}>
          <label>
            Name
            <input
              type="text"
              required
              placeholder="watch"
              value={name}
              onChange={(e) => setName(e.currentTarget.value)}
            />
          </label>
          <label>
            Kind
            <select
              value={kind}
              onChange={(e) => {
                const next = e.currentTarget.value as "every" | "cron" | "at";
                setKind(next);
                if (next === "every") setValue("5m");
                else if (next === "cron") setValue("0 * * * *");
                else setValue("");
              }}
            >
              <option value="every">every (interval)</option>
              <option value="cron">cron (5-field)</option>
              <option value="at">at (one-shot UTC stamp)</option>
            </select>
          </label>
          <label>
            {kind === "every" ? "Interval" : kind === "cron" ? "Cron expression" : "UTC stamp (YYYYMMDDTHHMMSSZ)"}
            <input
              type="text"
              required
              value={value}
              onChange={(e) => setValue(e.currentTarget.value)}
            />
          </label>
          {kind === "cron" ? (
            <label>
              Time zone
              <input type="text" value={tz} onChange={(e) => setTz(e.currentTarget.value)} />
            </label>
          ) : null}
          <label>
            Grace
            <input type="text" value={grace} onChange={(e) => setGrace(e.currentTarget.value)} />
          </label>
          <label>
            Not after
            <input type="text" value={notAfter} onChange={(e) => setNotAfter(e.currentTarget.value)} />
          </label>
          <div>
            <button type="submit" className="btn" disabled={addMut.isPending}>
              {addMut.isPending ? "Saving…" : "Save schedule"}
            </button>
          </div>
        </form>
      </section>
    </>
  );
}
