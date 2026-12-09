import type { Row } from "./diff";

const STAGED_KEY = "migration.pools";
const GRADED = new Set(["implementor", "reviewer"]);
const COMPLEXITIES = new Set(["simple", "standard", "complex", "any"]);
const RISKS = new Set(["low", "ordinary", "sensitive", "any"]);

type Fields = Record<string, unknown>;

function fields(value: unknown): Fields | undefined {
  return value && typeof value === "object" && !Array.isArray(value) ? value as Fields : undefined;
}

function decode(text: string | undefined): Fields | undefined {
  try {
    return text === undefined ? undefined : fields(JSON.parse(text));
  } catch {
    return undefined;
  }
}

function strings(value: unknown): string[] {
  return Array.isArray(value) ? value.filter((item): item is string => typeof item === "string") : [];
}

function text(value: unknown): string | null {
  return typeof value === "string" ? value : null;
}

function cell(value: unknown, source: string): Row | undefined {
  const row = fields(value);
  if (row?.v !== 1) return;
  const seat = text(row.seat);
  const role = text(row.role);
  if (!seat || !role) return;
  const complexity = text(row.complexity);
  const risk = text(row.risk);
  if (GRADED.has(role) && (!COMPLEXITIES.has(complexity ?? "") || !RISKS.has(risk ?? ""))) return;
  return {
    id: `${source}:cap.${seat}.${role}`, seat, role, source, complexity, risk,
    family: text(row.family), pools: null,
  };
}

function memberships(policy: Fields, seat: string, role: string): string[] {
  if (role === "implementor") {
    const pool = fields(policy.implementor_pool);
    if (strings(pool?.exclude).includes(seat)) return ["Excluded"];
    if (pool?.max_active === 0) return ["Pool disabled"];
    return strings(pool?.seats).flatMap((worker, i) => worker === seat ? [`Worker #${i + 1}`] : []);
  }
  const pools: string[] = [];
  const automatic = new Set(strings(policy.automatic_review));
  for (const [repo, value] of Object.entries(fields(policy.review_pools) ?? {})) {
    const pool = fields(value);
    if (!pool) continue;
    const manual = !automatic.has(repo);
    for (const [key, name] of [["seats", "fallback"], ["tier1", "tier 1"], ["tier2", "tier 2"], ["tier3", "tier 3"]]) {
      if (strings(pool[key]).includes(seat)) pools.push(`${repo} ${name}${manual ? " (manual)" : ""}`);
    }
  }
  return pools;
}

export function capabilityRows(raw: Map<string, string>): Record<string, Row[]> {
  const capabilities: Row[] = [];
  const preferences: Row[] = [];
  for (const [key, value] of raw) {
    if (!key.startsWith("cap.")) continue;
    const row = cell(decode(value), "Live");
    if (row && key === `cap.${row.seat}.${row.role}`) capabilities.push(row);
  }

  const staged = decode(raw.get(STAGED_KEY));
  if (staged?.v === 1) {
    for (const [value, source] of [[staged.controller, "Staged controller"], [staged.lander, "Staged lander"]] as const) {
      const policy = fields(value);
      if (!policy) continue;
      if (Array.isArray(policy.cells)) {
        for (const value of policy.cells) {
          const row = cell(value, source);
          if (row) capabilities.push({ ...row, pools: memberships(policy, String(row.seat), String(row.role)).join(", ") });
        }
      }
      if (Array.isArray(policy.prefer)) {
        policy.prefer.forEach((value, i) => {
          const row = fields(value);
          if (!row) return;
          const hours = text(row.hours);
          preferences.push({
            id: `${source}:${i}`, source, rank: i + 1, class: text(row.class), work: text(row.work),
            seats: strings(row.seats).join(", "), models: strings(row.models).join(", "),
            hours: hours ? `${hours} ${text(policy.timezone) ?? ""}`.trim() : null, note: text(row.note),
          });
        });
      }
    }
  }
  return { capabilities, "pool-preferences": preferences };
}
