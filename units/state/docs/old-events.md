# Where state's old events live

**Status: proposed** (hgl-ai#7304). Nothing of it is built. It keeps the architect's three
rules of 31 December: old events stay readable for every later version, the index says that
its beginning has moved, and the first move waits for two versions that understand that.

## In short

1. **`STREAM.INFO` is not slow. It waits.** To make a reader of "the last value of each key",
   the hub opens each block file that has such a key. It holds the bucket's locks all that
   time, so state requests, other new readers and writes wait.
2. **The events make that long.** They are most of the keys, and each keeps its block file.
3. **Old events move into parts of many events each,** in the same bucket. The index keeps the
   newest 50,000.
4. **A delete by the kit does not remove a key.** It leaves a marker for good. The move needs
   a purge, which the kit and state's rights do not have today.
5. **Two changes help before the move,** and wait for nothing: slices 1 and 2.

## Measured

A `nats-server` 2.15.3 of its own, 31 December, one bucket with the settings of `doc_state`,
synthetic keys. The machine was busy: its load was about twice its processors. Times in ms.
"Cold" is after a restart: the hub forgets a block's keys after two minutes without use.

| Case | Keys | Block files | Event reader made, cold | Task reader made, cold | `STREAM.INFO` alone, median | `STREAM.INFO` beside event readers and writes, longest | Hub starts in |
| --- | --- | --- | --- | --- | --- | --- | --- |
| Few of each | 105,008 | 107 | 154 | 8 | 0.7 | 2,517 | 0.5 s |
| 3.2 million interior deletes | 105,058 | 140 | 94 | 99 | 2.2 | 574 | 0.8 s |
| Many keys | 1,405,008 | 160 | 2,067 | 208 | 0.7 | 5,918 | 5 s |
| More block files | 105,008 | 4,732 | 275 | 71 | 0.7 | 1,123 | 1.2 s |
| Many block files | 105,008 | 18,286 | 2,989 | 812 | 0.7 | 437 | 6 s |
| Half of live | 705,058 | 24,381 | 979 | 36 | 0.7 | 6,369 | 29 s |
| **As live** | 1,405,058 | 48,762 | **13,264** | 1,085 | 0.7 | **66,629** | 54 s |
| **As live, without the events** | 5,058 | 5,020 | none | 23 | 0.6 | **65** | 2 s |

An event reader is one of `event.>`, as state's listing of its index. The last two cases had
the same other writes. Without the events, the hub removed most block files by itself. Each case ran
once, up to five at a time, so single figures scatter: read the sizes, not the digits.

What it shows:

- **Alone, `STREAM.INFO` takes 1 to 2 ms at any size.** The server answers it from counters.
- **Interior deletes do not matter by themselves.** 3.2 million of them changed little.
- **Keys and block files both make the event reader slow, and together most.** At live size it
  took 13 seconds, and one `STREAM.INFO` waited 67 seconds behind several of them. The live
  hub had 13 to 31 seconds.
- **The lock is the cause.** In the server's stack at a slow request, in each case that had
  one, the new reader is in `MultiLastSeqs` and `STREAM.INFO` waits for the stream's lock. The
  server's source agrees: making a consumer holds that lock while it looks for its first place.
- **No write and no event reader is needed for it.** Three task readers at a time held
  `STREAM.INFO` up for 6.3 seconds at live size, and for 0.5 without the events.
- **The machine's load makes it longer, and is not the cause.** The stacks show the reader
  waiting for a processor with the lock held. But the last two cases started together, on
  the same busy machine.

Limits: nothing was measured on the live hub, so that its stall of 11:07 had this cause is
likely and not proved. The block files here hold up to 32 KB and the live ones about 220 KB.
The 19.4 GB of the hub's memory are not explained: the test hub took 1.2 GB at most. The
script is in hgl-ai#7359.

## Who asks for `STREAM.INFO` of this bucket

Read in the code. How often each asks on the live hub is not counted.

| Who | Requests | Needed? |
| --- | --- | --- |
| Coordinator, `doc_hold` of `task.` and of `pr.`, at each reading | 1 if nothing was written to the bucket since, else 2 or more, **and a last-of-each-key reader** | The state, yes. **The reader, no:** it is made for its count alone |
| Each `doc_watch` and `doc_watch_all` | 2 when it opens, 1 when it opens again | Yes |
| Each process that reads one document, so each `hgl-ai state get` and `status` | 1 | Yes, once |
| Console, its check of the hub | 1 each 5 s | Any answer of the hub would do. It is cheap, so it can stay |

State writes to the bucket at every event, so "nothing was written" is rare. The requests are
the ones that suffer. What does the harm is the last-of-each-key readers: the coordinator's
above, and each `doc_keys`, which the watcher, the notifier, the owner unit, `state list`,
`status` and state itself use. State lists `event.` at each start and full read, `picture.`
at each save, and three kinds of document at each start.

## Why the bucket has so many keys and files

- **An event is stored twice:** once as `pending` and once as done. The history of five keeps
  both, so 1.1 million events are about 2.2 million of the 2.6 million messages.
- **An event keeps its block file.** The hub makes a file smaller but never joins two. Rows and
  picture parts fill a file and are then replaced. The few events in it stay.
- **A deleted key stays a key.** `doc_delete` is a KV purge, which writes a marker. On the test
  hub 2,000 deletes took no key away. So each picture part that was ever replaced is still a
  key. How many of the live keys that are needs one count there.

## What needs old events

| | Needs | From old events |
| --- | --- | --- |
| Start with a fitting picture | The places of all, the entries after the picture | Only their number |
| Full read: a new fold, `rebuild`, no fitting picture | Every entry, in order | All |
| `skip` | The one entry that it names | One, by its place |
| `unskip` | The entry at its old place, which it writes again. Then a full read | One, and to replace it. Then all |
| Late link | The entries since the copy before its first event: near the end, else a full read | None, or all |
| `newer_fold` (is this row of a later event) | Whether one place is known | None: only places after the picture |

So old events are read whole and in order, or one by its place. They are never listed by key.

## The choices

| Choice | For | Against | |
| --- | --- | --- | --- |
| **A. Many events in one record, in this bucket** | No new stream and no new place to back up. A full read makes some 1,000s of requests in place of 1.1 million | Needs a purge in the kit. The bytes stay on the hub | **Chosen** |
| B. The index in a bucket of its own | Readers of rows no longer wait | The index still grows by a key for each event, and a start still lists them all | No |
| C. The index in a stream with one subject | No keys at all, read in order | The commit of an entry and an `unskip` replace one, and a stream only appends. New stream, rights and kit calls | No |
| D. A sealed part for each day in a file | Smallest hub | Tied to one host's paths, which `AGENTS.md` rules out. A backup of its own | No |
| E. Only a saved picture, old events dropped | Smallest | A version that folds otherwise has nothing to read. The architect ruled it out | No |
| F. `EVT` keeps its events for good, the index only names places | No second copy | Changes retention and new readers for every unit, on a stream that install holds to 14 days. What has left `EVT` by then is only in the index | No, but the nearest rival |

## The design

**Parts.** `doc.state.past.<n>`, `n` from 1 with leading zeros. A part has its first and last
place and its entries in order: place, the hub's time, the whole message, and `retried_after`
where there is one. It is filled up to the size of a picture part (500 KB) and never changed
once the mark counts it. An event too large for that has a part of its own.

**The mark.** `doc.state.event.moved`: a version number, the last place moved, how many
entries, how many parts, and a digest over the parts in order. It is beside the events on
purpose. Today's code reads each name there but `writer` as a number, so an older version
fails at its start. It has claimed the writer by then, and has written no other document.

**One rule for reading:** the history is what the parts hold and what the index holds, by
place. Where both have a place, the index is right. It follows that
- a move changes no picture: neither the places nor their number change, so both saved
  pictures of hgl-ai#7282 stay good;
- a move that broke off halfway is still right to read;
- `unskip` of a moved event writes it into the index again, at its place, from the part.

**What may move.** An entry that is not `pending`, is not one of the newest 50,000
(`index_events` in `[state]`), and is before the oldest copy that either saved picture keeps
for a late link. One that stays `pending`, such as a skipped event, is left in the index.

**The move,** by the instance that holds the writer, between events:
1. Write the next part. If it is there from a broken move, compare it, and write it again if
   it differs: the mark does not count it yet.
2. Read it back and compare. Then update the mark, at its revision.
3. Purge the moved keys one at a time, each only up to the revision that was read. A key
   whose entry differs from the part is left.

A start goes on with a purge that broke off. At most `index_moves_per_second` keys are
purged (200 if not set), so the move never holds the hub up for long: one purge took about
1 ms on the test hub.

**A full read** checks the count and the digest of the mark. If a part is missing or differs,
the start fails and says which. It never folds a history with a hole. The limit on reading
speed that hgl-ai#7283 needs holds for parts too.

**Not in it:** compressed parts. The 1.1 million events are then about 3 GB, and it grows with
every event. Each part names its encoding, so a later version can add one. Slice 5 measures
what it would save on real events before the first move.

## The store of today

No stop is needed. The move runs beside the events, oldest first. The 1.1 million entries make
about 6,000 parts and, at 200 a second, about 90 minutes of purges.

| | Today | After, estimated |
| --- | --- | --- |
| Keys of events | about 1.1 million | 50,000, and about 6,000 parts |
| Other keys, markers with them | about 0.3 million | the live documents, once slice 6 has purged the markers |
| Bytes | 7.0 GB | about 3.5 GB: each old event once, not twice |
| Block files | 32,157 | about 1,000 for the parts, and those that the rows and the newest events hold |
| Requests of a full read | 1.1 million | about 56,000 |

The estimates come from the averages of the issue: 2.7 KB a message, and events as four of
five keys. The time of a full read also has the fold itself, which this does not change and
which was not measured.

**The way back.** Until the first move, any version can be put back. After it, only one that
has slice 4. So the first move is a setting, `index_move`, off until the running version and
the one kept for a way back both have slice 4. The operator turns it on.

## Slices

Each is one change of one unit. 1 and 2 do not depend on the rest of this page.

| | Unit | What | Waits for |
| --- | --- | --- | --- |
| 1 (hgl-ai#7352) | kit | `doc_hold` counts its keys without a last-of-each-key reader. `STREAM.INFO` with a subject filter counts the keys in the hub's memory and opens no file (read in the server's source, not measured) | nothing |
| 2 | kit | A purge that removes a key and leaves no marker, up to a revision, on both hubs. The right to it, for a unit's own bucket only | nothing |
| 3 | install | The new right reaches the hub that runs | 2 |
| 4 | state | One reader for index and parts, and the mark. It moves nothing | the architect's yes to this page |
| 5 | state | The move, with its three settings, off. The saving of compressed parts, measured | 3, 4 |
| 6 | state | Replaced picture parts are purged, and so are the old markers | 3 |

**Tests of 4 and 5,** on the memory hub and with no real time: a full read gives the same
documents before, during and after a move. A move that is broken off at each write and purge
goes on. `skip`, `unskip` and a late link of a moved event give what they give today. A
missing part stops the start. A build without slice 4 stops at the mark.

## For the architect

1. Choice A over F: is a second copy of old events on the hub right, or should `EVT` keep them?
2. A purge as a right of each unit on its own bucket: it can already overwrite every key there,
   but a purge leaves no trace.
