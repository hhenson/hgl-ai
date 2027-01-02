# tree

Moved with tests from v2 `main` at `96f595fd1f04a002f9e6fa3b825232375ef8ba10`
(#2394). Sources are tree, proto's task records and validation, bridge's turn
lock, config's lock directory, seatbelt's confined removal, the builder's
checkout and clonefile copy, and the local tree commands. Only the kit is linked.

The binary takes the words after `hgl-ai`, including `tree`. Its host file's
`[tree]` table supplies `host`, absolute `work_root` and `clone_url` with a
`{repo}` placeholder. Optional `branch_prefix` defaults to empty and
`stale_after` to `3d`. `health [--json]` is local and read-only; it reports
`health.v1` JSON under `--json` and concise check lines in plain text for
`settings` (`[tree]` table fields), `work-root` (existence, directory type,
and write access), `git` (`git --version`), and `locks` (warns on stale/orphan
lock files, locks with unknown status, or leftover temporary directories under
`work_root` without modifying trees or removing locks; active Git locks held by
a running process are not flagged as stale), rejecting extra arguments or
`--request` before reading any request payload with usage exit 2.
`list [--local] [--stale] [--repo REPO] [--seat SEAT]
[--kind task|review|test|debug|gate|main] [--limit N] [--no-size] [--json]` is local;
staleness uses age only. `--repo` matches the repository of task, review and
main trees; `--seat` matches a legacy tree's seat or the seat of the turn
holding a v3 tree (written name or seat key); `--kind` selects primary task
trees (`task`), review checkouts (`review`, v3 or legacy), sibling copies
(`test`, `debug`, `gate`), or main trees (`main`); `--limit N` (a positive
integer) caps the key-sorted output to at most `N` matching trees after
filtering. Filtered-out rows and rows past `--limit` are skipped before
disk-size measurement. Without `--json`, `list` prints a concise, redacted and
escaped table (`KEY`, `KIND`, `REPO`, `BRANCH`, `USER`, `SIZE`, `PATH`) or
`no trees` when none match; with `--json`, it prints the full JSON array. Each
JSON row has `size_bytes` and `build_bytes`, the size of the tree's own `build`
directory (`null` if absent or a link), and for a task's trees `life`, the
place's current life (absent where unknown, or for a main or legacy tree), and
`opening`, the id of its present opening, which `remove --opening` takes (absent where
none is on record, or for a main or legacy tree; hgl-ai#7767). Both sizes are
measured after the place lock is released. The walk lists every
directory of each tree and reads the metadata of each entry for its length, so on a
host with many trees it takes minutes. `--no-size` leaves out the walk and both
fields, for a caller that reads only keys, paths and users (hgl-ai#6569); the table
then has `-` under `SIZE`.

Tree reads its host file on each invocation and has no hub identity or rules
reader. The host file controls the work root and authenticated clone destination.
For hgl-ai#7630, entries in `doc.rules.v2` do not affect these settings:

| Setting | Effective value |
| --- | --- |
| Stale age | Host file's `stale_after`, default 3 days |
| Open directory depth during removal | 32 levels |
| Git traversal depth for health | 32 levels |
| Lock and workspace findings for health | 64 retained, 5 sampled |
| Evidence file, place and names budgets | 10 MiB, 50 MiB and 4 MiB |
| Reopen reason | 4,096 characters |
| Restore tip batch | 1,024 tips |
| Retirement copy details | 64 KiB |
| Issue slug | 40 characters |

Under the work root, `.tasks/<repo>-N` holds the primary tree and its
`-test`, `-debug` and `-gate` siblings. A path of a build has no `#`: Java and the
makefiles of GCC stop at one. A task that ever had a place as `<repo>#N` keeps
that name: removals leave their records under it. Each directory has `src`, `build`
and `tmp`. The first copy seeds its build directory from the idle build
output of the primary tree, and takes along the builder's record of the roots
of that output (`tmp/build-generation`). CMake and Ninja files can name the
primary tree's sources. The copy drops directories at any depth that contain
`CMakeCache.txt` or `.ninja_deps` and skips symlinks during the walk. If `build`
itself has either marker, the copy starts with an empty `build` and no roots record.
Main builds use `.main/<repo>`. One bare clone
serves the repository. Legacy seat directories still list, rebind and remove.

A stable lock serializes changes to the place. `make` and `copy` leave the
tree's user in `user.json` until a matching `free`. A reviewer needs `at`.

`tree verify-head --request FILE --json` takes `repo` and a full lowercase
commit ID in `head`. It checks that the configured origin serves the exact
commit and fetches it into the shared clone under lock. It returns `repo` and
`head` without opening a task checkout or taking a user claim.

A `make` of kind `implement` with no `branch` takes the branch that this host has on record for the task, else a name made from the title.
With `refuse_unknown_branch: true` it is refused as `branch-unknown` in place of that name, and nothing is made or changed, also for a build with `merge` (hgl-ai#7381).
With `false`, as without the field, the name is made from the title.
A ref on the forge at the named `head` is never taken for the task's: it does not prove whose branch it is.

With `recover`, a turn that first does the round end an earlier turn of its seat owes
takes the tree over that turn's claim, or takes a free one (hgl-ai#3088). Every other
claim is still `in-use`. Tree does not check that the owed turn's processes have ended.
Where the kept tree's branch cannot be brought to the pushed one, the turn gets the
checkout as it is, and `refresh` in the result has the reason and a sample of the files
in the way. Without `recover` that is the error `not-clean`. A lookup that fails, such as
of a forge that does not answer, and a verdict on a head that a push replaced are errors
with `recover` too, and leave the owed claim.

A turn that only reads names its commit in `at`: a reviewer's, or a topic's such as for a
sign-off. Where the task's tree is a writer's, or another user has it, the reader gets a
tree of its own at that commit (hgl-ai#8146), `<place>-read-<role>` or
`<place>-read-topic-<name>` beside the others. The writer's tree can stand anywhere and
be in use: it is neither moved nor claimed. On a host where the task is not worked the
first reader takes the task's tree. For a user that writes, or a build, `at` is still
refused as `not-at-head` where a writer's tree stands elsewhere.

A reader's tree has no key of its own. `make` answers with the task's key and the `dir`,
and `free` with that key frees the tree that its user has. In `list` it is under `reads`
on the row of the task's tree, which `--seat` looks at too, and no size counts it.
`override release KEY --at ID` finds its claim by the ID and names the tree as `reader`. The
same command again tells of that release, and of the last one where others followed, also
where a writer has the task's tree.

One turn of a reader's seat reads at a time. While another one has the seat's own tree or
the task's, `make` is `in-use`, also where the other of the two is free. A turn that asks
again gets the tree that it has, whoever reads in the other one. A `free` by another
turn of the reader's seat is `in-use`, with the same turn as `holder` that `make` names, also
where a reviewer of another task has the tree of that role.

It is kept for the next rounds of its reader until the task's place is removed, and that
removal takes it, once no turn has it. There is one for each reviewer and topic of the
task. It holds the files of one commit and no build output; Git objects are shared, but
those of a submodule are its own. What is left in it is no work: the next `make` resets
it, a damaged one is made again, and no removal saves anything of it or waits for it.

Test and debug copies use a pushed commit or replay a gate with
`from_build` and `merge`. Roles checks the gate result. Tree verifies both
commits against Git and requires the replay base to be on the forge's
`main`. It has no hub identity and stores no build records.

The `base` of a build's merge can be a commit that no branch holds, such as a staged
merge that the lander keeps under a ref of its own (#4867). It counts if the forge hands
it over by its id to an empty repository. One that only the clone has is refused as
`not-clean`. A checkout that stopped before its record was written also passes at a
commit that the forge serves.

Only a builder's gate merge (task `make` or `copy` with purpose `gate`) can use a
head T outside the pushed branches (#6021). The forge must advertise
`refs/landing/ahead/<T>` at T. The base must be on `main` and ancestral to T.
Tree fetches the commits and fast-forwards to T. A replay still needs a pushed
head and a base on `main`.

Git keeps one stash for all worktrees of a clone, so one task could take the
entry of another. Before a user has a tree, `make` and `copy` see to it that
the shared clone has a `reference-transaction` hook that refuses every stash
entry (hgl-ai#3136). `git stash` leaves the edits as they were. The refused
entry gets a ref of its own first, `refs/hgl-ai/stash/<commit>`, since an
autostash can hold an edit that is no longer in the checkout. Git prints the
commit, and `git stash apply COMMIT` takes it. Entries already in the shared
list, from before the hook or of a Git without hooks, as **roles** runs it, are
set aside under such refs too. While one cannot be, no tree is given out. The
hook also refuses to remove that list, as `git stash clear` does.
Nothing deletes these refs. A submodule's stash is its tree's own.

The clone's own `core.hooksPath` names its `hooks` directory, so that no other
setting switches the hook off. `make` and `copy` refuse with the error `tree`,
and change nothing of it, where the guard would not hold or would cost another
hook: a `core.hooksPath` that tree's Git reads and whose directory has a hook
(a relative one is looked up in every worktree of the clone), a
worktree setting that goes before the clone's, another `reference-transaction`
hook in the clone, a file system without execution, or refs that are not stored
as `files`. A setting whose directory has no hook is overridden.

After each checkout `make` and `copy` put every submodule, nested ones too, at
its commit (#4597). The address is the one in `.gitmodules`. A login's Git
configuration can rewrite it (`url.<base>.insteadOf`). A failed fetch is the
error `tree` and names the submodule. The next `make` or `copy` finishes it.
A first clone that was stopped is made anew. A repository whose directory is gone
follows a changed address too, before a fetch and before `remove` asks its forge.
Where the next commit has ordinary files in the place of a clean submodule, its
directory stands aside. It comes back as it was if a worker's tree is refused the
move. Another tree can lose the directory, and the next `make` or `copy` fills it.
A submodule without an entry and address in `.gitmodules` is neither fetched nor
proved, and `remove` refuses a tree that has its repository. A turn still gets the
working tree while such a submodule stands at its pin, to repair the file. Every
other use is refused.

A submodule follows the pin while it stands, without an edit, at a commit that
its forge gave or still has on a branch or tag. An object that only the tree
has is no proof. Tree records each such commit under `refs/hgl-ai/forge/` in
the submodule's repository, and no other local ref counts. A submodule that a
worker changed stays as it is. A review, test, debug, main or build use of such
a tree is refused as `not-clean`. A gate tree's submodules are reset.

`remove` reports a submodule's work as `not-on-forge`: edits, staged changes,
and commits of any of its refs, reflogs or a `HEAD` that its forge lacks, also
where its directory is gone or the present commit no longer has it. Only the forge proves
a commit: by such a record, by a branch or tag that reaches it, or by handing
it over by its id to an empty repository. The commit of a deleted branch passes
while the forge still serves it. Without an answer the tree stays. An amended
commit keeps it until its reflog is cleared. The files are judged by the status of
the tree itself, so an ignored one that is no build output keeps it. A
repository of a submodule that Git cannot read does too.

A patch holds nothing of a submodule. For such work `--salvage` and the removal
of a legacy tree keep the place whole ([ways out](#ways-out)).

`free` keeps a clean task, test or debug tree's verified head in
`pushed-head.json` beside `user.json`. A gate merge or replay qualifies
when its recorded head is pushed and its base is pushed or served by its id.
For a staged gate in the task tree, Tree keeps T before the fast-forward. Even
if creation stops before `task.json`, that proof covers cleanup of the exact
checkout after the ref goes. Every new request checks the forge again.
An unchanged clean head needs no forge lookup unless the local branch points elsewhere. Edits or a failed
proof clear the record and still free the tree. `make` and `copy` at a named
commit keep that proved head too, so a tree whose pull request closes and
loses its branch during a review, test or debug turn can still go. The
next commit in a clean tree also needs no more than that proof, so a review
follows a rebased branch. A build still needs its commit on the forge.

`remove KEY [--salvage] [--life N | --opening OPENING] [--id ID]` checks every claim and reports
unpublished commits and edits in each worker tree as `not-on-forge`. With `--id`,
a removal already on record under that id (including across later lives, claims
or main recreations) removes nothing and answers exit 0 with its recorded result
and `repeated: true` (finishing a cut-short removal first). With `--life N` (for
a task's place), a standing place of a later life is refused as `later-life`
whether or not it is in use; a place of life `<= N` is removed and the mark ends
life `N`; where no place stands the answer is `gone` and the mark ends life `N`
unless it already ends a later one or is unknown. With `--opening OPENING` (for a task's
place, never with `--life`) only the place in that opening goes. Under another one, or
with none on record, it stays with its mark, in use or not: `other-opening`. Where no
place stands the answer is `gone`, and nothing is marked. A refused request records no
id. The result names `life` and `opening` (for a task, where each is known) and `id`
when supplied. `remove` accepts the exact head kept by `free` even after branch deletion. It still checks for edits and verifies any separate local branch tip
against the forge. A failed forge lookup returns `not-clean` so the caller can
retry, also one for a commit by its id: only the forge's refusal of that id
counts as work not on the forge. For an override, `remove KEY --salvage` saves
work missing from the forge now, outside the place, even for a kept head. The
result's `salvage` is null, a patch path, a JSON file mapping each affected key
to its patch, or the directory of a place that was kept whole ([ways out](#ways-out)).
A Git bundle beside a patch holds unpublished commits. A patch names a
separate staged patch if the index has different edits. Gate copies are
disposable. Renaming the whole place commits removal. A retry finishes
Git cleanup and leaves a mark for the task.

Asked again after that, `remove KEY` answers `gone`. With `--salvage` the error also has
the receipt of the removal that took the place, `salvage` included, for a service that
lost the first answer (hgl-ai#4950). A task's mark keeps it, and `.main/.gone-<repo>`
that of a main tree. Where no removal is on record, `--salvage` answers `no-place`. A
plain remove says `gone` there too: at a task's end no place is what the caller wants.
Either form still marks a task whose place was never made.

Each remote Git command has a deadline of 600 seconds. Set
`HGL_TREE_GIT_TIMEOUT_SECS` to a positive number of seconds to change it.
On expiry tree kills the process group and reaps Git. A failed forge lookup
at `free` warns and clears the proof before releasing the user.

Files directly in the place, or directly in a task, test or debug tree beside
`src`, are in no Git. A removal copies them to `salvage/files-<task>-*` unless
the task's work landed, that is, `main` on the forge has both the commit that
the task's tree stands at and its local branch as merged commits. Without an answer from the forge they are copied. The result's `kept`
has the directory `dir`, the copied `files`, and those `left`: a file over
10 MiB or past 50 MiB for the place, a link, or one that cannot be read. Names of
more than 4 MiB stop the removal, and `--salvage` keeps the place whole. `kept`
is absent if there was no such file or the work landed. Where it takes more than
64 KiB each answer has its `dir` alone, since the bridge reads no answer over
1 MiB; the task's mark has the lists. Everything else outside
Git is lost with the place: files that are `left`, `tmp`, `build`, other
directories and the gate tree. The removal of a legacy tree copies none.

Copies stay temporary until the place is renamed. Before deletion a retry
checks each copy against the name and byte count in the journal. A missing
or truncated copy stops deletion. Use `--salvage` to keep the retired place.

The mark refuses `make` and `copy` for that task from then on. It keeps the
life of the task that ended: `life` in the request, the place in EVT at which
the issue was opened again (hgl-ai#4418). A greater `life` makes the place
again, on the branch that it had unless the request names one; `saved` in the
result of `make` and `copy` lists the salvage paths of earlier lives that are
still on the host (hgl-ai#4484). The same life, an
earlier one or none is refused as `removed`. While a later life has the place, a
turn of an earlier one is refused too. A build or test run without a `life`
takes the place as it stands. `life.json` beside the trees keeps the life and
each opening, and the next mark takes them over.

`opening` in the result of `make` and `copy` is the id of the place's present opening
(hgl-ai#6656), one for all of its trees. Tree draws one when the place is first made, and
another when it is opened again, by a later life or by hand, and when a later life takes
over a place that stands. `life.json` has it in one record with the life. A first life has
no such file, since that says that the place was opened again, and keeps the id in
`opening.json`. A place from before openings gets one at its next `make` or `copy`. A file
of the task with that name, that is, one that differs in anything from what tree writes,
moves to `opening.json.<n>` then, and a removal copies it as any other. Where `life.json`
is lost, damaged or no regular file, no opening is on record.

`reopen KEY --reason TEXT [--branch BRANCH]` is the way out by hand. It opens a removed place in
the life that it ended with and records the time, the reason, the selected branch and what the mark
said. With `--branch`, it records the given claimed branch instead of the branch saved in the
removal mark. It refuses with `not-on-forge` while the mark names unsaved work, of the
last removal or of one before it: a salvage file that is still in `salvage/`, with
each patch of an index, its bundle and its staged patch, or a branch tip that the
forge lacks, also one that a later rebase replaced. Push that work,
move the salvage files away and run it again. An earlier tip that the clone no
longer has is passed over.

## Ways out

Tree is a command, so the operator reaches a way through the service that runs it
on the host (hgl-ai#4780). An error that asking again may not end names the way.

| Way | Command |
| --- | --- |
| `remove KEY --salvage` | `hgl-ai bridge override tree remove KEY --reason TEXT`, `hgl-ai build override tree-remove KEY --reason TEXT` |
| `set-branch KEY BRANCH` / `set-branch --request FILE` | `hgl-ai bridge override tree set-branch KEY BRANCH --reason TEXT`; the request form may name the active `user` holding the tree |
| a later `life` | close the issue and open it again |
| `reopen KEY --reason TEXT [--branch BRANCH]` | on the host |
| `override release KEY --at ID --reason TEXT` | on the host |

`remove KEY --salvage` refuses a place with a user (`in-use`), one whose user's
record cannot be read (`user-unknown`), one that is not there (`gone`, `no-place`), and one whose
repository's forge does not answer. Where the work fits in no patch, or tree cannot
judge the place, the whole place moves to `salvage/kept-<place>-*`: work in a
submodule, a submodule whose own forge does not answer, an ignored file, a merge or
rebase that has not ended, a damaged checkout, a file that tree did not make, a
main tree with changes, or a record that cannot be read. `kept-<place>-*.json`
beside it says why. Each checkout stays a worktree of the shared clone, detached
from its branch, so Git reads it, its index and its submodules there, and the task
can have the branch again. A patch that was written before the salvage stopped holds
part of the same work: `files` in that JSON file lists it, and `reopen` waits for it
too. Delete all of them once the work is dealt with.
Where the removal fails and the place stays, the error names each such file. Asked
again with the same work, tree uses the patches that are there.

Build output and the gate tree go. What cannot be deleted of them, or of a place
whose work is saved, moves to `.left-<place>-*` beside the places, and the receipt
counts only what is free. A place whose own files stay names it as `left`.

A retired place is deleted only by the whole journal of its own removal, which says
that the work is saved or on the forge, and while each patch and bundle that it
names is there. Without that its contents are kept, also
where an earlier version began the removal. Work that was saved before stays the
receipt's `salvage`, as a new index where a file of it is lost, and `rest` names the directory with the other
contents. `reopen` waits for both. A removal
that has begun goes on without the forge. A submodule that is kept no longer names
its checkout: `core.worktree` and includes leave its configuration, with a copy
beside it. The
first command reports a Git error, such as a locked branch. The next one clears a
lock that no process has, and else leaves the branch in the clone.

A removed place opens in a later life of its task. Where no record says which life
ended, also where that record is gone, a late request could be of that one, so only `reopen` opens the place, after
what was saved is dealt with. A removed place's damaged mark is saved in
`salvage/mark-<place>-*/`. The receipt of `remove --salvage` names it as `salvage`,
or as `mark` where it belongs to a removal that was being finished.

`override release KEY --at ID --reason TEXT` ends a claim that stayed (hgl-ai#5042), such as
that of a turn that its bridge has lost. First see that the turn, build or run has ended.
`ID` is its id, as `list` shows it, or `unreadable` where `user.json` cannot be read, which
may be the claim of a running build. Another claim than that stays. Only the claim goes. An
unreadable one moves to `salvage/user-<tree>-*/`. The record in the place is written first,
as `released/<n>.pending`, and is `<n>.json` once the claim has ended. The next command that
asks for the claim settles one that a stop left pending: it is finished, or dropped where
nothing shows that the claim ended. A pending record that is not whole, that does not fit the
claim in the tree, or whose number a finished one has, stops each such command as
`user-unknown`, with its path. The records go with the place.

It is refused as `running` while a process has its working directory or an open file below
the tree, and as `not-known` where tree cannot look: on Linux in a PID namespace of its own,
on macOS where `lsof` fails or reports anything. So is it on Linux while a process of the
account hides its files, such as a key agent, or each one outside the sandbox that the
command runs in: the error names one. The service manager's helper and the SSH server's
process of a session are passed over. A process of another account that hides its files is
not seen.

`remove SEAT REPO ISSUE` does the same for a tree that v2 made. A move that was cut
short goes on to the same directory.

Run `sh ci/v3-gate.sh tree` from the repository root. The integration
feature exercises the binary with isolated local Git repositories.

`tests.toml` runs `tests/hgl_ai_tree` and `tests/contracts` from the normal pack.
`integration.toml` builds the command tests and Git and Podman cases. Rootless Podman cannot start in
the profile that the tester gives each step (hgl-ai#3921). These cases run from
a checkout on Linux, by `sh ci/v3-gate.sh --integration tree`, or for one head
by `hgl-ai build run --platform linux --steps v3-integration --head SHA`. A pull
request that changes the removal of storage owned by subordinate UIDs gives that
command's result.
