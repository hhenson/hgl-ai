# State

State projects EVT in stream order. It reads no notes and publishes no
task transitions. Run the service with `serve` and the kit's `[state.hub]`
settings. Read the fleet with `hgl-ai status`, a timeline with
`hgl-ai status REPO#N`, or a document with `hgl-ai state get KEY`.
The key may omit `doc.state.`. Use `--json` for structured output.
`hgl-ai state list KIND [--prefix PREFIX] [--limit N | --count]` prints the keys of one kind, one a
line, as `state get` takes them. KIND is `host`, `seat`, `unit`, `task`, `pr`,
`timeline`, `thread`, `usual` or `day`. PREFIX is the start of what follows the
kind in the key: `state list pr --prefix hgl-ai.` lists the pull requests of one
repository. With `--json` it is an array of `key`, `revision` and `value`, which
can be large for `thread` and `timeline`. Withdrawn documents and expired
timelines are left out. A document in several parts is listed once, and `parts`
in its value counts them.
`--limit N` gives at most N documents of those that are listed, N being one or
more. `--count` gives only how many there are, and with `--json` an object of
`kind`, `prefix` (empty without `--prefix`) and `count`. The two do not go
together.
`hgl-ai status [--repo REPO] [--state STATE] [--for WAIT] [--limit N]` lists
only the matching tasks, in priority order: `--repo` by repository, `--state`
by state such as `WAITING`, `--for` by `state.for` wait cause such as `owner`,
and `--limit` caps the returned task rows to a positive count after ordering.
Each option works alone or together. Hosts, seats, set-aside messages and
overrides are always all shown.
`hgl-ai status day [YYYY-MM-DD]` reads `doc.state.day.<date>` (defaulting to
today in UTC on the hub clock) and renders its summary lines; with `--json` it
returns the masked day document.
`hgl-ai status usual [REPO]` reads `doc.state.usual.<repo>` (or every
`doc.state.usual.*` when `REPO` is omitted) and renders usual durations per
step and unit; with `--json` it returns the masked document for one repository
or an array of documents across repositories.
`hgl-ai status hosts [--host HOST]` reads `doc.state.host.*` (or the single
`doc.state.host.<host>` when `--host` is given) and renders each host's power,
current-boot drain/upgrade state, active/live seats (excluding cleared and
released workers), memory, free disk (`unknown` when unmeasured), update stamp
and unreadable document count (including unreadable seats affecting load); with
`--json` it returns `hosts`, `unreadable` and `errors` with secrets masked.
`hgl-ai status seats [--host HOST] [--role ROLE]` reads `doc.state.seat.*`,
filtering by host and/or role, and renders each seat's host, role,
runtime/model, state, active turn, wait/hold and unreadable document count;
with `--json` it returns `seats`, `unreadable` and `errors` with secrets masked.
`status REPO#N` begins with a line on the task: its state, pull request, landing
and what it has cost so far, as usage stated it: the tokens, and the amount where
one is known. With `--json` the rows stay a list without that line; the figure is
`cost` in `hgl-ai state get task.REPO.N`.
Status lists set-aside message IDs and places without their bodies.
JSON output masks secrets and otherwise keeps every value whole.
`hgl-ai state health [--json]` (or `hgl-ai-state health [--json]`) runs offline
diagnostic checks without connecting to the hub: `settings` verifies `[state.hub]`
and the operating fallbacks in the host file. `credential` verifies that its credential file exists and is
readable, and `schemas` verifies that the built-in contract schemas compile cleanly.
With `--json` it emits `health.v1` JSON. `hgl-ai state health` refuses extra
arguments and `--request` with a usage error.
In a control seat's turn hub commands go by the turn's relay and read no host
file (hgl-ai#3672), while `state health` always runs offline against the local
host file. The bridge refuses `state override` there.

`hgl-ai state override rebuild KEY --reason "..." [--thread ID] [--id ID]`
folds one document again, or a whole thread or timeline ("Recovery and limits",
below). `skip` and `unskip` take a message ID. Without
arguments it lists the ways. The hub takes the request from the operator's
identity alone. If no answer comes, ask again with the printed ID.

A task is in the queue only with the label `ready`. `priority` only orders it
(hgl-ai#3604); in v2 it was enough alone. `claimed`, `blocked`, `needs-owner`,
`pr-ready` or `bundled` keeps it out: a bundle's member is worked in the bundle
(hgl-ai#4551). The label `bundle` sets `queue.bundle: true`; an issue with both
labels is a member (hgl-ai#4582). A stored row changes at the task's
next label event, or by `override rebuild`. A reopened issue is queued by the
labels it kept, since the forge sends no label event for them (hgl-ai#3651).
The reopen also removes `landed`, which tells of the task's present lifetime
alone; the timeline keeps the landing (hgl-ai#3711). An opening after a landing
is a reopen also with no closure between them, since the forge states none from
while its adaptor was away. So the forge's override `read` of an issue that a
landing left open queues it again, if its labels allow that. A full read
("Start", below) folds the stored rows again. That corrects issues reopened earlier, and
can queue one left open by a landing that the forge stated as opened before
hgl-ai#3716: close it, or take off `ready`.
The description of `landed` in `doc.state.task.v3` does not yet say that a
reopen removes it. That is a follow-up in a contracts change of its own: rule 1
of `units/README.md` keeps a unit and the contracts out of one change.

A task's wait on a question ends at its answer, or when the operator closes
the question with `hgl-ai thread override close` (hgl-ai#3853). That holds also
where another task asked the question. A later block on a question that is over
starts no wait (hgl-ai#8338). A question that its asker withdrew ends the wait at the
coordinator's `wait-thread-over` decision, which rests on the owner unit's record
(hgl-ai#8478). The withdrawal itself does not, since the owner unit can refuse it. That
decision comes only for a question that a worker's `waits_for` names. Closing an unanswered native
worker question sends the asking seat one `note.answer` with `closed=true`.
The bridge starts a turn. There is no `evt.owner.answer`. Closing an answered
question or a conversation sends no such note (hgl-ai#5240, hgl-ai#5359).

When a build, a test run or a landing's gate was not run, the task's
`state.detail` says so and why (hgl-ai#4032). The text is the reason of the
coordinator's `not-run` decision, whose `trigger` is the EVT place of the
report. It stays as long as the wait that the report began. Until that
decision comes, the report's own reason is shown. `status REPO#N` shows the
decision's reason in its line. The line of an `escalate`, `block` or `park` has
its reason too (hgl-ai#5125).

The operator can ask for a build with no seat. Its end ends the task's
`progress`, and a `not-run` of it starts no wait: no seat waits for it, and no
later event would settle that wait (hgl-ai#7401). While it runs the task is
`BUILDING`, also where nobody works on it: `evt.builder.progress` does not say who
asked or why. After it the task is as before, `QUEUED` with no `queue` where it
was not in work.

Such a build can be of a pull request that has no issue. Its task then has the
number of the pull request. The forge states no `evt.forge.issue` for that number,
so the task is `DONE` while the pull request is closed, merged or landed. Its opening
again undoes that alone: a task that also ended otherwise stays `DONE` (hgl-ai#7432).

A control seat's turn whose `can_write` is false, such as the controller's on an
escalation, is not work on the task: the task keeps its state, `waits` and
reason until something else changes them. A wait for that turn itself, such as a
sign-off, stands until the turn ends or its verdict comes (hgl-ai#5125).

While the bridge calls a seat `waiting`, an ask of it for a build or a test run
has no answer, and an `assign` for that seat waits. `waits.detail` then says `an
"assign" waits behind an unanswered ask`, and the line of `status` says `(assign
waits)` (hgl-ai#4213). `state.detail` keeps the reason, in which each quote has a
backslash, so no reason reads the same. The event does not say
which ask it is, so with no report of the work `state.for` is `turn`. An `assign`
that binds the worker again gives no note ID in its decision, so it is not shown.
The start of a worker's turn with an `assign` ends the waits of its asks: the
bridge admits one only when no ask can still have an answer. It judges by the
records of the work, so the first report of such an ask can come later, and no
event names the ask. After such a turn the bridge's `idle` ends each wait of the
worker, since an idle worker awaits no work: the state of its seat, or `idle` in
the end of its last turn. As the contract asks, a turn event with `idle` that is
no worker's clean end with a note is refused, and one in an older index is left
out of a full read. A report then starts no wait until the bridge says
`busy` or `waiting`, or a turn starts. `limited`, `held` and `stopped` say
nothing of asks and change nothing here. One gap is left: a late report starts a
wait while the worker awaits another ask, until the next `idle`. To close it the
bridge has to send the IDs of the asks that an `assign` ended. The description of
`waits` in `doc.state.seat.v2` does not yet name these ends. Both are follow-ups
that begin with a contracts change.

When a landing is refused for a clash with main (kind `CONFLICT`),
`state.detail` is the refusal's `line`. Any other refusal but `build_not_run`
gives its `failure` (hgl-ai#4447).

A `park` that states its cause in `for` gives that word to `state.for` and to
`change.for` in the timeline. Without it the task waits for the owner, and so it
does with `for: review` while it has had no Ready (below, hgl-ai#7498). The
same events end the wait whatever its cause (hgl-ai#3880). An automatic
`queue-assign` park also ends when the labels remove the issue from the
queue. On re-entry a park must come from the current stay in the queue.
A `queue-bind-refused` decision ends the earlier admission wait even though
the bridge accepted no worker. State uses the offer’s trigger to ignore a
late refusal after a new pause. Other waits keep their original place.
An owner question survives withdrawal. Only a newer offer can replace the
coordinator’s question park. During a dispatch pause
the task waits for `hold` with `state.paused` true. The timeline row marking
that change carries `paused` too. Both forms of `status` say `paused`, distinct
from an ordinary `hold`, a full pool (`room`) and an `owner` wait (#5874).

A task waits for `review` only once it has had a Ready since it began or was opened
again. Without one, a review request or a reviewer's binding is no wait and ends no
block, and a park for `review` waits for the owner. A turn that ended blocked after
the last Ready is shown before a review, until that block ends; a park is not. A
`held` seat is a wait for `hold` only while a note or a binding of the task waits for
that seat. So `held` and `idle` after a turn's end change nothing about what the task
waits for, nor since when (hgl-ai#7498).
The `detail` of a worker's block is the word `blocked`, or the coordinator's reason
once it escalates. While the issue has the label `blocked`, it is the text of the last
`evt.roles.blocked`, also after that wait has ended with nothing else to wait for.
A Ready that is newer than the note ends that. A later park keeps its own reason.
A wait for `owner` has `state.origin`, since the detail can read the same for both (hgl-ai#7586).
It is `report` for a block that was reported, also once the coordinator has passed it to a control seat, and where only the label is left.
An escalation is matched to its block by its `trigger`, so a newer block in between changes nothing about that.
It is `decision` for the coordinator's own block, park or escalation, and for its escalation of a report that names no seat (`to` is null): that one is the owner's.
A change of the origin alone keeps `since` and `place`, as a change of the detail does.

A worker's `evt.roles.blocked` that names issues in `waits_for` makes the task wait for
`change`, with each as `repo#number` in `state.detail`, also under the label `blocked`
(hgl-ai#8003). The wait is for the `owner` where the event has an `ask` or the list names
a `thread` or an `operator`, since the owner then has something to do, and where the list
names no issue. An entry of an unknown kind is shown as `other`. With one, the detail of
an owner's wait lists every entry too, a thread by its ID and an operator's action as
`operator`. Where the names do not fit in the 200 bytes, the detail has as many whole
ones as do, the shortest first, and then `and N more`. A list that fails a reader check,
or from a seat that is no worker, does not count. An `escalate` of the event makes it a
wait for the owner, with the escalation's reason or, under the label, the note's text.
The answer, the close or an accepted withdrawal of a question takes that question off the list. The task then
waits for what is left, so for `change` where that is issues. Where nothing is left it
waits no longer for that event, also under the label `blocked`, and where the event or
its `escalate` comes after the question ended. An event that starts no wait leaves an
earlier one as it is, with the text of its own event under the label. An `escalate` of an
earlier event than the one waited for changes nothing.

`evt.roles.blocked` with `commit_refused` makes the task wait for `change`, with
the rule, file and line in `state.detail` (hgl-ai#4243). Of several it gives the
count first, then as many as fit in the 200 bytes of the detail. The end of that turn
starts no wait for a push, though its round end is owed: the same files would
be refused again. A round end that the bridge then runs alone states its refusal
only where none is known, such as after a restart. The
coordinator's `escalate` of that event leaves the wait as it is. A block for
another cause is shown first, and the refusal again when that one ends. What
unblocks the task ends both. The refusal's wait also ends when the round end of
the refused turn is done.
An owed end with no `end_head` left its work uncommitted, such as a commit that
another Git process held up. It waits for `change` too, with the reason of its
`ending` or else its `error`, until its round end is done. After a restart it
waits for `push`: the bridge runs that round end alone, and no commit was tried.
If that run is refused or fails, the task waits for `change` with its reason.

`doc.state.usual.<repo>` says how long each step usually takes: the median of
its last durations, over all tasks and for each `unit:<unit>` label that the
issue has when the step ends. A new detail alone ends no step. A duration is
between the times at which the hub took two events. The index keeps them, so a
backlog or a replay gives the same figures. Past `usual_bytes` (512 KiB by default) the rows of units whose
last duration is the oldest are left out first, and of those that one event gave,
the first by step and unit name. A row left out is kept, and a new duration makes
it one of the newest. The rows over all tasks are left out last. Read it with
`hgl-ai status usual [REPO]` or `hgl-ai state get usual.REPO`. `override.state`
does not take this key for `rebuild`: a full read folds it again.
A row shows the last 50 durations by default. `usual_durations` can set it to 1
through 50. State republishes the summaries when their rules change. The fold
keeps the last 50 durations, so changing the displayed count needs no full read.

`doc.state.day.<YYYY-MM-DD>` has one line for each release, landing, deploy and
changed rule of a day in UTC, by the time at which the hub took the event
(hgl-ai#3950). A landing has its task's headline as of then, else its issue's
title, else the pull request's number. A version of a unit has one line a day:
`hosts` are those that have it by the last event of that day: a host leaves the
line when it takes another version, and comes back when that one is rolled back.
The text says where it was rolled, and gives each roll-back with its reason. A change of several rules has a line for each key. At 2,000 lines or
512 KiB the oldest landings are left out first, then the oldest other lines.
Read it with `hgl-ai status day [YYYY-MM-DD]` or `hgl-ai state get day.2026-12-22`.
A day that began before `event_keep_days` (14 days by default) is left as it is: a rebuild refuses it
and says why, and a full read does not write it again. Only a missing document, or
a later event of that day, is still written. `override.state` does not take a
day's key for `rebuild` yet, so for now the command refuses every day. That is a
follow-up in a contracts change of its own. Until then a full read folds the
newer days again.

An issue text, comment, review or finding whose event has `wire_cut` was too
large for one message (hgl-ai#3080). The thread then has a fixed sentence as its
`body` and the mark `wire_cut`, and nothing of the text, also not from before the
edit. The next whole body removes both.

A comment made on a pull request has its number as `pr` in the thread
(hgl-ai#7217), from `about.pr` of its event. One without `pr` is not proved to be
on the issue: an older fold did not keep it. A full read fills it in. An edit
without `about.pr` follows the comment's other events, in either order. So does a
deletion without it. Until an event names the pull request, such an edit counts as one
of an issue with that number. That event then folds again from before the edit, as a
late link does ("Start", below), with the review that it names, and a task that only such
edits had made is withdrawn (hgl-ai#8180). A comment and its edits are of the task that
its review is of, also where the review comes last: state then folds again in the same
way, so that all their rows are in one timeline (hgl-ai#8419). A deletion that comes
before its comment leaves no mark in the thread.

The task's `headline` is from its newest Ready that states one (hgl-ai#3881).

The queue follows `doc.rules.v2.queue_priority` within each priority class.
For equal creation times outside that list, v2 used `github.repos` order.
The rules contract lacks that order, so ties use repository name and issue
number. Per hgl-ai#2391, a fresh assign or sendback after landing takes
a new slot, even when the note names the landed head. This supersedes the
older slot wording in `doc.state.task.v1`.

## Source

Copied and adapted from v2 commit `96f595fd1f04a002f9e6fa3b825232375ef8ba10`
as split in hgl-ai#2391. All paths below are relative to the v2 source tree.

- `gh` table and pipeline rows become PR documents. Forge events supply
  observations and explicit task links. Lander supplies the gate result.
- `gh` tasks, routing capacity and lifecycle, state joins, backlog and
  coordinator publication supply the task fold, replay and conditional writes.
- `bus` host and power records supply the fleet view. `forge` backlog order,
  `hgl-ai` state commands and `proto` redaction supply the read side.
- The event projector, unit history, timeline and editable thread are new.
  The kit owns transport and conditional writes. The contracts supply wire types.

For #2669 the same port keeps the table and pipeline tests. No tests were
omitted from #2391. Typed requester and ask matching has no v2 source.
State reads built v1 to v4 and verdicts v1 and v2. A v2 verdict of a Ready
counts only once State has seen the build that it names, for the same ask, and
only if its `head`, `base_sha` and `tree` are those of that build. A verdict
with neither `base_sha` nor `tree`, of a head alone, is not compared by tree.
One that comes before its build takes effect right after the build, unless its
ask has ended by then (hgl-ai#7392). A name selects a control seat. Worker and
topic results use the kit's seat parts. Only the request envelope ID correlates
a result with its ask, within that seat and task.
A result of any version ends the progress of its build, also progress that is
delivered after it. A compile-only v3 that passed is `compiled` in the timeline
and no test verdict. When a pull request closes, builder progress that names it
ends on every task, and stays ended if the pull request opens again. Other builds
go on (hgl-ai#7383).

The seat document shows one wait. The newest outstanding retry takes
precedence, followed by the current bridge wait and then a test handoff.
The wait of a `limited` seat is on `seat`: the arms of `waits` in
`doc.state.seat.v2` refuse `account`. Its `detail` names the account and the
fullest window of its last `evt.bridge.account`, with the window's reset.
That is not the end of the wait. The bridge can stop a seat at a limit of the
rules, below 100% and in another window, and `evt.bridge.seat` does not say why.
Replay retains the other asks. A release verdict ends its test wait.
Recovery can publish an older start late. State compares distinct stored
start stamps from one tester first, then matching run starts in EVT order.
A newer active verdict settles an earlier stop even while publication of
the verdict replaced by the stopped attempt is pending.
A result with `retry_of` is an attempt of its own (hgl-ai#2887). It takes the
place of the run it names, whichever of the two arrives first, also in a pull
request's gate wait. In a chain of retries the last one stands, in any order.
`gate_replaced` does not list a retried run. A tester that
omits the link on `again` is still read: if the starts cannot distinguish
the runs, state favors the stop of `again` over a fresh stop, then uses EVT
order for stops of the same kind.

Named and custom tests need a matching admitted test note. After a fresh
build, the ask alone is ambiguous. State joins the tester's `test-<run>`
note ID to the run start and keeps the wait without matching build evidence.
When a topic admits a test delivered to its control inbox, the run's
asker selects the requester. Settling a control wait this way requires
the same task, ask and build, and a delivery sent by `tester` or
`tester.<host>`. Typed topic waits remain independent.
The admitted note of an author's own build or planned test that did not run
ends the wait of that attempt (hgl-ai#8306). Its ID, `build-<id>` or
`test-<run>`, has to name the attempt that the wait shows. So a replay, or the
note of an earlier attempt or ask, leaves a newer wait. A custom test has no
verdict, so the note of another run of the ask ends the wait of a stopped one
too, where that run has an `ended` and so a result. Which of them is later does
not matter: the bridge admits only a result that ends the ask, also where
another retry stopped. After a stop with `replaces` the ask can wait again, so
the wait stays until its own note or the bridge's `idle`. A report that comes
after the admission of its note starts no wait. It ends another stop that is
shown only if it names that one in `retry_of`, or if the same host started it
later.
A helper's done does not deliver the report to its requester. A topic
can answer a legacy control ask when the report's bridge delivery proves
the original inbox and the admission identifies that exact ask.

A close that the bridge runs again starts with no notes. State takes that
start only from a worker or topic whose last admission was its task's
closure, and admits nothing again. The turn of a `ready` override starts with
no notes too: State takes it from an implementor that runs no model and writes
nothing, with the request in `override`, and it admits nothing. A wrong-branch
Ready `mend` (`evt.bridge.turn.v3`) starts with no notes too: State takes it
from an implementor worker that runs no model (no `runtime` or `model`,
`family` null) and writes nothing, with the refusal in `mend`, admits nothing,
and does not treat it as a repeated close. `mend` is refused on v2, on
`round-end-done`, with non-empty `notes`, or with `note`, `trigger`,
`override`, `from_turn`, `runtime`, `model`, `can_write`, a non-null `family`
or another seat or role. Any other start with no notes is refused.
Follow-up to hgl-ai#3775, which changes `units/state/` only: the bridge's
README and the comment on `state_reads` in its `tests/contracts/workers.rs`
still say that State sets this start aside. Correct both, then remove this note.

An `evt.watcher.stall.v9` or `.v10` that breaks one of its contract's reader checks
is refused. v2 has none and stays readable for replay; v4 and v6 were dropped under the
operator's ruling on q-052b1bbf. v10 stands alone: it has every kind of v9 plus `key` and
`wait_overdue`, whose timeline row names `on` and the debtor.

An `evt.coordinator.decision.v2` that is a `park` with `for` is refused where it
names a seat in `to`, or has a `worker`, `binding`, `tier` or `override`.

One with the action `alert` and the rule `main-failure` names a repository and a
head, and no task. State takes it and changes no document of a task or a pull request.

## Start

State saves its picture after each `save_events` events (1,000), and after a full read
(hgl-ai#4400), but at most once in `save_minutes` (10; hgl-ai#8410). The first save of a
process does not wait. So a start reads little more than the events of that time. It takes
the saved picture and folds the index entries after it. It lists the names of all entries,
without their values, to see that none before was added. Old events that are in parts count
by what the mark says of them.
`doc.state.picture.head.<fold>` names the parts of the picture and the digest of each.
They are in numbered slots, `doc.state.picture.<fold>.<n>`. They are private, and a
copy: without them only time is lost. The saved picture is far smaller than the index, but
it grows with the history too: it keeps the ID and place of every event, and what is known of
each note. A start loads all of it, and the names of all entries.

Each fold has its own saved picture (hgl-ai#7282). The fold is 16 digits of the digest of what
decides how a build folds: its fold sources, the schemas and the kit's `hub`,
`hub/seat`, `clock` and `way`. A build reads and writes the picture of its own fold
alone. A save keeps that one and, of the others, the one that reaches furthest, and
removes the rest. So a way back to the build before resumes that build's picture and
folds what came since. A fold that has no picture reads everything. A `skip`, an
`unskip`, an event given again by one, and a `rebuild` end the pictures of every fold: each begins an `epoch` in the
writer's document, `doc.state.event.writer`, and a picture holds only in the epoch in
which it was saved. A build that knows no epoch drops it, which ends them too.

A save writes only the parts that changed, each into a slot that the last head does not
name (hgl-ai#8060). So the last whole picture can be read until the next head is written,
and the slots are used again: their number is at most that of two pictures of each kept
fold, whatever the number of saves. A fold that is dropped has its slots removed.
From an hour later on a save looks at them again, until it finds none, for what a save of
that fold still wrote: such a save looks each minute whether its head still stands.
`doc.state.picture.folds` says which folds have slots, and how many, so no save lists the
parts: for a list the hub looks through its whole store.

The bucket keeps five revisions of a key, but a removal takes all of them and leaves only
a marker. So a save never writes over a text (hgl-ai#8410). After its head it empties the
slots that this head does not name: the text is removed, and a document `{}` takes its
place. What a save or such a cleanup that was cut short left is removed by the next save,
before it writes a part. So a kept fold has one picture in the store between saves, at
most two during a save or after one that was cut short, and no old text. This needs no
right and no bucket that state did not have: it removes its own documents, each at a known
revision.

A head says `saving` from the begin of the next save to its end. A save that finds this, or
no head that it can read, comes after one that may still write. It first gives every free
slot a new revision. A text is only ever written over `{}`, at a revision that was known
before a look at the head. The other save knows only the old ones, so it can write no text any
more, and at most leaves an empty slot.

A part is compressed with zstd. Copies for late links (below) are saved as what
differs from the next later copy, and the last one from the picture: the tasks, threads and
documents that changed, and a patch of the rest. On a made-up history of 5,000 tasks and 6 copies
with 150 events after each, the parts took 65.0 MB before and 1.6 MB now, and without
copies 9.7 MB and 1.2 MB. So the copies stay in the saved picture: for a third more, a
late link after a start needs no full read.

A saved picture takes at most `picture_bytes` as stored, 1 GiB, its copies included. Above
that, or where its head would be too large for a document, the oldest copies are left out
of it, with a warning in the log. They stay in memory until the next start. A picture that
does not fit without copies is not saved: the last one stays, and health says why. Starts
then read more and more. Where the bytes are too many, raise `picture_bytes`. Where the
parts are too many for the head, no setting helps, and the build has to change. Each save
logs its size, the bytes that it wrote and the number of copies.

Builds before hgl-ai#8060 named a part by its digest. After one of them was the writer, one
save lists what is there, a day after the claim that followed. Such a build looks at
nothing while it writes its parts, so the list waits until its process has surely ended.
The names go into `doc.state.picture.left.<n>`, 10,000 in each. The saves after that remove
what is named there, but for what the kept picture of such a build names: that goes with
the picture. A removal that is cut short goes on with no new list. There is another list
only where the list itself was cut short, or another writer or a save beside this one wrote
during it, or a `left` document is lost. A writer tells that such a build came in between by
`parts` in the writer's document, which that build drops. The day then begins again,
and until the new list nothing that an earlier one named is removed. Such a
build keeps a picture with slots as one of another fold.

Two folds can write a document otherwise. So the picture also has a digest of each
document as its fold left it. Where another build wrote last, a start compares every
document with that, which reads the documents and not the index. One that differs is
written again if the picture or a later event gives it, and otherwise state reads
everything. So a way back reads the history only where the other build left such a
document. The comparison is due until a picture is saved after it.

A new pull request can have events before the one that names its task: the forge
states its reviews before its opening. That late link decides who owned those
events (hgl-ai#4445). Before the first event of a pull request without a task,
before an edit or deletion that is the first event of its comment and names no pull
request, and before the first event of a comment whose review is still to come, where
the pull request has had several tasks (hgl-ai#8419), state keeps a copy of the picture
in memory, for the last 8 of them. It shares the tasks and documents that do not change.
The copy for a comment goes once its task is settled. The link then folds again from
there: the events of that pull request, and whatever came between. The result is that of
a full fold, and the saved picture stays. If the picture was saved in between, it
is saved again. With no copy, such as after a restart, the saved picture serves in
the same way if it is from before those events.

A result that a build of state refused is not in the index, so nothing there ends the
build. At the end of a full read by the writer, state looks at each build that still runs
by the index (hgl-ai#7432). `doc.builder.build.<id>` says whether it has ended, and EVT
has its result by the ID `result-<id>`:
- A result that state takes now gets its entry at its own place. At the end of EVT it must
  be one that state's consumer has acknowledged: any other is still to be delivered.
- Where state refuses the result again, or EVT has none and the record says that the build
  has ended, there is no entry. The end is then folded after the last event before it, and
  keeps its own time: the hub's time of the result, or `ended_at` of the record. A record
  without `ended_at` counts from when it was last written. Progress after the end is late
  and does not move it. Ends after the same event are folded in the order of their times.
- A result or a record that names another build counts as none. With no result and no
  record that says that it ended, the build goes on.
- A result that a skip leaves out does not end the build, and then its record does not
  either. An unskip gives the result again.

The history is then folded once more from memory. After a new entry the saved picture of
another fold does not fit the index, so a way back reads everything once.

A start from a saved picture looks too, and reads everything if a build has ended. With no
result in EVT it does so only 14 days after the end, as long as EVT keeps an event: until
then the builder can still publish it. A reading beside the writer does not look, so the
start that takes its picture over does.

A full read of the index takes minutes. State does one when

- its fold has no saved picture: a roll that changes the fold still reads
  everything the first time, and mends old rows by that;
- another build wrote last, and left a document that differs and that neither the
  saved picture nor a later event gives;
- a `skip`, an `unskip` or an event at an earlier place changes what earlier
  events mean;
- a late link names the task of a pull request whose first events are before
  every copy: more than 8 others without a task came since, or state started or
  read everything since, and the saved picture has them already;
- an event shows that a comment is on a pull request, and no copy is left from before
  the comment's first edit;
- a review gives a comment that came before it to another task, and no copy is left from
  before the comment's first event, or a start has both still to fold;
- a late link of one head moves an event from one task to another, and state
  has not read everything since its start: the old task can have documents
  that only a full read finds;
- a turn, a decision or a notice after a late link contradicts the notes known;
- a build has ended that the saved picture has running, as said above;
- the saved picture does not fit: a part of it is missing, or the index has
  another event in what it covers;
- a `rebuild` was asked for: it reads everything, and so does the next event, or
  start, which corrects every document. This is how to ask for a full read.

Each writes one line to the log, `folds the whole history again`, with its reason
and the event that caused it.

The service answers `health` while it starts. Alone it publishes `up` only once the
start is done, so `deploy` waits for that and takes no version that cannot
restore its picture or open its consumer of the events. The check `picture` fails until then. Its detail counts,
as `picture: reads its history: 12800 of 72007 events read`, and gives the reason
of a full read. A start that works
gives another detail from one ask to a later one, and one that hangs gives the
same. Three steps have no count and keep the detail before them: the hub lists
the index, it lists the stored documents of a kind, and state encodes the picture
that it saves. Each can take seconds, so judge by more than that. No event is taken
before the end, a valid `rebuild` waits for it, and an `unskip` is refused with that
reason.

A full read after the start is part of one event. State does it as the event
comes, before the kit takes it, so `health` answers: `picture` is a warning with
the same count, the reason and the event. A `rebuild` and an `unskip` wait or are
refused as at the start. `health` still waits for the full read of a `rebuild`, of
an `unskip`, of an event that is tried again after it was stuck, and of the first
one after another instance took over the writer. Only the log tells of those.
A stop does not wait for a full read: the event comes again.
A picture that cannot be saved is the warning `saved picture`.
Where an event that state did not finish is the reason, it names the place.

A rebuild tries at most `rebuild_attempts` times per delivery (1 to 255, default 8). If hub errors persist, state logs the request, operation
and cause. The kit delays redelivery while other requests proceed. The same
request resumes from its journal. A new writer can keep the finished result
in its own document and project events while the copy is unavailable.
The kit receives no final answer until the result
copy is safe.

### A slow hub

```toml
[state]
answer_for = "60s"   # how long the service waits for the hub's answer to one write or read
```

From 6 to 600 seconds, read at the start. The hub can take many seconds for the first write to
a document that is old, and a service that gives up there folds the whole history again. A
write names the revision that it replaces and is not sent again. If its answer is lost, the
next pass reads the document first, and writes only what differs.

### Operating rules

State reads the `state` section of `doc.rules.rules` at startup, when it handles
`evt.rules.changed`, and at the start of each rebuild delivery or beside round.
Each operation uses one snapshot. Only the pace of a beside round changes within it, a
minute after the rules at most, since a first round can be long.
Missing keys restore the defaults in [settings.tsv](settings.tsv), including any host-file fallback for
`usual_durations`, `beside_reads_per_second` or `rebuild_attempts`.
A rejected section leaves the last valid values in effect, or the defaults at
startup. Service health reports the rejection.

`save_events` is from 1 to 4294967295, `save_minutes` from 0, for no such limit, to 1440,
and `picture_bytes` from 1 MiB to 1 TiB. Each counts from the next event on. `doc.rules.v2` does not
name them yet, so state checks these limits itself.

Changing day limits refreshes the days inside the event history window. `event_keep_days` can only
shorten the 14-day history window and does not change hub retention.
`text_chars` applies after redaction. The rules grant no hub rights and cannot
change credentials, document ownership or rebuild authorization. Thread and
timeline partitioning stays fixed so saved prefixes and full replays keep the
same part boundaries. Saved picture parts stay fixed because very small parts
can make the saved head exceed the hub document limit.

### Beside a running state

When two versions that support handoff overlap, the second publishes `up` at once.
Its `picture` check is OK with `standby: reading`. In a round it adds how far the step is,
what is left, the real rate of the last minute and the rule, as
`412000 of 1540000 events read, 1128000 left, 640.0 a second, 30 min to go at that;
beside_reads_per_second is 1000`. The fold and the save count on their own. A hub
that gives nothing for a minute shows as `0.0 a second`. While the index is listed it says that
in place of a count. It answers health, returns
other requests and leaves the event consumer to the writer. It folds the history
beside the writer. Each round adds what came since the previous one.

The standby saves its own fold’s picture and updates its row in
`doc.state.picture.folds`. The writer keeps its picture for rollback.
If the writer drops the standby’s picture during a save, that save fails.
An hour later the writer can start removing leftover slots on its next save.

On SIGTERM the writer keeps serving and asks that standby to catch up. A fresh
round must finish with no blocked entry. The standby checks the index and
archived parts again, counting each event once. It repeats if more than
a second's allowance of events arrived. The writer accepts
the reply before it drains and releases its service lease. If the acknowledgement
is lost, the writer checks the stored acceptance. A standby whose request
stream fails withdraws before acceptance and reopens its listener after
acceptance, including while acquiring the lease and loading the picture.
The standby claims the writer, folds the remaining entries onto its copy,
repairs documents and opens the event consumer. An invalidated copy goes through normal recovery.
The service lease lasts two minutes and renews every minute. If the writer dies,
the standby can take over at expiry.

With no registered standby the writer stops as usual. With one it waits up to
`handoff_seconds` in `[state]` (1 to 86400). Without that setting it waits as long as the
standby gets on, however slow the hub, the fold or the save (hgl-ai#8079). Each minute the
standby writes into `doc.state.handoff.progress` how far its round is, for the request that
it has. The writer gives it up after two hours in which that was no further than before:

- Within a round, a later step is further, and so is a higher count in the same step.
- A later round is further if it has fewer events to read than each one before.
- Restoring a saved picture, and reading the whole history again as after a `skip`, is
  further in each step once its count is past the highest that such a read had there, in
  the unit of the step: events, or parts of the picture. So what came since counts, and
  work done again does not. The first change from the later events to the whole history
  counts as further.

So rounds of later events that never catch up end the wait too. Each `skip`, `unskip` or
rebuild on a growing history can extend it. It also ends two hours after the stop for a
standby of a version that writes no progress. The writer folds and saves meanwhile, so a way
back needs no full read.

**Roll no pair before hgl-ai#8528 is installed on its host.** The service manager must allow
that wait. Systemd kills the writer 90 seconds after the stop, also with nobody ready, unless
its service has a longer `TimeoutStopSec`. A pair that `hgl-ai install pair` wrote before has
none for state. Check on the host first that the writer serves on after a refused handoff,
and that the standby serves after one that it took.

If the standby dies or misses the deadline, the writer keeps serving and adds a
`handoff` warning to its health with the one-line reason until a later handoff is
accepted. Start a replacement if needed and send SIGTERM again. An earlier reply cannot release the writer. A standby told
to stop withdraws until the writer accepts its reply. Once accepted it stays
through the transfer, even if asked to stop. To stop the new writer, send
a fresh SIGTERM after takeover. `state health` checks the host settings.

Once accepted, the running delivery has `[kit] stop_for` to finish. The kit
then cuts unfinished work and waits for messages to return to the hub.
Lease loss ends the drain immediately.

- It reads at most `beside_reads_per_second` entries of the index a second, from 1 to
  10,000, with a default of 1,000. The limit holds across rounds. At the default 1.54
  million entries take 26 minutes, and the fold comes after that. A full read with no limit
  did 1,250 a second with its fold and save, on a copy of the hub with nothing else running
  (hgl-ai#7968). So 1,000 is no measurement of a live hub. Watch `picture` in the health of
  the standby at a roll-out. Where its rate stays well below the rule, or the writer falls
  behind, lower `beside_reads_per_second`: the round in work takes it within a minute.
  Pacing applies to the beside reader's index entries. A part of old events counts as one.
- It saves after the first round, and then as often as the writer. A standby that
  is cut short in a full read has saved nothing of it. If its fold has no picture from
  before, the next one reads everything again, until hgl-ai#8076 lets a full read save on
  its way. A start of that fold
  then reads only the later events. It compares every document with the picture first,
  since another build wrote them. One that differs or is
  missing, and that no later event gives, still makes that start read everything.
- The picture that a round keeps in memory has every document only if this process read
  the whole history. After a restart from a saved picture it has those that changed
  since, and the copies kept for late links.
- A `skip`, an `unskip`, a `rebuild`, an event at an earlier place, or a late link that is
  too far back makes the next round read everything again.
- An event that the writer did not finish holds the rounds back, and no picture is saved,
  until it is finished or skipped. As the last entry it is only left to the next round.
  One that an `unskip` gave again holds them back until the record of the `unskip` comes.
  A start does not use a saved picture that leaves out such an event.
- Where the writer has the same fold, the round saves nothing: the writer does.
- A round that is cut short while it saves leaves the picture that it saved before, if
  any. The next start goes on from that, and the writer loses nothing.

## Recovery and limits

The single writer indexes accepted events under private
`doc.state.event.<place>` keys. An entry stays pending until the document
writes succeed. Recovery replays committed entries in order, excluding
events set aside by state. The kit retries an unskip at the original place.
The index marks a retry provisionally. Replay checks the kit's aside for
the attempt outcome until the unskip record arrives. A refusal keeps the
original aside and invalidates the provisional retry.
A writer checks its generation, replay coverage and the document revision
before replacing a row. If ownership changes during the index commit, it
replays before acknowledging. A late event can lower the row's last
contributing place.

Unit history keeps whole overrides and skipped messages in stream
order within each array, splitting by encoded size. When the history
needs several documents, `doc.state.unit.<unit>` gives the `parts` count.
Read suffixes `.2` through that count in order. Each must match both the
header's `folded` event and its `set_id`, a digest of the ordered parts.
An unskip can change earlier history while leaving the last event intact.
Status lists skipped message IDs and places, and summarizes overrides
in stream order across units. The part fields await a contract update
tracked on #2391.

Parts precede their header and the timeline precedes the task. If skip
removes the only contributor or the link that joined it, state clears
the projection to its required identity fields and marks it withdrawn.
The CLI hides these keys until the next contribution.
Closed PRs stay available for historical joins and leave the task's
current PR selection. The rebuild override restores
one task, PR, seat, host or unit. It saves the original values in
`doc.state.rebuild.<request>` before replacing the target, then records
the resulting revision. Concurrent attempts use the same journal entry,
including for refusals. If two replays disagree after an event commits,
one conditional writer update chooses whether to repair or refuse. A
successor completes that decision before publishing newer rows. A
transport failure leaves the decision pending until it can be saved.
Redelivery returns the saved outcome even when the target has moved on.

`rebuild thread.REPO.N` and `rebuild timeline.REPO.N` restore every part from one
fold (hgl-ai#2651). A key with a part number is refused, since where a part ends
depends on all the text before it. Later parts are written first and the bare key
last; a part that is no longer needed is withdrawn. A rebuild that was cut short
folds again and writes what still differs. If another writer took over, it
starts again. An expired timeline is refused with the words of `state get`.
In the record, `before` and `after` list the stored parts and hold no text: `key`,
`revision`, `bytes` and `sha256` of the value as compact JSON, `withdrawn`, and
for a timeline the number of its `rows`. `before` is from before the first write,
also after a retry. A missing part is not in the list. If `after` has fewer rows
than `before`, a part of the index is lost.

For the other targets rebuild refuses before replacing the target
if the complete before/after record or its event envelope would exceed
the kit limits. Recording larger repairs is tracked on #2391.

A thread or a timeline of some thousand parts can also be too large, since the record
lists each part. The refusal says whether a shorter reason is enough.

Such a refusal still has the next event, or start, fold every document again,
and that corrects a target that events give. One that no event gives stays: it
needs a larger record, or one that lists `before` by its digest, which is a change
of the contract (hgl-ai#4777).

A document that no event gives, and that a fault left, is withdrawn by `rebuild` of
its key (hgl-ai#4777). If instead the index lost the events, the record's `before`
has the only copy (for a thread or a timeline only its digest). A document can name
a later event than state has. If the index has no such event, that is a fault: a
`rebuild`, a full read or the next event of that document replaces it, and the log
says so. A start from a saved picture writes only the documents that later events
change, and each `usual` one that differs: for another ask for its `rebuild`. With an empty index a withdrawn
document keeps the event that it named.

The writer's document has a copy of the change while a rebuild is unfinished. If
the journal is lost, cannot be read or is not of that change, the next claim writes
it again from there and finishes it, so the request keeps its one answer. Each result,
also a refusal, is in `doc.state.rebuild-copy.<request>` before the kit has it and
before the writer's copy goes. A rebuild of a thread or a timeline writes that
document before its first part too. A copy of a result is never replaced. A
redelivery takes a lost or damaged journal from it. The journal and both copies
have a digest, `sum`, of the record and its request's ID. It tells a damaged one,
and one of another request. With no copy, as from an earlier build, a request that
the writer names is refused as of unknown outcome and never acts again. Only the
loss of both records lets the same ID start afresh.

### Ways past a stall

| State | Way |
| --- | --- |
| An event that state cannot get past | `hgl-ai state override skip ID`, later `unskip ID` |
| An `unskip` that is refused | `unskip ID` as a new request, once its cause is gone |
| A document that is behind, wrong, or that no event gives | `hgl-ai state override rebuild KEY` |
| A `usual` or `day` document that is wrong | `rebuild` of any other key: the next event folds all |
| A rebuild whose record is too large, of a document that events give | none needed: the next event folds all |
| The same, or a `usual` or `day`, that no event gives | no way yet: it stays, and holds nothing back (hgl-ai#4777) |
| Parts of a unit's document that do not fit together | `hgl-ai state override rebuild unit.UNIT` |
| A missing part of a document | `rebuild` of the key that the error names |
| An ended task's timeline that is not shown | `hgl-ai rules set timeline_kept VALUE` |
| A rules document that state cannot read | `hgl-ai rules revert N` |
| A build that cannot fold the history, so its start fails | `deploy` keeps or rolls back to the version before |
| An event that state refused, so it is in no document | the unit that wrote the fact states it again |
| An index entry that cannot be read | no way yet: every full read and start fails (hgl-ai#4777) |

Preserve the index, the rebuild journals and their copies with the durable consumer.
The index grows with history. State can also read old events from compressed parts, which
`doc.state.event.moved` names, and gives the same documents from them. Nothing moves events
there yet: see [old history](docs/DESIGN.md). A part that is missing or changed fails each read
that needs it, and the error names it. Each entry
keeps the time at which the hub took the event. An entry that an earlier
version wrote keeps the time of its index write.
The closing row ends the timeline until the task reopens. The CLI hides
expired timelines by the hub clock. On startup and event publication the
writer removes expired parts by revision. A reader beside it omits those
parts from its saved picture and leaves removal to the writer. Invalid
rules suspend removal and give a `timeline retention` health warning.
Reopening or extending retention restores the history from the event index.
The rule `timeline_kept` counts
from the task's end. With rules but no such setting it expires immediately.
`status REPO#N` then gives the line on the task and
says why its timeline is not shown (hgl-ai#3665). With `--json` that is an
object with `task`, `timeline` (null) and `why`, in place of the rows.

Host `tree_inventory` keeps all heartbeat rows without paths. A test or
debug tree's row gets a `seat`, as seat parts, from a turn of that worker
in either order, never from the inventory. The turn must admit a note other
than the task's closure, whose turn removes the tree. The seat stays until a
heartbeat no longer lists the tree. The v1 rows cannot hold a worker's parts, so
`trees` here and in the task document leave it out. The v1
`trees` field keeps main trees even when idle. Tasks and copies need
a seat or builder. Missing task `review` flags default to `false`.
The setting `host_version` has State write v2 instead: [the document of a host](docs/hosts.md).
Legacy note fields require a string seat. Worker bindings remain structured.

Run `sh ci/v3-gate.sh --hub state` on Linux. The default tests use a
scripted hub. Feature `integration` adds the program and live JetStream.
The test programs embed the contracts, and `tests.toml` runs them from a
build's pack with no checkout. The integration tier takes the program from
the pack's `bin/`.
