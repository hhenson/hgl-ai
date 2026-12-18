# hgl-ai-kit

The v3 kit (`design/v3/3-contracts.md`, kit): the `Hub` trait and the hub in memory,
settings, the service and command runners, the log set-up, and the test harness (the
hub suite, the schema check, the player, the command player and the contract tests).
A package of its own: the root workspace does not see it, and it links no crate of
`crates/`.

| Module | |
| --- | --- |
| `hub` | The trait, the envelope, a message with its place, a revision. |
| `hub::memory` | The hub with no process and no real time, for the unit tier. |
| `hub::nats`, `hub::cred` | The hub on NATS: hgl-ai#2384. |
| `clock` | Every time and wait; `UtcClock`, and `ScriptedClock` for tests; the compact stamp. |
| `settings` | `[<unit>]` of `hgl-ai/host.toml`, or `HGL_AI_HOST_FILE`. |
| `service` | `up`, `health`, `override` with `skip` and `unskip`, the aside documents; an override's claim (`doc.<unit>.override-claim.<id>`, its first write) and record. |
| `command` | `--json`, `--request FILE`, `health`, exit codes 0, 1, 3, 10. |
| `way` | The override, its record, a message set aside, the reply, health, up. |
| `log` | `tracing` to standard error, filtered by `HGL_AI_LOG`. |
| `testing` | `hub_suite`, `schema`, `player`, `command_player`, `contract`. |

The kit reads a message only where its envelope is `envelope.v1`'s and it is exactly
`env` and `body`; one it cannot read is acknowledged and stops nothing.

A unit's contract tests are one call: `testing::contract::service` or
`testing::contract::command`, from its `unit.toml`. `tests/sample_unit` shows both
tiers. The test target `contracts` checks every example under `contracts/`.

Copied, not linked, from v2 at `478ce0807`, as the "Source in v2" table of hgl-ai#2383
gives it; each module's doc names its source. The shapes of `way` follow
`contracts/common/` (hgl-ai#2382); `tests/fixtures/contracts/common` is a copy of it
until that lands.
