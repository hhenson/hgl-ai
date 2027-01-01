# scheduler

The Linux and macOS service says when each timed job is due, by a tick, and does none of
the work. Start it with `serve` (or `run`) and its `[scheduler.hub]` settings.
`list` and `trigger` use the caller's identity (`[hub]`, falling back to `[scheduler.hub]`
for `list`), or the turn's relay (`HGL_AI_RELAY`) in a control seat's turn.

```text
hgl-ai schedule list
hgl-ai schedule trigger NAME
hgl-ai schedule tick NAME --reason TEXT
```

When the service is down, run `tick` with the operator's settings file. It
needs the operator key in `[hub]` and the scheduler key in `[scheduler.hub]`
on the same hub. A relay cannot run it. A held scheduler lease refuses it.

`tick` fires immediately, even before the first slot or outside grace.
It leaves planned slots untouched. The event carries `manual: true`, the
authenticated operator in `by` and the supplied `reason` (one nonblank
line up to 200 bytes). Calls for the same schedule, UTC second, operator
and reason share a `manual_id` and produce one event, even across restart.

## Contracts

- **Provides:** `evt.scheduler.tick.v1`, `doc.scheduler.heartbeat.v1`,
  `req.scheduler.trigger.v1`.
- **Consumes:** `doc.rules.v2` (`schedules` and `scheduler`).
- **Private documents (rule 8):** `doc.scheduler.lease` (fenced generator lease
  and schedule vault read by `schedule list`), `doc.scheduler.schedule.<name>`
  (per-schedule mirror and migration source), `doc.scheduler.trigger.<name>`
  (manual trigger queue), `doc.scheduler.manual.<manual_id>` (operator
  tick receipt), and separate trigger outcome and coalescing records.

A tick missed while the scheduler was down fires at most once if within the
schedule's `grace` window; older slots are skipped and counted in `misses`.
Manual triggers are requested through `req.scheduler.trigger.v1`: two triggers
for the same registration stamped in the same second coalesce into one
manual tick, an ID already taken emits no second tick, and the kit refuses a new request delivered after its envelope `until`. The
CLI sets that deadline 300 seconds ahead. A request taken in time can finish
after its deadline.

## Live settings

The scheduler reads `doc.rules.v2.scheduler` while running. Removing an
override restores its default. Health shows the effective values and any
rejected settings. Invalid combinations keep the last usable settings.

| Setting | Default | Effect |
| --- | ---: | --- |
| `hb_every` | 30 s | Heartbeat interval. Must be below `stall_limits.scheduler_stale` when set. |
| `lease_ttl` | 60 s | Generator lease lifetime. A change ends the old lease and contends for a new one. |
| `lease_refresh_every` | 10 s | Lease renewal interval. Must be below the lease lifetime. |
| `trigger_max_age` | 300 s | Age limit for a new manual trigger at intake. |
| `generator_poll` | 1 s | Standby retry interval. An observed lease expiry wakes standby sooner. |
| `slot_cap` | 100000 | Maximum slots counted per schedule during catch-up. Values above the 100000-slot work budget use that ceiling. |

The hub still enforces the request envelope deadline and existing caller
rights. Accepted trigger IDs keep their idempotent replies. Lease acquisition
and schedule-state writes retain their hub revision fences. The watcher owns
the stale-heartbeat threshold. The calendar search horizon is internal.

## Source

Copied and adapted from v2 at `96f595fd1f04a002f9e6fa3b825232375ef8ba10` (#2393):

- `crates/proto/src/timer/schedule.rs` -> `src/schedule.rs`
- `crates/proto/src/timer/wire.rs` + `TickEvent` from `crates/proto/src/events.rs` -> `src/wire.rs`
- `crates/proto/src/timer/engine.rs` -> `src/engine.rs`
- `crates/config/src/scheduler.rs` -> `src/rules.rs` (reading `doc.rules.v2`)
- `crates/bus/src/timers.rs` -> `src/store.rs` (on the kit's `lease` and `Hub`)
- `crates/bus/src/scheduler.rs` -> `src/runner.rs` and `src/service.rs`
- `crates/hgl-ai/src/cmd/scheduler.rs` + `schedule.rs` -> `src/main.rs` and `src/command.rs`

Not carried:

- `train_timer_name` (`crates/proto/src/timer/schedule.rs`): v3 runs no train.
- `crates/proto/src/timer/catalog.rs`: job names are rows of `doc.rules`, not code.
- `crates/ci/src/timer_loops.rs`: a check; belongs to `checks`.
- `schedule add` / `remove` and `schedule_def_put` / `del` / `defs`: owned by `rules`.
- `TickSubscriber` (`crates/bus/src/tick.rs`): reader-side helper; each unit that
  reads ticks keeps its own small check.

Nothing here links a crate of `crates/`.
