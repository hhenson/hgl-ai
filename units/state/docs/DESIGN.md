# Old history: where it lives, what a start reads, and what bounds every bucket

**Status:** reading from parts is built (hgl-ai#8074). Nothing moves yet: that is hgl-ai#8075.
The rest is proposed. (M) is measured or counted, (E) is an estimate. This page took the place
of `old-events.md`. Its measurements of the hub stay valid, and Git has them.

## In short

1. **Every deleted key really goes.** A unit deletes its own keys as today. Install removes the
   marker that a deletion leaves, in every bucket, all the time, with nobody asking.
2. **State's old events move into compressed parts** of one to two thousand events each (E), in
   the same bucket. The index keeps the newest 50,000.
3. **Nothing is thrown away.** The summaries exist already: task row, day page, saved picture.
4. **Each bucket has a limit on keys and bytes,** and the watcher alarms when one passes it.
5. **A new fold reads beside the old one,** which answers until the new one is ready.

## Figures

| | |
| --- | --- |
| `KV_doc_state`, 1 January 2027 | 2,021,160 keys (1.54 million events, 459,191 under `picture.`), 3,644,494 messages, 47,000 block files, 19.5 GB (M) |
| New events | about 110,000 a day, 1.1 KB each in `EVT` (M: 1,558,520 messages in at most 14 days) |
| Listing `picture.` / `event.` on the live hub | 24 s / 16 s (M). Since hgl-ai#8060 a picture part is written over and not removed, and `picture.` is listed only after an older build was the writer |
| Listing 105,000 events in 107 block files | 0.15 s (M, test hub) |
| Full read | 200 to 360 events a second before hgl-ai#8087, over an hour (M); with it up to ten times that, about 10 minutes (E) |
| Archive | about 5.5 GB a year in 27,000 parts of 1,500 events (E: 110,000 events a day, each as large and compressed as well as those measured below) |
| Event keys after the move | 50,000, and about 1,000 parts for the history of today (E) |
| A start until it publishes its `up`, with a picture that ends inside the last but one part and a pending last event, memory hub | 32 documents read or listed and 5 written, with 1,000 parts as with 10,000. 2 of them are parts, none a directory (M). Not counted: the kit's `alive`, and what is asked of EVT and its consumer |

### Compression

Each part names its encoding. It is **zstd at level 19**, in base64: the smallest of those measured,
and far above the 50 MB a second that is asked for. Measured by the operator on 1 January 2027 with
`cargo run --release --example measure_parts FILE`, on the Linux server while it was busy (M):

| Encoding | Stored, base64 included | Largest part | Written, for a part | Read, without the JSON |
| --- | --- | --- | --- | --- |
| zstd 19 | 12.9% of the text | 412,332 bytes | 394 ms | 2,497 MB/s |
| zstd 3 | 16.6% | 497,004 bytes | 3 ms | 2,162 MB/s |
| zlib 9 | 20.6% | 582,964 bytes | 31 ms | 830 MB/s |

The source is 15,000 real events, 15,830,553 bytes as text: ten runs of 1,500, a part each, from the
oldest to the newest of 1,538,065, from a copy of the store of that day. With 1,000 a part, zstd 19
stores 13.8%, and its largest part has 366,068 bytes. The largest run of the whole history was not
looked for, so one of 1,500 can be above the limit of a part: see Move.

## Rule for every bucket

- **No key for each event for good.** What a family of keys may grow with is one of: the live
  things (hosts, seats, open work); the tasks and pull requests, one small key each; or a number
  of days, after which the unit deletes the key. Anything else goes into parts of many records.
- **A unit deletes, install sweeps.** `doc_delete` at a revision leaves one marker. The sweep
  purges a marker older than 24 hours (setting), by its exact subject, up to the marker's own
  sequence. A value that was written since has a later sequence, so it stays.
- **Each bucket has a limit:** 150,000 keys, markers counted, and 10 GB. Both are settings, and a
  bucket can have its own (state: 40 GB). Past it the watcher alarms once a day until it is under.

| Bucket | Keys (M) | What bounds it after this plan |
| --- | --- | --- |
| state | 2,021,160 | 50,000 events, the parts, one row and thread per task, two sets of picture parts |
| forge | 283,566 | `doc.forge.seen.<id>` is a key for each recorded event (read in code): while its pull request is open, then days (hgl-ai#8078) |
| builder, tester | 104,217 / 57,875 | not fully: the kit's `request-claim` and `request-host` stay for good (see hgl-ai#7492) |
| bridge, lander, coordinator, usage | 55,124 / 42,704 / 27,934 / 27,544 | not checked: the sweep's first pass counts records and bytes by family. Lander's 2.64 GB are not explained |

## Who purges

**Install, on the hub's host, as a service that runs always.** It has the administrator's key
and the lock that keeps a purge and a bucket's replacement apart (`kit/src/hub/nats/maintenance.rs`).
No unit gets a right to purge: a purge cannot be tied to the bucket's generation (hgl-ai#7594), so
after a restore a late one could take live documents. State needs no new right: a delete at a
revision refuses a key that changed.
A lock that an interrupted sweep left is taken again by the next sweep, after 10 minutes: it still
keeps replacement out meanwhile. A lock of a restore is never taken.

## The archive

**Many events in one record, in the same bucket,** compressed from the first part on, with no purge
right and no purge by state.

- **Not a bucket of its own:** that changes layout, rights and backup. What made listings slow is a
  key and a kept block file for each event, and both go.
- **Not files:** tied to one host's paths (`AGENTS.md`). **Not `EVT` for good:** every unit's retention.
- No code lists the parts: the mark names them. So listings and starts do not grow with them. The
  hub's own start does a little (18,000 block files: 6 s, M; a year adds about 2,500, E).

`src/past.rs` has the format and the reader.

**Part.** `doc.state.past.<mark>.<writer>`: `v`, `encoding` and `data`. The data is an entry a line,
in the order of their places, each with its `place`, its `revision` in the index, `at` (the hub's
time), the whole `message` and `retried_after`. At most 500 KB as stored, which `past::part` checks:
an event that is larger alone stays in the index. Created once, never written again. `<mark>` and
`<writer>` are the revisions of the mark read before and of the writer's claim, so two writers never
share a name.

**Mark.** `doc.state.event.moved`: `v`, `through` (the last place moved), and `rows`, one for each
part: `name`, `first` and `last` place, number of `entries`, `digest` of the data, the places of the
`skip` and `unskip` records in it (`skips`), and the entries that an `unskip` gave again, each with
its `retried_after` (`retried`). With the last, a start whose picture leaves out a skipped event that
has moved need not open its part. At 1,000 rows they go into a directory,
`doc.state.past-list.<mark>.<writer>`, and the mark keeps one row for that, with the sums of its rows
and their number as `parts`. It is beside the events on purpose: a version that does not know the mark
fails at its start and folds nothing wrong.
The mark also tells what the keys are that the index has among the places of the parts: `alone` has
those that no part has, such as a pending entry, or an event that came late, and `twice` those that a
part has too. Both can name a place with no key, which changes no count. They save a start the
opening of parts, and no count rests on them being whole: see below.

**Move,** by the writer, between events, whenever the index has more than 50,000 and one part:
read the mark, list the index, create the part, read it back, write the mark at the revision that was
read, then delete each entry at the revision that the part was made from. A delete that is refused
leaves the key, and the index is right over the part. A break at any step loses nothing: what the mark
does not name does not count, and what it names is complete. A start goes on with open deletes.
Pending entries and the newest 50,000 never move. An event of a moved place that comes again is known.
A run whose part would be above 500 KB is refused by `past::part` before anything is written. The
move then takes the first half of it, and so on, and the rest goes into the next part. So the number
of events in a part is a wish and no promise, and no reader counts on it. A run of one that is
refused stays in the index, and in `alone`.
In the mark that it writes, the move keeps the `alone` and the `twice` of the one that it replaces, but
for what its part has of `alone`, and those of `twice` for which it listed no key. To `alone` it adds
each listed key among the part's places that does not move, and to `twice` every place of its part. So
a stop between its deletes, or a delete that is refused, leaves no key of which the mark does not tell.
A listed key that is in neither list it looks up, and adds it.

**A late event,** or one of which an instance does not know whether it is late: `alone` gets the place
first, and then the index its key. That changes the mark also where the place is after `through`. So a
move that has read the mark before cannot write its own and begins again, and one that reads it after
keeps the place. With no mark nothing is written. So a write that began before the first mark can leave
a key that is in neither list, however late it comes. So can an instance that has lost the writer
without knowing it.

**A delivery again** looks for the event in the parts where it is not after the picture in memory, or
there is none. Only the writer moves events. So an instance that finds, once it has made a key, that
it is not the writer looks again, and removes the key if the event has moved. If it is cut short
there, the key stays pending. The writer looks again too where the event is not after its picture: the
delete of an earlier move can come just before the key is made. A pending entry does not count over a
part, as only finished ones move, and the next delivery removes it.

**Read.** List the index, then read the mark, then take each place from the index or else from its
part. The mark is read also where the listing does not show it: the first move can come between. A
listed key that has gone since is in a part that the mark then names. A part that is missing or has
another digest fails the read and is named.

**A start with a fitting picture** counts the places that it covers:
- a part before the picture's end counts by its row. Only the one that the end is in is opened, and
  those after it;
- an index key outside every part's places counts as one, and so does one in `alone`;
- one in `twice` is a second copy, and counts by its part's row. So is one that a row proves to be in
  its part: the first or the last place, or any where the part has an entry at each;
- any other is looked for in its part, which is opened for that. So no picture from before such an
  event fits, whether or not a move has put the lists right.

**`unskip` of a moved event** adds its place to `twice`, and writes its entry into the index again. The
index counts from then on.

**First move** only when the running version and the one kept for a way back both read parts: the
setting `index_move`, off until the operator turns it on once. From then on it runs by itself.

## Summary, and "moved, never deleted"

| For | Short form | Stays |
| --- | --- | --- |
| A person, per task | its row `doc.state.task.*` and its thread | for good |
| A person, per day | `doc.state.day.<date>`: releases, landings, deploys, rules | for good |
| A task's timeline | its rows | `timeline_kept`, then from the archive |
| A start | the saved picture of this fold | replaced at each save |
| A later version | **every event, in the parts** | for good |

**Progress and seat events are not reduced to their last one.** It breaks the architect's rule, and
it is not true that only the last one counts: each progress event links its build to the task that
has the pull request then (`Picture::fold`), and a seat's `bound`, `held`, `limited` and `cleared`
each change bindings or waits (`tasks.rs`). The gain would be up to a third of the reading and less
of the bytes, as such events compress best (E). If it is needed later, parts may set them apart, for
a fold that proves equal documents without them. That deletes nothing.

## A change of the fold

- The new version starts as a standby and reads the parts beside the old one. The old one serves
  and saves until the new one has caught up (hgl-ai#7284). The stop is the last few events.
- A full read folds as it reads, saves on the way and goes on after a stop (hgl-ai#8076).

## Not solved here

- **A full read still grows:** about 40 million events a year, so some 4 hours after a year at 3,000
  a second (E). Nothing stops, but a roll-out of state waits for it. When one passes an hour, decide
  whether a new fold may leave documents of long ended tasks as they stand, as day pages are now.
- The saved picture keeps the ID of every event (`Picture::ids`), and a start loads it. hgl-ai#8075
  measures its share. The hub's 19.4 GB of memory are not explained: look again after hgl-ai#7911 and
  hgl-ai#8075.
