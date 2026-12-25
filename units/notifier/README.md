# Notifier

What is urgent, and each release that is out, goes to the owner **at once**, by push or
email, and is tried again until a channel takes it. Only a row of `wakes` at the stage
`instead` lets one wait, for some minutes ("An event that waits"). The rest arrives in the
scheduled digest on `evt.scheduler.tick` ("The digest", below). The report and stalls follow
("Left", below).

- Provides `doc.notifier.item.v1` (`doc.notifier.item.<event id>`), `doc.notifier.wakes.v1`,
  `note.wake.v1`, the kit's `health`, and `override` with `skip` and `unskip`.
- Consumes `evt.coordinator.decision.v2`, `evt.roles.question.v1`,
  `evt.deploy.rolled_back.v1`, `evt.receiver.report.v1`, `evt.builder.fault.v1`,
  `evt.release.published.v1`, `evt.release.stopped.v1`, `evt.scheduler.tick.v1`,
  `evt.lander.landed.v1`, `evt.owner.answer.v1`, every `evt.<unit>.override`
  (`override-record.v1`), `doc.rules.v2`, `doc.state.unit.v1` and `doc.owner.thread.v1`.
- Commands: `hgl-ai notifier serve`, `health`, `wakes`, `override skip|unskip MESSAGE --reason ...`.

## What is sent

Each release is sent ("A release", below). For every other event a row of `urgent` in the
rules decides, and nothing in this unit. An event that matches no
row sends nothing. The rows are read again for each event. The first rules document has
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

A hub that already has a rules document keeps its own rows. `hgl-ai rules set urgent JSON
--reason TEXT` replaces the whole list, so send every row.

The health check `urgent` lists the events of the rows, and those that this version does not
read.

A title is one line, bounded, with known secrets and home paths masked, since it leaves the
fleet. No context is sent. The link is the question's thread on the console, or else the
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

### The digest

On each `evt.scheduler.tick` of the `digest` schedule (that has not passed its `not_after`),
the notifier reads the `EVT` stream by place (`event_next`) from after the last settled
digest through the tick's place, so events passed over earlier are not lost while the hub
holds them. Events that already received an immediate `doc.notifier.item.<id>` when handled
are skipped, preserving the routing decision made at handle time even if `urgent` rules
change later:

- open `p2` questions (`evt.roles.question` of type `ask`), pruning any withdrawn by their
  seat, answered by `evt.owner.answer`, or no longer `open` in `doc.owner.thread.<id>`;
- landings (`evt.lander.landed`);
- overrides (`evt.<unit>.override`), counted by unit and way;
- currently set-aside messages (`aside` of `doc.state.unit.*`, joining multi-part sets and
  ignoring `withdrawn` documents).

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
unsent (the bounded digest window and summary live on `doc.notifier.item.<tick id>` so
pruning stays atomic with the item and `doc.notifier.digest` stays small). `through`
advances only once the digest item settles as `sent` (or `dropped`), and any `deferred` tick
is materialized immediately upon settlement (and on restart reconciliation). A restart before
delivery keeps `through` unadvanced and retries; a restart after `sent` is recorded
reconciles the cursor without sending again. As for any item ("Delivery", 4), a process
killed between a channel accepting the message and recording `sent` sends it once more after
restart.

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
  a day) of the first. The note goes when that time is over, with the number of the others in
  `more`. The subject is the unit of a roll-back; else the thread, the task, the step of a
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
  whole, and with it the count. A row of more than 1024 bytes is kept as its event and a digest.
  Where the record would still have more, these give way in turn, and a log line says how many:
  1. Gatherings end early, those whose note still waits last. A later event of such a subject
     counts as a new wake.
  2. The rows of a day with one event and stage are counted together, as `(rows)=others`, the
     oldest day first. The limit of a day then counts the notes of all of them.
  3. The oldest days are dropped.
  4. Last, gatherings end whose note is out and whose events wait for its answer.
- `hgl-ai notifier wakes` shows each day by row, for `keep_days`. The health check `wakes`
  shows today and seven days. A row at another stage is counted as another row. Where rows
  were counted together, health warns and shows their sum on a line of its own, a row's own
  counts as "at least", and its notes as the limit counts them.

### An event that waits

At the stage `instead`, an event that the owner gets waits for `minutes` (a day at most) from
when the hub took it. One that joins a wake waits until the end of that wake's first event.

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

## Settings

`[notifier]` of the host file. It is read again before each message, each attempt and each
health check, so no change needs a restart. A bad value keeps the last good one of its key.
The health check `settings` shows the values in force and what is wrong. `hgl-ai notifier
health` after a change tries waiting items on new channels at once.

```toml
[notifier]
console_url = "https://console.example"                       # optional
issue_url = "https://forge.example/owner/{repo}/issues/{n}"   # optional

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

## Source in v2

Copied at `fae84b3177ab514c1e0b390b6f6fa8a98cfec344`.

| From | To | Changed |
| --- | --- | --- |
| `crates/notify/src/{lib,http,email,secret,tests}.rs` | `src/notify/` | The attempt's time-out is a setting |
| `Notify`, `SmtpTls` and the channel checks of `crates/config/src/console.rs` | `src/channel.rs` | `to` is required: there are no console users here |
| `on_new_question`, `on_status_from`, `tell_status`, `send_disk`, `p1_retry`, `disk_retry`, `p1_backoff`, `p1_loop`, `restore`, `restore_disk`, `undelivered` of `crates/console/src/service.rs` | `src/item.rs`, `src/sender.rs`, `src/service.rs` | The lists under `P1_KEY` and `DISK_KEY` are one document for each item, each with its own wait. The rules' rows replace the alert markers |
| `crates/owner/src/digest.rs` and `p2_batch`, `p2_prune`, `p2_round` of `crates/console/src/service.rs` (at `825164c7a`) | `src/digest.rs`, `src/sender.rs`, `src/service.rs` | Triggered by `evt.scheduler.tick` (`digest`), reads `EVT` by place (`event_next`) and `doc.state.unit.*`, delivers through `doc.notifier.item.<tick id>`, advances `doc.notifier.digest` only after settlement |

From units: the line layout of `redact.rs` and the shape of `settings.rs` from the coordinator,
`schema.rs`, `build.rs` and `way.rs` from usage.

## Left of hgl-ai#2400

- Stalls (`evt.watcher.stall`), pushed when still there on a later tick. No unit sends one yet.
- `doc.notifier.report`, `hgl-ai report post` and `list`, and the gate-speed report with its
  page.

Run `sh ci/v3-gate.sh --hub notifier` on Linux, and with `--integration` for the real program
on a live hub.
