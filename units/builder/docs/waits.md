# Waits and their settings

`[builder.waits]` sets the builder's waits and limits. Durations are written as `30s`
or `2m`. A running builder reads the table again, so a change needs no
restart. A bad table is refused as a whole and the last good one stays in
force, also over a restart. `builder waits [--host HOST]` prints a
human-readable summary of what is in force on a builder
(`doc.builder.waits.<host>`), the `owner` epoch of the start that wrote
it, and why its table was refused, or the full JSON document with
`--json`. A refusal names the key and never its value.

The Unix builder also follows `builder.waits.<host>` in `doc.rules.rules`.
Rules use whole seconds and override individual fields. Removing an override
uses the current host file or the default below. If the resulting waits
fail validation, the previous rules stay in force. `builder resources`
shows rules refusals and `builder waits` shows the effective waits and host
file refusals.

The same rules watch supplies these figures. See `builder resources --json`.

| Path | Fallback and effect |
| --- | --- |
| `builder.peer_slots.<host>.<peer>` | Configured peer slots, with zero counted as one. An override caps the peer's own live slot count when available. |
| `builder.probe_ms.<host>` | `remote.lan.probe_ms` (800 ms by default). Applies to new probe phases. Cached routes keep their existing lifetimes. |
| `builder.source_cache_bytes.<host>` | Host file or 8 GiB. Applies at the next local source cache trim. Zero keeps only active trees. |
| `builder.cxx_history_rows.<host>` | Host file or 1024 commits per local C++ cache seed lookup page. |
| `builder.cargo_incremental.<host>.<repo>` | `false`. Applies to the next build ([Trials for Rust](cache.md#trials-for-rust)). |
| `builder.rust_seed_gib.<host>.<repo>` | 0, which is off. From 0 to 4096. Applies to the next build. |
| `builder.author_steps.<host>.<repo>` | Each step that main runs. The steps that an author may name with `manual`. Applies as a build is accepted ([TEST builds](shares.md)). |
| `builder.author_step_slots.<host>.<repo>` | `test_slots` alone. How many builds with such steps run at a time. Zero holds new starts. |
| `builder.source.<host>` | Local source traversal limits. Rules can lower the ceilings of 200,000 entries, 4 GiB expanded and 32 path components. The builder refuses larger values. Cached trees also have to meet the limits. |

Peer identities, LAN addresses, SSH and executable paths remain in local
configuration. Rules preserve identity verification, archive containment
checks and the compressed archive size ceiling.

| Key | Default | Range | What it is |
| --- | --- | --- | --- |
| `keep_limit` | `24h` | 1 s to 24 h | longest reservation from acceptance |
| `kept_bytes` | 68719476736 | nonnegative bytes | total room for kept packs on this host |
| `transfer_idle` | `5m` | 1 s to 24 h | durable protection for a named test transfer between requests, renewed in the second half of the interval |
| `keep_sweep` | `60s` | 1 s to 24 h | between checks for expired reservations and deferred pruning |
| `progress_per_minute` | 4 | nonnegative integer | ordinary progress events per rolling minute per build. First, step starts and final progress bypass the limit. |
| `reread` | `30s` | 1 s to 1 h | between two reads of this table |
| `ready_ask` | `30s` | 1 s to 5 min | for the coordinator's choice of a Ready's host ([Placement](placement.md#placement)); the asker's own deadline ends it earlier |
| `warm_wait` | `5m` | 0 s to 24 h | the longest expected wait on a host that has compiled an author's change before, for which its next build still goes there ([Placement](placement.md#an-authors-own-build)); 0: only where it starts at once. |
| `kept_retry` | `30s` | 1 s to 1 h | between checks for missed task ends and retries to free checkouts that remote commands may still write |
| `owner_retry` | `30s` | 1 s to 1 h | between two tries to take a queued build, or to state what it waits for, after the hub did not answer |
| `build_limit` | `0s` | 0 s to 7 days | from taking a slot to the result, excluding time spent solely waiting for a place, step admission or a resource lock. Preparation, running steps, packing and cleanup count. Zero uses ten times the usual duration, with a 15 minute minimum. A change keeps the time already spent. |
| `fetch_main` | `10m` | 10 s to 1 h | for one fetch of main, which other builds of the repository wait for, and of main of a pinned repository; a running fetch keeps the one it started with |
| `remote_grace` | `10s` | 6 s to 20 s | between TERM and KILL for what a remote command left; a running command keeps the one it started with |
| `step_output` | `5s` | 1 s to 60 s | for the rest of a remote step's output once its session has ended; an error about a missing cap result names it if it ran out |
| `cap_grace` | `25s` | 21 s to 5 min | for a former builder's cap to end its command after a TERM, at a start |
| `alive_every` | `30s` | 1 s to 30 min | between two signs of life |
| `alive_for` | `2m` | twice `alive_every` to 1 h | how long a sign of life holds; it goes with the sign, so the peers use this builder's value |
| `absent_for` | `45m` | 0 s to 7 days | how long another builder may be away, counted from the end of its last sign of life, before this one takes over its builds ([Placement](placement.md#placement)); 0: never |
| `rules_retry` | `30s` | 1 s to 1 h | before the rules document is watched again after its watch ended, and between two tries to show the step figures in force |
| `result_retry` | `15s` | 1 s to 1 h | between two tries to save the result of an ended build, to free a taken reply, to tell a fault of main and to serve requests again, after the hub did not take a write, as with its storage full; also between two reads of the list of builds for a start, after the hub did not give it whole |
| `artifact_cache` | 16 | positive integer | recent build inventories kept for artifact requests |
| `reply_refusals` | 5 | positive integer | refusals before giving up on freeing a reply, excluding outages |
| `reply_sweep_floor` | 1000 | positive integer | minimum sweep threshold for taken pieces |
| `reply_kept` | `30s` | 1 s to 1 h | how long a piece of an artifact that nobody said was taken stays on the hub after its asker's wait ended |
| `look_retry` | `30s` | 1 s to 1 h | before the landings, the queue and the left checkouts are looked at again after a look that failed |
| `claim_look` | `2m` | 1 s to 1 h | between two looks through the landed artifacts that another builder claimed for this one, so that a lost wake costs no more than this |
| `claim_late` | `1h` | 1 min to 7 days | how long such a claim may wait for its build, counted from when it was made or moved to this builder, before the log and the `artifact claims` check of `health`, which the doctor asks of every host, warn of it |
| `author_wait` | `0s` | 0 s to 7 days | how long an author's own build may wait for a place before it ends with that answer ([Shares](shares.md#no-place-for-an-authors-build)). 0: without end, and no end of such a build is an answer |
| `author_late` | `30m` | 1 min to 7 days | how long the oldest of them may wait before the `author builds` check of `health` warns |
| `left_look` | `10m` | 1 min to 1 day | between two looks for the places of finished tasks that no end removes any more ([Left places](task-end.md#left-places)), beside the look after each change |
| `left_measure` | `6h` | 1 min to 30 days | how long the size of such a place counts while nothing uses it; one in use is measured at each look |
| `artifact_copy` | `1m` | 0 s to 10 min | how long the copy of an artifact is tried again after a fault of the host, from its first fault; 0: one try |
| `artifact_retry` | `5s` | 1 s to 60 s | between two of those tries |
| `fault_known` | `7d` | 1 h to 90 days | how long a fault of main is known after the last build that met it; one that comes back later is told again |
| `standby_return` | `2s` (retired) | 1 s to 5 min | retired (compatibility only); standby request return delay now comes from `[kit] return_after_s` / `kit.return_after_s` |
