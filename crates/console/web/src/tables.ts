// The telemetry tables (docs/owner.md §3): one definition per table, and its rows
// derived from the hub's buckets. A row's `id` is the KV key where one key is one row,
// and a stable id from the value otherwise (`alpha#12` in `prs`).

import type { BuilderTelemetry, BuildersSnapshot, PowerObservation, RunningBuildInfo, Session } from "./api";
import type { Row } from "./diff";
import { forgeLinks, type ForgeLinks } from "./forge";
import { capabilityRows } from "./capabilities";
import { age, parseBacklog, parseLanded, parsePipeline, parsePrs, parseTrain, parseTrees, relative, type PipelineBuild, type Scheduled, span, stage, stampMs, type Tree } from "./parse";

/** Not `HGL_TREES`: its records hold paths; the trees come in `HGL_STATE/tasks`. */
export const BUCKETS = ["HGL_HOSTS", "HGL_STATE", "HGL_METRICS", "HGL_BUILD", "HGL_USAGE", "HGL_CAPS"] as const;
export type Bucket = (typeof BUCKETS)[number];
/** The `HGL_STATE` keys the page reads, each watched on its own: the hub's `viewer` user
 *  may read no other (`VIEWER_STATE_KEYS` in crates/proto). `train.*` is one token: a
 *  repository's train state, which its passes publish as each step changes. */
export const STATE_KEYS = ["prs", "backlog", "landed.log", "tasks", "mode", "hold", "power", "dispatch.idle", "train.*"] as const;
/** What one watch covers: a whole bucket, or one key of it. */
export interface Source {
  bucket: Bucket;
  key?: string;
}
/** The page's watches: every bucket whole, but `HGL_STATE` key by key. */
export const SOURCES: Source[] = BUCKETS.flatMap((bucket): Source[] =>
  bucket === "HGL_STATE" ? STATE_KEYS.map((key) => ({ bucket, key })) : [{ bucket }],
);
/** Each bucket's current values, by key. */
export type Raw = Record<Bucket, Map<string, string>>;

export function emptyRaw(): Raw {
  return Object.fromEntries(BUCKETS.map((b) => [b, new Map<string, string>()])) as Raw;
}

/** How a column is shown, filtered and sorted. A `stamp` holds the compact UTC stamp
 *  (`20261127T041100Z`, which sorts to the second) and shows relative time,
 *  with the owner's local time and UTC instant in its tooltip. */
export type Kind = "text" | "long" | "code" | "num" | "rank" | "age" | "stamp";

export interface Column {
  field: string;
  header: string;
  kind: Kind;
  /** What the column means: the header's tooltip and the table's key. */
  tip?: string;
  /** The row field holding the link the cell goes to. */
  href?: string;
  /** A second linked label shown after an arrow, for a task's pull request. */
  secondary?: { field: string; href: string };
}

export interface TableDef {
  id: string;
  caption: string;
  empty: string;
  sort?: [string, "asc" | "desc"];
  /** Sorts the rows `sort` leaves equal. */
  sortNext?: [string, "asc" | "desc"];
  columns: Column[];
  /** Fields shown only in the detail of a selected row. */
  detail?: Column[];
  /** The columns explained under the caption. */
  explain?: boolean;
}

export interface Tab {
  id: string;
  label: string;
  /** The tab's group in the strip: Fleet (what runs now), Delivery (what lands and
   *  builds), Insight (backlog and usage). The owner's Conversations and Status
   *  reports moved to the Owner pages (hgl-ai#728 phase 5). */
  group: Group;
  tables: TableDef[];
  /** The tab's label shows its first table's row count. */
  count?: boolean;
  /** A figure above the tables. */
  chart?: "usage" | "backlog";
}

/** The tab groups, in strip order. */
export const GROUPS = ["Fleet", "Delivery", "Insight"] as const;
export type Group = (typeof GROUPS)[number];

const c = (field: string, header: string, kind: Kind = "text", more: Partial<Column> = {}): Column => ({
  field,
  header,
  kind,
  ...more,
});

export const HOSTS: TableDef = {
  id: "hosts",
  caption: "Bridges and their seats",
  empty: "No live host.",
  columns: [
    c("seat", "Seat"), c("power", "Power"),
    c("state", "State", "text", { tip: "in a turn, waiting, paused, or idle" }),
    c("doing", "Doing now", "long", { href: "doing_url", secondary: { field: "doing_pr", href: "doing_pr_url" }, tip: "Idle, the task of the turn the seat runs now, or what a task-holding seat waits on" }),
    c("since", "Turn started", "stamp"),
    c("role", "Role"), c("host", "Host"), c("bridge", "Bridge PID", "num"), c("handover", "Handover"),
    c("runtime", "Runtime"), c("model", "Model"), c("effort", "Effort"),
    c("memcap_gb", "Memory cap (GB)", "num"), c("free_gb", "Free disk (GB)", "num"),
  ],
};
export const TASKS: TableDef = {
  id: "tasks",
  caption: "Tasks with a worktree; a tree outlives its turns, so 'Turn' says whether one runs now",
  empty: "No task in flight.",
  explain: true,
  sort: ["last_at", "desc"],
  columns: [
    c("task", "Task", "text", { href: "task_url", secondary: { field: "task_pr", href: "task_pr_url" } }),
    c("seat", "Seat"),
    c("work", "Work", "text", { tip: "Implementing the issue, or reviewing its pull request" }),
    c("stage", "Stage", "text", { tip: "From this seat's last note about the task: assigned, in progress, ready, in review, sent back, approved, blocked, done" }),
    c("turn", "Turn", "text", { tip: "Running: the seat is in a turn on this task now; idle: the tree waits for a note" }),
    c("turn_since", "Turn started", "stamp"),
    c("last", "Last note", "text", { tip: "The newest note about the task that this seat sent or got (or that went to all): its kind, and who sent it to whom" }),
    c("last_at", "Last note sent", "stamp"),
    c("age", "Tree age", "age", { tip: "How long the task's worktree has existed" }),
    c("stale", "Stale", "text", { tip: "The tree is older than stale_after" }),
  ],
};
export const PRS: TableDef = {
  id: "prs",
  caption: "Open pull requests",
  empty: "None open.",
  explain: true,
  columns: [
    c("pr", "Pull request", "text", { href: "pr_url" }),
    c("state", "State", "text", { tip: "Open, or draft" }),
    c("bot", "Review bot", "text", { tip: "The review bot on this head: clean, findings, reviewing, not reviewed, or at its usage limit" }),
    c("threads", "Unresolved threads", "num", { tip: "Review threads not resolved yet" }),
    c("checks", "CI checks", "text", { tip: "CI checks passed of all, on this head" }),
  ],
  detail: [c("head", "Head", "code"), c("rollup", "Checks rollup"), c("read", "Read", "stamp")],
};
export const TRAIN: TableDef = {
  id: "train", caption: "Admission preference set by train order", empty: "No preferred order.",
  columns: [c("repo", "Repository"), c("position", "Order", "num"), c("pr", "Pull request", "text", { href: "pr_url" }), c("state", "State")],
};
export const QUEUE: TableDef = {
  id: "queue",
  caption: "Claimable issues in the order work is handed out",
  empty: "Nothing claimable.",
  sort: ["pos", "asc"],
  columns: [
    c("pos", "Order", "rank"),
    c("issue", "Issue", "text", { href: "issue_url" }),
    c("title", "Title", "long"),
    c("class", "Class", "text", { tip: "Queue class from the repository’s configured work labels" }),
    c("opened", "Opened", "stamp"),
  ],
};
const UNASSIGNED: TableDef = {
  id: "unassigned",
  caption: "Open ready-labelled issues without a GitHub assignee",
  empty: "No unassigned issues in the latest reading.",
  columns: [c("issue", "Issue", "text", { href: "issue_url" })],
};
const IDLE_IMPLEMENTORS: TableDef = {
  id: "idle_implementors",
  caption: "Implementor seats without a task",
  empty: "No idle implementors in the latest reading.",
  sort: ["since", "asc"],
  columns: [c("seat", "Seat"), c("since", "Idle since", "stamp")],
};
export const LABELS: TableDef = {
  id: "labels",
  caption: "Open issues by label and repository, as a table",
  empty: "No backlog reading yet.",
  columns: [c("repo", "Repository"), c("label", "Label"), c("open", "Open", "num")],
};
export const BURNDOWN: TableDef = {
  id: "burndown",
  caption: "Burndown: open, opened, closed and net per day",
  empty: "No samples.",
  sort: ["day", "desc"],
  columns: [
    c("repo", "Repository"), c("day", "Day"), c("open", "Open", "num"), c("opened", "Opened", "num"),
    c("closed", "Closed", "num"), c("net", "Net", "num"),
  ],
};
const pipelineColumns = [
  c("state", "Current step"), c("why", "Why", "long"), c("builds", "Local builds", "long"),
  c("tier", "Tier", "num"), c("author", "Author"), c("receipt", "Receipt"),
  c("bot", "Review bot", "text", { tip: "Advisory: only its open P0 and P1 threads block, until resolved" }),
  c("since", "In state since", "stamp"), c("ready", "Ready since", "stamp"),
];
const pipelinePr = c("pr", "Task", "text", { href: "pr_url", secondary: { field: "task_pr", href: "task_pr_url" } });
/** Where a Landings row is from, and how old the coordinator's part is. */
const sourceColumn = c("source", "Source", "text", { tip: "The train writes each step as its pass makes it; fields it does not carry come from the coordinator's reading, whose age is shown here" });
export const SCHEDULED: TableDef = {
  id: "scheduled", caption: "Admitted train cars", empty: "No admitted cars.",
  sort: ["repo", "asc"], sortNext: ["position", "asc"],
  columns: [
    c("repo", "Repository"), c("position", "Position", "rank"), pipelinePr,
    c("rides", "Proposed main", "long"),
    c("eta", "Estimated landing", "text", { tip: "Based on typical successful build times for this repository and platform, including cars ahead. Excludes dispatch and merge delays." }),
    ...pipelineColumns, sourceColumn,
  ],
  detail: [c("head", "Head", "code"), c("base", "Built on", "code"), c("jobs", "Build jobs", "code"), c("gate", "Gate line", "code")],
};
export const ADMISSION: TableDef = {
  id: "admission", caption: "Awaiting admission in preferred order, then Ready and departed pull requests",
  empty: "No pull requests awaiting admission.",
  sort: ["repo", "asc"], sortNext: ["position", "asc"],
  columns: [
    c("repo", "Repository"), c("position", "Queue position", "rank"), pipelinePr,
    c("preference", "Admission preference", "num"), ...pipelineColumns, sourceColumn,
  ],
  detail: SCHEDULED.detail,
};
export const LANDINGS: TableDef = {
  id: "landings",
  caption: "Landed: the newest first; select a row for its merge commit",
  empty: "Nothing landed yet.",
  sort: ["when", "desc"],
  columns: [c("when", "Landed", "stamp"), c("pr", "Pull request", "text", { href: "pr_url" })],
  detail: [c("merge", "Merge commit", "code", { href: "merge_url" }), c("line", "Log line", "code")],
};
export const FLEET: TableDef = {
  id: "fleet",
  caption: "Mode, hold, stale trees and open questions",
  empty: "No reading yet.",
  columns: [c("item", "Item"), c("value", "Value", "long")],
};
export const RUNS: TableDef = {
  id: "runs",
  caption: "Recent build runs",
  empty: "No build run kept.",
  sort: ["started", "desc"],
  columns: [
    c("run", "Run", "code"), c("repo", "Repository"), c("head", "Head", "code"), c("host", "Builder"),
    c("platform", "Platform"), c("status", "Status"), c("placement", "Placement", "long"), c("started", "Started", "stamp"),
    c("wall_s", "Took (s)", "num", { tip: "Wall-clock seconds" }),
    c("errors", "Errors", "num"), c("passed", "Tests passed", "num"), c("failed", "Tests failed", "num"),
  ],
};
export const BUILDERS: TableDef = {
  id: "builders",
  caption: "Live builders",
  empty: "No live builder.",
  columns: [
    c("builder", "Builder"), c("platform", "Platform"), c("arch", "Arch"), c("executor", "Executor"),
    c("power", "Power"), c("state", "State"), c("reachable", "Reachable"),
    c("busy_slots", "Busy", "text"), c("queue_depth", "Queue", "num"),
    c("busy", "Busy slots", "num"), c("slots", "Slots", "num"),
    c("free_gb", "Free disk (GB)", "num"), c("toolchains", "Toolchains", "long"), c("updated", "Updated", "stamp"),
  ],
};
export const USAGE: TableDef = {
  id: "usage",
  caption: "The same as a table, one row per limit of each login",
  empty: "No usage record.",
  columns: [
    c("login", "Login"), c("scope", "Scope"), c("window", "Window"), c("used_pct", "Used %", "num"),
    c("resets", "Resets", "stamp"),
    c("risk", "Run-out risk", "long", { tip: "The burn rate so far in this window, against the time left before it resets" }),
    c("runtime", "Runtime"), c("host", "Host"), c("plan", "Plan"), c("observed", "Observed", "stamp"),
    c("limit", "Limit reached"),
    c("state", "State", "text", { tip: "replaced: its host signed in to another login of this runtime; not seen: not observed for longer than its shortest window. Both are greyed and left out of the meters." }),
  ],
};

