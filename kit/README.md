# hgl-ai-kit

The v3 kit (`design/v3/3-contracts.md`, kit): the `Hub` trait and the hub in memory,
settings, the service and command runners, the log set-up, and the test harness (the
hub suite, the schema check, the player, the command player and the contract tests).
A package of its own: the root workspace does not see it, and it links no crate of
`crates/`.

| Module | |
| --- | --- |
| `acl` | macOS only. `has_extended` says whether an open file has an extended ACL, or gives the error of the lookup. |
| `admission` | Tester and builder queue markers during pool handover. `snapshot_held` also asks whether a legacy PID holds its ledger itself. |
| `adaptor::forgotten` | Unix forgotten marks. Hold the adaptor lock through recovery, import and tag publication or rollback. |
| `files` | Unix. Private directories, and entries of an open directory by one name. No link is followed in the last component; the caller trusts the path before it. Also a bounded read, and a directory lock that a fork does not keep. |
| `hub` | The trait, the envelope, a message with its place, a revision. |
| `hub::memory` | The hub with no process and no real time, for the unit tier; rights from `hub.toml`. |
| `hub::monitor` | HTTP/1.0 reader for the hub's monitor port (`/varz`, `/jsz`), with a byte limit and `Content-Length` check. |
| `hub::nats`, `hub::cred` | The hub on NATS, as one identity of its NKey seed file; each unit an account of its own. |
| `hub::relay` | The hub of a command in a control seat's turn: its bridge's relay. |
| `contract` | `read`: a record by its contract, the schema check and then the type. `Contract` is such a type, `Open<E>` holds a known or unknown value of an open list, and `Refused` names paths and rules and holds nothing of the record: no value, and `*` for a map's key. Also `Message::read`, `Doc::read` and `Draft::of`. `contract::schema` is the schema check, also under `testing::schema`. `kit/gen` (`hgl-ai-kit-gen`) is the build-dependency that generates each unit's contract types from its `unit.toml`. |
| `journal` | The lane of a unit's work, `doc.<unit>.lane.<key>`: state and effects in one write, each effect once. |
| `landing` | Replay pull request visits and format individual landing exceptions for status and PR comments. `cancellation` reads and checks the lander's saved stop of one build. |
| `rank` | Who goes first: a `Rank`, the class order and wait of the live rules, and one pure `key` to sort by. The caller decides what can start and counts the running gates. |
| `ready` | Match platform alternatives and check the asking seat and notification target of a Ready build. |
| `replaced` | Judge whether a build or a test run, or its reused source, was replaced or fenced (`ready_run`, `ready_rebuild`), with no hub read. Missing-record policy stays with the caller. |
| `lease` | One holder and fenced writes for a unit's JSON object document. |
| `wait` | One `wait.v1` record for each open item: put, clear and list, the limits and the pure overdue rule. |
| `clock` | Every time and wait; `UtcClock`, and `ScriptedClock` for tests; the compact stamp. |
| `session` | Linux and macOS. Keep the child unreaped until `Session::cleanup` verifies its session empty. Dropping the guard also runs bounded cleanup. On macOS use `Session::cleanup_unreaped` if the leader exited before pinning. |
| `settings` | `[<unit>]` of `hgl-ai/host.toml`, or `HGL_AI_HOST_FILE`; `[kit]`, the kit's own in every unit. |
| `login_file` | `logins/<account>.toml`, for the bridge and install: `Entry::decode` reads and checks it, `Entry::text` is what install writes. An error names the key and no value. |
| `tuning` | `[bridge.tuning]` of the host file, for the bridge and install: the defaults, the rules and their constants. `Tuning::from_table` reads and checks it; an error names the key and no value. |
| `service` | `up`, `health` with the `id` of the process's `up`, `override` with `skip` and `unskip` at each version the unit provides (`override_versions`, v1 by default), the aside documents; an override's claim and record; `alive`, the sign that it runs; `READY=1` to systemd; an orderly stop at SIGTERM; the limit on open files; the cost of each handled message. |
| `standby` | The post of a unit on a host: `post(dir, name)` takes `<name>.lock` in `dir`, or waits as a standby for the process that has it. `FileLock`, an exclusive file lock on each platform. |
| `command` | `--json`, `--request FILE`, `health`, exit codes 0, 1, 2, 3, 10; `command::hub`, the hub of a command. In a stamped build its JSON health states `running_commit`, as a service's does. |
| `command_path` | Lexical slash paths for comparing command words with tracked or packed files. |
| `compile_command` | The compile command list of group gates, its SHA-256 (`classifier`), the classifier and the plan. Give `select` the steps that the gate would run: it returns the producers and what they need, in recipe order. Check a returned `script` against the exact bytes in the checkout before it runs. |
| `contract_check` | Checks a value, or a part of one by its place, against the contracts that a program was built with. Yes or no: `testing::schema` gives the reasons. |
| `way` | The override, its record, a message set aside, the reply, health, up, alive. |
| `log` | `tracing` to standard error, filtered by `HGL_AI_LOG`. |
| `redact` | The masking rule: credentials and home paths, in a text, a byte range or a diff; `credentials`, without the home paths; the escape and the cut of one line. |
| `schedule` (feature `schedule`) | Decode and check `doc.rules.v2` schedule rows, cron fields and windows. Use `ScheduleDef::check_for_key` with the map key and effective minimum period. |
| `windows` | Windows only. Pinned directories and file locks. `job` assigns a waiting worker to a private Job Object with a tree-wide commit limit and drains it before reuse. |
| `sys` | A command line as data (`Cmd`), and `System`, which runs it or stands in for the host in a test. `RealSystem` is for Unix; it drops stderr unless `Cmd::keep_stderr` asks for its first 4 KiB. `Within` sets a time limit that names its setting. |
| `tiers` | `integration_items!`, which leaves the integration cases out of the normal harness. |
| `testing` | `hub_suite`, `schema`, `player`, `command_player`, `contract`, `relay`; `hub_process` and `layout`, a real `nats-server` with the layout of the `hub.toml` files applied; `waits`, which fail where they do not end and assert coverage of open items. |

The kit reads a message only where its envelope is `envelope.v1`'s and it is exactly
`env` and `body`; one it cannot read is acknowledged and stops nothing. `Message::from_value`
reads one that is already JSON, by the same checks as `Message::decode` but for a key
given twice and the limit on nesting: those are for the parser of the value. The hub in
memory sends nothing that a reader cannot read. A request's `until` is the whole second
at or after the one asked, as the envelope carries it: the sender waits to it, and the
unit reads the request as late from it on. A request row's `roles` hold of a bridge's
asks only (`file.hub.v1`), and rows and grants name units by their declared identity,
the operator by the common `hub.toml`'s.

`Message::accepted_at()` returns the hub's original storage time for a request
or reply. A retained retry keeps that record's time and place. Use `place.seq`
for stream order. The sender's clock supplies `env.time` by default.

A request passed to another host is a copy, a later record, and `accepted_at()` is the
copy's time. `Message::original_accepted_at()` is the time of the request that the asker
sent, on a copy and on any other record. It is `None` for a copy whose original's time was
not kept: of a request that only reads, or passed by an earlier kit or on a choice that an
earlier kit wrote. In a test, `Message::with_original_accepted_at(time)` supplies it.

For a durable event, persist the id, firing time and body together. On every
attempt publish `Draft::new(kind, body).id(id).event_time(fired)`. The hub
still measures the duplicate window from storage. Requests, replies and notes
use the clock at sending.

`Hub::answer_once` keeps the first reply to a request record. A retry reads
that reply. When the same id admits a new record, the asker waits for its
own reply, even if the subject still holds an earlier refusal. A pass carries
the original request sequence. `answer_if_empty` still tests the whole subject
and `replace_reply` still replaces a saved target's reply.

Apply the hub layout before using `answer_once`. JetStream grants each unit
direct reads of its own reply subjects to compare the request sequence
and condition the write on the current reply sequence.

Programs of both kinds run side by side while hosts are upgraded, in any order.
A reply with a request sequence is held to it. One without, from an older
program, is taken by its content binding, so it can still be an earlier
record's. A pass or saved target without the sequence is answered without it.
There `answer_once` keeps a reply stored since the record was. A sequence-tagged
pass also carries the original request's acceptance time (`Hgl-Request-Accepted-At`)
so an untagged reply to that same record is preserved even if a router upgrades
between a lost ack and redelivery and stores a sequence-tagged pass beside the
older `pass:<kind>:<id>` pass. A sequence that cannot be read is not a missing one: the reply is skipped,
the pass malformed.
On a pass, an acceptance time that cannot be read makes the pass malformed
too.
Refusing those without is a change of its own, for when no host runs an older
version.

