// The page's state: each bucket's values as the hub's watches deliver them, the tables
// derived from them, and the listeners each table's grid registers. A change to a value
// becomes, per table, one transaction of the rows that changed (by row id).

import type { BuildersSnapshot, RunningBuildInfo } from "./api";
import { diffRows, isEmpty, type Row, type Transaction } from "./diff";
import type { ForgeLinks } from "./forge";
import { parseBacklog } from "./parse";
import { type Bucket, type Context, derive, emptyRaw, notes, type PowerHistory, powerMembers, type Raw, type Source, type TabNote, TABLES, TABS } from "./tables";

export type Connection = "connecting" | "connected" | "reconnecting" | "disconnected" | "failed";

export interface Meta {
  connection: Connection;
  /** Why the connection failed, if it did. */
  detail: string;
  /** When a value last arrived. */
  updated: number | null;
  notes: Record<string, TabNote>;
  counts: Record<string, number>;
}

type Listener = (t: Transaction) => void;

/** A watch's id: its bucket, or `bucket/key` for one key. */
function sourceId(s: Source): string {
  return s.key === undefined ? s.bucket : `${s.bucket}/${s.key}`;
}

/** Whether a watch's key pattern covers `key`: NATS tokens, `*` one token and `>` the
 *  rest. No key (`undefined`) covers the whole bucket. */
export function covers(pattern: string | undefined, key: string): boolean {
  if (pattern === undefined) return true;
  const p = pattern.split(".");
  const k = key.split(".");
  for (let i = 0; i < p.length; i++) {
    if (p[i] === ">") return k.length > i;
    if (i >= k.length) return false;
    if (p[i] !== "*" && p[i] !== k[i]) return false;
  }
  return p.length === k.length;
}

export class Store {
  private raw: Raw = emptyRaw();
  private rows_: Record<string, Row[]> = Object.fromEntries(TABLES.map((t) => [t.id, []]));
  private listeners = new Map<string, Set<Listener>>();
  private metaListeners = new Set<() => void>();
  private timer: ReturnType<typeof setTimeout> | null = null;
  /** Keys seen since a watch (re)started, by `sourceId`; the rest of what it covers go
   *  when it has caught up. */
  private syncing = new Map<string, { source: Source; seen: Set<string> }>();
  /** When each `HGL_HOSTS` key was written, on the hub's clock. */
  private hostsWritten = new Map<string, number>();
  // Older producers omit source revisions. Order those observations at the
  // start of the HTTP read and only when a watch member actually changes.
  private powerSequence = 0;
  private powerHistory: PowerHistory = { hosts: new Map(), members: new Map(), legacyRemovals: new Map(), http: 0 };
  /** Highest revision from either feed, even after purge or empty catch-up. */
  private runRevisions = new Map<string, number>();
  /** HTTP projections at that revision. A watch at the same revision adds detail. */
  private observedRuns = new Map<string, RunningBuildInfo>();
  /** When each `HGL_STATE` key was written, on the hub's clock. */
  private stateWritten = new Map<string, number>();
  /** This page's clock minus the hub's, as live writes show it (the smallest gap seen). */
  private skew: number | null = null;
  meta: Meta = { connection: "connecting", detail: "", updated: null, notes: {}, counts: {} };

  constructor(
    private ctx: Omit<Context, "now" | "hostsAt" | "powerHistory"> = { staleAfterMs: 3 * 86_400_000, hostsTtlMs: 120_000 },
    private now: () => number = Date.now,
    /** How long changes gather before the tables are derived again. */
    private delayMs = 50,
  ) {
    if (ctx.buildersSnapshot) {
      this.powerHistory.http = ++this.powerSequence;
      this.observeRuns(ctx.buildersSnapshot);
    }
  }

  private acceptRun(key: string, revision: number): boolean {
    const previous = this.runRevisions.get(key) ?? 0;
    if (revision < previous) return false;
    if (revision > previous) {
      this.runRevisions.set(key, revision);
      this.raw.HGL_BUILD.delete(key);
      this.observedRuns.delete(key);
    }
    return true;
  }

  beginBuildersRequest(): number {
    return ++this.powerSequence;
  }

