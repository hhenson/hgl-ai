// The console's own API: who is signed in, and the hub credential (docs/owner.md §3).

import type { Viewer } from "./hub";

/** One repository's resolved public link metadata from the server. */
export interface ForgeLink {
  /** The repository's owner on its forge. */
  owner: string;
  /** The forge's web root; issue, pull request and commit links are built under it. */
  web_base: string;
}

export interface Session {
  user: string;
  csrf: string;
  open_questions: Record<string, number> | null;
  notification_warning?: string | null;
  stale_after_secs: number;
  hosts_ttl_secs: number;
  /** `[owner] timezone`: IANA zone for display. */
  timezone?: string;
  /** `[github] repos`: the page shows a landing only of one of these. */
  github_repos?: string[];
  /** Resolved public per-repository link metadata: `<repo>` -> owner and web root.
   *  Repositories absent here, or with an empty web root, link nothing. */
  forge_links?: Record<string, ForgeLink>;
  work_labels?: Record<string, Partial<Record<"ready" | "priority" | "blocked" | "claimed" | "pr-ready", string>>>;
}

export class SessionExpired extends Error {}

async function request<T>(path: string, init?: RequestInit): Promise<T> {
  const r = await fetch(path, { ...init, credentials: "same-origin", cache: "no-store", signal: AbortSignal.timeout(10_000) });
  if (r.status === 401) {
    window.location.assign("/signin");
    throw new SessionExpired("not signed in");
  }
  const body = await r.json().catch(() => ({}));
  if (!r.ok) throw new Error(body.error ?? `HTTP ${r.status}`);
  return body as T;
}

export const getSession = () => request<Session>("/api/session");
/** Held in memory only (TanStack Query's cache), never in storage. */
export const getViewer = () => request<Viewer>("/api/viewer");

export interface StatusReport {
  seq: string;
  at: string | null;
  sender: string;
  body: string;
}

export const getReports = () => request<StatusReport[]>("/api/reports");

export interface ThreadSummary {
  id: string;
  kind: "question" | "conversation";
  title: string;
  issue: string | null;
  priority: string | null;
  state: "open" | "answered" | "withdrawn" | "closed";
  seat: string;
  created_at: string;
}

interface Statement {
  author: string;
  at: string;
  body: string;
}

export interface ThreadDetail {
  thread: ThreadSummary;
  slack: string | null;
  context: string;
  question: string;
  options: { label: string; line: string }[];
  suggested: string | null;
  answer: Statement | null;
  messages: (Statement & { source: string; owner: boolean; signed_answer: boolean })[];
}

export const getQuestions = () => request<{ open: ThreadSummary[]; done: ThreadSummary[] }>("/api/questions");
export const getConversations = (filters: string) =>
  request<{ count: number; threads: ThreadSummary[] }>(`/api/conversations?${filters}`);
export const getThread = (id: string) => request<ThreadDetail>(`/api/threads/${encodeURIComponent(id)}`);

export interface DecisionEntry {
  ordinal: number;
  at?: string;
  source: "owner" | "controller" | "other";
  author?: string;
  user?: string;
  thread?: string;
  issue?: string;
  body: string;
}

export interface DecisionPage {
  total: number;
  page: number;
  pages: number;
  limit: number;
  entries: DecisionEntry[];
}

/** The controller log's tail, newest first: filters and paging are the server's. */
export function getDecisions(query: Record<string, string | number> = {}) {
  const params = new URLSearchParams();
  for (const [key, value] of Object.entries(query)) {
    if (value !== "" && value !== undefined) params.set(key, String(value));
  }
  const q = params.toString();
  return request<DecisionPage>(`/api/decisions${q ? `?${q}` : ""}`);
}

export interface RunbookMeta {
  key: string;
  revision: number;
  author: string;
  date: string;
  source: string;
  reason: string;
  status_post_secs?: number;
}

export interface RunbookDoc extends RunbookMeta {
  text: string;
  truncated: boolean;
}

export interface RunbookPage {
  current: RunbookDoc | null;
  history: RunbookMeta[];
  error?: string | null;
}

export const getRunbook = () => request<RunbookPage>("/api/runbook");
export const getRunbookRevision = (revision: number) => request<RunbookDoc>(`/api/runbook/${revision}`);

export interface ScreenRulesPage {
  text: string;
  truncated: boolean;
  rules: number;
  at: string;
}

export const getScreenRules = () => request<ScreenRulesPage>("/api/screen-rules");

export interface TurnTrigger {
  seq: number;
  delivery: number;
  kind: string;
  from: string;
  to: string;
  repo?: string;
  issue?: number;
  at: string;
  preview: string;
}

export type TurnAction =
  | { kind: "note"; at: string; note_kind: string; to: string; repo?: string; issue?: number; head?: string }
  | { kind: "github"; at: string; op: string; repo?: string; issue?: number; head?: string }
  | { kind: "command"; at: string; argv: string; exit?: number }
  | { kind: "decision"; at: string; text: string }
  | { kind: "status"; at: string };

export type TurnTarget =
  | { kind: "inbox" }
  | { kind: "tree"; repo: string; issue: number; review: boolean };

/** The thinking text a runtime exposed, redacted and bounded by the bridge (phase 4). */
export interface TurnThinking {
  kind: "summary" | "full" | "none" | string;
  runtime: string;
  text: string;
  truncated?: boolean;
}

