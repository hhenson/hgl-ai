# Watcher

The v3 watcher unit (`hgl-ai#2399`, card **watcher** in `design/v3/3-contracts.md`): looks
for what is stuck and publishes `evt.watcher.stall.v2`. It never acts on a stall and keeps
no limit in its code.

- **Provides:** `evt.watcher.stall.v2` and `evt.watcher.stall.v3`.
  The watcher reads `doc.tester.resources.v1` on each scan. A queue with
  spare places and no step start for the tester's configured interval
  raises one `test_queue` incident per host on v3. Other stalls stay on v2.
- **Consumes:** `evt.scheduler.tick.v1`, `doc.scheduler.heartbeat.v1`, `doc.rules.v2`,
  `doc.state.task.v1`, `doc.state.pr.v1`, `doc.state.seat.v2`, `doc.state.host.v1`,
  `doc.state.unit.v1`.
- **Commands:** `hgl-ai watcher serve`, `hgl-ai watcher check [--json]`,
  `hgl-ai watcher health`, `hgl-ai watcher override <skip|unskip> ...`.

`hgl-ai watcher check` runs the same checks once against the hub and prints what a tick
would publish without publishing any event or writing the ledger.

## Ways out

```
hgl-ai watcher override
hgl-ai watcher override skip|unskip MESSAGE --reason REASON [--thread ID] [--id ID]
```

## Source in v2

Copied and adapted from v2 at `main` `96f595fd`:

| v2 path | v3 path | Change |
| --- | --- | --- |
| `crates/build-client/src/fleet_health.rs`, `crates/build-client/src/fleet_health/priority.rs` | `src/fleet_health.rs` | Pure evaluator takes `HealthLimits` from `doc.rules.v2` (no constants in code); reads `doc.state.*`; `Finding` converts to `evt.watcher.stall.v2`. |
| `crates/gh/src/coord/fleet_health.rs` | `src/ledger.rs`, `src/service.rs` | Tick loop and write-before-publish incident ledger (`doc.watcher.ledger`) move; controller notes go to coordinator. |
| `crates/gh/src/fleet_priority.rs` | `src/fleet_health.rs` (`priority_join`, `snapshot_from_state`) | Reads open priority tasks and handoff times from `doc.state.task.*` and holds from `doc.rules.v2`. |
| `crates/gh/src/coord/idle.rs`, `crates/gh/src/coord/repo_idle.rs` | `src/checks.rs` (`idle`) | Standing-seat idle tracking and repo incident cursor move; notes become `dispatch_idle` stalls; v3 worker stalls (`unbound_work`, `bound_after_task`, `handover_open`, `round_end_owed`) added per `#2445`. |
| `crates/gh/src/routing/watchdog.rs`, `crates/gh/src/coord/operator.rs` | `src/checks.rs` (`check_ready_stalled`, `operator`) | Reads `doc.state.pr.*` (`waits`, `unread_ready`) for `ready_stalled` (`review` and `landing`). |
| `crates/gh/src/tasks.rs` (`inbox_watch`) | `src/checks.rs` (`check_unread_inbox`) | Reads `doc.state.seat.*` and `doc.state.task.*`; emits `unread_inbox` stall instead of owner `Status`. |
| `crates/gh/src/disk_watch.rs`, `crates/watchers/src/host_disk.rs` | `src/disk.rs` | Merged disk level, repeat rule, `largest`, and `over_budget` over `doc.state.host.*` and `doc.rules.v2`. |
| `crates/gh/src/buildwatch.rs` | `src/checks.rs` (`buildwatch`) | Pure candidate filter kept; triage note delivery goes to coordinator. |
| `crates/proto/src/timer/engine.rs`, `crates/install/src/doctor.rs` | `src/checks.rs` (`check_scheduler_stale`, `check_schedules_missed`, `scheduler_logic`) | `scheduler_stale` from `doc.scheduler.heartbeat` (checked on ticks and `doc.state.host.*` changes) and `schedule_missed` from `doc.rules.schedules`. |
| `crates/hgl-ai/src/cmd/gh.rs`, `crates/hgl-ai/src/cmd/fleet.rs` | `src/command.rs`, `src/main.rs` | `hgl-ai watcher serve` and `hgl-ai watcher check`. |

Added for v3 contracts: `not_run_wait` (all three targets: `build`, `run`, `gate`, with
both `seat` and `parts` and gate `ids` reopening), `restart_hold`, `reboot_pending`,
`forge_aside`, `unbound_work`, `bound_after_task`, `handover_open`, and `round_end_owed`.

### Not carried

- Sending notes to seats or owner `Status` posts directly (watcher publishes
  `evt.watcher.stall.v2` only; coordinator and notifier act on it).
- `sweep` (`crates/gh/src/power/reoffer.rs`), nightly/gate-speed tick serving, host
  directory walks (`largest`/`over_budget` read `doc.state.host.trees`), and Forge/Bus
  live tests that exercise v2's `Bus`, `Forge`, `Gh`, `LandLock`, or controller note
  delivery.

### Follow-up work

The first unit follows the owner's December 26 scope in #2399, comment 179949.

- #5958 tracks evidence and behavior still needed for B22. Queued moves, builder
  failures and repeated Ready on watched heads need build and run history.
  Held inbox tests need unread and admission records. Worker lifecycle, dispatch,
  PR acknowledgements, reboot transitions, missed slots and disk/idle observations
  need the source evidence or parity tests described there.
- #5959 tracks durable pending event payloads, reconnecting host prefix watches,
  shared kit helpers, and remaining service and restart proofs.
- #5883 tracks scheduler failure when neither ticks nor host updates arrive.
