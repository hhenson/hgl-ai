# 5. The build and change unit

Status: agreed by the owner, 2026-12-18.

## A unit on disk

```
contracts/<unit>/<name>.v1.schema.json     the schema of one contract
contracts/<unit>/<name>.v1.examples/ok/    messages every reader must accept
contracts/<unit>/<name>.v1.examples/bad/   messages every reader must refuse
kit/                                       the kit: the library whose list is every unit
libs/<name>/                               a library: lib.toml lists its users
units/<unit>/unit.toml                     what the unit is
units/<unit>/recipe.toml                   how it is built; any platform left out
units/<unit>/tests.toml                    its release tests, which the tester runs
units/<unit>/...                           its manifest, lock file, source and tests
units/release/release.toml                 what the release publishes
```

`unit.toml` is the unit's own statement of its boundary. The unit writes it, in its own
changes. `checks`, the deploy and the command line read it.

A repository without `units/` is one unit, `repository`, with `recipe.toml` and
`tests.toml` at its root.

```toml
name      = "bridge"
job       = "Delivers each note to its seat by starting a turn."
platforms = ["linux-x86_64", "linux-arm64", "macos-arm64", "windows-x86_64"]
provides  = ["bridge.seat.v1", "bridge.turn.v1", "bridge.account.v1", "bridge.drain.v1",
             "bridge.note.v1", "bridge.run.v1", "bridge.bind.v1", "bridge.handoff.v1",
             "bridge.bundle.v1", "bridge.override.v1"]
consumes  = ["roles.turn-request.v1", "roles.turn-result.v1", "seat.usage.v1",
             "seat.handover.v1", "tree.command.v1", "rules.document.v1",
             "usage.account.v1", "state.thread.v1", "scheduler.tick.v1"]
commands  = ["bridge"]
```

