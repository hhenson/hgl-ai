# Landing requests

## Landing requests

Slice 5 moves candidate order from `crates/gh/src/candidates.rs` and the
merge review and decision from `crates/gh/src/routing.rs` and
`routing/{cap,events}.rs` at `564092aba6cbcb1e934fbae7079941e4eb86914e`.

A change has one land step per head. The first matching `flow` row in the
live rules sets `steps.join.needs`. Both flow and review selectors match
`labels` against whole issue label names in `doc.state.task`. If no row
matches or the row omits `join`, the usual review and signoff must hold
and no finding may be open. A waiver counts only for its repository,
issue, head and proof, up to its expiry. The request records the matched
row's id, revision and needs before waivers. Retries keep that body.

When a selector uses issue labels, routing waits until state has folded
the latest label event. An open owner question blocks automatic joining
only when `no-hold` is due. It still holds back other work. The designer's
read belongs to `pull-request` for joining and still precedes final review.

When the change joins before review, review continues. A missing receipt
while it waits leaves the review request in place. Findings still go to
the author, and the lander sees the receipt in the event stream.

Changes that one event makes eligible
ask in owner priority, then Ready order. The lander's queue holds the asks:
the coordinator keeps none of its own. It asks for every repository of the
landing settings. `lander_serves`, `train` and `coordinator_lands` choose
among v2's ways to land and do not count here. The task keeps its place
until the landing or the closure. An accepted ask, a status and a passing
gate do not release it. A landing alert has its own order so that a review
waiting for room can proceed. Removing the proof that caused a refusal
allows one fresh ask. An operator's drop stays in force.

