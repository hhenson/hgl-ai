# Send-backs, disputes and objections

## Send-backs

Slice 4 adapts the findings branch, `plan_item`, `execute` and supersession
of `crates/gh/src/routing.rs`, with `author_seats` and `current_seats` of
`state.rs` and the first lines of `verdict.rs`, at
`564092aba6cbcb1e934fbae7079941e4eb86914e`. `routing/class.rs` came with
slice 1. Bridge writers and lander events replace forge reads and comments.

Work goes back for findings in a receipt that answers a request of the
current visit, for an architect's objection at the current head (below), for the
edits of [the designer's read](contract-read.md#the-designers-read-of-a-contract), for a `BLOCKED` with failure `checks_failed` or
`build_failed`, and for a `CONFLICT` with failure `blocked`. A `CONFLICT`
with any other failure is refused as contradictory. It can also go
back where the forge itself says that the head does not merge (below). Only the
typed fields of `evt.lander.refused` count, and only with `retry` false at the
current head.
The request it answers must first be seen in this visit, in a status or a
refusal, and no later lander event may have named another main. It must
also be of the entry that the land step stands in. An event that
could not read `main` hides no earlier one, and one whose `main` is no commit
is refused. Any other refusal, a lander status,
evidence for another visit and contradictory answers send nothing back.
Contradictory answers still go to the controller. A refusal that comes
before its PR's task is known is kept with the PR until then.

With `blocking_member`, `lander.group_conflict.REPO` applies on each look.
The default `wait` keeps all member-only refusals from starting a turn.
The latest refusal names the blocking PR to wait for. Its landing, closure,
removal or replacement releases the wait. A later missing batch line for
the same entry also prompts a fresh ask. The coordinator keeps release
evidence by repository and PR even before it knows the waiting PR's task.
The land retry checks the queue even without an event. Health warns if
the wait outlives the entry. Set `turn` to send the member conflict back
immediately. The note names the blocking PR. Only a conflict with main
instructs an author to merge main, including on an operator assignment.

A failed gate can have its fault elsewhere: in `main`, in a host, or in another
change of a shared train. One more Ready at the same head says so, if its EVT
place is after that refusal (#6624). It speaks only of gates that failed at this
visit. Then nothing goes back for it, or the send-back ends, also on a later
`main`, and the landing is asked for once more with the review that it has. It
does not matter which event arrives first, or whether a question to the owner
held the send-back. If the next gate fails too, that goes back again. A
send-back that also has findings, edits or a conflict stands. The first Ready of
a visit says nothing of a gate that failed before it.

A bind of a takeover that has not won is made void first. One that won is finished,
note and all, before the landing is asked for. The operator's `land` step does not
speak of a failed gate: it is refused, and all stays as it was (#6651).

The author is the task's bound implementor, else the control seat whose
topic the task is. Both get the note first, then the decision that names
it. A control seat's topic never starts an implementor. A pin worker is
never told. Its failure starts an implementor through the usual admission,
where only the pin update's own PR and slot are left out. A review bind that
is still open is settled first, so that its reviewer counts. If the bridge
wrote it, its decision goes on record, though no request follows. The order is
bind, decision, note, and the pin's binding stays. With no room one `park`
decision gives the reason, and each later event that routes the task tries
again. A bind that came too late, or whose number was made void, is picked
again at the next delivery. If the bridge refuses it for any other reason and
no turn runs, one `escalate` says so, and the same pick is not asked for
again under the same rules. An author that cannot be named goes to the controller.

A send-back is made once for each visit, but for a newer `main` (below), for
edits of [the designer](contract-read.md#the-designers-read-of-a-contract) that came after it, and for what is found once a failed
gate was asked for again (above). It stays as decided once its note,
decision or bind is out, and until then it is decided again from what is known.
While it stands, no review goes out for that head. Each Ready that arrives there
after the note records one wait, except one that opens a dispute (below) or that
answers a failed gate alone (above). A new
head, or a push that returns to this one, starts a new visit and its review carries
the earlier findings. An order belongs to the visit in which its Ready stands, by
EVT place, so an earlier event that comes late sends nothing again. A note that is
out gets its decision even if the head has moved. A bind that has not won is made
void.

The note quotes the receipt from its EVT place, or the line saved in the
task row once EVT has dropped it. Text is redacted and bounded, first each
part and then the whole note. What is cut keeps its EVT place. `branch`
and `class` are left out, since no event here names them.

For a merge conflict the note's `conflict.base` is the `main` of the newest such
refusal, which the role merges (#3086). Any other send-back has no `conflict`.
If the next head conflicts with a newer `main`, its own send-back names that one.

A Ready whose head no longer merges with `main` never gets to the lander, and the
forge adaptor may never confirm it (#4428). With `forge_conflicts` 1, `mergeable`
false in a `pull-request-opened` at the current head is such a conflict too, with
or without the comparison. There has to be a Ready at that head, and the pull
request is no draft. The base is the newest `main` that a lander event named. With
none known, nothing goes back for the forge's word. A later failed gate or
member-only conflict proves the head merged cleanly with main. A newer forge
conflict still supplies the merge base alongside a member turn.
If the forge says later that the head merges, or the lander proves it so,
a send-back for its word alone is withdrawn and the change goes on as it is, also
with a further Ready.

A head that stays gets one more send-back for a newer `main`, once the author's
last note is over: where the forge states the conflict again after that `main`, and
once for each statement where the lander named the `main` only after it.

The key is 0 as long as the adaptor passes on what Forgejo answers: Forgejo says
false also while it still checks a head, or if the check failed. Three parts are
for `units/forge`, and then the key can be 1:

- leave `mergeable` out until the check is over;
- state it again when it changes, also while a Ready is put off (today only a
  start, a webhook or `forge override read` states it);
- if it can, name the `main` that was checked, for the base.

With 0 the statement serves the operator's `assign` alone.

### A dispute of the findings

The first Ready at a head that was sent back for findings there disputes them
(#3107; the owner's ruling is in #3082). The send-back gives way to one
`note.review` at that head, to the reviewer that found them, in the binding that
gave them. Its stamp has that head as `earlier` and that reviewer's findings. The
`review` decision for the head says what is disputed.

| The Ready or the answer | Next |
| --- | --- |
| a clean answer | what the policy asks next: a review, or the landing |
| findings again | one more send-back, which says that only a new head enters review again |
| a Ready while the reviewer has the dispute | nothing |
| a Ready after findings that followed a dispute | one wait |
| a Ready while a failed gate or a conflict of this head stands, or the send-back has the designer's edits | one wait |

No other binding is asked: none has read the change. While that one cannot be
used, one `escalate` says so, or a `park` if only a place or its allowance is
short, and each later event that routes the task tries again. If its allowance is spent, the task is listed for the `allowance-reset`
of that account, also where the dispute's own turn ran out.

Each head and stage has one dispute, also if a push returns to the head. It is
saved in the task's row before the request, so a restart asks once. A final
reviewer answers for its own findings. With `after_findings` on an earlier
stage, as in the policy of 2026-12-19, a clean answer of the final reviewer
still leaves that earlier review due again, and then the final one: the lander
counts no receipt from before a finding.

A finding or an objection is told by its place and the EVT of that (#6135). After
EVT is remade another one can come at the place of one that was sent back or
disputed. It goes to the author first. If a send-back is out, that is at the next
Ready there, which then disputes nothing. The send-back's row lists the findings
that its note is for, so one that the author has is told from one that came since.
A Ready of an earlier EVT disputes nothing of a later one, however high its place is.

Each review request, including a reviewer's first, ends with the author's
text from the Ready for that head, read from EVT at its place,
masked, quoted and cut at `sendback_evidence_bytes`. If EVT no longer has it,
the note says so. The text does not make a request new: a second Ready at a head
under review asks for no second review.

The record of the passing Ready run follows (#7199, `routing/tested.rs`). It is the
coordinator's, not the author's, and says so:

- `evt.tester.verdict` of a passing Ready release run of a worker is kept in the task's
  row by its EVT place, the newest eight. It moves nothing: the Ready does.
- The record is of the run that the selected Ready names, the one whose text is quoted.
  Roles states the run and its build in `tested` (`evt.roles.ready.v1`), and only a verdict
  that the coordinator kept, on that run with that build, proves it. A malformed `tested`
  makes the Ready invalid. It counts beside any `rule`; a Ready by override names no run.
- For a Ready without `tested` the run is read from what the bridge wrote under the author's
  text. By a rule whose `needs` lacks `tested-alone`, or of another role than the
  implementor, such a Ready names no run: the bridge may have added nothing, so a result in
  its text can be the author's quote.
- A Ready that names none gets the newest pass at its head from before it. The record then
  says that nothing ties the two. A verdict from after the Ready is never taken.
- It has head, tree, base, run and build with their hosts and what they reuse, each test
  and build step with its result and wall time, the skipped steps by their reason, and
  the counts of the cases. The steps of the build come from `doc.builder.build.<id>`,
  whose repository, head, base and tree have to be the verdict's. A verdict that EVT no
  longer has is read from `doc.tester.run.<id>`.
- A run does not count once it, its build, or the run or build that these reuse is
  replaced, by the tester's rules (`units/tester/src/service/in_force.rs`). A fence of a
  build's Ready run takes back that build for its own ask alone.
- It has at most 4 KiB as JSON, with the line on a named run that does not count. The last
  line counts the steps that are left out.
- With no such run it says that, and also if the run that the Ready names does not count.
- The verdict has no names of passed cases and no number for each step, so neither
  has the record. A sign-off request and the review of a landed head have no record.

### An architect's objection

An `evt.roles.blocked` of an architect that names the current head is an objection
(#6103), by the lander's own rule (`Objection::read` in
`units/lander/src/evidence.rs`): whichever seat of the role sent it, also from a
revoked bridge, but not with `commit_refused`. It withdraws each earlier signoff of
that head. Under the architect bar it goes to the author as findings do, with the
same rule `receipt-findings`, and the note quotes it. Under any other bar it is
only kept, since the lander wants no signoff there. One that names a pull request and
no issue is of the task that is proved to own it, and is kept with the pull request
until then.

While it stands at a head, no plain signoff request goes out there, also if the
lander finds no signoff that counts. The first Ready at the head after the send-back
disputes it, as above. Then the architect gets one `note.signoff` that names the
objection by its EVT place and quotes it, with the author's text of that Ready. A
signoff moves the change on. An objection again goes back once more, and then only a
new head enters review again.

The objection comes first in the send-back note. The note can exceed the ordinary
evidence budget to carry complete architect and designer feedback. If the architect’s
feedback is excerpted, the note names its EVT position and gives a retrieval command.
The coordinator saves masked architect feedback separately from the task row before
recording the objection, so new objections survive EVT expiry. Only the objection
that the note states can be disputed: some of its own text has to be there, and a
heading or the notice of a cut is not enough. So one with no text waits for a new
head, or for the architect's signoff. While a reviewer has a dispute to answer, such
an objection does not go back alone: the reviewer is asked first, and it goes back
once that answer is there. An objection received after review findings went back
is added in a replacement note. A newer objection to a head whose author already
has an objection goes back at the next Ready unless it answers the current sign-off request.
A valid sign-off resets the architect’s correction count.
If the architect signs without being asked, that signoff counts, but a send-back that
is out stays until the next Ready or head. A signoff that the lander does not count
leaves the objection standing, so the next request names it too.
