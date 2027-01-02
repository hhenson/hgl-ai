# Notifier

Part of hgl-ai#2400: what is urgent, each release that is out, and each move, wait and end
of a wait of a standing role goes to the owner **at once**, by push or email, and is tried again until a channel
takes it. Only a row of `wakes` at the stage `instead` lets one wait, for some minutes ("An event that waits"). Urgent stalls are
pushed at once and re-pushed on later `watch` ticks while they stay active ("Stalls"). The rest
arrives in the scheduled digest on `evt.scheduler.tick` ("The digest"). It also keeps the owner's
report ("The report") and times the gates ("Gate speed").

- Provides `doc.notifier.item.v1` (`doc.notifier.item.<event id>`), `doc.notifier.report.v1`,
  `doc.notifier.wakes.v1`, `note.wake.v1`, the kit's `health`, and
  `override` with `skip` and `unskip`.
- Consumes `evt.coordinator.decision.v2`, `evt.coordinator.place.v1`, `evt.roles.question.v1`,
  `evt.deploy.rolled_back.v1`, `evt.receiver.report.v1`, `evt.builder.fault.v1`,
  `evt.release.published.v1`, `evt.release.stopped.v1`, `evt.watcher.stall.v2`,
  `evt.watcher.stall.v9`, `evt.watcher.stall.v10`, `evt.scheduler.tick.v1`, `evt.lander.landed.v1`, `evt.owner.answer.v1`, every
  `evt.<unit>.override` (`override-record.v1`), `doc.rules.v2`, `doc.owner.thread.v1`,
  `doc.lander.held.v1`, `doc.state.{unit.v1,pr.v1,seat.v2,host.v1,task.v1,day.v1}`,
  `doc.builder.build.v2` and `doc.tester.run.v2`.
- Commands: `hgl-ai notifier serve`, `health [--json]`, `wakes`, `tasks ID`,
  `override skip|unskip MESSAGE --reason ...`;
  `hgl-ai report post`, `report list`, `report show`.

## What is sent

Each release is sent ("A release", below), and each move, wait and end of a wait of a
standing role ("A standing role"). For every other event a row of `urgent` in the rules decides,
and nothing in this unit. An event that matches no row sends nothing. The rows are read again for each event. The first rules document has
these rows for v3, among v2's ([rules](../rules/README.md), "Urgent events"):

```json
{ "event": "evt.coordinator.decision", "when": { "action": ["escalate"], "state": ["applied"] } }
{ "event": "evt.deploy.rolled_back" }
{ "event": "evt.receiver.report" }
```

The row `{ "event": "evt.builder.fault" }` sends a fault that the builder finds in main.

