# Overrides, attempts and merge events that hold up others

### An override that merges

`merge` lands the named head whatever evidence it lacks (#4306).

- **What still holds.** The sender is one that `landing.overriders` names. The head is the
  pull request's own, it merges onto the current `main`, and the receiver checks identity,
  base, head and visit under its locks. The attempt states `by: override` and no evidence,
  so the receiver reads no hub place and no settings for it.
- **Its turn.** It goes ahead of each ask that waits. It waits for a push that is under
  way. An earlier push that cannot be settled refuses it, with the command that sets that
  one aside. Overrides are served one at a time.
- **Judged** for at most `figures.override_judge_seconds` in each try, so that evidence which
  does not come holds up no override. Line 1 then says `not judged in time`. With
  `figures.override_merge_tries` tries (default 3) a refusal can take over that many times as
  long.
- **The settings** are read again for each try, before the mark moves and last before the
  push. An override that they no longer allow is refused, unless its push was taken before
  that. So is one for a repository that is no longer in them. A saved answer is still given.
  An attempt that stops before its push is saved as missed, and the mark does not move again
  for it. If the lease or the hub is lost before that is saved, the attempt is settled like
  one that may have been pushed, which moves the mark.
- **The record.** An `evt.lander.status` has the lines as they stand. It is of the
  override's request and has no place in the queue. Another one follows if a later try finds
  other lines or another `main`, or if the kit asks again and nothing has landed. `evt.lander.landed` has the mark
  `override`, who asked, the reason, each line that did not hold and each unit that the
  change touches. A line that was not judged counts as one that did not hold.
- **The queue.** The pull request needs no ask. One that waits for the same head leaves the
  queue with the landing. One for another head is judged next, and `evt.lander.refused` ends it.
- **Refused** is final: send a new one. That is after `figures.override_merge_tries` tries
  (default 3), as `main` can move
  between the judgement and the push, and at once for a head that moved or conflicts.
  One that comes after the wait below is in memory only until the kit asks again. If the
  lander restarts before that, or the kit does not ask within
  `figures.override_late_seconds` and the answer goes, the same override gets a new set of
  tries. It still lands the head once at most.
- **No answer yet.** The lander takes other requests and events when an override takes
  longer than `figures.override_wait_seconds`. Then, and while its own push is not settled,
  or the hub or the lease is lost, the kit asks again every 30 s, also after the command has
  stopped waiting. Repeat the command with `--id ID` to read the outcome. How an override
  ended stays in `doc.lander.dispatch` until the kit has recorded it, whatever other
  overrides follow.
- A lander from before #4306 does not start on the saved attempt of an override, until an
  attempt by the rules has followed it.

### An attempt that holds up the others

The lander keeps the last attempt, and settles it before the next. After the forge's
`renew N` (`units/forge/README.md`) the repository has another identity (#4297). An
attempt that is over, landed or missed, does not hold up the next one then. One that is
not over does: a copy of the repository has another identity too and must not settle it.
Other faults can hold up all as well, such as a backup without the attempt's mark.

Line 1 of each ask that waits for this has the reason and the command that sets the
attempt aside. An error of the network passes by itself, so wait for the next look first.
The command is always whole, and the reason is cut to what it leaves. It needs no change of the code or of the lander's documents:

```
hgl-ai land override set-aside REPO#PR HEAD --at REVISION --ask-id LAND_ID \
  --attempt NONCE --was OLD_ID --receiver NEW_ID [--outcome landed|missed] --reason TEXT
```

1. See that the forge's address leads to the right repository and not to a copy. The IDs are
   those of the attempt, the identity that it was made for and the forge's identity now. The
   lander compares all of them. The two identities can be the same.
2. Run it as line 1 has it. An attempt that is over is set aside at once. For one that is not
   over the answer is a refusal that says whether `main` holds its landing.
3. Then run it again with `--outcome`. `landed` needs `main` to hold it, and the lander
   states the landing. The second host gets it after that. `missed` is taken
   whatever `main` shows: if `main` does hold it, no `evt.lander.landed` tells of it. Either
   way the mark moves first, so no late push of the attempt can land. The kit's reply to a
   way that is done has no text, so what `main` showed is in `evt.lander.override` alone.

- The attempt's own ask leaves the queue, as after any `drop`: the owner or the operator can
  ask for that head again. The other asks stay.
- Until #4324 is rolled the coordinator does not read this record, and takes its own ask for
  one that still waits. Unless the attempt landed, it then says nothing and does not ask again,
  and it refuses `override step` for that landing. After an attempt set aside as missed, or
  one that was over with its ask still queued, the owner or the operator must ask for the head
  again by hand, or a new head must come.
- It passes no test, review or hold. Each ask is judged as always.
- A head that is pushed while an attempt holds up the others is noted as always, so its
  evidence counts afterwards. That needs the receiver's answer. While the receiver refuses
  every question, as before `renew`, the lander cannot know the [visit](attempt.md#attempt). A review,
  sign-off or build from that time does not count for such a head, and line 2, 3 or 5
  says that it is from before the branch's present visit: ask for it again.
- If line 1 puts the designer's request before this visit, use
  `hgl-ai coordinator override step REPO#N read --pr PR --head HEAD --reason TEXT`
  with the current PR and full head. Wait for the designer's clean turn and
  the final review requested after it. A repeated Ready keeps the old read.
- `evt.lander.override` has the way `set-aside` (`override.lander.v2`, #4321). It keeps
  who asked, when and why, the ask, the attempt with its merge, both identities, what `main`
  showed and the outcome. A refused one is recorded too.
- The settings are read again last before the mark moves and last before the save, also where
  the kit asks again after a lost lease. If they no longer allow it, as where the repository
  is followed by then, it is refused, unless it was saved before that. So is a `drop`. A
  change of the settings while the save is on its way to the hub comes too late to stop it.
- A `drop` leaves the attempt as it is. One that has `attempt`, `was`, `receiver` or
  `outcome` is refused, by v1 of the contract too, and not taken for a plain one.

### A merge event that holds up the others

A merge in a [followed repository](followed.md#a-followed-repository) or [by hand](#a-merge-by-hand)
that can never be recorded stops the record of each merge after it: git does not show it on
`main`, as after a rewrite of `main`, or another event has its ID. It holds up no landing, but
the tasks of the later merges do not end. The health check `landing` has the reason and the
whole command (#4375):

```
hgl-ai land override skip-merge REPO#PR EVENT --reason TEXT
```

- `EVENT` is the ID of the `evt.forge.pr` that the lander stands at. The lander tries once
  more to record it, and sets it aside only if that fails.
- It is for good, so only a fault of the merge itself is a reason: it or its commit is not on
  `main`, another event has its ID, it has no parent, or its record would not be valid.
- **Refused** if the merge is recorded now, and if the lander stands at another event or the
  event is of another pull request.
- **Refused**, and not named by the health check, for any other fault: the forge or the hub
  cannot be read, a right on the hub is missing, or git fails on the lander's host. Mend that,
  and the merge is recorded. So too for the lander's own push that is not settled:
  [`set-aside`](#an-attempt-that-holds-up-the-others) is for that.
- It states no landing. The task of that pull request does not end by it, and deploy is told
  of no unit.
- `doc.lander.skipped.<repo>` keeps the event by its ID, so it stays aside where EVT is made
  again, and where the repository changes between served and followed. If Forge tells of the
  merge again under another ID, that is another event.
- It is for a followed repository too, as nothing moves on the forge.

### A merge by hand

On a served repository each merge into `main` that `evt.forge.pr` tells of, and that this
lander did not make, is recorded once as `evt.lander.landed` with the mark `owner` (#4328).
The coordinator then ends the task. `doc.lander.byhand.<repo>` has the place up to which
that is done. The first look begins at the start of EVT, so older merges are recorded too.

- It is done before the landings of each round. One look reads at most 1000 events and
  records one merge, and the next follows at once, so asks are judged in between.
- The lander's own landing has its event under the same ID and gets no second one. If that
  event is gone, the merge is known by its committer and by the mark on the forge that states
  its attempt: the log names it, and nothing is recorded. v2's lander has the same committer
  and no such mark, so its merge is recorded.
- Another pull request whose head came onto `main` with the lander's landing, as an earlier
  one of a stack, landed as that one did (#4366). Its record ends its task. It has the mark
  of that landing, with the override's record if it was one, no review, and empty `units`:
  the record of the landing names them. If that record is gone from EVT, the mark on the
  forge tells of a landing by the rules. An override's cannot be stated without its record:
  the mark is then `owner`, and the log says so.
- Forge can name the lander's merge for a pull request whose head did not come with it, as
  when a person marks one as merged by hand. Its mark is `owner`, with empty `units`.
- `resulting_main` is `main` as it is when the merge is recorded, which can be later than
  `merge_commit`: the coordinator and deploy take the last landing stated for the present one.
- `units` and `previous_main` are as [above](followed.md#a-followed-repository), at that `main`. A unit
  whose last step is a landing of this lander is left out, as that landing names it (#4683).
  It is known by its event once Forge has told of it, and before that by its mark on the
  forge. If that mark is lost, a merge that Forge tells of first can name the unit again.
- **An issue opened again between the merge and its late record.** The record ends the task,
  and the forge adaptor can close the issue again. The opening is older than the end, so it
  starts no new lifetime. If work is to go on, open the issue again after the record; if it
  is still open, close it first.
- A merge that git does not show on `main` waits, with those after it, and the health check
  `landing` names it, after the trouble of an ask or of an unsettled push, with the
  [way past it](#a-merge-event-that-holds-up-the-others). It holds up no ask.
- **The event of the merge is gone from EVT.** Have the forge adaptor read the pull request
  again: its override `read` with `{"repo": REPO, "number": PR}` states the merge anew.

### A loss

A part of EVT can be gone for good (#3257, `src/loss.rs`): places that were never
delivered, or all from before EVT was made again. It stays recorded as missing at its
places. No setting and no command declares it empty. A change lands past it only if:

1. Each turn that could write, ended or running, in the `doc.bridge.seat.*` documents of
   the task's workers and topics has its `started` event in the copy, after the last lost
   place. A turn that does not say that it could not write counts. If one of these documents
   cannot be read, nothing lands for the task. So too if the bridge rewrote it and a row of
   its `renewed` does not say `turns_whole: true`. Both versions of these documents
   and of the turn's event are read, v2 and v3 (#4656).
2. The writer chain is unbroken from `main` to the head. A task that started from a
   `carried` head waits: that head can be older than the loss.
3. The bridge's stream is the one from before the loss. The copy keeps the time when the
   hub made it, and how far EVT had come then. A loss that begins earlier is never got
   past, nor is any if the time differs or was not saved. A time that could not be
   saved at the start is tried again every `recheck_seconds`. Where EVT was made again, the time
   passes to the new copy only if that stream was there before the old EVT's first event (#5259).
   That shows only while EVT still has place 1 as the time is saved, or if the stream is older
   than EVT. Equal times show nothing. A time saved before #5259 passes only in the second case,
   or if EVT was empty then. In a copy that already followed another one then, it counts no more.

Any other change waits. Line 1 is `missing` and names the loss and the oldest turn that
is not proved. The way out is a new task and pull request, or the operator's `merge`. `evidence` is a warning that
names the loss, and fails where point 3 does not hold: then nothing lands.

**EVT made again.** The running lander takes none of the new events and ends with an
error, for the host to start it again. The start keeps the old head whole as
`doc.lander.evidence.before.<time>`, with its pages and index, and begins a new copy that names it.
No old fact is judged and no old place is compared with a new one. A saved push is settled
from Git first. A `through_seq` in `landing.revoked` is a place of the old EVT, so it shuts
out too much: remove or renew the row. So does a drop that a lander from before #3257
saved, which does not say of which EVT its place is: the coordinator's asks for that head
stay refused until the new EVT is past that place. An ask from the owner or the operator admits
the head. Do not reset the copy by hand.

### A saved queue that cannot be read

`doc.lander.dispatch.<repo>` has the queue and the last attempt. Where a part of it cannot be
read, nothing of the repository lands, and the lander does not guess (#4581). The health check
`landing` has the part and the whole command:

```
hgl-ai land override queue-renew REPO --at REVISION --receiver ID --reason TEXT
```

See first that the forge's address leads to the right repository and not to a copy. `REVISION`
is the document's, and `ID` the identity that the forge's receiver has now.

- **Kept.** The old document whole, without its lease, as `doc.lander.renewal.<repo>.<request>`.
  The override's record has it as `before`, unless the record then passes the 1 MiB of an event: then
  `set_aside` says so. The kit has no `before_parts` yet. Then the mark
  moves, so no push of an earlier attempt can land. The mark names
  `ID`, so a forge with another receiver does not take it.
- **Decided once.** What is to be done is saved before any of it, as `<that name>.plan`, with the
  new queue as `<that name>.queue-<digest>` and its lists in pages, `<that name>.lost-<digest>`
  and `<that name>.listed-<digest>`. A lander that takes over does the same. It
  asks for the forge's identity again before the plan, before it states anything and before the save.
- **The attempt** stays if it and its ask read, and is settled as always. If not, the newest mark
  on the forge that states a landing says what landed last. If `main` holds that merge and it is
  not stated, the lander states it: mark `rules` with the units from git and no review, or of an
  override `override`, and `owner` where what was saved of the override does not read. In every
  other case the attempt missed. The staged pull request and head alone name it only where
  nothing else that reads names another. So too where any part that reads of the attempt names
  another one than that mark, or an operator set the marked one aside as missed: no landing is
  stated then. The override gets its answer too: the one that the landed event names, else the
  one that the mark names: the nonce of an override's attempt ends with a digest of its request.
  A mark from before #5283 has none. Then it is the one that the attempt names, and where that
  does not read, none gets the answer.
- **The asks** stay if they read, and are judged as always. The attempt's own waits again, unless
  it landed or its drop waited. If `dropping` cannot be read, it does not wait again: ask again.
  Where no operator's drop of it is saved, it is refused as lost: at once, or where the attempt
  stays once its push is known to have missed. That miss is saved first.
  One whose refusal was decided ends by it.
- **Lost asks** are those that the old document or `doc.lander.queue.<repo>` names and that do not
  read. Each gets `evt.lander.refused`, whose line says to ask again. What it was for is read from
  either document, then from the lander's statuses. If only its pull request is known, it is
  refused at the head that Forge last named, and `set_aside` says so: a coordinator that still
  waits does so at that head, and after a push it asks anew. If none of it is known, nobody is
  told. Then push anew, or use `merge`.
  Where the refusal cannot be stated, as another event has its ID, `doc.lander.owed.<repo>.<id>`
  stays with the pull request, head and issue. Each round tries again, the health check says why,
  and no other ask waits. An entry of such an ask in the queue leaves it first, and mends a
  document that says otherwise what the ask was for. Where the document is not JSON, which the
  hub cannot write over, `doc.lander.owed.<repo>.<id>.<n>` takes its place, with `<n>` from 1 to
  99. `doc.lander.lost` has such names too. A landing of the head ends what is owed of it. What
  the request asked for counts there, not a document that says otherwise. Where only the mark in
  `doc.lander.lost` is left, the accepted request says what is owed.
  One that only the public queue, an accepted request or the attempt names is passed over where
  its asker has heard: its landing is stated in a later second than the ask, it was dropped, or a newer ask took its place.
- **The rest** is kept row by row. A gate whose base is no commit ID is dropped and asked for
  again. Of two rows for one gate the later one stays, and of two
  for one dropped head the newer one. If the rows do not fit together, the queue is empty and every ask is lost.
- **The record** (`evt.lander.override`, `override.lander.v3`) names in `set_aside` what was at
  fault, what became of the attempt, each lost ask and each dropped part, in at most 64 lines of
  256 characters. The last one says how many are left out and how many are cut, and the plan has
  more: up to `figures.renew_listed_line_chars` characters of a line (default 1024) and
  `figures.renew_listed_bytes` of dropped parts (default 256 KiB).
- **Refused** if the lander can read the document, if it is not at `REVISION`, if the receiver is
  another, if the settings do not allow it as for `drop`, and if the hub or the forge cannot be
  reached before anything is written. After that the kit asks again until it is done, unless the
  document, the receiver or the settings have changed.
- If the lease alone cannot be read, one write drops it, and nothing else changes.
- It waits for the end of another lander's lease.
- Until it is done, a `merge`, `drop` or `set-aside` has no answer, as it can be saved in the
  document. The kit asks again, so one that was not carried out before is carried out then.
- Nothing lands by it.

### A saved document that cannot be read

The lander rebuilds its own document (#4370, #4478). Before that it keeps the old value whole
as `doc.lander.unread.<name>.<digest>`, with `.1` to `.99` after it where a damaged document has
that name. The health check `documents` is a warning that names
both, until the lander starts again. An unreadable page is never written over, so it has no
such copy.

| Document | Rebuilt |
| --- | --- |
| `doc.lander.evidence`, the head | from the pages and EVT, as below. So too if it is gone, if a page that it names is unreadable or gone, if a part of its index is lost or changed, if it counts facts in an index and names no root, or if its missing ranges are not in order |
| `doc.lander.visits.<repo>` | rows that read stay. The others are noted anew: older evidence for those pull requests no longer counts, and the visit is not taken for their first. That stays in force for later pull requests too until every EVT place up to the rebuild is read with no gap and no earlier EVT lost |
| `doc.lander.byhand.<repo>` | from the start of EVT. What is stated is found under its ID. The running lander forgets no `main` that it knew, also where EVT no longer has the merge, until it starts again. One goes if each merge event that told of it is set aside. That needs the events' IDs. A record from before #5259 has none, nor has one for a `main` with more than 2 KiB of them, or where they contradict each other: such a `main` stays known, and a head that holds it can wait, until the lander starts again on a rebuilt record |
| `doc.lander.skipped.<repo>` | rows that read stay. For another one the health check `landing` names `skip-merge` again, once the lander stands at that event |
| `doc.lander.spent` and `dropped` | from the dispatch document, when a save moves the same row there. Once the row has left, there is nothing to rebuild it from: it stays, and only a repeat under the same ID has no use of it: an ask is refused, and an override waits |
| `doc.lander.place` | from the dispatch document in the same way. An ask from the same place that meets it first deletes it |
| `doc.lander.newest.<repo>.<pr>` | from the dispatch document in the same way. An ask for that pull request that meets it first deletes it: the forge's head still decides what lands |
| `doc.lander.trains` | from the dispatch documents: each with `train_place`, or with a gate in `train_gate` or `train_sent`, has its place. One that cannot be read and names none of these may hide a place: the health check `landing` names it, and no train is admitted or gives up its place until it reads again. Individual landings go on |
| `doc.lander.dispatch.<repo>` of a followed repository, where only a part of its train reads | the train alone, from `train_gate`, `train_jobs` and `train_sent`, so that it drains and gives up its place. A `train_place` that cannot be read counts as set. Copies that contradict each other and any other damage stay as they are. On a served repository `queue-renew` does this |
| `doc.lander.fence.<repo>.<pr>.<task>.<head>` | from the dispatch document in the same way. An ask of the coordinator that meets it first is refused, and the head counts as dropped at that time. A landing, also one that `queue-renew` states, ends it |

The evidence head:

- **Facts** are those of every page that says it is of this EVT. A page from before #4713 does
  not say its EVT: it counts if no kept `doc.lander.evidence.before.*` names it. Once EVT was
  made again, the head of this EVT, or what is left of its index, has to name it too, and its
  facts go into new pages. The new head names the last `figures.evidence_head_pages` pages
  (default 16), and a new index the others.
- **Places.** EVT is read again from its first kept place. A place that neither EVT nor a page
  shows is missing, as is one that the old head missed. So what the hub no longer has can count
  as a [loss](#a-loss). Past `figures.evidence_missing_ranges` ranges (default 4096) some are
  made one, and the facts between them are
  given up: first the oldest from after the time in `seats` was saved, which the bridge's
  documents cover. The earlier ones go only where they alone reach that limit.
- **`made`.** If it cannot be read, or a kept `before` cannot, only what EVT still has counts.
  Every other place stays missing. The pages that do not say their EVT are named by
  `doc.lander.evidence.before.pages-<digest>`, at most 4096 in each, so that none counts later.
  One that says it is of this EVT is not: another instance's head can rest on it (#5259).
  If `made` cannot be read and the pages do not show that EVT is the same, it counts as made
  again.
- **`seats`**, the time of the bridge's stream, stays if it reads and is never read anew. It
  speaks for places from before it was saved only if the old head had read them, each fact that
  the old head counted is found again, and none from before that time is given up. Else, as where
  a page is lost whose places EVT no longer has, or `made` cannot be read, a loss of such places
  is never got past: nothing lands but by `merge`.
- A head that is gone is told from a first start by any other document of the lander, or by the
  places that the hub has as acknowledged by it, also where the events are gone. Without a page it counts as an EVT made
  again.
- A start that rebuilds the head reads all of EVT first, one event at a time.
