# Coordinator

Slice 1 of #2409 moves the worker picker, rotation, admission and decision
from v2 at `9176d7662c1a0b140d9fd489eb2748e4d367b543`. Sources are
`crates/gh/src/routing/{worker,class,rotation,cap,cap/lifecycle,events}.rs`,
`crates/bridge/src/completion.rs` (failover) and
`crates/hgl-ai/src/cmd/gh.rs` (service and picker entry).

The kit runs the service. The host file supplies `[coordinator.hub]`,
`coordinator.bind_seconds` and `coordinator.landing` (the shared landing TOML).
`[coordinator.tuning]` holds figures that change live (see below).
The rules supply the mix, model families and limits. Offers are ordered. Within one offer,
accounts compete by remaining allowance, task and worker history, host load,
host name and login. Each review row for the class requires a distinct
worker. Admission requires room for all reviews at once. For work in
hand, the picker counts how many tasks can land by fitting each task's
remaining reviews together and releasing its slots on landing. It takes
the first candidate in preference order that maximizes this count and
waits if every choice would lower it. A new writing family must leave
an independent family with a configured account for each unbound review,
even during a hold. A pending handover keeps both bindings in force for
independence checks.

An issue label change supplies the class. If the queue has folded later
events, the coordinator checks the task timeline and reads intervening
issue events for the latest labels. Missing evidence leaves the trigger
for redelivery. State slots and open pull requests count toward the repository
cap. Bridge bindings and live reservations supply the pool counts.

The revision of `doc.coordinator.pool` serializes admission. It holds live
reservations and the latest task row. Before changing tasks the coordinator
copies that row to its own document, preserving replay and closure history.
Oversized pool, task and PR records use ordered references to immutable
`doc.coordinator.evidence.*` parts. Large comparisons stay separate from
writer history. Each document stages its own parts before the revision
change. The successful writer reclaims obsolete parts and leftovers
from failed attempts. Reloading the owner resumes interrupted cleanup,
including for a bound PR whose staging document no longer changes.
Retries keep the step and use fresh request IDs. After an uncertain attempt,
a refused retry holds room until the bridge document shows the binding or
confirms its number was made void. If a turn is running, the coordinator
saves the wait for its end with the pending step before requesting a void.
Recovery checks the decision and assignment by ID
before publishing either again.

A later debugger or test-writer ask reserves its current binding by ask ID.
Opening the ask transfers the slot to the task row in one pool revision.
Completion or cancellation releases only the matching ask. The task row
keeps ended IDs per helper until closure so replay cannot take the slot
again. Tests exercise the reservation methods directly until ask routing
is wired.

Run `sh ci/v3-gate.sh --hub coordinator` on Linux. Tests use the kit in
memory with kit seat parts for worker messages. Live delivery tests follow
in the last slice.

## Live figures

`[coordinator.tuning]` of the host file. Every key is optional.

| Key | Default | Range | What it bounds |
| --- | --- | --- | --- |
| `history_reads` | 64 | 1 to 1024 | EVT places asked for at once while history is read |
| `review_search_limit` | 100000 | 1 to 10000000 | Stage assignments the judge tries on one path. Past it the review is escalated, and the reason names the limit |
| `round_evidence_bytes` | 1200 | 64 to 1200 | Evidence of one finding kept for a later round's note. `note.review.v2` allows no more |
| `escalation_bytes` | 1024 | 64 to 16384 | Reason in an escalation's decision and note |
| `review_value_bytes` | 128 | 16 to 16384 | A seat, model or other value, or a list of them, in the judge's text |
| `review_reason_bytes` | 256 | 16 to 16384 | One reason in the judge's text, such as a refused proof or a path's miss |
| `policy_id_bytes` | 80 | 16 to 16384 | An id quoted from review rows that are refused |
| `policy_error_bytes` | 512 | 16 to 16384 | The decoder's error for review rows it cannot read |

An escalation can quote the judge's text, so its detail is cut by the two
`review_*_bytes` keys before `escalation_bytes`. For refused review rows, a
`policy_*_bytes` key cuts before `review_reason_bytes`. Raise each of them to
see more.

The coordinator reads the file again for each message and health check, so
a change needs no restart. A waiting review uses a new search limit at its
next event. Any rules change routes every waiting review. A bad value keeps
the last good one of its key. A file that cannot be read whole keeps them
all. After a restart a bad value has no last good one, so its default
applies. The health check `tuning` shows the values in force and warns of
each bad one.

Text already kept or published stays as it was cut. A new bound neither
turns an exact copy into a conflict nor repeats an order. The lander has
its own judge. Keep `review_search_limit` the same there once it has the
setting: a path that one judge proves within its limit can be missing in
the other.

## Review inputs

Slice 2 moves the Ready match and supersession from `crates/gh/src/routing.rs`,
the decision from `routing/events.rs`, tier assessment from `tier.rs` and
Ready order from `candidates.rs` at `564092aba6cbcb1e934fbae7079941e4eb86914e`.

