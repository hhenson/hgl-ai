# Watcher

The v3 watcher unit (`hgl-ai#2399`, card **watcher** in `design/v3/3-contracts.md`): looks
for what is stuck and publishes `evt.watcher.stall`. It never acts on a stall and keeps
no limit in its code but the defaults of `hub_store` and of the size of a bucket.

- **Provides:** `evt.watcher.stall.v10` and `evt.watcher.cleared.v1`.
  It writes every stall as v10 (with its incident `key`) and publishes `evt.watcher.cleared.v1`
  through the same outbox when an incident leaves the active ledger.
- **Consumes:** `evt.bridge.turn.v2` and `.v3`, `evt.scheduler.tick.v1`, `doc.scheduler.heartbeat.v1`, `doc.rules.v2`,
  `doc.state.task.v1`, `doc.state.pr.v1`, `doc.state.seat.v2`, `doc.state.host.v1`,
  `doc.state.host.v2`, `doc.state.unit.v1`, `doc.deploy.host.v1`, `doc.tester.resources.v1`,
  `wait.v1` of every unit, and `alive.v1` for the right to the state of each unit's bucket.
- **Commands:** `hgl-ai watcher serve`, `hgl-ai watcher check [--json]`,
  `hgl-ai watcher health`, `hgl-ai watcher override <skip|unskip> ...`.

`hgl-ai watcher check` runs the same checks once against the hub and prints what a tick
would publish without publishing any event or writing the ledger.

`hgl-ai watcher health` prints the service's own checks and fails where one does.

