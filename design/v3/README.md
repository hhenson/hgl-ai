# hgl-ai v3: architecture proposal

**Status: proposed, for the owner's review.** Nothing here is agreed. Migration is not
planned here: it follows the owner's agreement. Tracking issue: hgl-ai#2362.

**v3 starts from [`design/`](../README.md).** `design/` is the reference: a good starting
point that is itself not yet agreed. The code is not the design. It is where `design/` has
not yet been reached. So v3 keeps what holds in `design/`, draws again what does not, and
says where it departs: in short [below](#v3-and-design), and feature by feature on
[page 7](7-from-design.md). This folder changes nothing in `design/` or in the code.

The owner asked for this on 2026-12-18:

> It needs to be broken down into smaller dependencies, so that we don't have to keep on
> building and testing the whole thing with every change, the loop is taking way too long.
> I want to code to be super modular and when I work on a feature the requires are split up
> to affect each module, we track dependency order, but do not make changes across the
> stack. This way each item in the stack only has to build and test itself.

## The proposal in six lines

1. **Today everything is one unit.** 26 crates, one binary, one recipe. The median gate
   takes 21 minutes on Linux and 44 to 49 on macOS, and 43% of the changes that touch a
   crate touch three or more.
2. **Most of a gate is integration and fixture steps:** 84% to 87% of its step time, against
   11% to 13% for the workspace's own test, lint and format steps. How much of either is
   compiling is not measured.
3. **v3 keeps the thirteen parts that `design/` draws and adds twelve.** 25 units, each
   with one job, its own build, its own version and its own artifact. Each fact has one
   writer.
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
7. [v3 against `design/`](7-from-design.md). What is kept, what is drawn again, and where
   the code has not converged.

## Against the owner's standing priorities

From hgl-ai#2356, 2026-12-18.

| Priority | How v3 answers | What it costs |
| --- | --- | --- |
| The operator only interacts; everything else is automated. | The operator's whole surface is the `hgl-ai` command: ask, answer, adjust a rule, look. Dispatch, review, gate, landing, deploy, recovery and unblocking are workflows with no person in them. | One owner step is left: the root-owned landing settings, by the owner's ruling. |
| Pragmatic, never so complicated that the system is hard to use. | One command. One status table. One rules document. Every unit is started, stopped and checked the same way. Each unit is small enough to read. | More services: 14 on the hub host, against seven running today and three more built and switched off. More, smaller changes for one feature. |
| Flexible, so an adjustment is one easy step. | Every fleet rule is data in one document. One command changes it, with the reason. No code change, host file, restart or deploy. | A new kind of typed rule needs a contract change first. A text rule needs nothing. |

## v3 and `design/`

[Page 7](7-from-design.md) reads `design/` line by line against v3. In short:

- **Kept.** The mission, the objectives O1 to O8, the seven lines that always hold (the
  sixth with one stated gap), and the thirteen parts of the system diagram. Of the 133
  numbered features and requirements, 121 hold in v3 as `design/` writes them.
- **Added.** What `design/` does not have: a unit is also the unit of build, test and
  deploy; contracts are schemas with examples; one change touches one unit; the whole is
  proven at a rehearsal. Twelve units are added. Ten of them are work that `design/`
  describes inside a component page, and two are new: **kit** and **checks**.
- **Drawn again.** Twelve features, which are these seven matters:

| `design/` | v3 | Why |
| --- | --- | --- |
| One program: one `hgl-ai` binary is every service and command. | One artifact for each unit, behind the one command `hgl-ai`. | One binary is one unit of build, test and deploy. That is the loop the owner asked to shorten. |
| The forge merges. The lander runs a train and builds ahead. | The lander merges with git, one change at a time. No train. The forge still enforces who may push `main`; it no longer checks the statuses at the merge. | One owner of `main`. The order approved on hgl-ai#2356 has this as step 8, and its forge-merge slices (hgl-ai#1045, hgl-ai#1047) are closed. A unit's gate is short and a landing in one unit leaves another unit's verdict standing, which is what the train was for. |
| The changed paths choose a recipe's steps. One recipe for each repository. | The changed unit chooses. One short recipe for each unit of hgl-ai. | Path lists miss tests and select most steps anyway (page 1). |
| The operator lands what the rules have cleared and deploys at the owner's word. | The coordinator asks the lander; deploy rolls. The operator relays the owner's words, and asks for a landing at the owner's word through the same gate. | The owner's priority of 2026-12-18: the operator only interacts. |
| On a spent allowance the controller moves the work. | The bridge and the coordinator move it by the account order in the rules document. | No model turn for a rule. The owner approved cutting hgl-ai#1028 on 2026-12-18. |
| A release is a landing: the version change goes through the gate. | A release publishes a landed commit, once every unit's whole recipe has passed there. No version is bumped by hand. | A unit's version is its commit. |
| An owner's decision is not a rule until it is recorded on the forge. | A change to the rules document takes effect at once and is recorded on the forge just after. A record that fails is tried again and reported. | A hold must work in one step, also when the forge is slow or down. |

Three pages change form. Review is a workflow across units, with every feature of the
review page kept. The seats page becomes the seat adaptors, **cap** and rows of the rules
document. An upgrade is **deploy**'s, and **install** keeps set-up and `doctor`.

Where the first draft of v3 had followed the code and not `design/`, it now follows
`design/`. The watcher and the notifier are units of their own. A role speaks to the hub
only through its bridge. No turn waits on a build. A question is an event. Each revision of
the rules document is recorded on the forge. Page 7 lists all of these.

## Open choices for the owner

Each has one recommendation.

**1. Repositories.** A unit must build alone. Does it need its own repository?
Example: a fix to the bridge.
- (a) One repository; a unit is a directory. One place for issues, labels and caps.
- (b) One repository for each unit. The forge enforces the boundary; 25 sets of settings.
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
- (a) A unit is gated on the platforms it runs on. The owner sets them for each unit in
  the root-owned landing settings, so a change cannot lower its own gate.
- (b) Every unit is gated on every platform, as today.

Recommended: **(a)**. It removes the 44 to 49 minute macOS gate from 13 units.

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

- The migration plan, and any change to code or to `design/`. Where page 7 finds `design/`
  saying two things, v3 says which it follows; the pages of `design/` are not edited here.
- The schemas themselves. The contracts page gives each contract's name, owner and
  guarantees; the fields are written when a unit is cut out.
- The design of the rehearsal's fake seats.
