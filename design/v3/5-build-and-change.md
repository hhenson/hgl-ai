# 5. The build and change unit

Status: proposed.

## A unit on disk

```
contracts/<unit>/<name>.v1.schema.json     the schema of one contract
contracts/<unit>/<name>.v1.examples/ok/    messages every reader must accept
contracts/<unit>/<name>.v1.examples/bad/   messages every reader must refuse
kit/                                       the kit, one directory for each language in use
units/<unit>/unit.toml                     what the unit is
units/<unit>/recipe.toml                   how it is built and tested
units/<unit>/...                           its manifest, lock file, source and tests
```

`unit.toml` is the unit's own statement of its boundary. The gate and the deploy read it.

```toml
name      = "bridge"
job       = "Delivers each note to its seat by starting a turn."
language  = "rust"
platforms = ["linux", "macos", "windows"]
provides  = ["bridge.seat.v1", "bridge.turn.v1", "bridge.account.v1", "bridge.run.v1"]
consumes  = ["roles.turn-request.v1", "roles.turn-result.v1", "rules.document.v1", "usage.account.v1",
             "builder.verdict.v1", "scheduler.tick.v1"]
commands  = ["bridge"]
```

## How a unit builds alone

1. **No workspace sits over the units.** Each unit has its own manifest and lock file. A
   build of one unit reads no other unit's source.
2. **The kit is a published version.** A unit names the kit by the commit of `main` it was
   proven at, in its lock file. A change to the kit changes no unit until that unit takes
   the new commit, in a change of its own.
3. **Contracts are read from the same commit.** That is safe because a contract only grows
   (V5), and `checks` refuses a contract change that does anything else. A unit names the
   major version it uses, such as `builder.verdict.v1`, and nothing finer.
4. **Third-party packages are compiled once for each builder,** through a shared compile
   cache keyed by package and version. `checks` reports a unit whose third-party versions
   lag the others. They are brought level one unit at a time.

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

The gate runs on the platforms in `unit.toml`. A unit that runs only on the hub host is
gated on Linux only. That leaves a platform out, so it is the owner's choice, recorded
beside the unit's `platforms` line with who decided, when and why, as requirement 7 asks.

`checks` runs first, in seconds, before any compile:

- the change touches one unit, or the contracts, or the kit, or documents;
- a contract change only adds, and adds an example for what it adds;
- the unit's `consumes` and `provides` name contracts that exist.

## The change unit

**One change, one unit (V6).** A pull request touches exactly one of: one directory under
`units/`, `contracts/`, `kit/`, or documents. `checks` refuses anything else when the pull
request opens.

**A feature is split in dependency order:**

1. The contract. Schema and examples only. Its gate is `checks`.
2. The unit that provides it, and each unit that reads it. These do not wait on each other:
   each is written and tested against the examples, so they proceed side by side once the
   contract has landed.
3. A removal, if the feature retires something, last: an old major version goes when
   `unit.toml` of no unit names it.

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
| 2 | rules | Accepts and checks `until`. `hgl-ai hold set --until`. | rules: Linux |
| 2 | bridge | Treats a hold whose `until` has passed as no hold. | bridge: Linux, macOS, Windows |
| 2 | console | Shows when each hold ends. | console: Linux |

Four small changes. The three at order 2 run side by side. None of them builds or tests
the coordinator, the lander, the builder or the installer. Today the same feature would be
one change to at least `proto`, `bus`, `bridge` and the command line, and a change to
`proto` alone selects 47 of the 74 gate steps on Linux.

## What "each item builds and tests itself" requires

| Of | Requirement |
| --- | --- |
| Repositories | One repository can stay: a unit is a directory, not a repository. See the open choice in the [README](README.md#open-choices-for-the-owner). |
| Workspaces | None over the units. No shared lock file, no shared version. |
| Versioning | A unit's version is a commit of `main` that changed it. Nothing is bumped by hand. The kit is named by commit. A contract's major version is in its name. |
| Contracts | Every boundary has a schema and examples. A contract only grows. Two major versions are served side by side while readers move. |
| The gate | Finds the unit from the changed paths. Runs that unit's recipe, on that unit's platforms. Reuses a verdict for the same unit tree. |
| The builder | A compile cache shared across units. An artifact for each unit, kept by version. |
| Tests | No test of one unit starts another unit. Fakes come from the contract examples, not from another unit's code. |
| Review | A reviewer reads one unit's diff against its contracts. |
| Deploy | Rolls one unit. Keeps the version before. Runs the rehearsal first. |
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
   hub can enforce one writer (V2). The installer
   creates them.

## Targets

To be measured on the first units; none of this is measured yet.

- Every unit's gate is under 15 minutes on each of its platforms. That is today's target,
  met by no hgl-ai gate today.
- A unit owns a few of today's steps, not 57 of them. No single step of today's recipe has
  a median over 4.6 minutes on Linux or 7.9 on macOS.
- The 13 units that run only on the hub host have no macOS gate. Today every change waits
  44 to 49 minutes for it.
