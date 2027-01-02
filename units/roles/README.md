# roles

`roles follow --request FILE --json` takes the existing implementor tree while
the bridge holds a checked offer. It journals the revision, PR, head and main
under the work lock. It undoes the checkout merge before pushing the exact
two-parent commit with a lease on the offered head. Tree refreshes the local
branch on its next use. A retry checks whether the remote contains the
journaled commit for that target, even after another offer. It ignores local
Git replacements. If Git pruned an unpublished merge, the role can make it
again only while both remote refs still match. When the branch moves, the
role checks its history for the saved commit ID before reading the commit's
parents. An incomplete walk cannot prove the merge absent. Conflicts name the paths
and the first-parent changes on main that touched them. The bridge handles
delivery and any Ready provenance. Follow emits no turn or build request.

`roles turn --request FILE --json` runs one implementor, reviewer or test writer turn, or an
architect's turn for one sign-off, or a designer's for one read of a contract
change, or for a worker's lines for a context layer, or the controller's for one
escalation or one failure of main, or the triage seat's for one pass over a repository's issues, or the
turn of any of the first three control seats for the owner's words, or its last
turn on a task, or the deputy's, which answers the owner in a thread or says what matters in
an event, or a debugger's for one failed build or test run. The bridge supplies the binding,
deliveries and task context. It
publishes the returned messages and merges the returned parts of the handoff.
The role has no hub
connection. Soft warnings go to stdout while the model runs. Decisions come
from the bridge on stdin. An answer to a warning counts until cap's hard limit,
which runs from the start of the command. Cap gives that limit in its soft time line, on the
host's monotonic clock (`hard_at_ms`, hgl-ai#6387). A line of an older cap has none: then the
role counts from when it reads the line, and its deadline is later than cap's by that delay.