The names stand for the contracts of the [bridge card](3-contracts.md#bridge). Their
spelling is settled with the contracts (hgl-ai#2386).

## How a unit builds alone

1. **No workspace sits over the units.** Each unit has its own manifest and lock file. A
   build of one unit reads no other unit's source.
2. **The kit and the libraries are read from the same commit,** by path in the unit's own
   tree (V4). A unit builds against the libraries that list it and no other. The
   gate of a library follows its users to the end: the library, each user that it lists, and
   for a listed library its users too. The gate of the kit is the kit and every unit. A gate rolls nothing: a unit that
   runs takes the change with its own next version (workflow 6).
3. **Contracts are read from the same commit.** That is safe because a contract only grows
   inside a major version (V5), and `checks` refuses a change to one that does anything
   else. A unit names the major version it uses, such as `builder.built.v1`, and nothing
   finer.
4. **Third-party packages are compiled once for each builder,** through a shared compile
   cache. Its key is a fingerprint of all that changes the output: package, version,
   features, target, profile and compiler. `checks` reports a unit whose third-party
   versions lag the others. They are brought level one unit at a time.

## Where a unit is built and tested

An implementor may build and test its change with Cargo before it pushes
(hgl-ai#6517). Cargo home and target stay beside the checkout in the task's place,
apart from the builder's output, until the tree is removed. The turn's cap covers
this work. It takes no place from the builder or tester. Only their results count
for Ready and landing.

1. **A role asks a builder** for the platform of its host where the unit lists that OS and
   processor in `unit.toml`, otherwise the first listed platform, unless the role names
   another. A custom build goes to the builder of the build it tests. A gate, release or
   artifact build is of a commit, on a builder of each platform asked.
2. **The task's tree is the build tree.** A task has one tree on a host. The agent works
   in it and the builder builds in it, so the code is built where it is worked. Every
   turn ends with a commit and a push by the role, so the tree is clean at a pushed head
   between turns, and the builder builds a commit that the forge holds (the owner,
   2026-12-19, hgl-ai#2445). On a host where the task is not worked, the builder's builds
   of it run in one tree as well. The trees of a repository on a host share their git
   objects. The owner agreed one tree for each task on a host on 2026-12-18, for the
   fleet as it runs today. A later deployment on Kubernetes may place trees differently,
   and that is not designed here.
3. **The tree keeps its build output.** From one build to the next the compiler builds
   only what changed. The output goes with the tree, when the task lands or closes. So
   does everything else that the task leaves on a host, such as its test output and its
   logs: all of it is in one place, named by the task, and is cleared with the task (the
   owner, 2026-12-19, hgl-ai#2445). The [tree](3-contracts.md#tree) card has the place.
4. **A tree apart for what must not disturb the tree.** A debug and a test that changes
   code each have a tree of their own in the task's place, with build output of its own:
   `<repo>#N-debug` and `<repo>#N-test` (the owner, 2026-12-19). They are cleared with
   the task. A reviewer has one without build output, at the exact pushed head, where the
   task's tree is a writer's or in use (hgl-ai#8146). A gate's merge has one,
   `<repo>#N-gate`, on the host where the task is worked, and only when the work of the
   `ready` build cannot answer the gate. A tree for a debug, a test or a gate starts from
   the build output of the task's tree. Where the file system can share files, it costs
   only what it changes.
5. **The builder's job is over when the code builds.** It compiles the unit, its test
   programs and its packages, and packs them as the build's artifacts. Checks, format
   and lint can run source scripts, such as a check of generated files. They run no build output.
6. **The tester tests the artifacts.** It does not need the source, and it has hosts and
   limits of its own. It compiles nothing: code that a test needs is compiled by the builder,
   against the unit's artifacts.
7. **The tester runs release, custom and nightly tests.** Release testing follows the
   applicable `tests.toml` and test plan and gives the verdict. A nightly tick selects
   nightly suites of the newest complete artifact and gives no release verdict. An author
   or reviewer may ask for custom tests of the artifacts and gets a summary.

## What a unit's gate runs

Three tiers, all inside the unit. They are the unit's release test recipe. The builder
compiles them with the unit, and the tester runs them.

| Tier | What it proves | Uses |
| --- | --- | --- |
| Unit tests | The unit's logic. | No real time, no process, no hub (`design/4-non-functional.md`, 1). |
| Contract tests | It writes only what its contracts allow, and it reads everything they allow. | For each contract it provides: all it publishes in its tests is checked against the schema. For each it consumes: it accepts every `ok` example, with fields it does not know, and refuses every `bad` one without failing. |
| Its own integration tier | The real unit as a process. | A real hub and real git where its job needs them. Every other unit is played from the contract examples by the kit's test player. |

The gate never builds, links or starts another unit. In hgl-ai each unit's integration
tier runs nightly, for releases and on request (requirement 3 of
`design/4-non-functional.md`). See [the run instructions](../../units/README.md).

The gate runs on the platforms that the root-owned landing settings ask for the unit. With
no row for a unit, that is every platform the repository is gated on. The `platforms` line
of `unit.toml` says where the unit may be installed. It does not choose the gate, so a pull
request cannot lower its own gate. The owner decided on 2026-12-18 that a unit is gated
only on the platforms it runs on.

A platform is an operating system and a processor. It is what a builder is. x86_64 Linux
and arm64 Linux are two platforms, and a pass on one says nothing of the other. Where
these pages say Linux or macOS for short, they mean x86_64 Linux and arm64 macOS, the two
that have builders today.

A platform does not say how the release is built. For each platform it publishes for, the
release names a target and build options. Today both Linux platforms are built for musl
(`.github/workflows/release.yml`), and a plain build on a Linux host is for the GNU
library. So a unit that builds on x86_64 Linux has not thereby built what the release
publishes. The platform chooses the builder. The target and the options are checked
apart, as requirement 5 asks: "the same targets, the same options, the same packaging".
A release target that the owner leaves out on a platform that is built is recorded in
the unit's recipe, as a package is, and its step is skipped only where the recipe on
current `main` has the record too.

**What the release publishes** is the release unit's list, `units/release/release.toml`:
the platforms it publishes for, with the target and the build options of each, the units
it carries on each, and its own packages, each with the platform it is made on. Today the
release publishes for x86_64 Linux, arm64 Linux and arm64 macOS, and its packages are an
archive for each platform and a Homebrew formula. That is hgl-ai's own release. The list
also names the other repositories that the unit releases or syncs
([release](3-contracts.md#release)).
The gate of a unit asks for every platform that the list carries the unit on as well, as
requirement 6 has it. The list only adds platforms: it takes none away from what the
settings ask. A platform that it adds is dropped only by leaving it out, in the way that
follows.

Leaving a platform out takes two things, as requirement 7 asks:

1. **The record, in the repository.** The unit's `recipe.toml` names each platform it
   leaves out, with who decided, when and why. It lands as a change to that unit.
2. **The row, in the root-owned landing settings.** The owner sets it, with sudo, like
   every landing setting (hgl-ai#2356). It is the authority.

A platform is left out of a unit's gate only where three things hold:

- the row leaves it out;
- the unit's recipe has the record, in the change's head merged onto current `main`;
- the record is not new: current `main` has it too.

The record at the head alone counts for nothing. Where one of the three fails, the gate
asks for the platform, and the lander's status names what is missing. The lander works
this out again for each gate it asks and once more before it merges. So:

- When `main` has dropped a record, an older change that still has it at its head is gated
  on that platform, because its merge no longer has the record.
- A change that removes a record is gated on that platform.
- A change that adds a record is itself gated on that platform, also where the row was set
  first. The record counts from the next change on.
- One exception. Where no builder can build the platform, as for arm64 Linux today, its
  gate is not run for that reason and the change would wait for ever. There, and only
  there, a new record counts on the owner's approval of that head. That is the choice
  which requirement 7 gives the owner.

A unit that runs only on the hub host is gated on Linux only once its record has landed
and its row is set. Deploy installs a version on a host only where it built and passed its
release tests on that host's platform, or by its own way out, on the record.

A package goes with its platform. The release unit's recipe makes each package on the
platform it is for. It builds no unit: it packs the artifact of each unit at the version
that the candidate tree holds, which is the commit of `main` that last changed the unit
as that tree has it. The builder keeps those artifacts by version and by the build that
made each. A package takes the complete artifact of a version, and never one that an
override made without a step. Where the builder does not yet hold one, the build is not
run and says so, as any build that cannot run. The builds of those artifacts are inputs
of the build. Its result names each of them and the steps that were skipped, and the
work is used again only when all of them are the same. When another unit lands
while a change to the release unit waits, the package is made again from the new artifact
and is never restated from the old one.

The list carries the release unit on every platform that has a package, and where a
platform is left out for the release unit, its packages are left out with it. On a
platform that is built, a package is left out by a record in that recipe, as
requirement 7 writes it, and v3 adds no row. The record removes no step. The builder
skips the package's step only where the recipe on current `main` has the record too, so
the change that adds the record still builds the package.

`checks` runs first, in seconds, before any compile:

- the change touches one unit, or one library, or the contracts, or the kit, or documents. This is the one
  rule of a change: it runs in each build of a task's change, and not in a build of `main`
  for an artifact or a release. A library is not yet an area of its own there (hgl-ai#8458).
  The exceptions are in `units/README.md`, rule 1;
- a contract change inside a major version only adds, and adds an example for what it
  adds; a new major version is new files beside the old; a major version's files are
  removed only when no `unit.toml` names it;
- a contract that holds state of a task or of a worker names its level, the task's or
  the model's;
- the unit's `consumes` and `provides` name contracts that exist;
- each platform that the unit's `unit.toml` names, or that the release list carries the
  unit on, is built by its recipe or recorded there as left out. A recipe that builds
  x86_64 Linux does not cover arm64 Linux;
- for each platform that the release list carries the unit on, the unit's recipe builds
  the release's target with the release's options, or records that as left out. A recipe
  that builds x86_64 Linux for the GNU library does not cover the musl target that the
  release publishes;
- each package of the release list is built by the release unit's recipe, the way the
  release builds it, or recorded there as left out. Nothing is left out by omission;
- a context layer that the change touches is under the cap that its file states, and
  each of its lines names the record that it rests on.

## The change unit

**One change, one unit (V6).** A pull request touches exactly one of: one directory under
`units/` or `libs/`, `contracts/`, `kit/`, or documents. `checks` refuses anything else when the pull
request opens; for `libs/` it does so once hgl-ai#8458 has landed.
A change of a unit or a library may also add or remove its own name in the list of users of `libs/<name>/lib.toml`, for a library that it starts or stops using, and nothing else there.
It gates both, and follows the users of each library to the end.
`units/README.md`, rule 1, has this and the other exceptions.
Beyond them the rule is strict: a contract change and the unit that provides it are two
changes (owner, 2026-12-18). Only the operator's override or the owner's own hand can land
a change that crosses units. It is recorded as that, and each unit that it touches is
built and proven for itself (workflow 6).

**A feature is split in dependency order:**

1. The contract. Schema and examples only. Its gate is `checks`.
2. The unit that provides it, and each unit that reads it. These do not wait on each other:
   each is written and tested against the examples, so they proceed side by side once the
   contract has landed.
3. A removal, if the feature retires something, last and in three steps. Each reader moves
   to the new major version. The provider then stops serving the old one: deploy rolls
   that version only when no installed version of a reader, and none kept for roll-back,
   still consumes the old one, so a pinned host holds the retirement back. Last, the old
   version's files leave `contracts/`, which `checks` allows when no `unit.toml` names it.

A change to the kit or a library follows the same shape: the kit or the library, then each
unit that uses what is new.

**The order is tracked on the forge and worked by the coordinator.** The feature is a
parent issue with its changes listed in order. Each change is an issue that names its unit
and is blocked by the one it waits on. When a change lands, the coordinator unblocks the
next ones (workflow 5). Nobody watches the order.

### Example: a hold that ends by itself

Step 6 of the order the owner approved on hgl-ai#2356 on 2026-12-18.

| Order | Unit | The change | Gate |
| --- | --- | --- | --- |
| 1 | contracts | `rules.document.v1`: a hold gains an optional `until`. Two examples. | `checks` |
| 2 | rules | Accepts and checks `until`. `hgl-ai hold set --until`. Removes a hold at its end, as a new revision. | rules: Linux |
| 2 | console | Shows when each hold ends. | console: Linux |

Three small changes. The two at order 2 run side by side. The bridge and the coordinator
do not change: each acts on the holds that the document has, and a hold that has ended is
no longer in it. None of the three builds or tests the coordinator, the lander, the
builder or the installer. Each gate shown is on the one platform its unit runs on. Today
the same feature would be one change to at least `proto`, `bus`, `bridge` and the command
line, and a change to `proto` alone selects 47 of the 74 gate steps on Linux.

## What "each item builds and tests itself" requires

| Of | Requirement |
| --- | --- |
| Repositories | One repository, hgl-ai. A unit is a directory, not a repository (owner, 2026-12-18). |
| Workspaces | None over the units. No shared lock file, no shared version. |
| Versioning | A unit's version is a commit of `main` that changed it. Nothing is bumped by hand. The kit and the libraries have no version: a unit builds with those of its own commit. A contract's major version is in its name. |
| Contracts | Every boundary has a schema and examples. A contract only grows. Two major versions are served side by side while readers move, and the old one is served until no installed or kept version reads it. |
| The gate | Finds the unit from the changed paths. Builds it by its build recipe and tests it by its release test recipe, on each platform of its gate. States each result for the head and `main` in hand; uses the work of an earlier build or test run only when all that it reads is the same. |
| The builder | Builds in the task's tree, which keeps its build output. A compile cache for third-party packages, shared across units and keyed by a build fingerprint. Artifacts for each build. A landed unit's are kept by version and by build. |
| The tester | Runs on a build's artifacts and does not need the source. It has resources of its own. Release testing by the unit's recipe. Custom testing on request. |
| The task's tree | One for a task on a host, for work and for the role's builds, taken in turn and clean at a pushed head between turns. A tree apart for each reader where that one is a writer's or in use, for a debug, for a test that changes code and for a gate's merge. |
| Tests | No test of one unit starts another unit. Fakes come from the contract examples, not from another unit's code. |
| Review | A reviewer reads one unit's diff against its contracts. |
| Deploy | Rolls one unit. Needs its release tests passed, and no test of the units together (V11). Keeps the version before, and puts it back when the new one fails its health check. Knows what each installed and kept version consumes. |

## What it costs

1. **More changes for one feature.** Today's average change touches 3.1 crates. In v3 that
   is three or four changes. Each is smaller, gated in minutes and reviewed alone. A
   contract change is mechanical and could land by rule.
2. **The compiler no longer catches a mismatch between units.** Contract tests
   do, as far as the examples go.
   A mismatch that they miss, and that leaves both units healthy, shows in live work.
   A person then rolls back with one command.
   Where the contract's examples did not cover the case, the fix adds the missing one.
3. **Some types are written twice.** Each unit keeps its own types for the messages it
   uses, instead of sharing `proto`.
4. **Third-party packages are held level by a check,** not by one lock file.
5. **One hub identity for each unit that is a service,** and one for the operator, so the
   hub can enforce one writer (V2). The installer creates them.
6. **Artifacts travel and build output stays.** A test host fetches what a build host
   made. A task's tree keeps its build output until the task ends, so a disk holds more
   between builds than it does today.

## Targets

To be measured on the first units; none of this is measured yet.

- Every unit's gate is under 15 minutes on each of its platforms. That is today's target,
  which the median gate misses: 19 of 102 Linux gates and 9 of 103 macOS gates finished
  inside it (page 1).
- A unit owns a few of today's steps, not 57 of them. No single step of today's recipe has
  a median over 4.6 minutes on Linux or 7.9 on macOS.
- The 14 units that run only on the hub host have no macOS gate, once their records have
  landed and their rows are set in the landing settings. Today the median change waits 44
  to 49 minutes for it.
