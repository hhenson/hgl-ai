# 5. The build and change unit

Status: proposed.

## A unit on disk

```
contracts/<unit>/<name>.v1.schema.json     the schema of one contract
contracts/<unit>/<name>.v1.examples/ok/    messages every reader must accept
contracts/<unit>/<name>.v1.examples/bad/   messages every reader must refuse
kit/                                       the kit
units/<unit>/unit.toml                     what the unit is
units/<unit>/recipe.toml                   how it is built and tested; any platform left out
units/<unit>/...                           its manifest, lock file, source and tests
units/release/release.toml                 what the release publishes
```

`unit.toml` is the unit's own statement of its boundary. The unit writes it, in its own
changes. `checks`, the deploy and the command line read it.

```toml
name      = "bridge"
job       = "Delivers each note to its seat by starting a turn."
platforms = ["linux-x86_64", "linux-arm64", "macos-arm64", "windows-x86_64"]
provides  = ["bridge.seat.v1", "bridge.turn.v1", "bridge.account.v1", "bridge.drain.v1",
             "bridge.run.v1"]
consumes  = ["roles.turn-request.v1", "roles.turn-result.v1", "rules.document.v1",
             "usage.account.v1", "scheduler.tick.v1"]
commands  = ["bridge"]
```

## How a unit builds alone

1. **No workspace sits over the units.** Each unit has its own manifest and lock file. A
   build of one unit reads no other unit's source.
2. **The kit is a published version.** A unit names the kit by the commit of `main` it was
   proven at, in its lock file. A change to the kit changes no unit until that unit takes
   the new commit, in a change of its own.
3. **Contracts are read from the same commit.** That is safe because a contract only grows
   inside a major version (V5), and `checks` refuses a change to one that does anything
   else. A unit names the major version it uses, such as `builder.verdict.v1`, and nothing
   finer.
4. **Third-party packages are compiled once for each builder,** through a shared compile
   cache. Its key is a fingerprint of all that changes the output: package, version,
   features, target, profile and compiler. `checks` reports a unit whose third-party
   versions lag the others. They are brought level one unit at a time.

## What a unit's gate runs

Three tiers, all inside the unit.

| Tier | What it proves | Uses |
| --- | --- | --- |
| Unit tests | The unit's logic. | No real time, no process, no hub (`design/4-non-functional.md`, 1). |
| Contract tests | It writes only what its contracts allow, and it reads everything they allow. | For each contract it provides: all it publishes in its tests is checked against the schema. For each it consumes: it accepts every `ok` example, with fields it does not know, and refuses every `bad` one without failing. |
| Its own integration tier | The real unit as a process. | A real hub and real git where its job needs them. Every other unit is played from the contract examples by the kit's test player. |

The gate never builds, links or starts another unit. A unit's integration tier runs when
that unit changes, which is requirement 3 of `design/4-non-functional.md` with nothing left
to choose by path.

The gate runs on the platforms that the root-owned landing settings ask for the unit. With
no row for a unit, that is every platform the repository is gated on. The `platforms` line
of `unit.toml` says where the unit may be installed. It does not choose the gate, so a pull
request cannot lower its own gate. The owner decided on 2026-12-18 that a unit is gated
only on the platforms it runs on.

A platform is a target, as the release names it: an operating system and a processor.
x86_64 Linux and arm64 Linux are two platforms, and a pass on one says nothing of the
other. Where these pages say Linux or macOS for short, they mean x86_64 Linux and arm64
macOS, the two that have builders today.

**What the release publishes** is the release unit's list, `units/release/release.toml`:
the platforms it publishes for, the units it carries on each, and its own packages, each
with the platform it is made on. Today the release publishes for x86_64 Linux, arm64 Linux
and arm64 macOS, and its packages are an archive for each platform and a Homebrew formula.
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
and its row is set. Deploy installs a version on a host only where its gate passed on that
host's platform.

A package goes with its platform. The release unit's recipe makes each package on the
platform it is for, from the artifacts that the builder keeps for the units; it builds no
unit. So the list carries the release unit on every platform that has a package, and
where a platform is left out for the release unit, its packages are left out with it. On
a platform that is built, a package is left out by a record in that recipe, as
requirement 7 writes it, and v3 adds no row. The record removes no step. The builder
skips the package's step only where the recipe on current `main` has the record too, so
the change that adds the record still builds the package.

`checks` runs first, in seconds, before any compile:

- the change touches one unit, or the contracts, or the kit, or documents;
- a contract change inside a major version only adds, and adds an example for what it
  adds; a new major version is new files beside the old; a major version's files are
  removed only when no `unit.toml` names it;
- the unit's `consumes` and `provides` name contracts that exist;
- each platform that the unit's `unit.toml` names, or that the release list carries the
  unit on, is built by its recipe or recorded there as left out. A recipe that builds
  x86_64 Linux does not cover arm64 Linux;
- each package of the release list is built by the release unit's recipe, the way the
  release builds it, or recorded there as left out. Nothing is left out by omission.

## The change unit

**One change, one unit (V6).** A pull request touches exactly one of: one directory under
`units/`, `contracts/`, `kit/`, or documents. `checks` refuses anything else when the pull
request opens. The rule is strict: a contract change and the unit that provides it are two
changes (owner, 2026-12-18).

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

A change to the kit follows the same shape: the kit, then each unit that needs the new
commit.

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
| Versioning | A unit's version is a commit of `main` that changed it. Nothing is bumped by hand. The kit is named by commit. A contract's major version is in its name. |
| Contracts | Every boundary has a schema and examples. A contract only grows. Two major versions are served side by side while readers move, and the old one is served until no installed or kept version reads it. |
| The gate | Finds the unit from the changed paths. Runs that unit's recipe, on each platform of its gate. States each verdict for the head and `main` in hand; uses the work of an earlier build only when all that the unit's build reads is the same. |
| The builder | A compile cache shared across units, keyed by a build fingerprint. An artifact for each unit, kept by version. |
| Tests | No test of one unit starts another unit. Fakes come from the contract examples, not from another unit's code. |
| Review | A reviewer reads one unit's diff against its contracts. |
| Deploy | Rolls one unit. Keeps the version before. Runs the rehearsal first. Knows what each installed and kept version consumes. |
| The rehearsal | Runs the release set together, with fake seats, before each roll and every night (V11). It is the only cross-unit test. |

## What it costs

1. **More changes for one feature.** Today's average change touches 3.1 crates. In v3 that
   is three or four changes. Each is smaller, gated in minutes and reviewed alone. A
   contract change is mechanical and could land by rule.
2. **The compiler no longer catches a mismatch between units.** Contract tests and the
   rehearsal do. A mismatch that reaches the rehearsal is a missing example.
3. **Some types are written twice.** Each unit keeps its own types for the messages it
   uses, instead of sharing `proto`.
4. **Third-party packages are held level by a check,** not by one lock file.
5. **One hub identity for each unit that is a service,** and one for the operator, so the
   hub can enforce one writer (V2). The installer creates them.

## Targets

To be measured on the first units; none of this is measured yet.

- Every unit's gate is under 15 minutes on each of its platforms. That is today's target,
  which the median gate misses: 19 of 102 Linux gates and 9 of 103 macOS gates finished
  inside it (page 1).
- A unit owns a few of today's steps, not 57 of them. No single step of today's recipe has
  a median over 4.6 minutes on Linux or 7.9 on macOS.
- The 13 units that run only on the hub host have no macOS gate, once their records have
  landed and their rows are set in the landing settings. Today the median change waits 44
  to 49 minutes for it.
