# Builder

Builds a pushed unit head or a gate merge. A passing build includes the
programs and release test files. The tester runs them.

The lander can ask for a compile-only gate with `req.builder.run.v3`.
The builder selects compilation and packing steps, their prerequisites
and the requested `quick_steps` from the landed recipe. It packs the
test programs without handing them to the tester. A pass carries
`proof: compiled` for the merged tree and base. It gives no test verdict.

In the activated recipe, `compile = "build"` selects a producer and
`compile = "suites"` selects a test program producer. A step marked
`compile = "check"` runs when requested or needed. These steps can use
multiline scripts. Quick steps and prerequisites need a `compile` role or
a recognized command. Steps without the key use the existing command
rules for Cargo builds, test compilation with `--no-run`, reviewed
`sh pack.sh` scripts and checks. The Cargo parser collects programs from
JSON compiler messages. Packing checks the release plan against the compiled
suites. Reuse checks the original file inventory again.

With `compile_only.keep`, the stack generation and UTC deadline are
recorded from acceptance. The pass and its charge for the producer's
pack are saved together. Reuse shares that charge. The lander can end
a reservation early with `req.builder.release-pack.v1` addressed to the
recorded host. Cleanup waits for the last reservation and active reads.
`build show BUILD` displays the generation, deadline and byte count.

For a full kept compile, name the ordinary gate's runnable extra checks
in `quick_steps`, including the generated checks where applicable.
The builder saves the ordinary build plan before filtering. A repository
compile keeps comparison, path selection and trigger skips. It publishes
no test plan. The lander sends `req.builder.gate.v1` to the owning host
with the whole test plan and both revisions. The builder checks the
published proof and the pack's contents, then commits one run in the
build record. `build show BUILD` shows its scope and requester. Release
and expiry end the reservation, but that run pins the producer's pack
until its matching terminal record. Replaying the same scope returns
the same run even after cleanup.

When placement cannot tell whether a repository change touches a release
path, it prefers a host that can run both plans. Otherwise it tries the
pull request plan first. Checkout checks the SDKs for the actual plan
before execution. If a different host is needed, the build keeps its ID
and moves to an eligible peer. An explicit host pin prevents a move.
A host that was away can reclaim the build once its old attempt has
stopped. A host that already checked the plan and lacked an SDK is
excluded from further transfers of that build.

Admission checks the deadline once when it acquires the pack lock.
Release, expiry and pruning wait for that decision, even if verification
or the write runs past the deadline. Cleanup waits for a recorded end
on every kept build sharing the pack and for every admitted run to end.
After a restart, the end write either preserves a committed gate or
changes the revision so a delayed gate write fails. A redelivery of a
decided request retrieves its answer even after the request deadline.

A unit is `units/<unit>` of its repository. The unit `repository` is the
root: a repository without `units/` is that one unit, with `recipe.toml`,
`tests.toml`, `tests/` and `scripts/` there. Its version is the last commit
of main that changed a file. For a unit under `units/` a commit that changed
the kit too, and no more of the unit than its `Cargo.lock`, does not count: such
a landing builds no artifact, and a release would wait for one for good. The
checks of `units/checks` run for `hgl-ai` alone.

Ported from v2 at `d7c9aae8c2aa433fae99d4eed35cde1fc1e745fd`.
The matching source map and the reasons for adapting the service, CLI
and launch boundaries are on #2406.

