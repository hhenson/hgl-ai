# hgl-ai v3: architecture

**Status: agreed by the owner, 2026-12-18.** The owner approved the architecture as these
pages have it; the words are on hgl-ai#2362. Earlier the same day the owner had decided
the five choices that the proposal put; they are [below](#decided-by-the-owner). The owner
had also agreed twelve readings of the points that the owner had added, and one tree for
each task on a host; they are under [Added by the owner](#added-by-the-owner). Migration is
not planned here: its plan follows this agreement and is a design of its own. Tracking
issue: hgl-ai#2362.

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
3. **v3 keeps the thirteen parts that `design/` draws and adds thirteen.** 26 units, each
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
4. [The key workflows](4-workflows.md). Eleven sequence diagrams.
5. [The build and change unit](5-build-and-change.md). How a unit builds alone and how a
   feature is split.
6. [The implementation language](6-language.md). Rust, decided.
7. [v3 against `design/`](7-from-design.md). What is kept, what is drawn again, and where
   the code has not converged.
8. [The rehearsal, v3's hub and the switch](8-rehearsal-and-switch.md). It followed the
   agreement. The owner decided its four choices on 2026-12-18 (hgl-ai#2413), and the
   architect read the rest (hgl-ai#2417).

## Against the owner's standing priorities

From hgl-ai#2356, 2026-12-18.

| Priority | How v3 answers | What it costs |
| --- | --- | --- |
| The operator only interacts; everything else is automated. | The operator's whole surface is the `hgl-ai` command: ask, answer, adjust a rule, look. Dispatch, review, gate, landing, deploy, recovery and unblocking are workflows with no person in them. | One owner step is left in the flow: the root-owned landing settings, by the owner's ruling. With it goes the owner's approval of a record that leaves out a platform no builder can build. A host's set-up is the owner's as well: [where a way out stops](3-contracts.md#where-a-way-out-stops) lists what is. |
| Pragmatic, never so complicated that the system is hard to use. | One command. One status table. One rules document. Every unit is started, stopped and checked the same way. Each unit is small enough to read. | More services: 14 on the hub host, against seven running today and three more built and switched off. A tester beside the builders. More, smaller changes for one feature. |
| Flexible, so an adjustment is one easy step. | Every fleet rule is data in one document. One command changes it, with the reason. No code change, host file, restart or deploy. An exception is one step as well: a way out gets one named item past a stall that no rule foresaw, on the record. The landing override is the first of them. | A new kind of typed rule needs a contract change first. A text rule needs nothing. A way out sets a rule aside for one item, so each one is marked, reaches the owner and can be looked at again. |

## v3 and `design/`

[Page 7](7-from-design.md) reads `design/` line by line against v3. In short:

- **Kept.** The mission, the objectives O1 to O8, the seven lines that always hold (the
  third with the tester named, the fourth with the operator's override and the sixth with
  one gap, all stated), and the thirteen parts of the system diagram. Of the 133 numbered
  features and requirements, 112 hold in v3 as `design/` writes them.
- **Added.** What `design/` does not have: a unit is also the unit of build, test and
  deploy; contracts are schemas with examples; one change touches one unit; the whole is
  proven at a rehearsal. Thirteen units are added. Eleven of them are work that `design/`
  describes inside a component page, and two are new: **kit** and **checks**.
- **Drawn again.** Twenty-one features, which are these eight matters:

| `design/` | v3 | Why |
| --- | --- | --- |
| One program: one `hgl-ai` binary is every service and command. | One artifact for each unit, behind the one command `hgl-ai`. | One binary is one unit of build, test and deploy. That is the loop the owner asked to shorten. |
| The forge merges. The lander runs a train and builds ahead. | The lander merges with git, one change at a time. No train. The forge still enforces who may push `main`; it no longer checks the statuses at the merge. | One owner of `main`. The order approved on hgl-ai#2356 has this as step 8, and its forge-merge slices (hgl-ai#1045, hgl-ai#1047) are closed. A unit's gate is short. When a landing in another unit moves `main`, a waiting change needs a new gate on the new `main`, and the builder and the tester answer it from the work they have. That is what the train was for. |
| The changed paths choose a recipe's steps. One recipe for each repository. | The changed unit chooses. One short recipe for each unit of hgl-ai. | Path lists miss tests and select most steps anyway (page 1). |
| The builder builds and tests, and removes its output after each build. | The builder builds, in the task's own tree, which keeps its build output. The tester tests what was built. | The owner, 2026-12-18: building and testing are two responsibilities, and a task's builds use the compiler's own cache. |
| The operator lands what the rules have cleared and deploys at the owner's word. | The coordinator asks the lander; deploy rolls. The operator relays the owner's words, and asks for a landing at the owner's word through the same gate. It may also override: one named head lands though the rules have not cleared it, on the record. Every unit that can hold work back has such a way out, in one shape. | The owner's priority of 2026-12-18: the operator only interacts. The override and the way out are the owner's words of the same day, for faults and cases that no rule foresaw. |
| On a spent allowance the controller moves the work. | The bridge and the coordinator move it by the account order in the rules document. | No model turn for a rule. The owner approved cutting hgl-ai#1028 on 2026-12-18. |
| A release is a landing: the version change goes through the gate. | A release publishes a landed commit, once every unit's whole recipe has passed there. No version is bumped by hand. | A unit's version is its commit. |
| An owner's decision is not a rule until it is recorded on the forge. | A change to the rules document takes effect at once and is recorded on the forge just after. A record that fails is tried again and reported. | A hold must work in one step, also when the forge is slow or down. |

Three pages change form. Review is a workflow across units, with every feature of the
review page kept but review 5, which names the builder for the tests. The seats page
becomes the seat adaptors, **cap** and rows of the rules document. An upgrade is
**deploy**'s, and **install** keeps set-up and `doctor`.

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
| 4 | Where the whole is proven | At a rehearsal before each roll, and every night. | A builder change passes its own gate and breaks the lander's reading of a build's result. The rehearsal stops it before it is deployed, not before it lands. The fix adds the missing contract example. |
| 5 | Language | Rust, with no trial of another language. See [page 6](6-language.md). | A unit cut out of today's code stays Rust. A new unit is written in Rust. |

On the language the owner said: "Stick with rust for now, hopefully the smaller surface
makes the compiler cost less important."

## Added by the owner

On 2026-12-18 the owner added four points to the proposal. The words are on hgl-ai#2362.

| | The owner's point | Where it is drawn |
| --- | --- | --- |
| 1 | The landing rules include the operator's override: when the operator says a change is good to land, the lander lands it. | The lander's [card](3-contracts.md#lander). [Workflow 5](4-workflows.md#5-landing). |
| 2 | An implementor never builds directly. It works through a builder, on its own host unless it says otherwise. A task's tree is also its build tree and keeps its build cache. A builder builds, and then its job is over. Testing is its own job, on the built artifacts, with its own resources: release testing by the required recipes, and custom testing that an implementor or a reviewer asks for. | The [builder](3-contracts.md#builder), [tester](3-contracts.md#tester) and [tree](3-contracts.md#tree) cards. Workflows [2](4-workflows.md#2-a-turn), [4](4-workflows.md#4-build-test-and-gate) and [9](4-workflows.md#9-a-custom-test). [Page 5](5-build-and-change.md#where-a-unit-is-built-and-tested). |
| 3 | Debugging and testing are skills. Debugging is a seat over a debug tree, and testing by a seat is probably the same. | The [roles](3-contracts.md#roles) card. Workflows [9](4-workflows.md#9-a-custom-test) and [10](4-workflows.md#10-a-debug). |
| 4 | As for the landing, each component's data needs corrective tooling for what would stall the work: a way out that overrides a constraint, rewrites an envelope or bypasses a control. These belong to the operator, under the owner's direction. | [The way out](3-contracts.md#the-way-out) and the **Way out** row of each card. [Workflow 11](4-workflows.md#11-a-way-out). Rule V12. |

Where the words left room, v3 reads them as follows. The owner agreed all twelve on
2026-12-18. They had been put as a to l. Of readings 1 to 8 the owner said: "a-h look
good". Then, with readings 9 to 12 added: "accept a-l". The owner approved the
architecture as a whole later that day.

Agreed by the owner:

1. **"The release is good to land"** is read as the change that is to land: one pull
   request at one head. Publishing to GitHub is not changed, and still needs the owner's
   tag.
2. **An override sets aside every prerequisite,** the owner's bar, an open question to
   the owner and the check of one change, one unit among them. It is the operator's alone, it names one head, and it changes no
   setting. The root-owned landing settings name the operator as the one that may
   override.
3. **What landed by an override is proven before it is installed.** Deploy rolls a
   version only when it built and passed its release tests at the landed commit.
4. **"Non-release builds"** are the builds that a role asks for while it works. A build
   for a gate, a release or an artifact is of a commit, on a builder of each platform.
5. **"If the code builds correctly"** takes in the checks that read the source and run
   nothing: `checks`, format and lint are steps of the build recipe.
6. **"Testing is its own role"** is drawn twice: as a unit, the tester, which runs tests
   and has no model, and as a seat, the test writer, which writes tests when asked.
7. **"May make code change and compile code."** A debugger and a test writer change code
   only in a copy of the tree, and the builder compiles it, as for every role. A fix
   reaches the branch through the implementor, as `design/` has it.
8. **The rehearsal is release testing,** so the tester runs it.
9. **"Each component's data-set"** is every unit that owns a record or a control which
   can hold work back. Each has ways of its own, all in one shape. A unit that holds
   nothing has none.
10. **"Re-write an envelope"** is read as two things: a record that a unit owns is
    corrected or removed, and a note that waits is moved to another seat. The seat is the
    one part of an envelope that is corrected: the task and the head are what a note
    states.
    A result is never rewritten: not a receipt, a build's result, a verdict or a word of
    the owner.
11. **"Under the direction of the user"** is not checked by a tool. Only the operator's
    identity can send a way out, each use is recorded with its reason and reaches the
    owner, and the record names the thread where the direction is on one. No thread with
    the owner is needed for each use. The console and
    Slack do not send one. The root-owned landing settings stay out of reach, and so does
    all that needs the owner's sudo.
12. **A way out can also set aside the proof before a roll,** and at the owner's tag the
    proof before a release. So reading 3 holds for what the rules move, and
    `hgl-ai deploy override roll` is its stated exception, a second step with its own
    record. The owner agreed the exception with this reading.

**One tree for each task on a host** is agreed by the owner as well, 2026-12-18: "One per
host makes sense, that was really what I was getting at. When we move to a kubernetes env,
this may be dealt with slightly differently, but for my current state this is correct."
It is drawn on the [tree](3-contracts.md#tree) card and on
[page 5](5-build-and-change.md#where-a-unit-is-built-and-tested).

## Not in this proposal

- The migration plan, and any change to code or to `design/`. Where page 7 finds `design/`
  saying two things, v3 says which it follows; the pages of `design/` are not edited here.
- The schemas themselves. The contracts page gives each contract's name, owner and
  guarantees; the fields are written when a unit is cut out.
- The design of the rehearsal's fake seats. It is on
  [page 8](8-rehearsal-and-switch.md), which came after the agreement and has its own
  record.
- The text of the building, testing and debugging skills. v3 only names them, which the
  owner accepted on 2026-12-18. Their text is written with the implementation design.