Save the step with its one request id, publish its decision, then ask. Check
the rules and the row again before every request. Wait `land_ask_seconds` for
the reply, but let the lander take the ask for `land_valid_seconds`. A lost reply is asked
for again under the same id, which the lander takes once. The step keeps
that id (#3310). The hub takes a repeat for sent already only for a
day, so a later try is a new message, and it can meet the kept refusal of an
earlier try that came late. That refusal does not end the ask: the lander can
still take the later try, and a second id beside it could undo a drop. Any
other refusal goes to the controller, unless the lander marks it to be asked
again (below).

A lander that does not answer holds back only the asks (#3407). The step
stays at `Asking` and the event is done, so other tasks go on. The next ask
of any change of that repository goes out `land_retry_seconds` later: a lander
that is down costs one wait for a reply for each repository in that time, not
one per change. Another repository's asks go on.
`doc.coordinator.asks` lists the changes that wait, each with the time of its
next try. A watcher publishes a `land-again` decision at that time, which the
coordinator consumes to route the change again. An event of the lander about
the ask is taken up when it comes. An ended ask that is still in the lander's
queue, and the kept refusal of a late try, wait in the same list and hold back
no other change. The health check `land-asks` warns while a lander does not
answer, with the time since when and that of the next try.

A refusal marked `"value": {"again": true}` is a fault of the lander, such as
a write that failed, and says nothing of the change (#3407). Nobody is told.
The ask waits in that list and holds back no other change. No event tries it
again before its time. The lander did not
take it and keeps its answer to the id, so the next try has a new one: the
first id with `-try-N`. An earlier copy can still reach the lander, so the row
knows every try, by the one entry of the first id. A drop
meanwhile still holds, since the lander keeps that too (#3384). From the
second such answer in a row to one step `land-asks` warns.

If `doc.lander.queue.<repo>` already lists the change for this task, adopt
that request in the step's first save, before anything is sent: a drop can
empty the queue before a replay reads it. Its newest status counts, whatever
other asks for the head have said since. An entry for another task is a conflict and goes to the
controller. An ask that the lander took and no longer lists waits for the
event that says why, since a drop leaves the queue before its event is out.
A status, a refusal or a drop counts only if it names the step's request or
its entry. Once the entry is known only its request counts, so late events of
an ended ask say nothing of the entry that replaced it, and its failed gate
goes back to nobody. A listed entry is never renewed: a drop could come
first, and the renewal would undo it.

Read the queue before anything rests on the step (#3314). The step moves to
an entry that somebody else made since. The lander keeps the first request of
an entry, and its reply to a later one names that request. The step takes it
up in the save of the reply, so a late answer to an entry that has gone ends
nothing, also while the queue's document is owed (#3389). A reply that names
no request is of an older lander: then the queue tells, and if it lists
nothing, a newer answer that ended an ask for this head ends the step. The
queue corrects that if it lists our own request later. An entry that an
answer has ended is not taken up again from an old view of the queue. An
answer that came before any step, such as before the signoff, counts when the
step starts. The queue is read without a step too, so a failed gate of an
entry that another has replaced sends nobody back.

Keep the newest status of each ask from before its PR's task is proved, as
what it says and not only its place. It then counts as if it came after.
A place orders the statuses of one EVT alone, and an `unskip` can give an old
one again after EVT is remade. So each status, receipt, signoff and objection
is saved with the time at which its EVT was made. A status of an earlier EVT
never replaces one of a later EVT, and evidence of an earlier EVT never answers
a later denial, whatever their places (#6079). For a row that an earlier
version saved, EVT itself tells: a place that no longer holds that same answer,
to a request that the step knows, is of an earlier EVT. A copy of a receipt or
signoff is as old as its original, also if that is of an earlier EVT.

The same holds for all that the row compares with a visit: its start, the Ready
that a request, a send-back or a landing step rests on, the first place of each
land ask, an operator's drop and an answer that ended an ask (#6119). A refusal
or a review of an earlier EVT says nothing of a visit that began in a later one.
The judge of a review knows no EVT. It gets the places as they are while all are
of one EVT, and else numbers in the same order. The start and the end of a lifetime,
the openings of its issue and pull requests, and a landing that is kept for one of
them are ordered so too (#6238). A landing from before its pull request opened
again in this lifetime is of the one before, however late it comes. An event can
still show an earlier opening, so such a landing is kept and judged again. The
record of an end, a decision on the review inputs and an assignment have a part of
their own in their ID, since a place comes again in a later EVT. An offer of room, a
refused Ready and a refused Ready build have a part that is of the EVT, so that the
same event finds them again. What an earlier version saved keeps its ID.
The issue's labels, what a bridge says of a seat, the implementor's last turn, the
designer's word on a read and each refusal of a Ready are ordered so too (#6564). A
label of a later EVT waits for a document of state from after that EVT was made.
Room is offered, and an earlier refusal of an offer counts, in that order too. An
answer that needs the history of its sender's cutoff needs that of its own EVT, of each
between that and its request's that the task had an event in, and of the request's
where the cutoff is past the request's place. History that has gone with an EVT, or
that names none, gives no credit. A row that was saved before today's EVT was made has
no place of today's.
State's documents name no EVT.
An end takes a pull request off the count that state still shows open only where
the end is of today's EVT, and the document is older or folded less far. What the
forge said of a pull
request is folded in that order too, and an event keeps its own entry where one of
a later EVT has the same place.

Keep an operator's drop as a fact of its head, even if no step knows the
entry yet or the PR's task is not proved. It counts for the task that the
record's `before` names, or for the PR's task if that is missing. It ends
with a new head, or with a push that returns to this one. Until then no
request goes out. A step without an entry ends there, with its decision once
the join requirements hold. An entry made after the drop is the
operator's own: the step stands in it, but asks nothing when it ends. That
includes a step which the drop had already ended (#3384). If the entry is of
the step's own request, that went out before the drop was known.
Only an operator can take it out, so one `escalate` asks for that.

A landing attempt that an operator set aside (`set-aside`, #4324) counts by what
became of it. One that landed is no drop: `evt.lander.landed` ends the task. One
set aside as `missed` counts as a drop of its ask, since the lander then refuses
the coordinator's asks for that head. So does one that had missed before, unless
its ask had left the queue by itself. That is so if a refusal of it is on record,
and then the refusal counts, or if it was dropped before. It is also so if the
ask is from before the head was left and pushed again, and no status has named
it since: an ask for another head replaced it. A refused set-aside and one of an
override's own attempt say nothing of an ask.

Ask the lander before reviewing again when only `main` moved, or when a
merge may carry the earlier head's receipt and the policy stage allows it
(#2409). Contradictory answers at the earlier head carry nothing. If the
lander then names the review as missing, evidence through that place carries
no more and slice 3 requests the review. A missing receipt alone never
authorizes repeating a cleared order. Only the newest status of the entry
counts, in whatever order they come, and one that did not come to judge the
review says nothing of it. If the lander misses a review that holds here on
older evidence, one `escalate` says so, since the two then read different
settings. If it misses only a signoff that holds here, and no architect's
objection is known, ask for a fresh one once: the earlier no longer counts for this step. If the lander misses that
too, one `escalate` says so. An owner's word reaches the lander alone, so
nothing is said of that. A family that the lander names as a
writer reviews no more at this head, unless the stage lets it. A broken chain of turns goes to the
controller, whether or not the review and the signoff here still hold, since
neither mends it.

| Answer | Next |
| --- | --- |
| status, or a refusal with `retry` | hold: the lander keeps the ask |
| `review` refused | a new step on newer evidence or when join stops requiring review |
| `build_not_run` | a new step when its wait is over, or at once on a newer Ready of this head, a moved `main` or the operator's word. After the last try one `escalate` (see ["Work that was not run"](not-run.md#work-that-was-not-run)) |
| failed gate, also of a red shared train | slice 4 sends it back; a new head asks again. So does one more Ready of this head after the refusal: its fault was elsewhere (#6624). That is one new step. If `main` moved first, nothing goes back and a new step gets a fresh gate |
| conflict | a new head, a moved main or removal of the merge requirement allows a fresh ask |
| `stacked`, `WAIT`, `BEHIND` | a new step when `main` moves, and on nothing else; if it names no `main`, one `escalate` |
| any other refusal | one `escalate`, then a new step on newer evidence or Ready |
| the request itself refused | one `escalate` at once, then as for any other refusal or when `main` moves |
| operator drop, or its attempt set aside and not landed | one `land-dropped` decision, then nothing more at this head |

Read typed fields only. The refusal line is shown, never judged.
The end of the task marks the step landed or closed.

A policy whose stages need current `main` cannot use an unknown one. It
waits or escalates until a lander event names `main`. A finding from a
reviewer that was not asked holds the ask and goes to the controller, unless
the policy asks for another review after it. That holds at a tier that waives
the review too, as do contradictory answers. Only a clean review of the same
head that a stage of the matched rule takes, by the lander's own test, answers
a finding at this head.

Not moved from v2: the tests of the forge poll, Git merge proof, train and
Land note text. The lander owns the proof and the queue (#2410), and the
request replaces the note.

## Following main after a landing (#6812)

Plan and rollout order

1. Contracts (#6815) publishes doc.coordinator.follow.v1 and doc.bridge.follow.v1
   below and cmd.roles.follow.v1 for bridge to invoke roles.
2. Coordinator (#6812) decides. Fold evt.lander.landed.v1 by
   merge.resulting_main (common to the train). Every 15 seconds reconcile
   open task PRs, bridge turns, builds, tests and the lander queue. Give a
   burst a minute to settle. Only the latest target can be offered. An offer
   is revocable and sends no note, asks for no build and binds no worker.
3. Bridge (#6814) watches offers on the author's host. Reserve against turn admission,
   recheck activity, train, live offer, PR and main immediately before work,
   and invoke roles without a model. Persist the result across restart. Deliver
   one conflict per PR and main to the author ahead of fresh work, naming
   paths and the offending main change. Keep the delivery id across retries.
4. Roles (#6813) owns the merge and push. Use tree's existing checkout and work lock,
   merge_main and task identity. Require the expected remote head and main,
   fast-forward the remote branch only, clean up conflicts and recover an
   uncertain push by checking ancestry. Leave turn-start merges alone.
   No tree change is needed.
5. For a head with a valid Ready, bridge must project its provenance onto a
   successful merge through the existing evt.roles.ready.v1 path without
   scheduling work. Preserve passed work. Coordinator asks lander to prove
   carry under the existing review policy. Lander (#6816) compares against main and
   refuses changed diffs so they go to review. Never infer equivalence from
   a clean merge or carry an exact-tree gate. Verify this path before rollout.
6. Only after #6811 is live and these pieces pass together, the operator
   enables hgl-compiler first. In the host file set
   `[coordinator.follow.<repo>]` with `enabled = true` and optionally
   `interval_seconds = 600`. Reload on delivery. Default off. Turning it off
   withdraws offers on the next scan. Turning it back on resumes the saved
   target without waiting for a landing. No repository is enabled here.

### Offers and progress

The proposed document keys use key-token.v1 for the repository. Times below
are Unix seconds. Register the new contracts and their readers and writers
with #6815 before deployment.

- `doc.coordinator.follow.<repo>` holds `repo`, `enabled`, a cursor
  `through` (EVT place and origin), landing count `serial`, count at last
  scan `scanned`, `landings` oldest first and `branches` keyed by PR number.
  Each landing has `main`, `members` (PR numbers), `landed` and
  `elapsed_seconds` (null while waiting). Keep the latest 256 measurements.
  Coalesced landings finish together. Time includes waiting for running work
  and the interval. A conflict or train membership does not delay this
  measurement. The queue marks only the final member under way at dispatch,
  so treat every queued PR as a possible train member. After it leaves,
  keep checking through other waits and the bridge reply, even after the
  measurement ends. Once a PR has followed, later author pushes stay current
  until the next landing.
- A branch has `issue`, `head`, `behind` (observed landings outstanding),
  `last_push` (nullable) and `reason`. Only `offer` on an enabled document
  permits an attempt for the last main. Recheck the revision before acting.
  The other reasons are `off`, `settling`, `turn`, `build`, `test`, `train`,
  `interval`, `superseded`, `current` and `conflict`. A repeated read or an unrelated
  revision gives no second attempt for the same PR, head and main.
- Bridge writes `doc.bridge.follow.<repo>.<pr>` with `issue`, input `head`,
  `main`, `conflict`, `result` (new head, input if already current, null
  for conflict) and `last_push` (last successful tool push time, null if
  none). Keep that time across subsequent checks. Retain the outcome through
  restart. The command takes repo, issue, PR, expected head, main and offer
  revision, and returns the outcome and conflict details. Bridge must check
  ancestry on recovery and deduplicate notifications even if the head moves.

The existing coordinator contract test
`a_new_head_asks_the_lander_first_only_where_a_merge_may_carry` covers the
review request after a refused carry and ignores late answers for the old head.
