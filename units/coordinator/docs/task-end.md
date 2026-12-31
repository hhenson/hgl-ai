# The end of a task

## The end of a task

Slice 6 adapts `author_seats`, `current_seats` and `landed_body` of
`crates/gh/src/state.rs`, `send_landed` of `land.rs` and the task half of
`coord/superseded.rs` from `564092aba6cbcb1e934fbae7079941e4eb86914e`.
Recipients by seat parts and their durable delivery are new. V2's tests of
state keys, `landed.log`, pins and GitHub closing words stay behind: other
units own those effects.

A task ends once, by the first of these:

- `evt.lander.landed.v1` for its issue. A record that names the PR alone,
  as for a merge by the owner's hand, ends the task that the PR was proved
  to belong to. If no task is proved yet, it is kept with the PR and counts
  once one is. One that names another task, another PR or another head than
  the forge's merge is refused. One for a head that the forge has not yet
  stated is kept in the row, and so is one that names no PR and has the head
  of a PR that gave way to another. The event is done, since the kit gives the
  forge's own only after it (#3407). The task's `park` decision says that it
  waits, and no review or landing goes out. The forge's event then ends the
  task by the landing at its own place. If the merge contradicts the landing,
  one `task-end` `park` says so.
- Its issue is closed and no landing can follow: each of its PRs, if it has
  any, closed without a merge and is not open again. While one is open or
  merged the task waits, and its `park` decision says for what. Only the
  lander's record ends the task of a merged PR, or the operator's step
  `closed` where that record never comes (see ["End a task whose merge has no
  record"](operator.md#end-a-task-whose-merge-has-no-record)).

The later EVT place says whether the issue, or a PR, is open or closed,
whatever comes first.

A closed PR alone ends nothing. The task's next PR takes its place. While two
are open the second one's events are refused, so that it is seen, but kept
for when the first closes. A Ready that names no PR counts only for the PR
followed at its place: after the close at which the earlier one gave way,
whatever becomes of that one later. A cut can leave a proved PR out of the
task's row, so the proofs are read again before a closure ends the task, and
before a landing of a PR that the row does not have is judged by its head.

`pull-request-closed` confirms that a PR did not land: `units/forge` states a
merge onto main only as `pull-request-merged`. A closed PR can still be opened
again and land after the end. The lander's record, at the head that merged,
then corrects it: a second `task-end` decision supersedes the first. A seat
that has its `note.closed.v1` gets no second note, since the first has started
its closing turn. The others get `note.landed.v1`.

The end is one pool revision. It frees the place in N and every limit,
drops pending work and saves the recipients: each worker and topic of the
task that the bridge documents show bound and not cleared. Delivery to a
held seat cannot delay it. One `task-end` decision follows, even with nobody
to tell, then one `note.landed.v1` or `note.closed.v1` for each seat. The row
records each once sent. A restart checks its ID first, so none is repeated.
A seat document whose key, `repo` or `issue` is not its seat's is passed over,
also as proof of a bind.

What went out before the end is recorded, and no more work is sent: a
send-back whose note is out gets its decision. A bind with no known outcome
is voided. If the bridge wrote it all the same, its decision follows and that
worker gets the note too, as does any seat bound after the end.

The place at which an issue was opened again says where its new lifetime
begins, whatever comes first (#3389). Events after it can have come before it, to the ended row, or before
the landing at an earlier place, to the row of the lifetime that this ends.
The new row reads EVT again from the opening to its tail and folds what is of
the task. It saves its place after each event, so a cut goes on from there.
Nothing is sent on the way: one step and one offer of room follow, at
whichever event of the task finishes the reading. What EVT no longer holds is
lost to it. A PR first seen after a landing is of the next lifetime, also if
that landing had to wait for the forge.

An issue opened again starts a new lifetime once the old notes are out. A
worker that the bridge has yet to clear takes no place in it.
Events of the earlier one, and its PRs, then change nothing. An old PR that
never merged is the task's again once it is opened after the issue was (#2970):
open the issue first, then the PR. One that was opened before the issue has to
be closed and opened again: the opening that the forge states for a Ready of an
open PR is no reopening. To know that, the new row also reads from EVT when the
old PRs opened and closed since the end. A landing that comes before the PR's
opening is kept until that is known. The PR then needs the same fresh evidence as any PR
that opens again. A PR that merged or landed stays with its lifetime.

Each bind of a lifetime after the first says `again`, which lets the bridge
take a worker that it cleared, under the next number (#3604). While the bridge
has yet to clear the worker no bind is asked for: the task waits, with a `park`
that says so, and `evt.bridge.seat` with `cleared` tries it again.

### Take a task back

There is no command for it (#3604):

1. Take the label `ready` off the issue.
2. Close the issue, and its pull request if it has one: the task ends only when
   both are closed. The end frees the place in N, tells each worker and clears
   it. A turn that is running ends first.
3. Open the issue again, then the pull request. The task waits until it has
   `ready`, and then gets a worker.

### The review of a change that has landed

The release unit files an issue U for a head that landed without a review and
sends `req.coordinator.review` (#4638). U gets the ordinary `note.review` about
the landed pull request, with `main` before the landing as its `base`. The text
quotes the findings that the request names, by their EVT places, and says when U
was closed by hand. The rules pick the reviewer, for the class of the task that
the change was of. No family that wrote the change is picked, also where a stage
would take one. The rules also exclude, where they say so, a family that signed the
head off. The writers, the sign-offs and the class come from one read of that
task's timeline, up to the landing. The class is by the labels of the life that
landed; without them the strictest review does. A lost turn or sign-off leaves the
writers unknown.

The landed pull request is never one of U's own, so U ends as any issue does when
it is closed. In a later life the bind has `again` and `life`.

While the review is out, U gets no author, also by `step assign`. A failed or
spent turn, an idle reviewer, `coordinator again` and `step review` work as for
any review. The first receipt for that pull request and head, for any of its
notes, ends it, and U can then have an author.

A request goes out only under the rules that it was picked by. If they change
while its bind is open, it is picked again. A bind that is needed no longer is
settled first: written or void. Its note then never goes out.

| Answer | When |
| --- | --- |
| accepted, with the decision's ID | the review is out, now or since before |
| not yet (`again` true) | U is closed, its last life is not settled or its worker not cleared; a question holds it; it has an author; no reviewer is free; the bridge refused the bind or gave no answer; the forge has not shown U open since the closing that is named, or that closing began no new life (close it and open it again); the task of the change is not proved, or state is behind; the repository is followed |
| refused (`again` false) | the writers of the change cannot be known: EVT lost an event from before its landing, the turns have a gap, or it merged as the change of no task; it landed at another head; or it is U's own |
| refused, with no value | the request cannot be read, or its outcome is not known: it can come again under its ID |

The row keeps the first answer to each ID, through every life of U. A bind with
no answer is not yet for its request: its open bind is settled without sending a
note, and the next request asks anew.
