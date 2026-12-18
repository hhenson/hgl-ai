# hgl-ai v3: architecture proposal

**Status: proposed, for the owner's review.** The architecture is not agreed. On
2026-12-18 the owner decided the five choices that the proposal put; they are
[below](#decided-by-the-owner). Migration is not planned here: it follows the owner's
agreement of the architecture. Tracking issue: hgl-ai#2362.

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
6. **The language is Rust.** Every unit is written in it. The smaller units are expected
   to lower the cost of compiling.

## Read in order

1. [The current structure, measured](1-baseline.md). The baseline.
2. [The target architecture](2-architecture.md). The rules of v3, the diagram, the units.
3. [The boundary contracts](3-contracts.md). One card for each unit.
4. [The key workflows](4-workflows.md). Eight sequence diagrams.
5. [The build and change unit](5-build-and-change.md). How a unit builds alone and how a
   feature is split.
6. [The implementation language](6-language.md). Rust, decided.
7. [v3 against `design/`](7-from-design.md). What is kept, what is drawn again, and where
   the code has not converged.

## Against the owner's standing priorities

From hgl-ai#2356, 2026-12-18.

| Priority | How v3 answers | What it costs |
| --- | --- | --- |
| The operator only interacts; everything else is automated. | The operator's whole surface is the `hgl-ai` command: ask, answer, adjust a rule, look. Dispatch, review, gate, landing, deploy, recovery and unblocking are workflows with no person in them. | One owner step is left: the root-owned landing settings, by the owner's ruling. With it goes the owner's approval of a record that leaves out a platform no builder can build. |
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
| The forge merges. The lander runs a train and builds ahead. | The lander merges with git, one change at a time. No train. The forge still enforces who may push `main`; it no longer checks the statuses at the merge. | One owner of `main`. The order approved on hgl-ai#2356 has this as step 8, and its forge-merge slices (hgl-ai#1045, hgl-ai#1047) are closed. A unit's gate is short. When a landing in another unit moves `main`, a waiting change needs a new verdict on the new `main`, and the builder states it from the work it has. That is what the train was for. |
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

## Decided by the owner

The proposal put five choices to the owner. The owner decided all five on 2026-12-18. The
record is on hgl-ai#2362.

| | Matter | Decision | Example |
| --- | --- | --- | --- |
| 1 | Repositories | One repository, hgl-ai. Each unit is a directory. `checks` enforces the boundary. | A fix to the bridge is a change under `units/bridge/`. |
| 2 | One change, one unit | Strict. A contract change and its provider are two changes. | A new optional field is one change. The unit that fills it is another. |
| 3 | Platforms | A unit is gated only on the platforms it runs on. A platform is left out of a unit's gate only where the root-owned landing settings and the record in the unit's recipe both say so, so a change cannot lower its own gate. | The coordinator runs only on the Linux hub host. Its gate has no macOS build. |
| 4 | Where the whole is proven | At a rehearsal before each roll, and every night. | A builder change passes its own gate and breaks the lander's reading of a verdict. The rehearsal stops it before it is deployed, not before it lands. The fix adds the missing contract example. |
| 5 | Language | Rust, with no trial of another language. See [page 6](6-language.md). | A unit cut out of today's code stays Rust. A new unit is written in Rust. |

On the language the owner said: "Stick with rust for now, hopefully the smaller surface
makes the compiler cost less important."

## Not in this proposal

- The migration plan, and any change to code or to `design/`. Where page 7 finds `design/`
  saying two things, v3 says which it follows; the pages of `design/` are not edited here.
- The schemas themselves. The contracts page gives each contract's name, owner and
  guarantees; the fields are written when a unit is cut out.
- The design of the rehearsal's fake seats.
