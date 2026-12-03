// Parsers for the values the hub keeps (docs/protocol.md §8, docs/owner.md §3). Each
// returns plain data; a line that does not parse is skipped, as the Rust side does.

const timeFormats = new Map<string, Intl.DateTimeFormat>();

/** A cached formatter and the zone it actually used: an unknown zone falls back to UTC. */
function formatter(
  cache: Map<string, Intl.DateTimeFormat>,
  timezone: string,
  options: Intl.DateTimeFormatOptions,
): { format: Intl.DateTimeFormat; zone: string } {
  let format = cache.get(timezone);
  if (!format) {
    try {
      format = new Intl.DateTimeFormat("en-GB", { timeZone: timezone, ...options });
    } catch (e) {
      // An older browser may lack a name in the server's IANA database.
      if (e instanceof RangeError && timezone !== "UTC") return formatter(cache, "UTC", options);
      throw e;
    }
    cache.set(timezone, format);
  }
  return { format, zone: timezone };
}

function partsOf(format: Intl.DateTimeFormat, at: number): Record<string, string> {
  return Object.fromEntries(format.formatToParts(at).map(({ type, value }) => [type, value]));
}

/** Render an instant in the owner’s zone with a numeric offset. */
export function ownerTime(at: number, timezone: string): string {
  const { format, zone } = formatter(timeFormats, timezone, {
    year: "numeric", month: "2-digit", day: "2-digit",
    hour: "2-digit", minute: "2-digit", hourCycle: "h23", timeZoneName: "longOffset",
  });
  const parts = partsOf(format, at);
  const offset = zone === "UTC" ? "UTC" : parts.timeZoneName.replace(/^GMT/, "") || "+00:00";
  return `${parts.year}-${parts.month}-${parts.day} ${parts.hour}:${parts.minute} ${offset}`;
}

const clockFormats = new Map<string, Intl.DateTimeFormat>();

/** `14:05` in the owner’s zone. */
export function ownerClock(at: number, timezone: string): string {
  const { format } = formatter(clockFormats, timezone, {
    hour: "2-digit", minute: "2-digit", hourCycle: "h23",
  });
  const parts = partsOf(format, at);
  return `${parts.hour}:${parts.minute}`;
}

const dayFormats = new Map<string, Intl.DateTimeFormat>();

/** `2 Dec 2026` in the owner’s zone, for a day separator. */
export function ownerDay(at: number, timezone: string): string {
  const { format } = formatter(dayFormats, timezone, {
    day: "numeric", month: "short", year: "numeric",
  });
  const parts = partsOf(format, at);
  return `${parts.day} ${parts.month} ${parts.year}`;
}

/** Render a compact UTC stamp, leaving legacy text as written. */
export function when(stamp: string, timezone = "UTC"): string {
  const at = stampMs(stamp);
  return at === null ? stamp : ownerTime(at, timezone);
}

/** Exact UTC instant for a browser tooltip or a `<time>` element. */
export function utcStamp(stamp: string): string | undefined {
  const at = stampMs(stamp);
  return at === null ? undefined : new Date(at).toISOString();
}

/** Milliseconds since the epoch of a compact stamp, or null. */
export function stampMs(stamp: string): number | null {
  const m = /^(\d{4})(\d{2})(\d{2})T(\d{2})(\d{2})(\d{2})Z$/.exec(stamp);
  if (!m) return null;
  return Date.UTC(+m[1], +m[2] - 1, +m[3], +m[4], +m[5], +m[6]);
}

/** Relative to `now`: `5m ago`, `in 3h 10m`, `just now`. */
export function relative(ms: number, now: number): string {
  const d = ms - now;
  const m = Math.floor(Math.abs(d) / 60000);
  if (m < 1) return "just now";
  const t = span(m);
  return d < 0 ? `${t} ago` : `in ${t}`;
}

/** Minutes as `45m`, `3h 10m`, `2d 4h`. */
export function span(min: number): string {
  const m = Math.max(0, Math.floor(min));
  if (m < 60) return `${m}m`;
  if (m < 1440) return m % 60 ? `${Math.floor(m / 60)}h ${m % 60}m` : `${Math.floor(m / 60)}h`;
  const h = Math.floor((m % 1440) / 60);
  return h ? `${Math.floor(m / 1440)}d ${h}h` : `${Math.floor(m / 1440)}d`;
}

export interface PrRow {
  repo: string;
  number: number;
  head: string;
  draft: boolean;
  bot: string;
  unresolved: number;
  checks: string;
  /** Checks passed and in all, from the `# pr` line; null without one. */
  passed: number | null;
  total: number | null;
}

export interface TaskPr {
  repo: string;
  issue: number;
  pr: number;
}

