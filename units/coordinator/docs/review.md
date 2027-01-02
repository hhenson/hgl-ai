# Review inputs and routing, the area of a change

## Review inputs

Slice 2 moves the Ready match and supersession from `crates/gh/src/routing.rs`,
the decision from `routing/events.rs`, tier assessment from `tier.rs` and
Ready order from `candidates.rs` at `564092aba6cbcb1e934fbae7079941e4eb86914e`.

`doc.coordinator.pull.*` keeps webhook facts by repository and PR until
a forge open or read proves the owning issue at the current head. That
snapshot then stays fixed. The task row in the pool takes over, including
later unbound pushes and closes. A Ready can come first and need not
name a PR. If it states a `branch`, that is a nonempty string, or the Ready
is refused before anything is recorded. A worker's Ready comes from the
implementor at an `impl` seat or the pin updater at a `pin` seat, for the
seat's own task (#3092). Roles and the forge check the remote
branch itself. A skipped push can reveal a return to an earlier head.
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
An edit drops the draft read until the next one. The comparison stands only if
the edit states that the base did not change (`base_changed` false, #3738).
Otherwise the review waits for a fresh comparison, which a new Ready brings.

A PR that closed and opens again is reviewed again (#2970). An opening placed
after the last close starts a new visit, which needs its own comparison, read,
labels and Ready from after that opening. Nothing from before it, or from
between the two, brings the candidate back, in whatever order it comes.
Receipts and signoffs for the same head still count. A merge is final. The
worker sends the new Ready; an idle one gets a turn by
`hgl-ai coordinator override step REPO#N assign --reason TEXT`.

The coordinator publishes a wait as `not-acted`. It publishes a candidate as
`applied` with its `tier`, and again when the tier at the head changes: the
forge adaptor puts the tier label on the PR by it (#3382). `review_inputs` checks the saved facts against current rules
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

The coordinator reads the landing file again for each message, as the lander
does at each check, so both take the tier from the same `tier3_paths` (#7249).
If the file gives a Ready change another tier, its next route publishes the
candidate anew: at an event of the task, such as the lander's status, or at other
rules. One that a stop kept off the record goes out at the next route, before any
newer one. If the file has withdrawn that tier since, the lower one goes out in its
place, because the forge never lowers a label. It has the same ID, so the hub keeps
only one of the two when an older handler still publishes the first. If the older one
is there already, the lower tier follows it. A file that cannot be read or parsed
changes nothing, and the health check `followed` warns of it. Replace the file whole,
as `install landing FILE --policy` does: one cut between two rows can still parse,
here and in the lander.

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
the writer's family rule before preferences. Include carried families from the
first worker start on binding 1 at the root, even if main has reached it.
For older rows, recover start order from retained bridge events using
the task timeline when the event and turn IDs differ. A pin contributes
its seat alone. Check each writer's seat and role. Paired starts and ends
must agree on account, runtime and start time as well as model and family.
Contradictory pin stamps and invalid heads block the chain.
A turn that ends at its starting head adds no link or starting head to the
chain. Its end evidence is still required.
After upgrading, use `hgl-ai forge override read REPO PR --reason TEXT` to
retry a review parked for a gap caused by an unchanged turn. The coordinator
rechecks the existing Ready when it receives the PR read.
A slice 2 row publishes one task-scoped `park` decision after the upgrade.
Its place follows all history slice 2 saw, so the row parks until the task
timeline is folded through it. `doc.coordinator.waits` lists these rows too.
The watcher follows those timelines and publishes a wake decision, which the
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
the request's trigger for a checkout answer or a signoff that states its
`request`, from place 1 for any other signoff or an unverified finding. The acknowledgement floor and the state timeline
cannot show this. If a place is gone, the proof earns no credit and one
`proof-history` decision names it. For a signoff, ask the architect once
more: the answer states its request. A finding still ends earlier credit.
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
the rule, stage and constraint, unless a place or an allowance is all that is
short (see [`for`](room.md#room)). Changes to the explanation keep the same
step under that head and policy. Where the rules name one controller seat, the
live service sends one `note.escalate.v1` under the decision's ID; otherwise it
stays a decision only. Pending orders from before #3677 send their note once at
the task's next visit if they still stand. An assignment would change task
admission.

Receipts must match the sent request and its historical binding. Compare
the fixed envelope without the event ID and the complete body for
checkout conflicts before applying local binding checks. Bound the
evidence shown in round notes (`round_evidence_bytes`). Only
the original receipt supplies its effort. A pick for an effort-constrained
stage goes by the effort of the mix offer, which the bind request carries.
The bridge's document alone gives a binding its effort: a seat event can
contradict it, and never stands in for it. A contradiction stays with that
binding. Before a review note of such a stage goes out, the document must show
the binding in force and not released, at that effort. If another has followed
it, pick again. A document that names another task is waited for, as one that
cannot be read. An order from before the need for an effort was saved is judged
by the stages that its reviewer's role could take under the rules revision that
picked it. If that revision cannot be read, the need stands. A receipt's effort
is known only where it is that of the binding its request was sent to, and
nothing contradicted that. A stage that needs no effort works without one. A reviewer bound at an effort that the
stage does not take gets a new binding if an offer has one that it takes.
Runtime selectors wait
for runtime evidence that receipt readers can authenticate.

A landing closes its task only when its body holds against
`evt.lander.landed.v1`. Review evidence belongs to a landing by the rules
alone and names each original receipt's EVT place. It has at least one stage,
and no two stages share a name or a receipt.
The mark `followed` is read in the shape of `owner`.

Lander status and landing events supply the observed main. The lander names
`main` only for an ask, so the first ask cannot wait for one (#3386). While
no event names `main`, go by the checkout of the newest review that counts.
That orders the reviews and the ask, and proves nothing: the lander judges
each ask against the real `main`, and its word replaces the checkout's. A
review that it did not count gives no such baseline. Only the lander proves
Git carry. A configured architect
outside the contributors can sign the current visit independently.

Coordinator routes on published `main` using the stage's `main`. Only Lander
applies `train_main` above a predecessor (#6023). A wait on the batch line
leaves the ask queued. The receipt line still reports the review on published
main. Each landed event ends its own task and records the shared
`resulting_main`. Even a late rules landing that names a newer main offers
the freed place to reviews waiting for room in the same repository.

On a confirmed train, each nonfinal event carries the remaining members
in landing order (#6065). Coordinator saves them with the tip before routing.
Only a matching task, PR, head, visit and original entry defer a new review
or land ask. It checks the pre-push EVT stream and coverage on each use.
A restart preserves those bindings. A replacement EVT stream starts a new
landing history. Restoring an older delivery can finish its task without
moving the new stream's main. Each member closes on its own event, even if
an earlier delivery was skipped. Its neighbours in the saved chain still
determine which merge and suffix it must report. Coordinator retires the
member's wait only after recording the landing in the pool.
Unlisted tasks can route immediately, including when a brought merge names
a later main and carries no list.

### A head that mends small findings

The live list `review.repeat_after` names the worst findings after which the next head
is read again (#9086). Without it that is `P1`. A receipt with findings that does not
state its `worst` counts as `P1`.

After any other findings the author gets the send-back as ever, and the next head with a
Ready needs no second review: the receipts of the head before count there as clean ones,
for the stages that they were asked for. A stage that nobody took yet is still asked for.
The stage's `carry` does not apply. Its `main` does: a stage with `current` is asked for
again once `main` has moved. The land decision and the wait for the lander say
`reviewed at HEAD, small points mended since`.

The head is read again as before this if one of these holds:

- it changes `contracts/` or a path of `read_paths`, or its task is `risk:sensitive`;
- the send-back was also for an objection, the designer's edits, a failed gate or a
  conflict, or another such send-back followed it;
- the author disputed the findings;
- the operator, the controller or a new assignment gave the author a note before that
  Ready. A note that did not come from this unit is not seen;
- a finding at the head before is not in the send-back's note, or the note has less
  than the whole of a review: it was cut by `sendback_evidence_bytes` or
  `sendback_note_bytes`, or EVT no longer had it;
- the head is not the first with a Ready after the send-back.

Small findings in a row add up: with two stages, each reviewer reads the change once.

The lander judges the review itself. Until it knows this rule (#9089) it does not count
such a head. Its word then ends it, and the review is asked for at that head as before.
So each such head costs one more answer of the lander, and no change lands unread.

### The area of a change

The lander gives a change one gate, by the rows `units` of the landing settings.
The coordinator reads the same rows for the whole comparison and asks for no
landing if it finds no gate: no path, a path that no row covers, two targets, a
reserved name under `units/`, or a target without a row that has platforms. The
unit `release` is judged by its row, as each other unit. One
`escalate` with the rule `area-unserved` gives the reason once the change could
land. `kit/` and `contracts/` are targets of their own, each served only by a row
of its name. A change of `kit/Cargo.toml` or `kit/Cargo.lock` with only
`units/*/Cargo.lock` is also served by `kit`, as the lander serves it. Nothing
else here forbids them. Add the row for `kit` or for
`contracts` only when the builder can pack it (#2689), and for `contracts` also
when roles can send the designer's read (#2692): with an earlier row an ask ends
or waits for good (`units/lander/README.md`).

Add the row for `release` only once the lander can gate that unit (#4358). Until
then a change to `units/release/` with a row waits for good: the lander refuses
nothing, line 1 of its `evt.lander.status` is `missing` with `no packed inputs
for the release unit`, and no `escalate` follows here. Without the row the
`area-unserved` above tells the controller.

The settings are read again for each message, so a change needs no restart.
