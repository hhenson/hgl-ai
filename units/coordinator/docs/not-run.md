# Turns, commits and builds that failed or did not run

### A Ready that the forge refused

The forge adaptor states each Ready that it does not act on, with the reason
(`evt.forge.refused.v1`, #3613). The coordinator acts on it once, if it names
the task's newest Ready and the task is not over:

- `to` is `worker` and the implementor is bound: one `note.sendback` with the
  line and the paths, then its decision.
- Otherwise, unless that controller has a note of this refusal: one `escalate` for the controller with the line, and its
  `note.escalate` where the rules name one controller seat.

Both have the rule `ready-refused` and go by the task, since there is often no
pull request yet. What to say is saved in the task's row before anything goes
out. Until it is out, a newer Ready or the task's end takes it back. So does,
for the cause `moved`, Ready work of the branch's present head: a Ready build whose
ask is open at the bridge, or a release run that passed at any time and still counts
(#7316). A fence on any run of its build voids such a pass. The present head is the
last one whose push a writing turn proves. A build or run whose newest attempt was
stopped, or that the coordinator has given up, does not count. A pending
controller escalation whose decision is already out (as before #3677) is also
dropped with no note if a later turn of the implementor has started or the
rules no longer name that single controller seat; a worker send-back is not
dropped by a turn start. A note that is out still gets its decision. If EVT no
longer holds the Ready, the refusal counts if its head is that of the newest
Ready in the row. If the worker already has a note of the same cause at the
same head, the next such refusal goes to the controller, whatever other causes
came in between. The forge can state one refusal twice, to the operator and to the
worker (#7278). Where both would go to the controller, it gets one note for that
Ready and cause, and the other event makes no decision, also when it is given
again after a worker is bound (#7358). A row of an earlier version does not say what
the controller has, so it is read once from the note of the other refusal of that
Ready, which is found by the ID that the forge adaptor gives it. A newer Ready at the
same head is told anew. A refusal does not stop the review of a pull request that is
open at the same head.

A refusal with `expected_branch` (`cause` `branch`, `to` `worker`, not `main`) starts no hand-back and no AI turn (#8868).
The bridge runs the wrong-branch Ready mend directly, and the refusal still marks that Ready as not in hand unless a pull request is already open at the same head.
An `expected_branch` refusal whose cause is not `branch`, whose `to` is not `worker`, or whose `expected_branch` is `main` is refused.

### A worker that stands still

Nothing starts a bound worker again after these events, so each gives one
`escalate` for the controller while the task is not over (#3643):

| Event | Rule | When |
| --- | --- | --- |
| `evt.bridge.turn` ended, with `idle`, not a reviewer's | `worker-stalled` | the task has no Ready in hand at the turn's `end_head` |
| `evt.bridge.turn` ended, with `idle`, of `review` or `review-<stage>` | `worker-stalled` | the turn took in the review request that stands now, and no receipt answers it |
| `evt.bridge.turn` failed, outcome not `quota` (#4135) | `turn-failed` | the turn is not run again (see "A turn that failed") |
| `evt.bridge.turn` ended, outcome `prep-failed` (#4419) | `turn-failed` | the turn is not run again (see "A turn that failed") |
| `evt.bridge.turn` ended, outcome `busy` (#5040) | `turn-failed` | no try is left, or there is nothing to repeat (see "A turn that failed") |
| `evt.roles.blocked` of a worker | `worker-blocked` | always, but for a refused commit of the implementor (see "A commit that was refused"), for a wait (see [What a task waits for](waits.md)) and for words that were told before (below) |

A Ready is in hand while it waits for review, signoff or landing. One that was
sent back, or that the forge refused, is not. One whose push the forge has yet
to state is. An idle end is passed over if a note of this unit to the
implementor is not over and the turn did not take it in: it went out as the
turn ended and starts the next one.

A reviewer's request stands until a newer request, a Ready at another head, a
push, a send-back or the task's end replaces it (#3713). The decision names the
head to review. A reviewer's turn needs no `end_head`.

The reason gives the turn and the first non-blank line of each refusal or error.
It quotes blocked reports and recorded closing messages across paragraphs, with
redaction and a marker where the quotation is cut. `evt.roles.blocked` names
no turn, so the bridge's record of the worker gives it by the time. A control seat's `blocked` is
ignored, by the seat's parts. A turn whose `idle` breaks its contract is
refused, and so is one whose `role` the contract does not have (#4161).
`evt.bridge.turn` is read as v2 and as v3, and `doc.bridge.seat` too.

The deputy, the control seat that answers the owner, works on no task (#3857).
Its `evt.bridge.turn` and `evt.bridge.seat` are read and change nothing, also
where a turn names the task that the owner's thread is about. A task whose
turns name it as a writer gets no review and no landing.

IDs come from the event's place. What to say is saved in the task's row with
the event, and the task's end takes back what is not out. Where the rules name
one controller seat, each sends one `note.escalate`. One whose note was held
back before #3677 goes out at the task's next visit unless the task has ended
or the worker takes up new work. An applied escalation reaches the operator
even without a controller seat. A stop that still stands gets a separate
operator escalation after a day by default, with no additional controller note.
Changing `worker_stop_reminder_seconds` leaves saved deadlines in place. A new
assignment counts as a response even while delivery is held. Scheduler
ticks check for due follow-ups even when the task has no new events.
A failed turn whose request goes out again after a release pass uses
`turn-failed-retrying`. After a refused Ready it is `turn-failed` all the same (#6701),
and the new request is the response to it, so no follow-up comes.

A worker that says it is blocked in the same words, at the same head, gives no second escalation before the reminder of the first is due (#7240).
That reminder still comes, at the time that was saved for it, also if the worker had a turn in between.
A block that is judged at the end of its turn is compared by the head of that end.
`hgl-ai coordinator again` then answers the first escalation.
Other words, another head or a passed reminder make it news again, and so does a block that is the owner's to decide.

### One more turn at the controller's word

`hgl-ai coordinator again ESCALATION --reason TEXT` answers one of these
escalations from the controller's turn (#3683). It sends `req.coordinator.again`
by the relay of the turn. The text of an escalation that it can answer names the
command. The relay reads no event, so the command finds the task by the end of
the escalation's ID, among the tasks that state has.

The worker keeps its binding, session and branch. An implementor gets a
`note.assign`, a reviewer its standing `note.review` again, for the same head and
with the same stamp. The text has the controller's reason. The decision has the
rule `asked`, names the request, the seat, the worker and the note, and
supersedes the escalation. IDs come from the request, so the same one twice is
one note. A cut one is finished as an [operator's step](operator.md#an-operators-step) is.

It is refused, with the reason, if

- the escalation has another rule than the three above, or is of another task;
- it was answered before, or a later turn of the worker for a note has started,
  the worker was bound again, or its review request was replaced;
- the worker had such a turn at this head before;
- a turn of the worker runs, its last note is not over, or the task is over;
- the landing settings follow the repository. The controller is still told of a
  worker there, and the text names no command.

An implementor's head is the last head stated by its turns (a turn that ends
with no `end_head` keeps the known head, and a `round-end-done` of an earlier
turn than the last that could write does not count), a reviewer's the one that
it is asked to review. One that cannot be read counts as the same. If a turn was
given at such a head, the next event that states a head (`start_head`, or
`end_head` where `start_head` is absent) fills it in. An implementor that had
such a turn and says that it is blocked can still move its head in that turn, so
the escalation is judged and told at the turn's end.

After such a turn the next escalation of the worker at that head is the owner's:
it is `applied`, its `to` is null, its reason starts with that, and no note goes
out for it. State shows the task as waiting for the owner. A new head makes the
next one the controller's again. An operator's step does not count as such a
turn, and is not refused by this rule.

### A turn that failed

The bridge ends a turn's note when the turn fails, and nothing else retries it.
So the coordinator sends the request once more, at once, to the binding that the
worker has (#3645):

- an implementor gets the coordinator's last note to it again under a new ID,
  with the rule `failed-turn-again`;
- a reviewer's request that stands and has no receipt is planned anew, as after
  a spent allowance.

After `failed_turn_tries` tries in a row the next failure gives the `turn-failed`
escalation and no note. A clean turn that took in a note sets the worker's count
back. A round end alone does not. An implementor's later note, or its next turn
for a note or an operator's `ready`, takes the place of a request that is not out
yet. A round end that the bridge runs alone does not: the request goes out once
that has ended (#5096).

The next request to the implementor begins with what its failed turn said (#6593):
`error`, `ending.why`, `ending.reason` and `ending.limit`, each once, masked and
whole. A Ready can be refused after the turn, so nothing else tells the worker, and
it would send the same one again. This holds for the repeat, for an operator's
`assign` and for one more turn at the controller's word, until a clean turn that took
in a note. A failure without a reason leaves what was said before. Two say nothing:
a turn that did not run, and one whose commit another Git held up, which is known by
the setting `[roles] checkout_git` in its error. Roles sends the Ready that it kept of
the latter only if the request comes again unchanged (#4258), so that repeat gets no
newer build or test log either.

The turn that takes in the release pass of a Ready build runs no model: it sends
the Ready, or fails (#6593). If it fails and no Ready of that head is in hand, the
implementor's last request goes out again as above. What it says first then has the
head that passed, since the request alone is the older review. The first failure
gives a `turn-failed-retrying` escalation with the head and the error and says
that the request goes out again. The second in a row gives a `turn-failed`
escalation and the request stays stopped. A clean turn does not set the count
back, as the worker can end clean each time and still give no Ready. Only a
Ready does.

That a turn owed a Ready is taken from the bridge's notice of its note
(`evt.bridge.note`), which names the ask only where the reply was matched. A release
pass that answers no ask is news, and its turn fails as any other. A release pass
that comes while a question to the owner is open makes no Ready either, but its turn
ends clean and the question is what the task waits for: that is no failure.

A failed turn of an implementor with `ready_refused` (`evt.bridge.turn.v3`) has its
work pushed and its Ready refused at the turn's end, so no build was asked for
(#6701). It is told at once: a `turn-failed` escalation has the head and the reason,
and says whether the request goes out again. That request begins with the whole
`ready_refused.reason` in the place of `error`, `ending.why` and `ending.reason`,
which can be cut, and says that no Ready build of that head was asked for. The tries
are those of any failed turn. The last one, or the same reason at the same head
again, gives the escalation and no request. A turn that took in a release pass and
states a refusal goes by this rule too, and does not count to the two of the rule
above. Roles keeps no Ready that it refused, so the reason is told also
where it names `[roles] checkout_git`. A Ready build that was asked for and then refused
is no failed turn, and goes back by its own rule.

A send-back that is to be repeated and is not out yet is dropped when a Ready of
another head is in hand: the review of that head is next. If a bind to another account
is open for it, that bind is finished and stands, and the send-back does not follow it.
The review waits for the outcome of that bind.

A failed turn is not run again, and is told at once, if it took in no note, if
its binding is no longer in force, if the implementor's Ready is in hand or
another turn than a round end alone has followed, if the reviewer owes no
receipt, or if the worker is a helper (`debug`, `test`) or the pin updater. A
spent allowance (`quota`) goes its own way and counts as no failure.

A turn that the provider refused (`ending.kind` `refused`, `evt.bridge.turn.v3`)
is a failed turn like any other. The escalation gives the provider's message.

A turn that fails twice for the same stated reason (`error`, `ending.why`,
`ending.reason`, or `ending.limit`) since its worker's last clean turn stops at the
second failure and gives the `turn-failed` escalation, with the reason, instead of
asking again (#5302). For an implementor both have to state the same `end_head` (#6593),
and a turn that was not prepared goes by the rule below. The escalation names the
`review` or the `assign` override step if the work is still owed. A bare crash or bridge restart with no stated
reason is not matched as a repeated reason, and a clean turn that took in a
note resets the per-reason counts.

A turn that ended `prep-failed` did not run: the role could not prepare it, for
example its checkout (#4419). It is treated as a failed turn, but the second one
in a row gives the escalation, with the turn's `error`, and no further try. With
`failed_turn_tries` 0 the first one does. A clean turn that took in a note sets
this count back, and so does a turn that failed in another way. Until then each
further `prep-failed` turn is told at once.

A reviewer's `prep-failed` turn is superseded, and no failure, if each head that
its notes name differs from the pull request's head or from the newest Ready's
(#8162). Nothing is counted or told, also when the event comes again. The change
is reviewed at its new head. A note that cannot be read proves nothing, so the
failure stays. So does one of a change that has merged or landed.

The way out: repair the cause, then start the worker again. The escalation names
the command: `hgl-ai coordinator override step REPO#N assign --reason TEXT` for
an implementor, the step `review` for a review that is still owed. A note to the
worker starts it too.

A turn that ended `busy` did not get the task's tree, since another user has it
(#5040). Its request goes out again as above, but after a wait. The waits and
the number of tries are those of "Work that was not run", and `why` shows the
wait. The next `busy` turn after the last try gives the `turn-failed`
escalation, with the turn's `error` and the same command as the way out. Only a
clean turn that took in a note sets this count back, and it does not count to
`failed_turn_tries`. A round end that runs alone has no request: it is told at
once if no turn of the implementor is to come, and else nothing is said.
If the number of tries drops during the wait and none is left at its end, the
controller is told then and nothing is sent.

A turn that ran can end `busy` too: another git held up its commit after the
worker's own words were out. Its start names a head. It is not run again, since
those words, such as `blocked`, say what is next.

A turn that a person or the controller ended (`controller-ended`) is settled, as
one that a bind displaced is (#4254). It is told at once and not run again.
`why` says that a person or the controller ended the turn, and what is next:

- an implementor's task waits for an assign or a note, unless its Ready is in
  hand: that goes on;
- a review that is still owed waits for the step `review` (see ["Ask a reviewer
  again"](operator.md#ask-a-reviewer-again)). An `assign` goes to the implementor and does not restart it.

A wrong-branch Ready mend turn (`evt.bridge.turn.v3` `mend`) runs no model and writes nothing; one whose fields break the contract's reader checks is refused (#8868).
A clean mend emits a new Ready and gives no escalation.
Any mend that does not end clean, whatever its outcome (`failed`, `prep-failed`, `busy`, `restart` or another, with or without `ready_refused`), gives one `turn-failed` escalation to the controller and is never retried automatically.
That escalation goes to the controller even after a one-more turn at the same head, and does not offer `hgl-ai coordinator again`.

### A commit that was refused

`evt.roles.blocked` with `commit_refused` says that the role refused what the
implementor's turn left (#4243). It is no crash, and the request does not go out
again unchanged, also where the turn failed as well:

- the first gives the same worker, in the binding that it has, one
  `note.sendback` with each rule, file and line, and a `sendback` decision with
  the rule `commit-refused`. It goes out once no turn runs. The round end that
  the bridge runs alone does not take it up;
- the next one before a clean turn gives a `park` with the same rule, `for`
  `change` and the reason. No note goes out and nothing runs until an `assign`
  or another note. A clean turn that took in a note sets the count back.

A turn that also spent its allowance goes the way of `quota`, and the next
turn's prompt has the refusal. If a person or the controller ended the turn,
that is told and nothing goes back.

### Work that was not run

No event follows when a builder or a tester did not run something, so the
coordinator asks again by itself (#3908, #3729). It is one mechanism for:

| Work | Said by | Asked again by |
| --- | --- | --- |
| the gate of a landing | `evt.lander.refused` with `build_not_run` | a new land step at the same head, with no new review |
| a worker's own build | `evt.builder.not_run` | `req.builder.again` |
| a worker's own test run | `evt.tester.not_run` | `req.tester.again` |

The first wait is `stall_limits.not_run_wait` of the rules, or
`not_run_wait_seconds` of the host file if they name none. Each later one is twice as long. The number of tries is
`stall_limits.not_run_tries` of the rules, or `not_run_tries` of the host file
if they name none. After the last try
one `escalate` tells the controller which build or run it was, why it was not
run and the command that asks for it by hand. The figures are read at each
event, so a change needs no restart, and a wait that has begun keeps its time.
If the number of tries drops during a worker's wait and none is left at its end,
the controller is told then and nothing is sent. A request that is already out
is still settled.

`doc.coordinator.asks` (landings) and `doc.coordinator.reruns` (workers) hold
the time of each next try, also that of a turn that ended `busy`. A watcher publishes a `land-again` or `run-again`
decision at that time, which the coordinator consumes to ask. A
`park` decision says that nothing runs and when it is asked for again, and
`why` shows it. The health check `not-run` shows the figures in force and the tasks for
which nothing runs. `run-asks` warns if a rerun is overdue.

A gate is also asked for at once when `main` moves, which counts as a try. A
newer Ready at the same head and the operator's `land` step do so too, and
the count starts anew. The lander's refusal alone starts a wait.

A worker's work is asked for again only while `doc.state.seat` still shows a
wait that was not run, and no newer build or run of the same ask is on record.
The document shows the newest such wait alone. The bridge's outstanding asks
can show that an assignment ended a wait before state folds its turn start.
The coordinator follows the test retry chain in producer records, so a delayed
stop from an earlier attempt cannot replace the current retry. Exhaustion
waits until the coordinator can establish that the wait still stands.
For a release run fenced by the tester with `ready_rebuild`, the builder
rebuilds on a live host. The coordinator leaves that run alone.
The request's ID comes from the build or run, so a restart or the same event
again starts nothing twice. Tries count by the worker's first ask,
also one that starts after the wait for its reply is over.
An invalid request, or one that the builder or the tester refuses, goes to the
controller at once. A Ready that was refused for its change does not (below).
Work of a control seat, a gate or a release is not the coordinator's to repeat. Nor is a build or run whose event came before the
coordinator consumed these events: it needs `build again` or `test again` by
hand.

### A Ready that the builder refused

A Ready build that ends as not run with the cause `invalid-request` was refused
by the check of its change, since a Ready names no steps (#4507). `checks change`
judges the changed paths by its rules `one-area` and `unit-name`, and the builder
compares the area with the unit that was asked for. The first two in a row go
back to the implementor, as a failed Ready does:

- one `note.assign` with the builder's words, and an `assign` decision with the
  rule `build-refused`. The worker keeps its binding, and the turn is one of its
  rounds. The bridge ends the wait for the build for an `assign` alone, so it is
  no `note.sendback`;
- it goes out once no turn runs, also after a turn that another note started,
  since that note does not say why the Ready was refused. Only a newer Ready or
  the task's end takes it back;
- each note has a turn of its own. A request that is repeated after a failed
  turn or a spent allowance, the send-back of a refused commit and an `assign`
  that is still open go first, and the refusal follows at the end of their turn.
  A note that the bridge holds behind the refused build does not go first: it
  waits for this one.

The builder gives the same cause where `checks change` itself fails, which no
worker can mend, and no field tells the two apart. So from the third refusal in
a row on, the controller is told and not the worker. A Ready that passes its
build and tests sets the count back. One that fails them does not: the
coordinator does not hear of it.

If no implementor is bound, the controller is told at once.