/** `HGL_STATE/prs`: `# read`, `# cost`, then `REPO NUMBER HEAD open|draft BOT THREADS CHECKS UPDATED`,
 *  each followed by `# pr REPO NUMBER PASSED TOTAL` (later fields skipped). `# taskpr` lines
 *  associate an issue with the same-repository open PR on its task's current branch. */
export function parsePrs(text: string): { read: string; rows: PrRow[]; taskPrs: TaskPr[] } {
  let read = "";
  const rows: PrRow[] = [];
  const taskPrs: TaskPr[] = [];
  for (const line of text.split("\n")) {
    if (line.startsWith("# read ")) read = line.slice(7).trim();
    if (line.startsWith("# taskpr\t")) {
      const f = line.slice(9).split("\t");
      if (f.length === 3 && /^[A-Za-z0-9_.-]+$/.test(f[0]) && /^[1-9]\d*$/.test(f[1]) && /^[1-9]\d*$/.test(f[2])) {
        taskPrs.push({ repo: f[0], issue: +f[1], pr: +f[2] });
      }
      continue;
    }
    if (line.startsWith("# pr\t")) {
      const f = line.slice(5).split("\t");
      const r = f.length >= 4 ? [...rows].reverse().find((x) => x.repo === f[0] && String(x.number) === f[1]) : undefined;
      if (r) {
        const n = (v: string) => (/^\d+$/.test(v) ? +v : null);
        [r.passed, r.total] = n(f[2]) !== null && n(f[3]) !== null ? [n(f[2]), n(f[3])] : [null, null];
      }
    }
    if (line.startsWith("#") || !line.trim()) continue;
    const f = line.split("\t");
    if (f.length < 7 || !/^\d+$/.test(f[1])) continue;
    rows.push({
      repo: f[0],
      number: +f[1],
      head: f[2],
      draft: f[3] === "draft",
      bot: f[4],
      unresolved: +f[5] || 0,
      checks: f[6],
      passed: null,
      total: null,
    });
  }
  return { read, rows, taskPrs };
}

export interface PipelineBuild {
  platform: string;
  state: string;
  builder: string | null;
  job: string | null;
}

/** One `# car` line of `HGL_STATE/prs`: a pull request scheduled to land. */
export interface Scheduled {
  repo: string;
  pr: number;
  position: number;
  /** In the train, not waiting to enter it. */
  car: boolean;
  preference: number | null;
  head: string;
  base: string | null;
  tier: number | null;
  author: string | null;
  state: string;
  why: string | null;
  receipt: string | null;
  bot: string | null;
  builds: PipelineBuild[];
  since: string;
  ready: string | null;
  gate: string | null;
  /** Where the row is from and how old it is: the train's view, the coordinator's
   *  reading, or both. Set where the tables are derived, not by the parsers. */
  source?: string;
}

const text = (v: unknown): string | null => (typeof v === "string" && v ? v : null);
const count = (v: unknown): v is number => Number.isSafeInteger(v) && (v as number) > 0;

/** One row of a `# car` line or of a train's published view. `repo` is the key's
 *  repository, never the value's, so a row can only ever belong to the train it came
 *  from. A row that is not whole is skipped. */
function carRow(v: unknown, repo: string): Scheduled | null {
  const r = v as Record<string, unknown> | null;
  const head = text(r?.head), state = text(r?.state), since = text(r?.since);
  if (!r || !count(r.pr) || !count(r.position) || !head || !state || !since) return null;
  const builds = (Array.isArray(r.builds) ? (r.builds as Record<string, unknown>[]) : []).flatMap((b) => {
    const platform = text(b?.platform), at = text(b?.state);
    return platform && at ? [{ platform, state: at, builder: text(b.builder), job: text(b.job) }] : [];
  });
  return {
    repo, pr: r.pr, position: r.position, car: r.car === true, preference: count(r.preference) ? r.preference : null, head, state, since, builds,
    base: text(r.base), tier: count(r.tier) ? r.tier : null, author: text(r.author), why: text(r.why),
    receipt: text(r.receipt), bot: text(r.bot), ready: text(r.ready), gate: text(r.gate),
  };
}

/** `# pipeline <UTC>` and the `# car <JSON>` lines after it (the coordinator), in the
 *  order the pull requests will land. A line that does not parse is skipped. */
export function parsePipeline(table: string): { read: string; rows: Scheduled[] } {
  let read = "";
  const rows: Scheduled[] = [];
  for (const line of table.split("\n")) {
    if (line.startsWith("# pipeline ")) read = line.slice(11).trim();
    if (!line.startsWith("# car\t")) continue;
    let v: Record<string, unknown>;
    try {
      v = JSON.parse(line.slice(6));
    } catch {
      continue;
    }
    const repo = text(v?.repo);
    if (!repo || !/^[A-Za-z0-9_.-]+$/.test(repo)) continue;
    const row = carRow(v, repo);
    if (row) rows.push(row);
  }
  return { read, rows };
}

