# Usage

Six slices of `hgl-ai#2398`: the **account availability** row read by
`coordinator/src/rotation.rs` (`#2636`), the **tokens of a task** so far, by worker
and binding, that state shows in the task's row (`#2979`), the **turns of a control
seat** by day, cause and model (`#3991`), the **cost of a pull request**
(`#2398`, `#2449`, `#5369`), **quota refusals** (`evt.usage.spent.v1`) on
allowance-spent turns, and the **per-model and per-host usage records**
(`doc.usage.model.v1`, `doc.usage.host.v1`, `#5368`).

- Provides: `doc.usage.account.v1` (`doc.usage.account.<runtime>.<account>`),
  `override.usage.v1` (way `rewrite`, plus the kit's `skip` and `unskip`),
  `evt.usage.cost.v1`, `doc.usage.seat.v1` (`doc.usage.seat.control.<name>`),
  `doc.usage.cost.v1` (`doc.usage.cost.<repo>.<pr>`), `evt.usage.spent.v1`,
  `doc.usage.model.v1` (`doc.usage.model.<account>.<model>`),
  `doc.usage.host.v1` (`doc.usage.host.<host>`).
- Consumes: `up.v1`, `override-record.v1`, `evt.bridge.account.v1`, `evt.roles.run.v2`,
  `evt.bridge.seat.v1`, `evt.bridge.turn.v2` and `.v3`, `evt.roles.receipt.v2`,
  `evt.roles.escaped.v1`, `evt.lander.landed.v1`, `evt.forge.pr.v1`, `evt.forge.issue.v1`
  (and its own `evt.usage.override` via `override-record.v1`).
- Commands: `hgl-ai usage serve`, `health [--json]`,
  `show [--all] [--runtime RUNTIME] [--host HOST]`, `seats [SEAT|--runtime RUNTIME]`,
  `task REPO#N`, `pr REPO#PR`, `costs [--repo REPO] [--limit N]`,
  `label ACCOUNT LABEL`, `forget ACCOUNT` (`collect` belongs to
  the bridge and seat adaptors), and `override` (below). `health [--json]`
  runs offline before connecting to the hub (rejecting extra arguments or
  `--request` with usage exit 2) and emits `health.v1` JSON under `--json`
  or concise check lines in plain text for `settings` (`[usage]` table and
  `seat_days` within `1..=366`), `credential` (`[usage.hub]` credential file
  exists and is readable), and `schemas` (built-in contract schemas compile
  cleanly). Each read command supports `--json`: `show` filters account records by runtime and host, `seats`
  summarizes `doc.usage.seat.*` (with per-day rows when one seat is named, or
  filtered by `--runtime` against each seat's `last.runtime`, noting in text
  how many summaries lacked `last.runtime` and were left out),
  `task` shows per-worker and per-binding totals from `doc.usage.task.*`, `pr`
  summarizes `doc.usage.cost.<repo>.<pr>` (status/landing, review rounds,
  escaped defects, turns, and per-role/model tokens; the document JSON under
  `--json`), and `costs` lists `doc.usage.cost.*` records most recently updated
  first (`folded.place` descending), filtered by `--repo` and capped by
  `--limit`, skipping unreadable records with a warning line.
  `hgl-ai usage` alone prints the usage text and exits 2; the program with no
  words at all serves.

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

### What can stall, and the way past it

| State | Way |
| --- | --- |
| A figure, a reset time, an exhaustion or a reached limit that is wrong. `usage show` names each one that keeps work off. | `rewrite` |
| A record that cannot be read, with the fault in one window, or in the label, plan, forecast, reached limit or unparsed lines: each reading of the account is stuck. | `rewrite`, naming that window. Every other hold and spent window stays. |
| A record that cannot be read in any other part, so that what holds the account is not known. | **None yet.** `rewrite` is refused and changes nothing. `skip` sets one reading aside, so that other accounts go on; the next one is stuck again. It needs a way in `override.usage` that drops one record at its revision (hgl-ai#4778). |
| An unfinished `rewrite` of such a record at the start. | None needed: the start finishes or refuses it. |
| A login whose clock ran ahead reported a shared account, and another login's readings do not count. | `hgl-ai usage forget ACCOUNT`, as `usage show` says |
| A label or forgotten marker that cannot be read. | None needed: it counts as none, with a warning. `usage label` or `usage forget` sets it again. |
| A message that usage cannot get past. | `skip`, then `unskip` once its cause is mended |
| The private record of a task's tokens that cannot be read (`doc.usage.task.*`). | **None yet.** `skip` sets one event aside, so that other work goes on. The next event of the task is stuck again, `unskip` is refused, and the task's figures do not go on. It needs a way that names a task in `override.usage`, such as `recount TASK` (hgl-ai#4778). |
| Earlier figures of a task that do not fit their event, at the first start. | None needed: logged and passed over. |
| The last reading is too old for the coordinator, or a turn ended on a spent allowance since. `rewrite` does not change when the account was read, and the bridge goes by its own readings. | The bridge's next reading. For one task `hgl-ai coordinator override step TASK assign --account ACCOUNT --reason REASON`, and for one note `hgl-ai bridge override deliver NOTE --at REVISION --reason REASON`. |
| No record of an account. | The bridge's next reading. For one task, `hgl-ai coordinator override step TASK assign --account ACCOUNT --reason REASON`. |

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

For the tokens of a task, copied and adapted from v2 at `69318a31`:

- `crates/proto/src/usage.rs` -> `src/run.rs`: `ProviderTurnUsage` and its `validate`,
  with the seat as its parts, the task and the binding.
- `crates/bus/src/usage.rs::usage_provider_turn` -> `src/task.rs`: once for each turn. v2
  keyed it by the turn and its time; here the key is the id of the `EVT` event.
- `crates/roles/src/tests/provider.rs::provider_turn_gets_private_environment_and_session`
  -> `tests/unit/tasks.rs`: the assertions on the provider and the tokens.
- `crates/proto/src/usage.rs` (`QuotaRefusal`) and `crates/proto/src/events.rs`
  (`Event::for_refusal`) -> `src/spent.rs`: publishes `evt.usage.spent.v1` on
  allowance-spent turns with deterministic id `allowance-spent-<24 hex>`.
- Not carried: `usage_subject` and the usage stream's retry loop (the kit
  publishes); that test's environment, session and redaction assertions (the roles
  unit's). v2 has no sum for a task and no binding history: that fold is new.

## The tokens of a task

- `doc.usage.task.<repo>.<issue>` is private. It keeps each run by its event's id, under
  the worker's role and the binding's number, and what the bridge stated of the binding.
  `evt.usage.cost` is made from it whole, so its order and repeats do not matter.
- The event's id is a digest of its body: the figures stated again after a restart are
  the same event.
- The host, login and model are the `bound` statement's. The run's fingerprint and model
  are not used. The first statement of a binding stands; another one is refused. The
  binding has the effort where the statement gives one.
- A run whose binding is not stated yet is kept and is in no figure, the totals included,
  until the statement comes.
- An unknown reading is kept as `null` and adds nothing. `figure.v1` cannot mark a sum as
  partly unknown, so a sum is of the known readings. A binding or topic with no known
  reading for tokens in, or none for tokens out, is left out until it has one.
- No price is known, so no `cost` or `currency` is stated.
- A control seat's run without a topic, and a legacy run, charge no task.
- The first start counts the events that the hub still has from before usage read these
  kinds, one read for each event, before the unit is up. `doc.usage.task-history` marks
  it done. It logs a warning with the number of events that are gone or cannot be read,
  and one for each binding that has runs and no statement: those runs stay in no figure.

## The turns of a control seat

- `doc.usage.seat.control.<name>`, the seat's key by its parts, is of a control seat, the
  deputy or another. Topics and workers are not in it. Its `days` has a row for each day,
  cause (`for`) and model, by the hub's time of the turn's end.
- It is made from private documents, so order, repeats and an `unskip` change no figure.
  `doc.usage.turns.<seat>.<YYYYMMDD>` keeps the turns that began that day by their id,
  each with its runs; `doc.usage.turn-days.<seat>.<YYYYMM>` has the sums of each such day,
  and `doc.usage.turn-months.<seat>` the totals of each month. A late event corrects each.
- `seat_days` in `[usage]` of the host file is how many days it shows, by default 92, at
  most 366. Only days with a turn count. The service loads the setting at startup.
  For an already initialized seat, the new limit takes effect in its published
  history when the next event for that seat republishes it.
- A run joins its turn by `turn` alone. One without it counts in the sums at the top, and
  the turn counts as `unknown`.
- The model is the end's or, where it names none, the one stamped on the turn's first run.
  A run's name of over 128 characters is cut to that and logged. It ends in `…` and 16
  digits of the whole name's SHA-256, so two models stay two rows.
  The bridge names the model before the turn starts one. A turn that could not start
  (`start-failed`, `cannot-start`, `prep-failed`, `busy`) is in the row without `model`,
  unless a run names it. One that the provider refused (`refused`, from
  `evt.bridge.turn.v3`) counts as any other failed turn, with its model.
- A row's `cost` is of the known readings, as for a task, and has no price.
- `last` leaves out the login, which is no fingerprint, and a role that the contract does
  not list.
- The first start counts what the hub still has; `doc.usage.turn-history` marks it done.

## The cost of a pull request

- `doc.usage.cost.<repo>.<pr>` (`doc.usage.cost.v1`) records `repo`, `pr`, optional
  `task`, each finished turn (`evt.bridge.turn` v2/v3 joined with `evt.roles.run.v2` by
  turn id), `review_rounds` (`evt.roles.receipt.v2`, single or batch), `escaped`
  (`evt.roles.escaped.v1`, matched by `about.pr` or landed commit `about.head`), `landed`
  (`evt.lander.landed.v1` merge commit and hub timestamp), and `folded`.
- Private state keeps the fold idempotent across restarts, redeliveries and out-of-order
  delivery: `doc.usage.cost-pr.<repo>.<pr>` holds PR-level state,
  `doc.usage.cost-task.<repo>.<issue>` holds per-task turns, runs and `round-end-done`
  completions, `doc.usage.cost-head.<repo>.<sha>` indexes branch heads, landed commits
  and head-only escaped events, and `doc.usage.cost-control.<seat>.<YYYYMMDD>` joins
  control-seat runs without `env.about` to PR- or task-attributed turns by turn id.
- Explicit PR and task bindings take precedence over branch-head inferences; head-only
  escaped defects resolve against landed PRs only (`evt.lander.landed.v1`), preferring
  merge commits and the latest landing at or before the escape; `round-end-done` joins
  `from_turn` to its owing turn and ignores stationary debts; turns join their runs by
  `turn` id with overflow resolved deterministically in EVT order.
- Any turn side with an unknown token reading stays `null` (partial readings are never
  reported as an exact total), `account` is taken only from the run's 12-hex fingerprint
  (never the bridge login), roles absent from `doc.usage.cost.v1` are omitted, and models
  over 128 characters are cut with a SHA-256 suffix as in `doc.usage.seat.v1`.
- The first start counts what the hub still has; `doc.usage.cost-history` marks it done.
- Last-link changes and concurrent creates keep separate `doc.usage.cost-pending.*`
  markers. Startup clears settled markers even when the output is absent.
  To catch delayed creates and older writers without markers, startup compares public
  names with `doc.usage.cost-permanent.*` and reads private state for candidates.
  Only irreversible links or events can establish that a PR cannot become empty.

## Quota refusals

- When `evt.bridge.turn` (v2 or v3) ends on a spent allowance (`ending.kind` is
  `allowance-spent`, or `phase` is `ended` with `outcome` `quota`), usage publishes
  `evt.usage.spent.v1` (`kind: "quota_refusal"`).
- The 12-hex account fingerprint and optional `profile` are resolved from the turn's
  login `account` (or the worker's standing binding in `doc.usage.task.*`) through the
  single unambiguous standing non-forgotten, non-replaced `doc.usage.account.*` record on
  that host and runtime at or before the turn's place and with `observed_at` and
  `collected_at` strictly before the turn's start. Unresolved logins (even 12-hex
  strings) and ambiguous mappings (such as an account switch at, during, or after the
  turn) are logged with a warning and skipped rather than emitting an invalid or
  misattributed event.
- A control seat uses its name; a worker or topic seat uses `<role|name>-<issue>` when it
  fits the 32-character seat token, or a bounded `<prefix>_<16-hex>` SHA-256 identity
  derived from the canonical seat key to preserve distinctions.
- If a required contract field (such as runtime, family, model, host, timestamp, or the
  12-hex account fingerprint) cannot be determined, usage logs a warning and skips
  publication rather than emitting an invalid event.
- The event id is `allowance-spent-<24 hex>` (SHA-256 of `<turn_id>\0<ended_at>`),
  recorded in `doc.usage.spent-receipt.<id>` with the event stream creation time.
  The service saves the resolved refusal in `doc.usage.spent-pending.<id>`
  before acknowledging the turn. A separate publisher watches these documents,
  including those left by a stop. Redelivery reuses the saved refusal without
  resolving the login again. A lost publication slot leaves that refusal for
  retry while the watch continues. In `[usage]`, `spent_retry_s` (positive,
  default 30 seconds) sets the delay for each failed delivery and for
  reopening a failed watch.
- Startup and the publisher import spent events since the saved stream position
  to cover older writers during a roll. Every send requires the verified tail.
  If traffic wins that place or the reply is lost, the publisher checks the
  uncertain range before retrying, even past the duplicate window. Account
  readings can proceed during this check.

## Operating limits

The usage service reads its startup settings from `[usage]`. It has no read
grant for `doc.rules.rules`, and the operator's rewrite command does not
consult that record. The `usage` section of `doc.rules.v2` therefore has no
effect on this unit (#7631).

| Setting | Effective value |
| --- | --- |
| Seat history shown | `seat_days`, 92 days by default, within 1–366 |
| Branch summary and completed task row cache | `done_cache_bytes`, 900,000 bytes by default for serialized entries including keys, with 0 disabling the cache |
| Spent publication and watch retry | `spent_retry_s`, 30 seconds by default |
| Public rollup | 900,000 bytes. At the 7,500-row threshold, rendering can skip reads of older branches |
| Private rollup leaf page | 128 KiB target when splitting a large leaf |
| Model names in seat reports | 128 characters |
| Rewrite reply wait | 5 minutes |

Seat adaptors apply the 20-line collection limit for unparsed readings.
Usage validates incoming and stored lines against the 240-character limit
in the published contract.

## Per-model and per-host records

- `done_cache_bytes` in `[usage]` bounds the serialized size of cached branch
  summaries and completed rows including keys. It defaults to the public record
  budget (900,000 bytes). Zero disables caching. A hit requires the same bucket
  lifetime, target, document and revision.

- `doc.usage.model.<account>.<model>` (`doc.usage.model.v1`) and
  `doc.usage.host.<host>` (`doc.usage.host.v1`) conform to `record.v1` (`cost`,
  `findings`, `failures`, `by` per-`(role, class)` done task rows, and `folded`
  place/id), with each key part encoded in `key-token.v1`.
- Folded from idempotent, revision-fenced private documents
  (`doc.usage.record-task.<repo>.<issue>`, `doc.usage.record-head.<repo>.<head>`,
  `doc.usage.record-control.<seat>.<YYYYMMDD>`, fixed-hash leaves
  `doc.usage.record-mleaf.*` / `doc.usage.record-hleaf.*` with bounded immutable overflow
  pages in `doc.usage.record-leaf-page.*`, bounded 256-entry branch
  summaries `doc.usage.record-mbranch.*` / `doc.usage.record-hbranch.*`, and bounded
  256-entry root summaries `doc.usage.record-model.<account>.<model>` /
  `doc.usage.record-host.<host>`) so duplicates, out-of-order deliveries, concurrent
  writers and restarts converge to the exact same totals and outlive evicted timelines.
  An overflow page belongs to one leaf and the revision that it was written over. Each
  publication of the leaf, and each replay on it, deletes the pages that the live
  snapshot has superseded; a reader that misses one reads the newer snapshot. A leaf is
  marked `paged` before its first page is written and stays so, so that this holds also
  once it fits its document again. Pages named before this rule (`record-leaf-page.<id>`)
  can be shared between leaves and stay.
  When `by` grows past the KV value budget, the public document keeps the newest
  completed task rows while preserving exact all-time `cost`, `findings` and `failures`.
- Worker runs use the binding's host, login account and model from `evt.bridge.seat`
  (`bound`), never the run's fingerprint or model; unknown token readings (`null`) add
  nothing to `cost`. Worker and topic bindings are keyed apart by seat kind. Pin workers
  have no account/model and count only in `doc.usage.host.<host>`.
- A model whose encoded key part exceeds 300 bytes or a role that does not fit the
  32-character pattern keeps a readable prefix and a SHA-256 suffix, with the same
  shortening applied to literal names that already match the suffix pattern.
  The document keeps the original name in `model` or the shortened row's `full_role`.
- `failures` counts failed turns (`evt.bridge.turn` v2/v3 `phase == "failed"`,
  including `allowance-spent` and `refused`).
- `findings` counts review findings (`evt.roles.receipt.v2` with `verdict == "findings"`)
  and traced post-landing defects (`evt.roles.escaped.v1` matched by PR head or merge
  commit aliases, in any order) attributed to the writer binding that actually moved the
  head (`start_head != end_head`, or the task's latest `impl` binding when none moved
  it). Reviewer `rounds` are attributed per reviewer target using the bridge-stamped
  envelope account/model/host.
- Done tasks appear in `by` once landed (`evt.lander.landed.v1`) or closed
  (`evt.forge.issue.v1` `issue-closed`, unless reopened) and classified by a
  `complexity:{simple,standard,complex}` label (`evt.forge.issue.v1` `issue-labelled`).
  `done_at` and `time_s` use hub `accepted_at` times. The fold marker comes from
  the contributions supported by the events, including reopens that remove completed rows.
  A temporary record created by out-of-order delivery disappears if no contribution remains.
- The first start counts what the hub still holds; `doc.usage.record-history` marks it
  done.

## Two instances at once

In a roll the next instance starts beside the last one (`hgl-ai#7296`). The hub then has what
one instance alone would leave:

- Stopped at any write, an instance leaves its event, or its `rewrite`, to the next one. An
  event that both are given counts once, and a `rewrite` is made and recorded once.
- Each document is written by its revision, and made anew from what was read where another
  instance wrote first.
- Readers take the last `evt.usage.cost` of a task as the whole. So
  `doc.usage.task-cost.<repo>.<issue>`, private, has the place of the task's last statement,
  and each one that is being made, by its event. An instance that finds that its older figures
  came last states the recorded ones once more. Until then, which is a moment or, after a
  stop, until its event is given again, the older ones are last. Should an instance do so with
  an event that another one has finished, and stop there, they are last until the task's next
  change.
- A statement reads no event of the stream, and only a change of the same task makes it try
  again: neither a busy hub nor a long history holds it up. Runs that two instances count at
  the same time can share one.
- An event given again states nothing again, however late, where the task's last statement is
  written down. Else the same figures can be stated twice, with the recorded ones last:
  - past the hub's duplicate window of a day, where an instance was held for that long before
    it published a statement, or stopped after it was stored and before that was written down,
    and the event is given again only then;
  - for a task whose last statement is from before `hgl-ai#7296`.
- A place counts only in the stream that gave it. Where the hub's events are made again and
  the documents stay, a task's figures are stated in the new stream at its next event.
- A rewrite indexes its journal under `doc.usage.rewrite-pending.<target>.<id>`
  before writing the account. Readings and competing rewrites also settle the
  request IDs in the observed hold before replacing it, even for older writers.
  Startup recovers journals left before indexing. The kit retries a
  deferred rewrite with the same request ID after a hub failure.
- A quota refusal counts by the account that is known when its turn is read. The hub gives
  the instances one event at a time, so the readings before it are in.
- An instance from before `hgl-ai#7296` does not write its statements down: beside it, older
  figures of a task can come last until the task's next run.

`tests/unit/pairs.rs` holds or stops an instance at each write and acknowledgement of each
kind of event, and at the answer to a `rewrite`, in memory. An exchange of the program on a
live hub is not tested yet.

## Behaviour and limits of account availability

- `evt.bridge.account.v1` readings with `signed_in: false` succeed without
  writing `doc.usage.account.*`.
- A reading counts only from the bridge of the host that it names (`bridge.<host>`).
- A login's readings, and which of its accounts is current (`replaced_by`), go by
  `EVT` stream `place` alone. v2 went by `observed_at`, which a wrong clock or an
  idle account's old log can set back or ahead. Two logins of one vendor account
  still share one document, so between logins a reading must also have the newer
  `observed_at`.
- An exhaustion is an entry of its own for each scope, window, `plan` as read and reset
  time, and entries that differ are never merged (`#4622`). A window is closed while any
  entry of it stands. An entry ends at its own reset; with a reading of the same scope and
  window that names another plan than the entry's known one; or with a complete reading
  that names its scope and not its window. A reading with an `unparsed` line is not
  complete. An unknown plan, of the entry or of the reading, is not another plan.
- Readings and `rewrite` overrides are ordered on `EVT` stream `place`:
  `rewrite` records `doc.usage.rewrite.<request>` (idempotency and restart
  journal), keeps `place` on the `EVT` scale (`prev.place`), and `handle` lifts
  `doc.place` and matching `operator.{windows,limit_reached}` entries when
  `evt.usage.override` arrives on `EVT`.
- Usage deletes no document: `usage label` stores `None` in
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
- Deferred to later slices of `#2398`: prices, forecast calculation, and
  review-record folding.

Run `sh ci/v3-gate.sh --hub usage` on Linux.
