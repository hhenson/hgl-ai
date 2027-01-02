# hgl-ai v3: architecture

**Status: agreed by the owner, 2026-12-18.** The owner approved the architecture as these
pages have it; the words are on hgl-ai#2362. Earlier the same day the owner had decided
the five choices that the proposal put; they are [below](#decided-by-the-owner). The owner
had also agreed twelve readings of the points that the owner had added, and one tree for
each task on a host; they are under [Added by the owner](#added-by-the-owner). Migration is
not planned here: its plan follows this agreement and is a design of its own. Tracking
issue: hgl-ai#2362.

**Changed by the owner, 2026-12-19:** a worker is bound to its task, and no seat stands
for the working roles (hgl-ai#2445). With it go one tree for a task's work, with a tree
apart for a reader since hgl-ai#8146, a task's state at two levels, a handover from one
binding to the next, and context in layers. Pages 2, 3 and 4 are changed to it. The
decisions and how they are read are [below](#workers-in-place-of-standing-seats).

**Asked by the owner, 2026-12-19:** the fleet is seen from the task's side, as one row
for each task and a timeline behind it (hgl-ai#2449). It rests on the workers above and
is read [below](#the-fleet-seen-by-task).

**Agreed by the owner, 2026-12-23:** a chat with the system, on [page 9](9-chat.md)
(hgl-ai#3857). Pages 2, 3, 4 and 7 have it.

**Agreed by the owner, 2026-12-25:** unit **integration**, which runs the integration tier
each night and before a release (hgl-ai#3932, q-d223602b). Pages 2, 3, 4 and 7 have it.

**Changed by the owner, 2026-12-20:** a roll has release tests and an automatic way back, and no rehearsal before it (hgl-ai#2636).
Pages 2, 3, 4, 5, 7 and 8 are changed to it.
It is decision 4 [below](#decided-by-the-owner).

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
3. **v3 keeps the thirteen parts that `design/` draws and adds fourteen.** 27 units, each
   with one job, its own build, its own version and its own artifact. Each fact has one
   writer.
4. **Units meet only at contracts:** messages, documents and commands with a schema and
   examples. Code that two or more units need lives once, in a library that lists its
   users. The kit is the library of every unit.
5. **One change, one unit.** A feature is a contract change, then one change for each unit
   it affects, each gated alone on the platforms that unit runs on.
6. **The language is Rust.** Every unit is written in it. The smaller units are expected
   to lower the cost of compiling.

## Read in order

1. [The current structure, measured](1-baseline.md). The baseline.
2. [The target architecture](2-architecture.md). The rules of v3, the diagram, the units.
3. [The boundary contracts](3-contracts.md). One card for each unit.
4. [The key workflows](4-workflows.md). Seventeen sequence diagrams.
5. [The build and change unit](5-build-and-change.md). How a unit builds alone and how a
   feature is split.
6. [The implementation language](6-language.md). Rust, decided.
7. [v3 against `design/`](7-from-design.md). What is kept, what is drawn again, and where
   the code has not converged.
8. [v3's hub and the switch](8-rehearsal-and-switch.md). It followed the
   agreement. The owner decided its four choices on 2026-12-18 (hgl-ai#2413), and the
   architect read the rest (hgl-ai#2417).
9. [The chat with the system](9-chat.md). The role that answers the owner, the one gate for
   what it may do, search, and the order in which it is built.

[Hosts, places and order](hosts.md) says which host takes work and what goes first
(hgl-ai#8363).

## Against the owner's standing priorities

From hgl-ai#2356, 2026-12-18.

| Priority | How v3 answers | What it costs |
| --- | --- | --- |
| The operator only interacts; everything else is automated. | The operator's whole surface is the `hgl-ai` command: ask, answer, adjust a rule, look. Dispatch, review, gate, landing, deploy, recovery and unblocking are workflows with no person in them, but for [what a landing cannot roll out](4-workflows.md#what-a-landing-cannot-roll-out). | One owner step is left in the flow: the root-owned landing settings, by the owner's ruling. With it goes the owner's approval of a record that leaves out a platform no builder can build. A host's set-up is the owner's as well: [where a way out stops](3-contracts.md#where-a-way-out-stops) lists what is. |
| Pragmatic, never so complicated that the system is hard to use. | One command. One status table. One rules document. Every unit is started, stopped and checked the same way. Each unit is small enough to read. | More services: 15 on the hub host, against seven running today and three more built and switched off. A tester beside the builders. More, smaller changes for one feature. |
| Flexible, so an adjustment is one easy step. | Every fleet rule is data in one document. One command changes it, with the reason. No code change, host file, restart or deploy. An exception is one step as well: a way out gets one named item past a stall that no rule foresaw, on the record. The landing override is the first of them. | A new kind of typed rule needs a contract change first. A text rule needs nothing. A way out sets a rule aside for one item, so each one is marked, reaches the owner and can be looked at again. |

## v3 and `design/`

[Page 7](7-from-design.md) reads `design/` line by line against v3. In short:

- **Kept.** The mission, the objectives O1 to O8, the seven lines that always hold (the
  third with the tester named, the fourth with the operator's override and the sixth with
  one gap, all stated), and the thirteen parts of the system diagram. Of the 133 numbered
  features and requirements, 101 hold in v3 as `design/` writes them.
- **Added.** What `design/` does not have: a unit is also the unit of build, test and
  deploy; contracts are schemas with examples; one change touches one unit; a roll has
  release tests and an automatic way back. Fourteen units are added. Eleven of them are work that `design/`
  describes inside a component page, and three are new: **kit**, **checks** and
  **integration**.
- **Drawn again.** Thirty-two features, which are these ten matters:

| `design/` | v3 | Why |
| --- | --- | --- |
| One program: one `hgl-ai` binary is every service and command. | One artifact for each unit, behind the one command `hgl-ai`. | One binary is one unit of build, test and deploy. That is the loop the owner asked to shorten. |
| The forge merges. The lander runs a train and builds ahead. | The lander merges with git, one change at a time. No train. The forge still enforces who may push `main`; it no longer checks the statuses at the merge. | One owner of `main`. The order approved on hgl-ai#2356 has this as step 8, and its forge-merge slices (hgl-ai#1045, hgl-ai#1047) are closed. A unit's gate is short. When a landing in another unit moves `main`, a waiting change needs a new gate on the new `main`, and the builder and the tester answer it from the work they have. That is what the train was for. |
| The changed paths choose a recipe's steps. One recipe for each repository. | The changed unit chooses. One short recipe for each unit of hgl-ai. | Path lists miss tests and select most steps anyway (page 1). |
| The builder builds and tests, and removes its output after each build. | The builder builds, in the task's own tree, which keeps its build output. The tester tests what was built. | The owner, 2026-12-18: building and testing are two responsibilities, and a task's builds use the compiler's own cache. |
| The operator lands what the rules have cleared and deploys at the owner's word. | The coordinator asks the lander; deploy rolls. The operator relays the owner's words, and asks for a landing at the owner's word through the same gate. It may also override: one named head lands though the rules have not cleared it, on the record. Every unit that can hold work back has such a way out, in one shape. | The owner's priority of 2026-12-18: the operator only interacts. The override and the way out are the owner's words of the same day, for faults and cases that no rule foresaw. |
| On a spent allowance the controller moves the work. | The coordinator binds the task's worker again on another account, by the rules document, and the bridges hand its state over. What was pushed is kept. The session is carried where the model stays the same and the runtime can carry it. | No model turn for a rule. The owner approved cutting hgl-ai#1028 on 2026-12-18, and decided the rest on 2026-12-19. |
| A seat stands: a model set by configuration, under a name, which waits for work. A review starts fresh each round, in a fresh worktree. | A worker is bound to one task and cleared with it. The coordinator chooses its account and model for that task, inside the account's limit, and starts a task only inside the fleet's one count of tasks in hand. One reviewer keeps its context for a pull request, and reads the exact head, in a tree of its own where the task's tree is a writer's or in use. The control seats still stand. | The owner's decision of 2026-12-19 (hgl-ai#2445): no seat is tied to an account "just in case". |
| A release is a landing: the version change goes through the gate. | A release publishes a landed commit, once every unit's whole recipe has passed there. | A unit's version is its commit, so a roll has no version change. Only what is published has a number. Where a repository keeps that in a file, its change lands first, as any other. |
| An owner's decision is not a rule until it is recorded on the forge. | A change to the rules document takes effect at once and is recorded on the forge just after. A record that fails is tried again and reported. | A hold must work in one step, also when the forge is slow or down. |
| Slack equals the console. What the owner says that is not about design reaches the controller. | Both show the same threads, but what changes something is tapped on the page only. The deputy, a role of its own, answers the owner. | The owner's decision of 2026-12-23 (hgl-ai#3857). Slack has no passkey, so a tap there does not prove who tapped. |

Three pages change form. Review is a workflow across units, with every feature of the
review page kept but review 5, which names the builder for the tests. The seats page
becomes the seat adaptors, **cap**, rows of the rules document and the coordinator's
choice of a worker for each task. An upgrade is
**deploy**'s, and **install** keeps set-up and `doctor`.

Where the first draft of v3 had followed the code and not `design/`, it now follows
`design/`. The watcher and the notifier are units of their own. A role speaks to the hub
only through its bridge. An implementor may run Cargo on local edits, fix a failure and
run again in the same turn. These checks produce no build record or verdict. For a builder
or tester request the role pushes and ends the turn. A question is an event. Each revision
of the rules document is recorded on the forge. Page 7 lists all of these.

## Decided by the owner

The proposal put five choices to the owner. The owner decided all five on 2026-12-18. The
record is on hgl-ai#2362.
The owner changed the fourth on 2026-12-20 (hgl-ai#2636).

| | Matter | Decision | Example |
| --- | --- | --- | --- |
| 1 | Repositories | One repository, hgl-ai. Each unit is a directory. `checks` enforces the boundary. | A fix to the bridge is a change under `units/bridge/`. |
| 2 | One change, one unit | Strict. A contract change and its provider are two changes. | A new optional field is one change. The unit that fills it is another. |
| 3 | Platforms | A unit is gated only on the platforms it runs on. A platform is left out of a unit's gate only where the root-owned landing settings and the record in the unit's recipe both say so, so a change cannot lower its own gate. | The coordinator runs only on the Linux hub host. Its gate has no macOS build. |
| 4 | What stands between a landing and live work | Release tests and an automatic way back (the owner, 2026-12-20, in place of a rehearsal before each roll and every night). The way back acts only when a new version fails its health check. | A new builder that fails its health check is replaced by the version before. A builder change that breaks the lander's reading of a build's result, while both look healthy, is not caught: it shows in live work, and a person rolls back with one command. In this example the contract had no example of that result, so the fix adds one. |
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

Point 2 now has one exception (hgl-ai#6517). An implementor may build and test its
change with Cargo in its turn ([roles](3-contracts.md#roles)). The builder and tester
still supply the proof for Ready and landing.

Where the words left room, v3 reads them as follows. The owner agreed all twelve on
2026-12-18. They had been put as a to l. Of readings 1 to 8 the owner said: "a-h look
good". Then, with readings 9 to 12 added: "accept a-l". The owner approved the
architecture as a whole later that day.

Agreed by the owner:

1. **"The release is good to land"** is read as the change that is to land: one pull
   request at one head. Publishing to GitHub is apart from it. What lets a release out is
   on the card of [release](3-contracts.md#release) (the owner, 2026-12-24, hgl-ai#4341).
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
8. **No longer holds.** It said who runs the rehearsal, which the owner dropped on 2026-12-20 (hgl-ai#2636).
   A roll has release tests, which the tester runs, and an automatic way back (decision 4 [above](#decided-by-the-owner)).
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
12. **A way out can also set aside the proof before a roll,** and, with the owner's yes,
    the proof before a release. So reading 3 holds for what the rules move, and
    `hgl-ai deploy override roll` is its stated exception, a second step with its own
    record. The owner agreed the exception with this reading.

**One tree for each task on a host** is agreed by the owner as well, 2026-12-18: "One per
host makes sense, that was really what I was getting at. When we move to a kubernetes env,
this may be dealt with slightly differently, but for my current state this is correct."
It is drawn on the [tree](3-contracts.md#tree) card and on
[page 5](5-build-and-change.md#where-a-unit-is-built-and-tested).

## Workers in place of standing seats

On 2026-12-19 the owner decided that a worker is bound to its task, and that no seat
stands for work "just in case". The record is hgl-ai#2445. It changes v3 only.

| | The owner's decision | Where it is drawn |
| --- | --- | --- |
| 1 | v3 only. The pages and the contracts are changed before they land, and v2 keeps its seats until the switch. | Pages 2, 3 and 4, and page 8 in its own text (hgl-ai#2446). |
| 2 | N is one count of active workers for the fleet, with limits for an account in the rules: one Claude on the Agy account at a time, for example. Refined on the same day (hgl-ai#2452): active is bound and not running, and N counts the active issues that are open, "more about the work less about the workers", with "an obvious expectation on workers". | The [rules](3-contracts.md#rules) and [coordinator](3-contracts.md#coordinator) cards. [Workflow 1](4-workflows.md#1-task-intake-and-dispatch). Readings 1, 2, 11, 16 and 20 below. |
| 3 | One reviewer worker for a pull request keeps its context across rounds. The final Astra round is a worker of its own, `review-final-<repo>#N`. | [Workflow 3](4-workflows.md#3-review). The [roles](3-contracts.md#roles) card. |
| 4 | An account that runs out in the middle of a task: the task is bound again to a new worker on another account, which resumes from the pushed branch and the task's notes. Committed and pushed work is not lost. As first worded the session was lost. By decision 10 as refined, a new account of the same model carries the session where a probe of the runtime says that it is safe, and otherwise the first wording holds. | [Workflow 12](4-workflows.md#12-a-worker-is-bound-again). The [bridge](3-contracts.md#bridge) and [coordinator](3-contracts.md#coordinator) cards. |
| 5 | The control roles keep their names: controller, triage, architect, designer, operator. | [Page 2](2-architecture.md#seats-and-workers). |
| 6 | The contracts of the work hosts (hgl-ai#2416) do not land until this is settled. The other changes of v3 land as before. | Not a matter of these pages. The tasks that follow are listed on hgl-ai#2445. |
| 7 | The tree is the task's too: one for a task, shared by its implementor and its reviewer workers, and cleared with the task. So is everything that a task produces on a host: its builds, with their directories, caches, test output and logs, and its other state. All of it is named by the task, shared by its implementor, its reviewer and its gate's builds, and cleared with it. A reviewer has no second checkout. The safeguard is mechanical: when a round ends, the role logic commits and pushes the work, so the tree is clean at the reviewed head, and the two take turns in the one tree. The rule of one tree for a task on each host stands. Changed since (hgl-ai#8146): where the task's tree is a writer's or in use, a reader gets a tree of its own at the commit that its note names, kept for its next rounds and cleared with the task's place. Turns of a task on a host still run one at a time (hgl-ai#8157). | [Page 2](2-architecture.md#seats-and-workers). The [tree](3-contracts.md#tree), [roles](3-contracts.md#roles), [builder](3-contracts.md#builder), [tester](3-contracts.md#tester) and [cap](3-contracts.md#cap) cards. Workflows [2](4-workflows.md#2-a-turn) and [3](4-workflows.md#3-review). [Page 5](5-build-and-change.md#where-a-unit-is-built-and-tested). |
| 8 | Destructive testing or debugging never runs in the task's shared tree. It has its own tree and build state, named with a suffix, `hgl-ai#2732-test` or `hgl-ai#2732-debug`, which belong to the same task and are cleared with it. | The [tree](3-contracts.md#tree) card. Workflows [9](4-workflows.md#9-a-custom-test) and [10](4-workflows.md#10-a-debug). |
| 9 | The debugger and tester roles follow the same pattern. Their workers are `debug-<repo>#N` and `test-<repo>#N`, in the trees of decision 8, and keep their context bound until the task goes away. | The [coordinator](3-contracts.md#coordinator) card. Workflows 9 and 10. |
| 10 | State is bound at two levels. What is specific to a model, the session with its context and any runtime cache, is bound to the worker's model, `<model>-[impl-<repo>#N]`. What is not, the tree, builds, notes, handoff record, findings and history, is bound to the task and moves with it. Every artifact names its level. Refined: the line is the model and not the account. A new account of the same model keeps the session, and only a new model throws it away. | [Page 2](2-architecture.md#the-two-levels-of-state). [What holds for every contract](3-contracts.md#what-holds-for-every-contract), 6. |
| 11 | The seat adaptors carry a handover protocol, so that a binding's state moves safely and mechanically: `quiesce`, `export`, `accepts`, `import`, `verify`, `release`, at one of three levels, `full`, `replay` or `task-only`. The handoff record is kept current at every round end. The bridge drives it, and a worker never moves its own state. | [Page 2](2-architecture.md#the-handover). The [bridge](3-contracts.md#bridge), [roles](3-contracts.md#roles) and [seat adaptors](3-contracts.md#seat-adaptors) cards. Workflow 12. |
| 12 | The long-lived roles, first the architect and the designer, keep their context in three layers: a base, bound to the role, capped and versioned; a topic, bound to one issue; a session, bound to the model. A new topic starts from the base. The base grows only by reviewed distillation. It is a memory aid and not the record. | [Page 2](2-architecture.md#context-in-layers). [Workflow 13](4-workflows.md#13-a-topic-closes-and-a-layer-grows). |
| 13 | The base is itself layered and serves every role, workers too: core, in the wrapper; project, in the project's own repository; role, with the role. A binding loads them in that order, then its topic. A narrower layer may not contradict a wider one. Each has its cap and its owner. | The same. |
| 14 | The layers stay small: an index with detail on demand, a terse house style with rule ids and a glossary, an order that the provider's cache can serve, a check of each cap and a back-test before a shorter version is adopted. No special token format. | The same. The [checks](3-contracts.md#checks) card. |
| 15 | Several accounts of one runtime under one user of a host are a standard feature, for every runtime. Each account is a login with its own directory, signed in from afar and named in the rules with its host, runtime, plan and limits. Every seat adaptor states how it points its CLI at a login's directory. Where a CLI cannot, the adaptor declares that not available, a second login of that runtime on that user is refused, and a further account goes on another user. Usage reads every login as an account, and the coordinator chooses among accounts. A login that is missing or not signed in is refused when configured. | [Page 2](2-architecture.md#an-account-is-a-login). The [rules](3-contracts.md#rules), [seat adaptors](3-contracts.md#seat-adaptors), [bridge](3-contracts.md#bridge), [usage](3-contracts.md#usage), [coordinator](3-contracts.md#coordinator) and [install](3-contracts.md#install) cards. |

Where the decisions left room, v3 reads them as follows. These readings are the designer's.
The owner has not been asked them, but for the first: the owner decided on 2026-12-19
what N counts (hgl-ai#2452). The architect signs them off with this change, and puts to
the owner any that should be the owner's.

1. **"Active" is bound, and N counts tasks.** The owner decided both on 2026-12-19
   (hgl-ai#2452). A place is held from the start until the task is over, with a turn
   running or not. And N counts the active issues, not the workers. So N is the count of
   tasks in hand for the fleet. A task takes one place of N from the decision that starts
   it until it lands or closes, and its implementor, its reviewers, its debugger and its
   test writer take no further place. N = 10 is ten tasks in flight, and a task in review
   holds one place. That is the work slot of the owner's rule of 2026-12-15 (hgl-ai#2268).
   One exception: a task that waits for the owner's answer, with nothing else of it going
   on, gives up its place until a turn takes the answer (the owner, 2026-12-24,
   hgl-ai#4401).
   The rest is read from the answer of 2026-12-19, by the architect (hgl-ai#2452, comment
   86988). A limit of an account, which can be set for one model on an account, counts the
   workers that are bound to it, each from its binding until its task is over: "one Claude
   on the Agy account at a time" is one task on that account until it lands. The limits carry
   what the owner expects of the workers, so no second count, of workers for the fleet, is
   added. Should one be wanted, it is one more row of the rules. A control seat counts
   against the limit of its account and not against N. The cap of open pull requests for a
   repository (coordinator 5) stands beside N, as a row of its own: N is for the fleet,
   and counts a task from its start. A pin update takes no place of N. That is the
   designer's: it follows a landing, runs no model, and its worker has no account. One
   whose gate or review fails is made a task with an implementor, and takes a place from
   that decision, made only while N has room (the architect, hgl-ai#2447, comment 87071).
2. **Reviews are not starved.** A review takes no place of N, so it never waits for N. It
   needs an account, and there room goes first to the work nearest a landing: a final
   review, a review, an ask of a debugger or a test writer, and then a new task. That
   order is among the limits. A new task starts only while N has room for it, and while
   every review of the tasks with a place of N, and its own, can still be bound: an account
   of a family that wrote none of that task, inside its limit, for each stage that the
   rules ask. Room in N does not show that. Two implementors can hold the only accounts
   of two families, each of which the other's review needs, and then neither change
   lands. The same is checked again when a writer is bound again: it goes to a family
   that has not yet written only where a family is still left to review.
3. **More names by the same rule.** A stage of review beyond the owner's two is
   `review-<stage>-<repo>#N`: the light check of review 2 is `review-light-`. A task has
   one worker of a name at a time. The owner's "tester role" is the role that v3 calls the
   test writer, since the **tester** is a unit, which runs tests and has no model. Its
   worker is `test-<repo>#N`. The pin updater's is `pin-<repo>#N`: it runs no model, has
   no account, and is a writer of no family. Its binding names a host alone, and its turns
   run under the bridge's own user.
4. **A worker keeps its name when it is bound again,** and the binding has a number.
   Four things bind a worker again: its account ran out (decision 4), its task moved up
   a class (coordinator 14), a later ask of a debugger or a test writer names a build
   on another host, and the operator's `step`. Each is a handover.
5. **A round is a turn, and nothing is left that is not pushed.** The round end is the
   role's step at the end of every turn, a failed one too, and a turn that finds what a
   dead turn left runs it first. `design/` has it already (roles 4). So a commit of
   work in hand can be on the task's branch. Ready is still stated only for a head
   whose `ready` build passed. One gap is stated: a push that the forge refuses, or a
   restart, leaves a round end owed. The turn's end says whether the round end pushed.
   The bridge runs an owed one again with no model, and a worker that owes one is bound
   again only on its own host, where the tree holds the work.
6. **A review stays independent across bindings.** Who wrote a change is what the
   bridge recorded: the family of every turn that could write the task's branch, an
   implementor's under each binding and a control seat's on a task that it works itself
   (the architect, hgl-ai#2420, comment 85606). A reviewer is of none of them, and an
   implementor is never bound again to a reviewer's family. The lander reads those
   turns and not a Ready. A part of them is not enough: each turn names the head at
   which it started and the head that its round end left, and a review counts only
   where the turns make an unbroken chain from `main` to the reviewed head. A lost
   event, one set aside, or a push by another hand breaks it, and the review is then
   missing. A link is the turn that wrote and not the turn that pushed: work that a
   first account could not push is recorded under its own turn, whoever pushes it. A
   task carried from v2 starts its chain at the head that the operator's step names,
   with the families that the step names as its writers.
7. **A note is for a name.** So when a worker is bound again no note is moved and none
   is barred. `req.bridge.bind` takes the place of `req.bridge.release`, and one document
   for each seat, `doc.bridge.seat.<seat>`, the place of
   `doc.bridge.task.<seat>.<repo>.<n>`. The record that `design/` keeps for a seat is
   kept for an account and a model, `doc.usage.model.<account>.<model>`. The written
   name is for a person. In a contract a seat is its parts, role, repository and number,
   and no unit reads them out of the name: the `#` is in no key, and a stage of review
   is told from a repository's name.
8. **"Seat" stays the general word.** A seat is where a role runs its model. A control
   seat stands, and a worker is a seat that is bound to a task. So `note.<seat>`,
   `evt.bridge.seat` and the seat adaptors keep their names.
9. **A hold says what it covers:** the fleet, a host, an account, a role, a task or one
   seat. A hold could name a standing seat before. A worker has no name until its task
   is given out.
10. **What stays after a task.** A task's place goes: its trees, its build output, its
    test output and its logs. Its sessions are forgotten and its handoff records go. What
    is on the hub stays: the record and the result of a build, a verdict, and the
    artifact of a landed unit, which deploy may still install.
11. **No limit for a host is added.** N bounds the work in hand, the limits of the
    accounts bound the load, and every run is under **cap**. A limit for a host would be
    one more row of the same kind. An account is one login on one host (decision 15), so
    the account gives the host. Among accounts that the order leaves level, a host where
    the task has been worked comes first, by the bindings of its workers, then the host
    of the worker's last binding, the fewest workers bound, the name. **tree** states
    nothing on the hub, so the preference is by the bindings and not by the places.
12. **The designer is a control role of its own,** with its own seat and its own layer
    (decisions 5 and 12). It states no sign-off, which is the architect's. **The
    operator is not a seat:** it is the owner's local session, as page 2 has had it.
13. **A reviewer writes nothing in the tree that it reads,** the task's or its own. **cap**
    keeps its run from writing there. "Take turns" is read as one turn of a task at a time
    on a host, whichever tree each turn has (hgl-ai#8157). A reviewer's own test code goes
    in the task's test tree.
14. **A gate's merge keeps a tree apart,** `<repo>#N-gate`, on the host where the task is
    worked. Decision 7 is on the reviewer's checkout. A gate's merge is a commit
    that the task's tree never stands at. The tree is the task's and is cleared with it.
    That merge is pushed nowhere. A debug of a gate's build makes it again from the
    head and the `main` that the result names.
15. **No state of a tree is recorded for a build.** With the round end, every build of a
    role's tree is of a pushed commit. The `tree record` of the earlier text goes.
    This decision records the rule at the time. For the current exception for local Cargo
    checks (hgl-ai#6517), see [page 5](5-build-and-change.md#where-a-unit-is-built-and-tested).
16. **A debugger or a test writer counts in its account's limit only while an ask of it
    is open.** It stays bound, with its session and its tree, until the task is over
    (decision 9). An idle one takes no room of the limit. Otherwise one debug would cost
    its account a worker until the landing. For N this says nothing: the task has its one
    place, with a debugger or without. A later ask binds nothing, so it takes its room in
    the limit as a bind does, and waits where there is none. An ask is open until the
    worker's `evt.roles.done` for it, and not until its report is delivered.
17. **`replay` sits with decision 10.** Decision 10 throws the model's state away when
    the model changes. Decision 11 offers `replay` to another model of the same runtime.
    v3 reads them together: the session of the first model is deleted at `release` in
    every case, and `replay` builds a new session of the new model from its text. An
    adaptor names the levels that it has proven, and no other is tried. Until a probe of
    the runtime proves more, that is `task-only` alone, which is decision 10 as it is
    worded.
18. **Who does which step of a handover.** `quiesce` and `release` are the bridge's.
    `export`, `accepts` and `import` are commands of a seat adaptor, and `release` runs
    its `forget`. `verify` is a turn of the role, since only a role runs a model. The
    bundle is on the hub, so it crosses hosts and names no path of one. At `task-only`
    there is no session to verify: the proof is the first turn that ends with a result
    of the model, and `release` waits for it. Every step names its binding, so a step
    that comes late, or after a newer bind, touches nothing of the binding in force.
19. **The handoff record has two writers of its text and one of the document.** The
    model gives its part with the turn's result, the role adds what a tool can state,
    and the bridge writes `doc.bridge.handoff.<seat>`. The model's part names its turn
    and stays through a failed turn and a turn with no model. The worker's document
    names the record in force, by its revision, in the write that ends a turn, so a
    record that a displaced turn wrote is never read.
20. **A control seat's topic has the shape of a worker:** a name of the seat and the
    issue, a document, bindings, a session and a bundle of its own, state of the two
    levels, and a handover. A topic takes no place of N. Where its task is a worker's,
    that task has its one place, and a question or a sign-off lands no change. A task
    that a control seat works itself, a change to a layer, takes one place of N only
    while a worker is bound for it, as its reviewer is (hgl-ai#4401). In both cases the
    seat counts against the limit of its account, once. A topic is handed over when its
    next note comes, and not when the seat's row changes. Which control roles distil when
    a topic closes is a row of the rules document: the architect and the designer first
    (hgl-ai#2451, question 7). For the others the closing note clears the topic with no
    model run.
21. **"With the role"** is read as one file for each role, beside the core in the wrapper.
    A row of the rules document names the place. No layer's text is in hgl-ai, but for its
    own project's: hgl-ai is a tool for any project, and these texts are about ours.
22. **The index of open topics is not written in a layer.** Decision 12 puts it in the
    base. A list that changes with every topic would change the layer with no reviewed
    change, and would break the order that the cache needs. So the seat's own document
    lists its topics, and the role gives that list after the base.
23. **A worker distils through the architect.** Its handoff record has a part for what it
    would add to a layer. Its clearing sends that on as a `distil` note, with no model
    run, and the architect proposes the change or not. No note is sent where the worker
    had no line. The note names the layer and no task, so it opens no topic: its turn
    has a session of its own, which is forgotten at its end. The notes of a day go into
    one turn (hgl-ai#2451, question 8). A proposal, the architect's here or a seat's at
    a topic's close, pushes nothing: it opens a task for the change, and the turn that
    writes the change is a turn of that task, so its writer is on record.
24. **A layer's cap and keeper are stated at the head of its file.** So `checks layers`
    needs the file only, and raising a cap is a reviewed change. It counts tokens in one
    stated way, which is no vendor's: 4 bytes are one, rounded up. The owner set the
    first caps ([page 2](2-architecture.md#caps-and-keepers)).
25. **The designer reads a change to the architect's layer** (the owner, 2026-12-25,
    hgl-ai#2451, in place of the operator's check of decision 12), and one to the core.
    The operator is no seat and states no sign-off, so its check had no way to the
    lander. The designer's read of a contract has one, and the landing settings name the
    further paths for it. The back-test is **roles**', and is built when a layer passes
    three quarters of its cap. v2 has the command for two other roles.
26. **The task's text is a document.** A new session needs the issue, its thread and the
    findings, and a note expires. **state** keeps them as `doc.state.thread.<repo>.<n>`,
    and the bridge gives them with the turn request, with the handoff record.
27. **A session has one directory for a binding.** The vendor's CLI writes its session
    under the account's login, outside the task's place. The seat adaptor names that
    one directory, and **cap** opens it and no other session to the run.
28. **A task's place goes whole.** It is removed only when no turn, build or test run
    has a tree of it, and a mark keeps late work from making it again. A worker that
    was cleared is not bound again. A gate's merge holds no place back, since it can be
    made again. Clearing ends every binding: a session that was kept for a binding
    never proven is forgotten then, with no model turn.
29. **A step that arrives late is not refused on a guess.** The coordinator first has
    the bridge make that binding's number void. It refuses on the answer void, finishes
    on the answer bound, and until an answer the outcome is not known. A hold does not
    stand against a `step`: its note waits at the bridge (comment 85606).
30. **A further user of a host is no second host.** Decision 15 places a further account
    "on another host user". v3 keeps one bridge for a host, which starts a turn under
    the user that the account's row names. That user has no bridge, no hold and no
    place of its own. So a restart drains one bridge, and the builder still builds in
    the task's one tree. `hgl-ai install login`, with the runtime and the user, sets a
    login up, the bridge reports it, and the rules document checks the account's row
    against that. A control seat is placed by its account and its row names no host.
31. **A round end that is owed does not stop a bind on the same host.** The handover names
    the last pushed head and that a round end is owed, the new binding's first turn pushes
    it, and the old session is kept until then. The owed work is recorded under the turn
    that left it: that turn's end stands as it was published, and the bridge states apart
    that its round end is done, with the head. The coordinator takes only accounts on that
    host.
32. **A turn's end is decided before it is published.** The bridge writes the outcome in
    the worker's document, guarded by the binding, publishes what the document has, and
    then marks it published: one order. A bind that writes over a turn decides that turn's
    end, displaced, and its bridge publishes it. So a turn that was written over has one
    end on the hub, and the next turn waits for no host that is away.

## The fleet seen by task

On 2026-12-19 the owner asked that telemetry pivot on the task, now that every worker is
bound to one. The record is hgl-ai#2449. It rests on hgl-ai#2445 and changes v3 only.

| | The owner's point | Where it is drawn |
| --- | --- | --- |
| 1 | One row for each task: the task, what is active now (coding, reviewing, building, testing, debugging and so on), the implementor's model and account, the reviewer's, and more. | [Page 2](2-architecture.md#the-fleet-seen-by-task). The [state](3-contracts.md#state) card. |
| 2 | The row carries the progress of what runs: a build's steps for each platform against the usual time, a test run's counts and suite, a review's round, a landing's place in the queue. It comes from the builder's and the tester's own events. The set of fields is open. | [What holds for every contract](3-contracts.md#what-holds-for-every-contract), 7. The [builder](3-contracts.md#builder), [tester](3-contracts.md#tester) and [lander](3-contracts.md#lander) cards. |
| 3 | Two levels in the view. A click on a task's row opens its history, from a second table with one row for each event. So the data is two tables: the current state, derived, and the history, appended and the source. The history pivots other ways too: by model, by account, by host. | Page 2. The state and [usage](3-contracts.md#usage) cards. [Workflow 14](4-workflows.md#14-a-tasks-row-and-its-timeline). |

The operator put five proposals for the designer to settle. They are settled so:

| The operator's proposal | Settled as |
| --- | --- |
| Ten states, one at a time, each change an event. | The ten states are kept. One at a time, by a fixed order where two things run. A change is read from the event that caused it, and no event is published for the change itself (reading 2 below). |
| More columns: the pull request and its head, the round of review, the time in the state, the host, and the tokens and the cost of each binding. | All are in the row. The cost is **usage**'s to state. |
| History: every change of state and every binding is kept, and gives figures for each model. | The timeline. The figures are **usage**'s, by model, account, host, role and class. |
| Seen in the console's task view, in a command and in the owner's report. | All three. They read the same documents, and each has its own renderer. |
| One writer: the state unit derives the table. | So. |

The readings are the designer's. The architect signs them off, and the questions that
are the owner's are put on hgl-ai#2449.

1. **A test writer's turn shows as `TESTING`,** beside a build too, and a control seat's
   turn on a task that it works itself, such as a design, as `CODING`. An implementor's
   turn, or such a turn of a control seat, is `FIXING` where the task has had a
   send-back since its last Ready, whatever note started it. No state is added to the
   ten.
2. **A change of state is no event of its own.** A state is a reading of other units'
   events. Published as an event it would be the same fact in a second form, with a
   second writer, and the two could differ after a picture is built again. Nothing acts
   on a state: the coordinator decides from the events and the picture.
3. **The history table is the hub's events.** **state** keeps the pivot by task, and
   **usage** the counts by model, account and host. No third store is added. A note is
   in it by the bridge's event of it, `evt.bridge.note`, and not as a note. Every run
   has a start and an end as events, a custom test run too (`evt.tester.run`).
4. **A cost is counted in one place.** `design/` has it so: no count is kept anywhere
   but in the usage service. So **usage** states a task's cost as an event, and the row
   shows it.
5. **A review's progress is its round, its time and its tokens so far.** "Files or
   findings done" would be the model's own word in the middle of its turn, and costs
   tokens to say. It is not drawn.
6. **Progress is stated when a step or a suite ends,** and not on a clock, so a long
   build does not fill the hub.
7. **A time is the hub's.** A sender's clock can step back. The kit gives each event
   with the time at which the hub took it, and a duration is between two of those.
8. **How long a timeline is kept is a row of the rules document.** History is no record
   (hub 5 of `design/`), and the figures are sums that stay.
9. **How a trial of two models is set is not drawn.** The figures that it would be read
   from are.

## Not in this proposal

- The migration plan, and any change to code or to `design/`. Where page 7 finds `design/`
  saying two things, v3 says which it follows; the pages of `design/` are not edited here.
- The schemas themselves. The contracts page gives each contract's name, owner and
  guarantees; the fields are written when a unit is cut out.
- The text of the building, testing and debugging skills. v3 only names them, which the
  owner accepted on 2026-12-18. Their text is written with the implementation design.
- The text of the context layers. v3 says where each layer lives, how it changes and how
  long it may be.
- The probes of each runtime that a handover at `full` or `replay` rests on. Each is a
  task that follows.
