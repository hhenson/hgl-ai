# Builder

Builds a pushed unit head or a gate merge. A passing build includes the
programs and release test files. The tester runs them.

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
## Running

`hgl-ai-builder builder serve` reads the kit's hub settings and
`[builder]`. Set `host`, `root`, `toolchain` (the installed
compiler fingerprint), `tree` and `checks`. The last two are executable
paths. The builder checks messages with the contracts that it was built with
(#4085). It ignores a former `contracts` setting, which an older builder still
needs. `HGL_AI_CAP` selects the cap program. Optional `sdk`, `git_urls`,
`resources`, `rust_default` and `remote` configure the executor.
In `[builder]`, `source_cache_bytes` bounds retained source archives or
profiled trees (8 GiB by default). Legacy and current archives share the
budget. Trees count file contents and one stat record per entry. Zero
keeps only active trees. Cleanup waits its turn after readers release
them. `cxx_history_rows` sets the number of
first-parent commits per seed lookup page (1–65535, default 1024).

## Commands

The build group accepts `run --request FILE`, `again ID`, `status ID`,
`left [HOST]`, `list [UNIT]`, `log ID`, `speed`, `change REPO#N`, `resources [HOST]`, `shell ID`, `recipe FILE`, `recipe activate UNIT [--repo REPO] [--host HOST]`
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
`PLATFORM`, `HOST`, `PURPOSE`, `STARTED`, `QUEUE`) or `no matching builds` when none match; with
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
group (`repo/unit/platform-arch`), count, p50, p90, max duration, the split of their time
(p50/p90 each) and hosts, and
`resources [HOST]` shows each host's slots, slots in use, waiting builds (also the landed
artifacts claimed for it that it has not taken yet), CPUs per
step, one-minute load, memory pool, rules revision and status. `--json` includes
the full figures and refusal details.
`change REPO#N` reports each build of a task or its pull request, and each test run of
those builds but the nightly ones: the split of its time, a `cold` or `warm` tree, and of
each step the wall and processor time and the wait at the step pool (#8243). N is either
number: `doc.state.pr` ties the two.
`speed` names two times: *build* is the wall time of the build alone, without its queue
(`median_ms`, `p90_ms`), and *total* is from the ask to the end. The split is of the total.
`speed` and `change` read the records alone. Each moment from the ask to the end counts
once, under the first that holds:
- *compiled*: a step runs that passed, built a Cargo artifact or missed in the C++ cache,
  and reported no test.
- *unknown*: a step runs, and its record does not tell. It built and tested in one, or
  built and failed, which leaves no count of tests. Or its C++ calls were only hits or
  uncacheable, as a link is too. Or it reports neither artifacts nor tests, as a format
  check.
- *ran*: a step runs that tested, or found all its Cargo artifacts fresh.
- *waited*: no step runs. That is the queue, and also the checkout, the fetch of artifacts
  and the clean-up, which the record does not tell apart.

A record gives no split, but its total, where it lacks the place of a step: an old one, one
with a step of several attempts or that met a limit, a run with `times`, and one that the
tester shortened to fit a message. Such figures
are left out (`-`), and a sum or a percentile says how many records it is of. A reused
result only waited. A gate of several pull requests is found under the one that it names.
A run has no tree state.
`status BUILD` prints a human-readable summary of the build (identity, commits, step
outcomes and any `way_out` command hint) without `--json`, and the full build record
(including `way_out` and any artifact `files`) with `--json`.
`status` alone and `left [HOST]` show the places of finished tasks that no end removes any more, and `override tree-remove --left HOST` removes them, for the operator alone, as a turn's relay does not give them ([Left places](docs/task-end.md#left-places)).
The operator can [build a fixed main](docs/placement.md#one-fixed-main) with `build run --purpose main --repo REPO --head SHA`.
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

## Queue order

Among builds able to start on a host, the default order is gate, ready,
artifact (including release), iterate, then other purposes. Within a kind
the issue's priority wins. The builder reads `priority` from
`doc.state.task.<repo>.<issue>` on joining the line. Landed artifacts use
the issue saved in `landing`. A missing, failed or
outstanding read counts as ordinary and never holds a start. Gate ties
still favour a repository with fewer gates running. Among equals the earliest
`started_at` goes first, whatever the order in which they reached the host.
After 60 minutes from the saved `started_at`, eligible builds go first,
oldest first, including after a restart.

The running builder follows the `builder` section of the rules document.
Use `rules set builder` with the full section, keeping its other settings.
For example, these fields put Ready first and shorten the wait on one host.

```json
{
  "queue_order": {"build-a": ["ready", "gate", "artifact", "iterate"]},
  "queue_wait_minutes": {"build-a": 30}
}
```

Give each kind once, or use `[]` for the previous gates-first order
without label or age, and with ties in order of arrival. Minutes are a nonnegative integer. An invalid setting
leaves the last good settings in force. No change interrupts a running
build or bypasses checkout, slot or memory limits.

`build list` shows the position and reason in QUEUE. `build status` shows
them in the queue and reason lines. A blocked build names what it needs.
Builds competing for a checkout or a slot show their kind, priority if
present, or the wait threshold that moved them ahead. Gate ties show
the repository's running gate count.

## Past a stall

`build status ID` names in `way_out` the command that gets past the build's state.

- `override end --authors HOST` or `--authors REPO#N` ends the queued builds that authors asked for ([Shares](docs/shares.md#no-place-for-an-authors-build)).
- `override end ID` ends a pending build as not run. That is also one that no job runs
  any more, since its last write failed or a start could not settle it.
- The builds of a builder that is away move to a peer after `waits.absent_for`, where one
  can run them ([Placement](docs/placement.md#placement)). The next way is for those that cannot wait or move.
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
contracts of this tree by their plans, with the Rust that the tree pins, and
runs each suite from its pack, with the checkout gone.
`serve` starts the built program on a `nats-server` from `PATH`, two of it for a roll and
three for a second one, and stops it by real signals (#4090, #4955). It runs on Linux and
macOS under a cap double, so it shows nothing of a Seatbelt profile.

## Pages

One subject, one page. A change edits the page of its subject.

- [Admission of steps: jobs, memory and figures](docs/admission.md)
- [Artifact pieces](docs/artifacts.md)
- <a id="compiler-cache"></a>[Compiler cache](docs/cache.md)
- [Compile-only gates and kept packs](docs/compile-only.md)
- [Grants and repository-built resources](docs/grants.md)
- [Start, standby, handover and stop](docs/handover.md)
- [Landed programs as inputs (proposal)](docs/landed-inputs.md)
- [Test programs and packs](docs/packs.md)
- [Placement: where a build runs](docs/placement.md)
- [Programs of landed main](docs/programs.md)
- [Ready builds and the comparison base](docs/ready.md)
- [Target of a change, rules of main, reviewed plans, pins](docs/recipes.md)
- [What a pending record states](docs/record.md)
- [The SSH lane and records of remote commands](docs/remote.md)
- [Shares of the processors, and gates first](docs/shares.md)
- [Commit stamp, files and kit of the landed commit](docs/stamp.md)
- [At task end](docs/task-end.md)
- [Waits and their settings](docs/waits.md)
- [Windows](docs/windows.md)