  private acceptPower(bucket: "HGL_HOSTS" | "HGL_STATE", key: string, value: string | null, live: boolean, revision?: number): boolean {
    const history = this.powerHistory;
    const prior = bucket === "HGL_HOSTS" ? history.hosts.get(key) : history.aggregate;
    if (prior?.revision !== undefined) {
      if (revision === undefined || revision < prior.revision) return false;
      // Quiet catch-up can evict the payload before the initial PUT arrives.
      // Restore it with its original order. A deletion cannot be restored.
      if (revision === prior.revision) return !prior.deleted && value !== null && !this.raw[bucket].has(key);
    }
    // Without comparable revisions a replay cannot displace a tied HTTP
    // sample. Only a live write advances the order.
    const received = ++this.powerSequence;
    const write = { revision, deleted: value === null, order: live ? received : 0 };
    if (bucket === "HGL_HOSTS") {
      history.hosts.set(key, write);
      // A newer purge retires cached power even in the middle of catch-up.
      if (write.deleted) history.legacyRemovals.set(key, received);
    } else {
      // The coordinator reads the previous aggregate before scanning power.*
      // and checks that revision on publication. Even if we missed intervening
      // publications, the last one we saw preceded this scan. The new write
      // itself can follow a reservation that the scan never saw.
      history.aggregate = { ...write, coveredThrough: prior?.revision ?? 0 };
      const members: PowerHistory["members"] = new Map();
      for (const [id, member] of powerMembers(value ?? undefined)) {
        const signature = JSON.stringify([member.updated_at, member.power, member.power_observation]);
        const old = history.members.get(id);
        members.set(id, old?.signature === signature ? old : { signature, order: write.order, observation: member.power_observation });
      }
      for (const id of history.members.keys()) {
        if (!members.has(id)) history.legacyRemovals.set(id, received);
      }
      history.members = members;
    }
    return true;
  }

  private observeRuns(snapshot: BuildersSnapshot): void {
    const seen = new Set<string>();
    const active = [...snapshot.queued, ...snapshot.builders.flatMap(b => b.running)];
    for (const run of [...(snapshot.stale_runs ?? []), ...active]) {
      const key = `run.${run.id}`;
      seen.add(key);
      if (!run.revision || !this.acceptRun(key, run.revision)) continue;
      // Pause is a power projection. Recompute it from heartbeats on every
      // render so wake can reveal the running or expired state at this revision.
      if (this.observedRuns.get(key)?.status === "stale") continue;
      this.observedRuns.set(key, run.status === "paused" ? { ...run, status: "running" } : run);
    }
    // A cleared or empty snapshot retires active projections. Neither
    // supplies a newer revision to clear an expiry.
    for (const [key, run] of this.observedRuns) {
      if (!seen.has(key) && run.status !== "stale") this.observedRuns.delete(key);
    }
  }

  /** A value put (`value`) or deleted (`null`); `written` is when the hub stored it, and
   *  `live` whether it arrived as it happened (not while a watch caught up). */
  put(bucket: Bucket, key: string, value: string | null, written?: number, live = false, revision?: number): void {
    // Even a delayed replay proves the key was present during catch-up.
    for (const s of this.syncing.values()) {
      if (s.source.bucket === bucket && covers(s.source.key, key)) s.seen.add(key);
    }
    if (bucket === "HGL_BUILD" && key.startsWith("run.")) {
      if (!this.acceptRun(key, revision ?? 0)) return;
      if (value === null) this.observedRuns.delete(key);
    }
    if (bucket === "HGL_HOSTS" || (bucket === "HGL_STATE" && key === "power")) {
      if (!this.acceptPower(bucket, key, value, live, revision)) return;
    }
    if (value === null) this.raw[bucket].delete(key);
    else this.raw[bucket].set(key, value);
    if (written !== undefined) {
      if (live) {
        const gap = this.now() - written;
        this.skew = this.skew === null ? gap : Math.min(this.skew, gap);
      }
      if (bucket === "HGL_HOSTS") {
        if (value === null) this.hostsWritten.delete(key);
        else this.hostsWritten.set(key, written);
      }
    }
    if (bucket === "HGL_STATE") {
      if (value === null || written === undefined) this.stateWritten.delete(key);
      else this.stateWritten.set(key, written);
    }
    this.meta = { ...this.meta, updated: this.now() };
    this.schedule();
  }

  /** A watch starts (again): what it covers but does not deliver before `synced` is gone. */
  resync(source: Source): void {
    this.syncing.set(sourceId(source), { source, seen: new Set() });
  }