const CAPABILITIES: TableDef = {
  id: "capabilities",
  caption: "Seat capabilities",
  empty: "No capability rows.",
  sort: ["seat", "asc"],
  sortNext: ["role", "asc"],
  columns: [
    c("seat", "Seat"), c("role", "Role"), c("source", "Source"),
    c("complexity", "Complexity"), c("risk", "Risk"), c("family", "Family"),
    c("pools", "Configured pools", "long"),
  ],
};

const POOL_PREFERENCES: TableDef = {
  id: "pool-preferences",
  caption: "Staged work preferences",
  empty: "No staged work preferences.",
  sort: ["source", "asc"],
  sortNext: ["rank", "asc"],
  columns: [
    c("source", "Source"), c("rank", "Order", "num"), c("class", "Class"),
    c("work", "Work"), c("seats", "Seats", "long"), c("models", "Models", "long"),
    c("hours", "Hours"), c("note", "Note", "long"),
  ],
};

export const TABS: Tab[] = [
  { id: "hosts", label: "Hosts and seats", group: "Fleet", tables: [HOSTS] },
  { id: "capabilities", label: "Capabilities", group: "Fleet", tables: [CAPABILITIES, POOL_PREFERENCES] },
  { id: "tasks", label: "Tasks", group: "Fleet", tables: [TASKS], count: true },
  { id: "prs", label: "Pull requests", group: "Fleet", tables: [PRS, TRAIN], count: true },
  { id: "queue", label: "Queue", group: "Fleet", tables: [QUEUE, UNASSIGNED, IDLE_IMPLEMENTORS], count: true },
  { id: "fleet", label: "Fleet", group: "Fleet", tables: [FLEET] },
  { id: "landings", label: "Landings", group: "Delivery", tables: [SCHEDULED, ADMISSION, LANDINGS] },
  { id: "builds", label: "Builds", group: "Delivery", tables: [RUNS, BUILDERS] },
  { id: "backlog", label: "Backlog", group: "Insight", tables: [LABELS, BURNDOWN], chart: "backlog" },
  { id: "usage", label: "Usage", group: "Insight", tables: [USAGE], chart: "usage" },
];

export const TABLES: TableDef[] = TABS.flatMap((t) => t.tables);

/** What the review bot's state of a head says. */
export const BOT: Record<string, string> = {
  clean: "✓ clean",
  findings: "⚠ findings",
  running: "… reviewing",
  none: "– not reviewed",
  limit: "⏸ at its limit",
};

/** A window's length in minutes: `5h`, `week`, `<n>m`; null for another. */
export function windowMinutes(w: string): number | null {
  if (w === "week") return 7 * 1440;
  if (w === "month") return 30 * 1440;
  const m = /^(\d+)([mhd])$/.exec(w);
  if (!m) return null;
  return +m[1] * (m[2] === "d" ? 1440 : m[2] === "h" ? 60 : 1);
}

/**
 * Why a usage record no longer describes a login in use (the rule of `hgl-ai usage show`):
 * `replaced` when its host reported another login of the runtime later, `not seen` when it
 * was observed longer ago than its shortest window. Null when it is current, or has no window
 * of a known length to judge by.
 */
export function usageState(u: Json, now: number): "replaced" | "not seen" | null {
  if (typeof u.replaced_by === "string" && u.replaced_by) return "replaced";
  const minutes = ((u.buckets ?? []) as Json[]).map((b) => windowMinutes(String(b.window))).filter((m): m is number => m !== null);
  const seen = stampMs(String(u.observed_at ?? ""));
  if (!minutes.length || seen === null) return null;
  return now - seen > Math.min(...minutes) * 60_000 ? "not seen" : null;
}

/**
 * Whether a table row is greyed as stale. Only the Usage table has such rows: `state` is an
 * ordinary field of the pull request, train and landing tables (hgl-ai#1230).
 */
export function staleRow(tableId: string, row: object | undefined): boolean {
  return tableId === USAGE.id && (row as { state?: unknown } | undefined)?.state != null;
}

export interface Risk {
  /** `ok`, `watch` (on pace for 80 % or more by the reset), `out` (runs out before it),
   *  `unknown` (no forecast), `reset` (the window has reset since the reading). */
  level: "ok" | "watch" | "out" | "unknown" | "reset";
  /** Percent used by the reset at the window's rate so far. */
  projected: number | null;
  /** When it reaches 100 % at that rate, if before the reset (ms). */
  outAt: number | null;
  text: string;
}

/**
 * The run-out risk of a limit: its burn rate so far in the window (used over the time since
 * the window started, as at `observed`) carried on to the reset. Too early in the window
 * (under a twentieth of it) to say.
 */