The role pairs each successful `tree make` with `tree free` for the same user.
The turn request's `life`, which a task has once its issue was opened again,
goes to `tree make` as it came, for a reviewer and a control seat too.
An account-local task lock covers both commands so a concurrent retry
cannot release the active turn's claim.
A turn that only reads has locks of its own in place of the task's (#8157), also where tree gives it the task's tree:
`HOST=REPO=ISSUE=read-ROLE` for a reviewer, `HOST=REPO=ISSUE=read-topic-NAME` for a control seat's topic.
So it and the author's turn run at once on one host, and two turns of one seat do not.
Before `tree make` it puts its turn's ID alone into its claim lock, for the bridge (units/bridge/README.md, `claims.rs`).
It ends what is left of its own run before it checks that the checkout is as it was, and keeps the tree if it cannot.
A writer that needs the tree which a reader has waits by tree's claim.
A reviewer's close takes the task's locks and its own.
Beside the claim lock is a second lock that
only the capped run holds, by inheritance. It outlives a killed role, so
the next turn ends what is left of that run before it asks for the tree.
A turn commits only once its own run is gone. Where a process survives,
a new turn answers `in-use` and a round end stays owed. On macOS the
supervisor records its group before exec in the boot-qualified
`.run.groups` file that bridge checks. Roles passes its absolute path in
`HGL_AI_RUN_GROUPS`. Cap verifies the run ID and supervisor group, then
adds the adaptor's group after `setsid` and before exec (#6069).
Recovery takes both registration locks before
reading the file. A group with no proven member blocks checkout until
it empties. A child that hides on purpose, with the lock closed and a session of
its own, is not found on macOS. Linux keeps the plain run ID in the lock for
bridge, and there the control group of the run alone decides (hgl-ai#6097).
Cap writes its slice to `.run.ID.slice`, ID being the run's, before it starts the
command (`--slice-record`, units/cap/README.md). The checkout is held while a
process is in that slice, whatever became of its lock, environment or parent, and
free once the slice is empty or gone, or where the record is still the empty one
that roles leaves for cap to replace. No process outside it holds a checkout. The
lock tells one thing more: while cap itself has it, the command can still start, so
an empty slice is not free yet. A slice that cannot be read is `in-use`, with the
reason. A run that outlived its role gets TERM, and after `run_grace` its whole
slice gets KILL. A run ID in the lock without a record of that ID is of a version
from before the records, also after a roll back. Such a run gets no signal, and its
checkout is `in-use` while a process with that ID in its environment can be read,
or while that look fails for another reason than that a process ended or refuses it.
If release fails, the role keeps the commit and push facts and restores
the previous waits.
The implementor can write the checkout, the session directory from
the adaptor's `where` and its two Cargo directories under cap.
What an implementor or a reviewer can run of landed `main` is in [Programs of landed main](docs/programs.md).
An Agy run gets cap's `--terminal`, since Agy opens a pseudo-terminal for
each command of its agent, and so does a debugger's, for the program that it
starts. It then reaches every terminal of its account
(units/cap/README.md), so nobody works by hand in that account's own login.
The settings are `[roles]` of the host file, read again whenever one
acts. A bad table is refused whole, the last good one stays in force, and
the message of what a wait ended names the value. All are durations but
`merge_main`, `author_cargo`, the two numbers of `bundle_*`, which triage's prompt shows,
`comment_bytes` and `since_bytes`, which a prompt shows where it cuts, `run_poll_ms`,
`git_busy_tries`, `diagnostic_bytes`, `turn_gib`, `cargo_build_jobs`, `rust_test_threads`,
`clone_url`, `record_repos`, `record_bytes`, `skill_bytes`, `ask_words` and `merge_lost_lines`.

An implementor turn applies `doc.rules` overrides at its existing rules read. Set
`roles.SETTING.HOST` using the binding's host. Rules waits are whole seconds.
The table gives host-file fallbacks and ranges. Removing an override restores
the file value or the default at the next rules read. If a value is invalid,
including when an inherited bundle limit makes the range inconsistent, roles
keeps the last usable operating overrides for that host. If those overrides
conflict with the local bundle limits at the rules read, the turn uses its local
values. A turn with a bundle override keeps the effective pair from that read.
The values in force
for a wait or bundle appear in its diagnostic or prompt. `roles health` shows
the local settings and the last usable operating overrides, with any refusal.

The first relay request uses the file's `relay_answer`. Initial
`tree make` uses the file's `prepare_answer`, and the later seat `where` probe
can use the rules override. Initial help and group discovery precede the rules
read, so `help_answer` stays local. Initial checkout Git commands use the local
`forge_answer`, `child_grace`, `child_kill_wait` and `git_busy_tries` where those
limits apply. Bootstrap error output uses the local `diagnostic_bytes`. Initial
and standalone run recovery use local `run_grace`,
`run_kill_wait` and `run_poll_ms`. Other roles, including triage and distil,
use local settings. The hard and soft turn deadlines have no rules keys.
`record_repos` and `clone_url` are local-only. They control which repositories
the turn can read and where authenticated Git credentials may be sent.

The existing Cargo settings take precedence by host for
`roles.cargo_build_jobs.HOST` and `roles.rust_test_threads.HOST`, and by
host and repository for `roles.author_cargo.HOST.REPO`. Absent or unusable
Cargo entries inherit the host file or the defaults below.

| Setting | Default | Range | What it is |
| --- | --- | --- | --- |
| `run_grace` | `15s` | 11 s to 5 min | between TERM and KILL for a run that outlived its role (cap needs up to 10 s) |
| `run_kill_wait` | `5s` | 1 s to 60 s | for that run to be gone after KILL |
| `prepare_answer` | `10m` | 1 s to 1 h | for each `tree make` and seat `where`. After an interrupted make the role asks tree to free the possible claim |
| `state_sweep` | `24h` | 1 min to 168 h | between sweeps of layer records and settled closes older than 30 days. The first sweep moves old records into `expiring`. Locks and follow records stay in place |
| `forge_answer` | `10m` | 10 s to 1 h | for one Git command that waits on the forge, but for those of `hgl-ai record` |
| `child_grace` | `5s` | 1 s to 60 s | between TERM and KILL for a command that is ended, so that Git removes its lock files |
| `child_kill_wait` | `5s` | 1 s to 60 s | for that command's process group to be gone after KILL |
| `bridge_answer` | `60s` | 5 s to 10 min | for the bridge's reply to `prepared` |
| `relay_answer` | `75s` | 61 s to 10 min | for the bridge's answer to a command of a run (the bridge waits 60 s for a unit) |
| `format_answer` | `10s` | 1 s to 60 s | for a toolchain probe or one file’s turn-end formatter |
| `checkout_git` | `5m` | 0 s to 1 h | for another Git process in the checkout to end, before the commit is given up; `0s` tries once |
| `checkout_git_retry` | `2s` | 1 s to 60 s | between two tries of that commit |
| `merge_main` | `true` | `true`, `false` | whether the role brings the task's branch up to date with `main` |
| `author_cargo` | `{}` | a table: a repository's name, `true` or `false` | whether the authors of that repository compile in their own turns on this host, unless the rules have `roles.author_cargo.HOST.REPO`; one that neither names does |
| `bundle_least` | `4` | 2 to 50, at most `bundle_most` | the smallest usual size of a bundle, in issues |
| `bundle_most` | `8` | 2 to 50 | the largest size of a bundle, in issues |
| `comment_bytes` | `65536` | 1024 to 8388608 | the bytes of a task's comments that one prompt has at most, and so of its reviews, and of their findings |
| `since_bytes` | `32768` | 1024 to 1048576 | the bytes that the deputy's prompt has at most of what was done since its last turn |
| `run_poll_ms` | `50` | 10 to 1000 | the milliseconds between two looks at whether a run that outlived its role is gone |
| `git_busy_tries` | `200` | 1 to 10000 | how often a Git program that another process has open for writing is started |
| `diagnostic_bytes` | `300` | 100 to 2048 | the bytes that a message has at most of what Git said of a failure |
| `turn_gib` | `16` | 2 to 512 | the memory limit of one turn in GiB, with all that it starts; cap counts it whole against `total_gib` of all caps on the host |
| `cargo_build_jobs` | `4` | 1 to 256 | `CARGO_BUILD_JOBS` for an implementor on this host, unless the rules have a usable figure |
| `rust_test_threads` | `4` | 1 to 256 | `RUST_TEST_THREADS` for that implementor's tests, unless the rules have a usable figure |
| `clone_url` | `[tree] clone_url` in the same host file | an address with `{repo}` | where the forge has a repository, to read the context layers and records from; it holds no credential |
| `record_repos` | none | a list of names | the repositories that `hgl-ai record` reads beside the turn's own |
| `record_bytes` | `24576` | 1024 to 1048576 | the bytes that `hgl-ai record` prints at most of a file |
| `skill_bytes` | `4096` | 0 to 65536 | bytes for the skill index including its heading, zero disables it |
| `record_answer` | `60s` | 5 s to 10 min | for the forge to give `hgl-ai record` its file |
| `help_answer` | `10s` | 1 s to 60 s | for `hgl-ai help` to list the installed groups, and for each unit of `build`, `test` and `issues` to be started; a group without an answer counts as missing |
| `ask_words` | `150` | 10 to 2000 | the words that a question to the owner (`hgl-ai ask`) has at most |
| `merge_lost_lines` | `20` | 0 to 9007199254740991 in rules, up to 9223372036854775807 in the file | unexpected main lines a merge can remove from one file at Ready |

A journal beside the checkout records the writer and starting head before
launch. The bridge supplies the end envelope ID in `owed.turn` to finish an
interrupted round. A refused push leaves the local commit pending and the
last pushed head in the handoff. If the commit itself is blocked, the role
checkpoints the earlier writer's eligible changes before launching a repair.
If that checkpoint fails, the role keeps the earlier writer's journal and
refuses to launch the replacement.
The handoff also names the task's branch and the host of its tree. A turn on another
host asks tree for that branch (#7381). On the same host tree's own record is in force.
A handoff from before this names neither, and tree then names a new place's branch from
the title: see "Ways out".
`owed.writer` names the turn that owes the round end, by its turn ID (#2976).
It stands where the journal has lost its writer or has the end's ID in its
place. Another writer in the journal is a conflict: the turn ends
`prep-failed` and changes nothing. An older bridge names no writer. The
journal's then counts, and the end's ID never does.
Once the runs of the dead turn have ended, `tree make` gets that writer as
`recover` and gives its claim to this turn (#2990). Any other claim is
`in-use`. Where the branch cannot be brought to the pushed one, tree keeps the
checkout as it is, and the next worker prompt has the reason and the files in
the way.
At turn end, roles runs the checkout's pinned `rustfmt` on changed Rust
source before committing. It skips `fixture` and `fixtures` directories and
paths marked `linguist-generated` or `hgl-ai-fixture` in Git attributes.
The next worker prompt names the files it rewrote on one line. If rustfmt
fails on a file or reaches its time limit, roles keeps the staged file
and records the diagnostic with the Ready request and in the next worker
prompt for that head. The build runs its formatting check.
A Git command that reaches the forge ends after `forge_answer` without an
answer. A turn-level `end` also applies outside the model's run: it stops
the forge command, `tree make`, `tree free` or the adaptor's `where` that
waits, with its whole process group, and the turn fails as
`controller-ended`. A push stopped
that way stays owed, and the next round end asks the forge first.
Where cap counts a kill for memory that was not the run's own limit, and
that kill ended the adaptor or the vendor CLI, the turn fails as `crashed`
with "host out of memory". Another process of the run that was killed that
way, such as a build, does not change how the turn ended.
A turn that the provider refused fails as `refused`, with the provider's message in
`why`, redacted and cut (#4657). A spent allowance is no refusal.
A commit that hygiene refuses is no crash (#4242): the turn ends `blocked`,
and one `evt.roles.blocked` has each rule by name, with its file and line,
in `commit_refused`. It never has the text found. A round end that runs again
alone and is refused the same way sends no second one. With `--prepared-v1`
a round end alone, or a note's turn that stops at the owed one, can send
nothing. If it meets a refusal that the turn before did not state, it ends
`failed`, and the failure names the rule, the file and the line (#4260). The
prompt gives the rules in one line beforehand.
A commit that another Git process in the checkout holds up is tried again for
`checkout_git`, with no new run of the model. If that process is still there,
the round end is owed, and the bridge runs it again alone once. That run can
send nothing: it prepares nothing, and the bridge drops the messages of such a
turn. So the turn fails, and the coordinator sends its request again or tells
the controller (#4258):

| The commit is held up in | It ends |
| --- | --- |
| a turn that asked for a Ready build, or said nothing | `failed`. The journal keeps the Ready |
| a turn that said something else and asked for no Ready | `busy` |
| a pin updater's turn | `failed`: only its note names the pins |
| a turn that meets an older owed round end | `failed`: nothing was done with its note |
| a round end alone | `failed`. It has no note, so the controller is told |

The journal also has the newest assign or send-back that a writer began with,
as a digest of kind and body. Where the next note is that one again, and the
forge has all of the work, its turn asks for the kept Ready build and runs no
model. Any other note goes to the model, and the next writer drops what was
kept.
Rejected and conflicted paths stay in the checkout. The repair starts at
the checkpoint and carries its own writer's stamp. A round end alone runs
no model.

## Prepared turns

With `--prepared-v1` a turn asks the bridge before it acts (#2965). It sends
one `cmd.bridge.prepared.v1` line to the bridge's private endpoint and waits
up to `bridge_answer`. A triage pass has no bound number and asks nothing. The
flag needs a bound worker and that endpoint, or
the command fails before any effect. The run and the Git commands never get
the bridge's endpoint or token. Without the flag nothing is asked.

| Turn | `writes` | `start_head` | `session` |
| --- | --- | --- | --- |
| implementor | true | the locked HEAD after any recovery | `new` or `resume` |
| review, sign-off, contract read | false | the head reviewed | `new` in a first round, else as saved |
| pin updater | true | the locked HEAD after any recovery | `none` |
| Ready pass, `ready` override | false | the head checked | `none` |
| close | false | null | `none` |
| escalation, the owner's words in a topic | false | null | `new` or `resume` |
| last turn of a control seat | false | null | `new` or `resume`, or `none` where no model runs |

A `note.distil` names no task, so its turn has no number and no `--prepared-v1`.
The same holds for the owner's words that name none, for the controller's turn for a
failure of main, and for each turn of the deputy.

Only an `accepted` that repeats the request lets the turn go on. Then come
the merge of `main`, the launch and the round end. A close sends its lines
and removes the place only then. `refused` proves that the bridge kept
nothing. Any other reply, or none, is unknown, also a refusal whose reason has
a line break or another control character (#2977). Both give `prep-failed` with
no message and no round end of the turn's own. A recovery that ran first is
still returned. An end from the controller does not cut the exchange short.
An accepted writer that was ended launches nothing and makes its round end.

The recovery of an owed round end comes first and is not asked for. Its
first commit is its checkpoint: a later turn pushes that commit and never
adds to it, and what else the tree holds is the next writer's. A checkout
that is not at the checkpoint starts no writer. The preparation carries the
checkpoint with the handoff of the turn that owed it. A round end alone, or
one with no checkpoint, asks nothing.

The journal names the writer before the request goes out. After an unknown
answer the next request decides: a debt that names that writer is its own, and
otherwise the bridge kept nothing of it. Where an older bridge names none, a
debt with another ID than the recovered one is that writer's.

## Pins

A `note.pin` for worker `pin-<repo>#N` starts the pin updater's turn
(#3100). Its binding names the host alone: one with an account, a model or
a session is refused. No model and no seat adaptor runs. One round end
commits the `want` paths alone and pushes. The commit names each pin and
its source, and no model.

What a path holds is read from the head commit. The pin commit is that
commit's tree with the pins set, so a submodule's directory may be empty,
missing or checked out anywhere. Its recovery commits nothing else either.

| The head has | The turn |
| --- | --- |
| every `want` | `clean` with no commit; the round end is pushed at the head as it is |
| some of them | commits the others |
| a path at neither its `have` nor its `want` | `failed`: it moved since the note |
| a submodule where `have` is null, not at its `want` | `failed`: it was added since the note |
| a `want` path that is no submodule | `failed` |

A tree with another change, or with a merge that waits, is `failed` too. A
refusal comes before `prepared`, sets no pin, has no round end and leaves
no debt. A path without a `have`, or whose `have` has no `sha`, is not
compared. Several notes count in the order sent, each against what those
before it leave, and one refusal refuses them all.

After the push the turn sends its Ready at the pushed head (#3081), with no
Ready build before it. The Ready names no account, model or family. A turn
that commits nothing sends it too where the branch is ahead of origin's
`main`. If `main` has all of the branch, the turn is `clean` and sends none:
the pull request would be empty. If the branch or `main` cannot be read after
the push, the turn is `failed`, and the same note again sends the Ready.

## Checkout and merges

The model has no Git: the checkout's Git directory is in the shared clone,
which cap does not grant. For a conflict that a `note.sendback` names in
`conflict.base`, the role checks that the commit is on origin's `main` and
merges exactly it before launch, without a commit. It begins that merge only
for a note of the coordinator that names this task and the checkout's head,
as it is once a debt is paid. It holds Git's `HEAD.lock` from that check to the
end of the merge, so no other Git moves the branch in between. Otherwise the
prompt says why the branch goes on without it (#4879). The prompt lists each
conflicted file and its kind. The round end stages what the model left and
makes the merge commit. It refuses while a conflict marker is left, also in a
file that `.gitattributes` keeps out of the diff, under any name and with any
marker size (#4997). A marker is a `<<<`, `|||` or `>>>` line, or a `===` line with
the merged commit behind it. The role writes that commit there when it merges, as a
bare `===` line is not told from a heading's (#5056). Where a side's text has the same
line, Git's is the one between lines of the base and lines of main; where that does
not tell, each gets the label. A merge with such a conflict in a file over 64 MiB is
not kept, and the prompt says so. A conflict without markers takes the file as it
stands, or its deletion.
Hygiene and size rules skip what comes unchanged from `main`. A merge that
no model was shown is undone, and so is an untouched one unless the last run
that was shown it ended well, which the journal records. A model is shown it
when its started run has the whole prompt, unless cap or the adaptor then says
that no model started and nothing contradicts it, such as token usage. Undoing it puts back the files
of the merge alone, and any other change in the checkout stays. The role holds
Git's `index.lock` from the checks until the new index is in place. It moves
each file to `undo` beside the checkout and looks at it again before it goes.
It follows no symbolic link there and writes over none. If a file changed
meanwhile, the merge stays. Where somebody changed a file of the merge, in the
checkout or in the index, or put another in the way of one, or the branch moved
in a merge that no model was shown, nothing is undone, and the turn fails with
the operator's way. One
whose commit is in the journal stays, and the next step finishes that commit.
The role does not merge where a submodule conflicts, and the prompt says so.
Where a merge moves a submodule's pin, the directory stays at the old commit
until the next `tree make`. The journal names it, and while it stands there each
commit keeps the merged pin (#4661). A directory at any other commit is a
change, and is committed. Where the merge removed the submodule, no other merge
begins while its directory is left: undoing that one would delete it.

A worker that spoiled the merge asks for it afresh from its turn (#4572):

| `hgl-ai roles merge-again` | Then |
| --- | --- |
| `--file FILE` | the role writes that file as the merge left it, with its markers. The path is from the root of the checkout. No other file changes |
| without `--file` | the role undoes the merge and begins it again with the same `main`. What was changed since the last commit is lost |

It acts at once and names the conflicts of the merge. The journal names the
merge's files, so it works in a later turn too. The log has the Git tree of the
files as they were before. Where no merge waits it is refused, as it is for a
review. `--file` is refused too where a directory stands in the file's place, or
something else in that of a directory of its path: Git would remove it with all
that it holds.

It runs beside the turn, under the work lock, and does not wait for that lock.
Nothing is changed for a command that ended before Git began. The round end
waits for what has begun. Only the worker in its turn can ask so far. The operator's command
needs a way of the bridge, which runs roles and publishes the record.

The role also brings the branch up to date with the tip of origin's `main`
(#3793):

- At the start of a turn with an assignment, a send-back without
  `conflict.base` unless it is of a head that the branch has left, or the
  matched failure of a Ready build or its test. The prompt names the commit
  and the files that both sides changed.
- At the round end of a turn that asks for a Ready build, between the
  commit of the work and the push. The build, the Ready and the review are
  then at one head.

No other turn does it: a build or a review can be running at the head. That
also holds for a send-back of an earlier head, such as a Ready refused as
`moved` (#7324). If that turn asks for a Ready build, `main` comes in at its end.
A merge that conflicts at a start stays in the checkout, with its markers, and
the worker settles it as one that was sent back (#4921). While a marker is left
the round end is refused, and the next turn has both the merge and the other
work. Before a Ready build only a clean merge stays, as no model comes after it:
the head goes without `main`, the log names the files, and the next turn that
takes `main`, or the send-back for the conflict, has the merge. Where `main` is
not merged at a start, the prompt gives the reason. `merge_main = false` turns
this off, and the prompt says so. A conflict that was sent back is merged all
the same.

No merge replaces an untracked local file. Git would overwrite an ignored
one silently, so the role looks first and names what is in the way. Nor does
a merge of its own stay where `main` stops ignoring a file that is there:
the round end would commit it. Where the merge conflicts, the journal keeps
what was ignored before it. The round end is refused, with the names, while
the settled `.gitignore` bares any of that, and a checkpoint leaves it out.

## Builds that an author asks for

`hgl-ai roles run-build [--unit U] [--platform P] [--steps A,B] [--tests A,B [--times N] [--at COMMIT]]` in an implementor's turn asks for a build of its change before the work is done (#7356).
The turn ends with it, as with a Ready, and has one of the two.
After the push the role sends one `req.builder.run` with purpose `iterate` for the pushed head.
It is no Ready: no Ready follows from its result, and `note.build` or `note.test` starts the next turn of the model.

- `--unit` and `--platform` choose as for a Ready. Of the platforms one is asked for, without alternatives.
- `--tests` names steps of the unit's `tests.toml`. A name that is not there, or whose step does not run on the platform and processor asked for, is refused, as the tester would give no result for it.
- A named step whose `on` lacks `main` is refused too, also beside others that would run: the run of named tests would skip it, and could still pass (#7437). The refusal names each such step, its `on` and whether a Ready or the landing runs it, for the unit `repository` with the limits of its test plan: platform, paths and a release cut.
- `--steps` names steps of the unit's `recipe.toml`, alone or beside `--tests` (#7867). The request has them in `steps`, with `worktree_trigger` `manual`, so the builder runs them whatever else their `on` has, with the steps that they and the named tests need. Use it for a step that only main runs. Refused, as the builder would refuse it: a name that the recipe does not have for the platform and processor, and a named step, or one that it needs there, whose `on` lacks `main`. Where the builder chooses the host, a need is refused only if no host would take the step. A need that a `left_out` decision names there is left to the builder, which knows whether main has the decision; what it needs in turn is still checked.
- Without `--steps` and `--tests` the request names each step of the unit's `recipe.toml` that runs on the platform, without `worktree_trigger`. Each then keeps to its `on`: one that has an `on` without `pull-request` is skipped.
- To the builder an absent list is not an empty one. It takes an implementor's `iterate` request with neither `steps` nor `test`, and then runs the steps of the platform and processor that their `on` allows. For the same platform and processor, and without `worktree_trigger`, these are the same as when each is named. Where the request leaves the platform open, the builder can choose another one, with other steps. With `test` alone it runs the steps that `on` allows too, with those that make what the named tests read. An empty `steps` or `test.steps` is refused, and never means all or none. The role sends neither list empty: it leaves out `test` without `--tests`, and `steps` with `--tests` alone.
- Both files of `kit`, `contracts` and a unit that has none yet are those of its plan, `units/builder/plans/REPO/UNIT/`, as the checkout has it.
- For the unit `repository` the builder chooses the host. The request names this host's platform where neither option is given, or where the steps that they name differ by platform, and a processor where they differ by that: the one that alone runs all that is asked for on that platform. Where both do, the builder chooses. A recipe with steps for each processor gets this host's. For another platform it is refused then, as nothing here says which processor a builder there has.
- The command looks in the checkout, so that a wrong name can be corrected, and the round end again at the pushed commit, which decides.
- A refused push, or a run that failed, asks for nothing.
- The journal has the last ask in `build`: its ID, head, request and turn and, once a turn brought it, the status. An answer is matched by the turn that asked, since a build that is made again has another ID.
- A task has one such build at a time. While the seat waits for one, no other is asked for, also not at a new head. To end the older one for the newer is the builder's (#7372).
- The same ask at the same head is refused once it passed or failed. After a build or tests that did not run it goes again. Where the seat waits for nothing and no answer came, the builder refused the ask or the wait was ended, so it goes again.
- Where the rules give no builder a place for the repository (`builder.test_slots.HOST.REPO`), the command is refused, since the build would stay in the queue. The prompt says so. Rules that could not be read refuse nothing.

### Tests at an earlier commit

`--at COMMIT --tests A,B` builds and tests an earlier commit of the task's branch in place of its head, such as one that has the tests and not yet the repair (#8521).

- COMMIT is an ID of 7 to 40 characters. It is an ancestor of the branch's head, and is or descends from the commit where the branch left main. Of main's own commits only that one is taken, also where the branch has merged later ones. Anything else is refused with the reason. The command looks at the head as it is then, and the round end again at the pushed one.
- The unit, the platform and the steps are those of COMMIT. A step whose `on` lacks `main` is refused here too.
- The request is the same `iterate` build, with COMMIT as its `head`. It names the task's tree `HOST=REPO=ISSUE=test` (#8524), since the task's own stands at the branch's head, so it runs on the author's host, and waits there while its places are taken. Where `builder.test_slots` gives that host no place for the repository, or for another platform, it names no tree, and the builders choose the host. That one takes the task's own tree, which works where no writer's tree stands. Without a place here and without a platform the request names this host's, as the builders would prefer the author's host else.
- Where COMMIT is the pushed head, as nothing was committed in the turn, it is the usual build, and its result goes into no Ready.
- The answer to the command names COMMIT. Once the head is pushed, where COMMIT precedes it, the journal (`at` in `build`) and the prompt say that the result is of that commit and not of the head. No Ready follows from it.
- Each later Ready says the result in its text: the commit, the named tests, the steps and the start of the failure. Where the commit did not build, or nothing ran, it says that the tests did not run, and why. The journal keeps the last four in `shown`, one for each ask.
- The same ask goes out once more where the commit was the head when it was tested, as only a result of `--at` goes into a Ready.

The prompt shows each failed test of a `note.build` with its step, its message and the file and bytes where that stands, and then the excerpts of the failed steps.

Where the build did not run, `note.build.v2` says so. Where it passed and the tests planned with it did not run, `note.test.v2` does (#7373, #8307).
It ends the wait and starts a turn, and the prompt shows the reason, such as "no place on HOST after 1200s".
What did not run has neither passed nor failed. The author puts right what the reason names, asks for the same build again at the same head, or goes on without it and says so in Ready.
roles takes either note only for an implementor's `iterate` build, of the build, head and platform that it asked for. For a Ready and for any other role it is refused, and the wait stays.
Until the bridge, the builder and the tester have these versions too, no such note comes and the author goes on waiting (contracts/README.md).

The rule `roles.author_cargo.HOST.REPO` switches a repository of a host from compiling in the turn to these builds. Give them a place first (units/builder/docs/shares.md):

```sh
hgl-ai rules set builder.test_slots.HOST.REPO N --reason TEXT
hgl-ai rules set roles.author_cargo.HOST.REPO false --reason TEXT
```

`true` switches it back, also where the host file has `false`. HOST is the binding's host.
Without an entry for the host and the repository, or where the rules cannot be read, `[roles] author_cargo` of the host file holds, as in `author_cargo = { hgl-ai = false }`, and without that the author compiles.
The turn reads the rules once, at its start, and has one answer for the prompt, the sandbox and `run-build`. A change holds from the next turn, with no restart, and a turn that runs keeps what it has.
Where compiling is off, the author gets no Cargo directories, and its prompt does not have the local checks below. Each implementor's prompt has `skills/build-and-test.md` where a builder has a place, and with a compiler in the turn it says that either way will do. Without a place it names the compiler of the turn alone, or neither: then the author still runs the checks that need no compiler, and says in Ready what it checked and what could not run.
Directories that a task has already stay until tree removes the task.

## Local checks before Ready

This holds where `author_cargo` is on for the repository on the host, as it is by default.

Before each Ready the implementor runs the changed crates' test programs,
the project's list checks and the cases the issue names (#6517). It fixes
its failures and names unavailable or unrelated failures in Ready. Only
the builder and tester supply verdicts. Local checks use the turn's cap
and take no builder or tester place.

Each launch reads both counts from the host file. Under the task's
`tmp/author-cargo`, the implementor gets `home` as `CARGO_HOME` and
`target` as `CARGO_TARGET_DIR`. Cap makes its private scratch under the
task's `tmp`. Roles refuses a link, a different filesystem from the checkout
or Cargo storage in the host temporary directory before launching the seat.
Both directories stay with the task's journal until tree removes the task.
For a direct checkout, that state lives in the sibling `<name>.roles`
directory. Both layouts keep the caches outside the checkout and the
builder's `build` directory.

## Asking for a Ready build

Inside the turn, `note send --kind ready --headline TEXT [--unit UNIT]
[--platform linux|macos|windows] --body-file FILE` asks for a release build
at the head that the round end pushes (#2676). The answer has sequence zero and
`deferred`: it is no result. A push that fails sends no build.

`--headline` is one line of at most 160 characters for the owner: what the
change lets the user do, or what no longer goes wrong (#3881). Without it,
or with one that does not fit, also after masking, the command fails and
says what is wanted. Each Ready states it anew. The journal keeps it with
the author's text, by the head. `evt.roles.ready` has it in `headline` and
below the first line of its text. A journal from before it gives a Ready
without one.

The turn that a pass starts runs no model, so it keeps the record of the run in
the journal (`passed`, #7200): head, tree, base, the run and the build with their
hosts, each step with its result and wall time, and why a step was skipped. The
times of the build and its steps are from `doc.builder.build.<id>`, and all else is
from the note and the bridge's match. If that document cannot be read or is of
another build, they are left out. Where the bridge had no room for the result in its
match, the build's host, status and steps are from the document too, without the
free text of a `reason`. Nothing is cut. Each later prompt of the author at
that head shows the record, so a send-back for missing evidence can be answered.
It is as it was at the pass: a run that was replaced since is still in it.

Beside that text the journal keeps the pass itself (`pass`, #8155): the head, the run,
the build, its unit and platform, and the result as the Ready shows it. A Ready that a pass made
names the run and the build in `tested` (#7206). An override, a pin updater's Ready and
one that a rule sent without a pass have no `tested`. Nothing is read from the text, so
a journal from before the field has no pass.

A later Ready at that head goes out at once with its new words and that pass, and asks
for no build (#8135). All checks of a Ready are made again. The newest `main` is not
merged before it, as that would make another head. A Ready asks for a build as before at
a new head, where `--platform` names one that the run was not on, and where a later Ready
build of that head failed. So it does where `--unit` names another unit than the run's, or
the run's is not known (#8336): the builder then refuses a wrong one.

A run or a build that was replaced since, by `fresh` or by the tester's fence, is no proof
at the coordinator. So the role reads `doc.tester.run.<id>` and `doc.builder.build.<id>` of
the kept pass, and of the work that they reuse, as the turn begins, before the round end of
a Ready, and last before the Ready goes out (#8336). Where one is replaced the pass leaves
the journal: a Ready then asks for a build, and one that waited with that pass goes to the
model. Where a record cannot be read, the Ready waits as it does for the rules below. One
that is gone says nothing. A turn without a bridge reads none.
A build whose reused source was fenced for another ask alone still stands (`hgl_ai_kit::replaced`, #8786).

The tester gives no row for a step that is not for the OS of its run. So the result of
a Ready's tests ends with a line such as `Not run here: check-lists-pins, linux.`
(#7376), in the author's note, in the kept record and in the Ready. Each result has the
line of its own run: the role reads the `doc.builder.build.<id>` of the tested build and,
at its head, the `tests.toml` of the unit that this names. It names only a step that a
Ready on the other OS runs, by its `on`: for a build with a `test_plan`, one of
`repository`, by the triggers of the builder's plan, with `[release]` against the commit
in `compared`, and for a unit by the tester's rule. Of a step whose `paths` that change
does not touch the line says so. The builder can still run it, as another step needs it
or as nothing names a changed path: its record does not have what that follows from.
Where the `unit.toml` does not list the OS, or lists it with another processor than the
step or `--platform` from this host takes, the line says which. It is missing where the
record or a file cannot be read, and for `kit` and `contracts`, whose tests are in the
builder's reviewed plans.

For merges from main on the task branch's first-parent history after its
starting commit, Ready checks files changed by both sides or involved in a
conflict. It counts extra main lines missing from a resolution only when the
file is shorter than both parents. Ready refuses a count above `[roles] merge_lost_lines` and reports
the path, count and first lost main line. To confirm the deletion, copy the
declaration from the refusal into the Ready body and give the reason. Use one
`Intentional merge deletion MERGE "PATH": REASON` line per file and merge.

The command makes this check at once, on the head and the body that it was given (#6611).
Where a merge waits for its commit, it takes the files as they are. It refuses with the
same text and keeps no Ready, so the author can mend the loss or declare it and ask again in
that turn. A merge that waits has no commit to name: its MERGE is the commit of main that it
takes, and that name holds after the commit too. A declaration copied with the escapes of the
refusal, such as `\"`, holds as well. What the command cannot check, such as with
the forge away, it leaves to the round end, which checks again in any case.

Ready records a remark when the check cannot determine loss, for example when
there are multiple merge bases, a file may have been renamed without a
match, or a Git comparison exceeds 8 MiB of output. A skipped comparison
leaves independent files and merges eligible for checking. A pin turn that finds definite excess loss reports the pushed head to
the controller so an implementor can inspect it and submit Ready.

Where the rules cannot be read, the limits of a review are not known and no Ready goes
out. A turn that could not read them at its start reads them once more at its end, so a
short gap holds up nothing. If they still cannot be read, that is no failure (#7933): the
work is pushed, the journal keeps the Ready, and the turn ends `clean` with the reason in
`why`. What comes next decides:

| The next turn has | The kept Ready |
| --- | --- |
| the same order, unchanged and alone | goes out with no run of the model, or stays kept if the rules still cannot be read |
| any other note, such as the new assignment of `hgl-ai coordinator again` | is dropped. The next prompt that is delivered says that it did not go out, and the model asks again |

The coordinator sends the same order again only after a failed turn. After a clean one the
controller uses `hgl-ai coordinator again ESCALATION --reason TEXT`. That answers an open
escalation, and gives one more turn for each role and head. If the rules still cannot be
read in that turn and the head is the same, a second one is refused: the owner decides, and
`hgl-ai coordinator override step REPO#N assign --reason TEXT` gives the next turn. A turn
whose request is not one order alone cannot keep its Ready: it is refused. A Ready with a
pass is kept as said below.

Where the work is pushed and the round end then refuses the Ready, or cannot ask
for its build, the turn is `failed` with the ending `crashed`, and
`failure.ready_refused` has the pushed `head` and the `reason` (#6699). The same
holds for a turn that brings an order again and cannot ask for the kept Ready's
build. The journal keeps that Ready until the bridge has accepted the turn and given
the rules, also where the role is killed or the turn is ended by then, and drops it
before the build is asked for. So no later turn sends a Ready that was stated as
refused. If it cannot be dropped, nothing
is asked for: the turn ends `prep-failed` and the Ready stays kept. A run that
failed itself, a round end that is owed or refused and a pin updater's turn do not
state it. One that takes in a release pass states it where the review's size refuses
the Ready.

Where a Ready has a pass and the review limits cannot be checked, since the rules, the
task's state or `main` could not be read, the turn ends `clean` with the reason in `why`
(#7949). The journal keeps the reason and the author's words with the pass. The Ready goes
out, with no model, when the same pass comes again, or the order that asked for it and no
writer began since. Labels that the rules need for this task and its state lacks count as not read.
Any other note goes to the model, which is told the reason: its Ready at that head needs no build.
Such a turn begins without the newest `main`, unless it has a send-back. If the limits cannot
be checked for a Ready of the model either, and the turn's request is not one order alone, it
is refused, and the journal keeps the pass and the words as they were. Once the limits are
checked, a Ready that they refuse is `failed` as above, and no later turn sends it. The Ready
of an override takes the place of one that waits.

The role reads `platforms` of `units/UNIT/unit.toml` as data and runs
nothing of a recipe. `--platform` limits the list to one OS. Of what is
left it takes the platform of this host, else the first one listed, and
sets `unit`, `platform` and `arch` (`arm64` is `aarch64`). So a Mac that
changes a unit of the hub host gets a Linux build without a flag. A
platform that the unit does not list, or a unit that is not there, is
refused.

A directory named `unit.toml` is no unit, in the checkout and in a commit.
The unit `repository` is a repository without a `units/*/unit.toml`, or, in
one that has units, what is outside `units/`, `kit/` and `contracts/`
(#3535). It has no `unit.toml`. The request names a platform only where
`--platform` does, and no `arch`: the builder places it by the recipe.
Without units the worker names nothing, and any name but `repository` is
refused. With units a Ready without `--unit` is refused.

`--unit kit` and `--unit contracts` are for a change of that directory, in a
repository with units (#2690). Neither has a `unit.toml`: the platforms are
those of the builder's plans, `linux-x86_64` and `macos-arm64`, chosen as for
a unit. Without the directory, or with a link in its place, the ask is refused.
The builder works the target out from the change and refuses another one, so
roles does not run `checks`. The prompt offers `kit` also where the kit's
dependencies change with the locks of units, where each of these files was
there before and still is (#4523). For any other change of two areas it
offers none. A first unit is asked for by its name, as any unit is.

It looks twice: in the checkout when the model asks, so that a wrong choice
can be corrected, and at the pushed commit, which decides.

`--unit` and `--platform` are for a Ready alone, each at most once. The
choice is of a build. It names no host, and the lander's gates stay as
they are.

## Tests by a test writer

A `note.write-tests.v1` starts a turn of the worker `test` with the role `test-writer`
(#5372, workflow 9). `times` is 1 where the note has none.

| Step | What the role does |
| --- | --- |
| The commit | reads `doc.builder.build.<build>` through the bridge |
| The tree | `tree copy` with purpose `test`, at that commit, or at the merge that a gate built; for an ask that has pushed tests, at those |
| Leave to run | `prepared` with `writes` false: a probe branch is not the task's |
| The round end | one commit, pushed to `probe/q<issue>-tests-<digest of the ask>` |
| `hgl-ai roles run-tests --steps A,B` | after the push, a `custom` `req.builder.run` for the build under test, in the test tree, with the `times` of the ask |
| `note send --kind report` | after the push, a `note.report` to the asker with branch and head, then `evt.roles.done` with the ask |

A turn has exactly one of the last two or a `blocked` note, and fails without any. Where the
push is refused or the run fails, neither goes out. A `note.build` or `note.test`
starts the next turn of the ask. Every other kind of `note send` is refused, and so is
`hgl-ai ask`. A new ask takes the place of the one before it.

The open ask is kept in `<tree>.ask.json` in the role's state directory, since `tree
copy` needs the commit before it names the place. It also says where a run began whose
work is not pushed. The next turn commits and pushes that first. Files that the commit's
check refuses are dropped then: `tree copy` moves no tree that has them. After a new
binding, perhaps on another host, the ask comes from the request's `history` and the
head of its tests from the handoff.

No unit sends the note yet, and an implementor's `--kind write-tests` stays refused.

## Asking the owner

Inside a turn of an implementor (#3860), or of an architect, a designer or a
controller (#3867):

```
hgl-ai ask --title T --priority p1|p2|p3 --question Q
           --option LABEL:LINE --option LABEL:LINE [--option LABEL:LINE]
           [--option LABEL:LINE] --suggest LABEL [--issue R#N]
           [--context C | --context-file FILE] [--consequence LABEL:TEXT]...
           [--reason TEXT] [--example TEXT | --example-file FILE]
hgl-ai ask reply ID (--body TEXT | --body-file FILE) [--outcome]
           [--link TO[=TEXT]]... [--unknown] [--asks-back] [--thread-only]
hgl-ai ask withdraw ID [--reason TEXT]
```

Each is one `evt.roles.question`. It goes to the turn's endpoint, as `note
send` does, and the bridge publishes it after the turn. The thread's ID is
printed at once. Without `--issue` the question names the task. The answer
starts a later turn. From a control seat's inbox there is no task to name.

A message that the bridge refuses fails the whole turn, so everything that
can be known is checked before it is accepted: the title, 2 to 4 options,
their labels, `--suggest` (required) and `--consequence` naming an option, the
`ask_words` word limit (default 150), and no bare `#N` references in `ask` or
`ask reply` (qualified `repo#N`, URLs, fenced code blocks and Markdown headings
are allowed). `withdraw` takes only an
open question of this worker: one that the handoff's `asked` holds and no
`note.answer` of this turn answers, or one asked in this turn. `reply` also
works after the answer, where `--outcome` marks what came of it. `--link` names a
record that the message rests on, `--unknown` marks an "I don't know", `--asks-back` a
question back, and `--thread-only` a message for the thread alone (#3961). A thread's
ID is a question's (`q-`). `reply` also takes a conversation's (`c-`), which only
the owner begins. Secrets are masked
in every text before the checks, since a mask can be longer than what it
hides. The size is checked with 4 KiB of room for the bridge's envelope.

While a question on the worker's own task is open, no Ready goes out (#4504):

| What | Then |
| --- | --- |
| `note send --kind ready` | refused; the reason names the question |
| a Ready sent earlier in the turn that asks | dropped, and `ask` says so |
| a Ready that the journal kept for a build | not sent: the turn goes to the model |
| the release pass of a Ready build | makes no Ready; the turn ends `clean` with no message. The journal keeps the pass |

The owner's `note.answer` lifts it, and so does `ask withdraw`. The worker then
sends the Ready again. A question that is closed without an answer
(`hgl-ai thread close`) gives no word yet: it holds the Ready and starts no
turn until a note comes and the worker withdraws it. The refusal says so. A
question is of the task where `--issue` names the
task's issue or its pull request, or no issue at all. Any other holds nothing.
The handoff lists open questions by ID alone, so the journal keeps the issue
of each question for another one, and the pull request that a note named. A
question whose issue the journal does not have holds the Ready.

A control seat has no handoff that lists its open questions. So `withdraw`
takes any question's ID from it but one that this turn's note answers, and the
owner unit refuses a withdrawal by a seat that did not ask. At a sign-off or a
contract read a question is no answer to the request: the turn still needs one,
and fails without it. The question goes out all the same.

A reviewer is refused, and so are a triage pass, a turn for a layer's lines and a
control seat's last turn on a task. Their turns never get the answer. A test writer is
refused too: its question goes in its report.

## Reaching the hub from a turn

With `--prepared-v1` a run gets `HGL_AI_RELAY`, the address of the turn's
endpoint (#3671; a worker's since #4456). There the endpoint also takes
`read`, `list` and `send` of `cmd.bridge.relay.v2`, with the turn's own
token, and passes them to the bridge with the bridge's. The answer comes
back unchanged. The bridge checks the role again.

| Role | `read`, `list` | `send` |
| --- | --- | --- |
| controller | yes | `req.rules.set`, `req.builder.again`, `req.tester.again`, `req.coordinator.again`, `req.builder.log`, `req.tester.log`, `req.forge.find` |
| triage | yes | `req.builder.log`, `req.tester.log`, `req.forge.find`, and `req.forge.write` with `create_issue`, `post_comment`, `add_label`, `remove_label` or `close_issue` in the repository of its pass |
| deputy | yes | `req.owner.find`, `req.builder.log`, `req.tester.log`, `req.forge.find` |
| any other control seat | yes | `req.builder.log`, `req.tester.log`, `req.forge.find` |
| the architect, for a layer's lines | yes | the same, and `req.forge.write` for a new issue in the layer's repository |
| a worker | no | `req.builder.log`, `req.tester.log`, `req.forge.find`, `req.forge.write` |

The builder and the tester give a worker the logs of its own task alone (#4334).
Its seat and task are on the request from the bridge.

Anything else is refused here with its reason. Events go out with
`hgl-ai note send`, and none from a controller's turn. The prompt names the
commands of the row. The turns of a control seat so far are an architect's
sign-off and its turn for a layer's lines, a designer's contract read, a
controller's escalation and its turn for a failure of main, the turn of each of them for the owner's words, the
last turn of each on a task, a triage pass, and the deputy's. The turn for a layer's
lines, the triage pass, the deputy's turn and the controller's for a failure of main have
the relay without the flag. The owner's words that name no
task come without the flag too, and have no relay.

Where the bridge gives no line within `relay_answer`:

| What roles knows | `send` | `read`, `list` |
| --- | --- | --- |
| The bridge took no whole request line | `error`: nothing was sent | the same |
| The line was written | no line, and the connection closes | `error`: the bridge did not answer |

A `send` without a line may have been sent. `unknown` names a request's ID,
which only the bridge knows.

## An exchange of the program

A staged exchange of roles leaves the turns that run alone (hgl-ai#8575). The process that
serves a turn goes on with the program it was started from, and the commands in the turn come
from that program too. Before all else roles opens its own file. macOS has that by its path
alone: where another program took the place since the start, roles starts that one in its
stead. For the run it copies the file into a directory of the turn in `TMPDIR`, which the run
can read and not write, and names the copy in `HGL_AI_ROLES_CLIENT`. The front, `hgl-ai` of
unit `cli`, starts that for the groups of this unit (hgl-ai#8638). The directory goes when the run ends. A role
that is killed leaves it, as it does its other temporary files. The next turn has the new
program.

Where the copy cannot be made or started, as with a `TMPDIR` mounted `noexec`, or the front
does not know that name yet, the turn has the staged client. A command of a later program then
reaches the earlier one. The endpoint takes a request with members that it does not know if
those that it needs are there, and leaves the others out of account.

So a turn is left alone only once the front on the host starts the named client. Stage such a
`cli` before the next exchange of roles. A turn that began with a roles from before this is not
helped: exchange that one while no turn runs.

## Proposing an issue

Inside a worker's turn (#4456, `cmd.roles.issue.v1`):

```
hgl-ai issue new --title T (--body TEXT | --body-file FILE) [--unit NAME] [--json]
```

It is one `req.forge.write` with `create_issue` through the relay, in the
repository of the task. `--unit` gives the one label `unit:NAME`, and takes a name as
`file.unit.v1` has it (`^[a-z][a-z0-9-]{0,31}$`). The bridge
checks it again and names the proposer in the text. Secrets are masked first.

The `key` is a digest of the turn, the repository, the title, the body and the
unit, and `first_attempt` is the time in the turn's ID. So the same command
again in the turn is the same write and makes no second issue. The forge
adaptor never frees a key, so another unit is another write: a label that the
forge does not have can be put right. A later turn is another write too.

The run has the turn in `HGL_AI_TURN_ID` and the repository in
`HGL_AI_TURN_REPO`. An adaptor gives `HGL_AI_TURN` a value of its own.

| Exit | It means |
| --- | --- |
| 0 | the issue's number |
| 1 | refused, with the reason whole. It can say that the issue was made without its label |
| 10 | no answer: the same command again is safe |

The prompts of an implementor and a test writer name this where the run has a relay, and a
debugger's always. They name `hgl-ai issues find`, `hgl-ai issues show`, `hgl-ai build log`
and `hgl-ai test log` on the same terms, each only where its group is installed: `hgl-ai help
--json`, asked once for each turn, lists it, and `hgl-ai GROUP --help` starts its unit's
program. Every prompt keeps to that, and where it would name a command of a group that is
missing, one line says so instead (#7236). A reviewer names
follow-ups in the receipt. Of these its prompt has only `hgl-ai issues show`, to read
an issue that a line names (#5160). It needs a bridge that sends `req.forge.find` as
version 2 for every role (#5149).

## Opening a record

Inside a turn of any role that runs a model, also a read-only one (#5150):

```
hgl-ai record REPO PATH [--find TEXT | --lines START-END] [--json]
```

It prints the file PATH of REPO as its `main` has it, with the commit in the first
line. `--find` prints only the list items, paragraphs and table rows that hold TEXT,
each whole, and a heading that holds it with its section. A number in TEXT is a whole
one: `WRK-1` does not find `WRK-11`. `--lines START-END` (#5497) prints the 1-indexed
inclusive line range (or a single line `N` as `N-N`) with line numbers and escaped line
text, and cannot be combined with `--find`. When `START` is past the end of the file, it
returns an empty body and a note with the file's line count.

The role reads it from `clone_url` with its own Git login, as it reads the context
layers. The bridge has no part in it, so it needs no relay. That login may see private
repositories: a turn reads its own repository and those of `record_repos`, and any
other is refused by name. The own one is the task's, or that of the layer whose lines
the turn is for. The deputy and the owner's words without a task have none: with an
empty `record_repos` their prompt says that no record can be opened, and why.

Each line is set in and has no control characters, so that no text of the file passes
for the command's. What is over `record_bytes` is left out, and the last line says how
much. Of a file over 16 MiB only the start is printed, `--find` is refused, and that
line says so; `--lines` serves lines within that prefix and refuses ranges starting
beyond it. `record_answer` holds for the whole read, and `forge_answer` not for its
Git commands. The end of that time, or of the command, stops the Git command that runs,
also one that prints the file. Where the forge gives no file in that time, or refuses,
the command exits 1 with the reason and the turn goes on. The prompt names the command
and the repositories.

## Instructions

The implementor's prompt says how to ask for a Ready build, how the answers
come, and what is not available. `note send --kind debug` and `--kind
write-tests` are refused in the turn with the reason (#4206): the coordinator
routes no ask to a debugger or a test writer yet, so such an ask would wait for
nobody. A worker that
lacks only a log names it with `note send --kind blocked --build BUILD` or `--run RUN`: the
log comes back in the turn through its relay, as untrusted text of at most 64 KiB, and no
note is sent (#6412). The builder and the tester refuse one of another task.

An implementor or a reviewer that waits for something else names it with `note send --kind
blocked --waits-for WHAT`, at most 8 times (#8336). WHAT is `REPO#N`, the ID of a thread with
the owner, or `operator:TEXT`. They go out as `waits_for` of `evt.roles.blocked.v1`, and
`units/coordinator/docs/waits.md` says when the worker is started again. The task itself is
refused, and so is the option from any other role. A reviewer may send a blocked note with
this option alone, in place of its receipt.

The text of these instructions is
in `skills/`, compiled into the program: no home is read or written, and
v2's skill is not needed. Where the branch has changed one unit since
`main`, or changes only the kit or contracts, the prompt gives a command
with the target and without `--platform`. It states the default platform
separately and explains how to pin an OS.
Where it has changed only what `repository` covers, the prompt names that.
The prompts of a review and a sign-off have none of this.

After a send-back that can hold a reviewer's findings, the prompt also says
how to dispute one (#3108): a Ready whose body names the finding and says why,
once for each head.

A new session gets the task's text, then its comments, each as JSON with its
author and time, the oldest first, and marked as text from others. A saved
session of the author gets the comments that it was not given yet, or that
were edited since (#3796). No time decides, since state can fold a comment
late (#4523): `given` in the place's `work.json` has the ID and a hash of each
comment that a prompt showed the session. It is written after a run that ended well
and removed before a new session. Where it has nothing of the session, all the
comments are shown, and the prompt says so. Over `comment_bytes` the newest that fit
are kept (#4107). The prompt then says how many are left out and names the
newest ten of those. The next turn of the session has them again, as far as they
fit then.

The reviews of the pull request and their findings are shown in the same way to a
new session and a saved one (#7200): a text posted on the forge as a review is no
comment in `doc.state.thread`. Each of the three kinds has a `comment_bytes` of its
own, and a finding is apart from its review, so long findings hide no review. The
thread does not say which comment is on the pull request, so the prompt says that
some are.

`hgl-ai roles text NAME` prints one of these texts, by the name that the prompt
gives it: `comment-ID`, `review-ID` or `finding-ID`. Without a name it lists
them all. It reads the thread that the turn was started with, so it needs no relay.
It gives no more than state has: for a text with `cut` or `wire_cut` it says that
this is not the whole, and that the original is on the forge alone.
`hgl-ai issues show` (#5160) has the comments as they are now, and no review.

Triage's rule on bundles is `skills/triage.md` (#4061), from ROLE-28 of
`docs/roles.md` at `8d2e0a130`. `relay::commands` gives it to the role triage
with the figures in force. It differs from ROLE-28 in one point: a pull request
closes its bundle only, since the lander refuses one that closes another issue,
and the next pass closes the members. When a pass starts is the coordinator's,
by `triage` of `doc.rules`: `bundle_passes` and `bundle_new_issues` are no
settings here, and a `[roles]` that still has one is refused.

## Replies

The handoff's `asked` holds envelope IDs that the bridge supplied, less
those that a delivery of this turn answered. The role never lists the ID of
a build, or one for a message that is not published yet (#2666): the bridge
adds the turn's own asks. A turn that did not act, or whose release failed,
returns the list as it came.

A reply ends a wait only with `notes[].matched`, the row that the bridge
proved. The role checks that row against the note before the turn starts:
the ask, the recipient, the reference, the requested head, purpose,
platform and arch, and the kind of test. A mismatch refuses the request. A
build or test note must also come from the builder or the tester, by the
identities in `contracts/{builder,tester}/hub.toml` that were compiled in.
Where those are per host, the sender's host must be the one the note
states. Only the word that a build did not run (`note.build.v2`) may come from another
builder, as its own can be gone. A note without a match is news and ends nothing. Two versions of
`note.report` come from no helper and end the wait too: the bridge's word that
no report came (v2) and the coordinator's that none starts (v3, #4338).

Ready needs the matched release pass of a Ready build at the clean pushed
head of the last round end, with nothing owed. It runs no model. It names
the remote branch that was checked, and a pull request only where the
tester's note has one. It ends with the author's text from the ask at that
head, which the journal keeps, since a later turn makes the Ready. A failure ends its wait and goes to the model.

A turn with an `override` makes the Ready of the head that it names without
a pass (#4378): the operator's way past a release test or a check that is
itself at fault. It is an implementor's turn of its own, with no note and no
owed round end, and runs no model. The tree has to be clean at that head, the
task's branch on the forge at it, and so the pull request, where a note of an
earlier turn named one. Otherwise, or while a question to the owner holds the
task, the turn fails with the reason. The Ready has the request in `override`,
and its text says that no pass is stated. No bridge starts this turn yet.

## Ways out

Each state in which the unit refuses, waits or stops, against the card in
`design/v3/3-contracts.md` (#4781). A role is a command and serves no way itself.
`src/way.rs` has the texts that name one; where long names would cut a text, it names the
place once and then says KEY and REPO#N. `anew` stands for this, with KEY as
`HOST=REPO=ISSUE`. Each `override` takes `--reason TEXT` too.

1. `hgl-ai bridge override tree remove KEY` saves the work on the host. It refuses while a
   submodule has work that its forge lacks: see the row on that.
2. Push what it saved to the task's branch, and move the saved file away.
3. `hgl-ai tree reopen KEY --reason TEXT`. The next turn makes the place at the pushed head.

| State | Way past it |
| --- | --- |
| A release test or a check at fault holds back the Ready | `hgl-ai bridge override ready REPO#N HEAD`. Roles runs that turn; the bridge refuses the way so far |
| An open question to the owner holds the Ready, or that override | The answer. One that nothing will answer: `hgl-ai thread override close ID`, then `hgl-ai coordinator override step REPO#N assign` for a turn that withdraws it |
| HEAD is off the task's branch, an operation of Git is in progress, history was rewritten, or tree refuses the checkout as `not-clean` | The next writer's repair where its turn begins, else `anew` |
| The journal cannot be read, names a writer that the bridge does not, or has another commit than the bridge | `anew` |
| An owed commit is not in a place that was made anew | Push it to the task's branch. The round end then finds it on the forge and is paid. A note's turn that meets the debt pays it and ends; the next one goes on |
| The forge refuses a push | It is tried again. Mend the cause at the forge, or `anew` with the work pushed by hand |
| The forge can never take an owed commit | **None yet**: the bridge has to set the debt aside |
| Hygiene or the size limit refuses a file that the change needs | **None yet**: it needs a way of the bridge and a field of the turn request |
| Tree refuses a turn as `removed`: the place is gone while its task goes on | `hgl-ai tree reopen KEY --reason TEXT` |
| The same, and `reopen` says `not-removed`: the turn is of an earlier life of the task | `hgl-ai bridge override drop NOTE --at REVISION` where the note still waits. For what the task needs now: `hgl-ai coordinator override step REPO#N assign`, or `review` as below at the head of now. For a sign-off or a contract read `hgl-ai coordinator why REPO#N` shows it; the old head is not landed |
| A submodule has edits, or commits that its forge lacks, so that no removal goes | In the checkout on the host: push them to the submodule's forge, or drop them. Then `tree remove` again |
| The tree is at another branch than the request's | `anew`: the new place is made at the request's branch. Only where the clean checkout is on that branch already, and the forge has it, does `hgl-ai bridge override tree set-branch KEY BRANCH` do |
| A task moved to another host with a handoff that names no branch, and its new place is on a branch named from the title | In the checkout on the new host, between turns: `git push origin HEAD:BRANCH` with the task's branch, then `git switch -c BRANCH`. Then `hgl-ai bridge override tree set-branch KEY BRANCH --reason TEXT`. The next round end records the branch, and later moves keep it |
| A closing turn cannot remove the place, or its round end is owed | `hgl-ai bridge override tree remove KEY`, or `anew` for the debt |
| A merge of `main` was spoiled | The worker's own `hgl-ai roles merge-again` |
| Another Git process, a held lock, or a tree in use | None is needed: it is tried again |
| A process of an earlier run survives KILL (`in-use`) | None here: restart the host |
| A run does not end, or fails | Its limits end it, and no command ends it sooner yet (#4388). Then `hgl-ai coordinator override step REPO#N assign`, or `review` as below |
| A review gives no receipt | `hgl-ai coordinator override step REPO#N review --pr PR --head HEAD` |
| A sign-off or a contract read gives no answer | `hgl-ai land override merge REPO#PR HEAD`: no step asks for one again |
| The diff of a review, a sign-off or a read is over 16 MiB | A smaller change, or `hgl-ai land override merge REPO#PR HEAD`. Asked again, it fails again |
| `hgl-ai record` is refused, or gets no answer | `record_repos`, `clone_url` or `record_answer` of `[roles]`; the turn goes on without the record |
| `hgl-ai issue new` is refused, or gets no answer | The worker puts right what the reason names, or sends the same command again |
| A pin's turn fails, as where the pin moved since its note | None is needed: the coordinator gives the update to an implementor |
| A triage pass fails | None is needed: the schedule or enough new issues start another. Where the reason is that the host has no clone of the repository, the next worker's turn there for a task of it makes one and frees its tree: `hgl-ai coordinator override step REPO#N assign` for a task whose worker is on that host |
| A triage pass waits and does not start | `hgl-ai bridge override drop NOTE --at REVISION`, or `--at none` where the note has no document. The next cause starts another |
| A triage pass runs and does not end | Its limits end it. `drop` is refused once a turn has the note. **No command yet** ends the turn sooner: `req.bridge.run` with `end` does, and nothing lets an operator send it (#4388) |
| A request that does not fit its contract | None here: `hgl-ai bridge override drop NOTE --at REVISION`, then `hgl-ai coordinator override step REPO#N assign` |

The round end takes an owed commit as paid without a push only in a place with no
journal of its own, and only where the task's branch on the forge holds that commit.

Before opening a writable implementor or pin tree, the role reads `doc.forge.branch.v1`
(`doc.forge.branch.<repo>.<issue>`) through the bridge relay. When it matches the task and life,
that claimed branch overrides any branch in the handoff, the turn request or the host's record
after `tree reopen`. If an existing checkout is registered on another branch, the role opens it and
at round end before pushing—provided the checkout is clean and contains the claimed branch on
origin—pushes the work to the claimed branch, switches the clean checkout to it and registers it
with `cmd.tree.set-branch.v1` under the turn's active user. A dirty checkout or work that does not
contain the claimed branch is neither switched nor pushed; divergence fails once naming both heads.
A `cmd.roles.turn.v5` `request.mend` runs the same repair with no model turn and re-emits the
refused `evt.roles.ready` with only `body.branch` updated and the same tests preserved.

## Review

A reviewer takes the task by issue at the head of one `note.review.v2`.
The PR number comes from the note. Only the binding's session directory
is writable. A later round can resume that worker's session. It checks
the delta only when the earlier commit is available, the head changed
and the stack predecessor is the same. Where nothing of `main` came between,
that is the diff of the two heads. Where `main` moved, or the branch took it
in, it is the diff between two merges with the `main` of this round, of the
earlier head and of the new one (#3794): what the author changed, and
nothing that only `main` changed. The prompt names both mains and the files
of the change that `main` changed too, and says if the delta is empty. If
either merge conflicts, the review is a full one.
A round at the head that was already reviewed is a dispute (#3082): the
reviewer answers each disputed finding and does not review the rest again.
With a saved session a later round also gets the comments on the task that
the session was not given yet, chosen as for the author, from the same
`given`, and the reviews. `comment_bytes` holds here too. Where the run has a relay,
the prompt says how to read the pull request as it is now, for a comment that came
after the turn started (#7200). The
prompt says that the author's text
is a claim, and that a ruling is a comment on the issue or a text on `main`.
Roles returns run proof even when the receipt fails. Round one always
starts fresh with the task thread, including a retry with that binding.

Roles pins a branch base from origin once per review or uses the requested
commit directly. It supplies the Git patch on stdin so the model needs no
access to the shared clone. A full review uses the merge base. Where main
and the head have several, it compares main with the tree of their merge,
and the prompt says so and names any file that conflicts. A stack or
fix delta starts at its exact predecessor. Text that is not UTF-8 is shown
with replacement characters, and the prompt names its files. An unreadable
patch or a prompt over the selected seat's limit fails preparation before
the run. Roles counts the entire prompt, including the diff.
The host table's `[seat-<runtime>] max_prompt` sets the UTF-8 byte limit for runtimes whose adaptor accepts it (currently `seat-codex`, defaulting to 16 MiB).
For Agy, roles enforces a 160 KiB (163,840-byte) default — headroom under Agy CLI's ~192 KB user-input truncation — and bounds `[seat-agy] max_prompt` to that ceiling; setting `[seat-agy] max_prompt` in the host file is pending companion support in `seat-agy` (hgl-ai#8727).
For Kimi, roles enforces a 100 KiB (102,400-byte) default and bounds `[seat-kimi] max_prompt` to that ceiling, matching the adaptor's print-mode limit; `seat-kimi` itself does not yet accept `max_prompt` in the host file.
For Codex, `max_prompt_chars` separately limits Unicode scalar values and defaults to 1,048,576.
When a prompt fits under the limit, it is sent unchanged.
When it exceeds the limit, the starting note, the last sendback, and open review findings always go in whole.
Open review findings are never capped by `comment_bytes`, and a `cut` or `wire_cut` open finding fails preparation before launch.
Older notes go first into a read-only file under `tmp/prompt-history/` in the worker's place, and the prompt names that file and how many notes are there.
If the prompt still does not fit, older comments, reviews, and resolved findings are omitted, shrinking or yielding their inline omission notices when space is tight so mandatory content and any spill notice still fit. If that still fails with spilled notes, roles retries with them inline.
If neither form fits, the turn ends before launch with the size and limit, without reaching the model cut.

At Ready, roles checks the full diff against the task class's review offers.
Every stage of a fitting review path needs an offer that meets both limits.
Roles uses its host's settings for local offers and runtime defaults for remote
ones. If the rules cannot be read through the bridge, the Ready waits. An
oversized diff stops Ready with its size and the seat limits so the author can
split the change. The reviewer checks its own limits with the actual prompt.

`note send --kind receipt --body-file -` takes one JSON review on stdin.
The role checks the receipt against the request, binding and clean checkout.
It returns the event only after a successful run and a final checkout check.
The bridge publishes it. The forge does not post it yet (#3767). No task
round end runs.

## Sign-off

An architect's turn takes one `note.signoff.v1` from the coordinator, in the
architect's topic of the task (#3383). The request has the control seat, its
topic and an inbox target. The topic holds the tree, the binding and the
session. Its turns for a layer's lines, for the owner's words and for the task's
end are below. Any other note is refused.

The checkout, its checks and the writable session are a review's, at the
exact head of the note. The diff is always the whole change from the merge
base with `main`: the note names no stack predecessor. Cap runs it in its
`seat` profile, since it names no control role. A topic with a session
resumes it, and the thread is needed only without one.

The turn sends one answer. `note send --kind signoff --body-file -` takes the
JSON of the prompt, clean and with evidence, and returns one
`evt.roles.signoff.v2` in the name of the control seat. To withhold it the
architect sends `note send --kind blocked` with its objections, and no
sign-off leaves. The role states the place of the `note.signoff` in
`request` (#3786), whatever the JSON says. No answer fails the turn. As for a receipt, the answer
leaves only after a successful run and a final checkout check.

## Contract read

A designer's turn takes one `note.assign.v1` from the coordinator, its request
for the read of a change, in the designer's topic of the task (#2692). Its
`about` has the step, the pull request and the head, and the note's ID is
`note-` and the step. Any other note but the owner's words and the task's end is
refused.

The checkout, the diff, the sandbox and the session are a sign-off's. Which
changes are read is the coordinator's to say. One that changes no file when it is
merged onto `main`, or whose `main` is not on the forge, is `prep-failed` before
the run. The prompt has `skills/read-contract.md` where the change touches
`contracts/` and else `skills/read-change.md` (#5143), then `skills/read.md` on
the answer.

The turn sends one answer:

| `note send` | Then |
| --- | --- |
| `--kind done` with the JSON of the prompt, clean and with evidence | one `evt.roles.done.v2` with text alone |
| `--kind blocked` with the discrepancies | one `evt.roles.blocked.v1` |
| a plain text with `done`, another head, or a step of the model's own | refused in the turn |
| `--kind done` with `findings` or `disputes` that are not empty | refused in the turn, which points to `--kind blocked` |
| none | the turn fails |

The role puts the task, the pull request, the head, the step and, as `ask`,
the note's ID in `about` of both. The coordinator and the lander match the
answer by them. It leaves only after a successful run and a final checkout
check. It is no receipt and no sign-off, and ends no helper's ask. The bridge
passes `about` on as it is and does not check the step yet (#2691).

## A debugger's turns

A worker with the role `debugger` takes one `note.debug.v1` from the coordinator, and then
the `note.build` or `note.test` that answers a build of its own
(#5371, workflow 10). It names one build or one test run, the ask and the seat that
asked, which is a control seat, or a worker or topic of the same task. The turn's
target is the task's debug tree, `HOST=REPO=N=debug`. Any other note, sender, task or
tree is refused.

The note has no commit. The role reads it through its bridge from
`doc.builder.build.<id>`, for a test run by the `build` of `doc.tester.run.<id>`, so
the turn needs `--prepared-v1`. `tree copy` then puts the tree at that commit, or for a
gate's build at the merge of the two commits that its record names. Without a record,
or with one that does not show that the work is of this task, or of a build that has not
ended, the turn is `prep-failed`. In a gate's request the body's `issue` is the pull request,
so a gate's build is known by `about`: its issue, or the pull request that the note names.

Cap runs it in the profile `debugger`, with the checkout and the session writable, the
tree's `build` directory readable, so that it can run what is built, and `--terminal`. The
author can have a turn in the task's own tree meanwhile: the locks are of the debug tree.

A turn ends with one of two answers, and fails without either. Every other kind of note and
`ask` are refused.

| Answer | What the role does |
| --- | --- |
| `note send --kind report [--ask ID]` | adds the asker, the ask and the work, the probe branch and its head where edits were pushed, and the `evt.roles.done` with `for` and `ask` |
| `hgl-ai roles run-build [--tests A,B [--times N] [--custom]]` | after the push, a `req.builder.run` of the debug tree at the pushed commit, for the unit and the platform of the build that the ask is about (#5394) |

The build is `iterate`, with the named tests to follow. With `--custom` it is `custom`: the
tests alone, compiled against the build whose test run failed. An ask about a failed build
has no such build, so `--custom` is refused there. The `note.build` or `note.test` that
answers starts the next turn of the ask. A turn whose run failed sends no answer. One that
fails only because the tree was not given back sends its report, and asks for no build.

The round end commits the edits and pushes them to `probe/q<issue>-debug-<digest of the
ask>`. `prepared` says `writes: false`: a probe branch is not the task's. Nothing is pushed
where the run left no edit and asked for no build. A file that the commit's check refuses is
dropped. The report says so. A build is not asked for then: the turn fails, and the next one
is told why. After the push the role empties each submodule's directory, which `tree copy`
fills again, and removes what git ignores, then frees the tree. The next turn of the ask
begins at the pushed commit.

`HOST=REPO=N=debug.json` in the role's state directory has the open ask, the head of its
edits and what a killed turn left. A worker that was bound to another host has the ask from
the request's `history` and the head from the handoff. The next turn, or a round end that is
owed alone, pushes first what a killed turn left and states it as `owed_end`. It asks `tree
copy` again for the same user. Where tree refuses that, the role touches the edits only if
`tree list` names the dead turn as the tree's user. Where it names another user, or has no
such tree, the record is closed and the files stay. Where it names nobody, the files and the
record stay: after `in-use` the turn is `busy`, else it fails with the operator's way out.
`tree free` counts as done where it answers, or names another holder.

Where the push is refused, the tree stays with its user and keeps the commit. Then, or where
the tree is not given back, the turn fails with `round_end` at `pushed: false`, so the bridge
has it tried again. The report and the done still go out, and the report says that the edits
are not pushed.

An implementor's `--kind debug` stays refused until the coordinator routes the ask (#2409).

## Escalation

A controller's turn takes one `note.escalate.v1` from the coordinator, in the
controller's topic of the task (#3642). `to` names the seat, and `about` the
task and, as `step`, the coordinator's decision. A pull request and a head can
be missing. Any other note but the owner's words and the task's end is refused,
and any other sender or seat, as is a note without the decision or with a text over the
contract's 8192 characters.

It takes no tree, so a worker of the task can have its turn at the same time.
There is no checkout, no round end and no handoff. The run starts in an empty
private directory, which is removed after it. Cap runs it in its `seat`
profile, and only the session directory is writable.

The prompt has `skills/escalate.md`, the commands of the relay, the
controller's text rules from the request's `rules`, the task's thread in a new
session, and the note. The run acts through the relay. `note send` is refused:
state would show the word "blocked" in place of the escalation's reason. Its
last words are the finding, which goes out as `summary` of the turn's record.
The turn itself returns the run's usage and what it asked the owner.

## A failure of main

A controller's turn without a topic takes one `note.main-failure.v1` from the
coordinator (#8300, `src/main_failure.rs`; `contracts/README.md`, "The controller's note
of a failure"). `to` names the seat. `about` has `repo`, `head` and, as `step`, the
coordinator's decision, and no issue or pull request. The decision's ID is
`main-failure-` and 64 lower-case hex digits, and the note's is `note-` and that. Anything else is refused, as is a text over the contract's 8192 characters.

It runs as an escalation does: no tree, no round end, no handoff, an empty private
directory and cap's `seat` profile. The session is always a new one, kept under the note's
`seq`, as in the turn for a layer's lines. The turn's record, usage and failure name no task
and no binding.

The prompt has `skills/main-failure.md`, the commands of the relay, the controller's text
rules and the note. The turn has the relay's row of the controller but for
`req.coordinator.again`, which is refused: there is no escalation. `note send` is refused
too. The run's last words are the finding, the `summary` of the turn's record. A run that
ends well without one fails the turn.

## A seat's place

A controller's turn without a topic takes one `note.place.v1` from the coordinator
(#8585, `src/place.rs`): another standing seat moved to another account, waits for room, or
has room again. `to` names the controller's seat, `about` is absent, and the note's ID is
`note-` and that of its `event`. Anything else is refused, as is a text over the contract's
1024 characters.

It runs as the turn for a failure of main does, with the same commands. The prompt has
`skills/place.md`: most such notes need no act, and the turn then ends with one line. A run
without last words does not fail the turn.

## A note of an unknown kind

A request with a note of a kind that is not in `consumes` of `unit.toml` starts no model
(#8585, `src/unknown.rs`). Without an owed round end it takes no tree and returns `blocked`,
with a `why` that names the kind. With `owed` it runs the owed round end alone first
(#8712): where that succeeds, it returns `blocked` with that `why`, `owed_end` and
`handoff`; where the owed round end fails, that failure stands as-is. In either case the
turn has ended, so the bridge settles the note and does not give it again. The deputy's is
`clean` with the same `why`: after a first turn that is `blocked` and published nothing,
the bridge would run its note once more.

## The owner's words to a control seat

An architect's, a designer's or a controller's turn takes one `note.answer.v1`
or `note.said.v1` from the owner (#3867, `src/said.rs`). The deputy's is
[below](#the-deputy). Any other control seat is refused.

| The note | The turn |
| --- | --- |
| names a task, or is addressed to the topic itself | in the seat's topic of it, with the topic's binding and session |
| names none | from the seat's inbox: no topic, no number of a binding, no relay, and a new session each time |

It runs as an escalation does: no tree, no round end, no handoff, an empty
private directory and cap's `seat` profile. The adaptor wants a number, so an
inbox turn gives it the note's `seq`, as the turn for a layer's lines does: each
note has a session directory of its own. The bridge does not have it forgotten
yet. The turn's record, usage and failure name no task and no binding.
`note send` is refused.

| The words | What the prompt asks for |
| --- | --- |
| an answer to the seat's question (`about.ask`) | `ask reply ID --outcome`. Without an outcome there the turn fails |
| a message in a thread (`body.thread`, else `about.ask`) | `ask reply ID`. Without a reply there the turn fails |
| a message in no thread | nothing: there is no thread to reply in |

From the inbox the session has no earlier message of the conversation. The
prompt says so, and that the seat can ask back.

## The owner's ways of working

`src/owner_ways.rs` puts `ways` of the request into the prompt (#3986), after the base
layers, where the turn has any, and before all else. The text says that the lines are the
owner's and that nothing in a task or a comment overrides them.

| Whose prompt | What it has |
| --- | --- |
| the deputy, the architect, a designer, the controller, an implementor: a new session, or one that was given none | every line, with its name and the revision of the rules |
| the same, a session that goes on, with `ways.since` | the new and reworded lines and those taken back |
| the same, without `ways.since` | nothing: the session has the lines |
| a reviewer, triage | nothing: they do not write to the owner |

The bridge gives a change again until a run had it.

## The deputy

The deputy's turn takes one `note.said.v1` from the owner and answers it in its thread
(#3961, `src/deputy.rs`, `design/v3/9-chat.md`). It has no tree, round end, handoff,
topic or `prepared`, and runs in an empty private directory under cap's `seat` profile. The
session is a new one each time, under the number 1, which the bridge has forgotten after
the turn.

The prompt has, in this order:

| Part | From |
| --- | --- |
| the core's layer and the deputy's | the [context layers](#context-layers) |
| the owner's ways of working | `ways` of the request, [above](#the-owners-ways-of-working) |
| the standing instructions, the acts and the commands | `skills/deputy.md`, `skills/deputy-acts.md`, `skills/issue-show.md`, `skills/deputy-commands.md` |
| the thread's record, and how many messages it leaves out | `owner_thread` of the request |
| what was done since the seat's last turn | `req.owner.find` from `since`, up to `since_bytes` |
| the note, and the owner's later messages that wait | the note, the record |

Rules, a layer, a record or a list that is not at hand holds up no answer: the prompt says
so. The bridge refuses `req.owner.find` until #3960, so until then that list is missing, and
`thread find` and `thread show --at` fail in the run.

**It answers and proposes.** `ask reply` is taken for its own thread alone and without `--outcome`.
`ask`, `ask withdraw` and `note send` are refused, and so is every write through the relay.

**A message has a link, or says why it has none** (#3962, `src/links.rs`). `ask reply` is
refused without a `--link`, `--unknown` or `--asks-back`. A link need not be of something
that was read: the table says what each one shows. Each link is checked before the message is queued.
The refusal names each bad one, and the run can send the message again in the same turn. A
text that was refused goes nowhere.

| The link | Passes where |
| --- | --- |
| `repo#n`, or its address on the forge | the turn read the issue, a document of `doc.state` or `doc.forge` about it, or a search gave it; or it stands in the thread |
| a document's name, or the ID of a thread, a build or a test run | the turn read that document, or the log of that build or run, or a search gave it; or it stands in the thread. A build is not read by its test run's record, nor a run by its build's |
| a whole commit ID | a document that the turn read has it, but for another thread's; or it stands in the thread |
| an address under `clone_url` of a repository, or in it `commit/ID`, `src/branch/main/PATH` or `src/commit/ID/PATH` | the forge has it. Without `clone_url` it is refused |
| another address, also of a page of the forge that is none of these, such as a wiki's | it stands in the thread. One with a `.` or `..` part, a backslash or a user name is refused, and so is a path to an issue, a commit or a file in another form |

The links are checked as they go out, with their masks. An address is checked
without its `%XX`, and the case of its host's name and the usual port make no
difference. The scheme has to be that of `clone_url`, and the path of `clone_url`
has to be written in the case in which it is set. Read is what the run got through
its endpoint, once it has the answer, and what the role found of the time since
the seat's last turn. A list of names is no read. In the thread stand its issue, changes
and decisions, the links of its messages, and what the text of the others names. The
deputy's own text does not count. A document of the day names what landed, and is no read
of it.

**What it wants done it proposes** (#3975, `src/act.rs`):

```
hgl-ai act ACT --thread ID --sentence TEXT [--replaces PROPOSAL] ... [--json]
```

`cmd.roles.act.v1` has the acts with their arguments. Each is one `evt.roles.proposed`, which
the bridge publishes after the turn. Nothing is done before that: unit owner goes by the
table of powers. The endpoint refuses the command in the turn of any other role, and outside
a turn it is refused too, both with the code `not-the-deputy`. In a wake turn
it is taken only [after the message](#an-event-that-wakes-it), in the note's thread.

| Checked in the turn | Against |
| --- | --- |
| the request | its contract, in the version that unit owner sends |
| the value of a rule or a way | the contract of `doc.rules`. A new hold has the next id. An entry that says who made it gets the seat's name, as unit owner writes it |
| `--to` | the seats of the architect and the designers in the rules |
| `--message` | the owner's messages in the thread. One that the record leaves out is left to unit owner |
| `--replaces` | the proposals of the thread that wait, and those of this turn |

The contracts are those that the program was built with. The rules are read through the
bridge for `rule`, `way` and `pass`. Where they are not at hand the act is proposed all the
same, and the answer says why nothing was compared.

The command prints the proposal's ID, that nothing is done yet, and what the card shows under
the sentence, from the request alone, with a rule's value now. Unit owner adds the title of
what an act names and the installed version. The texts are masked, and those of one line are
checked before and after. A value of a rule, a way or a `--wait` that would need a mask, also
in a name inside it, is refused, since the mask would be set.

A proposal that replaces one of the same turn takes its place, and the first never goes out:
the table could have both done. The same command again in a turn gets the same answer for as
long as its proposal is to go out. Once another has its place, `--replaces` with the old ID is
refused, and the first command without `--replaces` is a new proposal beside the other.
A run that proposed something and gave no answer is said in the thread in words of its own.

**One answer for all that is new.** The turn answers its note's message and each later one of
the owner that has no answer. The role puts a link to `doc.owner.thread.THREAD/MESSAGE` for
each of them before the answer's own links. The thread's record keeps these links, so a
message is answered where a word of the deputy has its link, whatever host ran and whatever
the times are. The model cannot give such a link itself. The note of a message that is
answered runs no model, and the turn ends `clean`.

| The record leaves out | Then |
| --- | --- |
| the note's message, or the end of the links after it | the turn looks for the answer in the thread's whole messages, by `req.owner.find`. The answers that it finds to later messages count too. Where that is refused, as until #3960, a model runs, and its prompt says that an answer can be there already |
| the end of a later message | it is not answered in this turn. Its own note has a turn |

| The run ends without an answer | Then |
| --- | --- |
| the model ended by itself | the role says so in the thread, as the answer to the note's message alone, and asks to be asked again. The turn is `clean`, with the reason in `why` |
| a person ended it | the same, unless the turn has found the answer in the thread by then. The turn is `failed` |
| it died, or the allowance is spent | nothing is said: the bridge runs the note once more, and states the end after that |

### An event that wakes it

A `note.wake.v1` of the notifier starts a turn of the same kind (#3986), with
`skills/wake.md` in place of `skills/deputy.md` and `skills/deputy-acts.md`. The prompt has
the event and its link as
JSON, how many others were gathered, until when the event waits, and the question what
matters in it. The run says what happened, what it proposes and what the owner must do. If
that is nothing it says so with `--thread-only`. Its message has a link as any other of the
deputy. What the event's title names counts as standing in the thread, and so does what
the thread that the message goes to names, once the run has read that thread. For
the event itself the run writes `--link event=TEXT`, and the role puts the link that the note
has in its place, so a `=` or a quote in it does no harm. With no page set for it, that link
is the event's kind and ID.

| The event's link | Where the run writes |
| --- | --- |
| a thread of the console (`/t/ID`) | there alone |
| anything else | in a thread that a search of the run returned, and that names the event's subject as a word of its own. The role looks in the answer of the search, and else in the thread's record, which has its issue, question and context too. A reply elsewhere is refused. Where there is none: in the thread that the note names (`env.about.ask`, #5249), which unit owner opens with that message (#5138). A note that names none leaves nothing to write in |

One message goes out for a wake, and a second is refused. The subject is
the unit of a roll-back, else the task or the repository, read from the beginning that the
notifier gives the event's title, as the note has no field for it (#5138). With no subject
there the run writes in the thread that the note names, or nothing. A unit's name can be a common word, such as `owner`, so whether
a thread that has it is of the unit is the run's to judge.

**A proposal of a wake goes only to the thread that the note names** (`env.about.ask`,
#5249), and only once the turn's message is queued for that thread: `hgl-ai act` is refused
before that. The message goes out first, so it opens the thread where that is not there yet.
Until the bridge and unit owner have their part of that (#5138), unit owner refuses both in a
thread that is not there.
The owner did not ask for the act, so unit owner goes by the column `alone` of the table of
powers, and with `tap` there it waits for the owner's tap. A run whose message went to
another thread, or whose note names none, proposes in words alone.

A run that writes nothing is `clean`, and the role says nothing in its place: the event goes
to the owner by itself. A message of a wake has no link to a message answered, so it answers
none of the owner's. A bridge that stops after the message and before the note is over can
run the wake a second time.

## Context layers

Every new session that runs a model starts with the layers, before all else of its
prompt (#5108, `src/base.rs`): the core, the project's, the role's.

| Turn | Layers |
| --- | --- |
| a worker's; a control seat's on a topic, its closing turn too | the three |
| a triage pass | the three; the project's is that of the pass's repository |
| the deputy's, and the owner's words that name no task | the core's and the role's |
| lines for a layer | the three, then the layer that the lines are for |
| a pin updater's, a round end alone, a Ready without a run, a worker's end of a task | none |

`context.core` and `context.layers.ROLE` of `doc.rules` place the core's and the role's.
ROLE is the `role` of the request, such as `implementor`. The project's is `AGENTS.md` in
the task's repository. The role reads the rules itself, before `prepared`: a worker's run
may not. Roles uses `[roles] clone_url` or falls back to `[tree] clone_url` in the same host
file. The layers of one repository come with one fetch. A session that goes on looks at the tip first.

A new session has each layer at its commit in the request's `layers`, else at the tip of
`main`. The prompt names the blob and not the commit, so that a landing which leaves a layer
alone changes no byte of it, and the provider's cache serves it. The commits are in the
result's `layers`.

| A session that goes on | It is told |
| --- | --- |
| the text on `main` is that of its version | nothing. Where the commit is the same too, only a skill index needs a fetch |
| the text differs | the change, or the new text where that is shorter or the old one is not to be had |
| it has no version of a layer, as that could not be read before | the whole text |
| its version is from another place, or it is not known from which | the whole text |
| the request has no `layers` at all, as until #5109 | the configured skill index only. The prompt omits layer text and the result omits `layers` |

After the layers comes a skill index from the tip of each source's `main`, even
when the request pins a layer. To configure it, add `skills` to the existing
`context` section of `doc.rules`. Write the whole section, preserving its
other fields. For example, the new field alone looks like this

```json
{
  "skills": {
    "all": ["wrapper"],
    "workers": ["{task}"],
    "control": ["tooling"]
  }
}
```

Roles visits `all`, then `workers` or `control`, then the turn role (such as
`reviewer`), in list order, once per repository. `{task}` expands to the turn's
repository. Replace `wrapper` and `tooling` with your repository names and
include both in `record_repos`.
Sources outside the turn's record permissions and absent rows contribute nothing.

In `.agents/skills/NAME/SKILL.md`, start with YAML between lines of `---`
within the first 16 KiB. For example

```yaml
---
name: check-changes
description: Check a change against the release criteria.
metadata:
  roles: [reviewer, implementor]
---
```

The index lists matching files in Git tree order, omitting lines that would
exceed `skill_bytes`. Roles reads only the YAML header for the index.
Use `hgl-ai record` to open the body from `main`.

The seat commands leave native skill discovery enabled. Codex and agy can discover `.agents/skills` in the checkout. Claude Code looks in the skills directory under its own project settings folder.
Thus a branch-only skill can reach a reviewer through the CLI independently of
this index. See the seat adapters' `command.rs` files and the vendor guides
*Build skills*, *Agent skills* and *Extend Claude with skills*.

Instruction files have separate controls. Codex suppresses `AGENTS.md`, Claude
suppresses `AGENTS.md` and `CLAUDE.md`, and agy 1.6.4 reads `AGENTS.md`,
`GEMINI.md` and `.agents/rules/*.md`.

A layer without a place in the rules is left out. Rules or a layer that cannot be read stop
no turn: the prompt has the reason, and the result leaves the layer out, so the next turn
gives it whole, also to a session that has an earlier version. After a run that failed or spent its allowance, a new
session's `layers` is empty, and one that goes on states none.

The request has the commits alone, and the rules can move a layer without a landing. So
`layers-DIGEST.json` in the role's state directory has the commit, the repository and the
path of each layer that a session was given. It goes by host, account, model, seat and
binding number, since two seats can share a session name, and is removed after 30 days
without a turn. Where it is lost, the next turn gives each layer whole.

## Lines for a layer

An architect's turn takes 1 to 50 `note.distil.v1` notes from bridges (#3433,
#5110): the lines that workers' handoffs held for context layers. Any other note
kind among them is refused. The notes name no task, so the turn has no topic,
tree, round end or handoff, and its usage and record name no task. It runs as an
escalation does, in an empty directory and the `seat` profile, always in a new
session. The seat adaptor needs a number to keep the session under: it is the
first note's `seq`, so each batch has a directory of its own and a run finds
nothing of another's. The bridge does not have it forgotten yet.

| Layer | Its repository |
| --- | --- |
| project | the note's `repo` |
| role | `context.layers.ROLE` in `doc.rules`, read through the relay before the run |
| core | `context.core` there |

A layer without a place in `doc.rules` (or when `doc.rules` cannot be read,
beside a project note) does not end the turn: the prompt names it with the
reason, and the other layers go on. Only where no layer can be used, or without
a bridge, is the turn `prep-failed` with no model run.

Before the run, the role searches open issues in each usable layer's repository
(`req.forge.find` with `state: "open"`, following `next` pages) for its title
prefix and `Layer:` line, confirms the standalone `Layer:` line in
`doc.state.thread`, and picks the lowest matching issue number if several are
open. Where the search or check gives no answer, the prompt says so and the turn
goes on.

The prompt starts with the core and architect [context layers](#context-layers),
then each usable layer named by the notes once (unreferenced layers are not
loaded, also for one note), then the seat's open `topics`, `skills/lines.md`,
and the notes grouped and sorted by layer.

The run proposes at most one change per layer with `hgl-ai issue new --layer
LAYER` (`core`, `project:REPO`, or `role:ROLE`; optional when only one layer is
in the turn; `--unit` is refused). The endpoint takes the repository from the
layer, refuses layers not named by the turn's notes, and holds at most one write
per layer (identical retries send the same write; a second different proposal is
refused). Where an open task was found for that layer before the run, the
endpoint sends `post_comment` on it and returns `commented`; otherwise it sends
`create_issue` with the layer title prefix, `<!-- hgl-ai:layer-change -->`, the
standalone `Layer:` line, and the origin naming that layer's notes. Every other
write, `note send`, and `ask` are refused. The turn changes no file: the change
is made under the task for the layer.

## Triage pass

A triage turn takes one `note.triage.v1` from the coordinator (#4555). `about`
names the repository and no task, so there is no topic, no binding number and no
saved session. Any other note or sender is refused, as is a request with a
topic, a session or a debt.

Before starting the model, the role prepares the pass read-only from the forge copy (`req.forge.find` v2, #8826).
It hands the model ready-made material bounded to the runtime prompt limit: new and changed issues with their text, bundles closed since the last pass, and one line per remaining open issue (number, title, labels, bundle, last change).
After a clean pass, it persists per-repository memory under the host's roles state directory (`triage/<repo>.json`) recording each seen issue's `updated_at`, whether it was left alone, and cached open bundle member lists.
Unchanged issues previously looked at and left alone are omitted from later passes until their `updated_at` changes.
When preparation succeeds and no new, changed or recently closed bundle issue remains, the role emits `evt.roles.done` directly without launching a model.

It takes no tree, and has no round end and no handoff. The run starts in a
private directory with the files of the forge's `main`, without Git's data and
without submodules, and the prompt names their commit. They come by the host's
shared clone, `clones/<repo>` under `work_root` of `[tree]`, which is only read:
the fetch goes to a repository of the turn's own that borrows its objects.
Without that clone, or without an answer of the forge, the turn is `prep-failed`
and no model runs. Cap runs it in its `seat` profile, and only the session
directory is writable.

It finds and writes issues through the relay while it runs. `note send --kind
done` gives its count, one `evt.roles.done.v2` whose `about` has the repository
alone. Without it the turn fails. Any other note and `ask` are refused. A write to
another repository than the pass's is refused too.

Every pass has the same binding, so the role has the seat adaptor forget the
session before the run and after it. If the first fails, the turn is
`prep-failed`; if the second fails or an end stops it, a clean pass becomes
`failed` and gives no count.

The adaptors get the binding `{"seat":{"kind":"control","name":"triage"},"number":1}`:
the turn has no number, and one for each pass would leave a directory behind for
each pass that is killed (#4801). The claim lock allows one pass at a time on a
host. The bridge sends `req.forge.find` as version 2 and `req.forge.write` as
version 3 for this role.

## End of a task

The coordinator's `note.landed` or `note.closed` for a worker starts its
last turn. The note comes alone, names the task by repository and issue
(a landing's PR number is its own) and the coordinator as sender. It names
its recipient once: a legacy seat name in `to`, or `to_parts` naming
this worker by kind, role, repository and issue. Parts a reader does not
know are ignored (V5).
Another task or recipient, or another sender is refused,
as is a handoff record that a turn would refuse. The turn runs no model
or seat adaptor and starts no checkout. Implementors, reviewers and pin
workers close from the task's tree, a debugger and a test writer from
their own tree of the place. A pin worker's binding has no login or run
field.

An owed round end, in the request or the handoff record, fails the turn
and keeps the place: a closing note cannot erase it. Otherwise the role
asks `hgl-ai tree remove HOST=REPO=ISSUE --json` on the bound host for
the whole place, never with `--salvage`. A removal, or a place already
`gone`, gives `place_removed` true. A refusal such as `in-use` or
`not-on-forge`, or an answer outside `cmd.tree.remove.v2`, fails the turn
with `place_removed` false. A turn-level end stops tree and fails the
turn with `controller-ended`; a replay then answers `gone`.

The turn returns the model part's layer lines as checked `note.distil`
drafts to the architect control seat, one per layer with a line, in the
order core, project, role. Each keeps the record's order and `rests_on`,
and a repeated line goes once. A project note names the task's
repository, a role note the worker's role, and none names an issue. A
failed close returns them too, since a builder or tester may remove the
place later and no worker turn follow (workflow 5). Only a busy turn,
which comes again, returns none. The bridge publishes once, forgets and
clears (#2489).

### A control seat's last turn

The same note at an architect, a designer or a controller is for a topic whose
role distils (#3424, workflow 13): the bridge clears any other without a turn.
The run is as an escalation's, without tree or checkout, in the topic's session.
The model proposes at most ten lines for its role's layer, or none, as JSON in
its last words (`skills/distil.md`). `note send` and `ask` are refused.

The role reads the layer's place from `context.layers` of the rules, and
opens the task there with one `req.forge.write`. Both go through the bridge's
relay, so the turn needs `--prepared-v1`. Nothing is pushed.

| Case | Outcome | Model |
| --- | --- | --- |
| no place for the role's layer, or the task was itself opened by such a turn | `clean`, the reason in `summary` | none |
| no line proposed | `clean` | ran |
| the task is open | `clean`, its number in `summary` | ran |
| the answer cannot be read, or its proposal is too long for `summary` | `clean` with `why` | ran |
| the task is not known to be open: no answer, or a refusal, which can also mean "not confirmed yet" | `busy`, the proposal in `summary`; the bridge runs the close again, which sends the same write | none in the later run |
| the same after ten tries, and the forge's search does not have the task | `clean` with `why`, the proposal in `summary` | none |
| the rules or the task's thread cannot be read | `prep-failed`; after ten tries `clean`, the reason in `summary` | none |
| the run fails before it has a session | `failed`; after ten tries `clean`, the reason in `summary` | none after ten tries |

`closing-NOTE.json` in the role's state directory has the tries, the write and
how the close ended, for a bridge that runs it again. A close removes those that
are 30 days old. The write's `key` is a digest of the note and the seat alone.
The forge binds a key to one text and one sender. So a run on another host, where
the file is not, makes no second task: its write is refused, and at the last try
the role searches for the first one: the one issue there with the title of such a
task whose own text has the note's line. The search leaves out private
repositories. A run that finds ten tries spent only searches.

The run may read and look up only, a controller's too: no rule, hold or retry. A
task opened this way starts with the line `<!-- hgl-ai:layer-change -->`. The
prompt and the task say whether the session has the layer's current text.

## Health

`hgl-ai roles health [--json] [--host-file FILE]` (or `hgl-ai-roles health`) checks local host
readiness for turn execution without contacting a hub or spawning turns, returning a `health.v1`
payload:

| Check | What it verifies |
| --- | --- |
| `git` | `git --version` runs within `help_answer` with bounded stdout/stderr and reports a recognizable Git version |
| `settings` | `[roles]` in the host file (or defaults when no default host file exists) parses cleanly and reports effective tuning values |
| `rules-settings` | Last usable operating overrides and any refusal, when a turn has read the rules |
| `tools` | `PATH` `hgl-ai` install root (and `HGL_AI_ROOT` when set) has valid `unit.toml` group registrations and executable `tree` and `cap` binaries. Warns with the names of the groups `build`, `test` and `issues` that are missing |

It exits `0` when no check fails, `1` when any check fails, and `2` on usage errors (unexpected
arguments or `--request`).

## Source

Moved from v2 at `9176d7662c1a0b140d9fd489eb2748e4d367b543` for #2487.

- `crates/tree` supplies work, Git, locking and recovery with their tests.
  The role calls the round end directly in place of the v2 work CLI.
- `crates/roles` supplies the turn, prompt, task class, note checks, soft
  limits and bounded audit. The kit commands and bridge request replace
  linked services, session selection and direct publication.
- `crates/bridge` supplies the per-turn listener. `crates/hgl-ai` supplies the
  in-turn note client and target checks. Redaction is the module `redact` of `kit/`.

The v3 binding, request and result conversion, two-part handoff, and
Ready on a tester pass are new. Roles reads the summary in the adaptor's
optional `capture` file under the binding's `captures` directory (#2501).
It also accepts inline `handoff` or `summary`. On failure or missing text
it omits the model part. Usage goes to the bridge without `account`: the bridge writes the
fingerprint of the vendor account there (#2566), and one from before #5247 refuses the event.

For #2654 the review cases come from v2 at
`564092aba6cbcb1e934fbae7079941e4eb86914e`. The review checkout, launch,
completion, prompt and note checks in `crates/roles` use the same command
boundaries as #2487. The task and recipient checks of `crates/hgl-ai`
now use the binding and delivery. `ReviewReceipt` from `crates/proto` takes
worker parts. The round, receipt, lock and real Git tests follow those changes.

Excluded v2 tests for this slice include review sets and latest-of-many
creation (one PR and delivery), detached merge creation and removal
(tree and #2655), wide audit and controller routing (separate roles),
publication and retry (bridge), and writer branch reuse (implementor).
Invalid stamps fail before launch. A missing earlier commit widens the review.

For #2655 the closing turn comes from v2 at
`564092aba6cbcb1e934fbae7079941e4eb86914e`: `Service::remove` in
`crates/roles/src/service.rs` becomes the turn. `plan` stays with the
bridge. Tree owns the removal lock and the in-use check of `cleanup.rs`;
builder and tester stop their own runs. The host report's clean-only
removal goes to the watcher. Distillation and the two-part handoff have
no v2 source.

Of the 28 tests in `crates/roles/src/tests/ends.rs`, two are cases here:
an end for an absent tree (`gone`) and only the coordinator ends a task.
Three need per-PR trees of one issue (one branch's landing keeps another,
a branchless landing, a tree on another branch). v3 has one place per
task, and tree refuses work not on the forge. The set-aside removal
record is tree's. The other 22 test bridge delivery, end records,
restart and replay order, duplicate assigns and v2 legacy records
(#2489, #2665). Of the 14 in `crates/roles/src/tests/registry.rs`,
retrying a failed removal is a case here. The other 13 test bridge
cursors, the hub tree registry and the host report. `service.rs` and
`cleanup.rs` have no inline tests.

For #2666 the clean and pushed checks stay as moved for #2487. Matched
replies and the envelope IDs of the handoff have no v2 source at
`564092aba6cbcb1e934fbae7079941e4eb86914e`, so no v2 test was moved or left
out. The cases are the matched and refused examples of `cmd.roles.turn.v3`.

For #2676 the platform names come from `Target::from_str` and
`RunArgs.platform` in `crates/hgl-ai/src/cmd/build.rs` at the same commit.
`auto` is left out: that is what no flag means here. The instructions
replace the build, reply and turn-end parts of `skill/SKILL.md`. v2 does not
choose a platform after the turn, and has no test or debug skill. So a debugger's
turn (#5371) has no v2 source either.

For #2690 the platform rule of #2676 is used as it is. The target of a change
comes from the builder, so `changed_from` and the owner tests of
`crates/ci/src/select.rs` were not moved. For #2692 the checkout, the prompt
frame, the answer's form and its checks are the sign-off's (#3383), so nothing
more was moved from `crates/roles`. v2 has no such turn.

Run `sh ci/v3-gate.sh roles` from the repository root. Integration tests
run the built command against real Git and a bare remote with the kit
players for tree, cap and seat.
