# Room: when a task gets a worker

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
the lists in force. An [operator's step](operator.md#an-operators-step) is not held to them.

A repository whose row in the landing settings says `followed = true` is not
served (#3110): another lander lands there. Its events are folded, and a landing
ends its task, but no task starts, no review, signoff or landing is asked for,
no review input is published, and an operator's step but `closed` and the controller's one
more turn are refused. Without the line
it is served. The health check `followed` names each repository of the settings
as `followed` or `served`, so a mistyped line shows as `served`. The settings are
read again for each message (see ["Review inputs"](review.md#review-inputs)).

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