export function runOut(usedPct: number, resetsMs: number | null, window: string, observedMs: number | null, now: number): Risk {
  const len = windowMinutes(window);
  // A reading from a window that has ended says nothing of the one now.
  if (resetsMs !== null && resetsMs <= now)
    return { level: "reset", projected: null, outAt: null, text: "the window has reset since this reading" };
  if (usedPct >= 100) return { level: "out", projected: usedPct, outAt: observedMs, text: "limit reached" };
  if (resetsMs === null || len === null || observedMs === null)
    return { level: "unknown", projected: null, outAt: null, text: "no reset time to judge by" };
  const winMs = len * 60_000;
  const elapsed = winMs - (resetsMs - observedMs);
  if (elapsed < winMs / 20) return { level: "unknown", projected: null, outAt: null, text: "too early in the window to judge" };
  const rate = usedPct / elapsed;
  const exact = usedPct + rate * Math.max(0, resetsMs - observedMs);
  // Out only if it runs out before the reset, to the millisecond: reaching 100 % at the
  // reset itself is not out, though floating point may put the projection a hair over
  // 100 (r5 on #230). Decided before rounding: 100.45 % is over, and shows so.
  const outAt = rate > 0 ? observedMs + (100 - usedPct) / rate : null;
  if (outAt !== null && Math.round(outAt) < resetsMs) {
    const projected = Math.round(exact) <= 100 ? Math.ceil(exact * 10) / 10 : Math.round(exact);
    const left = outAt - now;
    return {
      level: "out",
      projected,
      outAt,
      text: `on pace for ${projected}%: runs out ${left > 0 ? `in about ${span(left / 60000)}` : "about now"}, ${span((resetsMs - outAt) / 60000)} before the reset`,
    };
  }
  const projected = Math.round(exact);
  return { level: exact >= 80 ? "watch" : "ok", projected, outAt: null, text: `on pace for ${projected}% by the reset` };
}

/** How a limit reads, from its unrounded percent used and its risk: `none` is no forecast
 *  (and not near the limit), never "on track". */
export type Severity = "ok" | "warn" | "crit" | "none" | "reset";

export function severity(usedPct: number, level: Risk["level"]): Severity {
  if (level === "reset") return "reset";
  if (usedPct >= 90 || level === "out") return "crit";
  if (usedPct >= 70 || level === "watch") return "warn";
  return level === "unknown" ? "none" : "ok";
}

/** The last watch operation survives a quiet reconnect that evicts its payload. */
interface PowerWrite {
  revision?: number;
  deleted: boolean;
  order: number;
}

export interface PowerHistory {
  hosts: Map<string, PowerWrite>;
  aggregate?: PowerWrite & { coveredThrough: number };
  members: Map<string, { signature: string; order: number; observation?: PowerObservation }>;
  legacyRemovals: Map<string, number>;
  http: number;
}

/** What the rows depend on besides the buckets. */
export interface Context {
  now: number;
  /** A worktree older than this is stale (`stale_after`). */
  staleAfterMs: number;
  /** Open questions by priority, from the console's API (the page cannot read threads). */
  openQuestions?: Record<string, number> | null;
  /** A host or builder record lives this long without a heartbeat (`HOSTS_TTL`). */
  hostsTtlMs: number;
  /** When each `HGL_HOSTS` key was last written, on this page's clock. Its expiry sends
   *  a watch nothing, so an older record is dropped here. */
  hostsAt?: Map<string, number>;
  powerHistory?: PowerHistory;
  /** Highest run revision seen, including deletions without a corresponding row. */
  runRevisions?: ReadonlyMap<string, number>;
  /** Resolved public per-repository link metadata (from the console's API). */
  forgeLinks?: ForgeLinks;
  workLabels?: Session["work_labels"];
  /** `[github] repos` (from the console's API): a landing of another is no row; none are
   *  shown while these are not known. */
  githubRepos?: readonly string[];
  /** When each train key was written, on this page's clock (the hub's, skewed): how old
   *  the train's own view is. */
  trainAt?: Map<string, number>;
  /** Server-side `Bus::builders()` + `HGL_BUILD` projection (overlaying `HGL_STATE/builder.*`
   *  and inbox queue depths, which `viewer` does not read). */
  buildersSnapshot?: BuildersSnapshot | null;
}

/** Runs and landings shown; burndown days per repository. */
export const RUNS_MAX = 40;
export const LANDINGS_MAX = 50;
export const BURNDOWN_DAYS = 14;

// eslint-disable-next-line @typescript-eslint/no-explicit-any
type Json = any;

function json(v: string): Json | null {
  try {
    return JSON.parse(v);
  } catch {
    return null;
  }
}

const day = (d: string) => (/^\d{8}$/.test(d) ? `${d.slice(0, 4)}-${d.slice(4, 6)}-${d.slice(6)}` : d);
const opt = <T,>(v: T | undefined | null) => (v === undefined ? null : v);

function sortedKeys(m: Map<string, string>): string[] {
  return [...m.keys()].sort();
}

/** A live update must belong to the exact job and proposed main in the snapshot. */
function jobRun(b: PipelineBuild, p: Scheduled, runs: Map<string, string>): Json | null {
  if (!b.job) return null;
  const run = json(runs.get(`run.${b.job}`) ?? "");
  return run?.id === b.job && run.repo === p.repo && run.platform === b.platform &&
    run.head === p.head && run.base === p.base ? run : null;
}

/** Reservation key order says nothing about the age of an advertisement. */
function keepHeartbeat<T>(rows: Map<string, T>, key: string, row: T): void {
  if (preferHeartbeat(row, rows.get(key), true)) rows.set(key, row);
}

/** Key the aggregate by the same identities used by the direct host watch. */
export function powerMembers(value?: string): Map<string, Json> {
  const members = new Map<string, Json>();
  const durable = json(value ?? "");
  if (Array.isArray(durable)) {
    for (const member of durable) {
      const h = member?.bridge;
      if (h) keepHeartbeat(members, h.bridge ? `bridge.${h.host}.${h.bridge.id}` : h.host, h);
      if (member?.builder) keepHeartbeat(members, `builder.${member.builder.label}`, member.builder);
    }
  }
  return members;
}

function comparePower(a?: PowerObservation, b?: PowerObservation): number {
  if (!a || !b || a.source !== b.source) return 0;
  if (a.revision !== b.revision) return a.revision - b.revision;
  // The TTL can elapse at the same durable revision. A wake always writes
  // a new revision, even if its heartbeat stamp is the same second.
  return a.source === "power" && b.source === "power" ? a.effective_at - b.effective_at : 0;
}

function preferHeartbeat(live: Json, snapshot: Json, watchWinsTie: boolean): boolean {
  if (!live || !snapshot) return !!live;
  const bySource = comparePower(live.power_observation, snapshot.power_observation);
  if (bySource) return bySource > 0;
  const written = stampMs(live.updated_at) ?? 0;
  const observed = stampMs(snapshot.updated_at) ?? 0;
  return written > observed || (written === observed && watchWinsTie);
}

interface Heartbeat {
  row: Json;
  watched: boolean;
  order: number;
}

/** Compare observations from the same bucket first. Only the winners may
 *  compete by heartbeat stamp, since a lower revision can have a later stamp. */
function chooseHeartbeat(a: Heartbeat | undefined, b: Heartbeat | undefined): Heartbeat | undefined {
  if (!a || !b) return a ?? b;
  // Match current_power on the server. Delivery order only breaks ties
  // within one source or when a legacy row lacks source evidence.
  const left = a.row.power_observation?.source;
  const right = b.row.power_observation?.source;
  const winsTie = left && right && left !== right ? left === "power"
    : a.order === b.order ? a.watched || !b.watched : a.order > b.order;
  return preferHeartbeat(a.row, b.row, winsTie) ? a : b;
}

/** A purge and an aggregate omission are evidence even without a live row.
 *  Only compare revisions within the bucket that supplied the HTTP sample.
 *  An omission covers only reservations known to predate the scan. */
function powerStatus(history: PowerHistory | undefined, key: string, sample?: PowerObservation | null): "current" | "superseded" | "omitted" {
  if (!history) return "current";
  if (!sample) return (history.legacyRemovals.get(key) ?? 0) <= history.http ? "current" : "superseded";
  if (sample.source === "power") {
    const member = history.members.get(key);
    // The aggregate keeps the highest revision per label. A surviving
    // lower revision also proves the higher one was absent from the scan.
    if (member && (!member.observation || sample.revision <= member.observation.revision)) {
      return comparePower(sample, member.observation) >= 0 ? "current" : "superseded";
    }
    return sample.revision > (history.aggregate?.coveredThrough ?? 0) ? "current" : "omitted";
  }
  const write = history.hosts.get(key);
  const current = write?.revision === undefined || sample.revision > write.revision ||
    (sample.revision === write.revision && !write.deleted);
  return current ? "current" : "superseded";
}

function runStatus(run: Json, sleepingBuilders: Set<string>, sleepingHosts: Set<string>): string {
  const sleeping = sleepingBuilders.has(run.host) || (!run.builder_job && sleepingHosts.has(run.host));
  return sleeping && ["running", "queued", "stale"].includes(run.status) ? "paused" : run.status;
}