`Hub::event_next(filters, &after, &through)` reads the events up to a fixed place with
no consumer and no acknowledgement. Take `through` once from `Hub::events_tail()`, begin
after `Place::new(EVENTS, 0)` or a place kept earlier, and go on after each step's
`place()` until `EventStep::End`. Every place is accounted for: an `Event`, one `Unread`,
one `Passed` by the filters, or a `Gap` that names the places whose events the stream no
longer holds, as past its 14 days. A read that met a gap does not cover its range. Each
step is one call to the hub.

`Hub::event_batch(filters, &after, &through, limit)` returns up to `limit` steps in
the same order. Use a nonzero step count. Resume after the last returned place,
retry from the same cursor on error and stop on an empty batch. On a contiguous
stream JetStream seeks the next match per filter and checks coverage with stream
info. A quiet filter costs one subject lookup per batch. With interior deletions
or a batch beyond the current tail the kit reads individual places to distinguish
gaps. Neither API creates a reader.

To reuse the first retained copy of each ID after a client restart, save
`NatsHub::checkpoint_ids(&credential)` after fetching and pass the bytes to
`NatsHub::with_id_checkpoint` on the new connection. Choose the checkpoint
interval and keep the bytes private. They contain signed EVT and NOTE IDs and
places. A stream is saved and reused only with read access to all its subjects.
Otherwise the first lookup scans its headers again so a denied ID stays denied.
Reuse requires the same key, server process and stream creation time. Fetch
checks retention, the storage timestamp at the indexed boundary and whether
a restore filled any gaps. One deletion list covers all gaps in a stream.
Fetch reads new headers through a captured tail on a miss and checks the subject
of the stored message. If the reader skips a missing header or loses a known
copy while the tail advances, fetch checks the new suffix before reporting a miss.
Reconnecting invalidates the in-memory index.

`Hub::stream_state(of)` gives a stream as the hub has it at that call, in one answer:
its name, `of` as that stream stores it, when the hub made it, its last sequence, and the
keys, messages and bytes that the whole stream holds. A deletion marker counts as a key. `of`
is an event filter, a document or a filter over one unit's documents, so no unit builds a
NATS name: `doc.owner.thread.>` gives `KV_doc_owner` and `$KV.doc_owner.thread.>`. A
stream that was deleted and made again has another `created`, whatever its sequence. In a
test `MemoryHub::remake_stream` does that, and `cut("stream:<stream>", n)` fails a read.

To append an event only while nothing else came, take `Hub::events_fence(marker)`, read
the events up to its `seq` and publish with `Draft::expected_events_fence(&fence)`. The
marker is an event of a kind that the caller may publish and has a contract for. The kit
gives it a new ID that starts with `_kit-fence-`. `Hub::publish` refuses such an ID, so
a marker cannot be sent again, and an EVT that was made again does not end with it. The
refusal is the kit's: a raw NATS client, a copy of the stored events or a unit built
with an earlier kit is not held to it. A wrapper of a hub forwards `events_fence`. It
never holds the marker as it is sent. The hub compares the last sequence and ID as it
stores, and a mismatch is `HubError::Conflict`: take another fence. Each fence stores
one event. `Draft::expected_events_tail(seq)` compares the sequence alone, so a delayed
publish can land in an EVT that was made again and reached that sequence. An ID that the
hub still knows gets its first receipt, also from a replacement: compare `created` after
the publish.

Use `Hub::doc_list(prefix, reads)` for current documents with revisions and creation
times, in the same name order as `Hub::doc_keys(prefix)`. Both omit deletions.
On NATS, `doc_keys` takes a small place from one direct batch. For any other it
uses a filtered, headers-only consumer for the last message of each subject. It
pulls at most 256 headers at a time. If the server refuses the size, it halves
the request on the same consumer.
Each listing has a 256 MiB budget for retained names, counting each string's
capacity and four string slots for the set and result. Set it in bytes with
`NatsHub::with_key_listing_limit`. Exceeding it fails the listing, whichever way
the names come, as soon as they are too many. Split reads (below) also count the
deleted names that `STREAM.INFO` lists under the prefix. Where a prefix can
outgrow the budget, call `Hub::doc_keys_from(prefix, from)`: it gives the first names
that the budget has room for, and in `next` where to ask again. Each part reads all
headers under the prefix once more, always with a reader: an identity that is refused
one gets no parts. A hub around another has to pass the call on.

On NATS 2.11 and later (ADR-31, multi-subject requests)
`doc_list` asks once on `$JS.API.DIRECT.GET.KV_<bucket>` (imported as
`JS.HUB.API.DIRECT.GET.KV_<bucket>`). This needs a streaming reply and whole-bucket
read rights. A narrower grant keeps its filtered reader.

A wildcard matching over 1,024 subjects gets a 413. The kit asks for 4 MiB
per batch. The server otherwise uses `max_pending` (64 MiB by default).
At either limit `doc_list` starts over with a `STREAM.INFO` subject list and
reads each piece at its `up_to_seq`. The bucket must retain those revisions.
The stream creation time and connection generation must hold throughout.
An incomplete batch is retried from scratch or fails.

`doc_keys` first asks for one batch, values included, and takes the names from a complete
reply. Where the reply is partial it drops what came and starts over with a reader that
gives headers only. It does the same where the batch fails or gets no answer in 10 s. A 413
past 1,024 subjects brings no value. The reader costs the hub a look through the bucket,
which is why a small place does not use one. An identity that is refused the reader goes on
with the split reads of `doc_list`, which bring each value.
The kit keeps that refusal for the connection and for the filter of that reader alone.

`[kit] names_bytes` limits that first batch. The server also sends the value that crosses
the limit, and a reply that ends with it is complete. So a large place can bring up to the
limit and one value more before the reader starts.

```toml
[kit]
names_bytes = 4194304   # the default; a whole number from 1 to 4194304
```

Each listing reads the setting again. A bad value keeps the last good one.

When the server or the identity refuses batching, the kit warns once per
refused subject and uses a consumer. A refusal of `STREAM.INFO` affects
only split reads. On fallback `reads` bounds concurrent gets. A key lost
between listing and reading fails the call.

`Hub::doc_rows(prefix, reads)` gives the same documents as a stream and retains at most
`reads` of them, and all the names. On batches it lists the subjects once and reads pages of
`reads` names (at most 1,024) at that sequence, each with a batch and one `STREAM.INFO`.
Where the batch or `STREAM.INFO` is refused, `reads` bounds concurrent gets.

- A value that is not JSON is a `DocRow::Unread` with its name and revision. The rest comes.
- A failed listing fails the call. A later failure is an `Err`, the last item: what came
  before is not the whole listing.
- The bucket keeps 5 revisions of a key. Where a slow caller lets a listed one go before its
  page is read, the stream ends with an error. List again.
- A hub around another passes `doc_rows` on. The default cannot tell a value that is not JSON
  from another `Invalid` of `doc_get`, and gives each as `Unread` without a revision.

`Hub::doc_watch` gives the revisions of one bucket. Where the bucket is deleted and made
again, or put back from an older copy, its revisions start again, so the watch ends with
an error and never goes on in the new one: open another and read the document again. Only
its consumer lost, a watch goes on after the last revision that it gave.
On reconnect the watch ends with an error because restored files can reuse both
the creation time and revision. A fetch rebuilds its index on the new connection.
`Hub::doc_watch_all("doc.state.task.")` does the same for every document under a prefix,
with one reader on the hub: the current value of each, then each write and deletion.

`Hub::doc_hold("doc.state.task.")` holds a copy of those documents in memory, and
`Held::newest()` is the only way to read it. **It returns only when the copy has everything
that the hub held under the prefix when it was called.** So a unit that takes a wake finds
what the wake was published for, where a plain watch can still be behind it.

- A deleted document is not in it. Revisions that a later one replaced before they were read
  hold nothing up.
- It waits or gives an error, and never what it had before. After an error call it again: also
  where the hub is written to faster than it is read.
- With nothing written to the bucket it costs one question about its state. Else it costs five
  calls, and two or three more where the bucket is written to meanwhile, and reads what was
  written under the prefix since the call before.
- It keeps the bucket's state for that one question only where the state was the same before and
  after the read, in one life of the bucket: the same creation time, on the same connection.
  The hub gives a bucket that it restores a new creation time, and must stop for files that are
  put back in its store. Never swap those under a server that runs.
- After reconnecting, a completed copy resumes at its last revision if the bucket has the
  same creation time, its tail has not moved back and that revision still has its timestamp.
  After a read with concurrent writes or gaps in stored history, it also checks the subject
  list. It fills again if the pages disagree, a known key is gone or replay misses a listed key.
  On the same connection a later
  revision or deletion marker for the same key can also replace a missing last revision.
- Not seen: one revision taken out by hand with an older one of its key kept, where something
  else was written to the bucket during the call before or since. No unit may do it. The next
  write of that document mends it.