/** One car of `HGL_STATE/train.<repo>`; only what the page needs when no view came. */
/** One departure of the train, rendered in the admission table. */
export interface TrainLeft {
  pr: number;
  why: string;
  at: string;
}

/** What the page reads of `HGL_STATE/train.<repo>` (crates/gh/src/train.rs): the rows
 *  its last pass published (the same shape as a `# car` row), and its departures. */
export interface TrainDoc {
  left: TrainLeft[];
  /** The rows of the last published pass; absent until one has published. */
  view: Scheduled[] | null;
}

/** A train key's value; null when it is not a train the page can show. */
export function parseTrain(repo: string, value: string): TrainDoc | null {
  if (!/^[A-Za-z0-9_.-]+$/.test(repo) || repo.startsWith(".")) return null;
  let v: Record<string, unknown>;
  try {
    v = JSON.parse(value);
  } catch {
    return null;
  }
  if (!v || typeof v !== "object") return null;
  const left: TrainLeft[] = (Array.isArray(v.left) ? v.left : []).flatMap((l) => {
    const r = l as Record<string, unknown> | null;
    if (!r || !count(r.pr) || !text(r.at)) return [];
    return [{ pr: r.pr, why: text(r.why) ?? "left the train", at: text(r.at)! }];
  });
  const view = (v.view as Record<string, unknown> | null)?.rows;
  const rows = Array.isArray(view)
    ? (view as unknown[]).flatMap((row) => {
        const r = carRow(row, repo);
        return r ? [r] : [];
      })
    : null;
  return { left, view: rows };
}

export interface QueueRow {
  repo: string;
  number: number;
  class: string;
  created: string;
  title: string;
}

export interface Backlog {
  read: string;
  labels: { repo: string; label: string; open: number }[];
  queue: QueueRow[];
  unassigned: { repo: string; number: number }[];
  /** Open issues per repository. */
  open: Map<string, number>;
  /** `github.queue_priority`: the repositories first in the queue. */
  priority: string[];
}

/** `HGL_STATE/backlog`: `# read`, `# open REPO N`, `# label REPO LABEL N`, `# priority REPO...`,
 *  `# unassigned REPO NUMBER`, then the queue. */
export function parseBacklog(text: string): Backlog {
  const b: Backlog = { read: "", labels: [], queue: [], unassigned: [], open: new Map(), priority: [] };
  for (const line of text.split("\n")) {
    if (line.startsWith("# read ")) {
      b.read = line.slice(7).trim();
    } else if (line.startsWith("# priority ")) {
      b.priority = line.slice(11).trim().split(/\s+/).filter(Boolean);
    } else if (line.startsWith("# open ")) {
      const w = line.slice(7).trim().split(" ");
      if (w.length === 2 && /^\d+$/.test(w[1])) b.open.set(w[0], +w[1]);
    } else if (line.startsWith("# unassigned ")) {
      const [repo, number, extra] = line.slice(13).split(" ");
      if (extra === undefined && /^[A-Za-z0-9_-][A-Za-z0-9_.-]{0,99}$/.test(repo) && /^[1-9]\d*$/.test(number)) {
        b.unassigned.push({ repo, number: +number });
      }
    } else if (line.startsWith("# label ")) {
      const w = line.slice(8).trim().split(" ");
      const n = Number(w[w.length - 1]);
      if (w.length >= 3 && Number.isFinite(n)) {
        b.labels.push({ repo: w[0], label: w.slice(1, -1).join(" "), open: n });
      }
    } else if (!line.startsWith("#") && line.trim()) {
      const f = line.split("\t");
      if (f.length >= 5 && /^\d+$/.test(f[1])) {
        const queueClass = f[2] === "codex-priority" ? "priority" : f[2] === "codex" ? "ready" : f[2];
        b.queue.push({ repo: f[0], number: +f[1], class: queueClass, created: f[3], title: f.slice(4).join(" ") });
      }
    }
  }
  return b;
}

export interface Landing {
  at: string;
  repo: string;
  pr: string;
  sha: string;
  line: string;
}

/** A `YYYYMMDDTHHMMSSZ` stamp that is a real UTC time (no February 31, no hour 24). */
export function realStamp(at: string): boolean {
  const m = /^(\d{4})(\d{2})(\d{2})T(\d{2})(\d{2})(\d{2})Z$/.exec(at);
  if (!m) return false;
  const [y, mo, d, h, mi, se] = m.slice(1).map(Number);
  const t = new Date(Date.UTC(y, mo - 1, d, h, mi, se));
  return (
    t.getUTCFullYear() === y &&
    t.getUTCMonth() === mo - 1 &&
    t.getUTCDate() === d &&
    t.getUTCHours() === h &&
    t.getUTCMinutes() === mi &&
    t.getUTCSeconds() === se
  );
}

