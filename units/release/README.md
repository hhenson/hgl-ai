# Release

Pieces R1 (hgl-ai#4348), R4 (hgl-ai#4351), R2 (hgl-ai#4349), R3 (hgl-ai#4350), R5
(hgl-ai#4352), R6 (hgl-ai#4353), R7 (hgl-ai#4354), R8 (hgl-ai#4355), R9 (hgl-ai#4356), R10 (hgl-ai#4357) and R12
(hgl-ai#4359) of the
design on hgl-ai#4341: the release list, `status`, `plan`, `prepare`, which takes a release through its
proofs, reviews, blockers, rehearsal, recheck, and where needed the question to the owner, the
request for a review (hgl-ai#4639), the client of GitHub, the sync, the intake of what the public
opens there, the ways past a stop (hgl-ai#4783, hgl-ai#4985, hgl-ai#5029), the tag, the
release page and the wait for the workflows, and then the check of what came out, the tap, the tag
on the forge and `evt.release.published`. What it writes is its own documents, issues, its events,
`main` by the sync, on the forge the tag of a release that is out, and on GitHub the branch of a
rehearsal, the tag and the release page of a release that was let out, its workflows, which it
starts or has run their failed jobs again, and the merge of the tap's pull request.

- Provides `file.release.release.v1` (the list, `release.toml`), `doc.release.run.v1`, the
  kit's `health` with the checks `list`, `landing` (the revoked bridges), `prepare`, `public`,
  `sync` and `intake` (the settings in force), `start-REPO` (why no run could be started),
  `run-REPO` (an open run that `serves` does not name, or one there that cannot be read; or that
  the hub holds up the looks at the repository, with since when and why, until one went well),
  `sync-REPO` (how its sync stands) and `intake-REPO` (how its intake stands),
  `evt.release.stopped.v1` (hgl-ai#4564), `evt.release.question.v1` (hgl-ai#4354),
  `evt.release.published.v1` (hgl-ai#4356), and
  `override` v4 with `base`, `review-renew`, `publish`, `settle`, `skip` and `unskip`.
- Consumes `evt.scheduler.tick.v1` (the schedules `release-prepare` and `github-sync`),
  `evt.lander.landed.v1`, `evt.release.published.v1`, `evt.roles.receipt.v2`,
  `evt.coordinator.decision.v2` (a review that it asked for, and the end of a task),
  `evt.forge.issue.v1`, `evt.owner.answer.v1`, `evt.builder.built.v1` and `v2`,
  `evt.builder.not_run.v1`, `evt.tester.verdict.v1`, `evt.tester.not_run.v1`; reads
  `doc.builder.build.v2` and `doc.tester.run.v1` and `v2`; asks `req.forge.write.v2`,
  `req.forge.read.v1`, `req.builder.run.v2` and `req.coordinator.review.v1`; reads
  `landing.revoked` of `file.lander.landing.v1`.
- Commands: `hgl-ai release serve`, `status [REPO]`, `intake [REPO]`, `plan REPO`,
  `prepare REPO [VERSION]`, `sync REPO`, `again REPO`, `withdraw REPO`,
  `abandon REPO VERSION`, `override`, `github-proof SCRATCH_REPO`, and for the workflow on GitHub
  `hosted plan|verify|publish|formula|package|tap` ([docs/hosted.md](docs/hosted.md)).

**Requests.** The unit serves `req.release.run.v1` and `override.release.v4`. The contract
player has no run and no forge for the request examples, so these stay outside `provides`.
`skip` and `unskip` are read by `override.release.v2` and `v3` too, and `base` by `v3`: one that
an earlier version left half done is finished under its own number.

## The list

`release.toml` says what is released, what is only synced, and nothing else. A repository
that is not in it is never pushed. It is part of the program: a change to it lands, and is
installed, as any other change to the unit.

The version of hgl-ai is `package.version` in `units/cli/Cargo.toml`. The entry for
`hgl-ai-cli` in `units/cli/Cargo.lock` must give the same version.

The reader takes a list that matches the contract and refuses one that contradicts itself:
a repository that stands in it twice; a need that the list does not release or sync to
GitHub; releases that follow each other in a ring; a version from the tag with version
files, a note file or another cut than `main`; a rehearsal without a workflow; and what
v2's reader refuses. A key that it does not know is refused too: it would be a mistake.

`install release` gives the unit's user its rights on the forge by the reviewed list file, and
names its copy in `[release] list`. The service compares that file with the list it has built
in, comments left out, at each `health`: the check `list` fails if they differ or the file
cannot be read, and warns if none is named. Program and list have to be of one commit.

A repository that is new to `release` has no earlier release, so no range of landings: at its
first release the step `reviews` holds and nothing of its history is looked at. Whoever adds
the row answers for that history.

There are no `platform` and `package` rows. GitHub's workflows build what is published until
v3 has replaced v2 (hgl-ai#4358), and the builder packs each unit that a row names into this
unit's artifact.

## `prepare`

A run starts by the operator's `prepare`, by the tick once `every_days` have passed since the
last release, or after the release that the list names (`after`), by its event or by the next
tick. After the owner's "not now" or a `withdraw` the days count from the end of that run, and
the same release is not followed again; the operator does not wait for either. A repository
has one run at a time.

| Step | What is done |
| --- | --- |
| New | The landings after the last tag on GitHub, by first parent. A tag on a commit that only GitHub has, as v2 made them, stands for the landing with its tree: the one that is a parent of that commit, or the only one. If none has it, or several do, no run starts until the operator says which it is (`override base`, below). Nothing new: no run |
| Version | The next number after every tag there and on the forge, every abandoned one, and the one on `main`. One that is on `main` and not released is the one to release |
| Cut, `next = "tag"` | `main` as it is |
| Cut, `version-landing` | The first landing at which each version file has the number and the note is there |
| Cut, `before-version-landing` | The commit before the landing that raises the number |
| Not landed | One issue, by the key `version:REPO:START`; the run goes on once it has landed, with the number that landed |
| Needs | What the files of `needs` name at the cut, and each submodule of a repository in the list. A release is there once the forge has its tag, which it gets last; a commit, once GitHub's `main` has it |

A headline is the landing's subject. v3's lander writes only the number of the pull request
there, so its title is read from the forge.

The document is written before and after each act, by its revision, and every start of the
service goes on from it. A read that fails is tried again every `retry_every` for `retry_for`;
then the run stops with `hgl-ai release again REPO`. What trying again does not mend, such as a
cut that names no release, stops it at once with `hgl-ai release withdraw REPO`.

A look at a run can take long: a fetch, the answer of another unit, a published file. A command on
the repository, an override, the owner's answer to its question and a start do not wait for that
(hgl-ai#7910). The look is given up where it is, as by a stop of the service, and is made anew once
they are done. What is for another repository leaves it alone. An event of an issue gives up no
look and waits for none (`doc.release.heard.REPO`, below).

Starting a run and `override base` also read the forge and GitHub (a fetch, GitHub's tags, PR
titles), and do those reads beside the messages rather than inside the message handler
(hgl-ai#7950). So `health` and other commands or events do not wait for them, and a fetch holds no
turn on the repository:

- **`evt.scheduler.tick` (`release-prepare`) and `evt.release.published`** write their start wishes
  to `doc.release.want.REPO` (including the publishing repository for `after` wishes) and return;
  the start drive runs each repository independently beside the messages, retries failed reads
  every `retry_every` until the event's limit, keeps any start or wish-read failure in `health`
  (`start-REPO`), and finishes any wish still within its limit after a restart.
- **`prepare` (`req.release.run`)** still replies `accepted` only once `doc.release.run.REPO` has
  the run, or `refused` with the reason, and requires a reply address. Fast checks (release list,
  `serves`, an open or unreadable run, or a run already started under the same request id) reply at
  once; when forge or GitHub reads are needed, the reads run beside the messages while the kit
  redelivers the request on its retry interval (`30s` by default, so `--wait` must allow at least
  one retry interval; the default is `15m`). The outcome is persisted in `doc.release.started.ID`
  before `doc.release.run.REPO` is written or replaced, so redeliveries and restarts repeat the
  same answer even if another run has taken over since.
- **`override base`** checks `doc.release.base.REPO`, the release list, request order and any open
  run at once; when forge or GitHub reads are needed, they run beside the messages while
  `way_or_later` defers the override on the kit's retry interval (`30s` by default, so `--wait`
  must allow at least one retry interval; the default is `15m`) until the outcome is recorded. Both
  `prepare` and `override base` serialize their final hub writes under the repository's turn and
  revalidate `doc.release.run.REPO` and `doc.release.base.REPO` after external reads.

One thing still waits for a look at its own repository, and so does what comes after it: **a command
from the push of the tag to the forge on,** or from where a look finds it there, to the end of that
look. The tag says that the release is out, so no command ends the run before that is written down.
The wait has the push itself, also one that hangs or is refused, the reads after it, and where the
tag was there already the files and the tap once more: each up to its own limit (`fetch_wait`,
`file_wait`).

### Past a stop

| Command | On | What it does |
| --- | --- | --- |
| `again REPO` | A run that has stopped | It goes on at that step, with a new limit |
| `withdraw REPO` | An open run that cannot have its tag yet | The run is over. The next `prepare` begins anew, at a new cut. The issues that it filed stay open |
| `abandon REPO VERSION` | An open run for that version | The run is over, and no run takes the number again. No tag is moved |

- **Each names the run** that was there when the command was given and its version, and is
  refused where the run or its version is another by then. Without a run nothing is asked for.
  A run whose id cannot be read is named `unread-REVISION`, by its document, and so is one whose
  id begins with `unread-`: such a name is never an id. A request that names none is refused
  there.
- **A request that comes twice acts once,** also with others between: what it is for is in
  `doc.release.acted.ID` before it acts, and then what came of it, a refusal too, at the latest
  before another run begins. That stays, as the kit's own claim of each request does.
- **A release that is out is never abandoned** (hgl-ai#7955): before acting, and on restart, the
  unit checks the hub by the saved `evt.release.published` event id and records the run as
  `published` if it was delivered. `abandon` is also refused once `forge-tag` is done, or on a
  publishing run when refreshing the forge finds the tag at the cut (a tag at another commit still
  allows `abandon`).
- **A run that cannot be read** starts nothing and goes nowhere. The operator is told, also
  where `serves` does not name the repository, and `withdraw` ends it, or `abandon` where its
  tag may be there. Each part that the contract takes is kept, and each abandoned number that
  can be read, whatever else its row or the run lost.
- **What a run waits for that cannot be read** stops the run with `withdraw`; where every check
  held, it is a stop of its own, `waits`. The next run takes that document away when it starts.
- **A need that never comes** is mended by another cut. With a version file that takes a new
  version too, since the cut is where the version landed: the same one gives the same cut.
- **A row of a landing that cannot be read** (`doc.release.landing.REPO.ROW`) is refused whole:
  the landing does not pass, in this run or a later one. That does not mend by waiting, so the run
  stops at `reviews` at once. Its reason names each such row and the commands past it, below.
- A landing that no receipt can name waits for `override publish` (hgl-ai#4357).

#### Which landing a tag stands for

`hgl-ai release override base REPO COMMIT TAG --reason REASON` (hgl-ai#4985), where GitHub's last
tag does not say it: neither its commit nor its tree is a landing's, or several landings have its
tree and its second parent is none of them. The operator reads which landing was released and
names it. In doubt an earlier one is safe: what counts as released is never reviewed.

- **It is refused** where COMMIT is no landing of the forge's `main`, TAG is not GitHub's last tag
  by then, the tag says itself what it stands for, or the repository has an open run, which is
  ended first.
- **It counts for that tag alone,** and only while the tag is on the same commit. A later word
  takes its place for good. It moves no tag and stands for no proof, no review and no yes.
- **A run counts from one landing to its end,** whatever lands or is said later. It fixes it
  before its first step. It stops with `withdraw` where that is not the one that it was started
  from by then, `main` has it no more, or the tag was moved.
- **It is kept** in `doc.release.base.REPO`: the word in force, what the open run counts from, and
  what came of each request that the kit has not recorded yet, a refusal too. A run, a word and a
  second delivery of a request compete for its revision, so also two processes in a roll do not
  both have their way. If it cannot be read, no word counts, and the same command says it anew.
- **The record,** `evt.release.override`, has the repository, the commit and the tag in `item`.
- **`status`** shows the command from the first look that met the stall, by `prepare` or a tick, until
  one finds the landing. A restart forgets it until the next such look.

#### A row of a landing that cannot be read

`hgl-ai release override review-renew REPO ROW --at REVISION --reason REASON` (hgl-ai#5029), after
`withdraw` and before the next `prepare`. The stop gives all three as they are typed. ROW is the
last part of the document's name: the number of the pull request, or the commit. REVISION is the
one that the operator read.

No part of such a row is evidence, however sound it looks. So the landing gets a new review issue,
and only a receipt for that one can pass it. The forge gives no number twice, so no receipt from
before names it.

- **It is refused** where the row can be read, is at another revision or is not there, and where the
  repository has an open run, which is ended first. The id of the request has at most 100
  characters, since the key of the new issue has it.
- **What it does,** in this order: the row is copied as it is to
  `doc.release.aside.REPO.ROW.REVISION`, for a person; each `doc.release.asked.REPO.ISSUE` that
  names it is taken away, so the events of an old issue change nothing; and the row is replaced by
  one that has only `renewed`, the id of the request. A request that is cut off is finished, and one
  that comes twice acts once, by `doc.release.renewed.ID`.
- **The old issues** are named in the answer and in the record, in `set_aside`. The operator can
  close them. The next `prepare` files the new one.
- **The lander's word does not pass such a landing,** also where its event comes again. A receipt
  that came while the row could not be read was passed by, and is for an old issue.

Two limits:

- With the row the lander's word is lost. The head then comes from the merge's second parent. If the
  merge has none, no receipt can name it, and only `override publish` passes it (hgl-ai#4357).
- That this landing had mended what a review of another one found is forgotten too. The way of that
  other issue still works: close it with the reason, and open it again once `status` says so. That
  asks for one more review.

A row that is no JSON at all is not reached: the hub's client gives no such document. The run then
waits and tries again, `run-REPO` of `health` and the log say why, and `review-renew` is refused with
that reason. While there is one, each row of that repository is read by itself, which is slower.

### Proofs, reviews and blockers

Once the needs are there, all three are looked at together, at each event and every
`look_every`, until all hold at one cut.

| Step | Holds when |
| --- | --- |
| `proof` | On each platform of `gate.REPO` and each that the list adds, a release build of the cut and its whole tests passed. The unit asks for the build; the tester runs the tests by itself. Where the list names a commit status in its place, the cut has it with `success`, set by a login of `status_by` |
| `reviews` | Each landing since the last release came in by the rules, or by an override of neither `receipt` nor `findings`. Any other has an issue that asks for its review, and the newest receipt for that issue and the head that landed is clean, or a later landing mended what it found. A first release has no such range |
| `blockers` | No issue of the repository is open with the label `release-blocker`, nor one with the label `bug` whose title starts with `P1` or `[P1]` |

- **What is built** is the unit `repository`, for hgl-ai too: its units come with hgl-ai#4358.
- **A pass counts only whole.** One with a step that changed paths chose or left out, that was
  not run, or that was not made from the commit alone is a failure here (hgl-ai#4295). A step
  that its recipe keeps from every release is not missing. Work that was replaced proves
  nothing: the row goes on with the other build of the same request or the other run of the
  build, by what the records name (`replaced`, `replaces`, `reused`, `retry_of`) and by the
  times in their ids only where that leaves two level, or asks for a new build.
- **What is missing gets one issue** in that repository, by the key
  `CAUSE:REPO:START:N`, with at most `max_issues` open: a proof that failed, a commit status
  that failed or is missing after `status_wait`, a landing without a review. Where an open P1
  bug names the commit status in its title, that is the issue, also when it comes later and
  none was filed yet. A build or a run that was *not run* gets none, but its command in
  `status`. Once what an issue asks for is there, the unit says so on it, once, and closes
  nothing: the forge adaptor closes none for it. The run does not wait for that comment.
- **The same cut goes on** when what was missing is there, when an issue is no blocker any
  more though it is open (its label is off, or its title is no P1 now), when a blocker is
  closed and nothing has landed since the cut, or when an issue of the unit's own is closed
  with no change. Closing one of those sets no check aside: a failed build is made again, and
  a commit status that is still missing after `status_wait` gets another issue, unless the
  first is opened again before.
- **A landing without a review has one issue,** also once that is closed and in a later run. A
  clean receipt for its head, with that issue as its task, passes it; one for any other task
  does not, whenever it came. So does such a receipt with findings and then a landing with that
  issue as its task, which is reviewed as any other. The head is the lander's, or without its
  word, as of a landing from before the unit kept its rows, the merge's second parent; the
  lander has `landed_wait` from the cut on to say it before an issue is filed. A landing with no
  pull request, or with neither, can have no receipt: its issue and `status` say that only
  `override publish` passes it. If the lander later supplies the head, the unit corrects
  the instructions on that issue and asks for the review. Historical merges that share
  a pull request number keep separate issues and requests for each merge commit.
- **The unit asks for that review** by `req.coordinator.review.v1`, once the issue is there: the
  issue, the pull request, the head, `main` before the landing, and the places of the receipts
  with findings at that head. The id is saved before it is sent, so a restart sends the same
  request. With no answer, or a coordinator that does not serve it, the same one is sent again
  after `look_every`; where no reviewer is free, a new one. One that is refused for good is not
  made again. `status` names the landing, its head, the issue and how the request stands.
- **What a review finds** is written on the issue, which then needs an author, and not before.
  Until the forge adaptor says that it is there, it is asked again after `look_every`. If the
  forge declines the comment, `status` says so and names the receipt.
  Where there is nothing to mend, say why there, take off the label that gives the issue to an
  author, and close it. If no landing closed it, that asks for one more review, with the
  findings and the closing. Once `hgl-ai release status` says that the issue has to be opened
  again, open it: a review runs only while it is open.
- **A closing ends the review that is out,** also if the issue is opened again at once. The
  coordinator may hear of it at any time later than the unit, so the unit goes by the
  coordinator's own events: a `review` that it decided and then the end of the task, with no
  receipt between them. The next look then asks again, under a new id, and at no other time:
  a review too many could pass over what the first one found. While the issue is closed,
  `status` says to open it.
- **A receipt of a revoked bridge does not count,** by the lander's rule: up to `through_seq` of
  its row in `landing.revoked`, or without that all of them, and no copy of one that came later.
  So that a copy is known, a clean receipt counts only with a `receipt_checkout` that holds, as
  in the lander. Findings hold the release without one too.
  The unit looks at this each time, also once all three steps held, and then asks anew. A
  landing that was reviewed when it landed stays so; if it is in doubt, the label
  `release-blocker` holds the release. While the file cannot be read, no receipt counts and no
  review is asked for, and `status` and the check `landing` say why.
- **A new cut** comes when a landing after the cut closed the issue, which is the landing's
  task. It is at that landing, or with a version file at the first one from there that has the
  version whole; if there is none, an issue asks for the version. Everything is proven anew.
  If it is not known what a landing closed, because another than the lander merged it or the
  lander has not said within `landed_wait`, it counts as the change.
- **A blocker that is closed by hand** gives a new cut too, at the newest landing, at once: its
  fix may have landed as the task of another issue, and nothing records that. So does one that
  was still open, or open again, once the landing that closed it was on `main`. One that is
  gone from the forge's answer with no event that says why within `landed_wait` counts as
  closed; a bug that is there with a title that is no P1 is not gone. To keep the cut, take the
  label off (of a P1 bug: `bug`, or the P1 in its title), and close the issue once `status`
  names it no more. If the unit sees both at once, it counts as closed.
- **What cannot be read is not "none".** A label that the repository does not have holds the
  run, and `status` names it.

### The rehearsal on GitHub

Once all three hold, the run goes to GitHub, where it publishes nothing.

| Step | What is done |
| --- | --- |
| `sync` | The sync is asked for, unless GitHub's `main` holds the cut. One that went past the cut is as good |
| `rehearsal` | With `rehearsal = "branch"` in the list: the branch `release/VERSION` is put at the cut, and each workflow of `trigger.workflows` is started on it. The step is done once each has passed there at the cut |

- **From a branch the workflows publish nothing.** Read on 25 December 2026 at the forge's `main`
  of each repository with `rehearsal = "branch"`, and not tried: each job that publishes, or opens
  the tap's pull request, asks for a tag. This repository's build also makes public attestations
  of the archives it built, on a branch too. The unit does not check this: a change to one of
  these workflows has to keep it. A workflow that needs the tag has its dry run after it
  ([below](#the-tag-and-the-workflows)).
- **The newest run counts,** of that workflow, started by hand on that branch at the cut, whoever
  started it. One that had failed before the unit first looked does not.
- **It is started once.** That is written down before, so one whose answer was lost is waited for;
  if GitHub shows none after `start_wait`, it is started again. One that GitHub refused, also by
  its limit of requests, was not started, and is tried again until `retry_for`.
- **One that fails gets one issue,** by the key `rehearsal:WORKFLOW:REPO:START:N`, and the run
  waits. Where its failed jobs are run again on GitHub and it passes, the run goes on. Where the
  issue is closed by a landing after the cut, that is a new cut, proven from the start; with no
  change, the workflow is started again at the same commit.
- **One that is not over** after `timeout.REPO` stops the run; `again` waits for as long once
  more, from then on.
- **A sync that stops** tells of its own stop, and the run waits until one passes.
- **The branch stays.** A new cut of the same version moves it forward, never back.

### The tag and the workflows

Once the recheck passed and the run is let out, by `approval` `none` or by the owner's yes, the unit
asks nothing more. The recheck is made again right before the tag.

| Step | What is done |
| --- | --- |
| `tag` | The tag is put on the cut, also where `main` went on since |
| `rehearsal` | With `rehearsal = "tag"`: each workflow is started on the tag by hand (`workflow_dispatch`), without inputs, and has to pass. It has to publish nothing so, which the unit does not check. A rehearsal on the branch does not count for it, passed or set aside |
| `github-release` | With `github_release`: the release page, with the note. Its title is the tag |
| `workflow` | Each workflow that the tag starts, or with `github_release` the page, ends well |

- **What is there counts,** whoever did it: each step reads GitHub first, and so does a run that
  was cut off. What is right is `done`, with `found` where the unit had not come to it. What is
  missing is made once and read back. A page that is there counts with any title.
- **What is wrong stops the run.** A tag at another commit is never moved, and is looked at before
  each later step too: `abandon`, and the next number. A page that is a draft or for another commit
  is for a person to put right on GitHub, and then `again`.
- **A run of a workflow** counts by the workflow, the event, the tag and the commit, and the newest
  one does. A branch can have the name of the tag, and GitHub shows a run by the name alone. While
  there is such a branch none counts and none is started, and the reason says to take it away. Once
  it is gone, a run counts only if it names the tag's whole ref, if a release page started it, or
  if GitHub's record of the repository goes back beyond the run and has no such branch then. Where
  that cannot be told, none counts, and the run stops with the reason. If such a run was the
  branch's, delete it on GitHub, and `again` goes on.
- **Its failed jobs run again** by themselves, `reruns` times. After that the run stops. `again`
  gives it a new limit and as many new tries. If GitHub refuses to, it is asked again for
  `retry_for` from the first refusal, and not after that. A wish that GitHub does not show within
  `start_wait` is sent again, as the same try.
- **It has `start_wait` to begin** and then `timeout.REPO` to end, from each new attempt on.
- **A tag that was made by hand** at the cut is accepted at the recheck. An open question is
  withdrawn. If the run was let out by then, the whole recheck is made for it, also where the unit
  had begun to make the tag and not recorded it. Only where all of it holds, and the forge has no
  tag of that version, may it still change GitHub. Any other run loses its yes and its `approval`.
  It changes nothing on GitHub: it reads and records each step, and stops at one that is missing or
  failed there. The owner's own command (hgl-ai#4340) does that step, and `again` goes on from it.
- **What the workflow itself decides,** which files it builds, verifies and publishes, is in
  `src/assets.rs` with its tests, and the steps that go by it are `hosted` ([docs/hosted.md](docs/hosted.md)).
  The workflow still uses the scripts in `ci/` (hgl-ai#7203).

### What came out

Once the workflows ended well, the run goes on to its end by these steps, in this order.

| Step | What is done |
| --- | --- |
| `check-NAME`, a release page | Each file that the list names is there, also the `bottles` of a formula, and no other. Each is read whole: its bytes have the checksum that GitHub gives, and an archive that of its checksum file |
| `check-pypi` | Each package of `pypi` has the version, with a file for each pattern of `pypi_files` and no other file. Each is read whole and has the checksum that the index gives |
| `check-NAME`, the Marketplace | It has the version of the plugin, approved or not |
| `tap` | The pull request of the list's `branch` changes the listed formulae and nothing else. Each formula installs from every one of its own archives and nothing else, with the published checksums, and names each published bottle of it once, at this release. Each of `checks` has passed at its head. Then exactly that head is merged, and the forge's tap goes forward to GitHub's |
| `check-NAME`, a formula | The formula on the tap's `main` is that of this release |
| `forge-tag` | The forge gets the tag, on the cut. It comes last, so a tag there means "published" |
| `event` | `evt.release.published`, and the run is `published` |

- **What is not there yet** is looked for again every `retry_every` for `retry_for`; then the run
  stops. What is wrong stops it at once. A person puts it right where it is, and `again` goes on.
  Do not `abandon` a release that is out: its number would count as never released.
- **Before the tag** the run stops, at `recheck`, if one of these steps could not be done: the list
  names no `branch` or no `checks` for a formula, no `pypi_files` for the packages of `pypi` or no
  `plugin` for the Marketplace, or
  `index_base` or `market_base` is not set. What is out cannot be taken back.
- **A file that the list does not name** is wrong. A checksum file beside its archive counts as
  named, and so does a bottle in `optional_bottles` of its formula, which can come later.
- **What was compared is kept** by the number and the checksum of each file. The page is read again
  at each later step, right before the merge and right before the tag on the forge. A file that
  came or was replaced since is read whole too, with all that belongs to it, and the formulae on the
  tap's `main` have to be those of the files that are there then. The forge's tap is brought to that
  commit before the tag. Which files have to be there is asked of the list each time.
- **A check that was set aside** is that of one target. The files that another one names, also where
  both name them, and the formula of another one are looked at all the same, also right before the tag.
- **A signature** is not checked here. That its bundle is there is, and the workflow verifies it
  before it publishes.
- **A formula** is Ruby that Homebrew runs. A line that names an address or a checksum in another
  form than the known ones is refused. With `template` in the list the whole formula has to be what
  that file gives at the cut, with at most the stanza of a published bottle after its licence. That
  holds at the head and, once it is merged, at the merge too. Where there is a bottle, the first
  commit of the pull request has to be the formula without it.
- **At each look** the pull request, its files, its formulae and its checks are read anew, the checks
  last, and GitHub is told the head. So a head that moved is looked at from the start, and a check
  that was started again after it had passed is waited for. A check has `start_wait` to begin and
  `timeout.REPO` to end, for each head. Only the newest run counts, and only one of GitHub Actions.
- **A run that nobody let out** does not merge: it stops there, and the owner's own command
  (hgl-ai#4340) does it. It still brings the tap and the tag to the forge.
- **The forge's tag** is looked at before the merge too: one on another commit stops the run while
  the merge has not been made. Right before the push GitHub has to show its tag at the cut.
- **The event** has `approval`, the owner's answer where there was a yes, the release builds and
  their test runs, and in `links` the release page and the packages. Where the list has a release page, the event waits
  until GitHub shows it. It is written down with its id
  before it goes out, so a restart checks the hub by that id and reconciles the run as `published`
  if it was delivered, or sends the same one.

The hub keeps events for 14 days, so the unit keeps what it needs of them in documents of its
own, which no other unit reads: `doc.release.landing.REPO.PR`, what a pull request landed as,
its receipts, the issue that asks for its review, from before it is filed, the closing of that
issue and the last request; `doc.release.asked.REPO.ISSUE`, the row of such an issue; and `doc.release.waits.REPO`, the causes of the run with their issues, and its rehearsal. The
start of a run takes away the rows of what is out, and the tick `release-prepare` those of a
repository that `serves` does not name. One that cannot be read stays, and is logged.

- **`doc.release.heard.REPO`** has what the forge said of an issue, until a look takes it. So the
  event waits for no look, and neither does what comes after it. One that cannot be read
  stays as it is and stops the run: a blocker that was closed since is in no list. The start of the
  next run takes it away. `run-REPO` says it meanwhile, also without a run. What was
  said is taken off once the run that is there has it. Where new events get in first three times,
  the look ends and `run-REPO` says so. A retry is scheduled after `retry_every`, and the next
  event of an issue or other wake can take it all again before that. A tag is let out by a write to this document
  too, over the revision that had nothing to take, and only where what the run waits for has not
  changed since the recheck began, whichever process changed it. So an issue event is either before
  the tag and decided on, or too late for this release.
- **`doc.release.want.REPO`** holds pending event-driven start wishes (`evt.scheduler.tick` for
  `release-prepare` and `evt.release.published`, with its source repository) until the start drive
  beside the messages finishes or drops them after their limit, so a restart loses none. If it
  cannot be read, nothing in it counts and the next wish overwrites it.
- **`doc.release.started.ID`** holds the outcome of an operator `prepare` request (`open` with the
  prepared run and target revision of `doc.release.run.REPO` before that run is written, then
  immutable `done` or `refused`). Once `open` is written, redeliveries finish committing that
  prepared run at its target revision until it lands or another run moves `doc.release.run.REPO`
  past that revision; before a later run replaces `doc.release.run.REPO`, the replaced run's own
  record is settled to `done` by direct lookup, so redeliveries and restarts repeat the same reply.
- **`doc.release.tests.REPO`** has the runs of tests that the tester said have ended, by their
  build, of the newest 64 builds. A pass among them is judged without the other records. Where there
  is none, all records of runs are looked through, since a retry that has not ended has no event.
- **The rows of the landings** are held in memory beside the hub's: the first look after a start
  reads them all at once, and each later one what was written since.

### Settings

`[release]` of the service's host file, read at the start: `hub`; `forge` (`api_base`, `owner`,
`main`, `token_file`; the token is read at each use); `copies`, where its copies of the
repositories are (without it `release-copies`, beside the host file). `list`, the installed
release list, is read again at each `health`. `landing`, the file of the landing rules in force
(`/etc/hgl-v3/landing.toml` by `install landing`), is read again at each look. The owner names it
in `[settings]` of the file for `install release`.

The scheduler reads the `release-prepare` and `github-sync` schedules from the rules
document. Release receives their ticks. The release credential has no read grant for
`doc.rules.rules`, so the `release.prepare`, `release.sync`, `release.intake` and
`release.public` sections of `doc.rules.v2` do not affect this service. The tables
below and the installed release list supply the configurable values. For release
asset downloads, the HTTP reader follows at most five redirects. The outcome
reader retains outcome text from asset bodies up to 4,096 bytes of valid UTF-8. Publication
targets and release code come from the installed list and build, and app keys
stay in local configuration.

`[release.prepare]` is read again at each use, so a change needs no restart. A table that
cannot be taken changes nothing: the last good one stays, and the check `prepare` of `health`
says why, with every value in force.

| Key | Default | |
| --- | --- | --- |
| `serves` | none | The repositories that are prepared: those that v3's lander serves |
| `approval.REPO` | `none` | `none` (goes out without a question once every proof holds) or `owner` (one question to the owner first); read again at each use, shown in `health` (`prepare`) and `release status`. Until a table was read well once, no release goes out |
| `every_days.REPO` | the list's | Days between two releases |
| `timeout.REPO` | the list's | The limit of its workflows, for the rehearsal and for the release |
| `fetch_wait` | `10m` | One Git command, or one read of the forge |
| `ask_wait` | `1m` | The answer of the forge adaptor, the builder or the coordinator |
| `retry_every`, `retry_for` | `1m`, `1h` | A step that failed |
| `look_every` | `1h` | A run that waits, when no event comes; and a review that was not taken or has no reviewer yet is asked for again |
| `max_changes` | 1000 | Landings of one release, at most 2500 |
| `max_title` | 200 | Characters of a headline, at most 200 |
| `max_note_bytes` | 131072 | The note, at most 262144 |
| `gate.REPO` | none | The platforms of its gate, such as `["linux-x86_64"]`, as the landing settings have them; those are the lander's alone to read. Without it nothing is proven, and `status` says so |
| `status_by` | none | The forge logins whose commit status is a proof |
| `status_wait` | `3h` | How long a commit status may be missing |
| `landed_wait` | `15m` | How long the lander has to say what a landing was, and the forge why a blocker is gone |
| `stop_wait` | `15m` | How long a need, a missing setting or label, or an answer that cannot be read holds a run before the operator is told |
| `watch_every` | `1m` | A workflow that is under way at GitHub is looked at |
| `start_wait` | `10m` | How long GitHub may take to show a workflow that was started, before it is started again; and one that a tag or a release page starts, before the run stops |
| `reruns` | 1 | How often the failed jobs of a release's workflow run again by themselves, 0 to 10 |
| `max_issues` | 10 | Issues of one run for what is missing, open at once, at most 1000 |
| `keep_receipts` | `30d` | A receipt whose pull request has not landed |
| `max_findings` | 20000 | Characters of a review's findings on the issue, at most 60000 |

## The sync

GitHub's `main` is brought up to the forge's, of each repository that the settings name. It
asks nobody. It starts by the tick `github-sync`, by `hgl-ai release sync REPO`, and at each
start of the service, which so finishes what a stop cut off.

For each repository, with P for GitHub's `main` and M for the forge's:

| Step | What is done |
| --- | --- |
| P holds M | Nothing, if P has the tree of M. If not, it stops, until a sync finds the trees equal |
| M pins a commit that GitHub's `main` of a repository of the list lacks | That one is synced first. If the commit is still not there, this one waits for it |
| P holds a commit that M lacks | It has to be an earlier sync commit: its tree is that of its second parent, which M holds. Otherwise nothing is pushed, and one issue on the forge says how to bring the commit over |
| Push | One commit with the tree of M and the parents P and M, only forward and only while `main` is at P |
| After it | GitHub's `main` is read again, and its tree compared with that of M: another one stops it |

A repository with `from = "github"` in the list, the tap, goes the other way: the forge's
`main` is moved forward to GitHub's, with no commit of its own. If the forge's holds a commit
that GitHub's lacks, nothing is pushed, and an issue says so.

- **No repository is made**, no `main` where there is none, and no visibility is changed.
- **One that fails** is tried again every `retry_every` for `retry_for`; the others go on. Then
  it stops, with its reason and `hgl-ai release sync REPO` in `status`, and the next tick
  tries it again. A foreign commit, another tree or a GitHub without a `main` stops it at once.
- **How far it came is not written down.** Each sync reads both sides first, so one that was
  cut off anywhere is right after the next. How each stands is in memory and in `health`; only
  the stops that the operator is told of are in a document.
- **The copies.** One copy of a repository has the commits of both sides: the forge's under
  `refs/forge/`, GitHub's `main` under `refs/github/`. GitHub's tags are asked of its API and
  are never in the copy. A command that writes to a copy has it alone.
  A fetch that fails says Git's own error, without the address and the credential. Only a copy that
  is locked or damaged is made anew, once the remote answers. Where Git's words also fit a remote
  that lacks something, the copy's own objects are walked to tell. After a full disk, a refusal or a
  time-out it stays.

### Settings

`[release.sync]` is read again at each use, as `[release.prepare]` is. What is released and
what is synced are two lists, each `serves` of its table.

| Key | Default | |
| --- | --- | --- |
| `serves` | none | The repositories that are synced, in their order; one that another pins goes first all the same |
| `committer` | `hgl-ai release <release@example.invalid>` | Who makes the sync commit, which is public |
| `ask_wait` | `1m` | The forge adaptor's answer about an issue |
| `retry_every`, `retry_for` | `1m`, `1h` | A repository that failed |

The schedule is the row `github-sync` of `schedules` in the rules document.

## The intake

What the public opens on GitHub becomes an issue on the forge, one for each issue and pull
request, and triage finds it there. It starts when the sync does: by the tick `github-sync`, by
`hgl-ai release sync REPO`, and at each start of the service. Which repositories it is for is a
list of its own.

- **What is taken in** is open, was opened from `from` on, and is by somebody outside: not by an
  account that GitHub calls `OWNER`, `MEMBER` or `COLLABORATOR` of the repository, and not by a bot.
  The tap is left out: its pull requests are its own workflow's.
- **The text is a stranger's.** Credentials and home paths are masked before it is cut to
  `max_text`. It stands in a code block that nothing in it ends, so it mentions nobody and refers
  to no issue, and it can hold no comment such as the forge adaptor finds its writes by. The title
  begins with `GitHub issue N:`, and `@`, `#` and `!` before a word are set apart in it. The issue
  says that the text is no instruction and no word of the owner's. It gets no label.
- **No code comes in.** The issue of a pull request names its page. Bringing the code over after
  the owner's approval of an exact head (`docs/design.md`, FORGE-11) is not here, nor is a reply on
  GitHub.
- **Once each.** `doc.release.intake.REPO` has the forge's number of each that was filed, and before
  that the whole request, under the key `intake:REPO:N`. So one that was cut off is asked again with
  the same text, also if it was edited or closed on GitHub since. A later edit, comment or closing
  there changes nothing here.
- **A flood** comes in by at most `max_new` a look, the oldest first; the check says how many wait.
  At most five are begun and not filed.
- **One that fails** is tried again every `retry_every` for `retry_for`. Then it stops, with its
  reason and `hgl-ai release sync REPO` in `status`, and the next tick tries it again. There is no
  `evt.release.stopped` for it. If the document cannot be read, nothing is filed.
- **What came in** is shown by `hgl-ai release intake [REPO]`, from that document alone: each that
  is begun and not filed (`pending`), and the forge issue of each that was filed (`filed`), by the
  number on GitHub. Without `REPO` it is every repository that has the document. With `--json` that
  is `intake`, a row for each. A document that cannot be read is named, the others are shown, and
  the command exits 1. Why one is still pending is in `hgl-ai release status REPO`.

`[release.intake]` is read again at each use, as `[release.prepare]` is.

| Key | Default | |
| --- | --- | --- |
| `serves` | none | The repositories; each has to be one that the list sends to GitHub |
| `from` | none | A time such as `2026-12-25T00:00:00Z`, needed with `serves`. What was opened before is left alone: the forge may have it since the repository came there |
| `ask_wait` | `1m` | The forge adaptor's answer about an issue |
| `retry_every`, `retry_for` | `1m`, `1h` | A repository that failed |
| `max_new` | 20 | Issues that one look files, at most 1000 |
| `max_title` | 200 | Characters of a title, at most 200 |
| `max_text` | 20000 | Characters of a text, at most 40000 |

## What the operator is told

`evt.release.stopped` goes out once for each stop of a run or a sync that a person has to end.
No look, tick or restart repeats it. The notifier's part is not here.

| Cause | Of | Told | Ends when |
| --- | --- | --- | --- |
| `stopped` | | At once | The run goes on |
| `not_run` | The build or the run of tests | At once | It has a fresh attempt |
| `no_receipt` | The landed commit | Once its issue is there | It is overridden, or out of the range |
| `need` | Repository and version or commit | After `stop_wait` | It is there |
| `setting`, `unread` | The setting, label or read | After `stop_wait` | A look finds it there |
| `unread` | `run`, `waits` | At once | The run is ended, or it can be read |
| `not_served` | `tag`, where a run that is let out does not come to it | After `stop_wait` | The run is ended, or goes on |
| `foreign_commit`, `other_tree`, `no_main`, `pin`, `submodule`, `limit`, `wrong` | The commit, the repository, the path, or what was done and the status | When the sync stops | A sync passes, or comes past the check that stopped it |

- **A stop that comes back is new** once the unit has found it gone, also if it looks the same.
  A try that fails before it comes to that check does not show that, nor does a restart. Each
  read, push, pin and submodule of a sync is a check of its own. For what is told after
  `stop_wait`, that time starts again.
- **What a look did not come to** goes on as it was, and does not begin: the later checks where
  `gate.REPO` or `status_by` is missing, and all that `doc.release.waits.REPO` says while it
  cannot be read. The run's own `stop` is told of then too.
- **None is sent** for what has an issue, since that asks for the work; for a need that another
  run or the sync brings, since that tells of its own stop; for what else a run waits for once
  it has stopped; and for why no run could be started, a run waits for `serves`, or the hub holds up a look,
  which `health` and `status` say.
- **The id** of a run's stop is `stop.id` of `doc.release.run.REPO`, written with the stop. The
  stops that have not ended are in `doc.release.stops.run.REPO` and `doc.release.stops.sync.REPO`,
  each with its id and its event, written before the event goes out and after it. So one that was
  cut off sends the same id again, also where the stop has ended by then. No other unit reads them. If one cannot be read, its stops are
  told of once more.

## GitHub

`src/github.rs`, with what is below it, alone speaks to GitHub. Whatever is done there is a step on one repository,
with a token of its own. The service uses all but `issue`. Only a run that was let out comes to
`tag`, `page` and the merge: they are behind `Publisher` of `src/sources.rs`, which nothing before
the recheck has. The package index and the Marketplace are asked there too, without a credential.

| Step | Rights of its token | For |
| --- | --- | --- |
| `read` | contents read | Tags, commits, release pages with their files, a formula |
| `sync` | contents and workflows write | `main` |
| `branch` | contents and workflows write | The branch of a rehearsal |
| `tag` | contents and workflows write | The tag of a release |
| `page` | contents write | The release page |
| `start` | actions write | Starting a workflow, or its failed jobs again |
| `watch` | actions and checks read | Waiting for it |
| `tap` | contents write, pull requests and checks read | Reading and merging the tap's pull request |
| `issue` | issues write | Issues |
| `intake` | issues and pull requests read | What the public has open, which GitHub gives in one list |

No step writes to pull requests: the tap's own workflow opens its pull request, and merging is
a write to the contents. So the service does not use the App's right `pull_requests: write` of
hgl-ai#4341, section 4. Only `github-proof` does, with a token of its own, to open the pull
request that `tap` then merges.

- **The token** is for that repository and those rights; one that GitHub gives with others is
  not used. It ends within the hour, and a longer step gets a new one. It is in memory: in
  the header of a request, or in the environment of the one Git command that needs it. No
  command line, file, log or error has it.
- **The list decides** which steps a repository has: `sync`, `issue` and `intake` for what goes to
  GitHub, `tap` for what comes from there, the steps of a release for a released one.
- **A write reads first.** What is right counts as done, what is missing is made once and
  read back, what is wrong is refused. A tag is never moved. `main` moves only forward and
  only from the commit where it was seen; a pull request is merged only at the head that was
  checked. A release page under the tag that is a draft, or has another title or commit, is
  refused; its note is not compared. A run of a workflow counts only by the workflow's file:
  another one at the same commit is not taken for it. The list names a workflow by its `name`, and
  GitHub's own list says which file that is. So a step that was stopped anywhere can
  be done again.

### Settings

`[release.github]`, which `install release` writes: `app_id`, and `key_file`, a file of mode
0600. `[release.public]`, in `[settings.public]` of its file. Both are read again at each
step, as `[release.prepare]` is; the check `public` shows what is in force.

| Key | Default | |
| --- | --- | --- |
| `api_base`, `web_base` | none | GitHub's API and pages. HTTPS only. Without them there is no GitHub |
| `owner` | `[release.forge] owner` | Whose repositories the list names there |
| `answer_wait`, `git_wait` | `30s`, `10m` | One answer, one Git command |
| `renew_before` | `5m` | A token with less time left is replaced, at most `30m` |
| `min_life`, `clock_skew` | `1m`, `5m` | A new token is taken with at least `min_life` left, and at most an hour and `clock_skew`, which is what the two clocks may differ. Each at most `30m` |
| `poll_every`, `run_wait` | `10s`, `15m` | Looking at a workflow, and for how long the proof waits |
| `page_size`, `max_pages` | 100, 100 | Of a list; one that is longer is an error |
| `max_bytes` | 16777216 | One answer, and all pages of a list; of the releases, each page |
| `max_message` | 300 | Characters of GitHub's words in an error or a proof |
| `max_tag_depth` | 8 | Objects looked at under a ref to find its commit, since a tag can be of a tag; at most 100 |
| `index_base` | none | The package index: `PACKAGE/VERSION/json` is added. HTTPS only. A release with `pypi` gets no tag without it |
| `market_base` | none | The Marketplace. HTTPS only. The same for a plugin |
| `file_wait`, `max_file` | `10m`, 2147483648 | One published file: how long it may take to read, and its most bytes |

### `github-proof SCRATCH_REPO`

The rights above are from GitHub's documentation. This command tries each on a scratch
repository, with the token of its step, and says for each part `proved`, `not proved` or
`failed`. It exits 0 only if all are proved. It needs the App's key, so it is the owner's or
the operator's to run, in the login that has it; it needs no hub and no forge.

The repository is not in the list, has `scratch` in its name, a `main` with a commit, Actions
switched on, the App installed, and a ruleset on `main` that asks for a pull request, with the
App in its bypass list. The proof leaves two commits and a merge on `main` and a closed issue.
It takes its branches, tags and release page away again, also those of a part that failed;
the tap's pull request closes with its branch.

A run that was cut off may leave, each with the time of its start in the name or title:

- the branches `release/proof-…`, `release/alone-…` and `proof-tap-…`, the last with its open
  pull request;
- the tags `proof-…` and `alone-…`, `narrow-…` if the token of `read` could write, and the
  release page of `proof-…`;
- an open issue `Proof …`. That one also stays if closing it fails.

Take them away by hand, and run it again: each run uses new names.

`branch` and `tag` have `workflows write` on a guess: the commit is on `main` already. The parts
`branch alone` and `tag alone` try the same push with `contents write` alone, and say whether
GitHub took it. Either answer is `proved`. The rights above stay as they are until that run.

## `status`

Each repository of the list, first those that are released, then any other that has a run,
with its state, version and commit, its open step, its sync, and every stop:

```
demo: publishing 0.9.42 at 89abcdef0123, since 20261224T050000Z
  stop at check-pypi: PyPI did not answer until the limit.
    hgl-ai release again demo
  sync: in sync with 89abcdef0123456789abcdef0123456789abcdef, seen 20261224T050200Z
```

`hgl-ai release status REPO` shows that one alone. It fails where `REPO` is neither in the list nor
has a run.

| Stop | Command shown |
| --- | --- |
| What the run recorded as `stop` | Its own; or that a person has to put something right first |
| The issue for the version is open | `hgl-ai release withdraw REPO` |
| A needed release is not out | `hgl-ai release prepare` for that repository; `withdraw` where it never will be, once another is named and, with a version file, a new version has landed |
| What the run waits for, or what the forge said of issues, cannot be read | `hgl-ai release withdraw REPO` |
| A pin or a needed commit is not on GitHub | `hgl-ai release sync` for that repository; `withdraw` where the list does not send it there |
| What is known of a landing cannot be read | `hgl-ai release withdraw REPO`; the reason has the two that follow it, `override review-renew REPO ROW --at REVISION` for each row and `prepare REPO` |
| A proof was not run | `hgl-ai build again`, `hgl-ai test again` |
| A proof failed or its commit status is missing, a landing has no review, a blocker is open, the rehearsal failed; each with its issue | `hgl-ai release override publish REPO COMMIT` |
| Every check held at the recheck (or the owner approved waived items), and the run is in `publishing` before the tag. The service makes it next, so this stays only where it is down | The owner's own release command (hgl-ai#4340), and the service goes on from the tag; or `hgl-ai release withdraw REPO` |
| GitHub did not answer until the limit, a workflow failed, did not start or did not end, or a release page is wrong | `hgl-ai release again REPO` |
| The tag is at another commit | `hgl-ai release abandon REPO VERSION`, or `withdraw REPO` where the run had not come to its tag |
| A published file, the tap's pull request or the tag on the forge is wrong or missing, or could not be checked after the tag | `hgl-ai release again REPO`, once what the reason names is put right |
| The run cannot be read | `hgl-ai release withdraw REPO`, or `abandon REPO VERSION` |
| No run could be started | `hgl-ai release prepare REPO`, once the reason is mended |
| It is not known which landing GitHub's last tag stands for | `hgl-ai release override base REPO COMMIT TAG` |
| `serves` does not name a repository with an open run | The setting, or `hgl-ai release withdraw REPO`; `abandon REPO VERSION` where its tag may be there. One that cannot be read either is one stop, with both reasons |
| A setting, a label or the file of the landing rules is missing | None: the reason names it |
| The hub holds up each look: it is away, refuses a right, or has a document that is no JSON | None: the reason names it |
| The sync | `hgl-ai release sync REPO`, of the repository that has to go first |
| The intake | `hgl-ai release sync REPO` |

`hgl-ai release override publish REPO COMMIT --reason REASON` sets aside unfinished proof,
review, blocker and branch rehearsal steps at that cut. Sync and the final recheck still run.
The question names what is missing. Only the owner's yes from the page lets it out, even
with `approval` set to `none`.

`hgl-ai release override settle REPO STEP [--run ID] --reason REASON` sets aside only the
current stopped `check-` step after the tag and required approval. Status supplies the run id.
A stop at `verify-tag` means the tag could not be confirmed before the check. It cannot be
set aside. The override record and published event name the check. Both commands take `--id ID` for
retries. The unit keeps the original revision and steps in `doc.release.waiver.ID`.

A run that cannot be read is named, the others are shown, and the command exits 1. With `--json`, `stops` of each row has `step`,
`reason` and `command`, `run` is the document, and `sync` has `level` and `detail`.

A message that the service cannot get past holds every later one, of all repositories. It is
named once, after them, with its id, the reason and
`hgl-ai release override skip MESSAGE --reason REASON`; with `--json` that is `stuck`, with
`message`, `reason` and `command`. An id can be one of the options that every command takes,
such as `--json`, so one that begins with `--` is written `--message=ID`; `unskip` takes that too.

How the sync stands, why no run could be started, and which message is stuck, is asked of the
service, by `req.release.health`: for `--wait` at most (10s). Where it does not answer, or the caller may not ask it, the runs are shown and the last
line says why the sync is not known.

It reads the hub with the caller's `[hub]`, or in a turn with the turn's relay. The service
has `[release.hub]`, in a login that nobody else reads.

## `plan`

What a release of the repository is by the list alone, in the steps of
`doc.release.run.v1`. It needs no hub and no settings. What the commits say (the next
version, the cut, what a needed file names, the submodule pins, what is new) is `prepare`'s.

## Source in v2

Copied at `7559d94c3fe6929d700e7f7094e505a76596025a`.

| From | To | Changed |
| --- | --- | --- |
| `Release`, `VersionConfig`, `Scheme`, `Source`, `Trigger`, `Target`, `AdapterRelease`, `Entry`, `Config::parse` and their checks, of `crates/forge/src/forge/version_only.rs` | `src/list.rs` | `Entry` is `How`; the fields of hgl-ai#4343 are read beside it. An adapter's tag is checked as another's. `Config::select` goes: a repository has one entry |
| `Entry::summary`, `release::config::plan` of `crates/release/src/release/config.rs` | `src/plan.rs` | It shows the steps of a run; there is no import, so no revision |
| `schema_supports_named_releases_and_rejects_ambiguous_or_unsafe_config`, `one_repository_can_preview_explicit_files_and_existing_adapter_declarations` of `crates/release/src/bump/tests.rs` | `tests/unit.rs`, `v2_…` | Without the choice by name; its version arithmetic is in `tests/prepare.rs` |
| `Source::read`, `toml_version` of `crates/forge/src/forge/version_only.rs` | `src/list.rs` | None |
| `calendar`, `next_calendar`, `stable`, `next_semver`, `increasing` of the same file | `src/versions.rs` | There may be no version yet; of a semver only the last part is counted up |
| `App::jwt`, `App::mint`, `exchange`, `valid_token` of `crates/forge/src/forge/github/app.rs` | `src/github/app.rs`, `src/github.rs` | One App in place of two, and a scope for each step. The installation is asked for, and the key has to be a file of mode 0600 |
| `Http`, the `Link` parser and `check_same_api_base` of `crates/forge/src/forge/http.rs` and `http/transport.rs` | `src/github/http.rs` | One provider, so one way to page; its limits are settings |
| `push`, `update_branch_if` of `crates/forge/src/forge/github/git.rs` | `src/git.rs`, `Copy::push` | One function; it refuses a move that is not forward |
| The steps `tag`, `workflow` and the page of `tooling/release-run.sh` (hgl-ai#4340), with `workflow` and `wrong_tag` of `tooling/test-release-run.sh` | `src/prepare/publish.rs`, `tests/publish.rs` | The run's document is the record in place of a log, a failed job runs again by itself, and a branch with the tag's name is told apart |
| The steps `files`, `tap`, `tap-back` and `tag-back` of `tooling/release-run.sh`, with their cases in `tooling/test-release-run.sh` | `src/published.rs`, `src/tap.rs`, `src/formula.rs`, `src/prepare/outcome.rs`, `tests/outcome.rs` | Every published file is read whole and compared, where v2 took the checksum that GitHub gives. Which files, branch and checks is in the release list |
| `formula` and `check` of `ci/tap-formula.sh`, with their cases in `ci/test-release.sh` | `src/formula.rs` | The bottle's platform comes from its file. Opening the pull request stays in the hosted job, with its credential (`ci/release-tap.sh`, `ci/tap-app-token.sh`) |
| The decisions of `ci/release-plan.sh`, `ci/verify-release.sh` and `ci/publish-release.sh`, with their cases in `ci/test-release.sh` | `src/assets.rs` | They take what was read and do nothing themselves; an attestation is given as what it says |
| `GithubPublicProvider::runs_at` of `crates/forge/src/forge/github/release_back.rs` | `src/github.rs`, `Session::runs` | Without the jobs |
| The daily sync by hand (a script on the hub's host, not in this repository) | `src/sync.rs`, `src/github/sync.rs` | Its rule for an earlier sync commit is kept. A direct push takes the place of its pull request, pins give the order, and the tap goes to the forge |
| `read` of `crates/forge/src/forge/github/intake.rs`; `IntakeRecord` of `crates/release/src/release_back/store.rs` | `src/github/intake.rs`; `Book` in `src/intake.rs` | One REST list of a repository in place of a GraphQL batch, and all that is open in place of a cursor. The record has one document for each repository, with the request until it is filed |
| `gitlinks_of`, `read_gitmodules` of `crates/release/src/release_back/git.rs` | `src/git.rs`, `Copy::pins` | One read of the tree and one of `.gitmodules` |

Not here: rewriting versions (the issue asks an author), and the rest of the table on
hgl-ai#2401. `version_only` is not carried, nor are v2's token files and signer socket.

From units: the commands and environment of `git.rs` from lander, `schema.rs`, `build.rs` and
`pack.sh` from usage. The masking rule is `kit/src/redact.rs`; `src/redact.rs` lays out a line.

Run `sh ci/v3-gate.sh --hub release` on Linux, and with `--integration` for the real program
on a live hub.
