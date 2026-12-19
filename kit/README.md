# hgl-ai-kit

The v3 kit (`design/v3/3-contracts.md`, kit): the `Hub` trait and the hub in memory,
settings, the service and command runners, the log set-up, and the test harness (the
hub suite, the schema check, the player, the command player and the contract tests).
A package of its own: the root workspace does not see it, and it links no crate of
`crates/`.

| Module | |
| --- | --- |
| `hub` | The trait, the envelope, a message with its place, a revision. |
| `hub::memory` | The hub with no process and no real time, for the unit tier; rights from `hub.toml`. |
| `hub::nats`, `hub::cred` | The hub on NATS, as one identity of its NKey seed file; each unit an account of its own. |
| `clock` | Every time and wait; `UtcClock`, and `ScriptedClock` for tests; the compact stamp. |
| `settings` | `[<unit>]` of `hgl-ai/host.toml`, or `HGL_AI_HOST_FILE`. |
| `service` | `up`, `health`, `override` with `skip` and `unskip`, the aside documents; an override's claim and record. |
| `command` | `--json`, `--request FILE`, `health`, exit codes 0, 1, 3, 10. |
| `way` | The override, its record, a message set aside, the reply, health, up. |
| `log` | `tracing` to standard error, filtered by `HGL_AI_LOG`. |
| `testing` | `hub_suite`, `schema`, `player`, `command_player`, `contract`; `hub_process` and `layout`, a real `nats-server` with the layout of the `hub.toml` files applied. |

The kit reads a message only where its envelope is `envelope.v1`'s and it is exactly
`env` and `body`; one it cannot read is acknowledged and stops nothing. The hub in
memory sends nothing that a reader cannot read. A request's `until` is the whole second
at or after the one asked, as the envelope carries it: the sender waits to it, and the
unit reads the request as late from it on. A request row's `roles` hold of a bridge's
asks only (`file.hub.v1`), and rows and grants name units by their declared identity,
the operator by the common `hub.toml`'s.

The kit's own documents, which no other unit reads (`units/README.md`, rule 8):

| Document | |
| --- | --- |
| `doc.<unit>.override-claim.<id>` | An override's first write: a refusal (late, or no override), which is spent; or the claim to act, with the fixed envelope, the body and the event's id; then that its record is published. |
| `doc.<unit>.override.<id>` | Its record (`override-record.v1`), written once, also of a refusal of a well-formed override; `evt.<unit>.override` is published from it. |
| `doc.<unit>.aside.<id>` | A message set aside (`aside.v1`). An `unskip` takes it by revision once the `skip` that set it down has a published `done` record of it, under an attempt and a lease that it renews while the unit has the message. An attempt whose lease is taken over or ends unrenewed stops the unit's work, whose hub refuses the effects that start from then on; another takes over a retry after the lease ends. An effect started in the lease that the hub applies more than a retry later may land after the takeover: a unit keys a message's work by its id. The aside must hold the message that its key names. It writes `given` or `refused` before its record. |
| `doc.<unit>.stuck.<id>` | A message that the unit could not get past, whole at its place, and its delivery's state: `stuck`, `trying`, `past`, `aside`, `termed`. It names the consumer whose delivery it is; only that consumer's settlement moves it on. Each step is put-if-revision; `past` is written before the delivery is acknowledged, and `termed` after it is terminated. A `skip` is done once it is `termed`, or the hub says the delivery is settled. |

The one-call harness holds the unit to what its `unit.toml` consumes: it reads the events
and documents named there, a note, and its own unit's names, and a read beyond that is
refused and found, whatever the unit does with the refusal. It writes the `ok` examples
of each document that a unit reads, under their file names, and answers each request that
it sends to another unit `accepted`. A request to a unit that its `consumes` names no
request of has no taker there: it fails as it is sent, and is a finding; so is one that
the player cannot read. An event or note that it gives is fetched by its id. `Fixtures` (`testing::player`), set in the `prepare`
of `service_with`, give the documents under the keys that the unit reads and the replies,
such as a `done` with its value, that a caller needs; each is checked against its contract.
An example's file name is a label, not a key: `Fixtures::key` (`""` for a contract that is
one document under its own name, or a fixed key) and `Fixtures::key_of` (a key that its
value holds, such as `<repo>.<n>`) give the key of a contract's examples, and a name that
is not a document's is a finding. A service has one value for each name: a contract's good
fixtures in place of its examples.

A file that a unit reads is given by its own start, which knows its path and form:
`contract::files` gives each consumed `file.` example to the unit's reader, as the value
it reads as, and expects it to accept each `ok` one and refuse each `bad` one.
`contract::documents` does the same with each consumed document, good and bad, through
the unit's reader on the hub as the unit connects, each as the only document, a good one with a
field the reader does not know, beside any `Fixtures`. Live JetStream permissions are
hgl-ai#2384's.

A unit's contract tests are one call: `testing::contract::service` or
`testing::contract::command`, from its `unit.toml`. A service's own ways out,
`override.<unit>.v1` in `provides`, are asked on `req.<unit>.override`: each `ok`
example is done, or, for the kit's `skip` and `unskip`, answered, and each `bad` one
refused. `tests/sample_unit` shows both
tiers. The test target `contracts` checks every example under `contracts/`, and fails
where that tree is absent. A test lists `contract::common()`, the common contracts of
the checkout, with its own.

Copied, not linked, from v2 at `478ce0807`, as the "Source in v2" table of hgl-ai#2383
gives it; each module's doc names its source. The shapes of `way` follow
`contracts/common/` (hgl-ai#2382).
