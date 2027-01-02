# Expected work, resuming and triage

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
It asks also while a review is open and no task waits, since this round alone
looks at each open review (#8273). It passes over one that is out and unchanged (#8287).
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
recovery if it was announced. Account allowance ends leave the series alone, and
so does a review that could not be prepared for a [superseded
head](not-run.md#a-turn-that-failed).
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