  synced(source: Source): void {
    const id = sourceId(source);
    const s = this.syncing.get(id);
    if (!s) return;
    this.syncing.delete(id);
    const raw = this.raw[source.bucket];
    const covered = [...raw.keys()].filter((k) => covers(source.key, k));
    for (const k of covered) {
      if (s.seen.has(k)) continue;
      raw.delete(k);
      if (source.bucket === "HGL_HOSTS") this.hostsWritten.delete(k);
      if (source.bucket === "HGL_STATE") this.stateWritten.delete(k);
    }
    this.schedule();
  }

  setContext(ctx: Partial<Omit<Context, "now" | "hostsAt" | "powerHistory">>, requestOrder?: number): void {
    if ("buildersSnapshot" in ctx) {
      const snapshot = ctx.buildersSnapshot;
      const cached = requestOrder === undefined ? snapshot === this.ctx.buildersSnapshot : requestOrder <= this.powerHistory.http;
      if (snapshot && cached) {
        // A cached query may be submitted again when Telemetry remounts.
        ctx = { ...ctx, buildersSnapshot: this.ctx.buildersSnapshot };
      } else {
        if (snapshot) {
          const history = this.powerHistory;
          history.http = requestOrder ?? ++this.powerSequence;
          for (const [key, order] of history.legacyRemovals) {
            if (order <= history.http) history.legacyRemovals.delete(key);
          }
        }
        this.observeRuns(snapshot ?? { builders: [], queued: [] });
      }
    }
    this.ctx = { ...this.ctx, ...ctx };
    this.schedule();
  }

  setConnection(connection: Connection, detail = ""): void {
    this.meta = { ...this.meta, connection, detail };
    this.emitMeta();
  }

  /** Derive now (ages move with the clock; tests call it directly). */
  flush(): void {
    if (this.timer) clearTimeout(this.timer);
    this.timer = null;
    const now = this.now();
    const skew = this.skew ?? 0;
    const hostsAt = new Map([...this.hostsWritten].map(([k, t]) => [k, t + skew]));
    const trainAt = new Map([...this.stateWritten].filter(([k]) => k.startsWith("train.")).map(([k, t]) => [k, t + skew]));
    // All tables see one job value, including history and delivery before the
    // first watch event. Keep the actual watch payload separate from HTTP.
    let raw = this.raw;
    if (this.observedRuns.size) {
      const runs = new Map(raw.HGL_BUILD);
      for (const [key, run] of this.observedRuns) {
        // Both values, when present, belong to the same revision.
        let detail;
        try { detail = JSON.parse(runs.get(key) ?? "null"); } catch { /* use the HTTP projection */ }
        runs.set(key, JSON.stringify({ ...detail, ...run }));
      }
      raw = { ...raw, HGL_BUILD: runs };
    }
    const next = derive(raw, {
      ...this.ctx, now, hostsAt, trainAt,
      runRevisions: this.runRevisions, powerHistory: this.powerHistory,
    });
    for (const t of TABLES) {
      const tx = diffRows(this.rows_[t.id], next[t.id]);
      this.rows_[t.id] = next[t.id];
      if (!isEmpty(tx)) this.listeners.get(t.id)?.forEach((l) => l(tx));
    }
    const counts: Record<string, number> = {};
    for (const tab of TABS) if (tab.count) counts[tab.id] = next[tab.tables[0].id].length;
    this.meta = { ...this.meta, notes: notes(this.raw, now), counts };
    this.emitMeta();
  }

  private schedule(): void {
    if (!this.timer) this.timer = setTimeout(() => this.flush(), this.delayMs);
  }

  /** Open issues per repository, from `backlog`. */
  openByRepo(): Map<string, number> {
    return parseBacklog(this.raw.HGL_STATE.get("backlog") ?? "").open;
  }

  /** Resolved public per-repository link metadata, once the console has said. */
  forgeLinks(): ForgeLinks | undefined {
    return this.ctx.forgeLinks;
  }

  /** A table's rows now. */
  rows(table: string): Row[] {
    return this.rows_[table] ?? [];
  }

  /** The table's rows now; `l` gets each change after. */
  subscribe(table: string, l: Listener): { rows: Row[]; unsubscribe: () => void } {
    const set = this.listeners.get(table) ?? new Set();
    set.add(l);
    this.listeners.set(table, set);
    return { rows: this.rows_[table] ?? [], unsubscribe: () => set.delete(l) };
  }

  // For React's useSyncExternalStore.
  onMeta = (l: () => void): (() => void) => {
    this.metaListeners.add(l);
    return () => this.metaListeners.delete(l);
  };
  getMeta = (): Meta => this.meta;

  private emitMeta(): void {
    this.metaListeners.forEach((l) => l());
  }
}