function liveBuild(b: PipelineBuild, p: Scheduled, runs: Map<string, string>, sleepingBuilders: Set<string>, sleepingHosts: Set<string>): PipelineBuild {
  if (b.state !== "queued" && b.state !== "building") return b;
  const run = jobRun(b, p, runs);
  if (!run) return b.builder && sleepingBuilders.has(b.builder) ? { ...b, state: "paused" } : b;
  const state = ({ queued: "queued", running: "building", stale: "stale", paused: "paused", pass: "pass", fail: "fail", "not-run": "not run", stopped: "not run" } as Record<string, string>)[runStatus(run, sleepingBuilders, sleepingHosts)];
  return state ? { ...b, state } : b;
}

function waitingForBuild(state: string): boolean {
  return state === "waiting for build" || state === "building ahead";
}

/**
 * Fill the fields a train's row does not carry (tier, author, the receipt at the head,
 * the review bot, the gate line) from the coordinator's row for the same pull request.
 * The caller marks the row with the snapshot's age; the train's own fields never change.
 */
function fillFromSnapshot(row: Scheduled, snap: Scheduled | undefined): { row: Scheduled; borrowed: boolean } {
  if (!snap) return { row, borrowed: false };
  let borrowed = false;
  const take = <T,>(mine: T | null | undefined, theirs: T | null | undefined): T | null => {
    if ((mine === null || mine === undefined) && theirs !== null && theirs !== undefined) {
      borrowed = true;
      return theirs;
    }
    return mine ?? null;
  };
  const filled: Scheduled = {
    ...row,
    preference: take(row.preference, snap.preference),
    base: take(row.base, snap.base),
    tier: take(row.tier, snap.tier),
    author: take(row.author, snap.author),
    receipt: take(row.receipt, snap.receipt),
    bot: take(row.bot, snap.bot),
    ready: take(row.ready, snap.ready),
    gate: take(row.gate, snap.gate),
  };
  return { row: filled, borrowed };
}

function currentStep(p: Scheduled, builds: PipelineBuild[]): string {
  if (!waitingForBuild(p.state)) return p.state;
  for (const [state, label] of [["fail", "build failed"], ["not run", "build did not run"], ["stale", "build stale"], ["building", "building"], ["paused", "build paused"]]) {
    const platforms = builds.filter((b) => b.state === state).map((b) => b.platform);
    if (platforms.length) return `${label} on ${platforms.join(", ")}`;
  }
  if (builds.length && builds.every((b) => b.state === "pass")) return "waiting for gate";
  return p.state;
}

/** Median successful run duration by repository and platform, from retained build history. */
function typicalDurations(runs: Map<string, string>): Map<string, number> {
  const samples = new Map<string, number[]>();
  for (const [key, value] of runs) {
    if (!key.startsWith("run.")) continue;
    const run = json(value);
    if (run?.status !== "pass" || !Number.isFinite(run.wall_ms) || run.wall_ms <= 0) continue;
    const group = `${run.repo}/${run.platform}`;
    const times = samples.get(group) ?? [];
    times.push(run.wall_ms);
    samples.set(group, times);
  }
  const typical = new Map<string, number>();
  for (const [group, times] of samples) {
    times.sort((a, b) => a - b);
    const mid = Math.floor(times.length / 2);
    typical.set(group, times.length % 2 ? times[mid] : (times[mid - 1] + times[mid]) / 2);
  }
  return typical;
}

/** Parallel platforms finish at the slowest required build. Human and hosted waits
 * have no local duration. Don't promise an instant finish once a run exceeds its median. */
function buildRemaining(p: Scheduled, builds: PipelineBuild[], typical: Map<string, number>,
                        runs: Map<string, string>, now: number): number | null {
  if (p.state === "would merge" || p.state === "merging") return 0;
  if ((!waitingForBuild(p.state) && p.state !== "entered") || builds.length === 0) return null;
  let remaining = 0;
  for (const b of builds) {
    if (b.state === "pass") continue;
    if (!["queued", "building", "missing"].includes(b.state)) return null;
    const duration = typical.get(`${p.repo}/${b.platform}`);
    if (duration === undefined) return null;
    const run = b.state === "building" ? jobRun(b, p, runs) : null;
    const started = run?.status === "running" ? stampMs(run.started_at) : null;
    const left = duration - (started === null ? 0 : Math.max(0, now - started));
    if (left <= 0) return null;
    remaining = Math.max(remaining, left);
  }
  return remaining;
}

export interface NestedRunningBuild {
  id: string;
  short_id: string;
  repo: string;
  issue: number | null;
  pr: number | null;
  title: string | null;
  label: string;
  url: string | null;
  head_short: string;
  head_url: string | null;
  step_text: string;
  started_at: string;
  requester: string | null;
  status: string;
}

export function shortBuildId(id: string): string {
  return id.replace(/^\d{8}-/, "");
}

function formatStepText(step: string | null, index: number | null, total: number | null): string {
  if (step && index !== null && total !== null) return `${step} ${index}/${total}`;
  if (step && index !== null) return `${step} #${index}`;
  if (step) return step;
  if (index && total !== null) return `${index}/${total} steps finished`;
  if (index) return `${index} steps finished`;
  return "preparing";
}

function formatBuildWait(b: { id: string; host: string; status: string }): string {
  const shortId = shortBuildId(b.id);
  const note = b.status === "queued" ? ", queued" : b.status === "paused" ? ", paused" : "";
  return `${shortId} (${b.host}${note})`;
}

