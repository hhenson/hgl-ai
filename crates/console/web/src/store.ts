// The page's state: each bucket's values as the hub's watches deliver them, the tables
// derived from them, and the listeners each table's grid registers. A change to a value
// becomes, per table, one transaction of the rows that changed (by row id).

import { diffRows, isEmpty, type Row, type Transaction } from "./diff";
import type { ForgeLinks } from "./forge";
import { parseBacklog } from "./parse";
import { type Bucket, type Context, derive, emptyRaw, notes, type Raw, type Source, type TabNote, TABLES, TABS } from "./tables";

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
  private hostsRevisions = new Map<string, number>();
  private runRevisions = new Map<string, number>();
  /** When each `HGL_STATE` key was written, on the hub's clock. */
  private stateWritten = new Map<string, number>();
  /** This page's clock minus the hub's, as live writes show it (the smallest gap seen). */
  private skew: number | null = null;
  meta: Meta = { connection: "connecting", detail: "", updated: null, notes: {}, counts: {} };

  constructor(
    private ctx: Omit<Context, "now" | "hostsAt" | "hostsRevisions"> = { staleAfterMs: 3 * 86_400_000, hostsTtlMs: 120_000 },
    private now: () => number = Date.now,
    /** How long changes gather before the tables are derived again. */
    private delayMs = 50,
  ) {}

  /** A value put (`value`) or deleted (`null`); `written` is when the hub stored it, and
   *  `live` whether it arrived as it happened (not while a watch caught up). */
  put(bucket: Bucket, key: string, value: string | null, written?: number, live = false, revision?: number): void {
    if (value === null) this.raw[bucket].delete(key);
    else this.raw[bucket].set(key, value);
    if (bucket === "HGL_HOSTS") {
      if (value === null || revision === undefined) this.hostsRevisions.delete(key);
      else this.hostsRevisions.set(key, revision);
    }
    if (bucket === "HGL_BUILD" && key.startsWith("run.")) {
      if (value === null || revision === undefined) this.runRevisions.delete(key);
      else this.runRevisions.set(key, revision);
    }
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
    // Any watch covering the key catches up: an exact key, or `train.*` for a train.
    for (const s of this.syncing.values()) {
      if (s.source.bucket === bucket && covers(s.source.key, key)) s.seen.add(key);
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
      if (source.bucket === "HGL_HOSTS") {
        this.hostsWritten.delete(k);
        this.hostsRevisions.delete(k);
      }
      if (source.bucket === "HGL_STATE") this.stateWritten.delete(k);
      if (source.bucket === "HGL_BUILD") this.runRevisions.delete(k);
    }
    this.schedule();
  }

  setContext(ctx: Partial<Omit<Context, "now" | "hostsAt" | "hostsRevisions">>): void {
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
    const next = derive(this.raw, { ...this.ctx, now, hostsAt, hostsRevisions: this.hostsRevisions, runRevisions: this.runRevisions, trainAt });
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