| v2 source | Builder |
| --- | --- |
| build service, publication, admit and jobs | service, service/owner, lane, admit and the integration proof |
| build driver, selection, exec, parse, summary, log, store and lock | same modules, including the scripted driver, executor and parser tests; live is rewritten (#4955) |
| build-client recipe, request, summary and selection | recipe, request, client (including preflight) and placement |
| cap remote helper, LAN resolver and process records | cap, lan, procs and exec |
| build and builder commands, build speed | cli |

The kit owns delivery and override records. The build document holds the
ask and result. A private admission document names the execution for a
fingerprint. Read the original execution's replacement marker before
using any answer. Only a builder's private log index contains log paths.
A handler queues a build on the hub that the kit gives it, which the kit
fences once an `unskip` ends. The worker claims and runs the build on its
own connection.

## One local step on Windows

On Windows x64 MSVC, `hgl-ai-builder build-one TREE STEP` reads
`TREE/recipe.toml` and runs the named Windows step in PowerShell, under
the step's `cwd`. Recipe variables apply first, then step variables. The
builder joins the kit's private kill-on-close Job Object before starting
PowerShell. All three local modes limit each step's total committed memory
to `memcap_gb` (default 32 GiB). The Git fetch job uses the default.
Windows refuses allocations beyond the limit. The step's exit code still
determines its result.
If setup fails, the step never starts. The builder returns PowerShell's exit
code. A supervisor outside the job holds the checkout. After builder exit
or forced termination it ends remaining job processes and waits for the
job to empty before releasing the checkout. If the supervisor itself dies
during a step, kill-on-close ends the job and a nonempty checkout lock
file blocks reuse until cleanup is verified.

Use a trusted, writable prepared tree on a local drive with its tools on
PATH and prerequisites in place. The builder reserves
`TREE/.hgl-ai-checkout.lock` before reading the recipe. A second invocation
on that tree fails while the supervisor holds the lock. The tree, recipe, step
directory and locks must be free of reparse points, including their parents.

On Windows the builder root has separate locks for intake (`builder.lock`)
and each build (`live/BUILD_ID`). Giving up intake leaves a draining builder's
build and checkout locks intact. Lock files stay in place. Windows releases
the locks when the handles close, including on forced process exit.

`build-one` runs as the caller with the caller's environment, without
checkout, isolation, time limits, packing or fleet service.
Run `cargo test --locked --features integration --test integration_installed`
to exercise an offline build, a compiler error, both cleanup paths, lock
contention, the limit seen by a PowerShell child and junction rejection.

### Local Windows service on a prepared tree

`hgl-ai-builder builder serve --prepared ROOT TREE` takes one trusted
checkout per instance. Use a private, writable local root. Keep instances
sharing it in the same Windows session. This mode uses local input and
output only. It neither fetches a commit nor joins the fleet.

The first reply is `{"status":"active"}`, preceded by
`{"status":"standby"}` if another instance holds intake. Send one JSON
object per line on stdin and read one reply per line on stdout. Step
stdout is discarded. Diagnostics go to stderr.

| Request | Effect |
|---|---|
| `{"cmd":"run","id":"20261227-110000-123456","step":"compile"}` | Claims the build ID and checkout before reporting `running`. Reused IDs and busy checkouts are refused. |
| `{"cmd":"status"}` | Reports intake state and the number of this instance's owners. |
| `{"cmd":"status","id":"20261227-110000-123456"}` | Reports the build across restarts and handovers. |
| `{"cmd":"cancel","id":"20261227-110000-123456"}` | Signals the owner, even on an older instance, and returns the settled result. |
| `{"cmd":"wait","id":"20261227-110000-123456"}` | Blocks this input stream until the result is available. |
| `{"cmd":"drain"}`, `{"cmd":"resume"}` | Refuse or resume new work. Running builds continue. |
| `{"cmd":"handover"}` | Releases intake, replies `handover` and exits once its owners finish. EOF does the same without a reply. |

Each owner holds its file in `ROOT/live` through job cleanup, checkout
release and the local result write. A successor can use another tree
while that owner finishes. Killing the service stops its unfinished jobs.
An admitted ID left without a complete final result or a live owner reads
as `stopped`. Completed steps report `pass` or `fail` and their exit code.

### Fetch and publish on Windows

`hgl-ai-builder builder serve --fetch ROOT SOURCE` uses the same local
service controls. Supply a local Git repository or a credential-free
HTTPS URL at startup. Use a private root and only trusted commits. The
recipe runs as the caller, without sandboxing or fleet enrollment.

Send `{"cmd":"run","id":"20261227-110000-123456","head":"<commit>"}`
with the full lowercase Git commit ID. The owner fetches into a new
`ROOT/jobs/ID/src`, checks the fetched and detached commit IDs and the
clean tree, then runs the root `recipe.toml` in order for Windows x64.
An unavailable revision ends as `not-run` without running a recipe. A
failing step ends the build with its exit code. Tools must be on PATH.
SDK, archive and additional Git dependency staging are unavailable here.

Steps receive `HGL_AI_BUILD_ID`, `HGL_AI_SRC` and `HGL_AI_BUILD_DIR`.
Declare artifacts relative to the step directory or under
`$HGL_AI_SRC/` or `$HGL_AI_BUILD_DIR/`. The last component accepts
`*` and `?`. Each pattern must match. Each step may keep 100 regular
files totaling 256 MiB. Reparse points, multiply linked files and
colliding output names are refused. If one path of a step is refused, none
of that step's artifacts is published. Those of earlier steps stay.

The `env` of the recipe and of a step can refer to these three variables,
`CARGO_TARGET_DIR` and `CARGO_BUILD_BUILD_DIR`, as in
`CACHE = "$HGL_AI_BUILD_DIR/cache"`. A value set there wins over the
builder's.

`wait` and `status` return the published result, including the requested
head and whether it was verified. A single rename exposes
`ROOT/results/ID/result.json`, `build.log` and `artifacts/STEP/` while
the owner holds both locks. The combined log and each step's log are
redacted, whatever their length. A line of 4 MiB or more is withheld, and a
byte that is not UTF-8 reads as `?`. Workspaces remain under `ROOT/jobs`
after completion.

### Windows artifact builds over the hub

`hgl-ai-builder builder serve` takes `host`, private `root`, `repo`, `unit`
and trusted `source` from `[builder]` and connects with `[hub]`. It accepts
operator `req.builder.run.v2` artifact requests for that Windows x64 unit.
The source and fetch restrictions above apply. The root recipe must
name both the configured repository and unit. Hub builds fetch history
to identify the last first-parent change to the unit, ignoring kit-only
lock refreshes. The special `release` pack is unsupported here.

A step named `pack` must
publish `tests.toml`. That step preserves subdirectories such as `tests/`
and `bin/`. The tester takes the pack from the successful build event.

The service takes only requests addressed to this `host`, health included. It
never takes shared requests, which stay for the other builders, also during
standby and handover. With no other builder they get no answer. The caller of a
log or artifact request can leave the host out: another builder then passes it
on to the host in the build's record while this service gives the kit's sign of
life (`doc.builder.alive.<host>`), and else refuses it with the reason (#6397).
That sign offers the service no shared builds.
`build run --platform windows --host HOST` and the operator's `build log` and
`build artifact` of a Windows build name it. They fail at once if that builder has given
no sign of life, or if another builder's newer sign shows that its own no longer holds.

The service answers health, step log and artifact requests. It resumes
pending build records after restart and reuses completed publications.
A build whose result is over 4 MiB ends as `not-run` with the reason that its
inventory exceeds the hub limits. One without a result reads as interrupted.
Start the replacement alongside the old service. Standby answers health
and published reads. Ctrl+Break to the old service group drains its current
build and leaves queued IDs for the replacement.

For Windows Service Control Manager (SCM), use
`hgl-ai-builder.exe builder serve --service` in each own-process entry.
A and B share the builder account, `HGL_AI_HOST_FILE` and root. Both report
running once healthy, including standby. Check the instance ID from `up`
against health to identify the active builder. Stop or preshutdown drains
like Ctrl+Break. The old builder holds `builder.lock` through drain. Set
`[kit] scm_stop_hint` to cover the longest build left to finish.

## Running

`hgl-ai-builder builder serve` reads the kit's hub settings and
`[builder]`. Set `host`, `root`, `toolchain` (the installed
compiler fingerprint), `tree` and `checks`. The last two are executable
paths. The builder checks messages with the contracts that it was built with
(#4085). It ignores a former `contracts` setting, which an older builder still
needs. `HGL_AI_CAP` selects the cap program. Optional `sdk`, `git_urls`,
`resources`, `rust_default` and `remote` configure the executor.

`[builder.waits]` sets the builder's waits, each a duration such as `30s`
or `2m`. A running builder reads the table again, so a change needs no
restart. A bad table is refused as a whole and the last good one stays in
force, also over a restart. `builder waits [--host HOST]` prints a
human-readable summary of what is in force on a builder
(`doc.builder.waits.<host>`), the `owner` epoch of the start that wrote
it, and why its table was refused, or the full JSON document with
`--json`. A refusal names the key and never its value.

| Key | Default | Range | What it is |
| --- | --- | --- | --- |
| `keep_limit` | `24h` | 1 s to 24 h | longest reservation from acceptance |
| `kept_bytes` | 68719476736 | nonnegative bytes | total room for kept packs on this host |
| `transfer_idle` | `5m` | 1 s to 24 h | durable protection for a named test transfer between requests, renewed in the second half of the interval |
| `keep_sweep` | `60s` | 1 s to 24 h | between checks for expired reservations and deferred pruning |
| `reread` | `30s` | 1 s to 1 h | between two reads of this table |
| `ready_ask` | `30s` | 1 s to 5 min | for the coordinator's choice of a Ready's host ([Placement](#placement)); the asker's own deadline ends it earlier |
| `kept_retry` | `30s` | 1 s to 1 h | between checks for missed task ends and retries to free checkouts that remote commands may still write |
| `owner_retry` | `30s` | 1 s to 1 h | between two tries to take a queued build, or to state what it waits for, after the hub did not answer |
| `build_limit` | `0s` | 0 s to 7 days | from taking a slot to the result, including preparation, steps, packing and cleanup. Zero uses ten times the usual duration, with a 15 minute minimum. A change counts from the original start. |
| `fetch_main` | `10m` | 10 s to 1 h | for one fetch of main, which other builds of the repository wait for, and of main of a pinned repository; a running fetch keeps the one it started with |
| `remote_grace` | `10s` | 6 s to 20 s | between TERM and KILL for what a remote command left; a running command keeps the one it started with |
| `step_output` | `5s` | 1 s to 60 s | for the rest of a remote step's output once its session has ended; an error about a missing cap result names it if it ran out |
| `cap_grace` | `25s` | 21 s to 5 min | for a former builder's cap to end its command after a TERM, at a start |
| `alive_every` | `30s` | 1 s to 30 min | between two signs of life |
| `alive_for` | `2m` | twice `alive_every` to 1 h | how long a sign of life holds; it goes with the sign, so the peers use this builder's value |
| `absent_for` | `45m` | 0 s to 7 days | how long another builder may be away, counted from the end of its last sign of life, before this one takes over its builds ([Placement](#placement)); 0: never |
| `rules_retry` | `30s` | 1 s to 1 h | before the rules document is watched again after its watch ended, and between two tries to show the step figures in force |
| `result_retry` | `15s` | 1 s to 1 h | between two tries to save the result of an ended build, to free a taken reply, to tell a fault of main and to serve requests again, after the hub did not take a write, as with its storage full |
| `artifact_cache` | 16 | positive integer | recent build inventories kept for artifact requests |
| `reply_refusals` | 5 | positive integer | refusals before giving up on freeing a reply, excluding outages |
| `reply_sweep_floor` | 1000 | positive integer | minimum sweep threshold for taken pieces |
| `reply_kept` | `30s` | 1 s to 1 h | how long a piece of an artifact that nobody said was taken stays on the hub after its asker's wait ended |
| `look_retry` | `30s` | 1 s to 1 h | before the landings, the queue and the left checkouts are looked at again after a look that failed |
| `claim_look` | `2m` | 1 s to 1 h | between two looks through the landed artifacts that another builder claimed for this one, so that a lost wake costs no more than this |
| `claim_late` | `1h` | 1 min to 7 days | how long such a claim may wait for its build, counted from when it was made or moved to this builder, before the log and the `artifact claims` check of `health`, which the doctor asks of every host, warn of it |
| `artifact_copy` | `1m` | 0 s to 10 min | how long the copy of an artifact is tried again after a fault of the host, from its first fault; 0: one try |
| `artifact_retry` | `5s` | 1 s to 60 s | between two of those tries |
| `fault_known` | `7d` | 1 h to 90 days | how long a fault of main is known after the last build that met it; one that comes back later is told again |
| `standby_return` | `2s` | 1 s to 5 min | after how long the hub gives a request again that a standby gave back |

`build artifact --bytes FROM-TO` requests up to 512 KiB. Older builders
return up to 64 KiB. A tester on the same host can ask for a read-only
copy source instead. Only its first range can get a path.

Each piece of an artifact is a reply that the hub would keep for the age of
its stream. A short answer takes its place once the asker names it as
`taken` in its next request, else after `reply_kept` (hgl-ai#3940). The builder holds
in memory what it still has to free, so a piece costs no document (hgl-ai#6604). A start
recovers nothing: what a builder had not freed when it ended stays for the age of the
stream. In normal work that is, for all askers together,

- **with `taken`** (Tester and Deploy): the pieces that each asks for at once, and those taken
  whose short answer is still on its way, so one or two for each fetch that asks for one
  piece after the other. The last pieces of a fetch are named by no request, so they count
  until their wait and `reply_kept` have ended;
- **without `taken`**: what they asked for within their wait and `reply_kept`, up to the
  whole file.

A piece of 512 KiB takes about 700 KiB there, as base64. This is an estimate, no limit:
pieces whose reply was lost, and short answers that a hub that is away or full does not
take, add up until they are through. A short answer that the hub refuses `reply_refusals` times for
another reason is given up, and its piece stays for the age of the stream too.

The asker makes a transfer right, not the builder's memory of its answers. A piece can be
asked for again at any time under a new ID, with the same bytes, and the asker checks the
whole file at the end. The first answer to a request stays.

The builder keeps what the last 16 builds asked for have packed. So a request for a piece
of one of them that names this host comes from the file alone, without a read of the hub's
records. One that names no host still reads them to find its builder.

A running builder holds a copy of all build records (#6650). Usually a look at it reads only
the records written since the last one. The first look, and one that cannot go on in the same
bucket, reads them all in one stream. The kit gives the builder no new request while it
handles an event, a run or an override, so none of these may read the builds one by one.

`serve` holds `builder.lock` in its `root` for as long as it takes work. It sends
its `up` and answers `health` at once (#5257): while it holds `builder.lock` and ends
the commands that were left and reads the state, its `starting` check says `reads the
working copies`, it gives any other request back and takes no event, and its `executor`
check replaces that once startup finishes and it takes work. It does not wait for tree's
list of the checkouts, which can take minutes: it gives its sign of life and accepts
requests meanwhile. The accepted builds stay queued until that list has come, the checkouts
of ended builds are freed, and the builder has checked the saved ends of tasks (#6569).
If an end still needs cleanup, only builds that need that checkout stay queued for it.
This includes a failed read of the saved end and a place where another process of the host
still builds. The builder retries both after `look_retry`. No landing removes a place
before that list. A list that fails is asked
for again after `look_retry`. Another
`serve` with that `root` is a standby (#4090): it sends its `up` and answers `health`,
whose `standby` check says so, and touches nothing of the lane. It gives any other
request back, for the other builder or for itself later, and takes no event. Once the
other takes no more work, or has ended in any way, the standby takes the lock and starts as
any `serve` does: it reports `starting` while it ends the commands that were left, and then
runs the builds that are still queued (#3229). A signal ends a standby at once. A standby
reads its waits again as any builder does, with the last good ones for a bad table, but
shows none on the hub.

The first SIGTERM or SIGINT does what `handover` does, but writes no control record: no
queued build starts, those that run finish, and then `serve` ends with exit 0. A
second signal ends the builds that run as not run (`ended`), also after a handover.
Queued builds stay queued through both. A signal during a start waits for that start. A
start that fails has begun no build.
The service manager must signal the builder alone and give it that time: with systemd
`KillMode=mixed` and a long `TimeoutStopSec`. Else systemd also signals each cap, which
ends its step, and kills what is left after 90 seconds.

A builder holds a file in `live` of its `root` for itself, and one for each build that it
runs: from before the record says `running` until the result is published and the checkout
is free. A builder that starts and finds such a file held by another process leaves that
build alone. It does not end, start or free it, and counts its place and its checkout as
taken. Once the file is free it does for that build what a start does. If the other process
is gone without letting the file go, it first ends the commands that were left. On Linux
both have the same roots, so no build starts until those commands are ended. If one is not
proven gone and may write there, the builder also waits for its running builds and then takes
new roots. A builder that loses its hold on the owner document starts no build any more while
others finish theirs.

So **the new builder builds while the old one finishes** (#4955). After a stop or a handover
the old one lets `builder.lock` go once it answers no request any more, no queued build can
still start in it, and its work on landings, artifacts and left checkouts has stopped. From
then on it works only for the builds whose files it holds, and a new owner document cancels
none of them. Until then it does, as such an owner has another `root` or another machine.
One that takes the record of such a build still ends it.
After a second signal the old one does not wait to get that far: if a build is still between
the queue and its start, or a landing or the end of a build that no job has is under way, it
keeps the lock until it exits. In no case does it let the lock go while a removal of a checkout
or a recipe activation still works in one.
`resources.concurrency` counts the builds of both, so a host with one place starts its next
build only when the old one's has ended. A build of the old one that waited for another's
result and gets none goes back to the queue for the new one.

The new builder answers for the old one's builds. It reads their logs and artifacts from the
`root`. For an `end` it writes `doc.builder.end.<build>` and waits: the old builder watches
that document, ends the build and writes its result. If the build went back to the queue
meanwhile, the new one ends it. Whoever ends the build deletes the document after that. A
queued build with such a document ends in place of its start, and a start deletes those of
builds that have ended.

- **With `remote` set the builder must not roll by itself.** The remote obeys only the newest
  start, so the old builder keeps `builder.lock` until its last build has ended. From the
  signal until then the host starts no other build.
- **Roll to a version from before #4955 only when nothing runs on the host.** Such a builder
  does not know the files in `live`, and ends the builds that a newer one still finishes as
  not run. A roll that the helper takes back before the old builder got its signal is no such
  case: that one still has `builder.lock`.

A start takes over each pending build record of its host by writing its
owner revision (`owner`) in it. After that a former builder of the host
cannot write the record. A build that the former builder still accepts goes
to the new one, woken by `doc.builder.late.<host>`. The former builder
accepts it only once that wake is written. The same wake has the new one
free each checkout that tree still lists for an ended build, as does every
start. A successor on another machine cannot see such a checkout, so the
former builder also tries again every `waits.kept_retry`. Its stop waits for
that, except where a command may still write there or a try has passed its
limit and still runs. It does not wait for the
checkout of a remote root that has a new owner: that one frees it.

For an SSH lane set `host` to the executor's name. The proxy holds the
records, logs and packed artifacts. Set `remote.root`, `remote.tree`,
`remote.checks` and `remote.cap` to paths on the executor. The lane checks
all three commands there before taking ownership. Tree owns the checkout
and its removal. The proxy stages requested inputs in remote scratch.
A stop and a step's time limit also end the setup of the step, such as the copy of
the helper to the executor.
A checkout stays with its build until every remote command that may write
there is proven gone. The build answers at once, and the builder tries to
free the checkout again every `waits.kept_retry` and at its next start.
After a normal end the builder also ends each process that left its
command's session, by the record's nonce in its environment. It finds
none that has started with another environment or whose environment
cannot be read, and on macOS none at all.
The commands that take, prepare and free the checkout of a `build shell`
are recorded under the marker of the builder that owns the remote. The
interactive session itself is not: nothing ends or waits for what it
leaves running. The proxy notes these commands, and those of the builder
except its steps, in `remote-commands` until their end is proven. So the
builder and the shells end what any of them has lost. A shell needs a
builder that has started on the remote, and is refused while one is still
ending the commands of its predecessor.
Local tree and checks requests also wait for a recorded launch permit.
They run outside cap and synchronously wait for their helpers. A normal
return and an empty process group release their record. If a request is
interrupted, the builder keeps the record through restart. A bounded sweep
cannot establish that a Git writer has exited. For checks the record covers
its checkout. A tree mutation may have created a checkout whose path the
builder never received, so it fences all checkouts on that host until
the command is verified gone and the record settled (see [Past a stall](#past-a-stall))
or the host restarts.

An interrupted read-only `tree list` record stays until `build override settle` or a host
restart and blocks no checkout or other cleanup.
Automatic settlement is left out here because neither the recorded slice nor a walk through
`/proc` proves that the listing's session is empty.

A restart applies the same rule to the records of the former builder. It
stops each cap that still runs and, on Linux, all that it finds of the
command. A checkout is free again once cap has reported its result
(`records/<nonce>.out`). On macOS cap does this only after it has seen that
nothing is left. On Linux the kernel must also show that the slice of that
builder start (`app-hgl_ai_builder_<records>_<start>.slice`, or inside the slice that the
builder itself is in, `HGL_AI_SLICE`) is empty, with the slices of its builds in it: cap
puts its scope there, and so does each cap that the command starts. A cap
that was killed, or on Linux one that ran without a systemd scope, gives no
proof. That holds too for a cap that ends without its result, or by any
signal, while its builder runs (#3219), except where its status says that
nothing ran (2, 125, 126, 127). Before cap starts, the gate in its place
notes in the same file that it waits, and then that it opens: one that ended
while it waited ran nothing. A status 1 is
kept, as cap also gives it for processes that outlive their KILL. `build shell`
takes no checkout where a command of the builder may still write.
While such a command keeps a builder from making a new checkout, its sign of
life says so at once (`refuses`), and work goes to an equal peer first; a
release only to one that has all its inputs. An artifact request that was
passed to such a builder still goes by the packages.
Not seen: a process that the user's service manager started for the
command outside that slice. Without proof tree is not asked to make, copy
or remove a checkout where the command may write, nor to make a new one if
the command may write outside the listed checkouts. The error names the
record. A restart of the host clears it, and no process gets a signal for
it. A record that does not say in which start of the host it ran (from an
older builder, or unreadable) counts from the builder start that first
finds it (`records/<nonce>.boot`): restart the builder, then the host.
Otherwise first make sure that the command is gone, then settle the record
(see [Past a stall](#past-a-stall)).
SSH steps use cap on Linux. macOS needs a native builder and Windows
awaits the three commands (#2596).
Each host starts with `concurrency` slots (at least one). Set
`builder.slots.HOST` live to let more builds start immediately or let
existing work finish before filling a smaller limit. A free slot takes work
regardless of processor use. Among eligible hosts with free slots, prefer
the lowest one-minute load. Missing readings do not block work.

`jobs_by_step` overrides the recipe's `jobs` (or legacy `min_jobs`).
Otherwise `step_jobs` defaults to 8, limited by the step's memory budget.
Each is a ceiling clamped to the execution host when its size is known.
The operating system shares processors. SDK preparation uses the same default ceiling.
To replace a host's overrides while it runs, use

    hgl-ai rules set builder.jobs_by_step.HOST '{"test":12,"fmt":1}' --reason TEXT

Use a positive count. With `memory_per_job_mib`, the
count times that estimate must fit `job_budget_mib` or, if absent, the step's
memory cap. Host settings accept 1 to 1024. The console and `hgl-ai build resources`
show slots, slots in use, waiting, CPUs per step and load. JSON includes
overrides. Waiting steps use the new settings. Running steps keep their original counts. `build status` shows the wait and the
jobs held by each run and step at the last check, including other builds
in the pool. Lanes without a step pool resolve counts at
recipe preparation. An SSH lane reads the processor count on its remote.

For local step admission set `resources.concurrency`, the builds at a time.
Each figure of the admission rules is a setting, named as in v2 (whose
`step_memory_gib` is `step_pool_gib` here). 0 switches its rule off, except for
the times in milliseconds and the positive job count.

| Figure | Default | Rule |
| --- | --- | --- |
| `step_pool_gib` | 0 | The pool's size, at most what the reserve leaves. |
| `step_reserve_gib` | 24 on Linux (at most a quarter of memory), an eighth of memory on macOS | Memory the host keeps outside the pool. |
| `step_idle_wait_seconds` | 1800 | How long the first step may wait solely for available memory in an idle Linux pool. |
| `step_idle_min_percent` | 50 | Percentage that must be free for a job estimate equal to the whole pool to start alone. |
| `step_backfill_seconds` | 120 | Backfill window for legacy requests. |
| `step_count_percent` | 100 | Percentage of a measured peak plus margin charged to the pool, 1 to 100. |
| `step_small_mib` | 1024 | A measured peak at or below this many MiB before margin and scaling skips the memory wait. The grant still counts. Zero disables this. Also limits legacy backfill. |
| `step_small_total_mib` | 4096 | Combined limit for legacy backfill, which stops after twice `step_backfill_seconds`. |
| `step_growth_percent` | 25 | Linux: the pool and `MemAvailable` each hold back this share of the growth still expected of all running steps. |
| `step_growth_largest_percent` | 100 | The least held back, as a share of the largest growth of one step. |
| `step_peak_margin_percent` | 10 | Added to a step's highest recent peak to give what it reserves, in percent of the peak. |
| `step_peak_margin_mib` | 256 | The least that is added, at most 1048576. |
| `step_unmeasured_gib` | 32 | What a step without a measured run reserves if its recipe sets no `memcap_gb`: 1 to 32. |
| `step_peak_runs` | 10 | The measured runs that count as recent, at most 1000. A very high peak drops out after that many. 0: each step reserves as before its first run. |
| `step_peaks_kept` | 50 | The measured runs kept for each step, at most 1000 and never fewer than `step_peak_runs`. A higher value keeps more from then on; a lower one drops the oldest at the next run. |
| `slots` | `concurrency` (at least 1) | Builds at a time. |
| `step_jobs` | 8 | Default CPUs per step, capped by the host and the step's memory budget. |
| `step_max_parallel` | 8 | The steps that one build runs at a time. |
| `step_poll_ms` | 1000 | How often a waiting build looks again for what another builder process released. |
| `step_artifacts_mib` | 256 | What the artifacts of one step may take together, and each packed program or test file alone. 0: no limit. |
| `step_wait_report_gib` | 4 | How far a memory figure of the pool moves before a waiting build writes its record again. 0: each move counts. |
| `build_cpu_weight` | 100 | Linux: the CPU weight of an ordinary build, 1 to 10000. See [Shares of the processors](#shares-of-the-processors). |
| `gate_cpu_weight` | 400 | Linux: the CPU weight of the gate of a landing, 1 to 10000. |

With a step pool a step reserves what it was measured to use (hgl-ai#4399): the highest
peak of its recent runs plus the margin, scaled by `step_count_percent`
and rounded up to bytes, at most its limit or the pool. Estimates for extra
jobs stay whole. The memory limit is unchanged.
The runs that count are those of the same repository, unit, step and
purpose on this host, passed or failed. A step that was stopped does not count.

- On Linux, waiting checks share one second of memory readings. Two
  passes over the processes bracket the available memory reading for
  all running steps. A start requires a fresh reading under the pool lock.
- On Linux that peak is the anonymous and shared memory (tmpfs files too) of the step's
  cgroups, read every 0.5 s (hgl-ai#3068). The page cache is not in it, as the kernel
  takes that back. `peak_bytes`, which has the cache in it, counts for a step with fewer
  than four readings, one that its memory limit ended, one with a cgroup that may be its
  own but shows no nonce of the builder's commands, and one known only from a build's record.
- Before its first measured run a step reserves its recipe's `memcap_gb`, and without
  one `step_unmeasured_gib`. If the recipe has `memory_per_job_mib`, that times the
  jobs is reserved instead.
- A peak counts with the jobs of its run: with that estimate, each job that a step gets
  beyond those of a measured run adds it to that run's figure (hgl-ai#4461). The step waits
  for that reservation.
- A step whose peak is above the pool reserves the whole pool. On Linux with
  `step_pool_gib` 0 that much is never free, so such a step starts with what is free
  once no other step runs in either builder of a handover (#4491). A job
  estimate equal to the whole pool can also start alone if at least
  `step_idle_min_percent` is free. It reserves the full pool and all its
  jobs. Smaller estimates must fit in full. If an idle pool remains short
  of memory for `step_idle_wait_seconds`, the request ends as not-run and
  releases its place in both builders.
- The limit that ends a step stays `memcap_gb` (32 GiB without it), on macOS at most the
  pool. A step that uses more than it reserved goes on, and its new peak counts from the
  next run.

On macOS the pool counts each step's record. One of a builder that is gone, which holds no
file in `ledger` any more, pauses the pool until its command is ended. One of a living
builder whose ledger does not cover it closes the pool until a restart.

An SDK installation reserves 32 GiB. Once its installer runs it is charged as a running
step is: what it holds, and a share of the growth still expected.

The build's record has both for each step, `reserved_bytes` and `peak_bytes`, and `build
status` shows them as `reserved` and `peak`, the latter with the limit. `peak_bytes` is the
kernel's peak with the page cache in it, so it can be far above what the next run reserves.

`step_artifacts_mib` is no admission rule. It also holds on a lane without a
step pool, and for each step that ends after a change. A step passes only with
every file that its `artifacts` match (#3897). One that does not fit, one past
the 100 files of a step, and a link or a directory fail it. The reason names the
file, its size and the limit. There is no retry, which would leave out the same.

A copy that fails for a reason of the host, such as its disk or the ssh
connection, is tried again for `waits.artifact_copy` (#4038). If it still fails, a
step that passed ends as not run, and so does its build: that is no verdict on
the change. The reason names the file and the fault. The same holds for the
packing.

The host file's `resources` holds the figures at the start. It is install's,
so only the owner changes it. The owner's channels and the operator change a
figure while the builder runs, with one command:

    hgl-ai rules set builder.slots.HOST 4 --reason TEXT
    hgl-ai rules set builder.step_jobs.HOST 8 --reason TEXT

`null` in place of the value brings the host file's figure back, and `hgl-ai
rules revert` undoes a change. The builder follows `doc.rules.rules` and
applies a change to waiting steps at once. A running step keeps its grant.
The builder checks all of a host's figures together: with a bad one, or with
`builder` or a known figure in another shape, the last good set stays in
force. A pool that is smaller than the host file's and too
small for a built-in check is bad too, and the refusal names the check.

A step that asks for more than the pool ends as not run only if the pool was
never that large since the builder started. Where a figure made the pool
smaller, the step waits for a larger one and holds no other step back. Its
build keeps its place among the builds at a time.

After a restart with a bad set in the rules, the last good set is in force
again: what it `set` goes over the host file's figures as they are now, if this
host can have it (#3319).

`build resources [HOST]` prints a summary table of each host's limits in force,
rules revision, and refusals or unknown keys; with `--json` it shows the full
`doc.builder.resources.<host>` document, including all figures in force, `since`,
`rules_revision`, what the rules `set`, `pool_bytes`, `refused`, `unknown`, the
`retry` wait in force, and the `owner` epoch of the start that wrote it. A start
writes the row once it has taken over, and a former builder writes it no more. The
builder logs each change with the old and the new value. A row that the hub does not
take is written again later, and the figures change all the same.

A start reads the peaks from the hub's records of this host's builds. The builder
processes of a lane share those of their steps in `ledger/.peaks`, so a handover
loses none. The newest runs are those whose step ended last; its time is in the build's summary (`peak_at_us`). A
write that fails is tried again at each admission check and before the
process ends.

During handover ordinary steps in a new pool wait while an earlier live
pool has a queued step. Gates can start as soon as memory is free. Both
pools count running reservations under the pool lock. A gate that joins
an outgoing build waits for its result and leaves its priority unchanged.

While a ready step waits, the build's `status.json` records the first such
step under `admission`. It includes the requested `jobs`, the reason
(`memory-pool`, `mem-available`, `backfill` or `paused`) and the measured
pool figures. The `other_jobs`
map lists the counts for additional waiting steps by name. The builder logs
the first wait. A change to the requests or the reason
updates the report. Memory readings use `step_wait_report_gib`. An SDK installation that
waits for memory before the first step shows the same, as the step
`SDK installation`. `build status` reads the wait from the hub.

## Shares of the processors

While more work wants the processors than there are, `build_cpu_weight` and
`gate_cpu_weight` say who gets how much of them (#6634). They are weights of systemd: they
count only against what runs beside, and idle processors go to whoever asks. Nothing is
counted, reserved or queued, and admission does not look at them.

On Linux the running steps of one build share a slice, `<start>-build_<n>.slice`, inside
the slice of the builder start. It has the weight of a gate if the build is one or if a
gate has joined it, and else that of a build. A gate that joins a running build, or leaves
it, changes the weight of that slice, and no step starts again. The slice of the start has
the sum of the weights of the builds in it, as it alone competes with what is outside. So
each build has its own weight there, however many run: by default 100, and a gate 400,
against the 25 that all author runs together have from cap (`author_cpu_weight`, #6632).
systemd takes at most 10000, so with a higher sum the builds share that. A new build takes
the number of one without running steps. The next start that runs alone drops the slices
and their weights, also those of a start that ended before its first step.

A changed setting counts at once, for running steps too:

    hgl-ai rules set builder.gate_cpu_weight.HOST 800 --reason TEXT

That command needs the setting in `doc.rules.v2` (#6637). Without it the host file sets both.

The figures are not compared with each other, so a gate can be given less than a build.
Outside these slices, with systemd's 100 each inside the slice of the start, are the
commands that the pool does not admit: Git, fetches and the preparation of a checkout. A
lane without a step pool, a step on an SSH remote and a Linux host without systemd scopes
have no weights. Nor has a host whose user manager was not given the `cpu` controller:
systemd takes the setting there, and it does nothing. A weight that systemd refuses is
logged, and tried again at the next change; the step runs all the same.

On macOS both settings are read, checked and shown, and do nothing. There are no such
groups there. A process can only be made to yield, and an ordinary user cannot take that
back, so a running build could not get the weight of a gate that joins it.

## Gates go first

The operator can ask for one pushed change with
`build run --purpose iterate --repo REPO --issue N --head SHA --unit UNIT --steps A,B`.
This runs the named recipe steps with the manual trigger. No gate or automatic
release tests follow. A bridge request may instead name `test.steps` for the
tester. An empty selection is refused. List, status and log show `TEST`.
Where a worker relay denies the build document, log still returns the bytes
without a label.

`rules set builder.test_slots.HOST.REPO N --reason TEXT` limits these builds
within the host's slots. Missing or zero holds them in the queue. Raising
the number wakes waiters and lowering it lets running builds finish.
The debugger's `roles run-build` keeps its usual host slot with or without
`--tests`. It needs no TEST slot. No iterate build can supply a gate.

A build gets its checkout and its place on the host together, so a waiting build holds
neither. Among builds that can start, gates go before ordinary builds. Each free place
goes to the gate whose repository has the fewest gates running on this host.
Ties and ordinary builds follow arrival order.
A gate whose checkout is in use changes the order of no other build.
Within a step pool gates also pass ordinary requests, even after their
backfill window expires.

Artifact and release builds take turns by repository, unit, platform and
architecture across hosts. Each host records its intent before checking for
running builds and earlier intents in hub revision order. A waiting peer
returns its slot and names the build it waits for.
Different units can run together. Each borrows the first free detached task
checkout from 9300000000000000000 upwards, above the signed forge issue
range. These numbers appear in `tree list`. Tree owns the claim as for Ready,
and the builder verifies the exact head and its ancestry on main. The real
landing keeps its own task number for cleanup.

Before starting a queued artifact the builder checks for a later landing of
that unit for the same platform and architecture. A queued submission in the
ownership record counts even before its build record exists. The older build ends as
`not-run` and names the newer build. Explicit retries keep their turn.
Recipe activation uses the dedicated main checkout. Builds arriving during
the refresh wait without a slot until the recipe has been checked.

Local builds of one gate can use up to `resources.concurrency` places. Once
the first unit verifies the merge and starts execution, units with the same
repository, task, life, head and base can read that checkout together. Each
verifies the source and has its own scratch, logs and output. Additional
readers use cold build directories. Tree keeps the first build as its user
until the last reader finishes cleanup. Remote builders and explicit role
trees keep exclusive access. A queued build waiting for a known holder says
`waits for the checkout of BUILD` with its build ID.

Each reader checks for unresolved writers before using the checkout. A
failed check withdraws the offer and sends pending readers back to the queue.
On restart the builder uses the checkout key in `gate-readers/<build>` to
reclaim that reader's scratch once the writers have settled.

## What a pending record states

`doc.builder.build.<id>` says where the build is, also for a build without a
task. Nothing acts on these fields. A write of them that fails ends no build,
and the next one makes it good.

- **Queued and waiting:** `reason` says for what, in words: the checkout, a
  place on the host, recipe activation, a build that replaces an input of a release, or the end of
  a drain. `queue_position` is its place among the waiting builds of its host.
  Those whose checkout is free come first, and among them gates (see above).
  Those that wait for a checkout follow in the order asked, with gates first
  among those that wait for the same one. A build that starts at once states
  neither.
- **Running:** `steps` has a row for each step that started, ended or was left
  out, with its `selection`, `trigger_skip` or `reason`. `total_steps` counts
  only the steps that this build runs, with the packing. `usual_ms` is the
  median time of the passes of this unit on this host with the same recipe,
  stated before the first step. It is absent where there is none. Until the
  recipe is known the limit uses passes across recipes, or 15 minutes without
  history. `phase` and `progress_at` track preparation and step transitions
  through cleanup. After a minute `build status` shows `no progress for N min`.
  Host beats and repeated admission readings do not count as progress.
- **Ended:** `total_steps` counts all rows, those left out too, as the lander
  and deploy check. A build that a restart stopped states no total, and its
  running steps are `stopped`.

Expiry ends the build as a host fault (`evt.builder.not_run`), eligible for
the coordinator's automatic retry. The slot is free. The checkout stays
reserved until its writer returns and the executor proves its commands gone.
A queued build of the same change waits for that checkout, but no longer than
`build_limit` (15 minutes at zero) from the end of the last build that had it,
also where a former builder process still holds that build.
Then it ends as a host fault too, and its reason names that build. The
coordinator tries again a few times and then tells the controller once. Builds
of main wait on, as nobody asks again for a landed artifact that was not run.
See [Past a stall](#past-a-stall).
A stopped cap gets TERM and CONT, then KILL after `cap_grace` if still there.
The writer keeps the live build lock through shutdown. Each cleanup attempt
outside the build gets its own `build_limit` (15 minutes at zero). An expired
attempt leaves the checkout for a later sweep. Remote uploads use a unique
staging file outside the checkout. Only a recorded move after a successful
transfer writes to the checkout. An interrupted transfer can leave its
private `upload-<nonce>` file on the remote.

A follower that gives back its checkout and place waits for its leader with
the limit paused. It resumes with the time already spent still counted. A
new recipe uses the unit's earlier passes until it has history of its own.

## Grants

Each command runs under cap with the directories it may write and those it
may only read, named separately. On macOS a step also reads the downloads
of the dependency fetch.

- A step writes its build directory, its scratch and its Cargo home. It reads
  its checkout, tree's shared clone, the pinned mirrors, the SDKs, a compiler
  cache seed, the lane's toolchains, the directory of `checks` and that of the build's
  own checks program. Unlike v2, a step cannot write its checkout.
- On Linux the Cargo home is `cargo-home` in the checkout's build directory. The
  builder makes it before the first step. The first build of a checkout downloads
  its crates, and later ones reuse them. No two branches share it. Before the first
  step of each build the builder removes `config.toml`, `config`, `bin` and
  `registry/src` from it, so that nothing of these that a step left changes a later
  build (#3563). It follows no link there: one in place of the home or of a directory
  is removed. If an entry cannot be removed, the whole home goes. A step cannot
  read the account's Cargo home, except its `bin`, so the account's Cargo
  settings and registry credentials do not apply.
- The fetch of main runs in the shared clone and writes only that. It gets no
  grant of the checkout, but the account's settings for the checkout and its
  branch apply. A standalone repository is fetched in its checkout. On a remote, a lost
  fetch ends before the next fetch of the same clone starts, from whatever checkout and
  also between the builder and a `build shell`.
- On macOS the dependency fetch of a unit reads the whole checkout, but no `.git` in it,
  as the unit's manifest names packages beside the unit. It also reads the rustup home.
  Where the Cargo on `PATH` is no rustup proxy, it reads that Cargo's distribution
  instead: its `bin`, and `lib` and `libexec` beside it, if there is a `lib/rustlib`. It
  reads nothing else in the directory above them, which can be `$HOME/.local` or
  `$HOME/.cargo`, and nothing where that is the home or a directory above it.
- On macOS a step has the real compiler of Xcode or the Command Line Tools, whichever
  `xcode-select -p` names, right before `/usr/bin` on its PATH, and `SDKROOT`. Apple's
  `/usr/bin/cc` needs the account's own temporary directory, which no step has. So does a
  recipe that names `/usr/bin/clang` by its path. The builder looks once, and again if
  the compiler is gone: restart it after another choice. Without one, `builder health`
  has a failed `compiler` check, and a build is not run and says why.
- A macOS step writes its output into a pipe, and the builder all of it into the log.
  On macOS a step can open `/dev/fd/1`, but cap does not grant the link `/dev/stdout`.
  Native Linux jobs also use a pipe so the builder can restore host paths in the log.
- A Git query reads a tree checkout and its clone, and writes neither.
- The first SDK of an empty folder is installed in two runs. The first, `provision-hgraph-deps.log`,
  has the network and writes the new dependency directory. It needs `micromamba` on the
  builder's PATH, and reads a private copy of it. The second builds the SDK, as for each
  later one, and only reads the dependencies. Both share the hour of one installation.

A build of main may install a missing SDK. So may a gate or Ready build of the unit
`repository`, with the installer pins of the recipe that `recipe activate` installed
from main. The tag is that of the job's compiler. Without an activated recipe, and for
any other build, a missing SDK ends the build as not run.

An install writes the path and size of each of its files to `.hgl-ai-files` in the SDK.
The builder compares them at its start and when a build selects the SDK, not at each
heartbeat. It no longer offers a damaged SDK: a lane that can install it does so again.
An SDK without the list is served unchecked.

cap grants no home, and Git stops at an account configuration it cannot read.
Git that the builder runs gets a private copy of the system's and the
account's configuration, with the includes that hold for the command's
repository. Only a command that uses the network gets all of it. Any other gets `safe.*`. Keep the forge credential in
that configuration (`http.<url>.extraHeader`): a credential helper or a key
file that needs the home does not work. A step gets
`GIT_CONFIG_GLOBAL=/dev/null` unless its recipe sets another.

### Repository-built resources

A native builder can keep a directory produced by the repository for its tests.
For example, a root recipe can declare

```toml
[[resource]]
name = "support_lib"
mode = "plain"
platforms = ["linux", "macos"]
paths = ["lib/**", "scripts/build-support.sh"]
run = "sh scripts/build-support.sh plain"
output = "out/support"
```

During packing, the producer runs from the recipe directory under the step
sandbox with the default memory and time limits. Only the tracked files
matched by the checkout-relative globs are copied to its read-only source
tree. Include the producer scripts and any generated sources there. The
producer has private scratch and a fresh `HGL_AI_BUILD_DIR`. Write the
directory named by `output` beneath it. Links and special files are refused.
The producer reads the same SDK directories as a build step, including
verified SDK installations and their dependencies. The builder sets
`HGL_SDK_<NAME>` before expanding recipe variables. The producer has no
access to earlier build outputs or the resource store.

The input key covers the resource declaration, repository and recipe
directory, selected file names, contents and executable bits, recipe
environment, host, platform, architecture, toolchain, SDK prefixes,
read grants and the verified commit for each installed SDK tag. Builds
with the same key wait for one producer. The builder checks the SHA-256 of every
copy. The private store under `resource-store` keeps up to
`step_artifacts_mib` of tar data in all, dropping the least recently used
idle entries first. Zero removes the limit. Each build publishes its own
copy under `artifacts/@resource/NAME/MODE.tar` with its other artifacts.
If busy entries prevent eviction, the build still uses its verified copy
and the store skips saving a new entry.

The build reports the key and `made`, `taken` or `missing` in `resources`.
A failed producer or an executor without a local sandbox leaves the
resource missing. A test can ask for `resource:support_lib/plain` in
`needs`. The tester verifies the digest, grants read-only access and
sets `HGL_AI_RESOURCE_SUPPORT_LIB` on success. Keep project-specific
environment mappings and the fallback for a missing library in the tests.

## The Rust of a checkout

On macOS, before the dependency fetch, the builder reads the channel of the checkout's
`rust-toolchain.toml` (or `rust-toolchain`): the unit's own, else the one at the root.
With rustup it installs that channel.
Without rustup, as in a Mac build home (`packaging/v3-macos`), it compares the channel
with the `rustc` on its `PATH`. `1.100` allows each release `1.100.N`; `stable`, `beta`
and `nightly` allow their own kind. A dated channel needs rustup, as `rustc` does not
name its date. If they differ, or `rustc` does not run, the build ends as not run and
its reason names both versions.
Repair: put the named distribution in place of the old one and set
`[builder].toolchain` to its fingerprint. A checkout without the file is not checked.

## Placement

With one hub identity leave `peers` empty. For the per-host layout
(#2680), `host` must match the suffix of the builder's hub identity.
In each host file add one `[builder.peers.<host>]` per other installed
builder. Set `platform` (`linux` or `macos`), `arch` (`x86_64` or
`aarch64`), `slots` (default one) and `sdks` (an array of SDK keys,
default empty). Match the peer's actual settings. The local row comes
from the executor. Drain is a queue fallback. Retired and handing-over
builders take no new work. Work that only a builder in handover could run ends as
work whose builder is away does (below): its successor is about to start (#3219).

Set `[builder.waits] ready_placement = true` on participating builders to
place new Ready requests through the coordinator. This live switch defaults
to false. Enable it only after Bridge and Roles understand Ready alternatives.
Explicit hosts keep their route. A platform pin limits the candidates.
Otherwise the default and the other complete pairs offered by Roles are
eligible. A repository build with no platform uses the recipe's targets.

Each candidate needs a current sign listing the repository, the unit's own
recipe on that host with a step for its target, a live tester there (by the
tester's `alive.v1`, `silent_after` included) and both queue snapshots.
`doc.builder.recipes.<host>` lists each host's recipes by digest, with the
texts in `doc.builder.recipe-text.<digest>`. Full queues count. A pair of which
either half drains is only the fallback. A pair whose plan takes a reserved
check name is left out if another offered pair has none. Windows is never
placed: its tester cannot read the files of such a build yet. A Ready for
Windows alone keeps its former way.

Builder and coordinator each serve one request at a time. So neither waits for
the other in one: the builder accepts a Ready, or an `again` of one, and
refuses it at once without a pair. Before it answers, `doc.builder.build.<id>`
is there, queued at that builder and with `placing`, which no builder starts.
So the lander's stops, `status` in a turn and every other reader of the builds
find it. The builder that accepted it then asks the coordinator, or any other
while that one is away, and saves the choice in `placing.choice`. The chosen host
checks eligibility again and writes its own start in place of that record.
Another choice is made only once that host is not eligible. All of this survives
a restart and a switch change. A stop, the end of its task or `end`, which any
builder can do, ends it as not run. The event of that end is tried until it is
sent. A retry of the coordinator that another build has answered with a result
meanwhile ends without an event. Where the hub does not say whether it took the
accepted record, the reply waits until it does.

An `again` that is delivered again keeps the time of its first delivery in
`doc.builder.first-asked.<id>`, and so its build ID. A stop of the former build
ends a retry of the coordinator, but none that a seat or an operator asks for.

An `again` keeps a host that the first asker named, but not one that the kit
passed the ask to. After `absent_for`, a takeover chooses again. A takeover, a
rebuild and an `again` of the coordinator go to active pairs only.

A build ID that is promised before its record is held in
`doc.builder.reserved.<id>`. It is first wanted, and held once there is neither
a record nor a landed artifact's claim. Every other build looks for that note
after its own record or claim: a wanted note goes, and before a held one the
build goes. A landing then takes its next ID, also once the holder has its
record.

When the tester fences an automatic release after its grace period, the
original pass keeps its files. Its replacement link commits one rebuild ID, held
before that. The fence ends that ask alone: work that it shares stands for the
others. Only a fence of an automatic release run by the whole agreed plan
counts, also of a retry of one, and with no other build that answers the ask.
One that may still answer is waited for. No other run of the tests on the fenced
build counts, with a result or without: the fence voids them. `fresh` of a build
that has such a link is refused. `fresh` of the work that it shares keeps the link
as the answer. `fresh` of a build that shares work first notes itself there in
`freshening`, which holds up the fence and which no reader goes by. `replaced`
follows once the work is replaced and that build is submitted, as another one can
have its ID until then. If the work is not replaced, the refusal or the next start
takes the note back. A linked rebuild starts only with the proof of its target,
its asker, its pair and the fence, however it came into the queue. A retry of it
needs the same proof, and `again_of` has to lead back to it, from each record to
the one under that very ID. A link that also has
an `override` proves nothing.
Builders follow tester records from startup and retry missing successors
at `look_retry` until a live pair can rebuild under the original request. A
stop or the end of the task ends it. An ask that names a life of its task ends
with a close after that place in EVT.

While it takes requests, a builder writes `doc.builder.sign.<host>` every
`waits.alive_every`, and at once when its waits, its remote executor or
`refuses` change. Before it stops taking requests it withdraws the sign, so its peers take it
as away at once. SIGTERM and SIGINT are such a stop: the builder ends after its
running builds, or at once as a standby ([Running](#running)).
At startup and after each successful `recipe activate`, the builder lists
`buildable_repositories` in its sign (#6505). A repository needs one installed
recipe with a step for the executor's platform and architecture. Snapshots
do not count. An empty list means none. An absent list means unknown, as
with an older builder, a scan in progress or a failed directory read.
Scans allow beats and withdrawal, and a share of the recipes goes on across
beats. A failed sign write leaves snapshot
sharing intact and the next beat retries with the latest list. Placement
still checks the requested unit, steps and SDKs.

The sign says how long it holds (`waits.alive_for`) and whether the
builder can run a build now (`runs`). Its age is by the hub's times alone: a
reader writes `doc.builder.mark.<its host>` to learn the hub's time. Once
the sign is too old, or while it does not run builds, the peers take the
builder as away and give it no work. An artifact claim that it has not
submitted moves to a live builder that can serve it. A submitted one stays until
its builder has been away for `waits.absent_for` (below).
With no live builder for it, a request or a landed artifact ends as not run
with the builders and the reason. Any builder finishes such a result if the
one that wrote it stops. A release whose inputs only a builder that is away
has ends the same way. `again` places it anew, and a builder that comes
back does not run it by itself. This has no `no-builder` cause, which says
that no builder could run it, whether up or away. The landed task's place
stays until the retry has a result or no builder that could run it is left:
each is retired or no longer in the host file. A read or retry of work on a
builder whose sign is too old is refused with the reason. One without its
executor still gives its logs and artifacts. The kit keeps the first
destination of a request, so one passed on just before its builder goes down
gets no answer: ask again under a new envelope id. Of a `log` or `artifact`
request, which only reads, it keeps no document (#4858). Update all builders
together, as one from before this rule gives no sign of life.

A builder that is away for a short time, as a laptop that sleeps, keeps its builds.
After `waits.absent_for` a peer takes over each queued and running one, without a
person (hgl-ai#6162):

- The peer must be up, take work now (no drain) and be able to run the build, by the
  rules for a new request. The build gets the platform and CPU that it had. A
  build whose ask names a host, a checkout or the artifact of a build stays, as does
  one that a worker asked of the builder beside it by naming no platform. So does a
  release until a peer knows its packages and has them all, and one that has chosen its
  packages already. They wait for their builder, or for `override end` ([Past a stall](#past-a-stall)).
- It keeps its ID and what was asked, and starts from the beginning. `moved` in its
  record has each former builder and the time. Whoever waits for the build
  gets one result, from the new builder.
- If the former attempt had chosen the commit of main to compare with, the new one uses
  the same commit and recipe (`resolved`), wherever main is by then. If it cannot, the
  build ends as not run with the reason. A peer takes the build only if it can do what
  that recipe needs. Without a copy of that recipe it leaves the build where it is.
- The built-in checks are no part of that. Each host has its own choice of the program
  ([The rules of main](#the-rules-of-main)), so a build that moved is judged by that of its
  new builder.
- One write at the revision that the peer read decides. Of two peers one gets the
  build. The peer looks at the sign right before it. A builder that is back by that look,
  or that writes the record before the peer does, keeps its build. A sign between the
  look and the write is too late: the builder then stops its attempt.
- After that write each write of the former builder fails, so its late result is not
  told. Once it is back it stops its attempt, frees the checkout and drops the files.
- What the lander cancelled meanwhile, and a build of a task that has ended, ends as
  not run on the peer.
- A pass or a failure that the builder saved and did not tell before it went away waits
  for it. The lander takes a result only from the builder that made it. That a build did
  not run is told by the peer.
- A builder that never gave a sign, or whose sign holds, loses nothing. One that was
  told to stop renews its withdrawn sign while its last builds run, also at once when the
  waits change. That sign says for how long they are its own (`keeps_secs`, as long as
  `waits.alive_for`). After a handover it does so too, except while a sign of the new
  builder holds. A builder that stops also counts the builds that another one here finishes.
- The new build of a `fresh` that was saved and not submitted waits for its builder.
- Update all builders together: one from before this rule does not know that a build it
  had can be another's when it comes back.

The sign was at `doc.builder.alive.<host>` before, which is now the kit's
`alive.v1` (#4020). A builder deletes its own old sign there at its start. Update
all builders together: an older one and a new one each find no sign of the other
that holds, take it as away and give it no work.

Keep each service root outside checkouts, and checkouts outside it. On every per-host instance
install each unit's landed recipe as `<root>/placement/<unit>` for `hgl-ai`
and as `<root>/placement/repo=<repo>/<unit>` for any other repository.
Run `recipe activate UNIT --host HOST` on behalf of each instance, with
`--repo REPO` for a repository other than `hgl-ai`, to refresh that copy
and keep a snapshot under `<root>/placement/<sha>/`.
Activation and startup share commit-specific snapshots on the hub.
Ready uses the installed main recipe. A request that names a recipe
commit uses only data for that commit. The lane verifies the checkout.

A request that names a test twice in `test.steps`, or none, is refused: the
tester would refuse the event, and the asker would wait for good. A build
that an older builder accepted so ends as not run with the cause
`invalid-request`.

For pre-activation lookups, set `[builder.placement_sources]` entries
by repository to existing, up-to-date Git object stores on each
executor. Use full repositories with the required commits and history.
Placement reads them without making a tree or fetching. If an object
is missing or a candidate recipe or package list is invalid, the lane
checks it at checkout on the requested platform.

A release needs an exact package list from the configured Git source
or from `recipe activate release --host HOST` at the release commit.
Activation saves the required versions in `packages.json`. Placement
requires all inputs on one host. A landed release waits for pending
builds that could supply the required versions. The host with complete
inputs can take over an unsubmitted claim. Owners record directory
presence at completion and startup. The destination rechecks local
directories before admission and verifies versions and files at checkout.

A landed package goes to the builder that has most of the others of its
commit's list. Of builders with equally many, the one with more built at that
commit comes first. A build of another commit that still waits or runs counts too,
once its version is known from its record, a snapshot or the Git source. So the
packages of consecutive landings meet on one host, which can pack the release.

The kit forwards a shared request once. The builder that it passed an artifact
request to looks at the packages again. If another builder has more of them by
now, it refuses the request and names that one: ask again, with `--host HOST` to
be sure of it. On a tie, or where the request names its builder, it stays.
Without the recipe of the commit, only a builder with all the SDKs of this one
counts.

Reads and retries follow saved work. For a `no-builder` result, one whose
builder was away, or an unpinned release missing inputs, retry uses the original request and
current inventory. A worker defaults to its own installed builder, a
tree pins its host and a custom build follows the named artifact. Each
landed platform has one hub claim. Its revision fences reassignment,
submission and terminal settlement. The committed claim can restore a
missing build record on restart. Whoever makes or moves a claim wakes the builder it is for,
which takes it at once: its own delivery of the landing can come much later, as a builder that
has just joined first reads all earlier events (#6591). Each builder also looks through its
claims every `waits.claim_look`. As often it looks at their ages, apart from that: one without a
build after `waits.claim_late` is a warning in its log, once, and of the `artifact claims` check
in its health. Each host waits for all platforms
before removing its own task place. Completion wakes pending cleanups. A
pending join also retries after 30 seconds if a wake fails or tree
removal is busy.

## The target of a change

A gate or Ready build of `hgl-ai` is of the unit that the change is one of
(#2688). The builder asks `checks change`, of the program that judges the build (The
rules of main), for the areas before it reads a recipe or reuses work of the tree. It sends the changed paths itself,
from immutable Git objects: a gate's merged tree against its base, Ready's tree
against the merge base of its head and the fetched main.

| Areas | Ready | Gate |
| --- | --- | --- |
| one `units/<unit>` | that unit | that unit |
| `kit`, also with locks of units | `kit` | `kit`, or any unit on main |
| `contracts` | `contracts` | `contracts` |
| `other`, also with `contracts` | `repository` | `repository` |

For a gate at a train tip (#6506), apply the table to each member. The builder
walks the first parents back to the requested base. Each `Batch: merge #PR at HEAD`
must name its second parent and a distinct PR. The final PR routes the request.
Replay each merge with its first parent's attributes and check that the branch
and the merge select the same target. Any target of this union can build at
the tip, even if a later member undoes the change. The work key includes both
base and tip because the checks judge the chain. Ready still checks one change.

Everything else ends as not run with the cause `invalid-request`: another
unit, a change that `checks change` refuses, one without a file, and an answer
that names no areas. `iterate`, `custom`, `artifact` and `release` builds and
other repositories have no such rule. Ready keys from before it (`ready.v2`)
answer no gate.

## The rules of main

The built-in checks of a build of `hgl-ai` are those of its own main (#4453): of the base of
a gate, of the fetched main for a role's build, and of the landed commit itself. The
installed `checks` knows the rules of its last update only.

- **Which program:** the newest passed artifact of `units/checks` on this host whose version
  that main holds. If there is none, the installed one (`checks`, `remote.checks`).
- **Why not built from the tree:** the artifact was built from main and is there already, and
  its change passed its tests. A build of it would add a compile of the kit to the first
  build after each landing, and could fail for a reason of the host.
- **Until the artifact of a new rule is built** the one before it judges. What that finds
  wrongly in main fails no build, by the next rule. In a file of the change it does.
- With several builders on one platform, only the one that built the artifact has it. The
  others use an older one of theirs, or the installed one.

**Past a landed program that cannot judge** (it fails on every tree, so its repair and its
revert fail too): name its version in `checks_skip` of `[builder]`, a list of commits with
12 to 40 digits each, and restart the builder. The program before it judges then, or the
installed one. A refusal of `checks change` names the program and its version, and `build
list` has the artifacts of `checks`. Do so on each host that has the artifact. Remove the
entry after the repair has landed: it only names that version. The builder never goes past
a program by itself, since it cannot tell a fault of the program from one of the change.

A step runs the program as `$HGL_AI_CHECKS`, which no recipe can set, and cannot write it.

**A fault of main:** when `checks-contracts`, `checks-units` or `checks-literals` finds
something, the builder runs the same program on the commit that the change starts from. If
each finding is there too, and none is in a file that the change touches, the step passes.
Its `reason` says that it is a fault of main or of the rules, names the files and the
program, and its `exit` stays 3. The log of the comparison is `<step>@main`, which
`req.builder.log` serves by that name. The builder
passes such a step and does not end the build as not run: main has the fault with or without
the change, and the repair of a wrong rule must pass too. A build of main itself has no file
of a change, so its findings never fail an artifact or a release: a release packs what has
landed, and a new rule that an older file breaks must not hold it up. The alert below tells
it. Any other finding fails the step as before, and so does a program that could not judge.
If the first run judged nothing or its comparison did not finish, the findings of the retry
are compared in the same way. The retry and each comparison share the time of one attempt.

**One alert:** the builder sends `evt.builder.fault` for such a fault, once.

- A fault is known by its repository, its step and the finding's rule, file and message, and
  not by its line, the commit, the build or the program. `doc.builder.fault.<repo>.<step>`
  holds what was told, so that holds for every build, builder and start.
- The message is redacted and cut at 16 KiB before its key is made. So two findings with the
  same rule and file whose messages differ only after that count as one.
- An event names only the findings that were not told before. A fault that no build met for
  `waits.fault_known` is forgotten.
- `main` in the event is the commit that the change starts from, and the text names it. It
  can be older than the newest main, so a fault that main has repaired since can be told
  once.
- A build leaves all that it met in `faults/<build>` of the builder's `root`, before its
  result, and does nothing on the hub for it. So an alert holds up no build, no result and
  no start.
- Beside its builds, and at its start, the builder compares that with what was told. The new
  findings are counted in an event and known in one write of the document, and the file goes
  after it. While the hub is away it tries again after `waits.result_retry`. An event sent
  again keeps its id. So neither the hub nor a restart loses a fault that a build with a
  result met, while the disk of the builder stays. A build that was cut short tells
  nothing, and the next one that meets the fault does.
- An event shows at most 256 KiB of findings, and `total` counts all of them.
- A document holds the keys of 20,889 findings, those met last. One left out is new to the
  next build that meets it. So where one step finds more than that in main, each later build
  that meets them sends one more alert, until main or the rule is mended.

**Reuse:** the program is an input of the work, by its version and build, or the installed
one by its content. A Ready pass answers a gate only while the same programs are there.

## Reviewed plans

A target without a recipe of its own on main is built by a plan that landed
before the change: `plans/<repo>/<target>/` of this unit, with `recipe.toml` and
`tests.toml` as a unit has them. The builder reads it by Git object at the pinned
main, a gate's base. The candidate's own copy counts for nothing. A change of a
plan is a change of this unit, and is in force once it has landed.

- `kit` and `contracts` always have one, and both run in `kit/`: the whole suite
  of the kit, and its test program `contracts`. A `recipe.toml` in either
  directory counts for nothing.
- A first unit, one that main does not have, needs a plan of its name. It also
  holds `unit.toml`, each file of the unit that a step names, such as `pack.sh`, and
  the unit's `scripts/`, `rehearsal/` and `rehearsal.toml` if there are any. The
  candidate must have each of these files with the same mode and content, and no
  other of the packed ones. This platform must be in its `platforms`. Once the unit
  is on main its own recipe applies, and the plan can go. A unit on main whose recipe
  is missing or broken is no first unit.

A plan leaves out nothing: `left_out`, `[release]`, `on` and `paths` are refused,
as are links, a file without a step for this platform, and a name of another unit
or repository. `recipe activate` installs a plan on every builder host without the
checks for this platform, so another host can pass a request on; a build still
requires this platform. A step may not name a tracked file of the candidate that is
not in the plan. A gate or Ready build by a plan takes no `steps`, and there is no
artifact by one.

The work key has the recipe, as ever, and the tree id of the plan's directory: a
change to `tests.toml` or a script alone is other work. The key of a Ready pass
has the main that it was built against.

Registered plans for first units (each unit's author copies the four files unchanged):

- `scheduler` (hgl-ai#5242): `tests.toml` names the library's (`hgl_ai_scheduler`)
  and `contracts`.
- `slack` (hgl-ai#5317): `tests.toml` names the library's (`hgl_ai_slack`)
  and `contracts`.
- `seat-kimi` (hgl-ai#5346): `tests.toml` names the library's (`hgl_ai_seat_kimi`).
- `watcher` (hgl-ai#5243, for #2399): `tests.toml` names the library's
  (`hgl_ai_watcher`), `unit` and `contracts`. `unit.toml` lists the
  documents that a stall comes from, with `doc.scheduler.heartbeat` for
  `scheduler_stale`.

Each unit names its integration programs in its separate `integration.toml`.

The rules come from v2 at `9fb8f993` (`crates/build-client/src/recipe.rs`, and the
prepare steps in `crates/build/src/driver.rs`), where a recipe is read from main
and never from the candidate. Their tests run here as the recipe, driver and
`stamp` cases. Left out: recipe revisions in the service's store, since a plan is a
file of main.

## Ready builds on current main

Each repository defaults to `head`. To opt in, set the same live host-file
setting on all builders that serve the repository once its testers accept
`evt.builder.built.v4` and its coordinator handles Ready conflicts.

```toml
[builder.waits.ready_mode]
hgl-compiler = "merged"
```

Set the value to `"head"` or remove the entry to return to head-only builds.
The builder reads the choice when a Ready gets its slot. In `merged` mode
it fetches main in a detached pool checkout and records the commit before
asking tree for the same merge as a gate. The branch stays untouched.
A Batch tip keeps its existing checkout policy. A build that changes hosts
or waits again keeps its choice. Later landings trigger no new work for
that Ready.

A merged Ready uses the build recipe at the pinned main commit, just
like a gate. The merged checkout supplies the test list and matching
dependency revisions under [the pin rules](#the-pins-of-a-build).
The rules for targets with a reviewed plan still apply. The v4
result names the author's `head`, the pinned `base_sha` and the merged
`tree`. Tests use the packed files of that build. A merge conflict ends
before any step and publishes `evt.builder.not_run.v1` with `conflict.head`,
`conflict.base_sha` and the first 20 distinct conflicting paths in UTF-8
byte order. Coordinator handles notification by head.

## Comparison base

A step with `HGL_AI_REQUIRES_BASE` in its env receives the job's
prepared base as `HGL_AI_BASE_SHA`, or `none` without one. The recipe
and caller cannot set that variable. A gate or merged Ready prepares its pinned
base, and a head-only Ready prepares the commit it compares against (the merge base
of its head and `main`, recorded in `base`). Without a comparison base,
a strict step (any value other than `fallback`) is skipped with that
reason and the build is not red; a `fallback` step still runs its own
comparison. On an implicit iteration with no base, placement ignores
the strict step's SDKs and tools, and does not pick a host where
nothing else would run. Such a build has not run in full. A marked
recipe adds the base to the work and admission identity. Without a
base, a fallback may read a ref that moves while it runs, so the job
shares and replays no result. Its Ready result answers a gate only when
the Ready job had a prepared base, and only for that exact base
(#5687).

In `hgl-ai`, a Ready build at a Batch tip stores no Ready key. Its gate
must prove the chain and routing PR first. Other repositories also omit
the key at a Batch tip when the Ready pass could answer a full gate.
Those repositories use `ready.v6` for all units except `repository`,
which uses it only for full plans. Non-full `repository` plans and all
Ready builds in `hgl-ai` keep `ready.v5`. A gate accepts only keys from
the policy that applies to it.

## The steps of a whole repository

A gate or Ready build of the unit `repository` has one plan for the steps of
both recipe files (#3548): the landed `recipe.toml`, with the checkout's pins
(The pins of a build), and the checkout's own `tests.toml`. It follows v2's
rules for `on`, `paths` and `needs`. `inert` is read from `recipe.toml`,
`[release]` from `tests.toml`, and each counts for both files. No other build
has a plan, and no path leaves out a step of one.

- A gate or merged Ready is compared with its base, head-only Ready with the merge base of its head and
  the fetched main. The record and the event name that commit in `compared`,
  and `test_plan` has a row for each test step of this platform and processor.
  Reused work has both too. These results use `evt.builder.built.v2` except for merged Ready results, which use v4.
- No path leaves out a step if the change touches `recipe.toml` or
  `tests.toml`, if `full` is asked, or if any part of the comparison gives no
  answer. In the last case `compared` is absent.
- A change to a `[release]` path runs the night's steps. So does a build
  without a comparison if there is a `[release]`, since it may be such a cut.
- A step name in both files, also with the candidate's `recipe.toml`, ends the
  build as not run. To move a step to the other file, give it a new name.
- `compared` and `full` are part of the work key if a step of either file has
  `paths` or there is a `[release]`: the same tree on another main is other
  work. A Ready result answers a gate only for the same `full`, and not if it
  is older than this rule.
- No step is offered the changed paths (`HGL_AI_TEST_SELECT`): each that runs
  runs whole. `tests.toml` is packed even if every step is left out.
- Placement does not read `tests.toml`. It chooses a host without counting the
  SDKs that only a night's build step needs.

## The pins of a build

A gate or Ready build uses main's `recipe.toml`, with one exception (#4140): the
`rev` of a `[[git]]` entry is that of the commit that is built. So a change can
raise a pin together with the cases that need it.

- **Which entry:** one with the same `name` and `repo` on main and in the commit. Any
  other difference waits for the landing: a new or removed entry, another `repo`,
  `cargo`, `[[source]]`, `env` and the steps.
- **Which commit:** for a gate or merged Ready the head merged onto main, for head-only Ready the head. A gate of a
  branch from before a raise has main's new pin.
- **It has landed:** where the `rev` is not main's, the commit must be in the history of
  `main` of the pinned repository, else the build ends as not run and names both. An
  older commit is allowed, for a revert. `iterate` and `custom` builds do not check it.
- **Log:** `@pins.txt` among the build's logs names each pin that is not main's, with both
  commits. No step's log can have that name.
- **SDK:** the installer pins stay those of the activated recipe (Grants).
- A reviewed plan takes no pin from the commit. Ready keys from before this rule
  (`ready.v3`) answer no gate.

## Commit stamp

Deploy verifies a roll by `running_commit` in the started service's `up`.
An artifact build of `hgl-ai` compiles with `HGL_AI_BUILD_COMMIT` set to
the unit's version, taken from the verified checkout of main. No other build
has it. The stamp is part of the work and admission identity: a gate's pass
does not answer for the artifact, and a later request for the same version
and tree reuses the stamped work. Other repositories have no stamp, so a gate
answers for their artifacts.

Only the builder sets the variable. It drops it from a recipe's `env`, and
refuses a build before a step runs if a step's `run` names it. The check also
follows literal paths to tracked shell scripts run by the recipe, including
files they source. It resolves relative paths from the step directory and
follows literal shell directory changes. A gate and a Ready build of `hgl-ai` apply the same check
to the landed and candidate recipes.

A script can still change the variable without its name, as `env -i` does. So
the `pack` step also fails if the program `hgl-ai-<unit>` of a service, from
Cargo's messages or a step's `artifacts`, does not hold the stamp. A unit is a
service where its `contracts/<unit>/hub.toml` has an `identity`. This finds a
lost stamp. It does not prove which commit `up` reports.

The build record holds the stamp in `stamp`. At its start a builder replaces
each of its host's passing `hgl-ai` artifacts without one, as `fresh` does,
and builds it again, releases last. That holds for the replacements that a
stopped start had saved too, and a queued release waits until each record has
been looked at. If another build has taken the ID of a replacement, also of one
by `fresh`, the builder gives it a new one in both places. A queued release
waits, without a checkout or a slot, for each build that replaces one of its
inputs on this host and is pending, or saved and not submitted yet, unless
another package of that version is there. If an input is replaced after the
release has left the queue and before it has chosen its packages, or while it
waits for the result of an equal release, it goes back to the queue, provided
that the new package is there or still to come. Deploy refuses a replaced build, also in
a roll that has already chosen it, and rolls the new one after its tests.

## Files of the landed commit

The record of an artifact build has in `files` what deploy and the hub's rights
need of the landed commit, by path and with the whole text (#4085): the unit's
`unit.toml`, each `contracts/<owner>/hub.toml` and, for the unit `release`, its
`release.toml`. The builder reads them by Git object in the verified checkout of
main, also where a gate's work answers the build. A link in place of one, or a
text that is not UTF-8, ends the build as not run. No event has `files`, and `build list`
leaves it out: `build status ID --json` shows it (human-readable `build status ID` shows
the count). Records from before this have none, and the builder does not add it to them.

## Compiler cache

Native Linux jobs use a private user and mount namespace for each recipe
step. The checkout appears at `/mnt/hgl/src`, the output at `/mnt/hgl/build`
and each installed SDK directory at `/mnt/hgl/HGL_SDK_<NAME>`. The checkout's
Cargo home stays under the build directory at `/mnt/hgl/build/cargo-home`. Later steps
see the same names, including in CMake files. The lane needs a non-root
account, unprivileged user namespaces and an existing `/mnt` directory.
Keep job and SDK roots and their resolved targets outside `/mnt`, which
the child covers with a private tmpfs. The builder checks these paths
before setup. Aliases to supported directories work.

The builder first tries private mounts in a child process. If the host
refuses them, the builder warns once and remembers the refusal for the
life of the process. Jobs then use host paths and share less of the C++
cache. Other trial errors stop the step and leave the next job free to
try again. After a successful trial, a failure setting up a step's mounts
stops that step before the recipe runs.

The supervisor keeps the real paths for grants, collection and cleanup.
It translates the names in logs and parsed failures back to those paths.
On Linux the cache key includes the selected SDK tag and commit. Native
jobs also key on each installed SDK directory's guest name and resolved
host path, so changing a target invalidates reuse across jobs. Precompiled
headers retain their existing bypass. Foreground checkouts and macOS keep
their host paths.

Rust steps have no compiler cache. The builder ignores a former `sccache`
setting and passes no `RUSTC_WRAPPER` or `SCCACHE_*` of its own environment to
a step.

A C++ step can opt into ccache. Each call is keyed on its preprocessed source, so a hit
still runs the preprocessor. A build never waits for a lock of the store of seeds: while
another build has it, this one goes on without a seed, or keeps no candidate. A passing
`gate`, `ready`, `artifact` or `release` build on the unmodified landed recipe publishes
its cache as a candidate; the next build whose fetched `main` first-parent history holds
that tree promotes it to the lane's seed (#5707). Each seed lives sealed read-only under
`<work_root>/.builder/cxx-store/entry-<nonce>/cache`, outside every job and checkout, and `cap` grants
later steps read-only access to that directory alone (`--readable`, never `--writable`,
under Landlock on Linux and Seatbelt on macOS). `<work_root>` is tree's. A build's cache
gets there by a rename, which cannot cross a mount, so the store is not in the builder's
own root (#6257). A link in place of `.builder` or `cxx-store` there is not followed: such a
builder saves no cache. Where the cache of such a build cannot be saved, its summary and
`build status` say `C++ cache not saved: <reason>`.

Operator rule (#3101, #3894): on a builder host, or anywhere its steps can
reach, run no server that starts programs for a client it does not
authenticate. An sccache server is the example: it starts the compiler that a
step names, outside the step's sandbox, grants and limits. The rule holds for
every transport: a Unix socket, a TCP port on loopback (sccache's default is
4226) or a TCP port on another address. The sandbox does not stop a step from
reaching such a server over TCP.

A server that the step starts itself is fine: it runs inside the step's sandbox
and limits.

## Commands

The build group accepts `run --request FILE`, `again ID`, `status ID`,
`list [UNIT]`, `log ID`, `speed`, `resources [HOST]`, `shell ID`, `recipe FILE`, `recipe activate UNIT [--repo REPO] [--host HOST]`
and `override WAY ITEM [STEP] --reason REASON`. The operator sends both
override and recipe activation requests under the operator identity.
`override fresh ID` builds again and replaces the result of `ID`. Other requests
may have had that result as their answer. Of each asker the last such request, if
it has asked for nothing since, is answered with the new result too (#3847). The
override's record (`evt.builder.override`) names those builds in `after.answers`,
and in `after.again` the old ones that this builder could not answer: run `build
again` for each.
`list` takes `--repo REPO`, `--status STATUS`, `--platform PLATFORM`, `--host HOST`,
`--purpose PURPOSE` and `--limit N` (#5379, #5506). A build is shown if it fits UNIT and
each filter given, also a landed artifact that no builder has taken yet, whose status is
`queued` and whose host is the one that it waits for. Without `--json` it prints an aligned table (`ID`, `STATUS`, `REPO`, `UNIT`,
`PLATFORM`, `HOST`, `PURPOSE`, `STARTED`) or `no matching builds` when none match; with
`--json` it prints the JSON array of matching records. `--limit N` gives the N newest of
these by the time in the ID, newest first; without it the order is not fixed. A bad value,
a repeated flag or an unknown option is a usage error.
The claim of a landed artifact stays after its build has ended (#6659). `list` without
`--limit` reads all claims and all builds in one stream each, and waits until both are whole
or fails. `list --limit` and `resources` go by the names, and look up a claim that has no
build among them: the list from the newest on until it has N, `resources` all of them, 16 at
once. One that has a build after all shows that the listing lacks builds, and they read the
whole as `list` does. A listing that lacks claims, or only builds without a claim, is not
seen (#6663): `list --limit` can then leave a build out, and `resources` can count too few as
waiting. A turn's relay has no such stream: there the build itself is asked
for before an artifact counts as not taken.
`speed [UNIT]` takes `--repo REPO`, `--unit UNIT`, `--platform PLATFORM` (`linux`,
`macos`, `windows`, or `<os>-<arch>`) and `--limit N` (#5451). It summarizes matching
passed builds that were neither reused, replaced nor run with `without`, taking the N
newest by the time in the ID when `--limit` is given; a bad value, a repeated flag or
unit, or an unknown option is a usage error. Without `--json`, `speed` prints a table of
group (`repo/unit/platform-arch`), count, p50, p90, max duration and hosts, and
`resources [HOST]` shows each host's slots, slots in use, waiting builds (also the landed
artifacts claimed for it that it has not taken yet), CPUs per
step, one-minute load, memory pool, rules revision and status. `--json` includes
the full figures and refusal details.
`status BUILD` prints a human-readable summary of the build (identity, commits, step
outcomes and any `way_out` command hint) without `--json`, and the full build record
(including `way_out` and any artifact `files`) with `--json`.
`build --help` lists the commands and reads no setting. In a turn, where
`HGL_AI_RELAY` is set, the commands that ask or read go to the turn's relay and
read no host file. An override that names a host is refused there. `serve`,
`shell`, `drain`, `resume`, `handover`, `retire` and `waits` always use the hub
of the host file.
A worker reads with `log` only the builds of its own task (#4334). An artifact or
release build is of no task. A reused result is read under the ID of the task's
own build. A `log` for a step that is not there names the steps that have one.
`override` alone lists the ways. Each takes `--thread ID`, the thread of the owner's
direction, and `--id ID`, to ask again under the id of a request that got no answer.
The repeat goes where the first one went: as the kit's record of it says once a builder
has taken it, and before that as the id says that the command makes. With an id of your
own say it yourself: `--host HOST` or `--any-host`, as the text of the lost answer does.
A repeated `fresh` or `without` names the same new build: the time of the first request
is kept in `doc.builder.first-asked.<id>`.
Build and tree overrides follow the saved owner. Use `--host HOST` for
recipe activation and `override recipe` on a per-host installation.

Failed worker build notes carry redacted step excerpts. Set
`HGL_AI_FAILURE_LOG_BYTES` in the builder service environment to change the
total excerpt budget. It defaults to 24 KiB, and 0 omits excerpts. The message
size limit can reduce the available budget.

## Past a stall

`build status ID` names in `way_out` the command that gets past the build's state.

- `override end ID` ends a pending build as not run. That is also one that no job runs
  any more, since its last write failed or a start could not settle it.
- The builds of a builder that is away move to a peer after `waits.absent_for`, where one
  can run them ([Placement](#placement)). The next way is for those that cannot wait or move.
- Any other builder ends a build of one that will not come back: one that is retired
  (`override retire HOST`) or, with one hub identity for each builder, one that is
  no longer in the host file. Its sign of life must be too old. For a removed one name
  the builder that is to act: `override end ID --host HOST`, as `way_out` does once the
  build's own gives no sign of life. While that is not sure, `way_out` is the plain `end`
  and `way_out_if_builder_gone` the form with `--host`. So it is too for a queued build
  of a drained or retired builder, whose `way_out` is `override resume HOST`. `again`
  then places the build anew, as it does one that such a builder had ended as not run.
- A landed artifact that no builder has taken yet, such as a release that waits for its
  packages, has no build record. `build list` and `build status` show it all the same,
  and `override end` ends it. `again` places it anew. One whose builder was lost before
  it created the build is ended by another builder, as a build is.
- An `end` that is written is not refused because the hub goes away: it waits for the hub.
- A build of a former start that cannot be settled does not stop the start. A checkout
  that cannot be freed is tried again every `waits.kept_retry`.
- `override settle RECORD --host HOST` sets aside the missing proof that a command of a
  former start has ended, for that one record: it holds no checkout any more. RECORD is
  the 32 digits that the builder's error names. **First make sure on HOST that the
  command is gone, on Linux as on macOS.** The builder refuses while it sees a process
  with the record's nonce, but that it sees none proves nothing: a process can have
  another environment, or one that cannot be read. On Linux look for processes that
  work in the checkout (`fuser -v`, `lsof +D`). A builder with a remote executor keeps no
  such record: it ends its commands there itself.
- `override retire HOST` says that the builder of HOST will not come back. It takes no
  build, and a peer can `end` what it left. `override resume HOST` lets a drained or
  retired builder take builds again. A retired one has stopped: start it too. Any builder
  does either, once: the request given again changes nothing after a later decision.
  The control record names the override, whose own record has the one before.

Both versions of the ways are read, 2 and 3, as `units/deploy` sends 2.

## At task end

Tree names the opening of a task's place in each answer to `make` and `copy`. The builder
keeps it in the build's record under the host (`openings`), with the time at which EVT was
made and how far EVT was once tree had answered. At task end it runs
`tree remove KEY --opening OPENING --id ID --json` for each opening on record from before the
end, the newest first, until one is removed or no place stands. `ID` is the id of the
coordinator's decision. Tree compares the opening under its lock and leaves another one
(`other-opening`). So no journal guards the removal: an end that comes again, or whose outcome
was not saved, finds another opening, or its own id on record (hgl-ai#6654).

The end is the event that the decision names in `trigger`, the landing or the forge's closure.
The decision itself can come after the task was opened again. The builder reads that event at
its place in EVT, so it consumes `evt.forge.issue` and `evt.forge.pr`, and does nothing when
one comes. When the decision names `trigger_evt_created`, that instant must match the creation
time of today's EVT. This proves which EVT holds even a first closure. A landing must still
match the decision's PR and head. Without the stamp a closure needs a previous end of the same
task in this EVT whose decision has a lower place (`ended_told`). The coordinator tells of each
end before the task can have another. Delivery order alone proves nothing. An unproven end
leaves the checkout to the operator and the builds running.

When resuming cleanup, each builder also looks for missed decisions from the oldest outstanding
opening on its host. One scan covers all tasks, up to the tail seen at the start of the look.
After 512 steps the owner yields and schedules another look. At the tail it continues to
check every `kept_retry`, even on a quiet host. If a build saves an opening after the scan
passed it, the next look goes back to the place that opening recorded. A restart can repeat
the scan. Only an applied decision with a verified trigger goes through the usual cleanup
and artifact waits. If both deliveries were missed, an explicit unit list in the verified
landing can prove that no artifacts were due. Missing unit information leaves the wait in
place. Neither a closed task in State nor a checkout in tree's list proves an end.

The task's record keeps the event's place, its time and the time at which EVT was made
(`ended_seq`, `ended_at`, `ended_evt`). They bound each retry, that after an override too:

- An opening is from before the end if EVT was not at the event's place yet, or was an earlier
  EVT, when the build recorded it.
- The end stops and clears the builds that were asked for before it, and none since. Each
  build's record keeps how far EVT was at the ask (`admitted`). A later request without
  `life` can proceed by that stamp alone. A later request that names a life before the end
  in the same EVT still cannot start. A build of an earlier builder has no stamp and counts
  if its record was last written before the end.
- A landing and its decision belong together by the landing's place, in either order, also
  where the landing names only its PR and is kept under that number (`landed_as`). The end
  waits for the artifacts of its own landing, and for those of a landing before it that is not
  worked off (`earlier`), also while the landing itself has not come.
- An owed removal is dropped once EVT is another one. The builder looks at EVT again right
  before each removal, after all waits, and until tree has answered makes no checkout for the
  task.

**Make EVT again only while every builder and every bridge is stopped.** The builder's look at
EVT and tree's removal are two steps, and tree does not know EVT. If EVT were made again between
them, a bridge could take the place and let it go at the same life number. Tree would keep the
opening, and remove a checkout that was opened again. With all of them stopped, a tree command
that was issued is over before EVT changes, and no bridge can take the place in between.

Where nothing proves which checkout has ended, the builder removes nothing. The task's record says why (`left`),
the log names the place, and it stays for the `tree-remove` override. That is so where:

- the decision names no event, as after the operator's word, or one that EVT no longer has or
  that did not end the task;
- the task was closed, and nothing shows that the closure is of this EVT;
- the end was recorded by an earlier builder and not carried out;
- EVT was made again after the end;
- EVT no longer has the landing, and its artifacts are not on record;
- the place stands in an opening that is not on record, and a build that had the place before
  the end has none on record either. The build is from before tree told openings, the builder
  stopped between tree's answer and the record, or the first build of the place was still being
  prepared at the end.

A record of an end by an earlier builder removes nothing, and still keeps builds of that life
from starting again, but none that was asked for in an EVT made since its last write
(`ended_before`).

A place that only a turn had is the bridge's to clear.

If tree reports `not-on-forge`, the builder acknowledges the event and saves the pending
cleanup. The task's logs and artifacts remain available across restarts,
as they do for a place that is left.
Only the operator's `tree-remove` override passes `--salvage`. It records
the path tree returns for saved work and finishes pending cleanup, keeping
any artifacts still used by a successful build of main.

For a task, the builder keeps new local checkouts of that place waiting while
it reads the life, records the affected builds and asks tree to remove it.
It passes the listed life, including zero, and leaves it out when tree cannot
tell the life. This lets tree keep a damaged place whole.

If someone manually reopens the task in the same life between the builder's
last look and removal, tree can remove the reopened place. Tree saves the
work before removal so the operator can restore it from the saved path.

`hgl-ai build status --salvage ID` shows the request ID, task and tree's
answer in the builder's salvage journal. After an interruption the builder
uses that answer to finish updating the original builds. If the override
reports no recorded answer, the builder does not retry removal. The operator
checks the place and runs `hgl-ai tree remove PLACE --salvage` by hand.

The builder asks `tree list --no-size`: the walk for the sizes takes minutes on a
host with many checkouts (#6569). A tree from before that option is asked without it.

Tree refuses a removed place to a build of the life that ended. After the issue
is opened again, the asker names the new life in `life` of `req.builder.run`,
and the builder gives it to each `tree make` and `tree copy` for the task.
Without it the builder names none (#5192).

The operator retires and resumes a builder by an override
([Past a stall](#past-a-stall)). With no builder up to do that, and until #2411
for the others, run `builder drain`, `retire`, `resume` and `handover` on
the builder host as the service user with the same host file as `serve`.
These four controls use the builder's hub identity to update its private
control record at the revision read. For a builder that is down, run
`drain`, `retire` or `resume` with `--host HOST` on one of its peers.
A run returns the build id. There is no foreground build or wait command.

## Test programs

Cargo test programs are in `pack/tests/<name>`. Where targets share a
name, the integration test takes that path first, then the library, then
the binary. Other programs take a target kind suffix such as `.bin`.
A tracked `tests/<name>/` directory that would overwrite the program
travels intact under `pack/test-sources/<name>/`. Additional outputs for
the same target kind go under `pack/variants/<index>/`.

### The packs of `kit` and `contracts`

They are laid out as `kit/README.md` says ("Tests from a pack"): the programs in
`tests/`, and `contracts/`, `kit/tests/fixtures/` and
`kit/tests/sample_unit/unit.toml` of the built tree at those paths. `tests.toml` is
that of the reviewed plan. The build fails if

- the plan runs a program that the build did not make, or the build made one that
  no step runs. A change that adds or removes a test program of the kit needs its
  step in `plans/hgl-ai/kit/tests.toml` landed first, and until that change lands
  too, each other build of the kit fails;
- some of the data is not in the tree, or a link is in it.

A landing of either builds no artifact: `evt.lander.landed` has no units then, and a
row of an older one that names them is passed over. The programs of the units
have the change from their next own landing on. A pack has thousands of files, so
its record (about 300 KB) loses their names when the task ends and the files go.

## Proof

Run `sh ci/v3-gate.sh builder`. The integration feature uses real Git
and child programs with the kit's hub in memory. The cap,
checks and tree programs are fixtures. On Linux some tests build
`units/cap` from this tree and run under it. One of them, the dependency fetch, runs on
macOS too. In a builder step there, which is under a Seatbelt profile already, it only
checks that cap refuses a second one (hgl-ai#5198). A manual run of GitHub's macOS `test` job in
`.github/workflows/ci.yml` runs it whole outside any profile (hgl-ai#5212). By hand on a
Mac, outside any profile, in `units/builder`:
`cargo test --locked --features integration --test integration_engine real_cap_`.
One test needs live JetStream.
The two-instance tests use independent roots and simulated Linux and
macOS execution platforms. They exercise both delivery orders, recovery
and cleanup. No per-host layout is enabled by these tests.
The contract player asks one worker with saved build records, logs and artifacts.
The integration test compiles a Cargo binary and a failing test program.
It checks the packed executables, progress, one result, fetching a
program, reuse, replacement and asking again. The test program and the
release test recipe are packed without running either.
The tests of the target play `checks change`. `real_checks_` asks the program of
`units/checks` of this tree about the same changes, from a checkout, so
`tests.toml` leaves it out as it does `real_cap_`.
Another builds and packs the `usage` service of this tree for two
landings whose version is not the head, with a gate and a repeated
request for each. It starts the packed programs on a live hub, puts the
first back after the second, and reads each `up` and health. It runs on
Linux only, as `usage` has no macOS build. It needs
`nats-server` and the checkout, so it is a target of its own (`integration_stamp`)
that `tests.toml` does not name. The same target builds the kit and the
contracts of this tree by their plans and runs each suite from its pack, with
the checkout gone.
`serve` starts the built program on a `nats-server` from `PATH`, two of it for a roll and
three for a second one, and stops it by real signals (#4090, #4955). It runs on Linux and
macOS under a cap double, so it shows nothing of a Seatbelt profile.