Page: [the hub's store](docs/hub-store.md), the alarm before it is full and its figures.

## Partial state

A live check catches up the held host, seat, task, pull request and tester prefixes before
evaluating them. A tick past `not_after` records its slot and skips the check.
A row outside its schema is skipped. A failed catch-up, including malformed JSON,
makes that prefix unavailable until a successful read. Independent checks continue.
The ledger keeps incidents and observation times where the evidence is incomplete.

Service health warns about the last check's unreadable inputs. The standalone
`health` and `check` commands read current state. An incomplete `check` returns an
error and includes `state_errors` alongside `stalls` in JSON.

## Host documents

State writes `doc.state.host.v1` or `.v2` under the same key, and the watcher takes both.
Neither names its version. A document is refused only where both versions refuse it.

`watcher check` fills its lists of largest and over-budget trees from a document that
passes v2 and leaves no tree out, also where it passes v1. v1 drops idle task trees from
`trees`, and State keeps every row in `tree_inventory` beside it: where the two differ in
length, or the inventory is there and is no list, the host is not listed. Its other checks go on.

A row whose key names another host, task, repository or kind is left out of the
lists and named in `state_errors`, so the check is incomplete. The other checks go on.

## A stopped scheduler

A stopped scheduler sends no tick. So the watcher keeps a deadline on
`doc.scheduler.heartbeat`: its `at` plus `stall_limits.scheduler_stale`, armed again by
each revision of the heartbeat or the rules (`src/heartbeat.rs`). No tick and no write of
another unit is needed. A fresh heartbeat clears the incident at once. Where there is no
heartbeat, the limit counts from when the watcher first missed it, also for a tick and for
`watcher check`.
This is a time-out inside a part and no timed job (hgl-ai#999, Q3, option a).

## Operating rules

`watcher.largest` caps each disk list in `watcher check` at five entries by
default. `watcher.reopen_after` sets the heartbeat watch's delay after an error.
The delay defaults to 30 seconds. If rules change during a pending retry, the
watcher uses the new delay from the original failure time. During a rules read
failure it uses the last validated value it saw.
`watcher.wait` sets the answer deadline of each new `watcher override` request
and defaults to 300 seconds. The command reads rules with its operator
connection, which already has document read access. The rules do not authorize
override requests. Removing a setting from valid rules restores its default.

## Stopped event readers

Deploy State (#7003) and Notifier (#7004) with v6 support before setting
`stall_limits.reader_stopped` in `doc.rules.v2`. That setting enables the check.
Owner notifications also require a matching Notifier urgent rule.

Set `watcher.placements` in `doc.rules.v2` by host and unit. Each value is the
service's hub identity. Each live entry overrides the corresponding host and unit
in `[watcher.placements]` in the host file. Omitted entries use the host-file
values. The default inventory is empty.

```json
{"watcher": {"placements": {"host-a": {"state": "state", "builder": "builder.host-a"}}}}
```

Watcher checks the standard EVT durable for each listed service whose deployment
report records it as installed. Ticks, health and `watcher check` read the current
inventory. The inventory controls observations only. Deployment, credentials and
broker permissions stay under their existing controls.
A backlog starts aging on the first scan that sees it.
If a report or reader observation is unavailable, Watcher keeps that reader's
previous wait and continues the other checks.
Health fails if the rule is enabled and the placement inventory is empty.
`watcher check` returns an error when it cannot complete the reader check,
including when run through a relay that cannot inspect readers. It still reports
other stalls. In JSON, an incomplete result includes `reader_check_error` and
`stalls`.
Advancing the acknowledgement floor, draining the backlog, or recreating the durable
ends that wait. A stall reports the service, the current count of unsettled events,
and when the wait was first observed.

## The size of a bucket

A tick of the watcher reads how many keys, messages and bytes each unit's bucket has, where
an hour has passed since the last read (`src/buckets.rs`, hgl-ai#8073). The units are those
that a deployment report has as installed, and those with an open incident. A new unit needs
no change here. The limits, their defaults and the contract are in `contracts/README.md`,
"The size of a bucket".

It comes after the other checks of the tick. The buckets are read one after another, each
request with a limit of 2 seconds. A bucket that cannot be read is named by the service's
health and the log, and gives no stall and ends none. `watcher check` reads the sizes at once, also
within the hour. Where it cannot read each, as through a relay, it returns an error with
`bucket_check_error` beside `stalls`.

A command unit has no bucket and is left out. One that the hub's layout does not name, as
`install`, is asked for, and the hub refuses it: that is no fault, and the log says so. A
new unit whose rights are not applied yet looks the same.

**Before this version runs:** the rules in force have an `urgent` row for `bucket_size`
(hgl-ai#8131), without which the alarm goes to the digest alone, and the hub's layout is
applied with `alive.v1` in this unit's `consumes`.

## Two instances

Two instances may run at once, as when one takes over from another. A tick goes to one of
them, and to the other if the first ends before it is done. Both keep the deadline on the
heartbeat. Each round writes the ledger by its revision before it publishes, so one incident
gives one event. An instance whose write is overtaken starts its round again at once from the
ledger as it is then, and is not stuck. What one leaves owed the other sends, under the same
id.

Both instances must support the same ledger and outbox. For the transition to or
from stall v6, v9 or v10, stop every running watcher and confirm each has exited before
starting the other version. A pre-v6 instance can discard turn history, clear
an active crossing or send an owed v6 report as v2. One from before v9 would send an
owed report as v6, which has no `hub_store` and no `bucket_size`. One from before v10
would send an owed cleared event as a stall or an owed stall without `key`. Before going back, drain the
outbox as below. Keep the existing durable and ledger on upgrade.
The same holds between a version with `wait_overdue` and one without, and between one with
`test_queue_idle` and one without: the older
one would clear the incident or send an owed report as v2. One without `bucket_size`
clears its incidents, and they are reported again after the upgrade.

## Overdue waits

Each tick lists the `wait.v1` records of every unit that has a bucket (`src/waits.rs`). One
past `stall_limits.wait` is a `wait_overdue`, over when its record is gone or in time again.
Without that row the kit's defaults hold. An open item without a record is not seen. Where
records cannot be listed or read, their incidents stay and the check is incomplete.
Apply the hub's layout with `wait.v1` in this unit's `consumes` before this version runs.

`unbound_work` and `bound_after_task` stay: the coordinator's `bind` record is there only
after a bridge left a bind unanswered, and is gone once the task has ended.

## Turns at the time limit

Set `stall_limits.turns_at_limit` and `stall_limits.turns_at_limit_period` in
`doc.rules.v2`. Both are required for reporting. A zero period disables it.
On each time-limited end the watcher counts distinct turns on that host, including
the end exactly one period earlier. It reports `turns_at_limit` at the threshold
and again only after the count falls below it before a new end.

The ledger keeps the turn id and the hub's first acceptance time even while
reporting is off. A replay of a recorded turn adds no end. The watcher can forget
an id once the period has passed and the hub has dropped the event.
The period still protects ids while the threshold is absent. An older end
given by `unskip` can contribute to a later window but cannot change a crossing
already decided for its host.

On upgrade the watcher reads retained turns in hub order before the first
delivered tick or qualifying end. This includes turns passed before a tick
that was still outstanding. It seeds the ledger once without reporting past
crossings. The scan excludes deliveries set aside by `skip`. The delivery
itself is handled normally on the same durable.

## Tests that wait beside a free place

On each tick the watcher reads `doc.tester.resources.v1` of each host. It reports
`test_queue_idle` once `idle_since` is `queue_stall_seconds` old, while runs wait and
fewer places are used than the `slots` in force. At 180 seconds, the tester's default,
179 seconds give no report and 180 give one.

The tester keeps the time and the limit. Zero turns the check off, and so does a row
without the limit. A row without `waiting`, `used` or `slots` gives no new report, as
nothing shows runs that wait beside a free place. The incident is its host and
`idle_since`, so later ticks add nothing. It lasts until the row has another
`idle_since` or none, as after a step start, with an empty queue or on a full host, or
until the check is off. A higher limit or a missing count does not end it, so one wait
gives one report. A wait beside a free extra place for short runs alone is not reported.

A tester that drains is reported as any other. A hand-over that hangs is what the check is
for (hgl-ai#6265). One that goes well starts a step within the limit.

## The ledger

`doc.watcher.ledger` holds the active incidents and an `outbox`: each event whole, with
its id, from before it is published until the hub has it. After a crash the same event
goes out under the same id, also where its condition has cleared or changed by then. The
hub keeps one event for an id for a day.

What is owed goes out before a round reads the rules or writes anything new. All events of
a round are written before the first of them goes out.

A ledger too large for one document is kept as text in `doc.watcher.ledger.<write>.<n>`,
and `doc.watcher.ledger` then has `parts`, their names in order. It goes back to one
document when it fits.

An older program does not know the outbox. In a ledger of one document it ignores what is
owed, and can lose it. A ledger in parts it refuses: it leaves that as it is and reports
nothing. So go back to an older program only like this:

1. Stop every running watcher service, and keep them stopped.
2. Run `hgl-ai watcher health` of this program. Go on only if its `ledger` check is ok and
   says exactly `0 owed event(s)`. A warning there, or no count, is no zero: put its cause right
   and run it again. The exit code does not tell, as a warning exits 0 too.
3. If events are owed, start this program's service to send them, and begin again at step 1.
   A count taken while a service runs does not hold: it can add events, and one that is
   sent is owed until the ledger says so.
4. With the services still stopped, delete `doc.watcher.ledger` if it has `parts`. The older
   program then starts with an empty ledger and reports the open incidents again.
5. Start the older program.

A ledger from before the outbox has the id of an unconfirmed event and not its body, which
is lost. While the incident goes on with the same level and work, the present observation
goes out under that id as the best replacement: its figures, such as `free_gb` and `since`,
may differ from the first ones. Where the condition has changed or cleared at the first
round after the upgrade, the old id is given up, and a changed condition is a new event.

## Ways out

```
hgl-ai watcher override
hgl-ai watcher override skip|unskip MESSAGE --reason REASON [--thread ID] [--id ID]
```

## Source in v2

Copied and adapted from v2 at `main` `96f595fd`:

| v2 path | v3 path | Change |
| --- | --- | --- |
| `crates/build-client/src/fleet_health.rs`, `crates/build-client/src/fleet_health/priority.rs` | `src/fleet_health.rs` | Pure evaluator takes `HealthLimits` from `doc.rules.v2` (no constants in code); reads `doc.state.*`; `Finding` converts to `evt.watcher.stall.v10`. |
| `crates/gh/src/coord/fleet_health.rs` | `src/ledger.rs`, `src/service.rs` | Tick loop and write-before-publish incident ledger (`doc.watcher.ledger`) move; an event that is not confirmed is kept whole (#5959); controller notes go to coordinator. |
| `crates/gh/src/fleet_priority.rs` | `src/fleet_health.rs` (`priority_join`, `snapshot_from_state`) | Reads open priority tasks and handoff times from `doc.state.task.*` and holds from `doc.rules.v2`. |
| `crates/gh/src/coord/idle.rs` | `src/checks.rs` (`idle`) | Standing-seat idle tracking moves; notes become `dispatch_idle` stalls; v3 worker stalls (`unbound_work`, `bound_after_task`, `handover_open`, `round_end_owed`) added per `#2445`. |
| `crates/gh/src/routing/watchdog.rs` | `src/checks.rs` (`check_ready_stalled`) | For `ready_stalled` (`review` and `landing`), reads `open_waits` of `doc.state.task.*`, and `waits` of `doc.state.pr.*` for a gate or a landing. For a review without `open_waits` it reads the task's `waits`, then the pull request's where the task's names no review or no task is open. A gate without `open_waits` counts from either, and its time is the pull request's where that names a gate or a landing. |
| `crates/gh/src/tasks.rs` (`inbox_watch`) | `src/checks.rs` (`check_unread_inbox`) | Reads `doc.state.seat.*` and `doc.state.task.*`; emits `unread_inbox` stall instead of owner `Status`. |
| `crates/gh/src/disk_watch.rs`, `crates/watchers/src/host_disk.rs` | `src/disk.rs` | Merged disk level, repeat rule, `largest`, and `over_budget` over `doc.state.host.*` and `doc.rules.v2`. |
| `crates/proto/src/timer/engine.rs` | `src/heartbeat.rs`, `src/checks.rs` (`check_scheduler_stale`, `check_schedules_missed`) | `scheduler_stale` from `doc.scheduler.heartbeat` (checked on ticks and at its own deadline) and `schedule_missed` from `doc.rules.schedules`. |
| `crates/hgl-ai/src/cmd/gh.rs`, `crates/hgl-ai/src/cmd/fleet.rs` | `src/command.rs`, `src/main.rs` | `hgl-ai watcher serve` and `hgl-ai watcher check`. |

Added for v3 contracts: `wait_overdue`, `restart_hold`, `reboot_pending`,
`forge_aside`, `unbound_work`, `bound_after_task`, `handover_open`, and `round_end_owed`.

### Not carried

- Sending notes to seats or owner `Status` posts directly (watcher publishes
  `evt.watcher.stall` only; coordinator and notifier act on it).
- `sweep` (`crates/gh/src/power/reoffer.rs`), nightly/gate-speed tick serving, host
  directory walks (`largest`/`over_budget` read the `trees` of `doc.state.host.v2`), and Forge/Bus
  live tests that exercise v2's `Bus`, `Forge`, `Gh`, `LandLock`, or controller note
  delivery.

### Follow-up work

The first unit follows the owner's December 26 scope in #2399, comment 179949.

- #5958 tracks evidence and behavior still needed for B22. Queued moves, builder
  failures and repeated Ready on watched heads need build and run history. No document
  gives each Ready of a head with its time: `doc.state.pr` has only an unread one, and a
  row of `doc.state.timeline` names no head. Held inbox tests need unread and admission
  records. Worker lifecycle, dispatch, PR acknowledgements, reboot transitions, missed
  slots and disk/idle observations need the source evidence or parity tests described
  there.
