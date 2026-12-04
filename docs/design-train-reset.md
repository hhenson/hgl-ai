# The train's reset of an author branch (hgl-ai#860)

Status: agreed by the owner as proposed at 4469ef4c, quoted on hgl-ai#860: HPH,
2026-12-04: "accept a: Agree as proposed." (thread `q-a27f9b7a`). Not live. Text
marked *after agreement* answers r6's three findings on that head, its two on
d06f3712 and its two on c7c65591, and was not before the owner; it narrows the three
decisions and reverses none. Split from hgl-ai#755 (PR #783) on 2026-12-03. `ACCESS-n`
and "step n" refer to docs/design.md §11; "catalogue" is its §11.4 table. "Forge" is
the provider behind the port of §12.

## Why

After three failed resets the train asks the author's seat to move the branch from the
train-built head (`from`) back to the car's own head (`to`) with an exact lease
(`ask_author_for_reset`, `reset_asked_of`, crates/gh/src/train.rs, #782). Under #755 an
author seat in `deny` cannot push and ACCESS-14 never forces. Until this note is live,
no implementor role of a repository with a train switches to `deny` (step 10).

## Depends on

- Step 4 of #755: the result record (ACCESS-11) and the claims and `it.` records
  (ACCESS-12), as the controller's `approve` and `sendback` write them, in its process
  or from step 7 in its bridge. With the decision record this note adds (below) they
  are the decision history the confirmed rewind reads. Nothing here is live before
  them.
- ACCESS-24's grants: each bridge writes its own `op.<user>.>`; the runner's and the
  lander's users get nothing in `HGL_GH_OPS`.
- ACCESS-14's `old`, the head a bridge last pushed for a task. It arrives with the
  step-3 push. At main 6e4f6575 no crate stores one (read by search for it in
  `crates/`): the turn-end push logs its head and keeps nothing. This note adds
  `prior` beside it and nothing else.

## Decided (agreed, HPH 2026-12-04)

1. **The approval's evidence is step 4's records, and nothing else** (r6, review 5617).
   No step-3 reader is specified. A reader before step 4 could only read the forge:
   the live gate, which answers head moved while the branch is at `from`, or the
   approval comment, which abbreviates the commit and can precede its note. Since the
   move to the forge every seat also posts through one forge account, so a comment's
   author no longer says who decided. The records are in the hub and are read by key.
   *Whose approval it is* needs one more read, because every seat user may write
   `id.>` and `it.>` (ACCESS-24): the record of the approving invocation,
   `op.<user>.…`, which that user alone can write, must be an `approve` of that pull
   request at the full `to`, under a user the configuration accepts as a sender for
   the controller's seat, the test a note signed as the controller passes.
   *After agreement* (r6's first finding on 4469ef4c): the same holds for *whether it
   finished* and *whether it is still the last decision*. Only records that user
   alone writes permit a confirmation: that invocation's record with result `done`,
   and the controller's decision record for the pull request, which this note adds
   (below) and which orders the approval against every later sendback and Blocked.
   The claim and `it.` can only refuse.
   Limit, stated and not closed here: seats co-hosted with the controller share its
   hub user until turns are confined (steps 11 to 13) and can write both records. No
   other seat's user can. What a forged record could gain is bounded: both commits
   come from the train's signed request and its record, so it could only let the
   rewind the train asked for go ahead.
2. **A pull request approved before step 4 is settled before the switch, not after.**
   While its branch is at `from` it cannot be approved again: an approval is refused
   at a head that is not the pull request's. So the switch of an implementor role to
   `deny` on a repository with a train (step 10) also waits until every car of that
   train has its approval's evidence at its own head. *After agreement* (r6's second
   finding): the evidence is all of what the controller's bridge would read for that
   car, not the claim alone. `doctor` makes that read and names each car that would
   end `no-decision-history` or `not-approved`, with the record it lacks; each lands,
   leaves, or is approved again while its branch is at its own head. A car whose last
   decision is a sendback or a Blocked has its history and is not named. After the
   switch missing evidence is a fault: the reason is `no-decision-history`, the
   controller is told once, and the way out is to turn that role back to `observe`,
   where the agent makes the reset as today. *After agreement* (r6's third finding):
   the author seat's bridge keeps the request and hands it to the agent ("The
   handoff", below); nothing else would bring it one.
3. **No release for a branch outside the repository.** The state cannot be reached. A
   train builds a head only on "an open same-repository branch" (`merge_car`), and
   `ask_author_for_reset` asks no seat for a pull request whose head is outside the
   repository (crates/gh/src/train.rs). A pull request's head repository does not
   change after it is opened. The earlier draft's `gh train release`, its catalogue
   row and its cases are removed. The bridge still refuses such a request,
   `foreign-branch`, and the controller is told once; nothing is automated for it.

## What this adds to #755's operations

*After agreement.* One record, one field and no grant. The record is
`op.<user>.dec.<repo>.<n>`, under the hub user of the bridge that serves the
controller's seat, which that user alone writes (ACCESS-24). It holds the decisions
that bridge took on the pull request, in the order it took them: for each the kind
(`approve`, `sendback`, `blocked`), the full head, the invocation id (for a Blocked,
its note's id) and the time. The last entry is the last decision.

A write adds one entry at the end, and only where the record holds no entry with that
id. An entry is never written a second time, moved or taken out (r6, on d06f3712): a
decision once entered keeps its place, whatever was entered after it. The record
grows by one entry a decision and is not trimmed while the pull request is open.

**The invariant** (r6, on c7c65591). An approval is never entered after a decision
its request did not read. A sendback and a Blocked can only refuse, so either may be
entered late. The field is `seen`: the bridge that takes an `approve` request up reads
the record's revision, or that there is no record, and stores it in the request's
`op.<user>.<id>` (ACCESS-12) before any other write of the operation.

| Decision | Entered |
| --- | --- |
| `approve` | once its claim is held and before its registration in `it.` (ACCESS-12), in the record `seen` was read from, by a write at `seen` exactly: a create where there was no record |
| `sendback` | after its rule's check (ACCESS-13) and before its registration in `it.`, at the revision just read, read and written again where the revision has moved |
| Blocked | when the controller's bridge admits the signed `blocked` note for that pull request's task, before it acknowledges the note, written as a sendback's is. A note delivered again finds its entry and adds none |

Whoever goes on with an `approve` or a `sendback`, its holder or a successor, first
looks for its entry in the whole record. With none, nothing is registered in `it.` and
no forge step is made. So the entry is the first write that takes the decision, and no
stop leaves a registration without one. An operation its rule refuses enters nothing.
An entry says a decision was taken; its invocation's result says whether it finished.

*An approval the record moved under.* The record is not at `seen` and holds no entry
of the approval: a decision was entered after the request's read. The approval's place
against it cannot be proved, so it gets none. Nothing is entered, registered in `it.`
or posted. The claim's holder ends it `superseded` (ACCESS-12), the result is
`refused` with `decision-moved`, and the controller is told once. This holds however
long the stop before the entry lasted. A successor going on with a stored request
writes at that request's `seen`, never at a revision it read itself; under another hub
user it cannot write that record and ends the approval the same way. A second command
that takes the claim over is its own request (ACCESS-11), with its own `seen` and its
own id in the entry. A sendback with no entry is entered by whoever goes on with it,
under its own user.

An entry found is left where it is, last or not. So an approval stopped after its
entry and resumed after a Blocked was admitted adds nothing. It goes on to its
registration, its forge steps and its result as ACCESS-12 has them, since a Blocked
sets no field, and its `done` permits nothing: the last entry is the Blocked.

Limit, stated and not closed here: the order is the bridge's. A Blocked admitted
before `seen` was read is before the approval, whether or not the controller's turn
had read its note. The record does not hold what a turn read.

This is the record that orders an approval, a sendback and a Blocked of one pull
request: by the order in which the controller's bridge took them, with no sequence
from `it.`. `it.` orders only what sets the draft state, and a Blocked is a comment
and a label and sets none (ACCESS-12, ACCESS-13).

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
| terminal, `note: owed` | copies it to the task record, publishes the note, writes `note: sent`, takes the entry off the list, but for a `first` `refused`, `not-last-pushed`, whose entry stays (the handoff, below). It reads neither the branch nor the train's record again, so an outcome once written is never judged a second time, whatever the train has cleared since |
| terminal, `note: sent` or `none` | takes the entry off the list; nothing more, but for a `confirmed` `done` and for a `first` `refused`, `not-last-pushed` (both below) |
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
or was overtaken (ACCESS-12): the approval is the controller's, is
finished, names that pull request and exactly `to`, and no sendback or
Blocked for the pull request is later than it.

*What permits* (*after agreement*). Two records under one hub user
accepted as a sender for the controller's seat (decision 1), which that
user alone writes:
- the decision record `op.<user>.dec.<repo>.<n>`, whose last entry is an
  `approve` at the full `to`;
- that entry's invocation, `op.<user>.<id>`: an `approve` of that pull
  request at the full `to` with result `done`. `refused`, `failed`,
  `indeterminate` and a record with no result yet do not permit
  (ACCESS-11).

Where two accepted users each hold a decision record for the pull
request, both must end with that approval: nothing orders one user's
record against another's. An approval that a bridge under another user finished
has no `done` in its own invocation's record and does not permit.

*What refuses.* Any seat's user may write these, so each can stop a
confirmation and none can cause one:
- the approval's claim (`id.`, ACCESS-12) is absent, or is not `done`:
  `superseded`, `indeterminate` or unfinished;
- the draft state in the pull request's `it.` is wanted by another
  operation than that approval;
- the forge shows a Blocked that the approval does not follow (r6, on
  d06f3712 and c7c65591). The approval's own comment is the one whose id
  its invocation record holds (ACCESS-11). The forge gives a comment's
  creation time in whole seconds, so the test is by second, with times
  compared as instants. The pull request's note comments (`note_line`,
  by `note_authors`, crates/gh/src/bot.rs) are read from the last
  comment created before that comment's second, or from the pull
  request's first comment, to the end. A Blocked among them created in
  that second or after it refuses, listed before the approval's comment
  or after it, and whatever was posted since. Within one second neither
  the listing nor a comment's id is taken for order. The latest note
  comment is not the test: `note_state` gives the last of any kind, and
  a Ready posted after a Blocked would hide it and approves nothing.
  Only that approval's comment, named by the controller's record with
  result `done`, ends the effect of a Blocked, and only of one created
  in an earlier second; an `Approved` comment with no such record ends
  none. The read refuses where it does not find that comment, where it
  reaches neither a comment created before that second nor the first
  comment, and where it is not whole from there on (a long pull request
  is read from both ends, `comment_gap`, crates/gh/src/table.rs): an
  unread run could hold a Blocked of that second. It refuses too where
  the comments read are not in order of creation, which that reach
  relies on. A Blocked is posted before its note, and this covers it
  until the controller's bridge admits the note; from then the record
  does.

The two orders can differ for one pair: a Blocked posted in a second
before the approval's comment, whose note the controller's bridge admits
after that approval was entered. On the forge the approval follows it, as it follows
any Blocked it answers; in the record the Blocked is last from its
admission, and from then the confirmation is refused. Each order only
adds a refusal to the other's.

The live gate is not evidence (r6, review 5617): with the branch at
`from` it answers head moved before it looks at approval, its approved
flag records receipt eligibility, and the approval comment abbreviates
the commit and can precede its note. Nor is any comment on the forge
evidence of an approval, whatever commit it names: every seat posts
through one forge account.

The failed check is one of three reasons, with the record read in its
one line:
- `no-decision-history`: a record that should exist does not. No
  accepted user holds a decision record for the pull request, or the last
  entry is that approval and its invocation record or its claim is
  absent;
- `superseded`: the last entry is a sendback or a Blocked, `it.` names a
  later operation, or the forge shows a Blocked created in the second of
  the approval's comment or after it;
- `not-approved`: anything else. The last entry is an approval at
  another head, the invocation's result or the claim is not `done`, two
  users' records differ, or the approval's comment is not found or the
  read does not cover its second and all after it.

Decision 2 keeps the first and the third from arising in a train that
was switched as step 10 requires, and the handoff (below) is the way out
where one does. A `superseded` car leaves by the train's own pass once
the sendback has made it a draft; after a Blocked it is the controller's
to settle, and this note adds nothing for that. With the evidence found,
the controller's bridge sends the seat one `reset-confirm` under its own
key: kind `note`, a reserved first line (ACCESS-11) and as fields the
request id, `from` and `to`, under a send id from the request id. With
any check failing it sends nothing, its record ends `completed` with
action `none` and the reason, and it tells the controller once, naming
the pull request, the seat, its host and the reason.

The author seat's bridge takes a `reset-confirm` only for a request its
own record ended `refused`, `not-last-pushed`, with the same `from` and
`to`. It then makes the same rewind under the same list of conditions,
the controller's signature standing in for the last-pushed one, and the
same lease. Its states, restart and note are those above, in the
`confirmed` record of that request, entered in `op.<user>.resets` in
place of the `first` attempt's entry, in one write, before it is
written; a `reset-confirm` that finds that record or its entry does
nothing, so a repeat at any age makes no second push. The train's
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

**The handoff: a refusal nobody confirms.** *After agreement* (r6's third
finding). When the controller's check fails, the author's bridge has
acknowledged the train's note, the train has marked the seat, and its
pass waits on the read-back and asks nobody again (`reset_asked_of`; its
retained note stops a second publish, `ask_author_for_reset`). Setting
the role to `observe` changes what a later turn is given and starts
none. So the request stays with the author seat's bridge:

- *The entry stays.* The entry of a `first` attempt that ended
  `refused`, `not-last-pushed` is not taken off `op.<user>.resets` at
  `note: sent`. It is *waiting*, with the request whole, and the bridge
  reads the train's record for it at start and each minute, as for a
  deferred request. It leaves in two ways only: a `reset-confirm` is
  taken up (above), or the train's record no longer names that reset of
  this seat with that `from` and `to`.
- *Which policy does what.* The bridge takes up a train's request itself
  only for a role in `deny`. For a role in `observe` or `agent` the
  train's note goes to the agent as today, and the bridge keeps no
  record of it.
- *Handing it on.* A bridge that finds a waiting entry while the seat's
  role on its host is not `deny`, and the train's record still names the
  reset, writes the entry `handed` at the revision read, with its own
  bridge instance and the head it last pushed (`prior`). Then it starts
  one turn for that task. The prompt is the request, built from the
  entry and the task record (ACCESS-19): the branch, `from`, `to`, the
  push by the exact lease and no new Ready, as the train's note words it
  today. The agent pushes with the login's sign-in. A restarted bridge
  is another instance and hands the entry on again while it is listed;
  the lease makes a repeated push nothing.
- *The sign-in.* Where every role of the login was in `deny`, step 10
  removed the login's sign-in and Git credential entry, and turning back
  is setting `observe` and signing the login in again (ACCESS-16).
  Before it hands on, the bridge asks `git credential fill` for the
  forge in that role's launch, the first part of the probe (ACCESS-17),
  which here must find one. With none it starts no turn and the entry
  stays waiting; `doctor` reports an error naming the pull request and
  the login, the controller is told once, and each minute's look asks
  again.
- *After.* The train's next pass reads the branch at `to` and recovers
  as after any reset, with no Ready. The bridge's next read finds the
  reset gone and reads the branch: at `to`, it sets the head it last
  pushed to `to` when that is still `prior`. Then the entry is taken
  off.
- *Who acts.* The operator sets the role and signs the login in, on the
  controller's one note. The train and the controller's bridge publish
  nothing more, and the controller's record stays `completed`.

The producer reads no result and has no key to find. `done` it learns
from its own read of the branch, as today. After `invalidated`, or a
refusal for `moved`, `not-open` or `draft`, its own next pass settles
the pending reset as today: a third head, a pull request no longer open
or its own change of target has cleared it or will. After
`not-last-pushed` the confirmed rewind, or the agent's after a handoff,
is read back like any other. A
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
- The controller's bridge admits the note, finds the controller's approval at `to` (the decision record's last entry and its invocation `done`) and sends one `reset-confirm`.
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
- The approval: a marker at `to` left by an approval stopped before its label (`not-approved`), one whose claim ended `superseded` by a later sendback (`superseded`), and an approval at another head (`not-approved`): no `reset-confirm` in each, the record `completed` with action `none` and that reason, one note to the controller.
- An approval comment by an author outside `note_authors` does not.
- The head last pushed: stopped after the read-back and the `done` write and before it is set: the restart sets it to `to`, takes the entry off, and a later ordinary push from a tree that descends from `to` is accepted unforced.
- Stopped after it is set and before the entry is taken off: the restart leaves it and takes the entry off.
- With an ordinary push already made from `to`, the restart leaves the later head.
- Live, for the grants: the bridge writes its result under its own user alone, the console reads it, and the runner's and the lander's users have no read or write in `HGL_GH_OPS`.
- Before any push: a request whose `to` is not the bridge's last pushed head is `refused`, `not-last-pushed`.
- One the train's record does not name is `invalidated`.
- One signed by a seat's key is never taken up and leaves no `op.` record.
- Review 5617, the approval's evidence: `from` is the merge of `to` and an unlanded
  predecessor, and the live gate answers head moved: with the controller's decision
  record naming an `approve` at the full `to` last, that invocation's record `done`
  under the same user, a `done` claim and `it.` wanting the draft state by that
  approval, one `reset-confirm` is sent.
- The same with none of those records (the approval was made before step 4): none is
  sent, the record is `completed` with action `none` and `no-decision-history`, and the
  controller is told once.
- An approval comment that carries only the abbreviated commit, with no record: not
  evidence, none is sent.
- An approval comment that names the full `to`, posted through the forge account every
  seat shares, with no record: not evidence, none is sent.
- A claim for another pull request at the same commit, and a claim for this pull request
  at a commit of which `to` is a prefix: none is sent.
- What cannot permit: a `done` claim and `it.` naming the approval, both written by
  another seat's user, with no decision record: `no-decision-history`. The same with a
  decision record and an invocation record under a user not accepted as a sender for
  the controller's seat: `no-decision-history`. With the decision record and the claim
  and no invocation record: `no-decision-history`. With an invocation record that is
  not an `approve`: `not-approved`. None is sent in each.
- An authentic approval that did not succeed: the decision record ends with the
  `approve` at `to`, and its invocation's record under the controller's user ends
  `refused`, then `failed`, then `indeterminate`, then holds the request and no result,
  each with the claim rewritten `done` and `it.` naming the approval by another seat's
  user: `not-approved`, none is sent in each.
- A later sendback: registered after the approval finished, its forge steps not yet
  made, with the claim rewritten `done` and `it.` rewritten to name the approval by
  another seat's user: the decision record's last entry is the sendback, `superseded`,
  none is sent. With that entry left out of the check one is sent, which fails the
  case.
- A later Blocked with the draft state unchanged: the approval finished, then a
  `blocked` note for the pull request's task admitted by the controller's bridge, `it.`
  still wanting the draft state by the approval: the last entry is the Blocked,
  `superseded`, none is sent.
- The same Blocked posted and its note not yet admitted: the last entry is still the
  approval, the Blocked comment follows the approval's on the forge, `superseded`, none
  is sent.
- The intervening Ready (r6, on d06f3712): the approval finished, a Blocked posted and
  its note not yet admitted, then a Ready comment posted, so that the latest note
  comment is the Ready: the Blocked still follows the approval's comment, `superseded`,
  none is sent. With the latest note comment as the test one is sent, which fails the
  case. The same with an `Approved` comment posted after the Blocked through the shared
  forge account, with no record of it: `superseded`.
- A Blocked the approval answers: a Blocked posted and admitted, then a Ready, then the
  approval at `to`, finished: the record's last entry is the approval, the Blocked
  comment was created a second before the approval's, and one `reset-confirm` is sent.
- The tied second (r6, on c7c65591): a Blocked posted and its note not admitted, listed
  immediately before the approval's comment and created in the same second:
  `superseded`, zero sent by the counter. With the read begun at the approval's comment
  one is sent, which fails the case. The same Blocked listed immediately after the
  approval's comment: `superseded`. A Blocked, a Ready and the approval's comment all of
  one second: `superseded`.
- The reach of the read: the approval's comment is the first of the late comments read
  and those before it are unread: `not-approved`, with no Blocked among the comments
  read. The same where the late comments begin with a Ready of the approval's second,
  where the approval's comment is absent from the comments read, with an unread run
  after it, and with comments read out of order of creation. None is sent in each.
- With an unread run that ends at a comment of an earlier second, and the read whole
  from that comment on with no Blocked in it, one `reset-confirm` is sent.
- A Blocked posted a second before the approval's comment, its note admitted after the
  approval finished: a refusal handled before the admission gets one `reset-confirm`; one
  handled after it finds the Blocked last in the record, `superseded`, and none is
  sent.
- What only refuses: with both permitting records in place, a claim that is absent
  (`no-decision-history`), a claim `superseded`, and an `it.` whose draft state another
  operation wants (`superseded`): none is sent in each.
- Two users accepted for the controller's seat, one whose record ends with the approval
  and one whose record ends with an older sendback: `not-approved`, none is sent.
- The decision record's order, by a stop after each write of an `approve`, nothing else
  entered meanwhile: stopped after its request with `seen` and before its entry, the
  restart enters it at `seen`, registers in `it.` and goes on to `done`, and one
  `reset-confirm` is sent. Stopped after its entry and before its registration, the
  restart finds the entry, adds none and registers. With the entry's write held back
  by the scripted store, no registration and no forge step is made. An `approve`
  refused for a head that is not the pull request's enters nothing and leaves the
  earlier entry.
- The Blocked in the first gap (r6, on c7c65591): an `approve` stopped after its request
  and its claim and before its entry; a `blocked` note for the pull request's task is
  then admitted and entered, with the draft state unchanged; the approval is resumed.
  The record is not at `seen`: the approval enters nothing, registers nothing in `it.`,
  posts no comment and sets no label, its claim ends `superseded`, its result is
  `refused` with `decision-moved`, and the controller is told once. The record ends
  with the Blocked and holds no entry of the approval. With a `not-last-pushed`
  refusal for a reset of that pull request to that head then admitted, zero
  `reset-confirm` are sent, by the counter: `superseded`.
- That case fails by its count only where `seen` is refreshed: the entry written at
  the revision read on resuming. The approval then ends `done` as the last entry and
  one `reset-confirm` is sent. Its comment is created in a second strictly after the
  Blocked's comment, so that the tie on the forge cannot refuse in the record's place.
- The registration made before the entry is not shown by that count (r6, on 4d358acf):
  the write at `seen` still fails after the Blocked, and zero are sent in either
  order. It is asserted directly. At the stop before the entry's write, and again
  once the resumed approval has ended `decision-moved`, `it.` is as it was before the
  request, with no registration by that approval. With the registration first, `it.`
  names the approval at the stop, which fails the case.
- The same result as that case: with a sendback entered in the gap; with a successor
  bridge of that user resuming; with a successor under another accepted user, which
  enters nothing in either record; with the Blocked entered between the read of `seen`
  and the write that stores it.
- A second `approve` command at that head, asked after the Blocked was entered, takes
  over a claim whose holder stopped before its entry: its entry carries its own id at
  its own `seen` and follows the Blocked, it ends `done`, and one `reset-confirm` is
  sent, as for any Blocked the approval answers.
- An approval and a Blocked at once, live for the revision: the `approve`'s entry and
  the admission of a Blocked both write at revision n. With the Blocked's write first
  the approval's fails and the approval ends `decision-moved`. With the approval's
  first the Blocked's fails, is read again and is entered after it. Zero
  `reset-confirm` in both.
- The approval recovered after a Blocked (r6, on d06f3712): an `approve` stopped after
  its entry, before its registration and then before its first forge step; a `blocked`
  note for the pull request's task is then admitted, so the record holds the approval
  and after it the Blocked, with the draft state unchanged; the approval is resumed. It
  finds its entry, adds none, makes its forge steps and ends `done`. Its comment follows the Blocked on the
  forge, so the record alone refuses: it still ends with the Blocked, `superseded`,
  none is sent. With the entry written again where it is not the last, one is sent,
  which fails the case. The same result with a successor bridge of that user finishing
  the claim, and with the stop after the approval's comment and before its claim is
  `done`.
- The same stop with a sendback registered in place of the Blocked: the resumed
  approval adds none, and the record ends with the sendback.
- A `blocked` note delivered a second time, after a later approval finished: no second
  entry is added, the approval stays last, and one `reset-confirm` is sent.
- Two decisions at once, live for the revision: a sendback and the admission of a
  Blocked both read revision n, one write fails, is read again and applied, and the
  record holds both, the second writer's last.
- Live, for the grant: a seat's user on another host can read `op.<user>.dec.…` and the
  invocation record of the controller's user and can write neither.
- Before step 4 on a host: none is sent for any request, and `doctor` refuses `deny` to
  the implementor role, so the request never arises there.
- The switch (decision 2): a train with one car whose approval has no record: `doctor`
  reports an error naming the car and the record it lacks, and the bridge starts no
  turn for that role in `deny`. The same for a car with the `done` claim and no
  invocation record, for one with the claim and the invocation record and no decision
  record, and for one whose invocation's result is `refused`. With the car approved
  again at its own head, or landed, or out of the train, `doctor` passes. A car whose
  last entry is a sendback is not named.
- The handoff, starting after the acknowledgement: the `first` attempt ended `refused`,
  `not-last-pushed`, its note is `sent` and acknowledged, the controller's record is
  `completed` with action `none` and `no-decision-history`, the train's record names
  the reset asked of this seat, and the seat's inbox is empty. The role is set to
  `observe`, the login is signed in and the bridge is restarted, with no note sent to
  anyone: it finds the entry in `op.<user>.resets`, reads the train's record, writes
  `handed` and starts one turn whose prompt carries the branch, `from`, `to` and the
  exact lease; the push moves the branch to `to`; the train's next pass recovers with
  no Ready sent and publishes nothing; the bridge's next read finds the reset gone,
  sets the head it last pushed to `to` and takes the entry off; a later ordinary push
  from a tree that descends from `to` is accepted unforced.
- With the entry taken off at `note: sent` the restarted bridge starts no turn and the
  train's pass waits on the seat, which fails the case.
- The role still in `deny` after the restart: no turn, the entry stays.
- The sign-in not restored: no turn, `doctor` reports an error naming the pull request
  and the login, one note to the controller; with the login then signed in, the next
  minute's look hands the entry on, with no restart.
- Stopped after `handed` and before the turn starts: the restarted bridge hands it on
  again and the branch moves once. Restarted after the push: the second turn's push
  finds the branch at `to` and moves nothing.
- While waiting, the train clears its pending reset: the entry is taken off, no turn
  starts and the head last pushed is left.
- While waiting in `deny`, a `reset-confirm`: the `confirmed` entry replaces the
  waiting one in one write, and the list never holds both or neither.
- A role in `observe` from the start: the train's note is delivered to the agent as
  today and the bridge writes no `op.` record for it.