export interface TurnRecord {
  v: number;
  id: string;
  host: string;
  seat: string;
  role: string;
  runtime: string;
  family: string;
  model: string;
  effort?: string;
  target: TurnTarget;
  started_at: string;
  ended_at: string;
  duration_ms: number;
  outcome: string;
  trigger: TurnTrigger[];
  actions: TurnAction[];
  summary?: string;
  error?: string;
  thinking?: TurnThinking;
  runbook?: { key: string; revision: number };
  files_changed?: number;
}

export interface TurnPage {
  total: number;
  page: number;
  pages: number;
  limit: number;
  window: string;
  /** The window held more records than the server scanned (`scan_limit`). */
  truncated: boolean;
  /** The most records one request scans; older ones may be omitted. */
  scan_limit: number;
  entries: TurnRecord[];
}

/** The record as Rust serializes it: empty `trigger` and `actions` vectors are omitted. */
export type TurnRecordWire = Omit<TurnRecord, "trigger" | "actions"> & {
  trigger?: TurnTrigger[];
  actions?: TurnAction[];
};

type TurnPageWire = Omit<TurnPage, "entries"> & { entries: TurnRecordWire[] };

/** The views read arrays, so restore what the wire omits for a turn with none. */
export function normalizeTurn(r: TurnRecordWire): TurnRecord {
  return { ...r, trigger: r.trigger ?? [], actions: r.actions ?? [] };
}

/** Completed turns in the selected window, newest first: filters and paging are the server's. */
export function getTurns(query: Record<string, string | number> = {}) {
  const params = new URLSearchParams();
  for (const [key, value] of Object.entries(query)) {
    if (value !== "" && value !== undefined) params.set(key, String(value));
  }
  const q = params.toString();
  return request<TurnPageWire>(`/api/turns${q ? `?${q}` : ""}`).then((page) => ({
    ...page,
    entries: page.entries.map(normalizeTurn),
  }));
}

export const getTurn = (id: string) =>
  request<TurnRecordWire>(`/api/turns/${encodeURIComponent(id)}`).then(normalizeTurn);

export function postOwner(path: string, csrf: string, fields: Record<string, string>) {
  return request<{ id: string; filed: boolean }>(path, {
    method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ ...fields, csrf }),
  });
}

export interface SchedulerHeartbeat {
  instance: string;
  lease: number;
  at: string;
  stale: boolean;
  schedules: number;
  armed: number;
  overdue: number;
}

export interface ScheduleRow {
  name: string;
  schedule: string;
  source: "config" | "dynamic";
  last_ran: string | null;
  last_due: string | null;
  last_manual: string | null;
  next: string | null;
  seq: number;
  misses: number;
  grace_secs: number;
  not_after_secs: number;
  overdue: boolean;
  pending: boolean;
}

export interface SchedulesResponse {
  heartbeat: SchedulerHeartbeat | null;
  schedules: ScheduleRow[];
  error?: string;
}

export const getSchedules = () => request<SchedulesResponse>("/api/schedules");

export function addSchedule(
  csrf: string,
  form: { name: string; kind: "every" | "cron" | "at"; value: string; tz?: string; grace?: string; not_after?: string },
) {
  return request<{ name: string; schedule: string; revision: number }>("/api/schedules", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ ...form, csrf }),
  });
}

export function removeSchedule(csrf: string, name: string) {
  return request<{ name: string; removed: boolean }>(`/api/schedules/${encodeURIComponent(name)}/remove`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ csrf }),
  });
}

export function triggerSchedule(csrf: string, name: string) {
  return request<{ name: string; trigger_id: string; revision: number }>(
    `/api/schedules/${encodeURIComponent(name)}/trigger`,
    {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ csrf }),
    },
  );
}

export interface RunningBuildInfo {
  id: string;
  revision?: number | null;
  builder_job?: boolean;
  repo: string;
  issue: number | null;
  pr: number | null;
  title: string | null;
  head: string | null;
  base: string | null;
  host: string;
  platform: string;
  status: string;
  started_at: string;
  requester: string | null;
  current_step: string | null;
  step_index: number | null;
  total_steps: number | null;
}

export type PowerObservation =
  | { source: "hosts"; revision: number }
  | { source: "power"; revision: number; effective_at: number };

export interface BuilderTelemetry {
  label: string;
  platform: string;
  arch: string;
  executor: string;
  proxy: string | null;
  state: string;
  advertised_state: string;
  reachable: boolean;
  reason: string | null;
  remote_boot?: { at: string; previous_at?: string };
  restart_window?: { starts_at: string; ends_at: string };
  power: string;
  power_observation?: PowerObservation | null;
  busy: number;
  slots: number;
  queue_depth: number;
  free_gb: number | null;
  toolchains: Record<string, string>;
  updated_at: string;
  running: RunningBuildInfo[];
}

interface BridgePower {
  host: string;
  power: string;
  updated_at: string;
  power_observation?: PowerObservation | null;
}

export interface BuildersSnapshot {
  builders: BuilderTelemetry[];
  bridge_power?: Record<string, BridgePower & { alternate?: BridgePower }>;
  queued: RunningBuildInfo[];
  /** Expired run revisions with the job identity needed before watch catch-up. */
  stale_runs?: RunningBuildInfo[];
}

export const getBuildersTelemetry = () => request<BuildersSnapshot>("/api/telemetry/builders");