- The answer is a map by name that later calls do not change. The same `Arc` as in the last
  answer is a document not written since, so `Arc::ptr_eq` shows what need not be parsed again.
  After all was read again each is a new one.
- One that the hub holds and that is not JSON is an error at each call, until it is mended.
- Nothing is asked of a consumer that stands: the hub answers a write before it counts it as
  pending for its consumers, and a reader of some keys has no right to a consumer's state.
- In a test, `MemoryHub::gate("newest:doc.state.task.")` holds the next call back, and `cut`
  with that name fails it. A hub of a unit's own around the kit's passes `doc_hold` and
  `doc_hold_keys` on.

`Hub::doc_hold_keys("doc.state.task.")` holds only live names. `HeldKeys::newest()`
returns an `Arc<BTreeSet<String>>` with the same catch-up and rebuild guarantees.
It reads headers and skips JSON decoding, so an unreadable value still has a name.
Both sets count subjects, including deletion markers, with filtered `STREAM.INFO`
before reading on. Only a fill or rebuild needs a last-per-subject reader.

`Place` now has private reader metadata. Replace `Place { stream, seq }`
literals with `Place::new(&stream, seq)` and match with `Place { stream, seq, .. }`.
Serialized places still contain only `stream` and `seq`. A bare place has no
intake time. Use `.with_accepted_at(time)` to supply one in a test.

`Hub::send_note_to` addresses a `Seat` on `note.<key>`. Pass `Seat::note_filters`
or `SeatKind::note_filters` to `Hub::consume`. Control filters also take the old
`Hub::send_note` subject. `Seat::key` and `Seat::from_key` handle whole seats,
`key_token` and `read_key_token` individual parts. Use `Seat::written` for display.
`Draft::from_parts` stamps a worker or topic and its role, `Draft::binding` the
account and model. `Envelope::recipient` and `Envelope::from_seat` read either form.

For a bridge waiting on a later note, use `Hub::note_inbox(durable, &seat)`
with the same durable and one reader per seat. JetStream uses strict creation
on open and reopen. Only a pre-existing cap or another inactivity limit requires an update.
Keep the durable in place during this upgrade. Both hubs refuse a durable
with different note subjects. Order is immaterial.
Changing filters in place would retain old pending deliveries and could skip
newly matched notes behind the cursor.
JetStream can still return an older pending note or pull from a replacement
durable. A subject outside the seat's filters ends the inbox with an error
and leaves the note unsettled.
`opened_pending` counts all unacknowledged notes, including those inherited
from earlier filters, and `opened_through`
gives the delivered stream sequence. Earlier deliveries can still be renewed,
settled or redelivered. Keep reading even while some are outstanding.

A control seat reads its own notes and those of its topics through one durable:
`Hub::control_inbox(durable, name)` is that inbox on `note.control.<name>`,
`note.<name>` and `note.topic.<name>.*.*`, so a topic first named after the open
is read too. Everything else is as for `note_inbox`.

`expiring_note_inbox` and `expiring_control_inbox` take a time after which the hub removes
a durable that nothing pulls from. Each open sets it in place, and an open without one
takes it away. `note_readers()` lists the identity's own durables on NOTE with their
filters. `retire_note_reader(durable, after, empty_only)` sets the time to a short one, so
the hub removes the durable a little later; an open before then keeps it. A delivery with no
answer puts that off by up to twice the hub's acknowledgement wait. With `empty_only`
one that has a note waiting or unanswered is left alone, and the answer is `false`. The
caller holds the seat's lock, since two bridges of one host are one identity. A durable made
again gives each note that the stream still has, also one settled before: its reader has to know
those by its own record.

JetStream pulls one note on demand with no cap on outstanding acknowledgements.
Index held notes by place and id. Keep `Delivery::into_acker()` to release the
body and renew with `in_progress`. To read the body again, `nak` once when
ready. If a redelivery replaces a live handle, retire the old handle with
`superseded()` to avoid returning the replacement on drop. Acknowledge after
the recorded end, including at the destination of a move. Both hubs confirm
note settlement only through the acknowledgement floor. General JetStream
consumers still take one outstanding delivery per stream.

`Draft::host` addresses a request to one fleet host. `Hub::host` gives the host of
a per-host identity. A single identity takes every request. For a shared request,
a per-host service can implement `Unit::request_host` to read who owns the work
before writing anything. Return `Ok(None)` to act here or `Ok(Some(host))` to name
the owner. Only that instance checks the deadline and answers. A named request,
`health` or `override` skips this step.

`Service::addressed_only()` is for an instance that cannot do the unit's ordinary work. It
takes only what names its host or was passed to it, `health` and `override` too, and never
reads the shared requests. They wait at the hub for an instance that does. Such a service
needs a per-host identity.

