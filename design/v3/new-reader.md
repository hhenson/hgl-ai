# Starting a service on a new machine

Proposal for designer review on hgl-ai#7434. A new builder or tester should
answer within a minute even with fourteen days of events on the hub.

## Which events a new name needs

Add an optional table to [file.unit.v1](../../contracts/common/file.unit.v1.schema.json).
For example, the tester would declare

```toml
[reader_start]
"evt.builder.built" = "open"
"evt.coordinator.decision" = "open"
"evt.scheduler.tick" = "open"
```

A key names a consumed event family across versions. Omission means
`all`, reading from the first retained event. Reject unknown families and
values. The service takes its policy from the manifest built into the unit.
Keep [Hub::consume](../../kit/src/hub.rs) as the default for existing callers.

[JetStream in the kit](../../kit/src/hub/nats.rs) keeps one ordered durable
per identity, name and stream across filters. Require the same start for
all families sharing that durable, including omitted ones. Reject a mix
before opening anything. Splitting a reader would lose the order between
a task ending and new work for it, and strand existing acknowledgements.

| Reader | Start and reason |
| --- | --- |
| Builder | `open` for landed, decision and both forge families together. Forge events supply evidence by place. |
| Tester | `open` for all three families above. |
| State | `all` to reconstruct projections. Saved images belong to #7284. |
| Coordinator | `all` for dispatch inputs including task events, asks and decisions. A task document cannot show every input still awaiting action. |
| Lander | `all` to keep evidence at its original places and detect missing evidence. |
| Bridge | Keep `all` for gathering ticks and keep the seat and control inboxes intact. Earlier unacknowledged notes can still require delivery. |

## Opening under the service lock

1. A standby waits for ownership. Inspect the actual durable. On an error
   other than absence, retry or report the failure. Bind an existing reader
   with its stored start, pending deliveries and acknowledgement floor.
   Keep ordinary restart recovery and the kit's predecessor handling.
2. For a missing `open` reader take EVT's creation identity and last
   sequence S. Read current rules and reconcile open work from documents
   refreshed **after** that observation. Finish or durably claim the work
   before proceeding. Keep requests gated through recovery.
3. Check that the same stream still covers the interval after S. Strictly
   create the original name at S + 1, even for an empty stream. Recheck
   coverage before pulling. If another opener won or creation had an
   uncertain outcome, inspect and bind the winner. Never reset it.
   On stream replacement or lost coverage require fresh reconciliation
   before serving. A reconnect that finds the name gone goes through
   startup again.
4. A failed scan leaves no new durable. A crash before creation repeats
   recovery. After creation the pending events and ordinary restart
   recovery suffice. Use the same durable work keys for recovery and live
   delivery. Acknowledge only after the effect is safe to repeat.

## What must be recoverable

Every obligation published through S must already be discoverable until
taken or withdrawn. An event after S can also appear in the scan. Recheck
ownership, cancellation and task opening at commit. Use current document
revisions and the same claims as live delivery. Never write a record
merely to mark a historical event seen.

Where the current documents cannot show unclaimed work, have the
producer save a pending entry under the event ID before publishing.
Recover publication from that entry. A reader that finds it before
publication waits for the original event or a recorded withdrawal.
The producer clears it only after durable acceptance for every target
or withdrawal. This bounds the scan by outstanding work. Backfill
outstanding entries before switching readers.

- [Builder](../../units/builder/src/service.rs) resumes local builds,
  claims, replacements and unfinished cleanup. A landing can still need
  an artifact for a unit and platform **before the first build exists**.
  Keep the original landing identity, time, place and inputs available
  until each such obligation has a durable disposition. Use the existing
  artifact placement path, including producer order before release.
- [Cleanup](../../units/builder/src/service/landing.rs) joins a landing
  with a proven task end. Either half may arrive first. Save a missing
  half when local work or a tree still needs it across restart. An old
  end alone gives a new host no reason to create a retirement document.
  Preserve proof and reopening checks for existing work.
- [Tester](../../units/tester/src/service.rs) resumes runs, replacements
  and unfinished nightly plans. A passing build can require a test
  **before the first run exists**. Look up its original result and reuse
  the event ID and build binding, placement and peer claim. A completed
  run or superseded build creates no work. Recover current closure and
  reopening fences before dispatch. A nightly already claimed resumes
  under its tick and platform. Include a still due, unclaimed tick in
  pending work. Skip expired nights.

## Order and evidence

After design agreement, change contracts alone with fresh examples,
then the kit with its memory and JetStream readers, then builder and
tester separately. Before enabling either reader, demonstrate coverage
of unclaimed work, including during a roll. If a producer needs to expose
outstanding work, land its contract and writer first. Keep `all` until
coverage holds. Resolve the source of those obligations on #7434.

- Unit tests inject an event between capture and scan, then between scan
  and creation. Check one effect in both cases. Exercise failed scans,
  concurrent creation, empty and replaced streams, and restart after each
  step. Check both orders of the cleanup join and zero writes for unrelated
  history.
- In periodic integration seed 100,000 matching old events on live NATS
  JetStream. Compare first successful request with an ordinary restart
  on the same documents. Record elapsed times against the minute goal.
  Assert zero historical deliveries and retirement writes for the new
  name. Synchronize on events. Leave one delivery unacknowledged, change
  version and policy, and verify redelivery and the next place without
  repeating settled work.