/** ASCII letters only lowered: GitHub's repository names are ASCII and case-insensitive,
 *  and `toLowerCase` would also fold a non-ASCII letter (the Kelvin sign) onto one. */
const asciiLower = (s: string) => s.replace(/[A-Z]/g, (c) => c.toLowerCase());

/** `HGL_STATE/landed.log`, newest first: `<UTC> <repo> #<pr> <merge sha>`. Only those four
 *  fields are read, each checked: a real UTC time, one of `repos` (`[github] repos`, matched
 *  ignoring ASCII case, so a renamed case keeps its history; `repo` is the configured name),
 *  a pull request number from 1, a hex sha. Anything after them (a title, a path) is never
 *  kept, and a line that fails a check is skipped, so it never counts toward the newest
 *  shown. `line` is the four fields as the log has them. */
export function parseLanded(text: string, repos: readonly string[]): Landing[] {
  const known = new Map(repos.map((r) => [asciiLower(r), r]));
  const out: Landing[] = [];
  for (const raw of text.split("\n")) {
    const w = raw.trim().split(/\s+/);
    if (w.length < 4) continue;
    const [at, logged, pr, sha] = w;
    const repo = known.get(asciiLower(logged));
    if (
      !realStamp(at) ||
      repo === undefined ||
      !/^#[1-9]\d{0,9}$/.test(pr) ||
      !/^[0-9a-f]{7,64}$/.test(sha)
    )
      continue;
    out.push({ at, repo, pr, sha, line: `${at} ${logged} ${pr} ${sha}` });
  }
  return out.reverse();
}

export interface LastNote {
  kind: string;
  sender: string;
  recipient: string;
  at: string;
}

/** `HGL_STATE/tasks` (the coordinator): `REPO ISSUE KIND SENDER RECIPIENT AT`, by `repo#issue`. */
export function parseTasks(text: string): Map<string, LastNote> {
  const out = new Map<string, LastNote>();
  for (const line of text.split("\n")) {
    const f = line.split("\t");
    if (f.length < 6 || !/^\d+$/.test(f[1])) continue;
    out.set(`${f[0]}#${f[1]}`, { kind: f[2], sender: f[3], recipient: f[4], at: f[5] });
  }
  return out;
}

export interface Tree {
  /** As the `HGL_TREES` key: `host.seat.repo-issue[-review]`. */
  id: string;
  host: string;
  seat: string;
  repo: string;
  issue: number;
  review: boolean;
  created: string;
  /** The newest note about the task that this tree's seat sent or got. */
  last: LastNote | undefined;
}

/** `HGL_STATE/tasks`' `# tree HOST SEAT REPO ISSUE implement|review CREATED KIND SENDER
 *  RECIPIENT AT` lines: the worktrees, without their paths. */
export function parseTrees(text: string): Tree[] {
  const out: Tree[] = [];
  for (const line of text.split("\n")) {
    if (!line.startsWith("# tree\t")) continue;
    const f = line.slice(7).split("\t");
    if (f.length < 10 || !/^\d+$/.test(f[3])) continue;
    const review = f[4] === "review";
    out.push({
      id: `${f[0]}.${f[1]}.${f[2]}-${f[3]}${review ? "-review" : ""}`,
      host: f[0],
      seat: f[1],
      repo: f[2],
      issue: +f[3],
      review,
      created: f[5],
      last: f[6] === "-" ? undefined : { kind: f[6], sender: f[7], recipient: f[8], at: f[9] },
    });
  }
  return out;
}

/** A task's stage from its last note (docs/owner.md §3). */
export function stage(last: LastNote | undefined, review: boolean): string {
  // An ended task is done, in a review tree too.
  if (last && ["done", "landed", "closed"].includes(last.kind)) return "done";
  if (review) return "in review";
  switch (last?.kind) {
    case "assign":
      return "assigned";
    case "ready":
      return "ready";
    case "review":
    case "receipt":
      return "in review";
    case "sendback":
      return "sent back";
    case "approved":
      return "approved";
    case "blocked":
      return "blocked";
    default:
      return "in progress";
  }
}

/** Minutes as the page shows them. */
export function age(min: number): string {
  const m = Math.max(0, Math.floor(min));
  return m >= 1440 ? `${Math.floor(m / 1440)}d` : m >= 60 ? `${Math.floor(m / 60)}h` : `${m}m`;
}