A passed request stays with its host, with one exception: that host is away and has not
taken its copy (hgl-ai#3122). The original stays at the hub and is looked at again each
`Service::retry` until the copy is taken, so nobody has to ask again: an ask under the same
id stores nothing new. A host is away once its `alive.v1` is older than three of its beats,
by the hub's times. `request_host` is then asked again. Another host gets the request; the
same one, or one that is away too, refuses it with the reason, as does one that is late by
then. A copy that finds its request moved is dropped, and so is one of an earlier record
under the id, refused before a later one was passed to the same host. One that was taken stays with its host,
also where that is down. A service whose identity's host is not the name in its `up.v1` moves
nothing, and neither is a request moved that only reads. The player runs a named or passed example
under the destination identity and checks its reply.

## A request that only reads

A unit names its requests that change nothing: `Service::read_only(&["artifact"])` for
`req.<unit>.artifact`. The default is none. The kit writes no document of such a request,
neither `request-claim` nor `request-host`.

- In time, each delivery goes to the unit and is answered again.
- A late delivery goes to `Unit::late_request`, including after an earlier in-time
  delivery. Its default refusal preserves any reply already stored for the request.
- With no `request-claim`, another body under a used id is not refused for the id.
- With no host named, the service calls `Unit::request_host` at each delivery.
  The hub stores one pass per original request record within the `REQ` duplicate
  window (24 h, at least 600 s where set) among routers of the same pass ID format;
  during a rolling upgrade from an older router, a lost ack before upgrade can
  store one legacy pass and one sequence-tagged pass. A later record with the same
  kind and id can have its own pass while the first pass is still in that window.
  A delivery comes again after 300 s. A passed copy names its host, so it is
  not passed on. A redelivered original may also be answered, and a pass
  repeated after its window is one more read.

Each read-only name has room for sixteen concurrent deliveries, from routing through
acknowledgement. They may finish out of order. A full set of artifact reads leaves room
for log reads, health and requests that write. The service warns when a name fills.
It returns excess deliveries for retry after `Service::retry`, with a minimum delay of
one second. Already expired reads go through routing and the usual late answer instead.
Up to sixteen returns and late answers together can await confirmation before the
service pauses request intake. A graceful
stop drains admitted work. On a delivery error the service stops intake, finishes
the active serial operation and leaves pending reads for redelivery. It reports the
first error without waiting for those reads. Handlers share the service task, so
move blocking work off the async thread.

Every other request keeps its documents, so name only one that writes nothing.
For either kind of request, returning `Ok(false)` from `Unit::answer_or_later` gives
back that delivery for retry after `Service::retry`. The service continues handling
other requests.

## A command in a turn

`command::hub(&ctx, settings)` gives a command that ends its hub (hgl-ai#3654). With
`HGL_AI_RELAY` in `ctx.env`, which roles sets in a control seat's turn, it is the turn's
relay (`cmd.bridge.relay.v2`), with the token of `HGL_AI_NOTE_TOKEN`: `settings` is not
called and no credential is read. Without it `settings` gives the hub, as in every turn of
v2. A relay that is named and cannot be used is an error. A service connects by itself and
never calls this.

Each relay document read or list has 30 seconds to connect and get an answer.
Set `HGL_AI_RELAY_READ_WAIT_S` to a positive whole number of seconds to change
that limit. Expiry gives `Unreachable`. Requests keep their own deadlines.

| Through the relay | |
| --- | --- |
| `doc_get`, `doc_get_at`, `doc_keys`, `doc_list`, `doc_rows` | As on the hub, but `Doc::created` is the Unix epoch: the relay does not give it. |
| `request` | The bridge gives the id and the version and stamps the seat; the draft's own are not sent. So a draft with an earlier id asks for the first time, and a command's `--id` has no use in a turn. Of the reply only the body is the unit's. |
| No answer to a request | `NoAnswer` with the bridge's id. Where the relay closes or the wait ends with no line, it is an error: the request may have been sent and its id is not known, so look before it is repeated. |
| A request to one host, and any other call | Refused, with nothing sent. |
| No endpoint | `Unreachable`, exit code 10. |

The command checks the request deadline before connecting and again before sending.
It reads at most 7 MiB plus 64 KiB per reply line, the bridge's request limit. An
oversized reply leaves the outcome of a send unknown.

`testing::relay::PlayedRelay` is that endpoint in front of a hub in memory. Give a command
its `env()` as `ctx.env`; `exchanges()` has the lines, in the contract's form.

## Starting a new event reader

`Service::start_back(StartBack::new(platform, peers))` starts a new EVT
durable two hours back by hub acceptance time. Pass the local OS and
architecture together and each configured peer's host and platform.
`StartBack::window` changes the interval. All event filters start together.
Only another host of the same unit and platform with that durable on EVT
counts. Without one, on a failed lookup or without the setting, replay
starts at the first retained event. Existing names keep their place.
If a pull loses its reader, the kit recreates it from the first retained
event because the peer may also be gone.
Standby wrappers must forward `Hub::consume_with_start` on activation.

## Inspecting a durable reader

`Hub::reader_state("state", "state", EVENTS)` reads the state of `state~state`
without opening it, pulling a message or settling a delivery. It needs the stream's
consumer information right. Only a missing reader returns `Ok(None)`. A refusal or
an unavailable hub returns an error.

Compare `settled` (the stream sequence at the acknowledgement floor) only while
`created` stays the same. A replacement starts its own history. `waiting` counts
matching messages still to deliver and deliveries still awaiting settlement.

## Read rights

`Layout::with_units` takes each `unit.toml` beside the `hub.toml` files
(`Layout::read_with_units` reads both from a tree). A unit then reads its own names, what
its `consumes` lists and what its `access` rows add. Any other read is `Denied`. One with
no `unit.toml` has its rows and its own bucket. The operator is no unit and reads
everything. Without `with_units` every read stays open, as **install** has it until it
gives the files.

| Read | Who refuses it |
| --- | --- |
| A document | The hub, by bucket and by the contract's keys. Common per-unit document contracts map across every unit's bucket: `alive.v1` to `doc.*.alive.>`, `work-pass.v1` to `doc.*.pass.>`, and `wait.v1` to `doc.*.wait.>`. The names of a bucket's keys are not hidden from a unit that reads some of them. |
| A note | The hub: all notes, for a unit that consumes one or `envelope.v1`, or none. |
| An event | The kit's client, by the marks that the hub has on the unit's key. The hub gives each unit with a `unit.toml` the whole stream: JetStream checks no right against the filters of a consumer with several, nor against the subject behind a sequence. So a client that is not the kit's can read every event. |

The marks are read on connecting. After a change of the layout a unit connects anew.
`fetch` by a unit that reads no note gives `None` for a note's id. Where the unit writes
notes it is `Denied` for each id that is not a stored event's, as the id may be of its own
note. So a unit that writes notes and asks for an event that may not be out yet, or for a
note that it sent, needs the read of the notes. If it consumes none, a row gives it:
`target = { kind = "stream", stream = "NOTE" }`, `access = "r"`.

Once `Player::limit_reads` gives a unit a `unit.toml`, the hub in memory adds the
reads from `MemoryHub::rights`. A `stream` of `EVT` or `NOTE` and `keys` with `>`
give all reads of those names. Narrower rows count by operation. On both hubs
`stream-info` gives the stream's state alone. A `canary` gives the bucket's state,
the current value of a key and its value at a revision, without a reader.

## The contracts in the program

A program carries the contracts that it was built with (hgl-ai#4083): each schema and each
`hub.toml` of the tree's `contracts/`, as text, 1.6 MB. So an old and a new version of a unit
on one host each read their own. Only a program that uses `Contracts`, `Schemas` or
`Layout::built` holds them, whichever way it opens them.

| From the program | In place of |
| --- | --- |
| `Contracts::built()` | `Contracts::open(&[dir])` |
| `Layout::built()` | `Layout::read(dir)` |
| `Schemas::built()` | `Schemas::new(&[dir])` |

- No directory is read, and there is nothing to stage or clean up. `Contracts::schema(id)`
  gives the path in the tree, `contracts/<unit>/<id>.schema.json`, which names the schema and
  is no file of the host.
- The examples are not in it: `examples` is an error there. Tests read the tree's or a pack's.

## Shared service timing

The host's entries under `kit` in `doc.rules.v2` override `[kit]` for
`alive_every`, `silent_after`, `ready_every`, `stop_for`, `job_look_again`,
`pull_for` and `return_after_s`. Durations in rules are whole seconds. A service
starts with its local settings and applies the latest rules once it can read
them. A unit whose identity may not read the rules keeps its local timing.
Removing a rule restores the host file value or its default. An invalid update
keeps the last usable overrides and reports a `kit_rules` health warning.
An interval already in use runs to its original deadline.

## The sign that a service runs

A service writes `doc.<unit>.alive.<host>` (`alive.v1`) as it starts and then every
`alive_every`, from a task of its own, until it ends. It proves that the process runs and
reaches the hub, not that its work goes on: that is `req.<unit>.health`. A reader takes it as
silent once it is older than `silent_after` times `every_s`. `Alive` has 3 where a record
does not state `silent_after`. `Alive::name(unit, host)` is its name.

`Alive::sign(value, written, now)` is the one answer to whether a service is silent:
`Sign::Alive`, `Sign::Silent { since }` or `Sign::Unreadable`, for a value that does not
decode as `Alive`. It does not check the schema: an `at` that is no stamp, or a count of 0,
still decodes. Take `written` and `now` from one clock: the document's `created` and a time
of the hub. Whether there is a record, and whether it is of the unit and host asked for, the
reader checks itself.

```toml
[kit]
alive_every = "60s"   # the default; from 1s to 600s
silent_after = 3      # the default; from 2 to 100 beats
```

- The table is read again at each beat, so a change needs no restart. A bad value keeps the
  last good one. The values in force are `every_s` and `silent_after` of the record.
- A write that fails is logged and tried at the next beat. While one fails, or a setting is
  refused, health has the warning `alive`.
- Of two processes of a unit on one host both write, and the last one stands; `id` is that of
  its `up`. A host with no name has no record.
- A document there that is no `alive.v1` is the unit's own and is left: a builder with an
  identity per host has one, and so no sign of the kit's.
- A unit that consumes `alive.v1` reads `doc.*.alive.>`: these keys of each unit's bucket and
  no other. The harness gives it the examples under the names that their values have.

## Open files

`Service::start` first raises the process's soft limit on open files to 65,536 (`nofile::SERVICE`), since launchd gives a service 256 (hgl-ai#7997).
Where the hard limit or, on macOS, `kern.maxfilesperproc` is lower, it takes that.
A higher soft limit stays, and the hard limit is never changed.
The check `open-files` of health has the limit in force, and warns where the raise or the read failed; the service goes on.

A program that the service starts inherits the raised limit.
A unit whose children must not have it reads `nofile::limits` before `start`, and sets that between fork and exec with `nofile::set`, as the bridge does for its turns.
A command starts no `Service`, so it keeps the limit of its caller unless it calls `nofile::raise_to` itself; `tree` is to do so (hgl-ai#8044).
Windows has no such limit, and no such check.

## How much a unit's bucket holds

The health of each service has the row `bucket`: the keys with the deletion markers, the
messages and the GB (10^9 bytes) of `KV_doc_<unit>`. It warns above a limit and never fails.

```toml
[kit]
bucket_keys = 150000   # the default; from 1 to 1000000000
bucket_gb = 10         # the default; from 1 to 100000
```

- The hub is asked when health is, at most once in ten minutes, and not while an earlier
  question waits. The row says when the figures were read.
- No health waits for the answer. It gives the figures of the last one, and the new ones once
  the hub has answered. A question that waits for 2 s or fails gives a warning that the hub
  does not say, with the last figures where there are any.
- In a test `Status::bucket_reads` counts the answers, and `MemoryHub::weigh` sets the bytes.
- The limits are read again at each health, so a change needs no restart. A bad value keeps
  the last good one, and the row warns of it.

## What a handled message cost

`Status::worked` has each run of `Unit::handle`: the place, the id and the kind of the message,
and its `Cost`, the milliseconds, the hub calls and the writes among them. It keeps the last
`Service::history` runs (1024), of this process alone. The health of each service has the row
`handled`, which names the five slowest of them, the slowest first. It never warns.

`hgl-ai GROUP handled [--unit UNIT] [--host HOST] [--json]` shows the operator every run kept,
the newest first. It asks `req.<unit>.health` with the body `{"handled": true}`, for which the
row has them all. The service answers between two messages; the command waits 60 s.

- `GROUP` is a command group with the unit's own name, such as `coordinator`, or one that the
  program declares with `Command::groups`. Anywhere else the word `handled` is the unit's.
  A program that declares none gets the words itself, also after another group of its unit.
- Without `--unit` it asks the program's own unit, and with it any other service, whose program
  then need not have the command: `hgl-ai coordinator handled --unit lander` asks the lander.
  On a Mac, where no coordinator is installed, `bridge` has it. The forge's program on macOS
  and the builder's on Windows do not: they refuse the words before the kit sees them. Ask those
  services as `hgl-ai coordinator handled --unit builder --host HOST`.
- `--host` names the instance of a unit that runs on each host.
- The hub is that of `[hub]` in the operator's host file.

What the figures mean:

- A message that is tried again has one run for each try, and a run that is cut off counts too.
- The calls are those that the handler makes through `ctx.hub`. One that reads many documents
  is one call. Not counted: what a `Held` or a stream reads later, calls through another hub
  that the unit keeps, and the kit's own calls before and after the handler.
- The time is that of the handler alone, on a clock that no change of the host's time moves.
  It leaves out the kit's renewal of a retry, during which the handler stands still. A retry
  that was taken too late to run the handler is no run.

## Windows services

For an own-process service call `service::scm::dispatch` from main before starting
the runtime. Its callback runs one worker. In this mode `Service` reports running
after publishing `up` and passing the same checks as for systemd. A healthy standby
qualifies. Match the instance ID of `up` and health to verify takeover separately.

Feed `Stop::recv` into the worker’s orderly stop path. Stop and preshutdown together
produce one signal. Call `scm::progress` on actual startup or drain milestones.
At startup the host reads `[kit]` settings `scm_start_hint` (default `90s`) and
`scm_stop_hint` (default `60s`). Set each to cover the longest expected gap
between progress reports for that phase. Both accept 1 to 4294967 seconds.
These local bootstrap estimates are read before the hub connection. They do not change
the worker’s deadlines.

A launcher with a separate Windows job owner can call
`windows::job::resolve_drain_interval` and pass its `seconds()` as a decimal
argument. The owner parses a `DrainInterval` and calls `Job::finish_with_interval`.
A standalone owner can call `Job::finish` to resolve timing in its own process.

Finish cleanup before returning. Success after a stop reports a clean exit.
Use `scm::dispatch_with_exit` to return `Exit::Retired` at startup when the pair's
journal retires the slot. This also reports a clean exit. Use `Exit::Returned`
for ordinary success.
On worker error the dispatcher sends the redacted error chain to the Windows
Application log under the service name before reporting `SERVICE_STOPPED`.
Configure SCM restart actions and `SERVICE_CONFIG_FAILURE_ACTIONS_FLAG` so a
reported failure also restarts the service. The dispatcher never restarts a worker.

On Windows each step runs in a job. After the step, `windows::job::Job::finish` ends what is
left in it and waits until Windows counts no process there. Windows tells of each end, but
may lose word, so the count is read again after `[kit] job_look_again` (default `1s`, from 1s
to 60s) without any. It is read for each job, so a change needs no restart. A bad value
gives a line in the log and the default.

## Ready, for systemd

Under `Type=notify` a service sends `READY=1` to `NOTIFY_SOCKET` once: when it takes its
requests and no check of its health fails. A warning does not hold it up. Until then health
is asked again every `ready_every`, and health has the warning `ready` with what fails and
the wait in force. It is asked also while the unit handles a message or a request, however
long that takes, so `Unit::checks` can run beside them. Without `NOTIFY_SOCKET`, as under `Type=exec` and on macOS, nothing
changes.

```toml
[kit]
ready_every = "5s"   # the default; from 1s to 60s
```

- The table is read again at each try, so a change needs no restart. A bad value keeps the
  last good one.
- systemd ends a start that is not ready in `TimeoutStartSec`. So a unit whose check fails
  until someone mends it does not stay up under `Type=notify`, and its own way out is not
  served for longer than that.
- `command::main` takes `NOTIFY_SOCKET` out of the environment, so no program that the
  service starts has it. A custom `main` can call `unsafe { service::take_socket() }`
  before starting any other thread.
- `Service::notify_socket` gives a test its own socket.
- A program that runs without a `Service`, such as deploy's agent, awaits
  `service::tell_ready` beside its work, once it does that work. It asks no health. A notice
  that cannot be sent is logged and tried again every `ready_every`.

## Missing NATS answers

Each NATS connection reads these host settings when it opens. Defaults follow.

```toml
[kit]
hub_retry = "1s"
hub_retry_max = "8s"
hub_away = "60s"
serial_ack_wait = "300s"
serial_progress = "5s"
```

An unanswered operation logs its subject or action, elapsed time and next pause.
The pause doubles up to the maximum. Each pause setting accepts 1–60 s and
the maximum is capped at half the outage limit (1–3600 s). Once the limit
is spent the call returns `Unreachable` (exit 10 if propagated). Other traffic
cannot reset its budget. Permission, validation and revision errors return
immediately. Initial connection failure still goes to the caller.
The budget includes the first call. A batch starts a fresh budget only when it
advances past the previous scan position. A held set counts the messages since its
last fill began. Replaying earlier batches successfully
preserves the remaining budget and retry pause for the missing batch.
The first pull reserves time for a pause and another idle expiry. A retry
shortens the server wait to at most half the time left. A request deadline covers publishing and
waiting for a reply. An immediate deadline still sends once without retry.

- Events and notes reuse the encoded message and ID. Requests reuse kind
  and ID, passes also keep the move number. Each reply or replacement
  retains its own ID across attempts. The layout remembers IDs for a day.
  Tail conditions and first-reply conditions stay on the publish.
- Document creates compare against zero or the original deletion marker.
  Updates and purges compare against the supplied live revision. Each write
  that leaves room within `MAX_DOC_BYTES` carries a unique `Nats-Msg-Id`.
  Where a repeat conflicts on the same connection, the kit probes the hub's
  duplicate index and then checks the live entry's message ID; only that
  write's own committed revision succeeds, while another writer (even of the
  identical value) remains a conflict. A full document whose payload plus CAS
  header leaves no room for `Nats-Msg-Id` omits the ID so previously valid
  full documents still fit, and sends once so a lost reply returns
  `Unreachable` rather than retrying into a false conflict.
  A reconnect during lookup or readback stops the write with an error rather
  than reporting a definite conflict. After publication the outcome may be
  unknown. A restored bucket can reuse a revision, so read the document again
  before deciding what to do.
- Consumer creation repeats the same name and settings. A broken batch
  resumes on a fresh reader from verified state.
- ACK and TERM settle the same delivery. Progress renews its wait. A NAK
  may already have returned it. On missing confirmation the kit probes
  the hub within the remaining budget. If reachable, the caller continues
  with a logged uncertain return. A retry probes only. Cancellation and
  drop cannot repeat the NAK. If it never arrived, the hub's expiry
  governs redelivery and the requested delay may be lost.

Serial event and note readers send progress while holding a delivery, even
during retry. An issued pull runs through receipt and starts renewal even
if the caller is busy with another handler. The interval (1–100 s) is capped at a third of the wait (1–300 s).
A crash stops progress. JetStream can then redeliver after one wait from the
last extension. This requires a running executor and a connection able to
carry extensions while work continues.

**Rollout** Default to 300 s even on replacement. An old handle can pull
by name without reopening. Only after all legacy readers and their pulls
have drained and cannot restart, set `serial_ack_wait` to e.g. `"15s"` on
all readers. A short wait requires strict creation or an identical bind. If a legacy reader created or updated the durable, the
fallback uses 300 s. No opener shortens an existing wait. For an existing
serial durable, stop all holders and prevent legacy restarts, drain pulls
and outstanding deliveries, then have the hub administrator update the
wait in place to match the new setting before restarting. Keep the cursor.
A filter change or rollback can restore 300 s. Request readers
remain uncapped, with `ack_wait` (below) in a service and 300 s without one. Seat and
control inboxes remain uncapped with their existing 300 s wait.

## A hub that is slow to answer

`NatsHub::connect_waiting` lets a unit set its own timeout for reading or
writing one document. It replaces the usual 5 s write and 10 s read timeouts.
A longer wait can save work when the hub stalls, but delays detection of an
outage. The caller controls retries for single-document reads and writes,
including reads by revision. Each request for a document gets the configured
wait even if it exceeds `hub_away`. Event publishes keep their usual
acknowledgement timeout and retry with the same message ID.
After `HubError::Unreachable` a write may have succeeded, so read the
document before writing at its revision.

## Opening a reader

Each creation attempt reads `[kit] create_for` from the host file. The default is
`"60s"`. Accept 6 to 600 seconds and keep the last good value on error.
The opening deadline is still `hub_away`. To leave room for a retry, each
attempt reserves six seconds or half that budget, whichever is smaller.
Within the deadline a timed-out creation request gets up to three retries
with the same name and configuration. The pauses grow from 0.5–1 second
to 1–2 and 2–4 seconds, capped at a quarter of `hub_away`.

## What a reader gives back as it stops

A reader of requests, events or notes that stops does not end its last pull. It hears it
to its end and gives back what came, so that the next process of the unit has it at once
without waiting for redelivery. A service says that it has stopped once that is done, so
a stop takes up to `pull_for` longer.

```toml
[kit]
pull_for = "2s"   # how long the hub keeps one pull: the default; from 1s to 30s
```

- The table is read again at each pull, so a change needs no restart. A bad value keeps the
  last good one. The value in force is logged as it changes.
- Where the hub does not answer, a stop goes on 5 s after the pull's end, and 10 s more where
  it does not confirm what is given back.
- A service waits for the readers that its own task holds, through a hub that a unit puts
  around the kit's too. A reader in another task, as a bridge's inboxes, gives back in the
  background: keep the runtime for it.
- A process that is killed gives nothing back: a request comes again after `ack_wait`
  (below), an event or a note after its reader's wait, 300 s or `serial_ack_wait`.

## A message that is worked on, or put off

```toml
[kit]
ack_wait = "300s"   # of requests: the default and the most; from 90s
retry = "30s"       # the default and the most; from 1s
```

- From the first read for a message or a request to its settlement the service tries to
  extend its delivery every 30 s, and that of a stuck message while it waits. So work may
  take longer than the wait, which is how long the hub waits for a process that was killed:
  `ack_wait` for a request. The reader of events or notes has a wait of its own, and extends
  what it holds too (`serial_ack_wait`, `serial_progress`, above).
- That is no promise of one delivery. Where the runtime stalls, the hub does not get the
  extensions or a settlement is slow, the message can come again while its work runs. A
  unit still has to bear that.
- `Delivery::keep_while` is the same for a unit that reads by itself, with its own interval
  and its own way with a try that failed.
- `retry`: how long a stuck message, a deferred reply or an override left waiting takes
  before it is tried again. `Service::retry` takes its place.
- Both are read as the service starts. A bad value gives a line in the log and the default.
- The hosts of a unit share the consumer of its requests: the last one to open it sets its
  wait.
- A reader of requests that a unit opens without a service, and each note inbox, keep
  `ACK_WAIT` (300 s): nothing extends their deliveries for them.

## The journal

`journal::Lane` is one line of a unit's work, as a task, in one document. `commit` writes the
state and what is to go out in one put-if-revision, then sends it. Each send has its id from
that write, so after a stop it is the same one that is sent again.

- The order of an owner: `open` each of `lanes` at the start; `take` a message, then
  acknowledge it; for each `cause` its step, then `done`; `wait` for answers, wakes,
  changes and what another lane hands over.
- A step that did not reach `done` is given again. It sees the state that its commits left,
  and does by it only what is left.
- After an error drop the lane and open it again: the write may have been made.
- One process owns a lane. Where another one moved it on, the first has `HubError::Conflict`
  and sends nothing.
- `take` keeps the message whole, one over 4 KiB in a document of its own under
  `doc.<unit>.lane-input.<key>.`, so a held lane has it for longer than the hub's 14 days.
  The lane names that document before it is written, so a stop at any point leaves none
  behind: `done`, the next `open` or `sweep` deletes it. It is written by
  `Hub::doc_create_new`, which the hub refuses after the deletion, however late it comes
  within half a day. A hub that a unit puts around the kit's passes that call on.
- An effect that no write says is sent goes again by its age, from its commit:

  | Age | |
  | --- | --- |
  | to 23 h | Sent again under its id: the hub stores it once. |
  | to 14 days less 1 h | Looked for by its id, and sent where the hub has none. |
  | past that, or where the unit may not read what it sent | In doubt. It is kept and not sent, nor is what comes after it. |

- While an effect is in doubt, `held` says so, `doubt` gives the effect, and no step
  commits. Whoever looked calls `resolve`: `true`, it was sent; `false`, it is sent now.
  Then the rest goes out in its order. An ask has its turn there too: none goes out before
  what was committed ahead of it.
- The journal gives each event and note its id, and `commit` refuses a draft that has one:
  the hub takes a used id for what it already has. An ask may have its own, for a state
  that names it. Under the id of an earlier ask it is that ask again, and with another
  body its cause is `NoAnswer`.
- An ask waits for 5 min at most (within the hub's minimum 10 min `reply_age_seconds`).
  Past its `until` it is not asked again, and its cause is `NoAnswer`, also where an answer
  came while no process waited for it.
- `commit` refuses what the hub would never take, as a wrong name, seat or size.
- `take` knows a message given again by its place, so it is for a serial durable. A message
  from before the last one taken, as from an `unskip`, is not appended.
- A closed lane's document stays until the hub has the acknowledgement of its messages, and
  the lanes that handed to it know that they did. `sweep` deletes it then: call it after
  the last acknowledgement, and for each closed lane at the start and from time to time.
- In a `Service`, a unit that implements `Unit::lane` gives each message its lane key;
  `None` keeps the unit's shared serial path. Keyed messages are appended to
  `doc.<unit>.lane.<key>` and acknowledged immediately, and steps run through `Unit::step`
  (defaulting to `Unit::handle` for messages) in EVT order up to `[kit] lanes_at_once`
  (default `1`, from `1` to `64`). A held lane stops only itself and retries on `retry`;
  while the shared lane is held no lane starts a step. `skip` and `unskip` act on a held
  lane entry. At start the service lists `doc.<unit>.lane.` once to resume open lanes.
  `health` includes a `lanes` check once lanes are used, failing when a lane is held and
  warning above `[kit] lane_warn` (default `100`, reread on health).

## A service that starts beside the one it replaces

`Service::standby(open)` starts a standby. Until `open` is true it publishes `up`, answers
health with the check `standby` and the unit's own, gives every other request back to the
hub, and opens no consumer of events. Then it takes work as any service, and stays open
whatever `open` says later. Open it once `standby::post` says that this process has the post.
Where `open` is true already as it starts, it is no standby but an ordinary service.
`Service::standby` leaves the `health.v1` `standby` field out: only a unit that implements
`Unit::standby` sets it, for same-host takeover.

```toml
[kit]
return_after_s = 2   # when the hub gives a returned request again: the default; from 1 to 300
```

- A rule `kit.return_after_s` for the host goes before the table ("Shared service timing").
  A bad update of the rules keeps the last good ones, and health has the warning `kit_rules`.
- The table is read again at each return, so a change needs no restart. A bad value keeps the
  last good one. Health has the warning `return_after_s` for it while no rule gives the wait.
- The running service of a standby opens the events' consumer, once `open` is true. Where that
  fails, the service ends with the error: `Running::join` and the stops return it. Where
  `open` was true as it started, `start` opens the consumer and returns the error.
- The unit is asked for its checks and `standby` meanwhile, and for nothing else. A request that the kit
  cannot read is acknowledged, as by any service.

## Stopped by SIGTERM

`Running::join` takes SIGTERM as `stop` (hgl-ai#4869): the running message or request is
finished, no other starts, and `join` returns `Ok`. One that is not done within `stop_for`
is ended where it is, and the hub has it back at once, so the next process gets it without
waiting for redelivery.

```toml
[kit]
stop_for = "60s"   # the default; from 1s to 3600s
```

- The table is read as the service starts, at each health and at the signal, so a change
  needs no restart. A bad value keeps the last good one, and health has the warning
  `stop_for` with the value in force. The stop logs it (`HGL_AI_LOG=info`).
- After `stop_for` a stop still waits for its readers (above). Keep the sum under
  `TimeoutStopSec`, 90 s by default: systemd kills what is left then.
- What the program runs beside `join` goes on until `join` returns.
- A program that listens for SIGTERM itself, since it also stops for another reason, calls
  `stop_in_time` at the signal: the same stop, with `stop_for` (hgl-ai#5062). `stop` has no
  limit, and `stop_unless` has the program's own. To begin a stop without a limit and
  start `stop_for` if SIGTERM arrives during it, pass the signal future to
  `stop_in_time_on`. To drain with `stop_for` and still end at once where a lease
  is lost, pass the loss to `stop_in_time_unless`: `None` says that it ended so. Only `join`
  installs a listener. One that only awaits `Running::wait` is ended by the signal at once.
- Where a former process still holds a message, as where it was killed, or the hub gave one
  to its last pull after its end, the check `messages` of health warns: `waits for a message
  that the former process holds, until TIME`. That is for what the service consumes, once a
  pull waits behind it; a held request holds up no other. `TIME` counts from the delivery. If
  the former process extended it, the message comes later, and health then gives a later
  `TIME`.

## Tests from a pack

The kit's test programs run from a pack with no checkout, which may be read-only:

| In the pack | |
| --- | --- |
| `tests/<program>` | `hgl_ai_kit`, `contracts`, `harness`, `sample_unit`. The `integration` feature adds `command_main`, `nats`, `proc` and more tests in `hgl_ai_kit`. The contracts alone need `contracts`. |
| `contracts/` | The tree's, whole. |
| `kit/tests/fixtures/`, `kit/tests/sample_unit/unit.toml` | At those paths for each program except `command_main` and `proc`, which read none of the data. |

A program in a directory `tests` reads the pack around it, and never the checkout that
built it. It refuses a pack in which a JSON or TOML file of these is missing, changed since
the build or not of it, by name. `build.rs` lists them for the test programs; no unit has
the list. Of the host the tests need `nats-server` on `PATH` for the feature
`integration`, `sh` and the common tools (`setsid` on Linux), and a temporary directory
(`TMPDIR`) to write to.

## Leases

`lock_acquire(hub, name, holder, ttl)` takes one document. It starts as an
empty object if missing. For a contract with required fields, seed the object
with `doc_create` first. Reserve `_lease` for the kit. Use `lock_get` for the
live holder and `lock_take_over` with the observed record for a known dead one.

Read `lease.value()` and keep `lease.revision()` with it. Call
`fenced_write(&mut lease, revision, object)` to replace those fields. Every
acquisition, refresh, write and release compares and moves the same revision.
A successor fences even a delayed write. Keep all fields that must change
together in that document. Separate keys and external actions have no such
guarantee. All writers must follow the protocol.

Refresh well within the TTL. Expiry uses `Hub::clock` and assumes synchronized
clocks. At expiry another holder can take over. An update already in flight
can still win before that takeover. A data write never extends the lease.
If a refresh reply was lost, the next operation can adopt that refresh
only when its token, deadline and protected fields match.

### Recovering an unanswered data write

Stop the writer and its refreshes. Save `lease.record().clone()` and read
the document with `hub.doc_get(name)`. An unanswered write may have committed
and left your record live at a revision the old handle cannot use.
`release()` consumes the handle and keeps the data. A result of `false`
means it cleared nothing, even if your own record is still live.

If the live record matches your saved record, call
`lock_take_over(hub, name, holder, ttl, &saved)` to fence the abandoned writer.
If free or expired, use `lock_acquire`. Leave a different live holder alone.
On a conflict, read again. Check the new lease's `value()` for the operation
before retrying it. The old write could have arrived after the first read.
Use an operation id in the protected data if the result would be ambiguous.

## Kit documents

The kit's own documents, which no other unit reads (`units/README.md`, rule 8):

| Document | |
| --- | --- |
| `doc.<unit>.request-host.<kind>.<id>` | The choice of host for a shared request, whether it was passed and whether that host has `taken` its copy, so a redelivery follows the same decision. A host writes `taken` before it acts; until then another instance may write another choice (`moves` counts them, `from` is the original that it was made for, `accepted_at` when the hub took that, and `origins` when the hub took other originals forwarded on the same choice) or `refused` over it, where the host is away. Each is put-if-revision, so never both. None for a request that only reads. |
| `doc.<unit>.request-claim.<kind>.<id>` | What was first decided of a request of the unit's own, taken in time or refused as late, with the digest of its fixed envelope and body and its place: written once, before the unit is asked or the refusal is sent, so of two deliveries the first to write decides for both. One taken goes to the unit again however late it comes, as where the unit stopped before the hub had its answer; another request under its id is refused. One refused as late and asked again, a later record, is decided anew. Kept, as the other documents of a request are: a purge would leave a marker of its size under the same key. None for a request that only reads. |
| `doc.<unit>.override-claim.<id>` | An override's first write: a refusal (late, or no override), which is spent; or the claim to act, with the fixed envelope, the body and the event's id; then that its record is published. A unit's way that answers not yet (`Unit::way_or_later`) leaves the claim with no record and no reply, and is asked again each `Service::retry`, until it is done or refused. |
| `doc.<unit>.override.<id>` | Its record (`override-record.v1`), written once, also of a refusal of a well-formed override; `evt.<unit>.override` is published from it. A request over a bound of `override.v2` is refused before the way runs, and its record has `cut`. A `set_aside` over the contract's bounds is cut, and its last entry says so. A done reply has the record's `set_aside` in its `value`, also when asked again, and no `value` where there is none. |
| `doc.<unit>.override-part.<request>.<side>.<n>` | One part of a rewrite's `before` or `after` (`override-part.v1`), where the event has no room for the record with it inline. A way gives the whole value; the kit writes the parts, then the record. `Record::value` reads it back. |
| `doc.<unit>.override-plan.<id>` | Which values of that rewrite are in parts, with their digests, and the attempt that writes them. An attempt takes it by revision before it writes a part, and writes only while it holds it; once it says `written`, no attempt writes a part. |
| `doc.<unit>.aside.<id>` | A message set aside (`aside.v1`), and `accepted_at`, when the hub took it. An `unskip` takes it by revision once the `skip` that set it down has a published `done` record of it, under an attempt and a lease that it renews while the unit has the message. An attempt whose lease is taken over or ends unrenewed stops the unit's work, whose hub refuses the effects that start from then on; another takes over a retry after the lease ends. An effect started in the lease that the hub applies more than a retry later may land after the takeover: a unit keys a message's work by its id. The aside must hold the message that its key names. It writes `given` or `refused` before its record. |
| `doc.<unit>.stuck.<id>` | A message that the unit could not get past, whole at its place, when the hub took it, and its delivery's state: `stuck`, `trying`, `past`, `aside`, `termed`. It names the consumer whose delivery it is; only that consumer's settlement moves it on. Each step is put-if-revision; `past` is written before the delivery is acknowledged, and `termed` after it is terminated. A `skip` is done once it is `termed`, or the hub says the delivery is settled. |

The kit bounds the stuck reason like an override refusal and keeps the whole event.
During a retry it renews `retry_until` halfway through the longer of the acknowledgement
wait and two retry intervals. A failed or expired renewal stops the handler and
closes its hub to new writes. If the event is gone and the retry has expired,
any host can record a `skip` refusal and leave the message intact. A settled
delivery that a unit retries in its own queue stays with that unit.

After acknowledgement the memory hub purges only revisions older than `past`
for that key, checking the bucket generation under the same lock. JetStream
cannot bind a filtered purge to a bucket generation. Unit clients warn and
leave those revisions for administrator maintenance (hgl-ai#7594).

Enable `hub::nats::maintenance::BucketMaintenance` only when every replacement
and restore of a document bucket uses the same protocol. With the hub admin
context, call `acquire` for the unit before replacement and `finish` only
after confirmation. A separate persistent stream `MAINT_doc_<unit>` holds
the lock. Never expire it. After interruption, exclude the previous holder
and drain outstanding operations before manually removing an abandoned lock.
No unit needs a stream purge grant.

For cleanup, acquire the same lock and call `reclaim` with the configured
nonzero record budget. It releases the lock on success. Start each history
with `None`, then pass back `Page::next` until it returns `None`. The first
page fixes the last sequence to scan so new writes cannot prolong the pass.
Start another pass to revisit pending acknowledgements and cover new writes.
Only a settled consumer floor permits
trimming before `past`. Only the coordinator's evidence part keys lose their
`PURGE` markers, through the observed sequence (hgl-ai#7489).

**A unit deletes, install sweeps.** `doc_delete` leaves a marker under its key, and a
listing reads every marker. `BucketMaintenance::sweep` takes them away, in any unit's
bucket: each key with a `DEL` or `PURGE` marker of an age that the caller gives, by its
exact subject and up to that marker, so a later value stays. No key for each event for
good: a unit that makes one for each event, request or try deletes it once it is done
with, and the sweep does the rest. What nothing deletes, no sweep takes.

No unit purges. A purge names a stream, a subject and a sequence, and not which bucket of
that name it means, so it is safe only under the lock that keeps replacement out. The right
to it is the right to empty the stream. Both stay with the administrator.

A call reads at most `records` records, without their values, and ends at the first one
younger than the age. Pass `Swept::next` to the next call, also where `end` is true: that
call reads only what came since. Keep `records` small and pause between calls, as the
services wait in the same line. `families` counts what was read by the first word of the
key, live records too.

A marker stays for twelve hours at least, whatever age the caller gives; a day is usual.
A watch that was not read to its end for six hours ends with an error, as it does after a
reconnect, and its unit watches and reads again. So it is given each deletion or knows that
it may lack one. A held copy that missed a marker finds the key gone by the hub's count
(`hub/nats/held.rs`), at any age.

The sweep's lock is `MAINT_doc_<unit>` too, and says that it is a sweep's. A sweep never
takes a lock of `acquire`, which a replacement, a restore, `reclaim` and older versions
hold: that one is recovered by hand, as above. Of a sweep that was interrupted:

| It stopped | The next sweep | Replacement |
| --- | --- | --- |
| before its purges | takes the lock over after `recover_after`, a minute at least, and releases it | can follow |
| in its purges, or one had no answer | takes the lock over after that time, and each later one goes on at once. None releases it (`Swept::lock_kept`) | needs the lock recovered by hand |
| as it released the lock | the same, and it makes a second stream `MAINT_doc_<unit>=guard` first | needs the lock and the guard recovered by hand |

The hub carries out a purge or the deletion of a stream whenever it comes, so nobody else
can tell that one which was sent is over. A deletion that comes late can take the lock of a
later sweep. The guard is for that: `acquire` refuses while it is there. Older versions do
not know it, so stop their tools before sweeps are turned on.

By hand it is as above: stop the sweeps, exclude the holder, drain what is outstanding, then
delete the lock and last the guard. Before `recover_after`, and where another holder has the
lock, a call gives `Busy`.

The one-call harness holds the unit to what its `unit.toml` consumes: it reads the events
and documents named there, a note, and its own unit's names, and a read beyond that is
refused and found, whatever the unit does with the refusal. The kit's own watch of the
timing rules is refused there too, but is no finding. It writes the `ok` examples
of each document that a unit reads, under their file names, and answers each request that
it sends to another unit `accepted`. A request to a unit that its `consumes` names no
request of has no taker there: it fails as it is sent, and is a finding; so is one that
the player cannot read. An event or note that it gives is fetched by its id. `Fixtures` (`testing::player`), set in the `prepare`
of `service_with`, give the documents under the keys that the unit reads and the replies,
such as a `done` with its value, that a caller needs; each is checked against its contract.
An example's file name is a label, not a key: `Fixtures::key` (`""` for a contract that is
one document under its own name, or a fixed key) and `Fixtures::key_of` (a key that its
value holds, such as `<repo>.<n>`) give the key of a contract's examples, and a name that
is not a document's is a finding. A service has one value for each name: a contract's good
fixtures in place of its examples.

A document that a unit writes is checked against each major of its contract that the unit's `provides` names.
Its contract is the one with the longest stem that its name is or falls under: with `doc.sample.run.v1`, `doc.sample.run.v2` and `doc.sample.v1` provided, `doc.sample.run.a` is checked against the two of `doc.sample.run` alone.
It passes if it fits one of them, and the finding names them all if it fits none.

A unit that names `envelope.v1` in its `consumes`, and has no static filter of notes,
takes notes of any kind by inboxes that it opens as it runs, and reads their envelopes
alone. The player waits for the first inbox, so `prepare` gives what opens it, and gives
each inbox that is open, one opened meanwhile too, a note of a kind that no contract names,
and the first that has taken its own the `ok` examples of the notes in `consumes`. Each open
inbox has its note at once, so the unit may read them in any order. An inbox is to take each
and not terminate it; it may hold it. A wildcard is given the note of a seat that it reads,
made up by the player, and may terminate it, for itself alone; the examples go to an inbox
that names its seat, where one is open.
The player ends once the unit, all notes taken, has answered its health. A task of the
unit's own that opens inboxes is not waited for by that: where a note has it open one, the
unit's `checks` wait until it is open, or it may not be played. The
`bad` examples are in `not_run`: it reads no body. A `consumes` with neither `envelope.v1`
nor a note grants no inbox. An event that a unit also provides, and has no filter for, is
its own, which it fetches by its id: no example is given.

A file that a unit reads is given by its own start, which knows its path and form:
`contract::files` gives each consumed `file.` example to the unit's reader, as the value
it reads as, and expects it to accept each `ok` one and refuse each `bad` one.
`contract::documents` does the same with each consumed document, good and bad, through
the unit's reader on the hub as the unit connects, each as the only document, a good one with a
field the reader does not know, beside any `Fixtures`. "Read rights" has those of a real
hub.

A unit's contract tests are one call: `testing::contract::service` or
`testing::contract::command`, from its `unit.toml`. A service's own ways out,
`override.<unit>.v1` in `provides`, are asked on `req.<unit>.override`: each `ok`
example is done, or, for the kit's `skip` and `unskip`, answered, and each `bad` one
refused. `tests/sample_unit` shows both
tiers. The test target `contracts` checks every example under `contracts/`, and fails
where that tree is absent. A test lists `contract::common()`, the common contracts of
the checkout, with its own.

A wait that never ends hangs the test, and with it the step.
`testing::waits::until(&mut rows, what, is)` waits for a record of a `doc_watch`, and `testing::waits::ends(what, wait)` for anything else.
At a limit they fail with `what`, the test and the line, and `until` also with the last record that it saw.
The first limit is a day of Tokio's time: with `start_paused` a wait fails at once when no task can run and no timer is left, and a wait that needs more than a day of paused time fails too.
The second is 50 seconds of real time, for where a task that can always run or a `spawn_blocking` holds paused time still.
Where the test's thread is not over 5 seconds after that, as with a `spawn_blocking` that never returns, the whole test program exits with a failure.
On paused time neither function is for a wait on a thread or a process.

See [Contract fixtures in unit tests](contract-fixtures.md) for tests that run from
an executable-only pack.

## Command examples

One example describes one run. Its input is `args` after the command's name, plus
any `request`, `binding`, `env` and `input`. Its output is `lines` before the
`result`, and `exit`. A usage error (`command::Usage`) exits 2 with usage on
standard error and nothing on standard output, even with `--json`.

For a command that supplies its own streams or maps parse errors by verb, call
`command::parse_process(args, stdin)`, map the result and pass it along with
the arguments and streams to `command::run_parsed`. Wrapping a parse error in
`WithValue` gives exit 1 and a result, even for a missing flag value.
`parse_process` omits `NOTIFY_SOCKET` from `ctx.env` and leaves the process environment
unchanged. Give a child `env_clear().envs(&ctx.env)`. For tests,
`command::parse` leaves `ctx.env` empty.

Give `parse_process` the full request stream. It checks `--request -` against
`MAX_REQUEST_BYTES` by reading one extra byte. Bound the command input passed
to `run_parsed` separately. Use `command::raw_stdout()` when cleanup must survive
a closed pipe. A closed output that interrupts a line ends the command quietly
with exit 0. A closed output on the final write preserves the command's status.

`testing::contract::command` runs each example's input and checks the record
against the schema, except when a `bad` example exits nonzero. The record pairs
the original input with the actual output and exit. Providers and states differ,
so a different valid answer passes. A success on an invalid request fails because
the record includes that request. `Report::not_run` names examples missing the
contents of a named file or carrying other fields such as `control`.

- `Command::words(id)` supplies the words before `args`, by default none. The
  harness adds `--json` if absent and writes temporary JSON files for `--request`
  and `--binding` (separate or inline). A request without a flag uses `--request -`.
- `Command::run_with_io` defaults to `run`. Use `command::write_line` to flush one
  JSON object at a time in either output mode. The harness sends `input` as one
  line on standard input. Give a child `env_clear().envs(&ctx.env)` to pass the
  example's environment in tests and the process environment from `command::main`.
- For a run a test makes itself, `contract::check(roots, id, &record)` gives the
  schema findings. When the test sets up the example's state, use
  `contract::within(&example, &record)` to compare the fields it names.
- `CommandPlayer::words` sets a stand-in's prefix. It matches the remaining
  arguments and file contents, prints the example's lines and reads one line
  where the example has input. `runs()` keeps the arguments, request, binding
  and actual input. Use synthetic input in these tests.

## Sources

The bounded event read (#2649) puts v2's `event_next` and `events_tail_seq`
(`crates/bus/src/feed.rs` at `f1bda8ff`) behind `Hub`. New: the upper place, the gaps and
the filters applied by the kit, so that a passed event is told from a lost one.

The lease helpers (#2480) adapt `crates/bus/src/{leases,fence}.rs` and
`crates/bus/tests/live/lease.rs` at `96f595fd`. The kit uses a document
revision for v2's subject-filter sequence and a stored deadline for bucket
MaxAge. The host sleep reservation belongs to v2 power management.

The note inbox (#2683) adapts v2 at `bbd69a26a`, `crates/bus/src/notes.rs`
(opening snapshot and single pull), `configure_inbox` in
`crates/bus/src/lib.rs` (durable update) and `crates/bus/tests/live/{notes,priority}.rs`
(pending delivery and replay). V2 preserves an existing cap by default.
The kit seat inbox explicitly removes it after checking the subjects.
It omits v2 broadcasts, screen provisioning,
timed startup barrier and batch drain. Bridge dispatch belongs to #2538.

The usage exit and its closed-stderr test follow v2's `crates/hgl-ai/src/main.rs`
and `tests/closed_stdout.rs`. The caller supplies the environment as in
`crates/seats/src/adapter.rs` and its tests. The command examples, record checks
and line protocol are new for hgl-ai#2499 because v2 calls adaptors in process.

Copied, not linked, from v2 at `478ce0807`, as the "Source in v2" table of hgl-ai#2383
gives it; each module's doc names its source. The shapes of `way` follow
`contracts/common/` (hgl-ai#2382).
