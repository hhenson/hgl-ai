# hgl-ai v3: architecture proposal

**Status: proposed, for the owner's review.** Nothing here is agreed. Until it is,
[`design/`](../README.md) stands and this folder changes nothing in it. Migration is not
planned here: it follows the owner's agreement. Tracking issue: hgl-ai#2362.

The owner asked for this on 2026-12-18:

> It needs to be broken down into smaller dependencies, so that we don't have to keep on
> building and testing the whole thing with every change, the loop is taking way too long.
> I want to code to be super modular and when I work on a feature the requires are split up
> to affect each module, we track dependency order, but do not make changes across the
> stack. This way each item in the stack only has to build and test itself.

## The proposal in six lines

1. **Today everything is one unit.** 26 crates, one binary, one recipe. The median gate
   takes 21 minutes on Linux and 44 to 49 on macOS, and 43% of changes touch three crates
   or more.
2. **The time is in integration steps, not in the compiler:** 86% to 89% of a gate, against
   10% for compiling, linting and unit tests.
3. **v3 is 23 units, each with one job,** its own build, its own version and its own
   artifact. Each fact has one writer.
4. **Units meet only at contracts:** messages, documents and commands with a schema and
   examples. Under every unit there are two layers, the contracts and a small kit.
5. **One change, one unit.** A feature is a contract change, then one change for each unit
   it affects, each gated alone on the platforms that unit runs on.
6. **On language: migrate in Rust, make language a property of a unit, and run one measured
   trial in Go** before choosing for new units.

## Read in order

1. [The current structure, measured](1-baseline.md). The baseline.
2. [The target architecture](2-architecture.md). The rules of v3, the diagram, the units.
3. [The boundary contracts](3-contracts.md). One card for each unit.
4. [The key workflows](4-workflows.md). Eight sequence diagrams.
5. [The build and change unit](5-build-and-change.md). How a unit builds alone and how a
   feature is split.
6. [The implementation language](6-language.md). For debate.

## Against the owner's standing priorities

From hgl-ai#2356, 2026-12-18.

| Priority | How v3 answers | What it costs |
| --- | --- | --- |
| The operator only interacts; everything else is automated. | The operator's whole surface is the `hgl-ai` command: ask, answer, adjust a rule, look. Dispatch, review, gate, landing, deploy, recovery and unblocking are workflows with no person in them. | One owner step is left: the root-owned landing settings, by the owner's ruling. |
| Pragmatic, never so complicated that the system is hard to use. | One command. One status table. One rules document. Every unit is started, stopped and checked the same way. Each unit is small enough to read. | More services: about a dozen on the hub host, against seven running today and three more built and switched off. More, smaller changes for one feature. |
| Flexible, so an adjustment is one easy step. | Every fleet rule is data in one document. One command changes it, with the reason. No code change, host file, restart or deploy. | A new kind of typed rule needs a contract change first. A text rule needs nothing. |

## Where v3 departs from `design/`

| `design/` | v3 | Why |
| --- | --- | --- |
| 13 components, described by what they do. | 23 units, each also a unit of build, test and deploy. | A component that cannot be built alone is not a boundary. |
| The forge merges; the lander runs the train. | The lander merges with git, one change at a time. No train. | One owner of `main`. Step 8 of the order approved on hgl-ai#2356 asks for this decision; v3 proposes it. |
| Review is a component. | Review is a workflow across coordinator, roles, lander and rules. | Each of its parts already has an owner. |
| The state projector is part of the hub. The watcher is part of the coordinator. The notifier is beside the console. | **state** is a unit. Stalls belong to **scheduler**. Alerts belong to **owner**. | One job for each unit. |
| Fleet rules are spread over host files, the controller's rules and code. | **rules** is a unit with one document. | Steps 4 and 5 of the approved order (hgl-ai#1056). |
| Install sets up, checks and upgrades. | **install** sets up and checks. **deploy** rolls versions. | An upgrade is routine; set-up is not. |

## Open choices for the owner

Each has one recommendation.

**1. Repositories.** A unit must build alone. Does it need its own repository?
Example: a fix to the bridge.
- (a) One repository; a unit is a directory. One place for issues, labels and caps.
- (b) One repository for each unit. The forge enforces the boundary; 23 sets of settings.
- (c) Three: foundations, hub-host units, work-host units.

Recommended: **(a)**. `checks` enforces the boundary. A unit can move out later at no cost,
because nothing links it.

**2. How strict is "one change, one unit"?** Example: a new optional field and the unit
that fills it.
- (a) Strict. The contract is one change; the provider is another.
- (b) A contract and its provider may share a change.

Recommended: **(a)**. The contract change gates in seconds, and readers can start as soon
as it lands.

**3. Platforms by unit.** Example: the coordinator runs only on the Linux hub host.
- (a) A unit is gated on the platforms it runs on, recorded in its `unit.toml`.
- (b) Every unit is gated on every platform, as today.

Recommended: **(a)**. It removes the 44 to 49 minute macOS gate from 11 units.

**4. Where the whole is proven.** Example: a change to the builder that passes its own gate
but breaks the lander's reading of a verdict.
- (a) At the rehearsal: before each roll and every night.
- (b) In every gate, as today.

Recommended: **(a)**. (b) is today's loop. With (a) such a fault is stopped before it is
deployed, not before it lands, and the fix adds the missing contract example.

**5. Language.** See [page 6](6-language.md).
- (a) Rust throughout; no trial.
- (b) Migrate in Rust; one measured trial of a small unit in Go; then decide for new units.
- (c) Write new units in Go from now.

Recommended: **(b)**.

## Not in this proposal

- The migration plan, and any change to code or to `design/`.
- The schemas themselves. The contracts page gives each contract's name, owner and
  guarantees; the fields are written when a unit is cut out.
- The design of the rehearsal's fake seats.