/** Every table's rows, in display order. */
export function derive(raw: Raw, ctx: Context): Record<string, Row[]> {
  const out = capabilityRows(raw.HGL_CAPS);
  const state = (k: string) => raw.HGL_STATE.get(k) ?? "";

  const gh = forgeLinks(ctx.forgeLinks);
  const prs = parsePrs(state("prs"));
  const pipeline = parsePipeline(state("prs"));
  const taskPr = new Map(prs.taskPrs.map((p) => [`${p.repo}#${p.issue}`, p.pr]));
  const prTask = new Map(prs.taskPrs.map((p) => [`${p.repo}#${p.pr}`, p.issue]));
  const openPrSet = new Set(prs.rows.map((p) => `${p.repo}#${p.number}`));
  const prByHead = new Map(prs.rows.map((p) => [`${p.repo}#${p.head}`, p.number]));
  const carByJob = new Map<string, number>();
  const carByHead = new Map<string, number>();
  const carActiveByRepoPr = new Map<string, { id: string; host: string; status: string }[]>();
  for (const c of pipeline.rows) {
    carByHead.set(`${c.repo}#${c.head}#${c.base ?? ""}`, c.pr);
    for (const b of c.builds) {
      if (b.job) carByJob.set(b.job, c.pr);
      if ((b.state === "building" || b.state === "queued" || b.state === "paused") && b.builder) {
        const key = `${c.repo}#${c.pr}`;
        const list = carActiveByRepoPr.get(key) ?? [];
        list.push({ id: b.job ?? `${c.repo}-${c.pr}-${b.platform}`, host: b.builder, status: b.state === "building" ? "running" : b.state });
        carActiveByRepoPr.set(key, list);
      }
    }
  }
  const trees = parseTrees(state("tasks"));
  const activeReviewByRepoPr = new Map<string, Tree[]>();
  const activeTreesByHostSeat = new Map<string, Tree[]>();
  const activeTreesBySeat = new Map<string, Tree[]>();
  for (const t of trees) {
    const st = stage(t.last, !!t.review);
    if (st === "done") continue;
    const hs = `${t.host}/${t.seat}`;
    activeTreesByHostSeat.set(hs, [...(activeTreesByHostSeat.get(hs) ?? []), t]);
    activeTreesBySeat.set(t.seat, [...(activeTreesBySeat.get(t.seat) ?? []), t]);
    if (t.review) {
      const k = `${t.repo}#${t.issue}`;
      activeReviewByRepoPr.set(k, [...(activeReviewByRepoPr.get(k) ?? []), t]);
    }
  }

  /** Running turns by `host/seat`. */
  const turns = new Map<string, Json>();
  const seatRecords: { id: string; host: Record<string, unknown>; power: string; seat: Json; revision?: number; written: number }[] = [];
  out.hosts = [];
  out.builders = [];
  // Keep the full watched bridge record for seats and main-node policy.
  // HTTP bridge samples carry power only.
  const records = new Map<string, Heartbeat>();
  const history = ctx.powerHistory;
  const direct = new Map<string, Heartbeat>();
  const reservations = new Map<string, Heartbeat>();
  const winner = (key: string) => chooseHeartbeat(reservations.get(key), direct.get(key));
  const builderLabels = new Set<string>();
  const watch = (bucket: Map<string, Heartbeat>, key: string, row: Json, order: number) => {
    bucket.set(key, { row, watched: true, order });
    if (key.startsWith("builder.")) builderLabels.add(row.label);
    else records.set(key, winner(key)!);
  };
  const observeHttp = (key: string, row: Json) => {
    const bucket = row.power_observation?.source === "power" ? reservations : direct;
    const sample = { row, watched: false, order: history?.http ?? 0 };
    bucket.set(key, chooseHeartbeat(sample, bucket.get(key))!);
  };
  const sleepingBuilders = new Set<string>();
  const sleepingHosts = new Set<string>();
  for (const key of sortedKeys(raw.HGL_HOSTS)) {
    const at = ctx.hostsAt?.get(key);
    if (at !== undefined && ctx.now - at > ctx.hostsTtlMs) continue;
    const v = json(raw.HGL_HOSTS.get(key)!);
    const write = history?.hosts.get(key);
    if (!v || typeof v !== "object") continue;
    if (write?.revision !== undefined) v.power_observation = { source: "hosts", revision: write.revision };
    watch(direct, key, v, write?.order ?? 0);
  }
  for (const [key, member] of powerMembers(state("power"))) {
    if (member.main_node && !member.bridge) {
      const peers = [...records.values()].filter(other => other.row.host === member.host);
      if (peers.length) {
        for (const other of peers) other.row = { ...other.row, main_node: true, portable: other.row.portable || member.portable };
        continue;
      }
    }
    watch(reservations, key, member, history?.members.get(key)?.order ?? 0);
  }
  const bridgeKeys = new Set(records.keys());
  for (const [key, bridge] of Object.entries(ctx.buildersSnapshot?.bridge_power ?? {})) {
    // A purge in one bucket cannot retire the other bucket's observation.
    for (const sample of [bridge, bridge.alternate]) {
      if (!sample || powerStatus(history, key, sample.power_observation) !== "current") continue;
      observeHttp(key, sample);
      bridgeKeys.add(key);
    }
  }
  // Older responses express bridge sleep only as a paused foreground run
  // on an awake builder. An explicit watch wake can supersede that hint.
  if (!ctx.buildersSnapshot?.bridge_power) {
    for (const b of ctx.buildersSnapshot?.builders ?? []) {
      if (b.power !== "awake") continue;
      for (const r of b.running) {
        if (r.builder_job || r.status !== "paused" || (r.revision ?? 0) < (ctx.runRevisions?.get(`run.${r.id}`) ?? 0)) continue;
        const awake = [...records.values()].some(({ row: v, order }) => v.host === r.host && (v.power?.state ?? "awake") === "awake" &&
          (!stampMs(v.updated_at) || preferHeartbeat(v, { updated_at: b.updated_at }, order >= (history?.http ?? 0))));
        if (!awake) sleepingHosts.add(r.host);
      }
    }
  }
  for (const key of bridgeKeys) {
    const sample = winner(key)!;
    const power = sample.watched ? sample.row.power?.state ?? "awake" : sample.row.power;
    if (power !== "awake") sleepingHosts.add(sample.row.host);
    const v = sample.watched ? sample.row : records.get(key)?.row;
    if (!v) continue;
    const at = ctx.hostsAt?.get(key);
    const seats = (v.seats ?? []) as Json[];
    const bridge = v.bridge as Json | undefined;
    const host = {
      power: v.main_node ? (v.can_sleep ? "invalid: main node claims sleep capability" : v.portable ? "main node (laptop: must stay awake)" : "main node") : power, host: v.host, bridge: bridge?.pid ?? null, memcap_gb: v.memcap_gb, free_gb: v.work_root_free_gb,
      handover: bridge?.upgrading ? `Upgrading: ${seats.filter((s) => s.turn).length} turns left` : null,
    };
    const none = { seat: null, state: null, doing: null, doing_url: null, since: null, role: null, runtime: null, model: null, effort: null };
    if (!seats.length) out.hosts.push({ id: key, ...host, ...none });
    for (const s of seats) {
      seatRecords.push({
        id: `${v.host}/${s.seat}`,
        host,
        power,
        seat: s,
        revision: v.power_observation?.source === "hosts" ? v.power_observation.revision : undefined,
        written: at ?? stampMs(v.updated_at) ?? 0,
      });
    }
  }

  // Select one heartbeat per lane for the row and every view of its jobs.
  const directSnapshots = new Map<string, BuilderTelemetry>();
  const reservationSnapshots = new Map<string, BuilderTelemetry>();
  for (const b of ctx.buildersSnapshot?.builders ?? []) {
    builderLabels.add(b.label);
    const key = `builder.${b.label}`;
    const status = powerStatus(history, key, b.power_observation);
    // A released reservation cannot supply the surviving member's state.
    if (status === "omitted" && history?.members.has(key)) continue;
    keepHeartbeat(b.power_observation?.source === "power" ? reservationSnapshots : directSnapshots, b.label, b);
    if (status === "current") observeHttp(key, b);
  }
  const builderRows = [...builderLabels].sort().map(label => {
    const key = `builder.${label}`;
    const sample = winner(key);
    const preferLive = sample?.watched ?? false;
    const live = preferLive ? sample?.row : undefined;
    const heartbeat: BuilderTelemetry | undefined = preferLive ? undefined : sample?.row;
    // Only HTTP carries the server's drain and retire decisions. When the
    // watch wins, keep the advertisement from that same source for state.
    const fromHosts = directSnapshots.get(label);
    const fromPower = reservationSnapshots.get(label);
    const directWatch = preferLive && sample === direct.get(key);
    const snap = heartbeat ?? (directWatch ? fromHosts ?? fromPower : fromPower ?? fromHosts);
    const power = preferLive ? live.power?.state ?? "awake" : heartbeat?.power ?? "awake";
    if (power !== "awake") sleepingBuilders.add(label);
    return { label, live, snap, preferLive, power };
  });

  // Merge active builds from live `HGL_BUILD/run.*` watches and server `buildersSnapshot`.
  const snapRunsById = new Map<string, RunningBuildInfo>();
  if (ctx.buildersSnapshot) {
    const { builders, queued } = ctx.buildersSnapshot;
    for (const r of [...builders.flatMap(b => b.running), ...queued]) {
      if ((r.revision ?? 0) < (ctx.runRevisions?.get(`run.${r.id}`) ?? 0)) continue;
      snapRunsById.set(r.id, r);
    }
  }
  const activeRunsById = new Map<string, RunningBuildInfo>();
  const finishedRunIds = new Set<string>();
  for (const [key, rawVal] of raw.HGL_BUILD) {
    if (!key.startsWith("run.")) continue;
    const s = json(rawVal);
    if (!s || typeof s.id !== "string") continue;
    const status = s.status === "queued" ? s.status : runStatus(s, sleepingBuilders, sleepingHosts);
    if (!["running", "paused", "queued"].includes(status)) {
      finishedRunIds.add(s.id);
      continue;
    }
    const snap = snapRunsById.get(s.id);
    const steps = Array.isArray(s.steps) ? (s.steps as Json[]) : [];
    const running = steps.filter((step) => step?.status === "running");
    const active = running[0];
    const currentStep = active ? active.name + (running.length > 1 ? ` +${running.length - 1}` : "") : null;
    const stepIndex = active ? active.index ?? steps.indexOf(active) + 1 : steps.length;
    const rawIssue = typeof s.issue === "number" && s.issue > 0 ? s.issue : (snap?.issue ?? null);
    let pr: number | null = carByJob.get(s.id) ?? null;
    if (pr === null && typeof s.head === "string") {
      pr = carByHead.get(`${s.repo}#${s.head}#${s.base ?? ""}`) ?? prByHead.get(`${s.repo}#${s.head}`) ?? null;
    }
    if (pr === null && rawIssue !== null) {
      pr = s.base || openPrSet.has(`${s.repo}#${rawIssue}`) ? rawIssue : taskPr.get(`${s.repo}#${rawIssue}`) ?? null;
    }
    pr ??= snap?.pr ?? null;
    let issue = rawIssue;
    if (issue === null && pr === null && typeof s.requester === "string") {
      const seatTree = (activeTreesBySeat.get(s.requester) ?? []).find((t) => t.repo === s.repo);
      if (seatTree) {
        issue = seatTree.issue;
        pr = seatTree.review ? seatTree.issue : (taskPr.get(`${s.repo}#${seatTree.issue}`) ?? null);
      }
    }
    activeRunsById.set(s.id, {
      id: s.id,
      repo: s.repo,
      issue,
      pr,
      title: snap && snap.repo === s.repo && snap.pr === pr ? snap.title : null,
      head: typeof s.head === "string" ? s.head : (snap?.head ?? null),
      base: typeof s.base === "string" ? s.base : (snap?.base ?? null),
      host: s.host,
      platform: s.platform,
      status,
      started_at: s.started_at ?? snap?.started_at ?? "",
      requester: typeof s.requester === "string" ? s.requester : (snap?.requester ?? null),
      current_step: currentStep ?? s.current_step ?? null,
      step_index: s.step_index ?? stepIndex,
      total_steps: typeof s.total_steps === "number" ? s.total_steps : (snap?.total_steps ?? null),
    });
  }
  for (const [id, snap] of snapRunsById) {
    if (!activeRunsById.has(id) && !finishedRunIds.has(id)) {
      const status = snap.status === "queued" ? snap.status : runStatus(snap, sleepingBuilders, sleepingHosts);
      activeRunsById.set(id, { ...snap, status });
    }
  }

  const runningByHost = new Map<string, NestedRunningBuild[]>();
  const queuedCountByHost = new Map<string, number>();
  const activeBuildsByRequester = new Map<string, RunningBuildInfo[]>();
  const activeBuildsByRepoPr = new Map<string, RunningBuildInfo[]>();
  for (const r of activeRunsById.values()) {
    if (r.requester) {
      activeBuildsByRequester.set(r.requester, [...(activeBuildsByRequester.get(r.requester) ?? []), r]);
    }
    if (r.pr !== null) {
      const k = `${r.repo}#${r.pr}`;
      activeBuildsByRepoPr.set(k, [...(activeBuildsByRepoPr.get(k) ?? []), r]);
    }
    if (r.status === "queued") {
      queuedCountByHost.set(r.host, (queuedCountByHost.get(r.host) ?? 0) + 1);
      continue;
    }
    const targetNum = r.pr ?? r.issue;
    const baseLabel = targetNum !== null ? `${r.repo}#${targetNum}` : r.repo;
    const label = r.title ? `${baseLabel} ${r.title}` : baseLabel;
    const url = r.pr !== null ? gh.pull(r.repo, r.pr) : r.issue !== null ? gh.issue(r.repo, r.issue) : null;
    const headFull = r.head ?? "";
    const nested: NestedRunningBuild = {
      id: r.id,
      short_id: shortBuildId(r.id),
      repo: r.repo,
      issue: r.issue,
      pr: r.pr,
      title: r.title,
      label,
      url,
      head_short: headFull.slice(0, 8),
      head_url: headFull ? gh.commit(r.repo, headFull) : null,
      step_text: formatStepText(r.current_step, r.step_index, r.total_steps),
      started_at: r.started_at,
      requester: r.requester,
      status: r.status,
    };
    runningByHost.set(r.host, [...(runningByHost.get(r.host) ?? []), nested]);
  }
  for (const list of runningByHost.values()) {
    list.sort((a, b) => (a.started_at < b.started_at ? -1 : a.started_at > b.started_at ? 1 : a.id.localeCompare(b.id)));
  }

  for (const { label, live, snap, preferLive, power } of builderRows) {
    const reachable = preferLive ? Boolean(live.reachable) : (snap ? snap.reachable : Boolean(live?.reachable));
    const reason = preferLive ? opt(live.reason) : (snap ? snap.reason : opt(live?.reason));
    const busy = preferLive ? Number(live.busy ?? 0) : (snap ? snap.busy : Number(live?.busy ?? 0));
    const slots = preferLive ? Number(live.slots ?? 0) : (snap ? snap.slots : Number(live?.slots ?? 0));
    const restart = preferLive ? live.restart_window : snap?.restart_window;
    const boot = preferLive ? live.remote_boot : snap?.remote_boot;
    const advertised = snap ? (snap.advertised_state || snap.state) : String(live?.state ?? "active");
    const baseState = restart && advertised !== "retired" ? "draining" : advertised;
    const expectedOutage = restart && Date.parse(restart.starts_at) <= ctx.now && ctx.now < Date.parse(restart.ends_at);
    const effectiveState = reachable ? baseState : expectedOutage ? "expected restart" : "unreachable";
    const executorRaw = preferLive ? (live.proxy ? `${live.executor} via ${live.proxy}` : live.executor) : (snap ? (snap.proxy ? `${snap.executor} via ${snap.proxy}` : snap.executor) : "");
    const toolObj = ((preferLive ? live.toolchains : snap?.toolchains ?? live?.toolchains) ?? {}) as Record<string, string>;
    const tools = Object.entries(toolObj).map(([k, t]) => `${k} ${t}`);
    // activeRunsById already merged snapshot-only deliveries with the live
    // owner of each run. A stale per-host total would count a move twice.
    const queueDepth = queuedCountByHost.get(label) ?? 0;
    out.builders.push({
      id: `builder.${label}`,
      builder: label,
      platform: preferLive ? live.platform : (snap?.platform ?? live?.platform),
      arch: preferLive ? live.arch : (snap?.arch ?? live?.arch),
      executor: executorRaw,
      power,
      state: effectiveState,
      reachable: reachable ? "yes" : reason && !expectedOutage ? `no: ${reason}` : "no",
      remote_boot: boot?.at,
      remote_reboot: Boolean(boot?.previous_at),
      restart_starts_at: restart?.starts_at,
      busy,
      slots,
      busy_slots: `${busy}/${slots}`,
      queue_depth: queueDepth,
      free_gb: preferLive ? opt(live.free_gb) : opt(snap?.free_gb ?? live?.free_gb),
      toolchains: tools.join(", "),
      updated: preferLive ? opt(live.updated_at) : opt(snap?.updated_at ?? live?.updated_at),
      running: runningByHost.get(label) ?? [],
    });
  }

  const seatRows = new Map<string, { revision?: number; written: number; row: Row; turn: Json }>();
  for (const { id, host, power, seat: s, revision, written } of seatRecords) {
    const existing = seatRows.get(id);
    if (existing && (existing.revision !== undefined && revision !== undefined
      ? existing.revision > revision
      : existing.written > written)) continue;
    const t = s.turn as Json;
    let seatState = "idle";
    let doing = "idle";
    let url: string | null = null;
    let pr: number | undefined;
    let linkRepo: string | null = null;
    if (t?.task) {
      seatState = power !== "awake" ? "paused" : "in a turn";
      const key = `${t.task.repo}#${t.task.issue}`;
      const reviewIssue = t.review ? prTask.get(key) : undefined;
      const issue = t.review ? (reviewIssue ?? t.task.issue) : t.task.issue;
      doing = `${t.task.repo} #${issue}${t.review ? " (review)" : ""}`;
      linkRepo = t.task.repo;
      url = gh.issue(t.task.repo, issue);
      pr = t.review ? (reviewIssue === undefined ? undefined : t.task.issue) : taskPr.get(key);
    } else if (t) {
      seatState = power !== "awake" ? "paused" : "in a turn";
      doing = "inbox: notes outside a task";
    } else {
      const seatTrees = (activeTreesByHostSeat.get(id) ?? activeTreesBySeat.get(s.seat) ?? [])
        .slice()
        .sort((a, b) => (b.last?.at ?? b.created).localeCompare(a.last?.at ?? a.created));
      const primaryTree = seatTrees[0];
      if (primaryTree) {
        const key = `${primaryTree.repo}#${primaryTree.issue}`;
        const reviewIssue = primaryTree.review ? prTask.get(key) : undefined;
        const issue = primaryTree.review ? (reviewIssue ?? primaryTree.issue) : primaryTree.issue;
        linkRepo = primaryTree.repo;
        url = gh.issue(primaryTree.repo, issue);
        pr = primaryTree.review ? (reviewIssue === undefined ? undefined : primaryTree.issue) : taskPr.get(key);
      }
      const directBuilds = activeBuildsByRequester.get(s.seat) ?? [];
      if (directBuilds.length) {
        seatState = "waiting";
        doing = `waiting: build ${directBuilds.map(formatBuildWait).join(", ")}`;
        if (!url && directBuilds[0]) {
          const b = directBuilds[0];
          linkRepo = b.repo;
          if (b.pr !== null) {
            pr = b.pr;
            url = gh.pull(b.repo, b.pr);
          } else if (b.issue !== null) {
            url = gh.issue(b.repo, b.issue);
          }
        }
      } else if (primaryTree) {
        const st = stage(primaryTree.last, !!primaryTree.review);
        const heldPr = primaryTree.review ? primaryTree.issue : pr;
        const prKey = heldPr === undefined ? null : `${primaryTree.repo}#${heldPr}`;
        const prBuilds = prKey
          ? (activeBuildsByRepoPr.get(prKey) ?? carActiveByRepoPr.get(prKey) ?? []).filter((b) => !finishedRunIds.has(b.id))
          : [];
        const reviewers = prKey && !primaryTree.review
          ? (activeReviewByRepoPr.get(prKey) ?? []).filter((r) => r.last?.kind !== "receipt")
          : [];
        seatState = "waiting";
        if (primaryTree.review && primaryTree.last?.kind === "receipt") {
          doing = "waiting: controller";
        } else if (st === "blocked") {
          doing = "waiting: blocked";
        } else if (prBuilds.length) {
          doing = `waiting: build ${prBuilds.map(formatBuildWait).join(", ")}`;
        } else if (reviewers.length) {
          doing = `waiting: review ${reviewers.map((r) => r.seat).join(", ")}`;
        } else if (st === "approved") {
          doing = "waiting: landing";
        } else if (st === "ready" || (st === "in review" && !primaryTree.review)) {
          doing = "waiting: review";
        } else {
          doing = "waiting: turn";
        }
      }
    }
    seatRows.set(id, { revision, written, turn: t, row: {
      id,
      ...host,
      seat: s.seat,
      state: seatState,
      doing: t && power !== "awake" ? `paused: ${doing}` : doing,
      doing_url: url,
      doing_pr: pr === undefined ? null : `PR #${pr}`,
      doing_pr_url: pr === undefined || !linkRepo ? null : gh.pull(linkRepo, pr),
      since: t ? opt(t.started_at) : null,
      role: s.role,
      runtime: s.profile ? `${s.runtime}@${s.profile}` : s.runtime,
      model: s.model,
      effort: opt(s.effort),
    } });
  }
  for (const [id, seat] of seatRows) {
    out.hosts.push(seat.row);
    if (seat.turn) turns.set(id, { ...seat.turn, power: seat.row.power === "sleeping" || seat.row.power === "presumed-asleep" ? seat.row.power : "awake" });
  }

  out.tasks = [];
  let stale = 0;
  for (const t of trees) {
    const key = `${t.repo}#${t.issue}`;
    const reviewIssue = t.review ? prTask.get(key) : undefined;
    const issue = t.review ? (reviewIssue ?? t.issue) : t.issue;
    const task = `${t.repo} #${issue}`;
    const pr = t.review ? (reviewIssue === undefined ? undefined : t.issue) : taskPr.get(key);
    const l = t.last;
    const created = stampMs(t.created);
    const old = created !== null && ctx.now - created > ctx.staleAfterMs;
    stale += old ? 1 : 0;
    const turn = turns.get(`${t.host}/${t.seat}`);
    const here = turn?.task && turn.task.repo === t.repo && turn.task.issue === t.issue && !!turn.review === t.review;
    out.tasks.push({
      id: t.id,
      task,
      task_url: gh.issue(t.repo, issue),
      task_pr: pr === undefined ? null : `PR #${pr}`,
      task_pr_url: pr === undefined ? null : gh.pull(t.repo, pr),
      seat: t.seat,
      work: t.review ? "review" : "implement",
      stage: stage(l, !!t.review),
      turn: here ? (turn.power === "awake" ? "running" : "paused") : "idle",
      turn_since: here ? opt(turn.started_at) : null,
      last: l ? `${l.kind}, ${l.sender} to ${l.recipient}` : null,
      last_at: l ? l.at : null,
      host: t.host,
      age: created === null ? null : Math.max(0, Math.floor((ctx.now - created) / 60000)),
      stale: old ? "stale" : null,
    });
  }

  out.train = state("prs").split("\n").flatMap((line) => {
    const parts = line.split("\t");
    if (parts.length !== 5 || parts[0] !== "# train" || !/^[A-Za-z0-9_.-]+$/.test(parts[1]) || !/^[1-9]\d*$/.test(parts[2]) || !/^[1-9]\d*$/.test(parts[3]) || !["ready", "waiting-review", "conflict", "author-working"].includes(parts[4])) return [];
    const [, repo, number, position, status] = parts;
    return [{ id: `${repo}#${number}`, repo, position: Number(position), pr: `${repo} #${number}`, pr_url: gh.pull(repo, number), state: status.replace("-", " ") }];
  });
  out.prs = prs.rows.map((p) => {
    const id = `${p.repo}#${p.number}`;
    const counts = p.total === null ? null : `${p.passed} of ${p.total}`;
    const mark = p.checks === "pass" ? "✓" : p.checks === "fail" ? "✗" : p.checks === "pending" ? "…" : "";
    return {
      id,
      pr: `${p.repo} #${p.number}`,
      pr_url: gh.pull(p.repo, p.number),
      state: p.draft ? "draft" : "open",
      bot: BOT[p.bot] ?? p.bot,
      threads: p.unresolved,
      checks: p.checks === "none" && !p.total ? "– none" : `${mark} ${counts ?? p.checks}`.trim(),
      head: p.head,
      rollup: p.checks,
      read: prs.read || null,
    };
  });

  const backlog = parseBacklog(state("backlog"));
  out.queue = backlog.queue.map((q, i) => {
    const label = q.class === "priority" || q.class === "ready" ? ctx.workLabels?.[q.repo]?.[q.class] : undefined;
    return {
      id: `${q.repo}#${q.number}`,
      pos: i + 1,
      issue: `${q.repo} #${q.number}`,
      issue_url: gh.issue(q.repo, q.number),
      class: label ?? q.class,
      opened: q.created,
      title: q.title || null,
    };
  });
  out.unassigned = backlog.unassigned.map(({ repo, number }) => ({
    id: `${repo}#${number}`,
    issue: `${repo} #${number}`,
    issue_url: gh.issue(repo, number),
  }));
  const idleSeats: Record<string, { since?: unknown }> = json(state("dispatch.idle"))?.seats ?? {};
  out.idle_implementors = Object.entries(idleSeats).flatMap(([seat, idle]) => {
    const since = idle?.since;
    return /^[a-z0-9][a-z0-9_-]{0,31}$/.test(seat) && typeof since === "string" && stampMs(since) !== null
      ? [{ id: seat, seat, since }]
      : [];
  });
  out.labels = backlog.labels.map((l) => ({ id: `${l.repo}/${l.label}`, repo: l.repo, label: l.label, open: l.open }));

  const byRepo = new Map<string, string[]>();
  for (const key of sortedKeys(raw.HGL_METRICS)) {
    const dot = key.lastIndexOf(".");
    const repo = key.slice(0, dot);
    byRepo.set(repo, [...(byRepo.get(repo) ?? []), key]);
  }
  out.burndown = [];
  for (const keys of byRepo.values()) {
    for (const key of keys.slice(-BURNDOWN_DAYS).reverse()) {
      const s = json(raw.HGL_METRICS.get(key)!);
      if (!s) continue;
      out.burndown.push({
        id: key,
        repo: s.repo,
        day: day(s.date),
        open: s.open,
        opened: s.opened,
        closed: s.closed,
        net: s.opened - s.closed,
      });
    }
  }

  const seen = new Map<string, number>();
  const landed = parseLanded(state("landed.log"), ctx.githubRepos ?? []);
  const landedPr = new Set(landed.map((l) => `${l.repo}#${Number(l.pr.slice(1))}`));
  out.landings = landed
    .slice(0, LANDINGS_MAX)
    .map((l, i) => {
      // The same line twice (a landing run again) is two rows.
      const n = (seen.get(l.line) ?? 0) + 1;
      seen.set(l.line, n);
      return {
        id: n === 1 ? l.line : `${l.line} (${n})`,
        when: l.at,
        // The log's order: what breaks a tie between two landings of the same second.
        order: landed.length - 1 - i,
        pr: l.repo ? `${l.repo} ${l.pr}` : null,
        pr_url: l.repo ? gh.pull(l.repo, l.pr.replace(/^#/, "")) : null,
        merge: l.sha || null,
        merge_url: l.repo ? gh.commit(l.repo, l.sha) : null,
        line: l.line,
      };
    });

  out.scheduled = [];
  out.admission = [];
  const snapshotRows = pipeline.rows;
  const snapshotAt = stampMs(pipeline.read);
  const snapshotBy = new Map(snapshotRows.map((r) => [`${r.repo}#${r.pr}`, r]));
  const snapAge = snapshotAt === null ? null : relative(snapshotAt, ctx.now);
  const snapSource = snapAge === null ? "coordinator, never read" : `coordinator, read ${snapAge}`;
  /** Each repository's rows in landing order: the train's published view where it has
   *  one (its cars, then the pull requests waiting to enter), else the coordinator's
   *  snapshot. A car `landed.log` now names is gone at once, whichever published it. */
  const groups = new Map<string, Scheduled[]>();
  const covered = new Set<string>();
  for (const key of sortedKeys(raw.HGL_STATE)) {
    if (!key.startsWith("train.")) continue;
    const repo = key.slice(6);
    // `train.*` is one token: `train.order.<repo>` is another key, never this one.
    if (!repo || repo.includes(".") || !/^[A-Za-z0-9_-][A-Za-z0-9_.-]*$/.test(repo)) continue;
    covered.add(repo);
    const doc = parseTrain(repo, raw.HGL_STATE.get(key)!);
    const trainAt = ctx.trainAt?.get(key);
    const trainAge = trainAt === undefined ? null : relative(trainAt, ctx.now);
    const trainSource = trainAge === null ? "train" : `train, read ${trainAge}`;
    const rows: Scheduled[] = [];
    let position = 0;
    if (doc?.view && doc.view.length) {
      for (const row of doc.view) {
        if (landedPr.has(`${repo}#${row.pr}`)) continue;
        const filled = fillFromSnapshot({ ...row, position: ++position }, snapshotBy.get(`${repo}#${row.pr}`));
        rows.push({ ...filled.row, source: filled.borrowed ? `${trainSource} + ${snapSource}` : trainSource });
      }
      const known = new Set(rows.map((r) => r.pr));
      // A car the train left since its view: its own departure, published with the state.
      for (const left of doc.left) {
        if (landedPr.has(`${repo}#${left.pr}`) || known.has(left.pr)) continue;
        known.add(left.pr);
        const snap = snapshotBy.get(`${repo}#${left.pr}`);
        rows.push({
          repo, pr: left.pr, position: ++position, car: false,
          preference: snap?.preference ?? null,
          head: snap?.head ?? "",
          base: snap?.base ?? null, tier: snap?.tier ?? null, author: snap?.author ?? null,
          state: "waiting for Ready",
          why: `left the train (${left.why}); needs a newer Ready`,
          receipt: snap?.receipt ?? null, bot: snap?.bot ?? null, builds: [], since: left.at,
          ready: snap?.ready ?? null, gate: snap?.gate ?? null,
          source: snap ? `${trainSource} + ${snapSource}` : trainSource,
        });
      }
      // A pull request the coordinator readied after the pass: shown from the snapshot,
      // marked with its age.
      for (const snap of snapshotRows) {
        if (snap.repo !== repo || snap.car || landedPr.has(`${repo}#${snap.pr}`) || known.has(snap.pr)) continue;
        known.add(snap.pr);
        rows.push({ ...snap, position: ++position, source: snapSource });
      }
    } else {
      // No pass published a view yet: the coordinator's rows for this repository.
      for (const snap of snapshotRows) {
        if (snap.repo !== repo || landedPr.has(`${repo}#${snap.pr}`)) continue;
        rows.push({ ...snap, source: snapSource });
      }
    }
    if (rows.length) groups.set(repo, rows);
    else groups.set(repo, []);
  }
  for (const snap of snapshotRows) {
    if (covered.has(snap.repo) || landedPr.has(`${snap.repo}#${snap.pr}`)) continue;
    const rows = groups.get(snap.repo) ?? [];
    rows.push({ ...snap, source: snapSource });
    groups.set(snap.repo, rows);
  }

  const trains = new Map<string, { ahead: number[]; remaining: number | null }>();
  const typical = [...groups.values()].flat().some((p) => p.car && p.builds.length) ? typicalDurations(raw.HGL_BUILD) : new Map<string, number>();
  for (const rows of groups.values()) {
    for (const p of rows) {
      const builds = p.builds.map((b) => liveBuild(b, p, raw.HGL_BUILD, sleepingBuilders, sleepingHosts));
      const shown = builds.map((b) => `${b.platform}: ${b.state}${b.builder && b.state !== "pass" ? ` on ${b.builder}` : ""}`);
      const issue = prTask.get(`${p.repo}#${p.pr}`);
      const train = trains.get(p.repo) ?? { ahead: [], remaining: 0 };
      const row = {
        id: `${p.repo}#${p.pr}`,
        repo: p.repo,
        position: p.position,
        pr: `${p.repo} #${issue ?? p.pr}`,
        pr_url: issue === undefined ? gh.pull(p.repo, p.pr) : gh.issue(p.repo, issue),
        task_pr: issue === undefined ? null : `PR #${p.pr}`,
        task_pr_url: issue === undefined ? null : gh.pull(p.repo, p.pr),
        tier: p.tier,
        author: p.author,
        state: currentStep(p, builds),
        why: waitingForBuild(p.state) && builds.some((b, i) => b.state !== p.builds[i].state) ? null : p.why,
        receipt: p.receipt ?? "none at this head",
        builds: shown.join("; ") || null,
        bot: p.bot === null ? null : BOT[p.bot] ?? p.bot,
        since: p.since,
        ready: p.ready,
        head: p.head,
        base: p.base,
        jobs: builds.flatMap((b) => (b.job ? [`${b.platform} ${b.job}`] : [])).join(", ") || null,
        gate: p.gate,
        source: p.source ?? snapSource,
      };
      if (p.car) {
        const complete = train.ahead.length === p.position - 1;
        const own = buildRemaining(p, builds, typical, raw.HGL_BUILD, ctx.now);
        train.remaining = complete && own !== null && train.remaining !== null ? Math.max(own, train.remaining) : null;
        const rides = complete ? ["main", ...train.ahead.map((pr) => `#${pr}`)].join(" + ") : "Unknown";
        const eta = train.remaining === null ? "Unknown" : train.remaining === 0 ? "Builds complete" : `~${span(Math.ceil(train.remaining / 60000))}`;
        out.scheduled.push({ ...row, rides, eta });
        train.ahead.push(p.pr);
        trains.set(p.repo, train);
      } else {
        out.admission.push({ ...row, position: p.position - train.ahead.length, preference: p.preference });
      }
    }
  }

  const q = (p: string) => (ctx.openQuestions ? String(ctx.openQuestions[p] ?? 0) : "?");
  out.fleet = [
    { id: "mode", item: "Mode", value: state("mode").trim() || "normal" },
    { id: "hold", item: "Hold", value: state("hold").trim() || "none" },
    { id: "stale", item: "Stale trees", value: String(stale) },
    { id: "p1", item: "Open questions, p1", value: q("p1") },
    { id: "p2", item: "Open questions, p2", value: q("p2") },
    { id: "p3", item: "Open questions, p3", value: q("p3") },
  ];

  out.runs = [];
  const runKeys = sortedKeys(raw.HGL_BUILD).filter((k) => k.startsWith("run.")).reverse().slice(0, RUNS_MAX);
  for (const key of runKeys) {
    const s = json(raw.HGL_BUILD.get(key)!);
    if (!s) continue;
    out.runs.push({
      id: key,
      run: s.id,
      repo: s.repo,
      head: (s.head ?? "").slice(0, 8),
      host: s.host,
      platform: s.platform,
      status: runStatus(s, sleepingBuilders, sleepingHosts),
      placement: typeof s.reoffered_from === "string" && /^[a-z0-9_-]{1,32}$/.test(s.reoffered_from)
        ? `Re-offered from ${s.reoffered_from} for free capacity` : null,
      started: opt(s.started_at),
      wall_s: Math.floor((s.wall_ms ?? 0) / 1000),
      errors: s.errors_total ?? 0,
      passed: s.tests?.passed ?? 0,
      failed: s.tests?.failed ?? 0,
    });
  }

  out.usage = [];
  for (const key of sortedKeys(raw.HGL_USAGE)) {
    if (key.startsWith("label.")) continue;
    const u = json(raw.HGL_USAGE.get(key)!);
    if (!u) continue;
    // The label in force, not the one the record was written with.
    const label = json(raw.HGL_USAGE.get(`label.${u.account}`) ?? "")?.label;
    const base = {
      login: typeof label === "string" && label ? label : u.runtime || "Unlabelled subscription",
      runtime: u.profile ? `${u.runtime}@${u.profile}` : u.runtime,
      host: u.host,
      plan: opt(u.plan),
      observed: opt(u.observed_at),
      limit: opt(u.limit_reached),
      state: usageState(u, ctx.now),
    };
    const buckets = (u.buckets ?? []) as Json[];
    const none = { scope: null, window: null, used_pct: null, resets: null, risk: null, level: null, severity: null, projected: null, limit_status: null };
    if (!buckets.length) out.usage.push({ id: key, ...base, ...none });
    for (const b of buckets) {
      const r = runOut(b.used_pct, stampMs(b.resets_at ?? ""), b.window, stampMs(u.observed_at ?? ""), ctx.now);
      const agyScope = ({ gemini: "Gemini", "claude+gpt": "Claude+GPT", kimi: "Kimi" } as Record<string, string>)[b.scope] ?? b.scope;
      out.usage.push({
        id: `${key}/${b.scope}/${b.window}`,
        ...base,
        login: u.runtime === "agy" ? `${base.login}: ${agyScope}` : base.login,
        scope: b.scope,
        window: b.window,
        // Classified on the reading as it came; rounded only to show.
        used_pct: Math.round(b.used_pct * 10) / 10,
        resets: opt(b.resets_at),
        risk: r.text,
        level: r.level,
        severity: severity(b.used_pct, r.level),
        limit_status: r.level === "reset" ? null : b.used_pct >= 100 ? "Limit reached" : b.used_pct >= 90 ? "Near limit" : null,
        projected: r.projected,
        // The limit the source said was reached is of a window that has since reset.
        ...(r.level === "reset" ? { limit: null } : {}),
      });
    }
  }
  return out;
}

/** `prs` read longer ago than this is stale (docs/protocol.md §8). */
export const PRS_STALE_MS = 15 * 60_000;

export interface TabNote {
  prefix: string;
  readAt: number | null;
  suffix: string;
}

/** The text and read instant above a tab's tables. */
export function notes(raw: Raw, now: number): Record<string, TabNote> {
  const prs = parsePrs(raw.HGL_STATE.get("prs") ?? "");
  const backlog = parseBacklog(raw.HGL_STATE.get("backlog") ?? "");
  const at = stampMs(prs.read);
  const stale = at !== null && now - at > PRS_STALE_MS ? " Stale: the coordinator reads every 5 minutes." : "";
  const repoOrder = backlog.priority.length
    ? `Within each class, ${backlog.priority.join(", then ")} comes first, followed by the other repositories. `
    : "";
  const order = `Priority issues come before other claimable issues. ${repoOrder}Ties go to the oldest issue. `;
  const backlogRead = stampMs(backlog.read);
  const pipeline = stampMs(parsePipeline(raw.HGL_STATE.get("prs") ?? "").read);
  return {
    landings: {
      prefix: "Live from each train, as its passes publish the rows; the coordinator's reading fills fields a train does not carry. ",
      readAt: pipeline,
      suffix: pipeline !== null && now - pipeline > PRS_STALE_MS ? " Stale: the coordinator reads every 5 minutes." : "",
    },
    prs: { prefix: "", readAt: at, suffix: stale },
    queue: { prefix: order, readAt: backlogRead, suffix: "" },
    backlog: { prefix: "", readAt: backlogRead, suffix: "" },
  };
}

export { age };
