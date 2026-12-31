# Lander

The landing service of #2410. `hgl-ai-lander` runs it, `pending` lists
the open asks and `override` sends an operator's request.
`hgl-ai land status [REPO]` lists the running trains with their PRs and
refused attempts. With `--json` (`cmd.lander.status.v1`) each row has
`repo`, `members` in landing order and `refused_attempts`. Rows are sorted
by repository. Individual gates have no row.

A forge without the receiver of #2962 gets no gate and no push. What can stall, and the way past it, is
[below](#ways-out). See the limits too before live use.

## Recovering flow landings

Leave `[lander] write_v5` off until both slots run the recovery reader
from #7039 with the history fix from #7050. The Forge receiver and install
access window must also read v5 everywhere. Then roll the writer, enable
`write_v5 = true` on every holder and only then activate a flow row with a
`land` step. For a tested unit train enable Forge’s unit train admission
for the destination too. To roll back, remove the land steps first, then
disable writes. Keep the readers while a saved attempt or reachable mark
can name v5.

The destination switches when any land row can match its repository glob.
Other repositories keep their old marks and status text. An individual
landing uses a one-member train. Each member takes the first matching row
whole. A missing land step keeps the seven default needs. An explicit
empty list still requires the exact PR, task, visit, head, risk record
and clean merge chain. Line 5 asks for the combined build and release
pass only when testing is due. A test waiver needs a live waiver for
every member, including members that omitted testing. An omission alone
needs no waiver. The sign-off and review lines can be selected independently.

The status lines show omissions and waivers with the recorded setter,
reason and waiver deadline. The saved mark binds one rules revision for
the push. A changed revision, moved head or expired waiver invalidates
the decision. The next look judges again. After a refused push, Git
settlement comes first. Line 9 reports the receiver’s reason, including
the PR and need when supplied. Changed evidence triggers a new judgement.
Other refusals wait for the retry. Repeated refusals of a pinned gate or
the same gate-free decision call for operator attention. A receiver
refusal never fails a test.

A member that needs no tests waits outside the group until its landing
proofs hold. Independent changes can land while its review is pending.
Changes that carry its commits wait with it even if queued first. Later
changes with overlapping paths and changes that depend on it through a
saved gate also wait. Once a hold and test waiver expire, a change can
start its own gate while a review required only to join is still pending.

A missing test plan cannot waive the designer read of a contract when
the row requires the pull-request proof.
If the group needs a shared gate, each prefix must have a usable plan
for failure isolation. A gate-free prefix without a plan lands separately.
For a gate-free push, each merge announces only units changed against
its first parent that still have a manifest at that merge. Their platforms
come from those manifests, including when renewal has only the mark.
A change that would deploy more than one unit or names invalid deployment
platforms waits outside the group with the reason on line 1.

Recovery checks the repository, tasks, shared rules revision and complete
merge chain. Replay uses the accepted needs and exceptions, even after a
waiver expires. A member that omitted testing and supported another
member's test waiver reports both exceptions. The original event IDs
remain tied to the repository, pull request and merge.

## Plan for changes during a push (#6843)

Use the union of member dependencies from the earliest place per subject
(see `history::kinds`, `View::concerns` and `Decision::before`).

* Ready, receipt and signoff events and bridge turns can change authorship,
  independence or approval. Include blocked for an architect's bar, and
  done, blocked and coordinator decisions for a designer's read.
  A worker or topic turn belongs to its repository and task. Another task's
  turn cannot write this task's history or retract its review. Compare all
  names in envelope and body, including the seat, with every member's
  repository, task and PR. Role or head alone cannot prove independence.
* Forge PR events track visits and merges. Issues, comments and reviews
  can invalidate risk, including linked issues outside the repository.
  Builder built and not_run and tester verdict and not_run events can
  change the proof by work ID, including reused originals. A different task
  alone proves nothing for these dependencies.
* Keep exact revisions for rules (including freezes), member risk and all
  supporting build and test records. Bind the whole owner thread set as a
  new thread can block a member. Bridge seat documents help prove past
  gaps only. Keep the settings digest, Forge facts and source visits.

The lander reads each EVT place again from the saved train decision through
a fixed tail after rechecking every member. If there were turns, all must
be understood and unrelated to every member. Only then does the final
decision bind the turn subject through that common read. All other bounds
stay at their original places. Save the exact train mark under the lease
before pushing so recovery can compare it in full. A one-member v1 mark
uses the same final read. A failed read or save stops the push.

The receiver still refuses any later matching message under its locks,
including a turn between that final read and the atomic push. To cover
that interval, first version the mark contract (#6844), then deploy Forge
readers and recovery (#6845) before enabling a new writer (#6850). Keep
old marks strict. See [scoped landing marks](#scoped-landing-marks) for
the writer.

For the new mark, under the same source and database locks, make the last
hub check before the atomic main and mark update against a fixed EVT tail.
Read every sequence after the earliest EVT bound through that tail inclusive.
Apply each subject's own lower bound. Validate stream identity and coverage
after reading. Refuse gaps, unreadable messages, unknown versions of bound
events, conflicting names or uncertain scope. Only pass a later bound event
when its validated dependencies are disjoint from every member. Start with
turns. Keep the strict check wherever the mark lacks enough information to
prove disjointness. The tail is the EVT decision point. Later arrivals have
the same race as today's final read.

Script the receiver with 200 unrelated turns (both refs advance), a member
reviewer's withdrawal among them, and an unreadable place (neither ref
moves in either failure). Until rollout, shorten the retry after a refused
push and report refusals on line 9 of each active train member.

## Scoped landing marks

With `[lander] write_scoped = true` a landing by the default rules names the
task of each member, so that the receiver can tell later events of other tasks
(#6850, "Scoped landing marks" in `contracts/README.md`):

| Landing | Mark |
| --- | --- |
| a group, or one member, with a unit gate | v7 `units` instead of v4 |
| a group of two or more with a repository gate, no build of it [compiled ahead](#compiling-ahead) | v7 `repository` instead of v2 |
| one change outside a group, of a repository whose only row is `repository`, passed on the `main` that it lands on | v6 instead of v1 |
| any other single change, any other group, a [stack](#gates-ahead), an override, a fence | as before |
| a destination with a land step | v5, as before |

Two of these keep the old mark as the receiver could not prove the new one. The
gate of a group of one runs on its merge, and v6 needs work on the head of the
PR. A build compiled ahead needs its events, and v7 `repository` cites none.

The task is the one that the change was judged for, or the PR where the ask
names none. The exact mark is saved under the lease before its only push,
also for v6 (`scoped` in the record). Restart, renewal and the recognition of
earlier landings compare or read the whole mark. The set-aside of a group does
so too where the primary has its history. That of a single, v1 or v6, does not:
it rests on the operator's outcome and on `main`. A `waiver` mark has no writer
and is not read, as the receiver refuses it.

**What passes is for the receiver.** The contract text lets only turns of other
tasks pass. The receiver in this repository (`hub/scoped/others.rs` of
`units/forge`) also passes other events, such as a label on an issue outside
the group (#7131), if the risk records show all that the members rest on.
Which of the two a deployed receiver does depends on its build. An event about
a member is refused by both. The scripted receiver of the tests here checks
neither later events nor the work behind a gate.

Order of the rollout, as the lander cannot check the first two steps:

1. The Forge receiver (#6845) and the install access window (#6909) read v6
   and v7 everywhere, and the receiver has `landing_settings`.
2. Both slots of the lander run this reader. Keep `write_scoped` off until a run
   against the real receiver under turn traffic has passed and its result is
   recorded on #7138.
3. Set `write_scoped = true` on every holder. It counts from the next look.

To roll back set it to false first. Keep the readers while a saved attempt or
a reachable mark can name v6 or v7: an older lander cannot settle one.

## Service

One loop for each repository of the landing settings, beside the kit's service:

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
   [`queue-renew`](#a-saved-queue-that-cannot-be-read) refused is not taken again under its ID.
   Only `coordinator`, `owner` and `operator` may ask. An ask from `owner` or
   `operator` is at the owner's word: line 8 of the status names the sender and the
   thread. It goes through the same gate. An ask that `console` or `slack` made
   before #3972 and that is already in the queue is finished as it was taken.
2. **Stage.** Read `main` and the PR head from the forge and commit the merge
   on the second host. A moved head, a conflict, a closed PR or a head already
   on `main` ends the ask. Before the merge the head is compared with the
   `main` that each merge left, whoever merged: of the last 256 merges
   [recorded](#a-merge-by-hand), of each `evt.forge.pr` since, and of the lander's own last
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
   ([below](#what-is-proved)), in queue order, up to `figures.gates_ahead` asks at once
   ([below](#gates-ahead)). Requests leave together in segments ending after each run of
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
   Work is replaced when its own record or that of the work it
   reuses says so. The entry and the lease are checked again before a request. A standing pass
   at the same head is used again, on the same `main` or on a later one
   [where it still counts](#gates-ahead). A failed gate ends the ask while its `main`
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
   `finish` in [its service](../builder/src/service.rs), and `rescue_one` in
   [tester](../tester/src/service/rescue.rs) and `conclude` and `complete`
   in [its service](../tester/src/service.rs).

   By default a failure stops the rest of that gate across all targets.
   A new head confirmed by the receiver stops older gate and Ready work
   even with `gate.stop_on_failure = false`. The lander saves the first
   reason in `doc.lander.cancel.<build>` before sending `req.builder.cancel`
   and `req.tester.cancel` to the hosts with pending work. A late pass
   cannot start tests. That holds too for a build that the builder is still admitting: `sent` in
   `doc.lander.dispatch` has the ID of each gate build from before its request leaves, also once
   its ask has left, and each without a record is stopped before the new visit is saved (#5798).
   A failure stops such builds of its own entry, visit and, on asks ahead, base in the same way.
   Manual retries and committed results stand.
5. **Land.** Have the forge read the risk again (below), check the evidence,
   save the attempt, check again, push `main`
   and the mark together, publish `evt.lander.landed`, clear the entry, delete
   the staged ref on the second host and bring its `main` up. The landing does not wait
   for the second host: while that is down, the health check `landing` says that it lacks
   the last landing, and each look tries again.
   The mark commit states the attempt (`landing-attempt.v1`, or a later version
   for a train, a flow or a [scoped](#scoped-landing-marks) landing), and the receiver
   refuses both refs if any of it has changed.
   An attempt needs an unused mark on the forge. Without one a ready ask waits
   `retry_seconds` between looks, line 1 is `missing`, and the health check
   `landing` names the error. If an attempt fails, line 1 says why until the next one.
   The summary repeats line 1 where it is unmet.
6. **Restart.** Settle the saved attempt from Git before anything else. A push
   is never repeated and its outcome is stated under one event ID. Only `main`
   says whether an attempt landed, never the exit status or a refusal line.

`evt.lander.refused` ends an ask, once for each request. The refusal is saved
before it is stated. After an interruption that same refusal is stated, even
if its reason has gone, and the ask cannot land. What can still change
(a missing review, a freeze, a hold label, an open question) is a status and the
ask waits. Blocking review threads and an open finding end the ask, as in v2, though
both can be answered at the same head: ask again then. Where the gate's work was not
run, `ids` names the build or test run.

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
and recovered facts are saved together. The EVT watch and each new landing
view retry the upgrade.
New landings wait for the marker.

To upgrade an existing head while the service runs, use
`hgl-ai-lander upgrade-decisions --host-file FILE` with the lander's credentials.
It uses the same bounded recovery and exits with an error if still pending.
Running it again on a marked head leaves the head unchanged.

`doc.lander.evidence` and its pages keep every fact the judge can use, saved
at its EVT place before the event is acknowledged. No fact is
dropped. The head names up to `figures.evidence_head_pages` pages (default 16). The next one
moves them into the index, a tree of `doc.lander.evidence.index.<id>` with at most
`figures.evidence_index_rows` rows each (default 256): the page of each fact under
each subject, and what Forge told of each pull request. Each page has the time when its EVT
was made. A start reads the head's pages and the whole index, and a judgement the parts of
the index and the pages with a fact of its change. A place that
was never delivered stays missing until `unskip` delivers it ([below](#a-loss)). An `unskip` of a message from an EVT that is gone is refused, and it stays aside. Nor can
`unskip` deliver one whose envelope the kit cannot read: the kit acknowledges that without
the lander. The copy also keeps the time when the hub made `EVT`, saved before the first
event is taken. It is compared at each start, before each event is taken, before each
judgement and at each reading of the tail. A page or fact lost after it was saved is read
again from EVT, or is missing, while the head names its page
([below](#a-saved-document-that-cannot-be-read)). Later it is an error when it is read: the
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
| The designer's read of a change is asked for at an older visit, as after a push of the same commit (#4305) | line 1, with both places | `merge` |
| Evidence of the change cannot be read | the health checks `evidence` and `landing` | `merge` |
| The head moved, conflicts with `main` or is on it, or the pull request is closed | `evt.lander.refused` or the override's refusal | none: ask for the new head |
| The head holds a commit that a merge left as `main`, and `main` lacks it (#4815) | line 1, with both commits | none needed where `main` was read too early; after a rewrite of `main`, a head without that commit, or `merge` |
| An ask waits for a head that is gone | `hgl-ai land pending` | `drop` |
| An operator dropped the head | the refusal of the ask | an ask from the owner or the operator, a new push, or `merge` |
| A refusal cannot be stated | line 1 of its ask, with the command | `drop` of that ask |
| The last attempt cannot be settled, or its mark is gone | line 1 of every ask, with the command; for an override its refusal or the health check `landing` | [`set-aside`](#an-attempt-that-holds-up-the-others) |
| A merge by hand or by another lander cannot be recorded, and those after it wait | the health check `landing`, with the command | [`skip-merge`](#a-merge-event-that-holds-up-the-others) |
| A message cannot be taken | the kit's health check `messages` | `skip`, then `unskip` |
| A lease of a lander that stopped | none | it ends by itself. One that the running lander could not let go of is taken again at its next use |
| [A red train](#a-red-train) sent the change back, and it is asked for again at the same head | `evt.lander.refused`, with the step | a new Ready or push, or `merge` |
| A request of a shared train is itself at fault, or its evidence disagrees | line 5 of each member, and the health check `landing` | once its cause is gone, `drop` of a member: the rest gets a new gate |
| [A red train](#a-red-train) needs more than `figures.red_builds` | line 5 of each member, and the health check `landing` | `drop` of the member at fault, or a higher figure |
| The builder did not take a gate request | the health check `landing` | it is sent again by itself, or `merge` |
| The forge gives no new mark | line 1, and the health check `landing` | the receiver's `renew` (`units/forge/README.md`) |
| The forge, its receiver or the second host cannot be reached | the health check `landing` | none here: `merge` needs them too |
| EVT was made again | the health check `evidence` | it starts again by itself |
| `doc.lander.dispatch` cannot be read | the health check `landing`, with the part, the revision and the whole command. Nothing is written, so the revision stays | [`queue-renew`](#a-saved-queue-that-cannot-be-read) |
| `doc.lander.evidence` or a page that it names, `doc.lander.visits`, `doc.lander.byhand`, `doc.lander.skipped` or `doc.lander.trains` cannot be read | the health check `documents` | none needed: the lander [rebuilds it](#a-saved-document-that-cannot-be-read) and goes on. What no longer counts is supplied again, or `merge` |
| `doc.lander.newest`, `place` or `fence` cannot be read, or `spent` or `dropped` while the dispatch document still has the same row | the health check `documents`, once the lander has met it | none needed: it is [rebuilt](#a-saved-document-that-cannot-be-read) |
| `doc.lander.spent` cannot be read, and its row has left the dispatch document | only the refusal of the same ask when it is sent again: it names the document and says to ask again. No health check names it | it is not rebuilt, and holds up nothing else. See `hgl-ai land pending` for what is still open, and ask for that under a new ID |
| `doc.lander.dropped` cannot be read, and its row has left the dispatch document | the override that it is of has no answer when it is sent again, as its drop was done. The health check `landing` names the document. A `queue-renew` goes on and names it in `set_aside`. Where only the answer of a `set-aside` does not read, its ask still counts as dropped, and the record says so. Else it is taken for no drop. A `set-aside` as missed that still reads in it counts. Each row of the dispatch document becomes this document, a damaged one as it is. One that is there for the same ask and lacks what the `set-aside` answered gets that from the row. A row that says something else is kept [beside it](#a-saved-document-that-cannot-be-read), and counts in the same way | it is not rebuilt, and holds up nothing else. See `hgl-ai land pending` for what is still open |
| `doc.lander.spent`, `place` or `dropped` reads and says something else than its row in the dispatch document | the refusal of any ask: it names the document and says to ask again. For `dropped` the override that it is of waits too | **none yet**: neither is known to be right, so nothing is written over. After a `queue-renew` the row of `dropped` can be [beside it](#a-saved-document-that-cannot-be-read) instead: then no ask is refused, and only the override waits |
| `doc.lander.lost` or `owed` cannot be read | the health check `landing` for `owed`, the log for `lost` | none needed while the ask is in the queue or its request in the dispatch document: [the refusal](#a-saved-queue-that-cannot-be-read) is written again, beside one that is not JSON |
| One of those but `lost` and `owed` (`dropped`: while its row is in the dispatch document), a page or `doc.lander.dispatch` too, is not JSON at all | the health check `landing`, or no start | **none yet**: the kit gives neither its bytes nor its revision, and the same error as for a failed read, after which nothing is rebuilt |
| The landing file cannot be read, does not name the sender, or says `followed` | the refusal | none: it is the owner's alone |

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
  every question, as before `renew`, the lander cannot know the [visit](#attempt). A review,
  sign-off or build from that time does not count for such a head, and line 2, 3 or 5
  says that it is from before the branch's present visit: ask for it again.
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

A merge in a [followed repository](#a-followed-repository) or [by hand](#a-merge-by-hand)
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

### A followed repository

`followed = true` of a repository in the landing settings (#3109, #3111) says that another
lander lands there. This one has no right on its `main`. The line is read at each look, at
each ask and override, and at both checks of an attempt.

- It only fetches from the forge. It sends no push: no mark, no question to the receiver and
  no staged merge. A land ask and an override (`merge`, `drop`, `set-aside`) are refused.
  [`skip-merge`](#a-merge-event-that-holds-up-the-others) is not.
- Each merge into `main` that `evt.forge.pr` tells of is recorded once as
  `evt.lander.landed` with the mark `followed`. `doc.lander.follow.<repo>` has the place up
  to which that is done. It is saved after the event, whose ID is of the merge.
- `resulting_main` is `main` as it is when the merge is recorded, as Forge can tell of a
  later merge first.
- `units` has each `units/<unit>/` that a step of the merge on `main` touched and that has a
  `unit.toml` at that `main`. The steps are read one by one along the first parents, as the
  builder does for a unit's version: a fast-forward that changes a unit and puts it back
  names it (#4683). A unit that a later step of `main` changed is left out, as the landing of
  that step names it. So is one whose last step an earlier record named, as when Forge told
  first of a later merge: the place has the last version named of each unit. The lock of a
  unit does not count in a step that touches `kit/`, whatever else is in it. If the later step
  was a push without a pull request, no landing names the unit until it changes again. Its
  platforms are the `verdicts` of its row. Without a row they are those of its `unit.toml`,
  and where the repository has `verdicts`, only the ones named there. Set
  one of the two if a `unit.toml` names a platform that has no builder. Of several pull
  requests that came with one merge, the first one recorded names the units, and the others
  have empty `units`.
- `previous_main` is there for a merge commit of the head. After a squash, a rebase or a
  fast-forward it is not known. The units are then those of all that came since the
  newest recorded `main` below the merge, of the last 32, so also where Forge told of a
  later merge first. If there is none, the last commit alone counts, which can name too few
  units: the log says so. That is the first merge recorded, one told of after it that is
  older, and a `main` that was rewritten.
- What another lander let in holds up nothing. A path that is not UTF-8 still shows its
  unit. A unit whose `unit.toml` is a directory, not UTF-8 or invalid is left out, and
  the log names an unreadable or invalid one.
- A merge that git does not show on `main` waits, with those after it, and the health check
  `landing` names it, with the [way past it](#a-merge-event-that-holds-up-the-others).
- **The line is set on a served repository.** Merges count from the first look that finds
  it. Open asks stay, and nothing judges them until the line is out again. A push of this
  lander that is not settled then has to be settled first: take the line out until it is.
- **The line is taken out.** The place is deleted, and the repository is served from the next
  look.
- Settings that cannot be read leave a served repository served, where nothing can land
  without them. Else nothing is done until they can be read.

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
- `units` and `previous_main` are as [above](#a-followed-repository), at that `main`. A unit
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

### Which gate

`units` of the repository in the landing settings chooses the gate of each path. A
change cannot choose its own. The rows are read again at each check of an attempt.

| The rows | A path | Its gate |
| --- | --- | --- |
| only `repository` | any | `repository` |
| units, with or without `repository` | `units/<unit>/…` | that unit |
| the same, with a row `kit` or `contracts` | `kit/…`, `contracts/…` | that target |
| the same, without it | `kit/…`, `contracts/…` | refused: `no gate yet for kit/` |
| a row `kit` | `kit/Cargo.toml` or `kit/Cargo.lock` with `units/*/Cargo.lock`, nothing else | `kit` |
| the same | any other that the row `repository` covers | `repository` |
| the same | any other | refused: `no gate covers PATH` |

- The row covers the prefixes in its `paths`, or every path if it has no `paths`. That
  also holds where it is the only row. An empty prefix makes the file invalid. An entry
  that names a file is a prefix too: `README.md` covers `README.md.old`.
- A path of `units/repository/`, `units/kit/` or `units/contracts/` is refused: the names
  are reserved (`contracts/README.md`). A change of two targets is refused.
- So is a change of `recipes/` with recipe examples under `contracts/`, which
  `units/checks/one-area.tsv` lets go together and the builder takes as `repository`. The
  coordinator asks for no landing of it either. v2 lands it until it is retired.
- **Settings that do not fit** end no ask. Line 1 `fails` and names the setting, and the
  ask goes on once the owner has set it. That is a repository with no row, and one with
  only `repository` whose `main` or merge has a `units/*/unit.toml`.
- The gate of `repository` can leave out steps ([below](#a-step-left-out)).
- The unit `repository` has its `tests.toml` at the root. The status names it.
- `evt.lander.landed` has empty `units` for `repository`, `kit` and `contracts`, also
  where the kit's change refreshed locks of units: nothing is deployed from them.

### What is proved

`src/required.rs` works the set out from the staged main and merge, the owner's rows and
the installed `checks`, at each look and at both checks of an attempt (#2656, #2695).
No ask, label or result adds to it or takes from it.

| The change | Its targets | Also needed |
| --- | --- | --- |
| a unit, or `repository` | that one | |
| `kit`, also with locks of units | `kit` and every unit | `lander.checks` |
| `contracts` | `contracts` | `lander.checks`, and [the designer's read](#the-designers-read) |
| any that touches `read_paths` | as above | the designer's read too |

- **Platforms** are the `verdicts` of each target's own row, and a row that is too short
  lets nothing land. `kit` and `contracts` need `linux-x86_64` and `macos-arm64`. A unit
  needs each platform that the repository's own `verdicts` name and its `unit.toml` too,
  on main or in the merge: a change drops none, and one that it adds counts at once. If
  one is lacking, line 1 `fails` with the row and the platform, and the ask waits. A row
  with `left_out` is refused, as before.
- **Inventory**, for `kit`: each unit has `unit.toml`, `recipe.toml` and `tests.toml`, and
  the rows name exactly the units of the tree. If not, line 1 `fails` with the unit's name,
  no build is asked for and the ask waits. A change that adds or removes a unit or one of
  these files beside the kit ends the ask, with the unit's name.
- **The release unit**, changed itself or as a unit of the kit's gate, has an ordinary gate
  while no `[[release.platform]]` row of `units/release/release.toml` in the staged merge
  names units. With one, line 1 is `missing` with `no packed inputs for the release unit`
  (#4358). If the file is missing or unreadable, line 1 `fails` and says so. No build is
  asked for then, and the ask waits.
- **`checks change`** gets the changed paths of the merge, a rename by both names, as the
  builder sends them. Its areas have to be those that the lander sees. A refusal ends the
  ask. No answer, or another one, leaves line 1 `missing`. Where `lander.checks` is set it
  judges each change of a repository with units.
- **A file over 1 MiB** is not read: a `unit.toml`, `tests.toml` or `release.toml`. Line 1
  `fails` with its path and size, no build is asked for and the ask waits. In a merge by hand such
  a `unit.toml` leaves its unit unrecorded, with a warning in the log.
- **Git output that grows with a change** is bounded too: 4 MiB for the hygiene diff,
  1 MiB for commit messages, path lists and commit lists, 4 MiB for the `units/` tree
  inventory, and 8 MiB for a batch of files read together. Past any of these limits, line 1
  `fails` with the reason, no build is asked for and the ask waits. `override merge` gets
  past them, up to the 64 MiB safety cap on any single Git command's stdout (such as the
  path list read when recording touched units).
- **The tests** of `kit` and `contracts` are the reviewed plan on main,
  `units/builder/plans/<repo>/<target>/tests.toml`. A unit's are its own in the merge.
- **One request** goes out for each target on each platform, and each has its own build and
  verdict. Line 5 gives the count and the missing ones, as many as fit in 512 characters.
  A failed one ends the ask. If work was refused without being run,
  line 5 includes its build or test run ID when known.
- The attempt in `doc.lander.dispatch` keeps all `proofs`: target, platform, both EVT
  places and the revision of each work record. The landed event has none of them.
- **A passing stack** proves its final tree for every member whose entire gate it covers.
  Each member still needs its own head review, sign-off and other evidence. A hold or a
  set-aside on any member prevents the stack landing.

### Gates ahead

Several asks have their gates at once (#4751, `src/past.rs`). A longer stack can land
before its shorter gates finish (#6734). The lander checks the members again and moves
main once to the proved tree, with a merge for each member in order. On confirmation it
stops the shorter gates and their automatic release tests.

- **The result of a gate on an earlier `main` counts** on the `main` of now if the earlier one
  is its ancestor, head, visit, unit and platform are the same, and each path that differs
  is known to be no input. The paths are those between the two `main`s, and those between
  the merges of the head with each. The merge with the earlier one is made again, and has to be the
  `tree` that the build states.
- **No input of a unit** are `design/`, `docs/` and `units/<other>/`, but not
  `units/checks/` and not a unit that `reads` in `src/past.rs` names for this one:
  `rules`, `release`, `deploy` and `seat-agy` for `install`, and `builder` for `tester`.
  `units/checks/unit-reads.tsv` has more rows, as it also counts the tests behind the feature
  `integration`, which no gate builds or runs (#5517). A new row there needs one in `reads` only
  if the gate's own build or tests read that unit. The rows of `install` and `tester` are kept to
  be on the safe side: only tests outside the gate read those units now.
  A gate of `units/checks` itself runs the changed checks over the whole tree, so each path is
  an input of it (#6035): it counts on a later `main` only if no path differs.
  Any other path, such as `kit/`, `contracts/`, the root's files, `.cargo/` or `ci/`,
  can be one, so the gate no longer counts.
  So can `units/builder/plans/<repo>/<unit>/`, the plan that the builder holds a first unit to.
- An earlier `main` that cannot be compared does not count either.
- `repository`, `kit`, `contracts` and `release` need a gate on the exact `main`.
- It is worked out at each look and at both checks of an attempt. Line 5 names the earlier
  `main`, and so do the `proofs` in `doc.lander.dispatch`.
- **One still under way** is waited for in the same way. `gates` in `doc.lander.dispatch` has
  the `main` of each (saved before its request leaves, or once a builder accepts a fresh
  wide gate), so a restart repeats none after `main` moved. Once that `main` no longer counts,
  the gate is asked for on the one of now, whatever the earlier one answers.
- **They land in queue order**, but for a [late one](#a-gate-on-top-of-those-ahead) and for an
  independent one (#4843). While an ask waits for its gate, a later one with every verdict lands
  if neither [depends on](#a-gate-on-top-of-those-ahead) the other. So `usage` passes
  `install`, and `rules` and `checks` do not. `repository`, `kit`, `contracts` and
  `release` pass nothing that waits, and nothing passes them.
- **That holds for each ask ahead that waits**: for its gate, for a place, for those that its
  gate is to stand on, or with its pass until it has landed, whatever stops its attempt. So a
  landing makes no gate ahead void, and nobody is passed over without end. One that may not pass
  waits, and line 1 names the first pull request that holds it up. A gate that is still to be asked for is asked for before
  anything lands past it.
- An ask that lacks other evidence, or whose gate cannot be planned or is not taken by the
  builder, holds up no other, wherever it is in the queue. One that is not taken has no place in
  `gates_ahead` and is asked for again after `retry_seconds` all the same. That holds too where
  one platform is not taken and no work runs on another. So more than the figure
  can be under way for a time once a builder is back. A gate runs once the builder has its
  record: a lost reply or a lower `gates_ahead` costs it no place.
  An ask that waits for one late platform keeps its order while work runs on another (#5795).
- **Which asks:** those that lack only their gate, in queue order. One with its pass takes no
  place.

### Wide landings

A landing whose gate is `kit` or `contracts` voids every other gate, and nothing passes one
whose gate is under way. Two live settings under `[lander.wide]` hold new wide gates to quiet
hours and bound how many run at once (#5659). They apply where `kit` or `contracts` is the
chosen gate (not in a `repository`-only repository, which has no separate units):

- `wide.at_once` (default `1`): how many wide asks may have a gate or land at once. With `0`,
  no new wide gate starts while any already begun may finish.
- `wide.hours` (default `"00:00-24:00"`): UTC hours `HH:MM-HH:MM` when new wide gates may
  begin. It may wrap midnight (for example `"21:00-03:00"`), and `end` may be `24:00`.
- An ask outside them waits without a gate and holds up nobody: it takes no place in
  `gates_ahead`, nothing is stacked on it, and later asks land past it. Line 5 is `missing`
  and says until when (the next opening time in UTC, the wide pull requests ahead of it, or
  that `wide.at_once` is `0`). Admission is rechecked against live settings and the clock right
  before saving and sending fresh wide gate requests.
- One whose gate has already begun on the current `main` (work running or a proof passed) may
  finish, retry untaken platforms, and land even after `wide.hours` ends or `wide.at_once`
  falls. `override merge` is unaffected.

### Shared trains (#6010)

Off by default. A repository with the sole gate target `repository` lands
its trains by v2 marks, one with units by v4 marks. Roll Forge's receiver
of that version, Tree on every builder, Rules, Coordinator and all Lander
recovery readers before enabling the writer. For units also list the
repository in Forge's `[receiver].unit_train_repositories`, in the same
drained change: Forge refuses the marks of the other kind.
Keep the newer readers through rollback. Before setting or reverting
`train_main`, follow [the Rules procedure](../rules/README.md#switch-the-train-review-base).

1. Set `[lander.figures] batch = 0`. Verify the settings health check.
   Drain earlier individual gates and their tests, retry work, pending
   sends, unsettled pushes and publication. Stop any hand train. Saved
   `gates` rows record history. On selection the lander waits for running
   builds and release tests, even after a change of main.
2. Set `train_repositories = ["demo"]` in `[lander]` for the served project
   and `trains = 4`, then `batch = 16` in `[lander.figures]`. Use the same
   settings for every holder. One train per selected repository owns a
   place through publication. The private hub document `doc.lander.trains`
   reserves places by revision before gate admission. Lease expiry frees
   none. The journal sets `train_place` before reserving and clears it
   after release. This fences a delayed admission on takeover, even
   when switching to `followed`. A damaged roster is
   [rebuilt](#a-saved-document-that-cannot-be-read) at the next admission
   or release. That can bring back a place given up at that very moment:
   the next admission that finds no place free drops each one whose
   journal reads and marks none. Individual repositories without a
   reservation skip it. Line 5
   reports a wait for capacity. Individual gates elsewhere are outside
   this count. Neither `gates_ahead` nor wide hours schedule trains.
3. For a graceful stop, set `trains = 0` and let admitted trains finish.
   For handoff, set `batch = 0`. The next look settles prior pushes,
   waits for issued work and releases the gate without starting another
   train push. Selected repositories keep unlanded asks queued even
   with a passing individual gate. Wait for no saved attempt in
   progress, no `train_gate` or running work and no place in the roster.
   Keep the pause through the hand merges and their Forge reports.
   Remove the project from the list before restoring `batch = 1` for
   individual gates. These figures apply across repositories.

Local quick checks and a train override accepting an external pass or
waiver remain separate work. Never substitute
individual `override merge` pushes for one verified train.

Before asking the receiver about queued heads, the lander checks each against
published `main`. If it cannot establish the base for one head, that ask
waits on line 1 while independent asks can proceed. Incomplete merge
history still holds the whole train. The lander states a separate refusal
for each confirmed conflict and forms the train from the remaining asks
in the same look. A pinned gate still gets
its decision before the waiting group. Where landing rules apply, queued
heads are checked for dependencies before that decision. A missing risk
record keeps descendants waiting until the ancestor's rules can be judged.
When the record returns, testing can start while review is pending if the
join rules allow it. An expired review wait still requires the review.
Visits to unqueued pull requests can wait. A skipped visit stays unknown until
a later look can ask about the open pull request.

Within one workspace the lander keeps the fetched history and merge tree
for an unchanged head and published base, and the staged commit for the
same first parent. It checks the live refs again. It asks the receiver again
before reading evidence for admission because the branch can leave and
return to the same head, or the task or closing issues can change without
a new commit. It reads current evidence and settings again for each decision.

The health check `landing_to_gate` shows each repository's last interval
in milliseconds from first observing a successful landing to sending the next
gate request. Settlement retries count toward the wait. The sample uses
the send time once the hub confirms dispatch, even if no builder replies.
A hub error leaves the wait open. The check also shows the current wait,
including time with an empty queue. A later landing starts a new interval. Samples start
over when the service restarts.

The dispatch journal records
the first parent, visit and overlapping PRs for each member in `train`.
Each look judges them again, then tries new asks in queue order.
Each member must lack only the gate on its proposed first parent. Line 9
shows that parent, the member's place and the tip. The status's `main` stays
at published main. A conflict waits beside the train and line 6 names the
first member whose merge conflicts. A restart rebuilds the same commits
from the same base and heads.

Above a predecessor, a stage can select `train_main` (#6020). With
`stacked`, only an exact receipt on published main qualifies. Otherwise
each stage keeps its own base check. A prefix wait appears on line 9
while line 2 reports the standalone review.

For a single repository target the gate keeps the tip under
`refs/landing/ahead/`. It checks that the comparison from published main
covers every path that a member's merge changes, then asks once per
platform. A path of the branch may be absent where its merge leaves it as
it was, because main or an earlier member holds the same edit. The gate
then asks for a full build, so that no step for that path is left out. A
member whose merge changes nothing at all waits. When a gate, or the one
compiled ahead behind it, goes without a ready member, line 5 says why, and
repeats it while that member waits. A restart forgets it until the next
formation. Members that need
different triggers (pull request or nightly) use separate gates. A change
to the root `recipe.toml` or `tests.toml` lands alone. The builder selects
steps and triggers from the tip. An edit can change which checks cover
the other members, and Forge requires a separate gate for each such edit,
even for two edits in a row.

When the first ready change needs that gate, the lander first tries to
form a train of other ready changes on published main. Saved predecessors,
stacked heads and shared paths keep dependent changes behind the edit.
The edit goes first when fewer than `figures.recipe_min_others` can pass
it or `figures.recipe_max_trains` trains have landed ahead of it. Line 5
shows both limits and the count. The dispatch journal counts each landing
once, including after a restart. The choice applies at formation, before
the gate is pinned.

Later arrivals wait in the next train. The journal saves each request before sending and the reply
separately. A second copy of the gate and job IDs (`train_sent`) protects
the tip ref during queue repair. A main move waits for the old builds and
release tests, including automatic retries. A build under one of its IDs
whose record names another asker is not its work and holds up nothing,
also where the builder's refusal was lost (#6588). A record that does
not say whose it is does hold it up. A withdrawal can stop the train's own
work. A fenced miss keeps the same group for revalidation.
Line 9 counts failed pushes of the current gate, including those without a
reason. Settlement saves the count in `train_refusals` across restarts.
Replacing the gate resets it. An attempt stopped before pushing or lost
on takeover adds nothing.

A failed gate waits for the end of its other jobs, then looks for [the change at
fault](#a-red-train). A conflict on main ends the ask. A conflict only with a predecessor
waits. A changed base, visit, membership or piece of evidence discards the search.

The integration-only preview can stop with the pass pinned.
Dispatch refreshes every
member's risk and records one decision under the lease. It judges each
member again and checks the revisions behind the shared build and tests.
For two or more members, one v2 mark binds the earliest bound per hub
subject and each member's Forge answer. A single push advances the mark
and moves main from the published base to the tip. One member uses v1.
With units it is a v4 mark, also for one member, and names the build and
the verdict of each unit and platform of the gate. Each member proves its
own targets by that shared gate.

In a repository with units the branch and first-parent changes must agree
on the target. The kit adds the inventory of that merge. Each active
member's status shows the ordered union. Later admissions keep their own
targets and wait for the next gate.

Each pair gets one full request at the tip against published main, sent,
saved and retried like those of `repository`. Read
the kit and contracts test plans on published main and other tests at
the tip. If the gate includes the root, both changes of every member
must select the same trigger as the comparison with published main.
Split before a mismatch or a root recipe edit. A root recipe edit
rides alone.

A pair passes by one build and one release verdict of the services
themselves, which answer a request that the saved gate sent, a retry
included. Every record behind them has to be a full gate of the same
final PR, published main, tip and tree. That includes the producers of
reused work, which have to state the same inputs. Ready work, a prefix's
gate and a replaced producer do not count, even with the same tree. A
unit has one build recipe on all its platforms, and no event or record
proves two pairs. Forge refuses the same at the push. Line 5 says why a
pass does not count.

#### Compiling ahead

Off unless the repository has its own table. First roll out Builder with
kept compilation, full gate admission and pack release, Tester with
recovery of admitted runs, and the Forge receiver that verifies kept
gate evidence. Then roll out Lander on every holder. Use the shared train
setup above, including the receiver setting for unit trains. Drain ordinary
gates before enabling this on a repository. For example, with `demo` in
`train_repositories`:

```toml
[lander.compile_ahead.demo]
at_once = 3
length = 8
keep_seconds = 21600
timeout_seconds = 3600
checks = false
```

Set `checks = true` for hgl-ai, where the ordinary builder runs the four
built-in checks. Leave it false elsewhere. The defaults are one concurrent
change, 16 members, six hours of retention, one hour for a missing builder
or unfinished compile, and no built-in checks. The table is live. The batch
limit still caps length. Lowering either limit leaves pinned work in place.
Zero concurrency holds new compiles. Retention is 1 to 86400 seconds and
applies to new requests. The normal `figures.ask_seconds`, `retry_seconds`
and `recheck_seconds` govern request deadlines, retries and service looks.

Each member compiles on the previous merge. Its place counts once across
all units and platforms. While the current train runs, the next one uses
its predicted tip as the comparison base. The journal keeps request ids,
pack generations and pending releases across restarts. An append keeps
the generation within a stack. Restacking releases the affected suffix
before admitting its replacement. Settlement releases the landed packs.
A matching predicted tip keeps the waiting builds. A changed base requires
fresh compiles.

Line 9 puts the admitted test and its build beside the position. The log
retains every pair even for wide gates. A merge conflict ends that ask.
A compile failure goes back only after the lower positions have compiled
and every contributing visit is checked again. That visit needs a new
Ready or an operator request. Capacity failures and missing builders
retry the affected pair within the red train budget. A missing failure
event gets the same timeout as a missing builder. A pending admission
needs a recorded end or a recovered run even after the deadline.
Invalid requests and repeated refusals appear on line 5 and in health.
The full gate
tests the kept tip and requires a release verdict for each target. An
admission remains valid after the reservation expires. Failed tests use
the existing red train search below. For rollback, drain with the train
procedure above before removing the table or reverting the readers.

##### A red train

One search for a repository with units (#6557) and one without (#6624), which is one unit that
each member touches. Which unit, step or file failed names nobody. The builder adds checks of
the whole checkout to each unit's gate, and a unit such as `checks` reads all others. So a
member goes back only when the stack that ends with it failed and the one right below it, on
the same `main`, passed. For the first member that is its own build.

- **The search** halves what is left. A probe builds the failed unit on the failed platform
  alone, and first at the tips of members that have it as a target. The builder refuses a
  unit that no change at the tip touches. At such a tip the probe is the whole gate of that
  stack.
- **One member goes back for each search**, with `build_failed`: the failed step, what the
  record of the build or test says of it, and the earlier changes, with which alone the same
  passes. If the fault takes two changes together, it is the later one.
- **Nothing lands from a probe.** What is left always gets a whole gate at its own tip.
- **Once for each Ready.** `doc.lander.aside.<repo>.<pr>.<visit digest>` follows from the
  decision in the dispatch document, which the lease fences. It is written before the refusal
  is stated, with the place in EVT, also where that ask is dropped before. A later one is
  never replaced by an earlier one. A new ask at that head is refused again with the same
  words, on any `main`, without a build. A Ready at that head after that place, of the author
  or of a topic of the same task, allows one more try. So does the operator's
  `hgl-ai coordinator override step REPO#N land`, but the coordinator still refuses that
  after a failed gate (#6651). The same event once more in EVT is no new one. A new push
  needs neither. `override merge` lands it past the gate.
- **Not run is no failure.** That pair alone is asked for again after
  `figures.retry_seconds`, at the same tip, and nobody goes back. Tests that a role asked for
  itself on the same build do not count. If the builder's record names a build as the gate's
  own, that counts, whatever the reply said.
- **In doubt the train stops.** A request that is itself at fault (`invalid-request`, or
  refused twice by the builder) is not repeated, and evidence that disagrees sends nobody
  back, also where another pair failed. Line 5 and the health check `landing` name it until a
  member is dropped.
- **`figures.red_builds`** bounds the extra builds on one `main`: probes, repeats from the
  first on, and the gate of what is left after a refusal. `train_red` in the dispatch document
  has the count, over restarts. What does not fit is not sent, not even in part: line 5 and
  the health check say what was spent and what the next step takes. A request that was saved
  is counted, and is sent, also beside others that do not fit. While work is under way nobody
  is called. A drop, a higher figure or a move of `main` goes on, and the gate after a drop is
  not extra. It is where a member only waits, as it conflicts with what a refusal left. With 0
  no member goes back, also not from a search under way: a person drops the one at fault. The
  figure is read again right before a refusal and a send.

The lander cannot ask whether `main` alone is red. If it is, the first member that touches
the red unit looks at fault, then the next. The figure ends that, and the health check says
to look at `main` and the builder first.

`preview_unit_plan` and `preview_unit_proof` show the plan and the event
places. They send no gate request and land no train. As whole looks they
can move the mark and the ahead fence, save the journal and publish
statuses, so run them against isolated peers only.

Recovery also reads accepted v4 rules trains, including a train of one
(#6506). Check the gate pairs and event places against the mark's bounds.
When renewing from Git, use each merge's own first-parent changes and
the platforms in the accepted gate. A wide proof alone announces no
change to a unit. A v4 member always carries the remaining suffix when
there are later members.

The v4 dispatch journal pins each member's targets, starting with the
changed unit. Keep the first occurrence of each unit and require identical
platforms on its later occurrences. Each job names its unit and platform.
On recovery compare the ordered proof rows and work revisions with the
mark, then check each deployment against the verified merge. Older trains
keep their original request IDs and repository-only job records.

A saved train uses the final PR as its active queue entry and pins the
earlier asks with their reviews.
Until publication finishes, the dispatch must match the pinned gate.
If either half is lost, queue renewal checks the whole mark in Git.
After a lost reply the lander checks the primary, fences late pushes and
compares the accepted mark and the entire merge chain with the decision.
An incomplete chain stays pending. Publication resumes in member order
with each merge's original event ID and the common tip as `resulting_main`.
For `set-aside` the outcome covers the push. After a miss only the named
entry leaves the queue. Before moving the fence, check any inherited
acceptance or prior confirmation. A landed drop keeps a private copy of
the decision beside its digest. Renewal checks it against the fence,
gate, merge chain and published events if the active record is lost.
Repeated confirmations must agree apart from receiver, fence and
override ID. Renewal uses the newest fence on the current receiver.
After another failover it can retain the previous confirmation with
all its asks, pending a new operator decision before publication.
If a member was published or the active train tip reached main without
a recorded miss, renewal waits for proof of the landing. The gate stays
pinned and `skip-merge` cannot publish a second landing.

Each nonfinal rules event carries `train_remaining` (#6065). It lists the
later members in order with the saved Forge PR event bound. Renewal uses
the original decision or a published suffix when available. From Git
alone the entry IDs are unknown. Omit them and verify tasks against Forge
history through that bound. Older decisions finish in their original
shape. Roll out Coordinator before enabling emission.

Before retiring a landed train, save the overlapping PR pairs and each
member's head, visit and merge in `doc.lander.overlaps.<repo>.<tip>` for
later review (#6020). Even with no shared paths, this immutable record
lets a replacement primary match a late Forge report at the common tip
to the member's own landing event.

After the last event, `doc.lander.published.<repo>.<tip>` states that every
member was published. It answers such a report once the event has expired.
If the lander stopped before that write, `queue-renew` repairs it from the
mark, the merge chain and all the members' events (#6540), also where the
lost attempt no longer shows whose ask was under way. That ask is not
taken as landed by this. A receipt that differs stops the renewal.

#### On and off for hgl-ai alone (#6506)

**Off is the default and stays so until the operator starts the trial.** Two lists switch
it. Each program reads its file again by itself: no restart, and no other repository
pauses. `figures.batch` (16) and `figures.trains` (4) keep their defaults. Both count for
all repositories, so do not use them as the switch of one.

Once, before the first time:

- The versions above are in place, and hgl-ai is served here (`followed` is not set).
- The Forge receiver has `landing_settings`, `[receiver.hub]` and
  `judge_repository = "hgl-ai"`. The last alone switches nothing on.

Each list has two places, and **each step below, on and off, changes both**: the live file
that the step names, and the input file of `install landing`. Its next run writes the live
ones from there, so a list left on in it comes back after the switch off. There the lander's
is in `[program.lander.settings]` (also in the file of `install stage`, if that installs the
lander), and Forge's, with `judge_repository`, in `[receiver.settings]`.

**On**, in this order. A repository listed already stays in the list.

1. `[lander]` in the host's settings file of every lander:

   ```toml
   train_repositories = ["hgl-ai"]
   ```

   The health check `settings` shows the list. Gates of single changes end first: line 5
   says `waiting for individual gates to finish`, and none of them starts a
   landing any more. Then one gate starts for the whole stack.
2. `[receiver]` in the settings file of Forge's receiver, before that gate ends:

   ```toml
   unit_train_repositories = ["hgl-ai"]
   judge_repository = "hgl-ai"
   ```

**Off**, at any time, also under a running gate:

1. Take `hgl-ai` out of the lander's list. With no other repository in it:

   ```toml
   train_repositories = []
   ```

   The same in `[program.lander.settings]`.

   The train does not land any more. Its builds and tests end by themselves, then it gives
   up its place, and every ask that is still open gets a gate of its own. A push under way
   is settled first.
2. Wait until `doc.lander.trains` does not name `hgl-ai`. Then take it out of Forge's list,
   and leave `judge_repository` as it is:

   ```toml
   unit_train_repositories = []
   ```

   The same in `[receiver.settings]`.

Between the two steps Forge refuses the pushes of the other kind. That loses no ask and no
gate: the lander tries again, and lands once the second list follows. It does not land
anything until then, so do not leave it at one step.

While it is on:

- [A red train](#a-red-train) sends its change back, and the rest goes on. Past
  `figures.red_builds` the train waits, and the health check `landing` names it. Then find
  the member, and take it out with `hgl-ai land override drop` and the values of
  `hgl-ai land pending`. The rest gets a new gate.
- A change of `kit` or `contracts` in the stack makes its gate the wide one. The label
  `hold` keeps such a change out.

### A gate on top of those ahead

With `figures.stack_ahead` above 0, a change that depends on asks ahead of it is gated on the
`main` that it is to land on (#4864, `src/stack.rs`). With 0, the default, each gate is on `main`
alone, and of two asks for one unit the landing of the first asks for the gate of the second
again. **Raise it only once each builder host has a `tree` with #4867**: an older one refuses
such a base, and the gate is not run.

- **One change depends on another** if the landing of that would void its gate, by the rule above
  (`voided_by` in `src/past.rs`, the one test of it).
- **The base** is the `main` of now with those under the ask merged in the order of landing: the
  ones that it depends on, and the ones that these do. Only an ask that has its pass or lacks
  its gate alone counts, and none whose request the builder does not take. The build, the `tests.toml`
  and the platforms are those of the merge with the base. All else is judged on `main`.
- **A gate is kept** while its base differs from the one of now in no input. So a pass counts once
  those under it have landed, also as other merges or with other units in between. If one
  leaves, only the gates on top of it are asked for again. A pass that counts on `main`
  already lets the ask land. While an ask before it [holds it up](#gates-ahead) it is gated on
  top meanwhile.
- **A pass on top** can land the stack together when every platform passed on the exact
  staged base rebuilt from current main and the same ordered requests. The gate must cover
  every member's unit and platforms. A pass carried from another base cannot do this.
  The receiver checks all members in one v2 attempt. If the stack cannot land together,
  the ordinary queue and gate rules still apply.
- **A failure waits until its base counts on `main`.** A failure can be the fault of one
  below: the ask waits, line 5 says so, and no later ask is stacked on it. It ends the ask once
  those below have landed. The same goes for "not run". A failure on `main` alone ends no ask
  while one before it holds it up: it is gated on top then.
- **A late ask goes on top.** If one that depends on it has an older gate that still counts, it
  lands after that one, whatever its place in the queue. After a restart the lander reads from Git what each ask
  changes before it orders them.
- **A conflict with one below** ends nothing. Line 5 names that one, and the ask waits without a place.
- **Past the figure** an ask waits without a place too, and line 5 says so. If the figure falls,
  what is under way goes on, and nothing more is asked for past it.
- **Not stacked** are `repository`, `kit`, `contracts` and `release`, and any ask above a change
  of `units/checks`, as the builder judges by the landed one. They
  are gated on `main` alone. Another ask can stand on a change of `repository`.
- **The forge keeps the base** as `refs/landing/ahead/<commit>`, which is no branch and never moves.
  It is pushed first, then saved in `gates`, then the request leaves. It is deleted once no gate names
  it. A deletion that fails is tried again at the next look. No request leaves before the forge
  has its base: one that the forge lost is pushed again first.
- **A fence** keeps an earlier holder of the lease from deleting a base: `refs/landing/ahead-fence`
  on the forge moves under each new lease before a base is used, and with each deletion in one
  atomic push. A drop takes a new lease too: requests on a base then wait for the next look. The mark cannot do this, as the receiver takes no other ref with it.
- **A limit:** `from_build` cannot replay a gate on such a base before the base is on `main`.

### The designer's read

A change of `contracts` needs it, and so does one that touches a path of `read_paths` in the
repository's row of the landing settings (#5145):

```toml
[github.gate.REPO]
read_paths = ["context/core.md", "context/roles/architect.md"]
```

- An entry is a prefix, compared as those of `signoff_paths` are, with each path that the staged
  merge changes. A rename counts by both names. An empty entry makes the file invalid.
- It holds in every repository that this lander lands, also where `repository` is the only row.
  It adds to `contracts` and takes nothing from it. In a [followed](#a-followed-repository)
  repository it has no effect.
- It is worked out at each check, from the settings read then. So a line that the owner adds
  while a gate runs holds for that landing too.
- **The order for the owner:** first install the coordinator, the roles and the lander that serve
  the key, then write the line, then restart the coordinator. Under an older coordinator nobody
  asks for the read, and the change waits. An older lander does not require it.

The rules are the coordinator's of #2693 (`src/contract_read.rs`). The
coordinator asks for it at this visit of the head: its newest `forward` decision with the
rule `contract-read` for the PR and head names the designer and the note. Until the read
holds, line 1 is `missing` and no gate is asked for. Each check asks all of this again:

- The decision is of this visit, and so is its `trigger`: no earlier than the newest push
  that the events show, also one to the same commit, and later than the place where the
  lander saw the receiver name another visit than before. The receiver names no push, so
  one that was told of before that place proves nothing. Of the first visit that the lander
  saw, the events alone decide. One that puts an older note on record does not count, and
  line 1 names both places. The coordinator does not ask again yet (#4305), so such a change
  waits until it sees another visit, or until the operator's `merge`.
- The designer is the only one that `doc.rules` names now.
- That designer's topic of the task sent `evt.roles.done` with the PR, the head, the
  decision's ID as `about.step` and the note's ID as `about.ask`. A helper's completion
  (`for`, `ask`) is none.
- It came between the start and the clean end of one turn, on one bridge, that took the
  note in and could not write (`can_write` false).
- That bridge is not revoked, or only through a place before the `trigger`.

A later `evt.roles.blocked` or a turn of the designer that could write undoes it.

A review takes the last stage only if it was asked for after that end. The turn that took
the receipt's request in names the note, and the coordinator's `review` decision for that
note has to be later than the end: it goes out before its note. Of a request made again
the note is first, so the request that it repeats has to be later. The operator's (`override`)
names that one. The controller's (`asked`) names the escalation that it answers, so there it is
the last request before it to the same reviewer. If no decision
shows the order, the review does not count. The copy of the events has `review` decisions
only from this version on. Where the settings waive the review, the read is needed all the
same. An attempt binds these event kinds too then.

**Do not add the rows `kit` and `contracts` yet.** The lander is ready for both. With a
row, an ask would end or wait for good until the rest is done:

- `kit`: the builder and the tester pack it (#2689, #2694). Until then the builder answers
  it as not run.
- `contracts`: the builder packs it (#2689), a role can complete the designer's read (#2692,
  with the bridge's part #2691), and the coordinator's note asks for the `about.ask` that
  the read needs here (#4544).

### A review that the settings waive

`review_receipt` of the landing settings says whether a tier needs a review (#3267). It is
read for the tier after every raise, and the architect bar always needs one. The
coordinator asks for reviews by the same value.

- Where it is false, no receipt is needed. Line 2 `holds` and its record names the tier.
  `evt.lander.landed` has no `review`.
- Still needed: no open finding, no contradictory receipts, an unbroken chain of turns, no
  freeze and the sign-off of a bar. The attempt still binds `doc.rules`, and rules that
  cannot be read stop the landing.
- An open finding needs a later clean review that the matched rule takes. Where no rule
  is matched, it is one of a family that did not write the change, of the current `main`
  or of one that is proved disjoint. If only the `main` it saw is too old, line 2 is
  `missing` until there is one of the current `main`.
- Where the tier is unknown, the review is required.
- The saved attempt names the waiver. A lander from before #3267 does not start on it.

### A step left out

For the unit `repository` alone (#3548, #3594). The gate is asked with `full: false`,
and the builder can leave out a step of either recipe file by its `paths`
(`selection: "unrelated"`) or its `on` (`trigger_skip`). Its record names what the
tests run, `test_plan`. The lander checks that the records agree. It does not plan again.

- The run has the rows of the plan, one for one, with the same words, and its `full` is
  false if a path left out a step. A name twice in a plan fails. Without a plan every
  test step passed. A build or run in which nothing ran counts only by a plan.
- A build step that ran can say why it was chosen (`matched`, `required`). One that ran on
  chosen paths only (`changed_paths`) never counts.
- If a path left out a step, `compared` is the staged main, in the statement and in the
  work behind it, and the change touches neither `recipe.toml` nor `tests.toml`.
- **A release cut** is a change to a path of `[release]` in the merge's `tests.toml`, by
  the lander's own comparison of the staged main with the merge. It needs a plan, and each
  step of `[release]` that the plan has, at least one, passed.
- If that table or comparison cannot be read, no pass counts and no gate is asked. Line 5
  has the reason.

### Risk

The labels, the task and the closing issues come from `doc.forge.risk` alone
(#2930). Events only add: a `risk-high` that one ever showed counts until the
document shows its removal by the owner of the pull request's repository.

- A moved issue counts under every name that the document gives it: for a
  `risk-high` once seen, for owner questions and for its events.
- Before each attempt the lander sends one `req.forge.refresh-risk` under
  its lease, with a new ID. It takes other requests and events while it waits, and a `drop`
  then ends the attempt before it begins. Both checks of the attempt need the document of that
  answer, at that revision, for this head and this stay at it. Its revision is
  the last thing read from the hub before the push. A retry or a restart
  before the push asks again. Recovery after a push does not.
- An event about the change that is delivered after the last read of the EVT
  tail stops the push too, though the document does not show it yet.
- No status says `ready` before both checks of the attempt hold. Until then
  line 1 is `missing`, with the reason if the forge gave none or refused.
- No document, one being refreshed, an old one, an unknown closing set or
  unknown labels leave line 1 `missing`, and the ask waits. So does an event
  after the document's `through` that makes the forge read again. A comment or
  a review on the pull request is one: its text can name a closing issue.
- An unknown history keeps the floor at tier 3. It holds up nothing else.
- A label in the document's own memory (`seen`) is not cleared, also not by
  the owner's removal, which can be older than the sighting. Where the memory
  is not whole, any label may have been seen: only a removal by the owner with
  at least the id `seen.from` clears one, and none does without that id.
- When `no-hold` is due, a matching PR label in `hold_labels` blocks landing regardless of case.
  line 7 `fails` and names the label. The ask waits, asks for no gate, and goes on
  once the label is off. Both checks of an attempt read the labels from this
  document and confirm its revision before the push. V5 checks the rules revision last. Each check also
  reads `hold_labels` as it is then, and a list that changed after the second
  check stops the push (#3389). `owner_question_labels`
  does not change this. Unknown labels leave line 7 `missing`. As in v2, the labels
  of the task do not count here.
- The task counts for `risk-high` and for owner questions, also where it moved to
  another repository. So would every other closing issue, but that one is refused
  (below). The task alone gives the `risk:` label and a named tier, and
  the class and risk for the review rules. The pull request is never its own
  task.
- Without a usable document the review is not judged: labels that were not
  read are not `unknown`, which a rule can accept. A finding is then shown and
  ends nothing.
- Between attempts the status shows the document as it stands. The lander
  asks for no refresh then: a document left old waits for the adaptor's next
  read.

`override drop` or `set-aside` needs a sender that `landing.overriders` names. Its answer waits
until the journal shows what was saved. Until then the kit asks again every 30 s, and
the lander takes other messages. The drop is kept for its pull request, task
and head (#3384). A request that the coordinator sent before it knew of the drop
can come days later, so its asks for that head are refused. An ask from the
owner or the operator admits the head again, and only for that ask. A push
that leaves the head and a later one that returns to it end this, as they start
another visit for the coordinator. A landing of the pull request ends it too. A drop of
another head does not (#3468). An ask whose refusal cannot be stated is dropped in the
same way, and that refusal is not tried again (#4306).

### Closing

The task is the only issue that a landing may close (#1380, #3446). Any other ends
the ask `blocked` with `retry` false, at line 1, before a gate is asked for.

- **Commits.** Each commit of `main..head` of the staged merge is read. A keyword that
  the forge acts on is refused if it is negated, reopens an issue or names another
  issue than the task. The line has the short SHA, the issue and the phrase.
  Reword the commit.
- **Title, description, comments.** The lander reads none of them. It refuses each
  issue in the risk document's `closing.references` that is not the task, compared
  by `to`. Edit or delete the text, then ask again once the forge was read again: the
  forge drops its record then (seen on Forgejo 15.0.12: an edit of the description or
  of a comment, and a delete of a comment or a review).
- The forge also acts on the URL of one of its issues and on `#099` in a commit, which
  v2 let through. The lander does not know the forge's public address, so a URL of
  any host counts.

### Hygiene

v2's `hygiene_files` and `hygiene_lines` with their defaults (`src/hygiene.rs`), on
what the staged merge changes on `main`: generated files by name, and added lines
with a path under a home directory or an agent's temporary directory. Line 1 `fails`
and names them, and the ask ends `blocked`. There is no setting, and v2's
`--hygiene-read` is not carried. `override merge` alone gets past it.

### Attempt

- **Places.** The attempt binds every event kind that the judge reads, the rules,
  each work document, the risk document and the set of owner threads. The hub is asked when each
  stream was made before the reads that count. `after` is a document's revision,
  the set's last sequence from that answer, or how far EVT was read.
- **Visit.** `doc.lander.visits.<repo>` keeps the visit, the receiver's last
  source move when supplied, and the EVT observation watermark. A review, sign-off
  or build of this head counts only if the hub stored it after the second of that
  move was over. An earlier saved visit boundary or a newer recognized Forge push
  can make the cutoff stricter. With an older receiver that omits the move time,
  the observation watermark still applies. EVT places are taken anew when EVT is
  remade. Lines 2, 3 and 5 name evidence that predates its cutoff. The operator's
  same-head review retry is tracked in hgl-ai#6856 (PR #6871).
- **No answer.** The receiver refuses a question about a PR that is not open onto `main`,
  that was pushed to `refs/for/`, or whose source branch or its history is gone. The record
  keeps that with the place that told of the head, and the log has what the push said. The
  lander asks again once Forge tells of the head again or of an edit that can have moved the
  base, or at each look while an ask names the PR. Only then does the health check `landing`
  name it. These refusals are known by the receiver's words. Any other failure, such as a
  lost connection or a branch that still moves, is asked about again after `retry_seconds`,
  and `landing` names it until then.
- **Issues.** The question names each issue of the risk document in the PR's own
  repository. If the refreshed document names one more,
  there is no attempt and the next look asks again.
- **Count.** The first attempts of each repository are kept by outcome: landed,
  refused by the hub (with the place), refused for another reason, or unknown. An
  unknown one was pushed and counts as a hub refusal, since a refusal under the receiver's
  locks may not reach the lander. The forge's log has its reason under the nonce. An
  attempt that did not land, and whose lander stopped or lost its lease, is `not known
  whether pushed`. It is one of those counted and no hub refusal. The
  health check `attempts` shows the count and warns above the share. Then ask
  the architect (#2410).

### Settings

`[lander]` in the host's settings file:

| Key | Default | |
| --- | --- | --- |
| `hub` | | URL and credential |
| `landing` | | path of the landing file, read again at each use |
| `full_name` | | `OWNER/{repo}`: the full name on the forge, which the risk evidence must match |
| `forge`, `mirror` | | URL with `{repo}`, refused with a password or an HTTP user in it; `credential`: a 0600 file with the Authorization value |
| `checks` | | absolute path of the installed `hgl-ai-checks`. Without it `kit` and `contracts` have no gate |
| `write_v5` | false | enable [flow landing marks](#recovering-flow-landings) for destinations with a land step |
| `write_scoped` | false | write [scoped landing marks](#scoped-landing-marks) for the other destinations |
| `hold_labels` | `["hold", "freeze"]` | labels that block a pull request when `no-hold` is required. Only with `write_v5` may the list be empty. An empty list cannot prove `no-hold` anywhere. Blank entries are invalid |
| `gate.stop_on_failure` | true | end sibling builds and tests when a gate build or test fails. Set to false for all results |
| `wide.at_once` | 1 | how many `kit/` and `contracts/` landings may have a gate or land [at once](#wide-landings). With 0 new ones wait |
| `wide.hours` | `"00:00-24:00"` | UTC hours `HH:MM-HH:MM` (may wrap midnight) when new `kit/` and `contracts/` gates [may begin](#wide-landings) |
| `figures.lease_seconds` | 120 | repository lease. A change takes a new lease at the next look |
| `figures.lease_refreshes` | 3 | looks within one lease, at least 2 |
| `figures.lease_retries` | 1 | new leases tried for one ask after a lost one |
| `figures.recheck_seconds` | 60 | longest wait before another look, within the share above |
| `figures.refusal_retry_seconds` | 3 | wait after a refused push, once fenced and settled |
| `figures.retry_seconds` | 30 | wait after other errors |
| `figures.ask_seconds` | 30 | wait for a gate request or cancellation reply |
| `figures.gates_ahead` | 6 | how many asks have a gate under way [at once](#gates-ahead), at least 1. With 1 only the first in line, and those that no builder took before. The builder's own limits say what runs |
| `train_repositories` | [] | opt-in for repository trains with the sole `repository` target and for unit trains with named gate targets, including a single named unit. Unit trains require the coordinated Forge receiver switch described under [shared trains](#shared-trains-6010) |
| `figures.batch` | 16 | maximum members in a new train. 0 pauses new shared trains of either kind and drains issued work and prior pushes. Individual gates under way can finish |
| `figures.trains` | 4 | concurrent shared gates across selected repositories. 0 holds fresh trains |
| `figures.recipe_min_others` | 4 | minimum other ready changes that can pass a root recipe edit. Set `recipe_wait.<repo>.min_others` for one repository |
| `figures.recipe_max_trains` | 2 | maximum trains that can land ahead of a root recipe edit. Set `recipe_wait.<repo>.max_trains` for one repository. 0 gives the edit its turn immediately |
| `figures.red_builds` | 24 | extra builds that [a red train](#a-red-train) may cost on one `main`. What does not fit is not sent, and the train waits for a person. 0 sends no change back |
| `figures.train_recheck_seconds` | 180 | wait after a train lands for its remaining members to qualify on the new main. 0 forms the next gate immediately |
| `figures.stack_ahead` | 0 | on how many changes ahead of it a gate [may stand](#a-gate-on-top-of-those-ahead). With 0 on none |
| `figures.risk_seconds` | 60 | wait for the forge to read the risk again, never past the lease |
| `figures.git_seconds` | 60 | limit of one Git command |
| `figures.override_wait_seconds` | 5 | how long an override that merges keeps the lander from other requests and events, below 300 |
| `figures.override_judge_seconds` | 60 | limit of one judgement of such an override. Each of its tries has its own |
| `figures.override_late_seconds` | 600 | how long its answer is kept in memory for the kit to ask again, at least 60. The time that the lander waits for other overrides does not count. An older one goes when another is kept |
| `figures.override_merge_tries` | 3 | judgement-and-push attempts one `override merge` makes, at least 1 |
| `figures.attempts_counted` | 20 | how many first attempts of a repository are counted. With their reasons they take at most half of the hub's limit for a document: this times (6 x `attempts_reason_chars` + 512) bytes |
| `figures.attempts_reason_chars` | 200 | characters kept of the forge's reason for refusing one of them |
| `figures.attempts_hub_percent` | 10 | more hub refusals than this share of them is a warning |
| `figures.overdue_seconds` | 1800 | age at which `pending` calls an ask overdue |
| `figures.override_request_seconds` | 300 | how long the command `override` waits for its answer |
| `figures.review_search_limit` | 100000 | stage assignments the review judge tries on one path, 1 to 10000000. Past it the review is `missing` and the line names the limit. A change counts from the next look. Keep it the same as `review_search_limit` in `[coordinator.tuning]`: a path that one judge proves within its limit can be missing in the other |
| `figures.review_value_bytes` | 128 | bytes of a seat, model or other value, or a list of them, in the judge's text, 16 to 16384 |
| `figures.review_reason_bytes` | 256 | bytes of one reason in the judge's text, 16 to 16384 |
| `figures.policy_id_bytes` | 80 | bytes of an id quoted from review rows that are refused, 16 to 16384 |
| `figures.policy_error_bytes` | 512 | bytes of the decoder's error for review rows it cannot read, 16 to 16384 |
| `figures.page_bytes` | 131072 | size of an evidence page (live or rebuilt) and of a `queue-renew` plan page, up to the hub's limit for a document |
| `figures.decision_recovery_tries` | 3 | attempts per writer decision upgrade, including the first, at least 1 |
| `figures.evidence_head_pages` | 16 | pages named inline in `doc.lander.evidence` before they move into the index, at least 1 |
| `figures.evidence_page_cache` | 32 | read evidence pages kept in memory |
| `figures.evidence_index_rows` | 256 | rows or child references per `doc.lander.evidence.index.<id>` document, 2 to 2048 |
| `figures.evidence_index_cache` | 64 | read evidence index documents kept in memory |
| `figures.evidence_missing_ranges` | 4096 | missing ranges kept when rebuilding `doc.lander.evidence` before merging the oldest, at least 1. With `evidence_head_pages` they fit in half a hub document |
| `figures.dispatch_compact_batch` | 32 | spent requests, fences and drops, of each, moved out of `doc.lander.dispatch.<repo>` on each save, at least 1 |
| `figures.renew_listed_bytes` | 262144 | bytes of dropped-part lines kept in a private `queue-renew` plan, at least 1 |
| `figures.renew_listed_line_chars` | 1024 | characters kept of one line in a private `queue-renew` plan before cutting, at least 256 |
| `figures.receiver_error_chars` | 100 | characters kept of a forge receiver error in a `queue-renew` diagnostic, at least 1 |

A change acts on the running service. A bad value keeps the last good one. The
health check `settings` shows the figures, wide settings and hold labels in force and the length of each held
lease. `hub` needs a restart. The commands `pending` and `override` read `figures` at each
run. They have no last good value: with a bad one they go by the defaults and say so.

The two `figures.review_*_bytes` and the two `figures.policy_*_bytes` bound only the text
shown. For refused review rows a `policy_*_bytes` figure cuts before `review_reason_bytes`.
A status line has at most 512 characters, whatever these allow.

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
[sets the last attempt aside](#an-attempt-that-holds-up-the-others): line 1 of a status has
its command. Use
`override skip-merge REPO#PR EVENT` with the values from the health check `landing`, which also
has the command of `override queue-renew REPO`. The kit
also supports `skip ID` and `unskip ID`. Each request takes `--reason TEXT` and optionally `--thread ID`. Alternatively supply the
whole body with `override --request FILE`. If the outcome is unknown, repeat
the same request with `--id ID` using the override ID in the diagnostic.
The service checks authority and applies the request.

## Sources

Source at `d58c72843033e429dcbab7c916090f981c475408` includes #2592 and #2630.

- `crates/gh/src/land/queue.rs` supplies the fold, order and age of pending asks.
  The private dispatch document holds REQ order, the task binding, any
  active drop and the saved attempt under one kit lease (#2480). Only
  fenced writes advance that state. Each accepted ID is kept across
  settlement, with a digest of its fixed envelope and body. A retry after acknowledgment can
  have a new REQ place and still cannot renew or recreate the ask.
  Each save publishes the sorted queue without private state. A new
  holder replaces the public revision before serving, fencing delayed
  writes. Restart and request replay repair interrupted publication.
- `crates/hgl-ai/src/cmd/land.rs` supplies the pending command. It reads
  the public documents, uses one clock reading for age and sorts by intake
  time, repository and PR. The JetStream test plays a coordinator request,
  redelivers it across lease takeover, and runs the command as the operator
  before and after withdrawal. The test injects intake time pending #2915.
- `crates/proto/src/review_{facts,policy,judge}.rs` supply the judgement and dated
  fixtures. Check the rules document against its retained hub revision.
  Check repository freezes from that same revision on each gate pass.
  An optional end releases the freeze when the hub clock reaches it.
  A later freeze leaves recovery of an already pushed merge intact.
  The TOML policy reader runs in tests only.
- `build.rs` and `schema.rs` copy the rules unit's contract reader. The binary
  includes schemas from this tree and resolves their references without a checkout.
- The masking rule, the escape and the cut of one line are the kit's `redact` module, imported in `lib.rs`.
- `crates/forge/src/forge/{git,forgejo/land}.rs` supply the isolated Git workspace,
  merge and mirror staging. The mark takes the epoch pattern from
  `crates/release/src/release_back/git.rs`. Recovery fences before reading primary.
- `crates/gh/src/gate/policy/neon.rs` supplies per-original receipt facts.
  Read task labels as in `units/coordinator/src/class.rs`. Git must prove
  writer roots and review delta bases are on the staged main's history.
  Each completed write-capable turn contributes its seat and any model
  family even when the head stays put (#2658). A deputy's turn is no evidence,
  and a chain that names the deputy as a writer is refused (#3957). Match starts with unique
  ends and verify named predecessors separately from the Git chain.
  An applied coordinator override for this task, PR and head can set aside
  one detached writer line by its exact tip. Its seats and families still
  count. A carried root on that line cannot prove the reviewed line's root.
  On upgrade the lander scans retained EVT once through its saved cursor
  for decisions that older versions acknowledged without saving. It keeps
  their original places and leaves recorded gaps unchanged. If EVT is
  unavailable, earlier pushes can still settle. A fresh landing retries
  the scan before judging the change.
  Carried authors count even after their base reaches main. Exclude writers' own
  signoffs before reading delta bases. The lander has no family rule of its
  own: a stage of the review policy refuses a writer-family review unless it
  sets `writer_family_counts` (#3470). Such a review
  causes a Git read only where a stage of the matched rule could use it, or,
  at an open finding, lacks only the current `main` (#3512). Only a review that can count answers a finding: never
  one of a seat that wrote the change, and any other only if a stage of the
  matched rule takes it by every condition that names no other stage (#3526).
  One of a writer's family must also have the stage's role (#3508), as in
  `units/coordinator/src/proof.rs`. Where only its `main` is too old, the ask
  waits for a new review and is not refused, and the status shows the receipt
  as missing. The coordinator does not request that review yet: it tells the
  controller, who has to get one (#3551). A review missing at a stage that refuses
  such a receipt carries the writer list for `evt.lander.status.v1` in
  `review.wrote`.
  A checkout answer keeps its first EVT place across new event IDs.
  For sign-offs and unverified findings with no trusted checkout, an exact
  copy of the fixed envelope (apart from its ID) and body keeps the first
  place too. Revocation excludes that original before Git checks. A missing
  stage or sign-off reports the excluded sender and place.
  Before dispatching train work, publish `under_way` for every member of the
  pinned gate in `doc.lander.queue.v1`. Waiting entries outside the gate stay
  free to follow main. Admission and release advance each affected entry's
  revision so an earlier drop cannot match. The private queue still records
  one push owner.
  An idle merge of main has a projected Ready and no author turn (#6816).
  For each such gap, check both parents, reachability of the second on
  published main and equality with Git's clean merge tree. Keep the original
  writers. A review can follow successive pushes only where the stage accepts
  `merge`. Check every step for disjoint changes and compare the complete PR
  diff by path, mode and object ID. Match the receiver's saved visits to
  the observed heads, including labels and thread counts, and apply both
  visit cutoffs to clean receipts. Keep at most 32 consecutive visits per
  pull request, shortening those histories to fit the shared document.
  A missing source visit rules out carry. A delayed finding on any earlier
  head still requires a later eligible answer, even when an intermediate
  head supplies the clean review. A proven carried review or an exact
  review on the current head can answer that earlier finding. A finding
  on the current head requires an exact review there.
  Each stage applies its own `after_findings`
  rule. Apply the designer's read cutoff before deciding whether exact
  reviews suffice. Prove each reviewed main against that head.
  A changed or unproved diff needs a new review. No
  signoff, delta review or gate pass follows the receipt to the new head.
  For a review of this head against an earlier main, prove disjointness
  separately for every distinct reviewed main. As in v2, the repository's
  `global_paths` extend `.github/`, `Cargo.toml` and `Cargo.lock`.
  The landing file has no separate fleet override. The staged tree still
  needs a gate pass that counts on current main ([above](#gates-ahead)).
  Conflicting answers block dispatch. Findings on the target from an
  unrevoked bridge still set the cutoff when a review cannot earn credit.
  An open finding stops the landing under every policy, also where a stage
  without `after_findings` takes an earlier clean receipt (#3388). Only a later
  clean receipt that the matched rule takes answers it.
  The hub authenticates the bridge. Match the envelope role and seat parts,
  never an inferred worker name or a key from a message. No v2 key can
  establish `Proof::Key`. The bridge owns the checkout stamp.
- `crates/gh/src/tier.rs` supplies label precedence and prefix matching. Pair
  the task-bound comparison with a non-draft read for the same visit to the
  head. A later opening with no comparison replaces none (#3377).
  An edit that states `base_changed` as false keeps it, and needs a new read (#3738).
  A return requires a newer push (#2791). Only original reviews,
  signoffs, builds and verdicts after that push count. A new gate can
  restate verified work with its own build and run IDs. Check the union of paths
  from merge base to head and from current main to the verified staged tree.
  Both names of a rename count for scope, tier and signoff. The scope is the unit
  that the gate was chosen for: no assignment names paths, and Forge checks at each
  Ready what the task's labels allow. Matching
  follows `units/forge/src/adaptor/ready.rs`. Reopen the landing file on every
  check. The owner supplies
  `tier3_paths` explicitly, including an empty list. No small-fix discount.
  The Git mark fences delayed pushes across repository lease changes.
- `crates/gh/src/land/service/record.rs` and `crates/gh/src/landing.rs` supply
  record validation, revision checks and the outstanding push obligation.
  Dispatch checks the same evidence before and after the fenced save.
  After object transfer, recheck owner thread revisions and keys, retained
  rules, every work revision and the landing file. Then refresh the lease,
  read the EVT tail, and read every one of those revisions once more.
  A replacement or freeze written before the last EVT read, or while it
  runs, stops the push even without its event. The receiver refuses what is
  written later. The freeze time, the landing file and then the lease
  deadline are checked, with no further await, before submission.
  Recovery first requires the saved primary identity. A new attempt does so only
  while the last one is not over (#4297).
  Recovery publishes the original review and task (#2607) with v2's
  merge event ID before settling the queue. A conflicting event blocks
  settlement.
- The matrix of the kit's gate is `ci/v3-gate.sh`'s: the kit, then each unit. The path
  rules follow `units/checks/src/change.rs`, and the targets
  `units/builder/src/lane/reviewed.rs`.
- `crates/gh/src/builds.rs` supplies the gate target and dispatch pass.
  Pair each statement with its original using the work and artifact checks
  from `units/deploy/src/proof.rs`. Read both build event versions.
- For v2's `blocking_threads` check in `crates/gh/src/gate.rs`, Forge
  publishes the count on reviews and thread snapshots. Dispatch requires
  the latest original at this PR and head to report zero. A PR read's
  unresolved total cannot establish that the blocking count is zero.
- The architect bar requires an eligible signoff at this head in addition
  to the clean review. A later `evt.roles.blocked` of an architect that names this head
  withdraws every earlier one, whichever seat of the role sent either (#6080). Line 3 then
  `fails` and names the objection, and the ask waits for a new signoff. It counts from a
  revoked bridge too. The withdrawn signer's family stays excluded where a stage excludes
  `signers`. The attempt binds that kind under this bar. As in
  `crates/gh/src/gate/owner_questions.rs`, check current labels and read
  `doc.owner.thread.*` on each dispatch check. The label default is `needs-owner`.
  An empty replacement leaves the thread check in force.

## Not carried

From v2's closing keywords (`crates/forge/src/forge/closing.rs`), by the
architect's ruling on #3446:

- `Closes-task:`. The task is the only issue that a landing may close.
- v2 only counted the risk of an issue that a comment closes. It is refused now.
- In the title, the description and the comments a reopen keyword, or a negated one
  about the task itself, is not seen: the risk document does not state them.
- The warnings about a reference that the forge does not act on (#1787).

## Integration tests

`tests/integration/service.rs` runs the service against a played coordinator,
builder, tester, bridge and a bare Git forge: one landing on JetStream, the
rest on the memory hub. `receiver.sh`, a hook of the bare forge, plays the
receiver: it answers questions and checks the identity, base, head, visit and facts
of each attempt. It does not read the hub, so the tests check the bound places
against the hub themselves. The lander is stopped at each write of a landing in
turn: the dispatch journal, the public queue, the status, the landed event
and the gate request. Each write of a refusal fails in turn. Interrupted
evidence writes are unit tests of `history.rs`. `loss.rs` has the changes that land
past a loss and those that wait.

`merge.rs` has the operator's `merge`: an ask that waits for good and lands by the command
of its status, the refusals, a stop at each write, and an attempt of an override that is set
aside. The played receiver takes it without evidence, as the forge's does by its own tests
(`units/forge/tests/integration/receiver.rs`). The two together are the matter of
`integration/landing`: a unit's tests have no other unit.

`renew.rs` gives the played receiver another identity after a landing, and while an attempt
is not over. There and where the mark is lost the operator sets the attempt aside, and
the next ask lands.

`follow.rs` has a followed repository: a merge recorded once, over a restart and each write
that fails, and asks, overrides and a line set in the middle of an attempt that move nothing.
`byhand.rs` has merges by hand on a served one, a stack among them, and the lander's own
landing beside them, with others that Forge names the same merge for. `skip.rs` has a merge
that cannot be recorded, on either: the way past it, its refusals and an EVT made again.
`unread.rs` has each saved document that the lander rebuilds, from the unreadable value to the
work going on. `queue_renew.rs` has the dispatch document, which the operator renews: a bad ask,
a lost attempt that landed or did not, a pending drop, a wrong shape, a lease, a lost attempt
of an override, a failure of each write, and another lander after each step.

`tests/integration/matrix.rs` does so for the kit and the contracts, with three units on two
systems. `checks.sh` plays `hgl-ai-checks`. One result is withheld, one is of another
recipe, main moves, an inventory does not fit, the designer's read is late, and a head has
merged a newer main than the forge first shows, by whoever moved it. `tests/integration/wide.rs`
covers `wide.hours` (including midnight wrap), `wide.at_once` (including `0` and a running wide
gate behind a late ask), finishing a begun gate past the hours, waiting without holding up
other asks, live changes and bad values in the `settings` health check.

`read_paths.rs` has the same read for the owner's `read_paths` in a repository whose only row is
`repository`: with it and without it, a rename, a waived review, the architect's bar, and a line
that is added after the gate.

`ahead/train/` has the shared trains. For a repository with units `units.rs` has the plan, the
v4 mark, a failed unit with its member dropped, and a restart after the save of the jobs (`train_sent`)
and after that of the decision (`attempt`). `trial.rs` has the
service loop from the switch on to the switch off (#6506): a stack that grows under its gate,
a `main` moved by hand, a new head, a closed change, and the lists of lander and Forge a step
apart. `receiver.sh` plays Forge's list, not its proof of the units: the tests of
that are in `units/forge/src/receiver/train/`, and no test has the two together.

`ahead.rs` has three asks whose gates overlap, a `main` that moves under a gate, also under
one that then fails, a restart between the gates, the order of the landings, which
units pass one that waits and which do not, a gate that no builder takes, two asks for one unit and the figure `gates_ahead`. `ahead/stack.rs` has the gates
on top of others: over a restart, a failure, a conflict, one that leaves, one that is late, a
landing past them, a change of the checks below and on top, the figure `stack_ahead`, a base that the forge
lost or does not let go, a fence that another holder moved, and a drop in the middle of a look.

The integration tier runs isolated NATS servers and bare Git repositories.
Played peers publish the request, gate events, work documents and rules.
After a push, the test moves the source branch, replaces the lease holder
and Git workspace twice, changes the policy and checks for one landed
event with the saved judgement.
A second case publishes a late risk change after the fenced save and checks
that neither Git ref moves. The fixture checkpoints ten events with their
original places under a private lander lease before deleting them from EVT.
After takeover, a gap or stale prefix blocks retry. Reloading the checkpoint
keeps the higher tier in force even though the surviving snapshot omits it.
Another case opens an owner question after the fenced save and checks
both refs before the next holder reconciles the missed push.

## Limits before live use

- The forge must run the receiver with `landing-attempt.v1` (#3358) and with
  hub reads of every bound stream (`contracts/receiver/hub.toml`).
- Each refresh writes the risk document again, also when nothing changed. One
  between the last read and the push gives a hub refusal, which counts. The count
  keeps the refused subject.
- The receiver does not cover the labels of a task that moved to another
  repository. Only its events and the risk document do.
- The receiver refuses a question that names an issue which is gone. If the risk
  document still names it, the ask waits with that reason until the forge reads
  the risk again: after an event, at a reconciliation or for another asker.
- A change on the forge that is neither published to the hub nor among the
  receiver's facts, and that came before the question, is not seen.
- The visit cutoff compares the forge's reflog clock with the hub's storage clock.
  Clock skew shifts the boundary by that difference. If an old evidence page omitted the
  storage time and the event has expired from EVT, that event earns no credit on a
  timed visit. An older receiver still requires fresh evidence after observation.
- A push that failed before a restart is counted as not known whether pushed, though its
  reason may have been shown. A lander from before #4511 does not read a journal with such
  an attempt in its count.
- The hub keeps the documents of each spent ask, drop, pull request and dropped head,
  every evidence page and the index. Their number grows, but no document does. An
  interrupted write can leave parts of the index that nothing names.
- A forge v1 review with `owner = true` identifies the reviewer. It cannot
  show whether the approval was dismissed, superseded or deleted. Until
  #2960 and the forge publisher (#2392) supply the current decision on this
  PR and head, refuse `bar = "owner"` and the exception for a new omission
  even when the builder reports `no-builder`.
- Dispatch tests use one unit and explicit verdicts.
  All platform omissions are refused pending checks of protected settings,
  recipes on main and the staged merge, the release list and builder capability.
  The builder's own statement supplies the build recipe revision. The
  test recipe revision is the digest of the staged merge's `tests.toml`.
- The kit and the contracts were proved against played peers only (#2695).
- No contract gives the platforms on which a release carries each unit, so a release adds
  none. A platform that a `unit.toml` names, and neither its row nor the repository's
  `verdicts`, is not reported: `linux-arm64` has no builder.
- For a first unit the lander does not read the reviewed plan. The builder holds the
  change to it.
- Once `units/release/release.toml` has a `[[release.platform]]` row with units, neither
  `units/release/` nor the kit has a gate: packed inputs are not planned yet (#4358).
- v2 refuses the ordinary landing of a pull request that the owner's account wrote
  (`holds_status`). `evt.forge.pr.v1` and `doc.forge.risk.v1` name no author, so the
  lander lands it like any other. #2410 asks for v2's prerequisites.
- The staged ref of a change that was refused or closed stays on the second host. So
  does that of a landed one if its delete fails or the lander stops before it.
- Revocations come from `landing.revoked`. A revoked signoff's effect on a
  landing already judged is #2972.
- Not done: `land check`.
- The coordinator does not read the record of `set-aside` yet, so roll #4324 before this
  version. Before that, [ask again by hand](#an-attempt-that-holds-up-the-others).
- A merge by another lander or by hand whose event is gone from EVT before the lander read it
  is not recorded. The log names the places.
- Paths outside configured prefixes currently contribute tier 2 (#2924).
  Recorded origins, new sensitive files and `tier3_new_exceptions` still need
  the rest of v2's path checks (#2929). A tier 2 waiver can be wrong for those files.
- A question names its issue by a short or a qualified name. One with the same
  repository name and number blocks even if the owner differs.
- The refresh proves what the forge showed when the adaptor read it. A change
  after that read is missed where its webhook is late or never comes (#2962).
- The coordinator reads label events until #2409. For a task labelled before
  the hub existed, its view of the class and the lander's can differ.
- An issue's events carry no owner. A `risk-high` event of another owner's
  repository with the same name and number counts too, which can only raise
  the tier. The document's subjects stay apart by full name.
- EVT retains 14 days and the judge needs it from place 1. There is no
  starting place to set: nothing can show what an unread place held.
  1. Start the lander within 14 days of the hub's first event.
  2. Before the first landing, its `evidence` health check must be ok: read
     through the newest place, with none missing.
  3. If place 1 is gone by then, nothing lands. Ask the architect. Do not
     set a place by hand.

  A range lost later stops only the changes that it can be about ([above](#a-loss)).
  An evidence head that is unreadable or gone is [made anew](#a-saved-document-that-cannot-be-read).
  Where the saved time of the bridge's stream is lost with it, or facts are lost or given up and
  EVT no longer has the places from before that time was saved, nothing lands past the loss but by
  `merge`.
- The forge adaptor writes the risk document (`units/forge`). Where it does not run, or has
  not read a pull request yet, that ask waits at line 1.
