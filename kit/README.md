# hgl-ai-kit

The v3 kit (`design/v3/3-contracts.md`, kit): the `Hub` trait and the hub in memory,
settings, the service and command runners, one log format, and the test harness (the
hub suite, the schema check, the player, the command player and the contract tests).
A package of its own: the root workspace does not see it, and it links no crate of
`crates/`.

| Module | |
| --- | --- |
| `hub` | The trait, the envelope, a message with its place, a revision. |
| `hub::memory` | The hub with no process and no real time, for the unit tier. |
| `hub::nats`, `hub::cred` | The hub on NATS: hgl-ai#2384. |
| `clock` | Every time and wait; `ManualClock` for tests. |
| `settings` | `[<unit>]` of `hgl-ai/host.toml`, or `HGL_AI_HOST_FILE`. |
| `service` | `up`, `health`, `override` with `skip` and `unskip`, the aside documents. |
| `command` | `--json`, `--request FILE`, `health`, exit codes 0, 1, 3, 10. |
| `way` | The override, its record, a message set aside, the reply, health, up. |
| `log` | One JSON object a line on standard error. |
| `testing` | `hub_suite`, `schema`, `player`, `command_player`, `contract`. |

A unit's contract tests are one call: `testing::contract::service` or
`testing::contract::command`, from its `unit.toml`. `tests/sample_unit` shows both
tiers. The test target `contracts` checks every example under `contracts/`.

Copied, not linked, from v2 at `478ce0807`: the settings loading from
`crates/config/src/lib.rs` (`expand`, `parse_duration`, the read and parse errors) and
the closed-stdout policy of `crates/output`. The documents follow the shape of
`crates/bus/src/state.rs`: get, a put at a revision, create-if-absent, watch.
