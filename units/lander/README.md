# Lander

The landing service of #2410. `hgl-ai-lander` runs it, `pending` lists
the open asks and `override` sends an operator's request.
`hgl-ai land status [REPO]` lists the running trains with their PRs and
refused attempts. With `--json` (`cmd.lander.status.v1`) each row has
`repo`, `members` in landing order and `refused_attempts`. Rows are sorted
by repository. Individual gates have no row.
A train that [`figures.red_builds`](docs/trains-red.md#a-red-train) holds back also says what was spent, what the next step takes and the command that goes on. The JSON has it as `held`, which is absent while the train is not held.

A forge without the receiver of #2962 gets no gate and no push. What can stall, and the way past it, is
[below](#ways-out). See the limits too before live use.

## Service

Each repository has its own Tokio task. Up to `figures.repository_rounds`
rounds run together. Waiting for news uses no place. When EVT is replaced,
the service cancels and joins the tasks before returning.

1. **Ask.** `req.lander.land` names repository, PR, head and task. It is saved
   under the repository's lease before the reply. A repeat changes nothing.
   An ask that names another task than Forge does is refused, or ended if
   Forge names the task later.
   A refusal with `"value": {"again": true}` is a fault of the lander: a lost
   lease, one that another lander holds, a hub fault, unusable landing settings, an EVT
   made again, or an earlier push or refusal that is not settled. It says nothing of the change. Ask again later under a new
   ID, as the hub keeps the answer to the old one (#3407). There is no answer while
   it is not known whether the ask was saved, as long as waiting can help. Where the
   queue cannot be read for want of a right or as it is damaged, this refusal names
   the fault, and the ask can be in the queue all the same. So too where what is
   kept of this ask beside the queue cannot be read. An ask that a
   [`queue-renew`](docs/ways-out.md#a-saved-queue-that-cannot-be-read) refused is not taken again under its ID.
   Only `coordinator`, `owner` and `operator` may ask. An ask from `owner` or
   `operator` is at the owner's word: line 8 of the status names the sender and the
   thread. It goes through the same gate. An ask that `console` or `slack` made
   before #3972 and that is already in the queue is finished as it was taken.
2. **Stage.** Read `main` and the PR head from the forge and commit the merge
   on the second host. A moved head, a conflict, a closed PR or a head already
   on `main` ends the ask. Before the merge the head is compared with the
   `main` that each merge left, whoever merged: of the last 256 merges
   [recorded](docs/ways-out.md#a-merge-by-hand), of each `evt.forge.pr` since, and of the lander's own last
   landing. If it holds one that the `main` just read lacks, line 1 is `missing`, nothing is
   judged against the older `main`, and the next look reads it again (#4815). One look reads
   at most 1000 events, and the next follows at once. Until all are read, line 1 is `missing`,
   and no merge is staged, no gate asked for and no refusal made that rests on `main`. They
   are read again right before such a refusal, which waits only if that brings another
   merge. A push to `main` without a pull request, and a merge that Forge has not told of
   yet, are not known.
   Then ask the forge's receiver about the PR and its task, before any
   evidence is read. The answer names the receiver, the source branch's visit
   and a digest of the forge's own facts.
3. **Judge.** One judge gives the nine lines of `evt.lander.status`, published
   when they change, and the decision to land. An ask that waits for
   evidence holds up no other. Where line 1 is unmet too, a later line that says
   `missing` may only be one that was not judged.
4. **Gate.** The asks that lack only their gate, and whose gate can be
   planned, get a `req.builder.run` for each target on each platform
   ([below](docs/gate.md#what-is-proved)), in queue order, up to `figures.gates_ahead` asks at once
   ([below](docs/gates-ahead.md#gates-ahead)). Requests leave together in segments ending after each run of
   fresh wide or repository-only gates. For those the lander rechecks live admission just
   before sending. Other gates in the segment have their `main` saved first. Accepted fresh
   gates are saved before the next segment and recovered from recorded builds after a stop. The
   request ID follows from the ask, head, visit to that head, `main`, unit,
   platform and any replaced build, so a restart repeats the request instead
   of adding one. Where an ask of the entry names a `life` of the task, the greatest is in the
   body of each new request and in both IDs (#5194). A pass counts whatever life it was asked
   for in, and a failure also stops the work asked for before a later life was named. A wide
   gate that began in an earlier life has begun: it keeps its order, also after a restart, and
   `wide.hours` does not hold the later one. A restart finds the retry that the builder took
   by its record, for each target, and repeats that request.
   A train reads the head, the open state and the hold of each member once more right before
   its gate is saved. While it builds, a new head or a close ends it and stops its builds. A
   hold stops none, and ends it only if it is still there when they have ended
   ([more](docs/trains.md#a-member-that-changes-7897)).
   Work is replaced when its own record or that of the work it
   reuses says so. The entry and the lease are checked again before a request. A standing pass
   at the same head is used again, on the same `main` or on a later one
   [where it still counts](docs/gates-ahead.md#gates-ahead). A failed gate ends the ask while its `main`
   counts, and so does one that the builder refuses twice. The hub keeps the first answer to an ID, so after a late answer or
   one refusal the request goes again under a new ID, not before `retry_seconds` are over.
   Builds, verdicts and replies count from `builder` and `tester`, or from
   `builder.<host>` and `tester.<host>`. The host of a passing build or verdict has to
   be the one that it states (#3839).

   A handoff cannot leave a failure or a “not run” from the former attempt
   in flight (#6385). For a given ID, takeover and completion both write
   against the revision of the queued or running record. If takeover wins,
   the old write fails. If completion wins, the record can no longer move.
   Both services publish only committed outcomes, so delayed delivery still
   reports the winning outcome. A peer can report “not run” for an absent
   host without changing the host in the record. The tester's `complete`
   rereads the record before announcing the result. When a peer ends a run
   for an absent tester, [`end_of_gone`](../tester/src/service/gone.rs)
   announces the value it just committed and rereads the record afterward.

   See `take_over` in [builder](../builder/src/service/absent.rs) and
   `finish` in [its service](../builder/src/service/result.rs), and `rescue_one` in
   [tester](../tester/src/service/rescue.rs) and `conclude` and `complete`
   in [its service](../tester/src/service.rs).

   By default a failure stops the rest of that gate across all targets.
   A new head confirmed by the receiver stops older gate and Ready work
   even with `gate.stop_on_failure = false`. The lander saves the first
   reason in `doc.lander.cancel.<build>` before sending `req.builder.cancel`
   and `req.tester.cancel` to the hosts with pending work. No landing waits for the answer
   or for the end of that work, as its result is not used (#8493). A host that does not answer
   is asked again when it gives its next sign of life (`alive.v1`), also by a later lander. A late pass
   cannot start tests. That holds too for a build that the builder is still admitting: `sent` in
   `doc.lander.dispatch` has the ID of each gate build from before its request leaves, also once
   its ask has left, and each without a record is stopped before the new visit is saved (#5798).
   A failure stops such builds of its own entry, visit and, on asks ahead, base in the same way.
   Manual retries and committed results stand.
5. **Land.** Have the forge read the risk again ([below](docs/review.md#risk)), check the evidence,
   save the attempt, check again, push `main`
   and the mark together, publish `evt.lander.landed`, clear the entry, delete
   the staged ref on the second host and bring its `main` up. The landing does not wait
   for the second host: while that is down, the health check `landing` says that it lacks
   the last landing, and each look tries again.
   The mark commit states the attempt (`landing-attempt.v1`, or a later version
   for a train, a flow or a [scoped](docs/flow-landings.md#scoped-landing-marks) landing), and the receiver
   refuses both refs if any of it has changed.
   An attempt needs an unused mark on the forge. Without one a ready ask waits
   `retry_seconds` between looks, line 1 is `missing`, and the health check
   `landing` names the error. If an attempt fails, line 1 says why until the next one.
   The summary repeats line 1 where it is unmet.
6. **Restart.** Settle the saved attempt from Git before anything else. A push
   is never repeated and its outcome is stated under one event ID. Only `main`
   says whether an attempt landed, never the exit status or a refusal line.

   At SIGTERM the message in hand has `[kit] stop_for`. Then each repository's lease is
   released, once the write or push that has it in use is done. Nothing that still waits for
   the lease begins. The next lander watches the lease and takes it at once, also where it was
   waiting before the stop. What is not done 20 s later is left, and its lease ends by itself,
   as after a kill (#7299). The service manager has a part in this:
   - It has to give a stop at least `stop_for` and 20 s, with systemd by `TimeoutStopSec`.
     That is 80 s with the default `stop_for` of 60 s, within systemd's default of 90 s. With
     less the lander can be killed before it has released its leases.
   - It has to send the signal to the lander alone, with systemd by `KillMode=mixed`. By
     default the running `git push` gets it too and can be cut. The attempt is then settled
     from Git, as after a restart, and the ask lands with a later one.

   By default `hgl-ai install pair` sets `KillMode=mixed` and `TimeoutStopSec=3660` for
   both lander slots. That covers the maximum `stop_for` of 3600 s and the extra 20 s.
   The single service from before the pair uses systemd's defaults (#7337).

`evt.lander.refused` ends an ask, once for each request. The refusal is saved
before it is stated. After an interruption that same refusal is stated, even
if its reason has gone, and the ask cannot land. What can still change
(a missing review, a freeze, a hold label, an open question) is a status and the
ask waits. Blocking review threads and an open finding end the ask, as in v2, though
both can be answered at the same head: ask again then. Where the gate's work was not
run, `ids` names the build or test run.

A review counts only where the turns that could write make an unbroken chain to the head, from
`main` or from the `carried` head that the task's first worker turn names. A turn that
ended where it started, at a commit of `main`, wrote nothing and breaks no chain, but its seat
and family still count as a writer (#7309).

The reply to an accepted ask names the entry that took it, `request`: its own,
or the older one for the same head that it joined. An ask that the hub delivers after
a newer one keeps its place in the queue. If the newer one is for the same pull
request, the older joins it, or is refused where it names another head or task.

`doc.lander.dispatch.<repo>` holds the open asks. A request that no open entry needs
moves to `doc.lander.spent.<repo>.<id>`: its place, its intake time, the entry that took
it and a digest. The one with the greatest `life` of an open entry stays. `doc.lander.place.<repo>.<seq>` has the ID that came from a REQ place, and
`doc.lander.newest.<repo>.<pr>` the newest one of a pull request. The fence of a dropped
head moves to `doc.lander.fence.<repo>.<pr>.<task>.<head>`, and what an override dropped or set
aside to `doc.lander.dropped.<repo>.<override id>`. A landing marks the fences of its pull
request as `ended` and deletes none: the late write of an earlier holder of the lease could bring
one back. A fence also has the revision that its drop was saved over, so a drop after the landing
is the newer one even if EVT has not moved. `doc.lander.lost.<repo>.<id>` says for good
that a `queue-renew` refused the ask or found it refused, with `told` once that was stated or the
head landed, and `doc.lander.owed.<repo>.<id>` that it is still to be stated. Each write moves at
most `figures.dispatch_compact_batch` (default 32) of each, so the document of an earlier
lander gets smaller step by step (#3776).

When an older evidence head lacks `writer_decisions`, startup reads retained
writer decisions through its cursor. The log gives the range, event count and
elapsed seconds. If another writer advances the head, the next attempt reads
only the new places and checks the decisions against the current pages and
index. Retries verify staged pages against the retained decisions and
rewrite missing or changed pages from memory. A definite conflict discards only newly
written index nodes. An uncertain write keeps the nodes the head may name.

`figures.decision_recovery_tries` bounds attempts to save the marker and
also limits startup index checks when the writer keeps replacing the root.
After either limit the standby can serve. Health reads the last committed
snapshot during recovery and warns under `writer_decisions` until the marker
and recovered facts are saved together. The EVT watch retries the upgrade.
New landings wait for the marker.

To upgrade an existing head while the service runs, use
`hgl-ai-lander upgrade-decisions --host-file FILE` with the lander's credentials.
It uses the same bounded recovery and exits with an error if still pending.
Running it again on a marked head leaves the head unchanged.

One writer publishes a snapshot of the head and recent facts. Readers share
page and index caches and release the cache locks before hub reads. The
writer retires old index paths after their readers finish.

`doc.lander.evidence` and its pages keep every fact the judge can use, saved
at its EVT place before the event is acknowledged. No fact is
dropped. The head names up to `figures.evidence_head_pages` pages (default 16). The next one
moves them into the index, a tree of `doc.lander.evidence.index.<id>` with at most
`figures.evidence_index_rows` rows each (default 256): the page of each fact under
each subject, and what Forge told of each pull request. Each page has the time when its EVT
was made. A start reads the head's pages and the whole index, and a judgement the parts of
the index and the pages with a fact of its change. Facts that name no pull request and no
issue concern every change, so the newest stay in memory ([how many](docs/settings.md)). A storage
time that an old page lacks is asked of EVT once in each run, also where EVT no longer has
the event. A place that
was never delivered stays missing until `unskip` delivers it ([below](docs/ways-out.md#a-loss)). An `unskip` of a message from an EVT that is gone is refused, and it stays aside. Nor can
`unskip` deliver one whose envelope the kit cannot read: the kit acknowledges that without
the lander. The copy also keeps the time when the hub made `EVT`, saved before the first
event is taken. It is compared at each start, before each event is taken, before each
judgement and at each reading of the tail. A page or fact lost after it was saved is read
again from EVT, or is missing, while the head names its page
([below](docs/ways-out.md#a-saved-document-that-cannot-be-read)). Later it is an error when it is read: the
changes that it concerns do not land. So is a lost or changed part of the index, until the
next start or the next delivery that cannot be saved without it: then the head is rebuilt.
The health check `evidence` is ok only when the next place is empty and the newest
place that this run knows of was read; otherwise it says what is unproven. That place is
of an own event, or of the EVT tail, which each check of an attempt reads.
An end and a landing are decided only after EVT was read to its tail.

A fact that names no change is news for every ask only where its kind can change a
judgement so: an issue, a comment, a review, a build, a verdict or work that was not run.
Of the other kinds, such as the turn of a control seat, the judge takes only what names the
change, and one that names none wakes no loop (#4511).

### Ways out

Each state in which the lander refuses, waits or stops, against the card in
`design/v3/3-contracts.md` (#4306). `merge` stands for
`hgl-ai land override merge REPO#PR HEAD --reason TEXT`, which line 8 of a status names, always
whole, while a line is unmet and `merge` could land that head. Where line 1 has the command
of another way, line 8 names none. `drop` stands for
`hgl-ai land override drop`, `set-aside` for `hgl-ai land override set-aside`,
`skip-merge` for `hgl-ai land override skip-merge REPO#PR EVENT --reason TEXT`, and
`queue-renew` for `hgl-ai land override queue-renew`.

| State | Shown | Way past it |
| --- | --- | --- |
| Evidence is missing or fails: review, sign-off, findings, gate, risk, hold label, freeze, open question, closing keyword, hygiene, a change of two units, a loss | lines 1 to 7, or `evt.lander.refused` | supply it, or `merge` |
| The settings have no fitting row for the change | line 1 or 5 | the owner sets the row, or `merge` |
| The designer's read of a change is asked for at an older visit, as after a push of the same commit (#4305) | line 1, with both places | [a fresh request and read](docs/review.md#the-designers-read), or `merge` |
| Evidence of the change cannot be read | the health checks `evidence` and `landing` | `merge` |
| The head moved, conflicts with `main` or is on it, or the pull request is closed | `evt.lander.refused` or the override's refusal | none: ask for the new head |
| The head holds a commit that a merge left as `main`, and `main` lacks it (#4815) | line 1, with both commits | none needed where `main` was read too early; after a rewrite of `main`, a head without that commit, or `merge` |
| An ask waits for a head that is gone | `hgl-ai land pending` | `drop` |
| An operator dropped the head | the refusal of the ask | an ask from the owner or the operator, a new push, or `merge` |
| A refusal cannot be stated | line 1 of its ask, with the command | `drop` of that ask |
| The last attempt cannot be settled, or its mark is gone | line 1 of every ask, with the command; for an override its refusal or the health check `landing` | [`set-aside`](docs/ways-out.md#an-attempt-that-holds-up-the-others) |
| A merge by hand or by another lander cannot be recorded, and those after it wait | the health check `landing`, with the command | [`skip-merge`](docs/ways-out.md#a-merge-event-that-holds-up-the-others) |
| A message cannot be taken | the kit's health check `messages` | `skip`, then `unskip` |
| A lease of a lander that was killed, or whose stop did not release it | none | it ends by itself. One that the running lander could not let go of is taken again at its next use |
| [A red train](docs/trains-red.md#a-red-train) sent the change back, and it is asked for again at the same head | `evt.lander.refused`, with the step | a new Ready or push, or `merge` |
| Two requested risk reads show the same missing history | line 9 of the member and its dependants | A complete read clears the hold. They stay queued while the rest get a new gate. |
| A request of a shared train is itself at fault, or its evidence disagrees | line 5 of each member, and the health check `landing` | once its cause is gone, `drop` of a member: the rest gets a new gate |
| [A red train](docs/trains-red.md#a-red-train) needs more than `figures.red_builds` | the log, line 5 of each member, the health check `landing` and `hgl-ai land status`, with the command | `drop` of the member at fault, or a higher figure |
| The builder did not take a gate request | the health check `landing` | it is sent again by itself, or `merge` |
| The forge gives no new mark | line 1, and the health check `landing` | the receiver's `renew` (`units/forge/README.md`) |
| The forge, its receiver or the second host cannot be reached | the health check `landing` | none here: `merge` needs them too |
| EVT was made again | the health check `evidence` | it starts again by itself |
| `doc.lander.dispatch` cannot be read | the health check `landing`, with the part, the revision and the whole command. Nothing is written, so the revision stays | [`queue-renew`](docs/ways-out.md#a-saved-queue-that-cannot-be-read) |
| `doc.lander.evidence` or a page that it names, `doc.lander.visits`, `doc.lander.byhand`, `doc.lander.skipped` or `doc.lander.trains` cannot be read | the health check `documents` | none needed: the lander [rebuilds it](docs/ways-out.md#a-saved-document-that-cannot-be-read) and goes on. What no longer counts is supplied again, or `merge` |
| `doc.lander.newest`, `place` or `fence` cannot be read, or `spent` or `dropped` while the dispatch document still has the same row | the health check `documents`, once the lander has met it | none needed: it is [rebuilt](docs/ways-out.md#a-saved-document-that-cannot-be-read) |
| `doc.lander.spent` cannot be read, and its row has left the dispatch document | only the refusal of the same ask when it is sent again: it names the document and says to ask again. No health check names it | it is not rebuilt, and holds up nothing else. See `hgl-ai land pending` for what is still open, and ask for that under a new ID |
| `doc.lander.dropped` cannot be read, and its row has left the dispatch document | the override that it is of has no answer when it is sent again, as its drop was done. The health check `landing` names the document. A `queue-renew` goes on and names it in `set_aside`. Where only the answer of a `set-aside` does not read, its ask still counts as dropped, and the record says so. Else it is taken for no drop. A `set-aside` as missed that still reads in it counts. Each row of the dispatch document becomes this document, a damaged one as it is. One that is there for the same ask and lacks what the `set-aside` answered gets that from the row. A row that says something else is kept [beside it](docs/ways-out.md#a-saved-document-that-cannot-be-read), and counts in the same way | it is not rebuilt, and holds up nothing else. See `hgl-ai land pending` for what is still open |
| `doc.lander.spent`, `place` or `dropped` reads and says something else than its row in the dispatch document | the refusal of any ask: it names the document and says to ask again. For `dropped` the override that it is of waits too | **none yet**: neither is known to be right, so nothing is written over. After a `queue-renew` the row of `dropped` can be [beside it](docs/ways-out.md#a-saved-document-that-cannot-be-read) instead: then no ask is refused, and only the override waits |
| `doc.lander.lost` or `owed` cannot be read | the health check `landing` for `owed`, the log for `lost` | none needed while the ask is in the queue or its request in the dispatch document: [the refusal](docs/ways-out.md#a-saved-queue-that-cannot-be-read) is written again, beside one that is not JSON |
| One of those but `lost` and `owed` (`dropped`: while its row is in the dispatch document), a page or `doc.lander.dispatch` too, is not JSON at all | the health check `landing`, or no start | **none yet**: the kit gives neither its bytes nor its revision, and the same error as for a failed read, after which nothing is rebuilt |
| The landing file cannot be read, does not name the sender, or says `followed` | the refusal | none: it is the owner's alone |

### Hygiene

v2's `hygiene_files` and `hygiene_lines` with their defaults (`src/hygiene.rs`), on
what the staged merge changes on `main`: generated files by name, and added lines
with a path under a home directory or an agent's temporary directory. Line 1 `fails`
and names them, and the ask ends `blocked`. There is no setting, and v2's
`--hygiene-read` is not carried. `override merge` alone gets past it.

## Operator commands

`pending`, `override` and `serve` also take the leading `land` that the front
passes on. `land` alone is refused and never starts the service.
`pending [REPO] [--repo REPO] [--overdue] [--limit N]` lists open asks oldest
first: `REPO` or `--repo REPO` (not both) limits to one repository, `--overdue`
keeps only overdue asks, and `--limit N` (a positive integer) keeps at most the
oldest `N` matching asks.
`override` alone lists the ways. Use `override merge REPO#PR HEAD` or
`override drop REPO#PR HEAD --at REVISION --ask-id LAND_ID` with the values
from `pending`. `override set-aside`
[sets the last attempt aside](docs/ways-out.md#an-attempt-that-holds-up-the-others): line 1 of a status has
its command. Use
`override skip-merge REPO#PR EVENT` with the values from the health check `landing`, which also
has the command of `override queue-renew REPO`. The kit
also supports `skip ID` and `unskip ID`. Each request takes `--reason TEXT` and optionally `--thread ID`. Alternatively supply the
whole body with `override --request FILE`. If the outcome is unknown, repeat
the same request with `--id ID` using the override ID in the diagnostic.
The service checks authority and applies the request.

## Not carried

From v2's closing keywords (`crates/forge/src/forge/closing.rs`), by the
architect's ruling on #3446:

- `Closes-task:`. The task is the only issue that a landing may close.
- v2 only counted the risk of an issue that a comment closes. It is refused now.
- In the title, the description and the comments a reopen keyword, or a negated one
  about the task itself, is not seen: the risk document does not state them.
- The warnings about a reference that the forge does not act on (#1787).

## Pages

One subject, one page. A change edits the page of its subject.

- [Attempt](docs/attempt.md)
- [Recovering flow landings and scoped marks](docs/flow-landings.md)
- [A followed repository](docs/followed.md)
- [Which gate, what is proved](docs/gate.md)
- [Gates ahead and wide landings](docs/gates-ahead.md)
- [Integration tests and limits before live use](docs/integration.md)
- [The designer's read, waived reviews, steps left out, risk](docs/review.md)
- [Settings](docs/settings.md)
- [Sources in v2](docs/sources.md)
- [Shared trains](docs/trains.md)
- [Compiling ahead](docs/trains-compile.md)
- [Checking landing rules](docs/check-rules.md)
- [A red train](docs/trains-red.md)
- <a id="an-attempt-that-holds-up-the-others"></a>[Overrides, attempts and merge events that hold up others](docs/ways-out.md),
  with [an attempt that holds up the others](docs/ways-out.md#an-attempt-that-holds-up-the-others)