`doc.coordinator.pull.*` keeps webhook facts by repository and PR until
a forge open or read proves the owning issue at the current head. That
snapshot then stays fixed. The task row in the pool takes over, including
later unbound pushes and closes. A Ready can come first and need not
name a PR. A skipped push can reveal a return to an earlier head.
The coordinator looks up the first EVT place by ID before folding
the facts. A different head invalidates earlier Ready claims even before
binding. A new push to the same SHA needs a fresh draft read. After a
move, a read for the returning head can precede the push that proves
the return. A different observed head interrupts that read. After the
return, a new contradictory snapshot suspends the visit until a distinct
push, even when the return push was unbound. An unbound read of an old
head can be ignored only while the current visit has never had a task
binding or a read. Losing draft proof or receiving an unbound supplement
does not erase that history. A stale push update with a
new ID invalidates earlier draft reads but cannot replace the selected
paths. Replaying the original event ID leaves the visit intact. The read,
push and selected comparison must agree on any named task before binding.
Only the selected comparison keeps its paths. If a skipped push makes a
supplement stale, the coordinator recovers the earlier comparison at its
original EVT ID and place. If that event is unavailable, the review waits
for a fresh comparison and the consumer continues.
The coordinator publishes its candidate or wait as
`not-acted`. `review_inputs` checks the saved facts against current rules
and orders candidates by repository priority and Ready place in EVT.

A candidate needs issue and PR labels, a whole comparison, a non-draft
read at the current head and the bridge writer chain through that head.
A topic author needs a writing turn and a matching control role in rules.
An owed end needs its matching completion. The lander alone can prove
the first start is on main. Label snapshots cannot prove owner removal
of `risk-high`, so its floor persists. Omitted tier-3 prefixes wait for
resolved settings in the landing file. Ordinary files keep the
tier-2 floor. No line counts or configured tier-1 path list are available
for a discount.

## Review routing

Slice 3 adapts `crates/gh/src/routing.rs` and `routing/stamp.rs` from
`0cb43f9d704156dfccfe040feea0f391d7b18663`. The dated fixtures come
from `crates/proto/src/review_policy/`. The policy, facts, judge and
table tests use #2410's port of the three proto review modules at
`3bc843436787d094a901357f982d1555accd6f7d`.

Each candidate has separate review and architect orders. Judge authenticated
receipts against the retained rules revision, try the closest path's first
miss, then the remaining paths in policy order. Try other equally long
prefixes within the path's search budget (`review_search_limit`). Apply stage constraints and
writer independence before preferences. Include carried families from the
first worker start on binding 1 at the root, even if main has reached it.
For older rows, recover start order from retained bridge events using
the task timeline when the event and turn IDs differ. A pin contributes
its seat alone. Check each writer's seat and role. Paired starts and ends
must agree on account, runtime and start time as well as model and family.
Contradictory pin stamps and invalid heads block the chain.
A slice 2 row publishes one task-scoped `park` decision after the upgrade.
Its place follows all history slice 2 saw, so the row parks until the task
timeline is folded through it. `doc.coordinator.waits` lists parked rows.
A watcher follows those timelines and publishes a wake decision, which the
coordinator consumes in EVT order to route the row again. State indexes
an event ID once, so recovery then reads every EVT place from the task's
first turn through the migration decision. A contradicting copy blocks the
chain. A missing place withholds it unless an earlier read got past it.
`landing.revoked` rows are read strictly, from TOML and JSON alike: an
object with a whole `bridge.<host>` identity and an optional integer cutoff
in `1..=i64::MAX`. A float, even an integral one, an explicit null, a
repeated member or a positional row refuses the whole file. Unknown
members are skipped unread.
A proof after its sender's revocation cutoff counts once EVT shows no
earlier copy at or below the cutoff. Read every place in that range: from
the request's trigger for a checkout answer, from place 1 for a signoff or
an unverified finding. The acknowledgement floor and the state timeline
cannot show this. If a place is gone, the proof earns no credit and one
`proof-history` decision names it. A finding still ends earlier credit.
Keep a digest of each fixed turn envelope and full body. Starts for the
same turn must agree on the whole body. One completion ID can settle
each owed end. A takeover bridge can republish a decided end unchanged.

A bridge finding on this PR and head sets the cutoff at its original
event, even with a writer conflict, zero main or mismatched reviewer stamp. A bad
stamp proves no binding, effort or round. The first worker is `review`,
later workers are `review-<stage>`. Preserve an eligible binding across
rounds. The pool records the order before binding, then the decision
precedes the note. Replay checks both IDs.

A missing route records one `escalate` decision for the controller with
the rule, stage and constraint. Changes to the explanation keep the same
step under that head and policy. Live delivery stays pending until #2947
and its readers land. A played recipient checks the note and lost reply.
An assignment would change task admission.

Receipts must match the sent request and its historical binding. Compare
the fixed envelope without the event ID and the complete body for
checkout conflicts before applying local binding checks. Bound the
evidence shown in round notes (`round_evidence_bytes`). Only
the original receipt supplies its effort. Effort-constrained selection
requires a bound seat event corroborated by bridge history. A fresh binding
cannot satisfy an effort constraint until #2948. Runtime selectors wait
for runtime evidence that receipt readers can authenticate.

Lander status and landing events supply the observed main. The first
request can precede this evidence. Current and disjoint proofs wait for
a baseline. Only the lander proves Git carry. A configured architect
outside the contributors can sign the current visit independently.
Findings delivery and landing requests follow in later slices.
