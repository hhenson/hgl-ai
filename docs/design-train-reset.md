# The train's reset of an author branch (hgl-ai#860)

Status: proposed, not agreed: before the owner on hgl-ai#860. Split from hgl-ai#755
(PR #783) on 2026-12-03. `ACCESS-n` and "step n" refer to docs/design.md §11;
"catalogue" is its §11.4 table. "Forge" is the provider behind the port of §12.

## Why

After three failed resets the train asks the author's seat to move the branch from the
train-built head (`from`) back to the car's own head (`to`) with an exact lease
(`ask_author_for_reset`, `reset_asked_of`, crates/gh/src/train.rs, #782). Under #755 an
author seat in `deny` cannot push and ACCESS-14 never forces. Until this note is agreed and
live, no implementor role of a repository with a train switches to `deny` (step 10).

## Depends on

- Step 4 of #755: the claims and `it.` records (ACCESS-12). They are the authenticated
  decision history the confirmed rewind reads. Nothing here is live before them.
- ACCESS-24's grants: each bridge writes its own `op.<user>.>`; the runner's and the
  lander's users get nothing in `HGL_GH_OPS`.
- ACCESS-14's `old`, the head a bridge last pushed for a task. It arrives with the
  step-3 push. At main 6e4f6575 no crate stores one (read by search for it in
  `crates/`): the turn-end push logs its head and keeps nothing. This note adds
  `prior` beside it and nothing else.

## Decided in this revision (proposed)

1. **The approval's evidence is step 4's records, and nothing else** (r6, review 5617).
   No step-3 reader is specified. A reader before step 4 could only read the forge:
   the live gate, which answers head moved while the branch is at `from`, or the
   approval comment, which abbreviates the commit and can precede its note. Since the
   move to the forge every seat also posts through one forge account, so a comment's
   author no longer says who decided. The records are in the hub and are read by key.
   *Whose approval it is* needs one more read, because every seat user may write
   `id.>` and `it.>` (ACCESS-24): the request record of the approving invocation,
   `op.<user>.…`, which that user alone can write, must be an `approve` of that pull
   request at the full `to`, under a user the configuration accepts as a sender for
   the controller's seat, the test a note signed as the controller passes.
   Limit, stated and not closed here: seats co-hosted with the controller share its
   hub user until turns are confined (steps 11 to 13). What a forged record could
   gain is bounded: both commits come from the train's signed request and its record,
   so it could only let the rewind the train asked for go ahead.
2. **A pull request approved before step 4 is settled before the switch, not after.**
   While its branch is at `from` it cannot be approved again: an approval is refused
   at a head that is not the pull request's. So the switch of an implementor role to
   `deny` on a repository with a train (step 10) also waits until every car of that
   train has a `done` approval claim at its own head. `doctor` checks it and names the
   cars that have none; each lands, leaves, or is approved again while its branch is
   at its own head. After the switch a missing record is a fault: the reason is
   `no-decision-history`, the controller is told once, and the way out is to turn that
   role back to `observe`, where the agent makes the reset as today.
3. **No release for a branch outside the repository.** The state cannot be reached. A
   train builds a head only on "an open same-repository branch" (`merge_car`), and
   `ask_author_for_reset` asks no seat for a pull request whose head is outside the
   repository (crates/gh/src/train.rs). A pull request's head repository does not
   change after it is opened. The earlier draft's `gh train release`, its catalogue
   row and its cases are removed. The bridge still refuses such a request,
   `foreign-branch`, and the controller is told once; nothing is automated for it.

## Catalogue rows this adds

| Operation | Command | Seat | Run by |
| --- | --- | --- | --- |
| Reset the task branch to the task's own head after the train's failed reset, by exact lease (ACCESS-14) | (the train's reset request) | — | the author seat's bridge |
| Confirm a reset to an approved head the author seat's bridge did not push (ACCESS-14) | (the `reset-confirm` note, on the signed refusal) | — | the controller's bridge |

## The protocol

**One rewind, bound to the train.** After three failed resets the train asks
the author's seat to move the branch from the train-built head back to the
car's own head with an exact lease, and waits for the read-back
(`ask_author_for_reset`, `reset_asked_of`, crates/gh/src/train.rs, #782). An
author in `deny` cannot push, and ACCESS-14's push table refuses a rewind. So the
author seat's bridge performs it, with no agent and no new Ready, on the
train's request note, and only when every one of these holds:
- the note is signed by the acting train's key and its id is the train's
  reset request id for this seat;
- the train's record for the repository names a pending reset of this pull
  request from `from` to `to`, for this seat. The train writes that seat
  into the record as its intent *before* it publishes the note, and marks
  it asked after; today it publishes first and records `reset_asked_of`
  after, and a quick recipient would refuse the only request the retained
  note lets the train send. A train restarted between the two writes finds
  the intent and publishes under the same request id. The bridge takes
  either mark;
- where the record names the pending reset and no seat yet (a train of the
  earlier order), the bridge does not refuse: it keeps the request in its
  task record and reads the train's record again each minute. Time alone
  never ends the wait: a train that stopped after publishing may resume
  much later, find its retained note, publish nothing more, record the seat
  and wait for the read-back, and a request refused meanwhile would leave
  the branch at `from` for good. The deferred request ends in one of two
  ways only, decided by the record as the bridge reads it and by nothing
  else; the bridge does not look at the branch to choose between them:
  - *confirmed*: the record read names this seat, `from` and `to`. The
    bridge goes on, whenever that is, to the lease, which alone answers
    for the branch: one that moved is `refused` (below), whether it moved
    before that read or after it;
  - *invalidated*: the record read names another seat, holds no pending
    reset, or differs in `from` or `to`. The request is dropped with no
    push and the result is `invalidated`.

  So a branch at a third head ends by whichever the bridge reads. A train
  that ran first has cleared its pending reset (crates/gh/src/train.rs):
  `invalidated`, no push. A train that marked the seat while the branch
  was at `from` and has not run since still names the reset: confirmed,
  then `refused` by the lease. Either way the third head stands and one
  result is recorded.

  After 10 min still deferred the controller gets one alert naming the pull
  request; the request stays deferred;
- `to` is the head this bridge last pushed for the task, and an ancestor of
  `from`;
- the pull request is open, not a draft, on a branch of the same repository.

It pushes `to` with `--force-with-lease=refs/heads/<branch>:<from>`, the exact
lease the train names, and reads the branch back.

| Remote branch | Result |
| --- | --- |
| at `from` | moved to `to`; read back at `to`: `done`, and the train's next pass recovers |
| at `to` already | `done`, nothing pushed |
| anything else | `refused` by the lease, reason `moved`, with the remote commit; nothing is rewritten |

**The result is delivered, not looked up.** One record is the authority
for an attempt at a request: the author seat's bridge's own
`op.<user>.reset.<request id>.<attempt>` in `HGL_GH_OPS` (ACCESS-24: its
own write, and the console's read). The attempt is `first`, on the
train's request, or `confirmed`, on the controller's (below). The task
record holds a copy and decides nothing, and nothing is recovered from
it.

The bridge finds its attempts through one named key of its own,
`op.<user>.resets`: for each attempt not yet finished, its request id and
attempt with everything `deferred` holds. Every change of that key is a
write at the revision just read, read again and applied again when the
revision has moved, so an entry added while another is taken off is
never lost. The order is: add the entry, write `deferred`, and only then
acknowledge the note that asked; the entry is taken off last, when the
restart table says. The entry carries the request whole, so nothing
waits on a note being delivered again, and the 14 days `HGL_NOTES` keeps
a note bound nothing here. The record moves by revision through:

| State | Written | Holds |
| --- | --- | --- |
| `deferred` | when the request is taken up | the request id, repository, pull request, seat, `from`, `to` |
| `pushing` | after the confirming read, before the push | the same |
| `done`, `refused` or `invalidated`, with `note` | at the end, in one write | the same, and the outcome, its reason, the remote commit read where one was, and `note`: `owed` for `refused` and `invalidated`, `none` for `done` |
| the same, `note: sent` | after the publish | |

The terminal write is the one write that records both the outcome and the
owed note. Nothing else records either: the task record's copy and the
note follow from it. Reasons: for `refused`, `moved` (the lease, with the
remote commit), `not-last-pushed` (with the head this bridge last pushed),
`not-open`, `draft`, `foreign-branch`; for `invalidated`, `no-pending`,
`other-seat`, `commits-differ`.

**Restart.** With no new input the bridge reads `op.<user>.resets` by
name, then each listed record, and the train's record only where the
table says:

| Found | The bridge |
| --- | --- |
| terminal, `note: owed` | copies it to the task record, publishes the note, writes `note: sent`, takes the entry off the list. It reads neither the branch nor the train's record again, so an outcome once written is never judged a second time, whatever the train has cleared since |
| terminal, `note: sent` or `none` | takes the entry off the list; nothing more, but for a `confirmed` `done` (below) |
| `pushing` | reads the branch. At `to`: `done`. Otherwise it judges as at the first time and in the same order: the train's record (not confirmed: `invalidated` with the remote commit read), then every condition of the list above, read again now: the pull request open, not a draft, on a branch of the same repository, and `to` this bridge's last pushed head and an ancestor of `from`. One that fails is `refused` with its reason and nothing is pushed. Only with all of them does it push by the lease again |
| `deferred` | goes on deferring |
| an entry with no record | writes `deferred` from the entry, whatever became of the note |

Before an entry of a `confirmed` attempt that ended `done` is taken off,
the bridge sets the head it last pushed (below).

No push, first or repeated, is made on a check older than the write of
`pushing` that precedes it.

A stop after the lease refused and before the terminal write leaves
`pushing` and nothing pushed: the restart judges again from the branch and
the record and may end `invalidated` where the lost attempt would have
written `refused`. No outcome had been recorded, the third head stands
either way, and one note is sent. A stop after a push that moved the
branch leaves `pushing` with the branch at `to`: `done`, though the train
has recovered and cleared its record meanwhile.

**The note.** It is built from the terminal `op.` record alone, so a
restart sends the same payload, and it is signed with the bridge's key
over all of it as every note is. Kind `note` to the controller, send id
derived from the request id, the attempt and the outcome, with as fields:
the request id, the attempt, repository, pull request, seat, `from`,
`to`, the outcome, the reason, and the remote commit (for `moved`, and
for `invalidated` where the branch was read) or the bridge's last pushed
head (for `not-last-pushed`). So a `first` attempt refused for
`not-last-pushed` and its `confirmed` attempt refused for another reason
are two notes with two ids, and neither hides the other, on the bus or
at the controller's bridge. A stop between the publish and `note: sent`
publishes again under the same id. Within the bus's 24 h window (PROTO-9)
the repeat is dropped. A bridge restarted later than that delivers it a
second time, and the design does not claim otherwise: the controller's
bridge keeps its own record per request id, attempt and outcome (below)
and finishes each once, however often the note arrives.

The request's own fields are those stored at `deferred`. From this
protocol's first slice the train's request note carries the two commits as
fields; #755's step 3 does not change the note. A note of the
earlier order has them in its text only (`ask_author_for_reset`), so
there the bridge takes them from the pending reset it read when it
deferred, and takes the request up only if the id it computes from them
and its own seat (`reset_request_id`) is the note's id.

**A refusal with the branch still at `from`.** `moved` leaves a third
head, and `not-open` and `draft` a pull request the train does not count
as open: its own next pass clears the pending reset in each
(crates/gh/src/train.rs). One reason leaves an open pull request at
`from` and a train that, having asked a seat, waits for a read-back that
will not come: `not-last-pushed`. The controller's bridge resolves it on
admitting the signed refusal, with no agent. `foreign-branch` would leave
the same wait, and cannot arise from a train's request (decision 3): the
controller's bridge records it with action `none` and tells the
controller once.

*The controller's record.* What the controller's bridge owes for a
refusal is in its own
`op.<user>.reset-act.<request id>.<attempt>.<outcome>`, a key no author
record shares, so a controller and an author seat under one host's seat
user never read or write each other's. It is found through its own named
list `op.<user>.reset-acts`, kept by the rules of `op.<user>.resets`:
entry with the note's fields first, then the record, then the
acknowledgement of the note. The record is written `owed` with the
action (`confirm` or `none`) before anything is done, and `completed`
after the effect is confirmed: the `reset-confirm` published. A restart,
and a repeat of the note, that finds `owed` does the action again, which
it bears: the `reset-confirm` goes out under the same send id and the
author's bridge takes it once whatever its age. One that finds
`completed` does nothing. Only `completed` takes the entry off the
list.

*`not-last-pushed`: the controller's second word.* The train's word alone
moves the branch only to a head this seat pushed. For any other `to` the
controller's bridge, under the landing lock, checks that the train's
pending operation is that reset (pull request, `from`, `to`, the refusing
seat, the request id computed from them, the note under that seat's key),
that the pull request is open, not a draft, on a branch of the same
repository and at `from`, and that `to` is the car's own head and is
approved now. Approved now is read, not remembered, and a marker alone
is never enough, since one survives an approval that was not finished
or was overtaken (ACCESS-12): the approval is the controller's, names
that pull request and exactly `to`, and no sendback or blocked decision
for the pull request is later than it. The only evidence taken is #755's
step-4 decision records: the approval's claim ended `done`, not
`superseded`, `indeterminate` or unfinished, for that pull request and
the full `to`; the pull request's `it.` naming that approval as its
latest decision; and the approving invocation's own `op.<user>` request
record, an `approve` of that pull request at `to` under a user accepted
as a sender for the controller's seat (decision 1).
The live gate is not evidence (r6, review 5617): with the branch at
`from` it answers head moved before it looks at approval, its approved
flag records receipt eligibility, and the approval comment abbreviates
the commit and can precede its note. Nor is any comment on the forge,
whatever commit it names: every seat posts through one forge account.
Where the records do not exist the reason is `no-decision-history`,
nothing is sent and the controller is told once. Decision 2 keeps that
from arising in a train that was switched as step 10 requires, and names
the way out where it does. With the evidence found, the controller's
bridge sends the seat one `reset-confirm` under its own
key: kind `note`, a reserved first line (ACCESS-11) and as fields the
request id, `from` and `to`, under a send id from the request id. With
any check failing it sends nothing, its record ends `completed` with
action `none` and the failed check, and it tells the controller once.

The author seat's bridge takes a `reset-confirm` only for a request its
own record ended `refused`, `not-last-pushed`, with the same `from` and
`to`. It then makes the same rewind under the same list of conditions,
the controller's signature standing in for the last-pushed one, and the
same lease. Its states, restart and note are those above, in the
`confirmed` record of that request, entered in `op.<user>.resets` before
it is written; a `reset-confirm` that finds that record or its entry
does nothing, so a repeat at any age makes no second push. The train's
next pass reads the branch at `to` and recovers as after any reset.

The head the bridge last pushed must follow the branch, or its next
ordinary push would expect the old one and be refused. The `pushing`
write of a `confirmed` attempt stores the head last pushed at that
moment, `prior`. After `done`, and at every restart that finds that
record `done` with its entry still listed, the bridge sets the head it
last pushed to `to` when it is still `prior`, and leaves it when it is
already `to` or a later head. Only then is the entry taken off. A stop
anywhere between the read-back and that removal is finished by the next
restart. The branch holds the car's own
history and nothing of a car ahead, so the car stays in the train and no
new Ready, and no admission, is needed. A lease that refuses is `moved`,
and the train's pass clears.

The producer reads no result and has no key to find. `done` it learns
from its own read of the branch, as today. After `invalidated`, or a
refusal for `moved`, `not-open` or `draft`, its own next pass settles
the pending reset as today: a third head, a pull request no longer open
or its own change of target has cleared it or will. After
`not-last-pushed` the confirmed rewind is read back like any other. A
train restarted after clearing its pending reset holds nothing that
waits on the bridge. There is no result key in `HGL_GH_OPS`
for a train to read, so no grant for one and no claim that such a key
cannot be rewritten: a KV create is a conditional write on the subject an
update uses, and a subject grant cannot require the condition
(crates/install/src/users/accounts.rs).

No other forced push exists. The train's note then tells the seat what the bridge did, not
a command to run.

## Acceptance

Scripted time and a scripted forge unless marked live (NATS JetStream).

- The train's reset in `deny`, before any implementor role switches: with the train's record naming a pending reset asked of this seat and the branch at `from`, the bridge moves it to `to` by the exact lease, reads it back at `to`, and the train's next pass recovers with no Ready sent.
- With the head moved to a third commit the lease refuses, nothing is rewritten and the controller is told.
- Both orders of the train's two writes: with the intent written first the note is admitted on arrival.
- A train restarted between intent and note publishes once under the same id and the reset is made once.
- From a train of the earlier order the note arrives before any seat is named, the bridge defers it, and goes on when the record names this seat, or drops it when the record names another seat or the reset is gone.
- A train of the earlier order that stops after publishing and resumes at minute 11: the bridge alerted once at 10 min and still holds the request, the train finds its retained note, publishes nothing, records the seat, and the bridge's next read confirms and makes the reset, read back at `to`, result `done`, and no note is owed.
- Three orderings of a move to a third head, each with a counter on the scripted push and on the notes the controller receives: (a) seen by that train on its minute-11 resume before it records any seat: the train clears its pending reset, the bridge's next read finds none and ends `invalidated`, zero pushes, the branch left at the third head, one `invalidated` note.
- (b) the train marks the seat with the branch at `from`, the branch then moves, and the bridge reads the record before the train runs again: the record still names the reset, the bridge confirms, the lease refuses, nothing is rewritten, the result is `refused` with `from`, `to` and the remote commit, one `refused` note, and the train's next pass clears its pending reset with no second note.
- (c) the move after the bridge confirmed and before its push: as (b).
- The gap after cancellation, for a record of the earlier order that never held a seat: the train clears its pending reset, the bridge writes `invalidated` with the note owed and is stopped before publishing, and both are restarted: the bridge publishes once under the same id with the request id, pull request, `from` and `to` stored at deferral, the id recomputed from them and this seat matching the note's, and a note whose id does not match never taken up, the restarted train reads no result and waits on nothing, and a second restart of the bridge publishes nothing.
- The two stores, by a stop after each write of the `op.` record: stopped in `pushing` after the lease refused, the train then clears its pending reset: the restart reads the branch at the third head and no pending reset and ends `invalidated` with that remote commit, one note, zero pushes.
- Stopped in `pushing` after a push that moved the branch, the train recovers and clears its record: `done`, no note, no second push.
- Stopped after the terminal write of `refused` and before the task record's copy and the publish, the train then clears its pending reset: the restart copies `refused`, publishes it and writes `note: sent`, reads neither the branch nor the train's record, and never reports `invalidated`.
- Stopped after the publish and before `note: sent`: the second publish is dropped by its id.
- No new input: the train's pending reset cleared, the request note acknowledged and the task record removed, with the `op.` record terminal and its note owed: the restarted bridge finds the id in `op.<user>.resets`, publishes the note once and takes the id off.
- Stopped after adding the entry and before `deferred`, the request note then expired from `HGL_NOTES` after 15 days of scripted time: the restart writes `deferred` from the entry and the request goes on.
- Two attempts of one bridge, one finishing while the other is taken up, live for the revision: the removal and the addition both read revision n, one write fails, is read again and applied, and the list holds exactly the new entry.
- With the check removed the new entry is lost, which fails the case.
- Stopped after `deferred` and before the acknowledgement: the redelivered note finds the record and writes nothing.
- The retry from `pushing`, branch still at `from` and the train's record still naming the reset: with the pull request turned draft while the bridge was down, `refused`, `draft`, zero pushes by the counter.
- The same for a pull request closed, for its head moved outside the repository, and for a last pushed head that is no longer `to`.
- With every condition still true, one push.
- A bridge stopped between the publish and `note: sent` and restarted after 25 h of scripted time: the note is delivered a second time, and the controller's bridge, finding its own record for that request id, attempt and outcome `completed`, sends no second `reset-confirm`.
- The payload the controller receives after such a restart, checked field by field under the bridge's signature: for `refused` by the lease the request id, repository, pull request, seat, `from`, `to`, outcome `refused`, reason `moved` and the third commit.
- For `refused` before any push reason `not-last-pushed` and the bridge's last pushed head.
- For `invalidated` reason `no-pending`, `other-seat` or `commits-differ`, and the remote commit where the branch was read.
- A note with one field altered fails its signature.
- The blocked reset, `not-last-pushed`: the train's record names the reset asked of this seat, the branch is at `from` and `to` is not the bridge's last pushed head: `refused`, `not-last-pushed`, no push.
- The controller's bridge admits the note, finds the controller's approval at `to` and sends one `reset-confirm`.
- The author's bridge moves the branch from `from` to `to` by the lease and reads it back, `done` in the `confirmed` record.
- The train's next pass reads `to` and recovers, the car still in the train, with no Ready sent.
- With a car ahead still unlanded, the branch at `to` holds none of its commits and production Ready admission of the pull request at `to` passes its ancestry check, the guard unchanged.
- Without the `reset-confirm` the train's pass at unchanged `from` waits on the seat, which fails the case.
- No approval at `to`, a `to` that is not the car's own head, a refusal under another seat's key, a request id that does not match the pending reset, and a branch at a third head: no `reset-confirm`, one note to the controller.
- A `reset-confirm` under a key that is not the controller's, one for a request the bridge did not end `not-last-pushed`, and one with other commits: refused before any push.
- A `reset-confirm` delivered twice, the second after 25 h: one push.
- The bridge stopped in `pushing` of the `confirmed` record with the pull request then made a draft: `refused`, `draft`, zero further pushes.
- The branch moved before the confirmed push: `moved`, nothing rewritten.
- `foreign-branch`, by a scripted forge that answers a head outside the repository for a request already admitted: `refused`, `foreign-branch`, no push; the controller's record is `completed` with action `none`, no `reset-confirm` is sent and the controller is told once.
- The state is not reachable from a train: a pull request whose head is outside the repository gets no train-built head (`merge_car` refuses it) and no seat is asked for its reset (`ask_author_for_reset`), so no request note exists for it.
- A `moved`, `draft` or `not-open` refusal and an `invalidated` note send no `reset-confirm`, and the train's own pass clears each.
- The two attempts: `first` refused `not-last-pushed`, confirmed, and the `confirmed` attempt then refused `draft` because the pull request was made a draft meanwhile: the second note has its own send id and is delivered within 24 h of the first and after 25 h alike, the controller's bridge holds two records, and the second ends `completed` with action `none`.
- With the attempt left out of the id the second note is suppressed and the controller is never told of the second refusal, which fails the case.
- The controller's action, stopped on each side of its effect: after `owed` and before the `reset-confirm` is published, the restart finds the entry and publishes it.
- After the publish and before `completed`, the restart publishes under the same id and the author's bridge pushes once.
- A repeat of the refusal note arriving while the record is `owed` does the action, and while `completed` does nothing.
- The co-hosted layout, live: the controller's bridge and the author seat's bridge under one host's seat user: the author's `first` record still reads `refused`, `not-last-pushed` after the controller's bridge has handled the note, the `reset-confirm` is taken up, and neither bridge's list names the other's record.
- The approval: a marker at `to` left by an approval stopped before its label, one whose claim ended `superseded` by a later sendback, and an approval at another head: no `reset-confirm` in each, the record `completed` with action `none`, one note to the controller.
- An approval comment by an author outside `note_authors` does not.
- The head last pushed: stopped after the read-back and the `done` write and before it is set: the restart sets it to `to`, takes the entry off, and a later ordinary push from a tree that descends from `to` is accepted unforced.
- Stopped after it is set and before the entry is taken off: the restart leaves it and takes the entry off.
- With an ordinary push already made from `to`, the restart leaves the later head.
- Live, for the grants: the bridge writes its result under its own user alone, the console reads it, and the runner's and the lander's users have no read or write in `HGL_GH_OPS`.
- Before any push: a request whose `to` is not the bridge's last pushed head is `refused`, `not-last-pushed`.
- One the train's record does not name is `invalidated`.
- One signed by a seat's key is never taken up and leaves no `op.` record.
- Review 5617, the approval's evidence: `from` is the merge of `to` and an unlanded
  predecessor, and the live gate answers head moved: with a `done` approval claim for the
  pull request at the full `to` and `it.` naming it latest, one `reset-confirm` is sent.
- The same with no claim (the approval was made before step 4): none is sent, the record
  is `completed` with action `none` and `no-decision-history`, and the controller is told
  once.
- An approval comment that carries only the abbreviated commit, with no claim: not
  evidence, none is sent.
- An approval comment that names the full `to`, posted through the forge account every
  seat shares, with no claim: not evidence, none is sent.
- A claim for another pull request at the same commit, and a claim for this pull request
  at a commit of which `to` is a prefix: none is sent.
- A later sendback or blocked decision in `it.`: none is sent.
- A `done` claim and `it.` for that pull request and `to` whose invocation has no `op.`
  request record, one whose record is under a user not accepted as a sender for the
  controller's seat, and one whose record is not an `approve`: none is sent in each.
- Before step 4 on a host: none is sent for any request, and `doctor` refuses `deny` to
  the implementor role, so the request never arises there.
- The switch (decision 2): a train with one car whose approval has no claim: `doctor`
  reports an error naming the car and the bridge starts no turn for that role in `deny`.
  With the car approved again at its own head, or landed, or out of the train, `doctor`
  passes.
- After the switch, with the claim then removed from the store: `no-decision-history`,
  one note to the controller; with the role turned back to `observe` the agent's reset
  moves the branch to `to` and the train's next pass recovers.
