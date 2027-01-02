# Coordinator

Slice 1 of #2409 moves the worker picker, rotation, admission and decision
from v2 at `9176d7662c1a0b140d9fd489eb2748e4d367b543`. Sources are
`crates/gh/src/routing/{worker,class,rotation,cap,cap/lifecycle,events}.rs`,
`crates/bridge/src/completion.rs` (failover) and
`crates/hgl-ai/src/cmd/gh.rs` (service and picker entry).

The kit runs the service. The host file supplies `[coordinator.hub]`,
`coordinator.bind_seconds` and `coordinator.landing` (the shared landing TOML).
`[coordinator.tuning]` supplies local figures. Live rules can override dispatch
limits, bind waits and follow settings (see [Live figures](docs/accounts.md#live-figures)).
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
clearing the step timer. The health check `task-documents` warns with the
wait record's age for each task that waits.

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
`question`, or if a question of any seat holds it (see [A question to the owner](docs/owner-questions.md), hgl-ai#4570),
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

An event looks at the tasks that wait for what it gives, and at no other (#8273):

| Event | Reviews that it routes |
|---|---|
| An end, a helper's finished ask, or a rule whose keys are all of `tasks_in_hand`, `dispatch_hold` and `fleet.open_prs` | Those that wait for a place, those with a pick that is not out yet, and those that are due with nothing out. Where a hold changed, also those that wait for an allowance or were told to the controller. A rule also moves a pin update parked by the pause, a hold or a limit of zero, unless more than that holds it |
| A landing | Those too, and each of its repository, whose main moved. For a train its first member alone does that. Each member routes the changes that waited for it in the landing group, but for one whose bind waits for its next try |
| A refusal by the lander | Its own. Each of its repository only if it names a main that is new |
| Any other rule, an allowance or a login that is back, and the regular round (`recheck-queue`, each `progress_seconds`) | Each open one, but for those that are out and unchanged (below) |

A task that waits for the issue that ends, as its worker said, is routed by each end at once.

A look at each open review passes over one whose request is out while nothing that its last
route went by has changed (#8287, `src/dispatch/still.rs`): its row, its seats, state's
document, the rules, main, what the lander's queue has of its pull request, the open
questions and the settings. It is routed in any case while its reviewer's account is
spent, signed out or held, while the lander's queue cannot be read, and while anything else
of it is due or waits for a time. Once an account is back that a reviewer of the mix could
not have at the last route, it is routed again: an earlier path of the policy can take it.
A change of another task alone moves no request that is out. This is kept in memory, so a
fresh process routes each review once.

The places that the reviews of the other tasks in hand claim are kept from pick to pick
(#8334, `src/dispatch/claims.rs`). Each pick compares what they go by with its own
reading, and works out those alone whose row, labels, seats, rules, review policy, main
or settings have changed. The policy is that of the pick's own revision of the rules. If
they are written while an admission reads it, both are read again.

What ends one after the other is one look (`src/dispatch/ends.rs`). Each end is folded as
it comes, and the last of those that wait in EVT offers what all of them freed, at most
100 places after the first. Until then it is owed in memory alone: a fresh process begins
with the regular round. Other rules look at once, for what is owed too.

A task in the queue whose last refusal still holds is judged from the reading, whatever
it waits for, so it costs no call to the hub and no save. Tasks that are alike in all that
a pick goes by (repository, class, risk, labels) share one. One that waits for an
allowance is tried in any case once an allowance is back and at the regular round: only
a new try asks for its next wake.

Each save of `doc.coordinator.pool` commits the current task and the set of open
archived tasks together. A cold reader or one that sees another writer's revision
loads only those rows. It reads ended tasks by name. A legacy pool gets its set
from a complete archive listing. Reopening checkpoints completed EVT ranges of
`history_reads` places, including skips, in the lifetime's own stream.

Retries refresh held builder and tester documents by original ask and Ready
fences by build. The first lookup loads the prefix. A retry cancelled before
sending leaves its budget intact. Each task has one wake at the earliest due
time. Repeated late replies and missing seat folds show the task, cause and
age per request in `land-asks` or `run-asks`. An open step reports a masked error
bounded by `step_reason_bytes` when delivery fails after a bind.

The other units' documents stay in memory too, in one held set of the kit
(`Hub::doc_hold`) for each of `doc.bridge.seat.`, `doc.state.task.`, `doc.state.pr.`,
`doc.owner.thread.`, `doc.usage.account.`, `doc.builder.build.` and `doc.tester.run.`
(#4861, `src/dispatch/held.rs`). Each reading
asks the set anew, and gets all that the hub had then: a set that is behind holds the
message up, and is never used as it was. A document is parsed when it changes. The open
pull requests, the tasks with a slot, the tasks with a worker that is not cleared and the
open questions are kept as lists, so no pick walks what is closed. After the first event a
message asks the hub the same number of times whatever the history holds. One thing still
grows with it, in memory alone: the kit gives a set whole, so the first look after a write
under a prefix passes once over its keys to find what changed. A snapshot has the cleared
workers only of a task with another worker in force, a reservation or the step itself.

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

## Ways out

Each state in which the coordinator refuses, waits or stops, against the card in
`design/v3/3-contracts.md` (#4308). `step` stands for `hgl-ai coordinator override
step REPO#N`, and each takes `--reason TEXT`. `merge` stands for `hgl-ai land
override merge REPO#PR HEAD`.

| State | Way past it |
| --- | --- |
| No worker: N, a limit, the repository cap, an allowance, a hold, `start_labels`, no place in the queue, or the review plan | `step assign`, with `--account` to choose. Under a hold the note waits for its end |
| No worker: the issue has no class, or the mix has no model for it | the labels, or `hgl-ai rules set` |
| The task waits for an issue, a thread or the operator, as its worker said | what it waits for, or `step assign` |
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
| The rules name no controller seat, or two, so an escalation reaches nobody | `hgl-ai rules set seat JSON`, with the role `controller` at exactly one seat. The health check `controller-seat` fails until then |
| A seat document cannot be read | none here: it is the bridge's. It holds its own task alone, and `seat-documents` names it |
| The issue was opened again and the bridge does not clear the earlier worker | none here: the bridge clears it |
| A standing role has to stay at one place, or waits at the one that it is pinned to | `hgl-ai coordinator override pin-seat SEAT`, or `release-seat SEAT --at REVISION` |
| A route fails for a fault of its own (not a hub error) | none here: it holds its own task alone (`on: "fault"`, owed by the operator) and retries at `step_due` (`Alarm` after `step_tries` tries) |
| An event that fails before the task's row is saved, or with a hub error | `hgl-ai coordinator override skip MESSAGE` |
| `blocked` with `unblock` | nothing writes this state, so nothing waits in it |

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

After these it lists each task that waits for something that its worker named, from `doc.coordinator.waiting.*` (#7240): since when, for what and who said it.
`--json` has them in `waiting`.
Where they cannot be listed, as through a relay without that right, a warning says so and the blocked tasks are still shown.
`why` prints the same line for its task.
See [What a task waits for](docs/waits.md).

## Pages

One subject, one page. A change edits the page of its subject.

- [The state of each account and live figures](docs/accounts.md)
- [The designer's read of a contract](docs/contract-read.md)
- [Expected work, resuming and triage](docs/expected.md)
- [Failures of a fixed main](docs/main-runs.md)
- [Landing requests](docs/landing.md)
- [Turns, commits and builds that failed or did not run](docs/not-run.md)
- [An operator's step](docs/operator.md)
- [A question to the owner](docs/owner-questions.md)
- [Review inputs and routing, the area of a change](docs/review.md)
- [Room: when a task gets a worker](docs/room.md)
- [Send-backs, disputes and objections](docs/sendbacks.md)
- [Why a task stands where it does](docs/standing.md)
- [The end of a task](docs/task-end.md)
- [What a task waits for](docs/waits.md)
