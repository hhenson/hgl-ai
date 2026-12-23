# Usage

First slice of `hgl-ai#2398` (prioritized for `#2636`): the **account availability**
row read by `coordinator/src/rotation.rs`.

- Provides: `doc.usage.account.v1` (`doc.usage.account.<runtime>.<account>`),
  `override.usage.v1` (way `rewrite`, plus the kit's `skip` and `unskip`).
- Consumes: `up.v1`, `override-record.v1`, `evt.bridge.account.v1` (and its own
  `evt.usage.override` via `override-record.v1`).
- Commands: `hgl-ai usage serve`, `show [--all]`, `label ACCOUNT LABEL`,
  `forget ACCOUNT` (`collect` belongs to the bridge and seat adaptors), and
  `override` (below). `hgl-ai usage` alone prints the usage text and exits 2; the
  program with no words at all serves.

## Ways out

```
hgl-ai usage override                     lists the ways
hgl-ai usage override rewrite [RUNTIME.]ACCOUNT \
    --bucket SCOPE WINDOW USED_PCT RESETS_AT [--bucket ...] \
    --reason REASON [--thread ID] [--id ID]
hgl-ai usage override skip|unskip MESSAGE --reason REASON [--thread ID] [--id ID]
```

An account that shows as spent and is not:

```
hgl-ai usage override rewrite claude.5e1f0c2a9b77 \
    --bucket all 5h 0 20261218T190000Z --reason "the probe read a stale page"
```

Each `--bucket` is one window as `usage show --json` names it, with the percent used
and its UTC reset time, until which the figure holds. The runtime can be left out where
one account alone has the fingerprint. The hub takes an override from the operator only,
so this command connects with `[hub]` of the host file, the caller's own settings, and
every other one with `[usage.hub]`. A refusal exits 1 with its reason. With no answer in
five minutes the outcome is not known: ask again with the `--id` it prints.

## Source in v2

Copied and adapted from v2 at `83632c7a3486eed7f24aad4e69ea0b8cf059cafb`
(identical for the copied files to `96f595fd1f04a002f9e6fa3b825232375ef8ba10`
named in `#2398`):

- `crates/proto/src/usage.rs` -> `src/record.rs`: `UsageRecord`, `UsageBucket`,
  `UsageExhaustion`, `UsageLabel`, `account_fingerprint`, `check_account`,
  `check_label`, `usage_key`, `inherit_exhaustion`, `validate` (with local
  `Runtime` enum; no link to `crates/`).
- `crates/usage/src/lib.rs` -> `src/display.rs`: `hours_to`, `reset_cell`,
  `age`, `Stale`, `window_minutes`, `stale`, `table` (collectors stay in the
  seat adaptors and bridge).
- `crates/bus/src/usage.rs` -> `src/store.rs` and `src/fold.rs`: newest-wins
  folding (place-ordered here, see below), exhaustion inheritance, live label
  overlay, `forget`, and same-login `supersede` keyed by `(host, runtime, user, login)` for profile-less records.
- `crates/hgl-ai/src/cmd/usage.rs` -> `src/command.rs`: `show`, `label`, `forget`.
- `src/schema.rs` and `build.rs`: copied from `units/state/` to validate
  contract schemas embedded at build time.

## Behaviour and limits in this slice

- `evt.bridge.account.v1` readings with `signed_in: false` succeed without
  writing `doc.usage.account.*`.
- A reading counts only from the bridge of the host that it names (`bridge.<host>`).
- A login's readings, and which of its accounts is current (`replaced_by`), go by
  `EVT` stream `place` alone. v2 went by `observed_at`, which a wrong clock or an
  idle account's old log can set back or ahead. Two logins of one vendor account
  still share one document, so between logins a reading must also have the newer
  `observed_at`.
- Readings and `rewrite` overrides are ordered on `EVT` stream `place`:
  `rewrite` records `doc.usage.rewrite.<request>` (idempotency and restart
  journal), keeps `place` on the `EVT` scale (`prev.place`), and `handle` lifts
  `doc.place` and matching `operator.{windows,limit_reached}` entries when
  `evt.usage.override` arrives on `EVT`.
- `hgl-ai_kit::Hub` has no delete operation, so `usage label` stores `None` in
  `doc.usage.label.<account>` and clears `label` on matching account records,
  and `usage forget` writes a private tombstone in `doc.usage.forgotten.<account>`
  hiding the record from `usage show`/`usage forget` until a newer event lifts
  `place` above the tombstone, or a later `rewrite` brings it back. The tombstone
  names the rewrites that it covers, so the rewrite's one write of the record is
  enough. The record returns without the holds, exhaustion and forecast that were
  forgotten, with its other windows as last reported: name each wrong window in the
  rewrite. `coordinator` reads `doc.usage.account.*`
  directly and does not consult `doc.usage.forgotten.*` until kit delete
  support or a contract mark is added.
- Deferred to the post-`#2636` slice of `#2398`: `doc.usage.model.*`,
  `doc.usage.host.*`, `doc.usage.cost.*`, `evt.usage.spent`, `evt.usage.cost`,
  forecast calculation, and `QuotaRefusal`/`ProviderTurnUsage`/review-record
  folding.

Run `sh ci/v3-gate.sh --hub usage` on Linux.