The row `{ "event": "evt.release.stopped" }` sends each stop of a release run or of a sync with
GitHub that a person has to end, once ([release](../release/README.md), "What the operator is
told"). Its title names the repository, what stopped, the reason and the command that goes on. A
long reason is cut and the command stays whole. A command that does not fit in `title_chars` even
without the reason is left out: `hgl-ai release status` shows it.

### Stalls

An `evt.watcher.stall` that matches an `urgent` row in `doc.rules.v2` (such as a critical
`disk` stall or a `ready_stalled` pull request waiting `on` `landing`) is pushed at once and
tracked in `doc.notifier.stalls`, this unit's own document, keyed by the stalled subject rather
than by `env.id` (including `since` for `not_run_wait` build/run stalls and tracking named work
`ids` for `not_run_wait` gate stalls so fresh work alerts immediately). Retained metadata is
bounded so oversized unknown fields on an event cannot evict active deduplication state.

- **Deduplication and backoff.** Repeated events for the same active stall are suppressed until
  its repeat wait elapses. The first wait is `stall_repeat_min_seconds` (or
  `doc.rules.stall_limits.disk_alert_every` for `disk`,
  `controller_inbox_alert_every` for `unread_inbox`, clamped to 7 days), and each repeat doubles
  up to `stall_repeat_max_seconds`. Where a `wakes` row at stage `instead` holds the item for
  the deputy, no reminder goes out while the hold is active and the repeat wait starts after the
  hold ends.
- **Turns at the time limit.** `turns_at_limit` (v9/v10) is one message for a host, with the count,
  the period and the tasks. Its key is the host and `turn`, the turn that reached the number. A
  crossing is told once and has no reminder. `doc.notifier.stall-told.<digest>`, private to this
  unit, records the key, `since` and the tasks. An event that the hub took more than 14 days after
  its `since` is not told: the hub no longer holds the end of that turn. It holds an event for 14
  days, so a start deletes a record after 28 days, when no event that could be told again is left.
  A later crossing is told. It has another `turn`, or a later `since` where the watcher counted
  the same turn again after its first end was no longer on record. The watcher may publish this
  kind only once this version of the notifier runs: an earlier one wrote no `since`, so its
  records cannot tell two crossings apart and are not read. Tasks that do not fit in
  `title_chars` go whole on a second line, which leaves room for the deputy's message. The rest is
  counted, and `hgl-ai notifier tasks ID`, named there, shows all. A link of more than 1000 bytes
  is left out.
- **Large buckets.** `bucket_size` (v9) is keyed by the unit and `limit.name`, so a bucket past
  both limits is two stalls. It is pushed again after `doc.rules.stall_limits.bucket_alert_every`
  (absent: one day), which neither doubles nor is cut to 7 days. Each report is judged by the
  rules of that time. The watcher reports it once in each interval and no event says that it is
  over, so it counts as over two intervals after its last report, pushed or not. A report that
  no `urgent` row matches goes into the next digest.
- **The hub's store.** `hub_store` (v9) is keyed by `store` and `level`.
  The title has the store, the level, the share used, the limit, the growth in an hour, the hours left and the three largest streams.
  Each crossing is told once, by its key and `since`, and has no reminder: the watcher reports it once, and no document backs it.
  It has a record in `doc.notifier.stall-told.<digest>` as `turns_at_limit` has, without tasks, for the same 28 days.
  However late its event comes, it is told: one that waited in the watcher's outbox is the only alarm.
  Streams that do not fit in `title_chars` go whole on a second line, as tasks do.
  A crossing that no `urgent` row matches goes into the next digest, with its streams as in a message.
  The record in `doc.notifier.stall-told.<digest>` is written when an urgent item is created or when a digest delivers the warning, so no later report of that crossing is told again.
  Any crossing omitted from a digest by compaction or size limits (or whose stream names would have to be cut to fit) gets no record yet (so a later urgent report still goes out at once) and carries forward via `hub_store_after` on `doc.notifier.digest` to the next digest.
- **A held train.** `train_held` (v9) is keyed by `repo`, `since`, `spent`, `next` and
  `figure`. Its command follows the title whole, on a line of its own. Before reminding on a
  `watch` tick (or retrying an unsent reminder), `doc.lander.held.<repo>` is read: where it is
  gone or has another `since`, `spent`, `next` or `figure`, the stall is over and no reminder
  goes out; otherwise the reminder takes `members` and `command` from the document as it is then.
  A read that fails ends nothing. A report that no `urgent` row matches goes into the next
  digest, with no reminder.
- **Overdue waits and v10 keys.** From `evt.watcher.stall.v10` on, every stall carries its own
  `key`, which is used directly as the incident key in `doc.notifier.stalls`. `wait_overdue`
  formats `unnamed`, `late` and `old` waits with their item, debtor and timing, and places
  any `way` command whole on its own line (`To go on: ...`).
- **Reader checks.** What the schemas of v9 and v10 cannot say is checked here, and an event that breaks it
  is refused ([contracts](../../contracts/README.md)).
- **Re-notification on ticks.** On each fresh `evt.scheduler.tick.v1` of schedule `watch` (not
  past `not_after`), each tracked stall is verified against its current `doc.state.*` or
  `doc.lander.held.<repo>` document
  where one backs it (`doc.state.pr`, `doc.state.seat`, `doc.state.host`, `doc.state.task`,
  `doc.lander.held`). If
  current state confirms it is still active, it still matches `urgent`, and its repeat wait has
  elapsed, it is pushed again under a deterministic synthetic item id (`stall-<digest>`) with
  its stall key and originating event provenance stored in `stall` (leaving `source` absent so
  `source.id == id` always holds). For stalls without a backing state document, re-notification
  waits for a fresh `evt.watcher.stall` observation past the repeat wait rather than pushing
  from a pre-tick report.
- **Resolution.** When `doc.state.*` shows a tracked stall has cleared (or, without a backing
  state document, a full `watch` cycle passes with no report, `bucket_size` aside), every unsent reminder item
  carrying that stall's key in `stall` is marked `dropped` before it is removed from
  `doc.notifier.stalls`. Pending unsent reminders also reconcile their title against live state
  on later ticks and at startup `restore` (and verify their own `stall.target` independently if
  their ledger entry was evicted), so channel recovery neither delivers stale settled details
  nor drops still-active evicted reminders.
- The health check `stalls` reports how many active stalls are tracked, and warns if any were
  evicted when `doc.notifier.stalls` hit the hub size cap.

A hub that already has a rules document keeps its own rows. `hgl-ai rules set urgent JSON
--reason TEXT` replaces the whole list, so send every row.

The health check `urgent` lists the events of the rows, and those that this version does not
read.

A title is one line, but for the tasks of `turns_at_limit`, the streams of `hub_store` and the command of `train_held`. It is bounded, with known secrets
and home paths masked, since it leaves the fleet. No context is sent. The link is the question's thread on the console, or else the
issue or pull request, or else the console.

### A release

`evt.release.published` needs no row: the owner is told of each release (hgl-ai#4341). Its
message goes with normal priority and has a line for each of these that there is:

- the repository and the version, which alone are the push's title and the email's subject;
- what was missing, where an override let it out;
- the checks that were set aside;
- the headlines of what is new, up to `release_headlines`, and the count of the rest;
- the links.

Each line's parts are masked and cut as a title is. An address is masked and not cut; one
of more than 1000 bytes is only counted. Of what was missing, the checks and the links, 10
each are shown and the rest counted.

The text and its link have at most 4000 bytes together, since an ntfy server takes 4096
unless it is set otherwise. Where they would have more, the parts are cut shorter, down to
100 characters; then fewer headlines are shown, and last fewer of the rest.

### A standing role

`evt.coordinator.place` needs no row either (hgl-ai#7268): each event is one line, sent once, with
the reason last. Its link is the console.

| `state` | The line says | Priority |
| --- | --- | --- |
| `moved` | The place that it left and the one that it goes to | normal |
| `waits` | The place that has room first and when, or that the time is unknown; then where it is | high |
| `room` | Where it serves again | normal |

A place is its account, model and host. The places and the time are never cut. The reason has what
they leave of `title_chars`, and at least 100 characters, so a line can be longer than that setting.

### The digest

On each `evt.scheduler.tick` of the `digest` schedule (that has not passed its `not_after`),
the notifier reads the `EVT` stream by place in filtered batches (`event_batch`) from after the last settled
digest through the tick's place, so events passed over earlier are not lost while the hub
holds them. Events that already received an immediate `doc.notifier.item.<id>` when handled
are skipped, preserving the routing decision made at handle time even if `urgent` rules
change later:

- open `p2` questions (`evt.roles.question` of type `ask`), pruning any withdrawn by their
  seat, answered by `evt.owner.answer`, or no longer `open` in `doc.owner.thread.<id>`;
- levels of the hub's store (`hub_store` of `evt.watcher.stall`), a line for each crossing,
  large buckets (`bucket_size`), and held trains (`train_held`, with their command whole), and
  no other stall;
- landings (`evt.lander.landed`);
- overrides (`evt.<unit>.override`), counted by unit and way;
- currently set-aside messages (`aside` of `doc.state.unit.*`, joining multi-part sets and
  ignoring `withdrawn` documents).

The queue keeps the digest scan and each urgent question's last checked place in memory
across retries. After a restart these reads begin again at the settled boundary or the
question. A skipped expired tick records its place in the `missed`
field of `doc.notifier.digest`. Health warns until `through` reaches it.

If nothing is in the window and nothing is set aside, the cursor advances and nothing is sent.
Otherwise one `doc.notifier.item.<tick id>` is written (`high` priority when open `p2`
questions are present, else `normal`) and bounded to 4000 bytes with all untrusted strings
redacted (links longer than 1000 bytes are omitted). A single `p2` question alone links to
`<console_url>/#thread/<id>`; otherwise a digest with `p2` questions links to
`<console_url>/#questions`, and one without links to `<console_url>/`.

If a pending digest waits to retry and a `p2` question in it is answered or withdrawn before
a channel takes it, that question is pruned before retry (dropping the digest and advancing
the cursor if nothing else remains, or re-rendering the remaining entries).

`doc.notifier.digest`, private to this unit, holds the settled sequence `through`, any
`pending` digest item, and any `deferred` later tick that arrived while `pending` was still
unsent (the bounded digest window and summary live on `doc.notifier.item.<tick id>`, with
sharded `doc.notifier.digest-qs.<tick id>.*` overflow documents when open `p2` questions exceed
one item document's budget, deleted on settlement and startup `restore`). Multiple valid
`digest` ticks arriving while a digest is pending coalesce into the newest `deferred`
boundary, so once `pending` settles a single catch-up digest delivers everything accumulated
through that latest tick (with one snapshot of current set-aside items). `through` advances
only once the digest item settles as `sent` (or `dropped`), and any `deferred` tick is
materialized immediately upon settlement (and on restart reconciliation, honoring matching
`wakes` rows including `instead`). A restart before delivery keeps `through` unadvanced and
retries; a restart after `sent` is recorded reconciles the cursor without sending again. As
for any item ("Delivery", 4), a process killed between a channel accepting the message and
recording `sent` sends it once more after restart.

## Delivery

1. The item is written as `unsent` before the event is acknowledged.
2. The channels are tried in their order. The first that takes it is used, and the item is
   `sent`.
3. Where none does, the item keeps each channel's reason and `next_at`. The wait doubles.
   A new item goes before those that failed.
4. Where only the record of a delivery fails, the record is written again and the message is
   not sent again. A process killed between the two sends it once more after its restart.
5. A question that its own seat withdraws, or that the owner answers (`evt.owner.answer` in
   `EVT` or non-`open` `doc.owner.thread.<id>`), before a channel takes it is `dropped`
   without sending — including when the answer arrived in `EVT` during downtime or ahead in
   the backlog before the consumer folded it. Another seat's withdrawal drops nothing, as the
   owner unit refuses it. The item keeps the thread and the seat in `asked`, since the
   question's event can expire first.

With no channel set, items stay `unsent`. The health check `delivery` says how many wait and
why the oldest does. Both are warnings, so a dead channel does not roll the unit back.

The **first** start on a hub sends events of the last `first_start_minutes` only: the
hub gives a new reader 14 days of them. `doc.notifier.begun` holds that time. Later starts
send all that came while the unit was down.

## What wakes the deputy

A row of `wakes` in the rules names an event as one of `urgent` does (page 9, "What wakes
it, later"). The two lists are apart: an event can match both, either or none. `wakes` never
decides whether the owner gets it, and only the stage `instead` changes when. A release can match a row too; its note has the first
line of its message as the title.

| Stage | What it does |
| --- | --- |
| `count` | Counts the wakes and starts nothing |
| `beside` | Counts them, and sends the deputy a `note.wake` for each, up to `per_day` |
| `instead` | As `beside`, and the owner's event waits up to `minutes` for the deputy's message ("An event that waits") |

- **One wake** is the events of one row and one subject within `gather_minutes` (5, at most
  `wake_most_minutes`) of the first. The note goes when that time is over, with the number of
  the others in `more`. The subject is the unit of a roll-back; else the thread, the task, the step of a
  builder's fault, the message of an override or the repository; else the event itself.
- **The day** is that of a wake's first event, in UTC, also for the limit. Past the limit the
  count goes on.
- Each row that an event matches counts it. One note at most tells of it: one that already
  gathers its subject, or else that of the first `beside` or `instead` row with room for one.
  That row also decides whether the event waits.
- What the deputy itself sends wakes nothing. With no `deputy` in the rules no note is sent.
- The item of each event of a wake gets the note's id as `wake`.
- An event that is read after its wake's note went, as after a restart, is counted in that
  wake and its item names the note. The note's `more` does not have it.
- `doc.notifier.wakes`, this unit's own, holds the counts and what still gathers, so a
  restart loses and repeats nothing. A process killed after a note and before its record
  sends the note again under its id, which the hub stores once within its duplicate window.
- The unit keeps that record to 1 MiB. The hub takes 64 KiB more and refuses a larger document
  whole, and with it the count. A row of more than `wake_row_bytes` is kept as its event and a
  digest. A changed setting applies to a row by its next event, and its counts go on. Where it
  is higher, the digests stay as long as the whole rows would bring the record above 512 KiB.
  Where the record would still have more, these give way in turn, and a log line says how many:
  1. Gatherings end early, those whose note still waits last. A later event of such a subject
     counts as a new wake.
  2. The rows of a day with one event and stage are counted together, as `(rows)=others`, the
     oldest day first. The limit of a day then counts the notes of all of them.
  3. The oldest days are dropped.
  4. Last, gatherings end whose note is out and whose events wait for its answer.
- `hgl-ai notifier wakes [--open] [--day YYYYMMDD | --days N] [--event PREFIX] [--stage count|beside|instead]`
  shows each day by row, for `keep_days`, filtered by day, count of recent days, event prefix or
  stage, and with `--open` includes currently open wake groups from `doc.notifier.wakes`. The
  health check `wakes` shows today and seven days. A row at another stage is counted as another
  row. Where rows were counted together, health warns and shows their sum on a line of its own,
  a row's own counts as "at least", and its notes as the limit counts them.

### An event that waits

At the stage `instead`, an event that the owner gets waits for `minutes` (at most
`wake_most_minutes`) from when the hub took it. One that joins a wake waits until the end of
that wake's first event. Where `wake_most_minutes` is lowered, the waits already given stay, what
gathers takes no event past the new limit, and one that would wait longer than it goes at once.
What gathers already gets its new end with the next event that a row of `wakes` matches. Until
one comes, its note keeps the time it had.

- **The note** says `until` when. It goes once the events are gathered, and at the latest after
  half of `minutes`, so that the deputy has the other half. An event that comes after it and
  within `gather_minutes` is of the same wake, and goes out at once.
- **The deputy's message** goes out as soon as it is there, above the event's own title and
  link, once for each event of the wake. The push's title and the email's subject stay the
  event's own. The text is masked, without blank lines and cut to 1500 bytes, or to fewer so
  that the event stays whole. The item keeps it in `said`.
- **Only an answer to that wake counts:** an `evt.roles.question` of the deputy's seat, of type
  `message`, whose `note` is the id of the note, and which is not `thread_only`.
- **Nothing cancels the event.** Its item is written with the end of the wait as `next_at`, so
  it goes out then by itself: without a message, with one that does not count, after a dead
  turn, and after a restart. If that time passed while the unit was down, it goes at the start.
- **A later message is not sent,** also where the event went out and no channel has taken it
  yet. It is in the thread. Nor is an answer to such a wake, or a `thread_only` message, sent
  as an event of its own where a row of `urgent` names it. The id of such a wake's note begins
  with `wake-instead-`, by which its answer is known at any time.
- `doc.notifier.wake.<note id>`, this unit's own, holds which events wait for the answer and
  until when, so a restart needs no record of wakes for it. A start deletes those that are over.
- **What never waits:** a `p1`; an event past `per_day` or without a deputy; one read after its
  wake's note went; and one whose wait cannot be recorded. Where no event of a wake waits, its
  note says `beside`.
- The health check `delivery` says how many are held, which is no warning.

## The report

`hgl-ai report post --from SEAT (--body TEXT | --body-file FILE)` writes `doc.notifier.report`
(v2's `status post`). `SEAT` is `HGL_AI_SEAT` where `--from` is not given, and `-` is standard
input. A body has at most 64 KiB. The document is the notifier's own, so the command goes with
`[notifier.hub]`: it runs where that key can be read, and not in a role's turn. The service need
not run, but it has to have started once on the hub.

A report covers the time since the one before it, or since the service's first start:

- `overrides` are counted by unit and way. `count` has the refused ones too.
- `aside` has each message that a `skip` set aside and no `unskip` gave again. Its `kind` is
  `unknown` for a note and for an event that the notifier does not consume: no record that it
  may read names it.
- `decisions` are the owner's answers, the newest 50, masked and cut to 360 characters.
- `questions` are those still open, the newest 50, also from before that time. One goes when the
  owner answers it, its own seat withdraws it or the operator closes its thread.
- `reports` keeps the newest 20, up to 512 KiB. `more_reports` counts the earlier ones that are
  gone.
- `train` and `conflicts` are not written. A `review_checkpoint` that is there stays.

The events are read by their places on the hub, so a restart loses and repeats nothing. `read`,
the `seat` of a question and the `sender` of each of `reports` are the notifier's own parts of the
document. Of the reports posted before each had its `sender`, only the newest has one, from the
document's own.

`hgl-ai report list [--days N] [--max N] [--from SEAT]` shows the reports of 7 days, at most 20, the newest
first, and what the newest covers. In its text view it appends the task table from
`doc.state.task.*` (one row per task, deriving nothing of its own), paused hosts and active
dispatch holds from `doc.state.host.*` and `doc.rules.rules`, and yesterday's landings from
`doc.state.day.<YYYY-MM-DD>`. Missing or unreadable state or rules documents degrade only their
own section, and secrets and home paths are masked. `--periodic YYYYMMDDTHHMMSSZ` looks for the
report whose first line is `Periodic status for` that time. It says `absent` only where the
document still holds each report since then, and fails otherwise.

`--from SEAT` lists only that seat's reports, chosen before `--max` cuts them. It does not go with
`--periodic` or `--gate-speed`. The rest of the document stays that of the newest report, whoever
posted it. A report without a `sender` is no seat's.

`hgl-ai report show [N] [--from SEAT]` prints one report whole, with its time, sender and `seq`, and
with `--json` as one object. `N` counts from the newest, which is 1 and the default, over all the
reports held or over those of `SEAT`. Where there is no such report it fails and says how many are
held. In both commands `HGL_AI_SEAT` does not stand in for `--from`.

## Gate speed

With `gate_speed` set, each tick of the schedule `gate-speed` asks for the UTC hour that is over:
how long the gates of these repositories took on Linux and macOS, with the median, the p90 and the
hour before it. `hgl-ai report list --gate-speed` shows the retained reports, up to 24 hours by default.

- **A gate** is a build with the purpose `gate` that passed or failed, and the first release run of
  it that passed or failed. Its time is the `wall_ms` of both, without the waits between, and it
  counts in the hour in which the last one ended. v2 had both in one run. Reused work and a build
  with a step left out do not count.
- **An hour waits** while a gate that was asked by its end has no result, up to 6 hours after the
  gate was asked. Then the hours that ended in that time are reported as partial, and no later
  hour counts that gate as open. It is tried each minute, and no urgent event waits for it. Hours that were
  missed are reported in their order at the next tick. While an hour waits, the reporter
  keeps the build and run names up to date from changes, reads new records and refreshes
  outstanding gates. A restart or a change of repositories starts a fresh read.
- **The page.** The first hour in which the first repository has a median under the target (15 minutes by default) on both
  platforms, and whose records are complete, sends the owner one urgent item,
  `doc.notifier.item.gate-speed-lift`, delivered as any other. No row of `urgent` covers it, and it
  is sent once for a hub.
- `doc.notifier.gate-speed`, this unit's own, holds the reports, the hours asked and reported, and
  the page. The health check `gate-speed` shows how far it is.

## Settings

`[notifier]` of the host file. It is read again before each message, each attempt and each
health check, so no change needs a restart. A bad value keeps the last good one of its key.
The health check `settings` shows the values in force and what is wrong. `req.notifier.health`
on the running service after a change tries waiting items on new channels at once.

```toml
[notifier]
console_url = "https://console.example"                       # optional
issue_url = "https://forge.example/owner/{repo}/issues/{n}"   # optional
gate_speed = ["release-repo", "other-repo"]                    # optional, see "Gate speed"

[notifier.hub]
url = "nats://hub.example"
credential = "/path/to/notifier.nk"

[[notifier.notify]]                     # tried in this order
kind = "ntfy"
url = "https://ntfy.example/topic"
token_file = "/path/to/ntfy.token"          # optional, mode 0600

[[notifier.notify]]
kind = "slack"
webhook_file = "/path/to/slack.url"         # mode 0600

[[notifier.notify]]
kind = "email"
smtp = "smtp.example:587"
tls = "starttls"                        # or "tls", or "none" to a loopback relay
from = "fleet@example.com"
to = ["owner@example.com"]
user = "fleet"                          # optional, with password_file
password_file = "/path/to/smtp.password"    # mode 0600
```

Whoever knows the topic of an unprotected ntfy server can read and send its messages.
Health, item failures and logs name the server only, and keep the status of its reply
without the text. A record written by an earlier version can still name the topic.

One channel takes each item. For two readers, such as the owner and the operator, let both
follow one ntfy topic or Slack channel, or name both in `to`.

| `[notifier.tuning]` | Default | Range | |
| --- | --- | --- | --- |
| `attempt_seconds` | 10 | 1 to 120 | One channel's attempt |
| `retry_min_seconds` | 30 | 1 to 3600 | The first wait after a failure |
| `retry_max_seconds` | 1800 | 1 to 86400 | Up to which the wait doubles |
| `title_chars` | 200 | 20 to 1000 | Characters of a title, and of each headline of a release |
| `keep_days` | 30 | 15 to 3650 | Records of items that are over, deleted at a start; and the days of `wakes` |
| `first_start_minutes` | 60 | 0 to 20160 | See "Delivery" |
| `release_headlines` | 5 | 1 to 20 | Headlines in the message of a release |
| `stall_repeat_min_seconds` | 3600 | 1 to 86400 | First wait before an active stall is pushed again |
| `stall_repeat_max_seconds` | 28800 | 1 to 604800 | Up to which an active stall's repeat wait doubles |
| `wake_most_minutes` | 1440 | 1 to 10080 | Caps `gather_minutes` and each row's `minutes` in `wakes`. Each write of `doc.notifier.wakes` has it as `most_minutes` |
| `event_batch` | 256 | 1 to 4096 | EVT steps per read for digest and question scans |
| `wake_row_bytes` | 1024 | 512 to 16384 | Bytes of a row of `wakes`, as JSON, that the record keeps whole |

### Live rules

The `notifier` section of `doc.rules.v2` overrides the tuning fields above except
for `event_batch`, which follows the host file. It also overrides the ordered
`gate_speed` repository list. Omitted fields inherit the host file
or the defaults above. An empty `gate_speed` list disables the report. Retry
and stall repeat minima must fit their effective maxima. The running service's
`operating settings` health check shows effective values and warns when it keeps
the last usable policy because an override is invalid or the record is unreadable.

| Additional rules field | Default | Use |
| --- | --- | --- |
| `wake_gather_minutes` | 5 | Fallback when `wakes.gather_minutes` is absent, including zero as an explicit override. Capped by `wake_most_minutes`. The wakes record publishes both settings. |
| `gate_speed_hours` | 24 | Maximum hourly reports retained within the hub document size limit |
| `target_ms` | 900000 | Gate-speed median threshold in milliseconds |
| `digest.questions` | 8 | Questions shown before counting the rest |
| `digest.listed` | 10 | Entries shown per other digest section |
| `release.listed` | 10 | Entries shown per release section apart from headlines |

Channel and hub limits still apply. Changes take effect when the next relevant
operation reads the rules. The first-start window is used when the hub has no
start record. Existing retry deadlines and completed reports keep the values
used to create them. Notification recipients, channel secrets, link destinations
and hub credentials come from the host file.

## Health of a host

`hgl-ai notifier health [--json]` (and `hgl-ai-notifier health [--json]`) checks what the
notifier needs of its host offline. It asks no hub, writes nothing, and masks ntfy topics and
secrets. The running service answers `req.notifier.health` with its own state. `--json` emits
`health.v1`. It exits with 1 if a check fails, 0 if checks only pass or warn, and 2 on extra
arguments or `--request`.

| Check | Warns | Fails |
| --- | --- | --- |
| `settings` | A value of `[notifier]`, a channel, or `[notifier.tuning]` is invalid | The host file cannot be read or parsed, or `[notifier]` is not a table |
| `channels` | No `[[notifier.notify]]` channel is in force (omitted when one is set) | |
| `credential` | | `[notifier.hub]` is missing or invalid, its `url` is empty, or its `credential` is not a readable regular file |

Without a readable host file, `channels` and `credential` are omitted.

## Source in v2

Copied at `fae84b3177ab514c1e0b390b6f6fa8a98cfec344`.

| From | To | Changed |
| --- | --- | --- |
| `crates/notify/src/{lib,http,email,secret,tests}.rs` | `src/notify/` | The attempt's time-out is a setting |
| `Notify`, `SmtpTls` and the channel checks of `crates/config/src/console.rs` | `src/channel.rs` | `to` is required: there are no console users here |
| `on_new_question`, `on_status_from`, `tell_status`, `send_disk`, `p1_retry`, `disk_retry`, `p1_backoff`, `p1_loop`, `restore`, `restore_disk`, `undelivered` of `crates/console/src/service.rs` | `src/item.rs`, `src/sender.rs`, `src/service.rs` | The lists under `P1_KEY` and `DISK_KEY` are one document for each item, each with its own wait. The rules' rows replace the alert markers |
| `crates/owner/src/digest.rs` and `p2_batch`, `p2_prune`, `p2_round` of `crates/console/src/service.rs` (at `825164c7a`) | `src/digest.rs`, `src/sender.rs`, `src/service.rs` | Triggered by `evt.scheduler.tick` (`digest`), reads `EVT` by place in filtered batches (`event_batch`) and `doc.state.unit.*`, delivers through `doc.notifier.item.<tick id>`, advances `doc.notifier.digest` only after settlement |

Copied at `825164c7a`, the commit that hgl-ai#5320 was checked at.

| From | To | Changed |
| --- | --- | --- |
| `crates/gh/src/coord/gate_speed.rs` | `src/gate_speed.rs` | One document in place of the keys `coord.gate-speed.*`. The page is an item. The comment on the forge is not carried |
| `crates/gh/src/coord/build_speed.rs` | `src/build_speed.rs` | The builder's and the tester's records in place of v2's runs. Each has one writer, so v2's proof by delivery, movement and archive is gone |
| `status_post`, `statuses`, `periodic_status` of `crates/owner/src/lib.rs`, the shape of `digest.rs`, `is_periodic_for` of `crates/proto/src/runbook.rs` | `src/report.rs` | One document in place of a stream |

**The hourly comment on hgl-ai#1794 is not carried:** the notifier may not ask for
`req.forge.write` (`contracts/forge/hub.toml`), and the report is its document. So these tests of
`gate_speed.rs`, all of that comment or of v2's stream, have nothing to test here:
`a_lost_reply_waits_for_the_original_writer_even_after_rotation`,
`a_hold_during_the_dispatch_save_leaves_the_report_retryable`,
`github_report_retries_only_after_a_confirmed_http_refusal`,
`forgejo_comment_windows_resume_and_settle_a_marker_before_the_tail`,
`offset_comment_scan_revisits_a_marker_shifted_by_deletion`,
`deletion_between_offset_reads_keeps_the_resend_pending`,
`github_resend_requires_verified_coverage_and_can_resend_after_twenty_comments`,
`a_verified_101_comment_range_resends_once_across_recovery_calls`,
`incomplete_github_pagination_keeps_the_report_pending`,
`resend_read_limit_leaves_report_pending_and_the_hourly_lease_available` and
`a_stream_duplicate_ack_cannot_substitute_for_the_protected_gate_page`.

From units: the line layout of `redact.rs` and the shape of `settings.rs` from the coordinator,
`schema.rs`, `build.rs` and `way.rs` from usage.

## Left of hgl-ai#2400

- What v2 appended to a report that still remains: the review table (paused hosts and active
  holds, yesterday's landings from `doc.state.day`, and the task table from `doc.state.task`
  are appended in `report list`).
- A report from a role's turn: v2's controller posted it there. It needs a request to the notifier,
  which no contract has (hgl-ai#5344).
- No unit sends `evt.scheduler.tick` yet, so no scheduled digest or gate-speed report is made
  until the scheduler is there.

Run `sh ci/v3-gate.sh --hub notifier` on Linux, and with `--integration` for the real program
on a live hub.
