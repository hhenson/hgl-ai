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
worker. Admission requires room for the new task's own writer and reviews
without taking an account slot claimed by an older active task (including
accounts an older task waits for), so a task waiting for an account holds only
work that needs the same account; when held for another task, the refusal names
what the task waits for and which task holds it (#6139). For work in
hand, the picker counts how many tasks can land by fitting each task's
remaining reviews together and releasing its slots on landing. It takes
the first candidate in preference order that maximizes this count and
waits if every choice would lower it. A new writing family must leave
a family that may review with a configured account for each unbound review,
even during a hold. A pending handover keeps both bindings in force for
independence checks.

Whether a family that wrote the change may review it is the review policy's
to say, for each stage: `writer_family_counts` in `doc.rules` (#3470). Without
it, or without a readable policy, it may not. The picker, the judge and the
receipts' check read that field at each step, so a change needs no restart. At
bind time the picker takes the stage by its role (`review` for a path's first
stage, `review-<stage>` for another) in the first rule that matches. A rule
that an unknown risk leaves open must allow it too. A row of the mix whose role
has no stage allows it if some stage of the rule does. `family_not_in` still
excludes what it names. The `writer-family` health check says at which stages
the setting is on, and a review decision says when its reviewer's family wrote
the change.

An issue label change supplies the class. If the queue has folded later
events, the coordinator checks the task timeline and reads intervening
issue events for the latest labels. Missing evidence leaves the trigger
for redelivery.

State reads the same events and can be behind. A task whose document is not
there yet, or not yet folded through its label, waits in
`doc.coordinator.waits`, and its label is done: no other task stops (#3559).
The watcher follows the document and publishes a `task-caught-up` decision
once state has folded that far. The coordinator then picks the worker. If an
open operator bind stood in the way, its refusal records that another wake
is due. The coordinator publishes it after saving the refusal and before
clearing the step timer. The health check `task-documents` names the tasks
that wait, and does not fail.

Each wait or retry list has its own watch. If a watch ends or a read or
wake fails, the coordinator logs the list key and error. After
`accounts_look_seconds` it opens that watch again and reads the saved list.
The other watches continue (#7471).

A task takes a place of `tasks_in_hand` while its implementor is bound or about
to be bound, with a turn running or not, until the task ends or the worker is
cleared. So a blocked task with a bound implementor holds its place, but for
one that waits for the owner (below). A task that a control seat works holds
one only while it has a worker other than the pin updater's. No control holds a
place without a worker, also not during a push. A control seat works a task if
its topic wrote the change of the open pull request, as the turns show, and no
implementor is bound. While the issue is open, the task stays that seat's after
its pull request is closed: it is then the seat whose topic wrote last. Such a
task gets no implementor, also not by an operator's `assign` (hgl-ai#4571). The refusal, which `why` shows,
names the tasks that it counted.

A pick keeps review places only for the tasks in hand that go on (#7194):

| State | When |
|---|---|
| `in work` | A worker of the task runs a turn, waits for a build, a test run or a helper, or is about to be bound, or a note to the implementor is out |
| `review asked for` | The Ready waits for review, sign-off or landing |
| `parked` | Neither, or a hold keeps the note's turn from starting. It keeps none |

A parked task keeps the places that its workers have, and its place of
`tasks_in_hand` but for the case below. When it goes on, its reviews count again,
and wait as others do if no place is free. The end of the turn that parks it offers
the room to the tasks that wait. A refusal for a kept place, which `why` shows, names
each task that keeps one on those accounts, with its state.

A task that waits for the owner's answer gives up its place until a turn takes
the answer (the owner, 2026-12-24, hgl-ai#4401). For this case that replaces the
rule of 2026-12-19 (hgl-ai#2452), by which a started task holds its place until
it ends. It waits if the seat document of one of its workers has an open
`question`, or if a question of any seat holds it (next section, hgl-ai#4570),
while no worker of the task runs a turn, waits for a build, a test run or a
helper, or is about to be bound. The end of the turn that leaves it so offers the
room to the tasks that wait. So does a question that comes while the task is
idle: the watcher publishes an `owner-question-asked` decision for each hold of a
task with a worker, also for one that began with another event, such as a pull
request that became the task's. A question that is taken out of the text and named
again is a new hold, and so is each edit of a text that names one, since the edits
before it can have ended the hold. Questions that replace all those before them are
a new hold too. The task keeps its worker, that worker's
place on the account and its pull request's place in the repository cap. The
bridge starts the turn of the answer at once, without asking the coordinator. The
task then counts again, so more tasks than N can be in hand for a time, and no
new one starts until the count is below N. The same holds for the next step of a
task whose last question is over, and for a step that the operator takes under
the hold: the task counts while that step's worker is about to be bound or at
work.

### A question to the owner

A task with an open question to the owner gets nothing new until the question is
answered, withdrawn or closed (the owner, 2026-12-24, hgl-ai#4503). A question is
the task's if

- its `issue` names the task's issue or its pull request, matched as the lander
  does: the repository by its last part, in any case; or
- its ID stands in the text of the task's issue, as state holds it
  (`doc.state.thread.*`). A text that is too large for state names none.

A task that has not started gets no worker and takes no place. An applied `park`
names each question, `for` the `owner`. A bind that is out already is finished.
For a task that has begun, the question holds back review, sign-off, contract
read, send-back, repeated request, build or test asked again, word of a Ready that
the builder refused and turns at the controller's word. It holds back landing
asks when join requires `no-hold`. One `park` that is `not-acted` names the
questions, and state goes on to show where the task stands. A turn that runs
finishes, and the bridge starts the turn that takes the answer. The controller is
still told of a worker that stands still. What came meanwhile is kept, and counts
after the answer.

`doc.coordinator.held` lists the tasks that are held. The watcher follows it, the
questions and the texts of the issues, and publishes an `owner-question-over`
decision when a question of a task is over. The coordinator then looks again. If
none is left, work in hand goes on, and a task that has yet to start is offered
room with the others, in the usual order.

`step REPO#N assign`, `review` or `land` takes that one step all the same, and the
hold stays for the rest. That is so for a first review or landing too, which the
hold kept back: `review` binds the reviewer that the rules pick, and is refused
if no review is due. `land` checks the same live join requirements as an automatic ask. What the step
set aside names the question. The lander still refuses a change with an open question
that names it. A question that nothing will answer is closed with
`hgl-ai thread close`.

### What one message reads

A message reads the seats, state's tasks and pull requests, the issues' texts, the
questions and the accounts' readings once for all the tasks that it judges, each at its
first use (#4854, `src/dispatch/reading.rs`). The rules, the pool and what else must be
newest are read from the hub each time. Two rules keep new work from an old reading:

- The reading ends, and the next use reads anew: where the pool is at a revision that
  this message did not save, after each request to a bridge or the lander, answered or
  not, and where a seat's document is seen to differ.
- New work goes out only by a reading that began after the task's journal was loaded,
  whether or not it takes a place: a note that starts a turn, an ask to the lander, a new
  try of a build or a test run. By an older one the task is judged again before anything is
  saved or sent, and the second result counts. A place is also given only while its reading
  has not ended. A refusal, a park, a word to the controller and a request that is out
  stand.

So a message that sends no new work asks for each prefix once, and each piece of new work
adds at most two readings, however many tasks wait or have a request out. A question to
the owner that opens between the last reading and the send can still be missed.

The tasks' rows stay in memory between messages. They are good for one revision of
`doc.coordinator.pool`, which each save moves on. If the pool is at another revision,
another instance wrote, and all rows are read again. The first message that loads the pool
reads them all, and none after it does. What picks among the tasks gets the rows of those
that have not ended. A row of another is looked up by its task.

The other units' documents stay in memory too, in one held set of the kit
(`Hub::doc_hold`) for each of `doc.bridge.seat.`, `doc.state.task.`, `doc.state.pr.`,
`doc.owner.thread.` and `doc.usage.account.` (#4861, `src/dispatch/held.rs`). Each reading
asks the set anew, and gets all that the hub had then: a set that is behind holds the
message up, and is never used as it was. A document is parsed when it changes. The open
pull requests, the tasks with a slot, the tasks with a worker that is not cleared and the
open questions are kept as lists, so no pick walks what is closed. After the first event a
message asks the hub the same number of times whatever the history holds. One thing still
grows with it, in memory alone: the kit gives a set whole, so the first look after a write
under a prefix passes once over its keys to find what changed. A snapshot has the cleared
workers only of a task with another worker in force, a reservation or the step itself.

### Room

A pick keeps room for the reviews of the tasks that hold a place, and of the
task that it is for, but for a pin update. Another task without a worker, or that
waits for the owner, has none kept. A refusal for a limit says which limit, how
many are in use and of what: workers of an account or of one model on it, tasks
in hand, or open pull requests.

A task that is refused, as for `tasks_in_hand` or the repository cap, has no
later event of its own. Neither has one whose first bind the bridge refuses
while no turn runs. So the end of any task, a helper's finished ask, a change of
the rules and an allowance that is back offer the room to those that wait,
until N is full (#3407). The order (#4552):

1. a bind that this event began and did not finish;
2. an issue with the label `priority`;
3. the repository, by `queue_priority`;
4. an issue with the label `bundle`;
5. the place of the issue's newest label event, the oldest first.

A label that changes while the task waits moves it.

Other rules can change what a task waits for, so then
each is tried, also with a full N. So it is at an `allowance-reset`, but with a full N
no task is listed for one: a task that was refused for its allowance can keep that
word until an end or other rules. Only one that
gets a worker, that the bridge refuses, or that waits for something else than
its last `park` says, has a new decision. State slots and open pull requests count toward the repository
cap. A pull request that an end is known to have closed does not, even while
state still shows it open: nothing offers the room again once state catches up.
A bind that such an offer began holds its place, so a redelivery finishes it
before it looks for more. A refusal is saved with the end of its step, and its
`park` follows from there. The same event does not offer that task the room
again: only a later one does.

A bind that no bridge answers holds back no other task (#4239). Its outcome is
not known, so the step or the review order stays open and keeps its place, and
the event goes on with the other tasks. `doc.coordinator.binds` lists the task
with the reason. A watcher publishes a `bind-again` decision when
`step_retry_seconds` have passed, which the coordinator consumes to ask once
more. Until then no event of another task asks for it. A `bound` event of that
worker takes it up at once. An issue that is opened again waits in the same
list while the bind of its earlier lifetime has no answer to its void.

Each bind of a task whose issue was opened again after its end has `life`, the
EVT place of that opening, also for a worker first bound after it (#4450). The
tree unit refuses the task's place to an earlier life. A void has none. A land ask
has the `life` that its step was saved with, on each try (#5250). A step from before
that names none.

A host in that list takes no new task, so a silent bridge does not fill N. If no
other account can take the task, its `park` says so with the word `hold`. Only
an operator's `assign` can still pick such a host, if no other candidate fits. A
review or a repeated request, whose task has its place, goes to another host if
one can take it. Else it joins the list with no ask. The binds that wait for one
host are asked for one at a time: no answer to one moves the others as well.
Once the host answers, all of them are due, and the room is offered again.

The health check `open-binds` names each such task and the host that gave no
answer, and `why` shows each new try.

A seat document that cannot be read holds its own task alone (#4394). Its worker
still counts in `tasks_in_hand` and, as far as the document or its binding's
turns name them, on its host, account and model. Other picks keep no room for the
reviews of that task. The coordinator never writes the document. Once a step of
the task needs it, the task is listed in `doc.coordinator.binds` and tried again
as above until it can be read, and `open-binds` names the document and the fault.
A document whose seat is not the one that its key names is such a fault too.
An event that is judged by the worker's document, as the end of a turn that ran
out or the builder's refusal of a Ready, is kept in the task's row and judged
then, in order. The health check
`seat-documents` names every such document at once, also one of no task.

The `park` of a refusal states what the task waits for in `for` (#3886):

| `for` | Cause |
| --- | --- |
| `room` | `tasks_in_hand`, the repository cap or a limit of `accounts` is full |
| `allowance` | usage holds the account: at the rules' figure, spent, reserved, or no reading that says |
| `hold` | a dispatch hold, a host whose bridge gives no answer to a bind, or a fleet pause (`paused: true` when `tasks_in_hand` is zero) |
| `family` | no account of a family that may review, whatever stands against one |
| `owner` | something is wrong or missing, or no place ever comes free because a repository or account limit is zero, control seats hold all of it, or it is too small for the task's own author and reviews |

One of several accounts is enough, so the first in this order counts. All that
stands against one account must end, and the author and each review need a
place, so there the last counts. An account that is out of the choice, such as
one on another host than the one required, counts for nothing. A refusal without
a word, as for a task that has ended, has no `for`. The word is made with the
refusal (`src/cause.rs`) and never read from its text. A place that the task's
own workers hold, or that the pick itself would take from a later review of the
task, never comes free for it, so it is `owner` too.

A refused review or takeover of a pin update follows the same words (#4138).
With `room` or `allowance` it is an applied `park` with that word, and no
question to the owner. An account counts only if the missing stage takes it. The review is tried
again at the end of any task or ask, when a worker is bound anew elsewhere, when
the rules change, and at an `allowance-reset`, for which it is listed as below,
also where a full account is the first cause. It says something new only if its
word or its stage changes. With any other word a refused review is an `escalate`,
and a refused takeover a `park` that is `not-acted` and has no `for`, which state
does not show. Both are as before.

An allowance comes back with no event of a task (#2994). A task that is refused
while N and its repository have room is listed in `doc.coordinator.allowances`
with each account and model of the mix that usage holds back. The watcher
follows `doc.usage.account.*` and checks again when a spent window resets, a
reservation ends or its clock catches up to a reading's collection time.
When a listed account can be used again it publishes one
`allowance-reset` decision. The coordinator then routes the waiting reviews and
offers the room. A task that is refused again is listed anew, so nothing repeats
until the next reset. While N is full nothing is listed, since the end that makes
a place offers it to every task. `evt.bridge.account` names the document of an
account before usage has written it. The list keeps that name, so the watcher
sees the first reading of an account too.

A login that is signed out gets no worker, whatever its last figures say
(#3917): the bridge would start no turn there. `evt.bridge.account` says so, by
the bridge's host and the login, and `doc.coordinator.allowances` keeps it over
a restart. The refusal is `signed-out`, and a task that is parked for it waits
`for` the `owner`. An operator's step cannot set it aside. A worker that is
bound stays bound. The first reading that is signed in routes the waiting
reviews and offers the room, as an allowance that is back does.
Usage reads the same event and can be behind. A review or a task that is refused
by the old figures is listed as above, and the `allowance-reset` sends it.

A turn can end on a spent allowance (`evt.bridge.turn` `ended`, outcome `quota`)
before a reading shows it, and the bridge ends its note with it (#4135). From
then on its account counts as spent, for every task, until a reading collected
after the turn's end: the bridge holds the login back by the same rule. The list
keeps the time by the turn's host and login (`ran_out_by_host`). Older entries
without a host (`ran_out`) still apply to every host with that login. The
request then goes out again, once:

- a review that stands and has no receipt is planned anew. The next account that
  the mix offers and the review rule allows gets it under a new binding. The
  answer to a dispute waits for its own account;
- an implementor with no Ready in hand gets the coordinator's last note to it
  again, with the rule `allowance-spent`. If a later reading gives its account
  room on the same host, it keeps its binding and so its session. A login that
  moved needs a new binding. The bridge refuses another host while a push is
  owed on the first, so the picker waits for `round-end-done` there.

If no account has room, the task is listed as above and the `allowance-reset`
decision sends the request. The same if the bridge refuses the implementor's
bind: the refusal is on record as a `park`, and the task stays listed. A full N does not matter: the task has its place. An
implementor's next turn, unless it is a round end alone, or a later note to it,
ends the wait. The helpers' turns (`debug`, `test`) are not asked again.

An implementor's note can also find its account spent before a turn takes it
(#7128). The bridge then says `limited` of the seat, and says it again every few
minutes (`state_beats` of the bridge). At each of these the coordinator binds the
worker anew, by the rule `account-wait`, if

- a note waits: the coordinator's last one, or a result, an answer or a report that
  a bridge took or that was moved to the worker. The latter are found in the task's
  timeline, and the seat and the end in `doc.bridge.note.*` decide;
- the stated end of the wait is more than `account_wait_seconds` away. Of several
  windows that hold the task the last end counts. A reservation does not count, nor a
  stop that a waiver sets aside for the task: the bridge starts a turn past both. A
  wait with no stated end is left alone;
- the mix offers an account with room, picked as after a turn that ran out. A push
  that is owed keeps the worker on its host.

No note goes out. A note is its worker's, so the bridge of the new binding gives the
same ones, with their findings and results. With no room elsewhere the note waits
where it is until the next statement. A bind that the bridge refuses is on record as
a `park`. A change that waits for review, signoff or landing gives its author no
work, so that worker stays, also with a result that comes in meanwhile. A reviewer's
request is not moved by this rule.

`start_labels` in `doc.rules` lists, by repository, the labels that a task
starts by (#3612). A task starts by rule only if its issue has a listed label
and no unlisted one of that label's scope, which is its text through the first
`:`. Labels compare whole and by case. A repository without a list starts every
task of its queue. A task that is held takes no place and has no decision. It
is offered again when its labels change, and with the waiting tasks when the
rules do. A task in hand keeps its worker, and a pin update whose failure
starts an implementor is in hand already. The health check `start-labels` shows
the lists in force. An operator's step is not held to them (see below).

A repository whose row in the landing settings says `followed = true` is not
served (#3110): another lander lands there. Its events are folded, and a landing
ends its task, but no task starts, no review, signoff or landing is asked for,
no review input is published, and an operator's step but `closed` and the controller's one
more turn are refused. Without the line
it is served. The health check `followed` names each repository of the settings
as `followed` or `served`, so a mistyped line shows as `served`. The settings are
read again for each message (see "Review inputs").

If they stop serving a repository, a bind, a note or an operator's step that is
already under way is still finished, and a worker in hand keeps its binding until
its task ends. What else is due is held in the task's row: a request that a spent
or failed turn left, a Ready that the forge refused, and a build or test run that
was not run. The controller is still told of a worker in hand that stalls or is
blocked, and the seats of a task are still told of its end.

Once the settings serve the repository, the next offer of room or change of the
rules takes up all of it: the waiting tasks, what was held, and each open change,
also one that was first seen while followed. An event of the task does so for that
task.

Bridge bindings and live reservations supply the pool counts.

The revision of `doc.coordinator.pool` serializes admission. It holds live
reservations and the latest task row. Before changing tasks the coordinator
copies that row to its own document, preserving replay and closure history.
Oversized pool, task and PR records use ordered references to immutable
`doc.coordinator.evidence.*` parts. Large comparisons stay separate from
writer history. Each document stages its own parts before the revision
change, and before the first of them `doc.coordinator.staged.*`, which says
that parts can be there. Only then are they listed. The successful writer reclaims obsolete parts and leftovers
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
again. If the mix has no row with an account for the helper's role, or none for
the task's class, the reservation fails with `NotInMix` before any limit is looked at
(#4333), since no wait ends with that ask served. Tests exercise the
reservation methods directly until ask routing is wired.

The coordinator reads each `evt.roles.asked`. If the mix lacks the role in that
sense, it publishes one decision, rule `helper-not-in-mix`, and sends the asker
one `note.report.v3` with the reason. That ends the wait and starts the asker's
turn, with no time limit. An ask that the mix can serve is not routed yet: the
bridge ends its wait after `helper_report_s`. An ask in a repository that is only
followed is left alone.

Run `sh ci/v3-gate.sh --hub coordinator` on Linux. Tests use the kit in
memory with kit seat parts for worker messages. The integration tier runs
the built program on a live hub, with contract examples for its peers.

`pack.sh` puts the service, every test program, `unit.toml` and the
contracts in one tar in the checkout's layout. `tests.toml` runs from that
tar alone. Tests find their files from the working directory and the
service one level above the test program, never from a build-time path.
The service in it is the release build. The tests are built in Cargo's test
profile, as the gate builds them, so that v3's tester and the gate see the same
failures (hgl-ai#3833). `Cargo.toml` optimises the dependencies in it, but
neither the kit nor the unit's own code.

## Expected work and resuming dispatch

`doc.rules.expected_work.jobs` lists one expectation per repository and
schedule (#5874): its period (`every_seconds`), its `grace_seconds` and the
first slot (`first_due`, UTC). The coordinator checks each row on its own clock
every `check_seconds` (default 60), by one rule (#6093):

- A row is late while its newest pass that counts is older than a period and the
  grace. A pass has the time of its slot. It counts if an automatic tick started
  it, it succeeded and it gives its count, also zero. Manual triggers do not
  count. A daily job reports in `work-pass.v1` under the tick's ID. It starts after
  the tick and ends before the check. The passes of another unit or schedule are no
  evidence.
- A late row opens one alert: `never_started` if no pass ever began, else
  `overdue`. A newer pass closes it. Nothing else does, except taking the row out
  of the rules.
- While every row of a schedule is late, one alert of the schedule stands for all of
  them: `missing_tick` if no tick came either, else `schedule` if there are several
  rows. It takes over from alerts of single rows, which then end. It stays until
  each row that it stands for has a newer pass.
- A read that fails decides nothing. One that fails for longer than the grace
  opens `evidence` until a read succeeds. A queue that cannot be read holds back no
  decision about a row.
- A disabled row, or any row while dispatch is paused, is not late. Its clock
  starts again afterwards.

The alert is for work that is still not happening. A miss that was over before a
check saw it is not reported. Missing rules, repositories, seats and schedules
show in the health check and in `doc.coordinator.work`. So do conflicting entries
for one row. It is then checked by an entry that is enabled.
Nightly tests show as switched off until the second step of #5874.

At startup, on leaving a pause and every `progress_seconds` (default 300),
the coordinator can ask the event consumer to reconsider waiting tasks.
It reads the current queue, bindings, questions and holds through ordinary
admission. No wait expires a question or authorizes repeating a bind.
Existing retry timers (#3908) continue to own outstanding requests.
If admission succeeds but the bridge definitely refuses the bind, a
`queue-bind-refused` park names the automatic offer's trigger. This ends
an earlier admission wait without assigning a worker. Operator steps and
repeated requests leave that wait alone.

`evt.coordinator.alert` opens once per cause and names the same opening on
recovery. A pause affects the fleet. Capacity may affect the fleet or a
repository. Only a current question has a question ID. `progress` is for a queued
task with no worker and no known cause after `progress_seconds`. Another refused
bind does not end it.

A seat with `seat_failure_threshold` failed or preparation-failed turns in a
row raises one operator notice (default 3). The notice names the count, first
failure time and latest reason. A clean turn ends the series and reports
recovery if it was announced. Account allowance ends leave the series alone.
The threshold is in `[coordinator.tuning]`. The notices use the `escalate` action
of `evt.coordinator.decision`, which the default urgent rules forward to the operator.

## Triage passes

The coordinator starts each pass of the triage seat over the open issues of one
repository (#4061, #4553; `src/dispatch/triage.rs`). It sends `note.triage` to the
one control seat of the rules with the role `triage`. A pass is no task: it binds no
worker, takes no place of N, and has no task row.

`doc.rules` `triage` names the repositories (`repos`), the count (`new_issues`, 10)
and the schedule (`schedule`, `triage`). It is read at each event, and other rules
start a pass at once if enough issues count by them. With no
repository there nothing starts and nothing is counted. A pass starts

- at an `evt.scheduler.tick` of that schedule, one for each repository. A tick
  after its `not_after` is dropped; or
- once `new_issues` issues that were opened since the last pass are still open. An
  issue is new if the coordinator has heard of no earlier opening or closure of it,
  since the forge states an issue that is opened again as `issue-opened` too. One
  that was made before the last pass started is not new either: that pass reads all
  that are open. Before the first pass, the time when the count began stands in for
  it: when the rules that first named the repository were written.

One pass of a repository runs at a time. It ends when a turn that names its note
ends or fails (`evt.bridge.turn`), or when the note is dropped (`evt.bridge.note`). A
note that is moved still waits. Issues that are opened meanwhile count for the next
pass, and if there are enough, a successful pass starts it. A tick during a pass
starts no additional pass. The monitor still records the automatic tick.

A failed or preparation-failed pass is tried once more after
`triage_retry_seconds` in `[coordinator.tuning]` (default 600). The coordinator
keeps the deadline in the pass record. If the retry fails, the repository
waits for the next scheduled tick.

`doc.coordinator.triage.<repo>` holds the last pass and the issues that count. It is
written before the note goes out. The note's ID is made from the ID of the event that
started the pass and the repository, so a redelivery sends the same note once, also
if the rules have changed since.

`doc.coordinator.counting` keeps when the count of each repository began: the time of
the rules that first named it, from their `evt.rules.changed`. No later rules or
restart move it. If an opened issue of the repository is read before that event, it
sets the time of the rules in force, for its own repository alone, and the event then
puts in the earlier time. That time stays if the event never comes or the hub no longer
keeps those rules. Once the event of those rules or of later ones is read, the time is
final, and `doc.coordinator.settled` lists the repository. Until then
`doc.coordinator.early.<repo>.<n>` keeps the openings from before the time that was
set, 1000 issue numbers to a document. Those from after the final time then count, and
the documents go. A time that an older coordinator set is not listed, so it is not
taken for final either.

The health check `triage` shows the seat, the figures and each repository's pass. It
warns if no seat or more than one has the role: then nothing is sent, and what
was counted is kept. It also names the note of a pass that is under way. If that pass
does not end, the way past it depends on its note (Ways out in the bridge's README):

- A turn has taken it: the limits in roles end the turn, or
  `hgl-ai bridge end turn TURN --reason TEXT`. `drop` is refused, and names the turn.
- No turn has taken it: `hgl-ai bridge override drop NOTE --at REVISION|none --reason
  TEXT` gives it up and so ends the pass. `move` is refused, as the note is the
  coordinator's. If a bridge has taken the note in, `hgl-ai bridge status` lists it with
  its `--at`, why it waits and what gets past that. It does not list a note that no
  bridge has taken in yet, as one sent while the seat's bridge was away: start that
  bridge, or `drop` the note by the ID that `triage` shows, with `--at none`.

`hgl-ai coordinator triage [--repo REPO] [--json]` inspects per-repository triage
state from `doc.coordinator.triage.*` (also accepting `triage` without the leading
`coordinator` group word, #5575). It reads `doc.coordinator.triage.*` via
`doc_keys` and `doc_get`, skips deleted or absent keys, filters by `--repo REPO`
when supplied, and sorts deterministically by repository name. Unreadable or
invalid documents are surfaced clearly without hiding other repositories.

Plain text prints a table of repository, state (`idle`, `in-flight`, or
`ended (<how>)`), seat, trigger, last pass timestamp, end timestamp, open-issue
count since the last pass, and note ID, sanitized via `redact::line`, or
`no triage state` when none match. Unfamiliar `cause` and `ended.how` labels are
normalized to `other` per `doc.coordinator.triage.v1`. `--json` returns
`{"triage": [...], "errors": [...]}` with each record's `revision`, `state`,
`in_flight`, `opened_count`, `opened`, and `pass`. It connects through the turn's
relay where set, else `[coordinator.hub]` or `[hub]` of the host file (live
turn-relay reads of `doc.coordinator.triage.*` also require bridge relay access;
tracked separately in #5587). `--request`, duplicate global flags (`--json`,
`--host-file`), duplicate or invalid `--repo`, and unknown arguments fail with a
usage error before reading files, standard input, or the hub.

### Asking triage for more work

The number of tasks in work follows the places and the allowance, with no person (#6826;
`src/dispatch/refill.rs`). It is off until the rules have a section `refill`.

**When.** A watcher looks when the rules, a reading, a binding, the pool or a triage pass
changes, when time alone changes the answer, and at least each `every_seconds`. Looks are
`accounts_look_seconds` apart (`src/watcher.rs`). Work is wanted if

- a preferred account is behind: the used percentage of its window is below the target
  times the part of the window that has passed. With a target of 60 % that is 30 % in
  the middle of the week. Only the bucket with that window and the scope `all` counts. An
  account with no such reading, or whose window was reset since, is not taken for behind;
  and
- the picker could place at least `least_free` further tasks now, with the implementor on
  such an account. It is tried with imagined tasks of each class, so there is no second
  count of places. Tasks that wait in the queue are placed first.

`doc.coordinator.refill` has the figures. `free` and `by_class` are of the whole fleet,
also of accounts that are not preferred, and stop at 256 for each class. `since` says from
when on work is wanted without a break. The watcher unit measures `places_empty` by it,
whatever became of the request.

**One request.** At most one is out in the whole fleet. It is a `note.triage` v2 with the
cause `refill`, for one repository, since a pass writes to one alone. The order is
`queue_priority`, without a repository that is frozen, only followed or has no room. The
note has the number of tasks, the most for each class, the labels that may be set, and the
tasks in hand of the repository with the files of their pull requests, up to `refill_files`
each. The request is saved before the note goes out, so a restart sends the same note. It
waits while another pass of its repository runs or is to be tried again. It is no daily
pass for `expected_work`, and `doc.coordinator.triage.<repo>` does not have it.

**The answer.** `evt.roles.refilled` ends the request if its note, repository, seat and
role are those of the request. The coordinator starts nothing by it: a released task comes
by its label event and the usual admission, and until then takes one of the free places. If
at least `least_free` are left, the next repository is asked at once. An answer with more
releases than the note allows ends the request too, and is not taken. A turn that ends with
no answer is tried once more after `triage_retry_seconds`, with a new note. A dropped note
is not. The bridge must publish the answer before the end of the turn.

**Too little.** Each repository is asked once in a round. If all were and places are still
free, the operator gets one `escalate` decision `refill-short` with the figures, what each
repository gave, and the issues that need the owner or the operator. The next one comes only
after the places were filled in between. A new round begins `every_seconds` after the start
of the last one, so this is also how often triage is asked while there is too little work.

**Settings.** The section is read at each look. Without it, or with `enabled` false, no
request starts and `since` is absent. A request that is out is finished, but its answer is
not kept: a new round begins when the section is on again. A section with a fault, or one
that is no table, asks for nothing, and the health check `refill` says why. It also shows the free
places and the note that is out. The operator ends a note that triage does not take as
that of any other pass (see "Triage passes").

| Key | What it sets |
| --- | --- |
| `enabled` | The switch |
| `repos` | The repositories that may be asked |
| `accounts` | The preferred accounts |
| `window`, `target_pct` | The usage window, such as `week`, and the target at its end |
| `least_free` | The least number of free places that starts a request |
| `most_tasks` | The largest number of tasks that one request may release |
| `every_seconds` | The time from one round to the next, at least |
| `labels` | The labels that triage may set |
| `unblock` | Whether triage may take `blocked` off |
| `stall_limits.places_empty` | How long places may stay empty (the watcher unit) |

Write the section only once `roles` and `bridge` know the cause `refill`: an older role takes
the request for an ordinary pass and gives no answer.

## The state of each account

`doc.coordinator.accounts` says for each account of the rules, and each model
that the mix offers on it, whether it gets work now, and if not why and until
when (#3904). Its contract has the fields, the words and their order.
`Pool::standing` (`src/standing.rs`) gives all that stands against a model on an
account: a sign-out, the hold, the limits and the usage. The picker refuses
where it gives anything, and the document states what ends last of it.

A guard's limit of scope `all` counts for every model of its login, and one of a
narrower scope for the guard's `model` alone (#6621). So the lowest stop of
scope `all` holds the whole account. A model with a guard of its own keeps to
that one's `max_age_s`, and one without takes that of the guards whose `all`
limit it is under.

A watcher (`src/accounts.rs`, by the loop in `src/watcher.rs`) writes the document beside the decisions, and only
when it says something else. It looks when the rules, a reading, a seat's
bindings, the pool, the list of sign-outs and spent turns or that of open binds
(`doc.coordinator.binds`) change, and takes the seats and the readings from the sets that
the messages use. It also looks
when time alone does: a reset, the start or end of a reservation, a hold's end,
or a reading that passes a guard's `max_age_s`. A look that fails is logged and
tried again after `accounts_look_seconds`, and neither stops the unit nor holds
up a decision.

- A limit that the vendor names with no window (`limit_reached`) is the spent
  window that the reading shows. If it shows none, no end is known.
- A model without a family is `off`: the picker takes it for nothing.
- A limit that control seats hold whole is `off`. One that a task's own workers
  hold is `full` here, since another task can get the place.
- An account on a host whose bridge gave no answer to a bind is `hold`, with no
  `until`: the picker gives it no new task. The detail names the host, as the
  health check `open-binds` does. A task that is listed for that host can still
  ask it again.
- `signed-out` is a login whose newest `evt.bridge.account` says so (#3917). It
  has no `until`: a person must sign in.

`hgl-ai coordinator accounts [--family FAMILY] [--available|--blocked] [--json]`
reads `doc.coordinator.accounts` (and `doc.rules.rules` for each offered model's
family) and prints a table of each account's family, host, state (`available` or
`blocked`), seats (`used/limit` or `used`), and reason, or structured JSON under
`--json` (#5495). It connects through the turn's relay where set, else `[coordinator.hub]`
or `[hub]` of the host file. Duplicate flags (including `--json` and `--host-file`)
and `--request` are rejected as usage errors before reading files, standard input, or
the hub. When `doc.coordinator.accounts` has not been published yet, it reports that
clearly and returns `{"at": null, "accounts": []}` under `--json`. `--family` reports
an error when `doc.rules.rules` cannot be read. Untrusted text and decode errors are
redacted and escaped with `redact::line`.

### Where each standing role serves

A standing role (controller, architect, designer, triage or any later one) has an ordered
list of places in its row of the rules: the row's own `account`, `model` and `effort`, and
then its `then` (#7216). The coordinator chooses the one that serves, by one rule for every
role with a v3 row, and by the figures and stops that hold a worker. The rule is in
`contracts/README.md`, "The places of a standing role", and in `src/place.rs`.

A watcher (`watch_places` in `src/place/serve.rs`, by the loop in `src/watcher.rs`) writes
`doc.coordinator.place.<seat>`. It looks when what `doc.coordinator.accounts` goes by
changes, when time alone changes it, and when a place is written. It needs the account of
no role, so it moves the controller while that cannot run.

| When | The role |
| --- | --- |
| A window has `standing.leave_pct` (5) or less of its stop left | goes to the first place with room and more than that left, else serves on |
| The place is spent, at its stop, signed out, held, reserved or over its limit | goes to the first such place, else to the first with room |
| No place has room | waits. The document and the event name the place that has room first and the time |
| An earlier place has room and `standing.return_pct` (20) left in each window | goes back, unless the controller asked for the place where it is |

- Both margins are settings of the rules. Between them nothing moves.
- The document names the place of the next turn. The coordinator stops no turn and sends no
  waiting note again: a note is addressed to the role, and the bridge of the new place
  takes it. That the bridge reads the document is its own part.
- A reading that is missing or too old is no room to go to, and no reason to leave. A role
  that is pinned waits for one.
- A pin or the controller's ask is one write, also where the rule had a move to make: no
  bridge sees a place in between. A pin to a place with no room, or with no reading, waits,
  also where the role is already. Where the account of that place has another host by then, the
  write follows it too, with the cause `rules`.
- A document that newer rules decided is not judged by older ones. They are read again.
- Each role counts in the limits of `accounts` where it serves, also for the workers. Its
  own place is not counted against it.
- Of the holds, one on the account or its host takes the room. Any other holds the role at
  each of its places, so it moves nothing.
- Each move, each wait and each end of a wait is one `evt.coordinator.place` and, but for
  the controller's own, one `note.place` to the controller. `untold` in the document names
  those that may not be out yet. After a restart they are looked up by their IDs, also of a role whose row is gone. Without one controller in
  the rules its note stays owed, and the role does not move until it is out.
- A list with a fault (an account or a model with no row, a place that stands twice) holds
  up its own role alone, where it is. The log names it.

`hgl-ai coordinator why --seat SEAT [--json]` shows where a role serves and why, its wait
and its pin, with the document's revision. No contract has its JSON yet: it is
`{"revision", "place"}`, where `place` is the document.

The operator pins a role to one of its places, with room or without, and releases it
(`override.coordinator.v3`, `src/place/asks.rs`):

    hgl-ai coordinator override pin-seat SEAT --account ACCOUNT --model MODEL --reason TEXT
    hgl-ai coordinator override release-seat SEAT --at REVISION --reason TEXT

`REVISION` is the one that `why --seat` shows. A release for another is refused, so a late
one cannot end a newer pin. While the outcome of either is not known the kit asks again, and
no refusal is given for it. The controller asks for a place by `req.coordinator.move`. Its
answer is kept in `doc.coordinator.move.<id>`, so the same request moves the role once. It too gets no answer while its outcome is not known.

## Live figures

`[coordinator.tuning]` of the host file. Every key is optional.

| Key | Default | Range | What it bounds |
| --- | --- | --- | --- |
| `history_reads` | 64 | 1 to 1024 | EVT places asked for at once while history is read |
| `review_search_limit` | 100000 | 1 to 10000000 | Stage assignments the judge tries on one path. Past it the review is escalated, and the reason names the limit |
| `round_evidence_bytes` | 1200 | 64 to 1200 | Evidence of one finding kept for a later round's note. `note.review.v2` allows no more |
| `contract_rounds` | 4 | 0 to 1024 | Author correction rounds per pull request for each of the designer’s read and the architect’s sign-off |
| `escalation_bytes` | 1024 | 64 to 16384 | Reason in an escalation's decision and note, or in the wait of a pin update's send-back |
| `review_value_bytes` | 128 | 16 to 16384 | A seat, model or other value, or a list of them, in the judge's text |
| `review_reason_bytes` | 256 | 16 to 16384 | One reason in the judge's text, such as a refused proof or a path's miss |
| `policy_id_bytes` | 80 | 16 to 16384 | An id quoted from review rows that are refused |
| `policy_error_bytes` | 512 | 16 to 16384 | The decoder's error for review rows it cannot read |
| `sendback_evidence_bytes` | 16384 | 64 to 65536 | One review's evidence, or its limitations, in a send-back's note, the author's text in a review's, and one receipt's findings in the review of a landed head |
| `sendback_note_bytes` | 262144 | 4096 to 1000000 | The send-back evidence budget in encoded bytes. Designer or architect feedback can extend it within the note limit. What is cut stays named by its EVT place |
| `lander_text_bytes` | 1024 | 64 to 16384 | The text kept from a lander's answer, such as a failed gate's line, a line or a path of the forge's refusal of a Ready, and each text of a worker's report to the controller |
| `land_ask_seconds` | 30 | 1 to 3600 | Seconds to wait for the lander's reply to one land request |
| `land_valid_seconds` | 1209600 | 86401 to 31536000 | Seconds for which the lander can take one land request, from each time it is sent. Longer than the day for which the hub takes a repeat for sent already, so that a later try is a new message |
| `land_retry_seconds` | 300 | 1 to 86400 | Seconds until a land request that waits for the lander is tried again. No other land request goes out while one has had no answer for less than this. A new value counts from the next wait |
| `not_run_tries` | 3 | 0 to 20 | How often work that was not run is asked for again before the controller is told, where the rules have no `stall_limits.not_run_tries`. The wait is the rules' or `not_run_wait_seconds` (see "Work that was not run") |
| `failed_turn_tries` | 3 | 0 to 20 | How often in a row a worker's failed turn is run again before the controller is told (see "A turn that failed") |
| `accounts_look_seconds` | 5 | 1 to 3600 | Seconds from one look at the accounts' state to the next, at least (see "The state of each account"), and the same for the free places and the places of the standing roles |
| `account_wait_seconds` | 1800 | 60 to 604800 | Seconds that an implementor's note may still wait for its spent account. Where the stated end is further off, the worker goes to an account with room |
| `refill_files` | 200 | 0 to 10000 | Paths of one task in hand that a request for more work names, at most (see "Asking triage for more work") |
| `forge_conflicts` | 0 | 0 to 1 | 1: the forge's word that a head does not merge sends it back by itself. Only with an adaptor that says so after the forge's check alone (see "Send-backs") |
| `seat_repeat_s` | 300 | 0 to 86400 | Seconds for which a reviewer's stated state stands for each repeat of it, by the events' own times. The next repeat routes the task again; 0 lets each one (see "A seat's state that comes again") |
| `document_reads` | 64 | 1 to 1024 | Documents asked for at once |
| `not_run_wait_seconds` | 60 | 1 to 86400 | Seconds before work that was not run is first asked for again, where the rules have no `stall_limits.not_run_wait` (see "Work that was not run") |
| `worker_stop_reminder_seconds` | 86400 | 1 to 86400 | Seconds before the one reminder for an unanswered worker stop |
| `override_request_seconds` | 300 | 1 to 86400 | Seconds that `hgl-ai coordinator override` waits for the answer, without `--wait` |
| `again_request_seconds` | 70 | 1 to 3600 | Seconds that `hgl-ai coordinator again` waits for the answer. In a turn the bridge's deadline counts as well (see below) |
| `ready_linux_weight` | 1 | 1 to 1000 | Relative Linux share for cross-platform Ready placement |
| `ready_macos_weight` | 1 | 1 to 1000 | Relative macOS share for cross-platform Ready placement |
| `step_tries` | 3 | 1 to 100 | Tries of one step of the operator or the controller while its outcome is not known. Each can wait `bind_seconds` |
| `step_retry_seconds` | 300 | 1 to 86400 | Seconds until such a step that is still open, or a bind that got no answer, is tried again |
| `step_reason_bytes` | 4096 | 64 to 65536 | The operator's reason in the worker's note and the decision |

The tuning health check reports both Ready weights. The coordinator's
placement handler takes the builder's eligible hosts and each host's build
and release test slot counts, including occupied slots and queued work.
It prefers hosts with room in both queues, then ranks by the higher of the
two projected loads relative to capacity and OS weight. It still chooses
an eligible host when all are busy. A named OS limits the choice.

Only a builder may ask `req.coordinator.ready-placement`. Its `env.about`
must name the repository, issue and head. At equal pressure
prefer fewer waiting jobs, then the author's host, then host name. The
reply gives the host and reason. It reserves no places. The builder checks
eligibility again before applying a choice.

An escalation can quote the judge's text, so its detail is cut by the two
`review_*_bytes` keys before `escalation_bytes`. For refused review rows, a
`policy_*_bytes` key cuts before `review_reason_bytes`. Raise each of them to
see more.

A command reads the host file of the place where it runs. If there is no
file, as can be in a turn, or no such table, the defaults apply. It names a bad
value, or a file that it cannot read, on standard error and uses the default.

In a turn, `again` goes by the relay, and two deadlines count. The bridge gives
the request 60 seconds on the hub, whatever `again_request_seconds` is, so a
longer wait gains nothing. The setting ends only the command's own wait. With
less than 60 the command can end with the outcome unknown and no request ID,
while the coordinator can still take the request. Keep it above 60 there.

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
short (see `for` above). Changes to the explanation keep the same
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

### A seat's state that comes again

A bridge states what each seat does now (`idle`, `busy`, `held`, `limited` and so
on) over and over (#4679). Of a seat that is no reviewer such an `evt.bridge.seat`
is done at once, with one read, by which the task's row comes to know of each EVT
that it had an event in. Only `limited` of an implementor looks for another account
each time (see the accounts above). For a reviewer it routes the task when it says something new: a
state, a hold, a binding number, a host, an account or a model. The times of its
turns are nothing new. A repeat can find that what stood in the way of a review or
of a closing note is gone, though no event says so. So it routes too, but only
once the last statement that was taken up is `seat_repeat_s` old, by the times of
the two events. The first statement in an EVT that was made again routes as well.
Any other repeat costs two reads. `doc.coordinator.seat.<seat>`
holds that last statement. It is saved after the route, so one that was cut is
taken up when it comes again. A binding that is written, cleared or released is
always taken up, and `cleared` removes the record.

### The designer's read of a contract

A change to `contracts/`, in a repository with units, needs the designer's read
before its last review, so before the only review of a one-stage path (#2693).
So does a change with a path that starts with an entry of `read_paths`, in any
repository (#5144). That is a list of the repository's row in the landing
settings, `github.gate.<repo>`, compared as `signoff_paths` is and over the same
paths. It adds to `contracts/`. Absent or empty, it asks for nothing. An empty
entry makes the file invalid. All below holds for both, also the rule's name. The
texts say "the change" where no contract is touched. Restart the coordinator after
a change of the setting.

It adapts `plan_item`, `review_note` and `decision_event` of
`crates/gh/src/routing.rs` and `routing/events.rs` at `9fb8f993`. The control
step is new. It is no reviewer kind and no receipt: it binds nobody and takes no
place in N. Earlier stages and the signoff do not wait for it.

Each visit of a head gets one `note.assign` to the designer's topic of the task,
then one `forward` decision with the rule `contract-read` that names the note.
The request is saved first, so a lost answer to either repeats neither. A new
head or another pull request gets a new request, and what came of the old one
counts no more. A change of the policy keeps the request.

The read holds by two events of one bridge that is not revoked:

- `evt.roles.done` of that topic, role `designer`, whose `about` has the task,
  `pr`, `head` and `step` of the request, and the ID of its note as `ask`. The
  note's text asks for these, and the lander requires the same. If it names a
  `note`, it is this one.
- the clean end of the turn whose `notes` has the request's note, at a later
  EVT place than the done.

| The designer | Next |
| --- | --- |
| has not finished | wait |
| sends `evt.roles.blocked` with the same `about`, `ask` or not | `sendback` to the author once the turn is over, unless a later done of the same turn lifts it |
| begins with `could not read` or `needs a human decision` | `escalate` after the turn ends |
| asks for further edits after `contract_rounds` author rounds | `escalate` with the round count |
| ends the turn without that done, or the turn fails, also after a `blocked` | `escalate`, with the text of the `blocked` |
| sends a `blocked` that is not from the bridge of that turn, or comes after its end | `escalate` with its text |
| is not configured, or not alone in its role | `escalate` |
| wrote part of the change, by the bridge's turns that can write | `escalate` |

Each `escalate` has the rule `contract-read` and goes out once the last review is
due. The request asks the designer to begin with `could not read` (or `cannot
read`) where that is so. The names of the runtime and the role can stand before it.
Any other `blocked` asks for edits.

The edits go to the author as findings do (#6151, "Send-backs" below), with the rule
`contract-read`, or `receipt-findings` where review findings or an architect's
objection go with them. If a send-back for this head was out before the designer's
turn was over, one more takes its place, with the edits and what else still stands.
The note can extend past `sendback_note_bytes` to carry the designer's or architect's full text
within the note limit. Other findings keep up to a quarter of the ordinary
budget when there is room after the designer’s text. A note with an excerpt names
the EVT place and the command to retrieve it. A note counts as one round when it carries the full feedback. For a retained
excerpt, the operator can retrieve the event with the command in the note.
The send-back and escalation decisions name the EVT place of the text. An escalation that cuts the designer's text marks the event with `Excerpt:` after the round count.

On the pull request, look for a comment beginning with `Designer contract read`.
Match the head and `EVT N` on its first line to the designer's reply,
`evt.roles.done` for `passed` or `evt.roles.blocked` for `blocked`. The
designer's masked text follows. Use the head in the comment even if the
pull request has since moved.

A later `done` in the same turn can lift a `blocked` reply. A successful
read opens the gate without a send-back or escalation. When either decision
cites a reply, use that reply's EVT position to find its comment.

A new head gets a new request. A Ready at the same head records one wait.
The designer’s count carries across heads of the pull request until a read passes.
Architect sign-off has its own count on the pull request and uses the same live
limit and escalation openings. A valid sign-off resets that count.

A last review that was asked for before the read held does not count, and is
asked for again, once: an answer to the early one that comes later asks for no
third. Its receipt can still take an earlier stage. The same holds for a first
review from before the read that a change of the policy makes the last.

The tests play the designer. The roles' part of the read is in `units/roles/README.md`
("Contract read"). The owner writes `read_paths` only when the coordinator, the
lander (#5145) and roles all serve it (`file.lander.landing.v1`).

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

## Send-backs

Slice 4 adapts the findings branch, `plan_item`, `execute` and supersession
of `crates/gh/src/routing.rs`, with `author_seats` and `current_seats` of
`state.rs` and the first lines of `verdict.rs`, at
`564092aba6cbcb1e934fbae7079941e4eb86914e`. `routing/class.rs` came with
slice 1. Bridge writers and lander events replace forge reads and comments.

Work goes back for findings in a receipt that answers a request of the
current visit, for an architect's objection at the current head (below), for the
edits of the designer's read (above), for a `BLOCKED` with failure `checks_failed` or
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
edits of the designer that came after it (above), and for what is found once a failed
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
none known, nothing goes back. A gate that failed later ran on a clean merge, so
then the statement counts no more. If the forge says later that the head merges,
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
  The bridge writes that run under the author's text (`stamp_ready` in
  `units/roles/src/note_send.rs`), and only a verdict that the coordinator kept proves it.
- A Ready by override, by a rule whose `needs` lacks `tested-alone`, or of another role than
  the implementor names no run, whatever its text says: the bridge may have added nothing,
  so a result in it can be the author's quote.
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

The objection comes first in the send-back note. Its full text can use space
beyond the ordinary evidence budget. Only the objection
that the note states can be disputed: some of its own text has to be there, and a
heading or the notice of a cut is not enough. So one with no text waits for a new
head, or for the architect's signoff. While a reviewer has a dispute to answer, such
an objection does not go back alone: the reviewer is asked first, and it goes back
once that answer is there. An objection received after review findings went back
is added in a replacement note. A newer objection to a head whose author already
has an objection goes back at the next Ready unless it answers the current sign-off request.
If the architect signs without being asked, that signoff counts, but a send-back that
is out stays until the next Ready or head. A signoff that the lander does not count
leaves the objection standing, so the next request names it too.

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
| `evt.roles.blocked` of a worker | `worker-blocked` | always, but for a refused commit of the implementor (see "A commit that was refused") |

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
`turn-failed-retrying`.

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
one note. A cut one is finished as an operator's step is (see below).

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
- a review that is still owed waits for the step `review` (see "Ask a reviewer
  again"). An `assign` goes to the implementor and does not restart it.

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

### Not ported

These v2 tests are not ported:

- `manual_sendback_carries_the_split_pr_branch_and_refuses_an_intervening_push`,
  `split_pr_verdicts_use_the_pr_tree_even_when_the_parent_has_the_exact_ref`
  and `a_verdict_follows_the_newest_handoff_into_a_reused_tree` choose a
  seat by branch and tree. A v3 task has one implementor.
- `approve_and_sendback_comment_on_the_forge_and_refuse_a_moved_head` and
  the `verdict.rs` tests cover forge comments and manual commands.
- `coordinator_drops_superseded_heads_and_retargets_reviews` and
  `retarget_picks_the_review_still_out_at_the_previous_head` came with
  slice 3's visits.
- The pre-check send-backs and the tests of `routing/checks.rs` belong to
  the screen's rules.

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
of any change goes out `land_retry_seconds` later: a lander that is down
costs one wait for a reply in that time, not one per change.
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
| `build_not_run` | a new step when its wait is over, or at once on a newer Ready of this head, a moved `main` or the operator's word. After the last try one `escalate` (see "Work that was not run") |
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
  `closed` where that record never comes (see "End a task whose merge has no
  record").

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

## Ways out

Each state in which the coordinator refuses, waits or stops, against the card in
`design/v3/3-contracts.md` (#4308). `step` stands for `hgl-ai coordinator override
step REPO#N`, and each takes `--reason TEXT`. `merge` stands for `hgl-ai land
override merge REPO#PR HEAD`.

| State | Way past it |
| --- | --- |
| No worker: N, a limit, the repository cap, an allowance, a hold, `start_labels`, no place in the queue, or the review plan | `step assign`, with `--account` to choose. Under a hold the note waits for its end |
| No worker: the issue has no class, or the mix has no model for it | the labels, or `hgl-ai rules set` |
| An open question to the owner holds the task | the answer, `hgl-ai thread close` for one that nothing will answer, or `step` for that one step |
| The worker is idle, blocked, or its turn failed or was refused | `step assign`, or the controller's `hgl-ai coordinator again` |
| The worker's account, model or login cannot do the work | `step assign --account ACCOUNT` |
| The worker's host is gone, with a turn, an owed push or an open bind there | `step assign --account ACCOUNT --over` |
| The worker's host is gone and a note waits there that no turn took | `step assign --account ACCOUNT`, with `--over` if a turn, an owed push or an open bind is there too. The note goes with the worker |
| The reviewer gave no receipt | `step review` |
| No reviewer can be picked, the reviewer's host is gone, the evidence conflicts, or the designer's read fails | a new head or other rules where that helps, or `merge` |
| The landing's ask ended, or its gate was not run | `step land` |
| The operator dropped this head's ask, or set its attempt aside and it had not landed | a new head, an ask by the owner or the operator, or `merge` |
| No row of the landing settings gives a gate, or the settings follow the repository | the owner's settings; for a gate also `merge` |
| The issue is closed and its pull request open | close the pull request |
| The forge's word on an issue or a pull request was lost, or a landing waits for it | `hgl-ai forge override read REPO N` |
| The pull request merged and the lander never records it | `step closed`, once the issue is closed |
| The task's document in state is behind or wrong | `hgl-ai state override rebuild KEY` |
| A seat document cannot be read | none here: it is the bridge's. It holds its own task alone, and `seat-documents` names it |
| The issue was opened again and the bridge does not clear the earlier worker | none here: the bridge clears it |
| A standing role has to stay at one place, or waits at the one that it is pinned to | `hgl-ai coordinator override pin-seat SEAT`, or `release-seat SEAT --at REVISION` |
| An event that the coordinator cannot get past, which stops every task | `hgl-ai coordinator override skip MESSAGE` |
| `blocked` with `unblock` | nothing writes this state, so nothing waits in it |

## An operator's step

`hgl-ai coordinator override step REPO#N assign --reason TEXT [--account
ACCOUNT [--model MODEL] [--over]]` starts one task, or gives its worker one more turn
(#3644). `hgl-ai coordinator override step REPO#N land --reason TEXT` asks for
its landing again (#3908), `review` asks its reviewer again (#3722, below), and
`closed` ends a task whose merge has no record (#4308, below).
Each sends `override.coordinator.v2` as the operator, the one identity whose
step is taken. `--id` names the request: the same one twice is one step.
`--wait` is how long the command waits for the answer
(`override_request_seconds` of the host file, 300 by default).

`assign`, `land`, `review` and `closed` are served. Every other step, the way
`unblock`, and an `assign` with `to`, `carried` or `wrote` are refused as not
served yet. Nothing writes the state that `unblock` clears.
So `unit.toml` does not list the contract in `provides`. Of v3 the ways of v2 are taken as
they were, and those of a standing role (see "Where each standing role serves").

| The task | The step |
| --- | --- |
| has no worker | binds one and assigns now, ahead of the tasks that wait |
| has a worker | sends one more `note.assign` with the operator's reason. Binding, session and branch stay |
| has a worker, and `--account` is given | binds that worker again, on this account, and sends the note there |
| has a worker with a note that no turn has taken, and `--account` is given | binds that worker again, on this account. The note that waits goes with it, and no other is sent |

`land` makes a new land step at the head that state shows, with no new review.
The review, the signoff and the lander's own gate still have to hold. It is
refused if the task is over, the change has moved, the lander still has the
ask, the operator dropped this head, or the review no longer holds. Its
decision is marked `override` and names the request.

Against a step that binds, these do not stand: N, the repository cap, account
limits and usage, a hold, an open question to the owner, `start_labels`, a
missing place in the queue, the label `bundled` and the review plan (room for
every review, by a reviewer who stays independent). The
command prints what was set aside, from the kit's record of the request, and
the decision's reason names it too. Where N is full, the repository cap is not
looked at. The candidate with the fewest against it is taken, then the order
of the mix. One on a host whose bridge does not answer a bind comes last. The task counts toward N from then on. A step that binds needs a
class, and an account and model that the mix offers: for that class, or for
any class if `--model` names the model.

If the newest fault that the lander found at the current head is a merge
conflict, the note of an `assign` is a `note.sendback` with `conflict.base`, in
each of the three cases (#3086). The base is the `main` of that refusal, also
where `main` has moved on since. The same holds where the forge says that the
head does not merge, with the newest `main` as the base, also with no Ready and
whatever `forge_conflicts` is (#4428). If the forge has not said so yet, `hgl-ai
forge override read REPO PR --reason TEXT` makes it state the pull request as it
is now. It can say so of a head that it still checks. The worker then merges a
`main` that does not conflict, and nothing else is held up.

A hold is set aside for the bind alone. The bridge starts no turn under it, so
the note waits until the hold ends, also for a worker that is bound already.

An `assign` is refused, with what stands in the way, while a turn of the worker
runs, while its last note is not over (`doc.bridge.note.*` has no end) and no
`--account` is given, and once the task is over. With `--account` such a note needs
no `drop` before (#7128): it keeps its findings or results, and the decision names
it. For this the step also reads what the bridges said since the last event in the
task's timeline, which state can have yet to fold. The operator's reason is then in the decision alone, and so are the head and the
base of a merge conflict that the step would have sent back. A bind that the bridge refuses refuses the step
too, and the task waits on as before. The row keeps the refused request and reason
so that recovering its wake gives the same answer without another bind.

The step is saved in the task's row before anything goes out, and its IDs come
from the request. A restart finishes it once. Its decision has the rule
`override` and names the request. If a bind has no answer after `step_tries`,
the command says that the outcome is not known. The bind stays open and keeps
its place in N and on the account. It is finished when the bridge states it, or
by the next step for the task, which is then refused and says so.

Without either, a timer tries it again (#3585). `doc.coordinator.steps` lists
each step from before its bind goes out until it is over. A watcher publishes a
`step-again` decision when `step_retry_seconds` have passed, which the
coordinator consumes to ask once more. No answer then holds up no other event:
the step waits for the next time. If the bridge refuses the bind, one `park`
decision says so, and the task waits on as before. Then the tasks that wait are
offered the room. The health check `open-steps` warns while a step has no
answer, and `why` shows each new try.

### An event that stops the unit

`hgl-ai coordinator override skip MESSAGE --reason TEXT` sets aside one message
that the unit cannot get past, which holds up every task. `unskip MESSAGE` gives
it again. The kit serves both, and its health check names the message.

### A worker on a host that is gone

`assign --account ACCOUNT --over` is for a worker whose host does not answer and
will not soon (#4308). The account is one on another host. By `--over` the
operator vouches that the first host is away. What it goes over is printed and
in the decision:

- **a turn that the worker's document shows.** The bridge of the new host writes
  the binding over it, and the turn's end as `displaced`. If the first host still
  runs, that turn can push until it ends;
- **a round end that the first host owes.** The next turn starts without it;
- **a bind that got no answer**, by rule or by a step. The bridge of the new host
  makes its number void, so it binds nothing if it still arrives. Then the worker
  is bound anew. If the first host wrote it after all, that step is finished
  instead, and the command says so.

If the step is refused after a bind was made void, the refusal names that bind.
A last note that no turn has taken goes with the worker, as without `--over`.

### End a task whose merge has no record

`hgl-ai coordinator override step REPO#N closed --reason TEXT` ends a task whose
pull request merged and which the lander never records, as after `hgl-ai land
override skip-merge` (#4308). It frees the task's place and tells each seat with
`note.closed`, as any end does. It states no landing: the decision is `closed`,
has the rule `override` and names the merge that has no record. If the lander
records the merge later, that corrects the end.

It is refused, with the reason, while the issue is open, while a pull request of
the task can still land, and once the task is over. It is served for a followed
repository too, since it starts and lands nothing.

### Ask a reviewer again

`hgl-ai coordinator override step REPO#N review --pr N --head HEAD --reason
TEXT` sends the review request that stands once more (#3722), for a reviewer
that ended its turn with no receipt, failed or is blocked. The same worker gets
a new `note.review` in the binding it has, for the same head and with the same
stamp. The text adds the operator's reason. A receipt for either note answers
the request.

It is refused, with the reason, if

- the open pull request or its head is another, or the newest Ready is;
- no review request stands for it, or it is not out yet;
- the bridge does not show the reviewer in the binding that was asked;
- a turn of the reviewer runs, or its last note is not over;
- the task is over;
- it has `--account`, `--model`, `to`, `over`, `carried` or `wrote`, which are
  not served yet.

A hold is set aside as for `assign`: the note waits until it ends. The order is
saved first, then the note goes out, then the decision, which has the rule
`override`, names the request, the worker and the note, and supersedes the
order before it. A cut one is finished by the same request, the task's next
event or the timer. If the note is not out by then, and the request it repeats
is gone, or a receipt for any of its notes has come since, nothing is sent, and
one `park` decision says so.

### Set aside a detached writer line

If the writer chain has a single detached line, an operator can allow review
of the current head with
`hgl-ai coordinator override step REPO#N review --pr N --head HEAD --set-aside COMMIT --reason TEXT`.
Use the detached tip reported by `why`. The override is scoped to that PR and
head. The decision records the operator's reason and names
the tip in `detached_writer_head`. Review routing still counts the families
of all the writers, including those on the detached line.

## Why a task stands where it does

`hgl-ai coordinator why REPO#N [--json]` shows a task's decisions as they were
published (`cmd.coordinator.why.v1`): trigger, rule, reason and candidates.
For a standing role it is `why --seat SEAT` (see "Where each standing role serves").
The command reads no rules and no task row, so nothing is decided again, and
it writes nothing. A task is its issue: the PR is shown apart from it.

Worker-stop decisions include a bounded quotation of the worker's message.
To read the retained message, run `hgl-ai coordinator turn-message EVT`, using the
trigger number shown by `why`. It reads the complete blocked report or the
message that ended the turn. Both come from the shared hub, including for turns
on another host. The trigger event must still be retained.

Where the turn's end names the parts of its complete message
(`doc.bridge.turn-message.<end>.<part>`), the command checks each part and joins
them. If one is missing or invalid, it shows the summary in the turn record and
a last line that names the part. An older end, or one whose message could not be
stored, has the summary alone. A last line marks a summary that was cut. For an
end that does not say whether it was, the command judges by the length. If a
read fails, the command fails too, and does not take the part for missing.

For each Ready build with a recorded placement, `why` also shows its ID,
current host and reason. It reads these together from the builder's record
so that a takeover supersedes the original choice. The command limits
concurrent build reads by `document_reads` and EVT reads by `history_reads`.

Two kinds of decision record the rules' revision, as `rules rN:` before the
reason: the orders of review routing (review, signoff, send-back, escalation
and the park of a pin update's send-back) and the land step. The others record
none, also where the rules decided them: an assignment (`queue-assign`) rests
on the mix, accounts and limits, and a candidate's tier on the tier rules. The
command shows them as they are and does not fill in a revision.

State's timeline gives the places of the decisions, and the place of the
task's own last event. It does not say how far state has read, so the command
reads each later EVT place, to show a decision that state has yet to fold.
That is one hub request for each event of every unit since the task's last
one, 64 at once, with the event's whole payload. A task that has been quiet
for long costs most, up to all that EVT keeps, which is 14 days.

A task without a timeline is unknown: exit 1. A decision that EVT no longer
has, that cannot be read or that breaks its contract is named on standard
error, and the others are shown.

`why.v1` has no field for the PR, the binding, the tier or the note. The text
form shows the PR and the binding. A v3 step's `--over` names no seat, so the
JSON leaves `over` out. `taken` is always empty: `doc.bridge.seat.v2` replaced
the document that held a release. `blocked` is `doc.coordinator.blocked.*`,
which nothing writes yet.

The command reads `[coordinator.hub]` of the host file, else its common
`[hub]`, as in the operator's file, and none of the service's other keys. The
program with no words, or with `serve` alone, is the service. The group with
no verb, `hgl-ai coordinator`, is refused.

It adapts `route list` and `route show` from `crates/hgl-ai/src/cmd/route.rs`
and the decision's fields from `crates/gh/src/routing/events.rs`, #2409's
sources at `564092aba6cbcb1e934fbae7079941e4eb86914e`. Differences: one task in
place of a repository or an ID, EVT in place of the routing stream, no
`--exceptions`, and no publishing. V2's sidecar test stays behind with the
sidecar.

## Health check

`hgl-ai coordinator health [--json]` (and `hgl-ai-coordinator health [--json]`)
checks what `serve` needs offline without connecting to the hub (#5532):

- `settings`: `[coordinator]` of the host file loads cleanly and `bind_seconds > 0`;
- `credential`: `[coordinator.hub]` credential file exists and is readable;
- `landing`: `coordinator.landing` exists and parses as `LandingSettings`;
- `tuning`: `[coordinator.tuning]` validated with the same rules as
  `Tuning::of_command`, warning when invalid or unknown keys fall back to
  defaults.

With `--json` it prints `health.v1`; without `--json` it prints
`coordinator <version>` and one line per check. It exits `0` when no check fails
(`ok` or `warn`), `1` when any check fails, and `2` on extra arguments,
`--request`, or duplicate global flags (`--json`, `--host-file`).

## Blocked tasks

`hgl-ai coordinator blocked [--repo REPO] [--json]` lists all currently blocked
tasks from `doc.coordinator.blocked.*` (also accepting `blocked` without the
leading `coordinator` group word, #5533). It reads `doc.coordinator.blocked.*`
via `doc_keys` and `doc_get`, skips withdrawn or absent keys, filters by
`--repo REPO` when supplied, and sorts deterministically by `(repo, issue)`.
Unreadable or invalid documents are surfaced clearly without hiding other
blocked tasks.

Plain text shows each task's `REPO#ISSUE`, revision (`rev N`, for
`coordinator override unblock --at REV`), item/host/seat/waiver when set, and
each reason (`code`, `reference`, `since`, `detail`, `clears`), single-line
sanitized via `redact::line`, or `no blocked tasks` when none match. `--json`
returns `{"blocked": [...], "errors": [...]}` with each record's `revision`. It
connects through the turn's relay where set, else `[coordinator.hub]` or
`[hub]` of the host file (live turn-relay reads of `doc.coordinator.blocked.*`
also require bridge relay access; tracked separately in #5569). `--request`,
duplicate global flags (`--json`, `--host-file`), and unknown arguments fail
with a usage error before reading files, standard input, or the hub.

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
