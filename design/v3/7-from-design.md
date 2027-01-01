# 7. v3 against `design/`

Status: agreed by the owner, 2026-12-18. The owner's decision of 2026-12-19 on workers
(hgl-ai#2445) is written in: one more matter, and nine more features drawn again in part.
The chat, agreed by the owner on 2026-12-23 (hgl-ai#3857), is written in as well: the tenth
matter, and two more features ([below](#the-chat)).

The owner, 2026-12-18: "the existing design is a good starting point, though we still have
not converged on that". So v3 starts from `design/`, not from the code. This page reads
`design/` against v3 and says what is kept, what is drawn again and why. It was written
while neither was agreed, and `design/` still is not. Where `design/` says two things it
says so, and where the code has not reached `design/` it says that too.

What was read: the system diagram, the 8 objectives, the 7 lines that always hold, the 126
numbered features of the 13 component pages and the 7 non-functional requirements. A
feature is cited as its page and number, such as "bridge 5".

## The short answer

- **Kept as `design/` writes them:** the mission, all 8 objectives, all 7 lines (the
  third with the tester named, the fourth with the operator's override and the sixth with
  one gap, all stated), all 13 boxes of the system diagram (ten with their job as
  written), and 101 of the 133 numbered features and requirements.
- **Drawn again:** 32 features, which are ten matters. They are listed
  [below](#the-features-v3-draws-again), each with its reason and what it gives up.
- **Added by the owner on 2026-12-18** (hgl-ai#2362): the operator's override, a builder
  that only builds, the tester, a task's tree that is also its build tree, debugging and
  testing as skills and as seats, and a way out of each unit's stalls, which is the
  override made general. Where one of them departs from `design/`, this page
  says so and names the owner.
- **Changed by the owner on 2026-12-19** (hgl-ai#2445): a worker is bound to its task,
  and no seat stands for the working roles. It is the ninth matter
  [below](#the-features-v3-draws-again).
- **Changed by the owner on 2026-12-23** (hgl-ai#3857): a role answers the owner in a chat, and
  unit **owner** carries out what the owner allows. It is the tenth matter
  [below](#the-chat).
- **Added:** what `design/` does not have. A unit is also the unit of build, test and
  deploy. A boundary is a schema with examples. One change touches one unit. A roll
  has release tests and an automatic way back.
- **Corrected on this pass:** the first draft of v3 was drawn from the code, and in
  thirteen places it had left `design/` without a reason. v3 now follows `design/` there.
  They are listed [below](#what-this-pass-changed-in-v3).

## The system diagram, box by box

Every box of ours in `design/3-architecture.md` is a unit of v3. Ten keep the job as
`design/` states it. The landing box, the seats box and the builder box change within.

| Box in `design/` | Unit in v3 | What v3 adds to it |
| --- | --- | --- |
| Console | **console** | It holds no state: it reads documents and sends requests. |
| Notifier | **notifier** | Which events are urgent is a row of the rules document. |
| Coordinator | **coordinator** | It never calls the forge or git, and keeps no rule in its code. |
| State projector | **state** | Its picture can be deleted and built again from the events. |
| Scheduler | **scheduler** | The schedules are rows of the rules document. |
| Watcher | **watcher** | The stall limits are rows of the rules document. |
| Usage service | **usage** | Nothing. |
| Landing | **lander** | It merges, and it runs no train. The operator's override is one of its rules, and its way out. See the features drawn again. |
| Forge adaptor | **forge adaptor** | It is the only holder of a forge API credential. |
| Bridge | **bridge** | It is the one hub identity for a host's turns. |
| Roles | **roles** | It is a command: a turn request in, checked messages out. |
| Seats | **seat adaptors** | One unit for each vendor. Limits go to **cap**. A control seat's definition goes to **rules**, and a worker's account and model are the **coordinator**'s choice for its task. |
| Builder | **builder** | It builds and no longer tests: testing is the **tester**'s. It builds in the task's tree. A result also names the tree and the platform. |

Fourteen units are added. Eleven are work that `design/` describes inside a component page.

| Unit added | Where `design/` has that work |
| --- | --- |
| **contracts** | Hub, "Ours": the kinds of note and event, and what the shared state means. |
| **rules** | Install 3 and 4 (configuration; a rule is set once). Roles, "Which seat". The coordinator's rules. |
| **owner** | Owner channel 2, 4, 6 and 7: questions, threads, the owner's words. |
| **slack** | Owner channel 4: Slack equals the console. |
| **tree** | Roles 3 and 4: one issue, one branch, one worktree. Builder 1 and 13: a worktree build, a copy of a build's cache. |
| **tester** | The builder page: "Build and test by tool". Builder 1, 3 and 12. |
| **cap** | Seats 5 and 7, builder 10: limits and the sandbox. |
| **deploy** | Install 7: an upgrade loses no work. Bridge 4. |
| **install** | The install page. The diagram does not draw it. |
| **release** | Forge 5 and 6: the release back, and outside contributions. Landing 10. |
| **cli** | Install 1: the command that agents use. |
| **kit** | Nowhere. New. |
| **checks** | Nowhere. New. |
| **integration** | Nowhere. New. |

## The objectives

`design/` says that a rule which cannot be traced to an objective has no reason to exist.
The twelve rules of v3 trace as follows.

| Rule of v3 | Serves |
| --- | --- |
| V1 one job, one unit. V4 two layers under a unit. | O8: code that reads one way. |
| V2 one writer for each fact. | O8: no two settings or commands disagree. O3 and O4: the hub refuses the wrong writer. |
| V3 units meet only at contracts. V5 a contract grows. | O6: an interface names a result. O2: an upgrade loses nothing. |
| V6 one change, one unit. V7 a unit's gate is that unit. | O8: "A change to hgl-ai lands as easily as a change to any other repository". Today its gate is 21 to 49 minutes (page 1). |
| V8 a unit deploys alone. | O2. |
| V9 fleet rules are data. | O4: the owner decides at little effort. O6: nothing fixed in the code. |
| V10 every unit is operated the same way. | O5 and O8. |
| V11 a roll has release tests and an automatic way back. | O2 and O3, with the tension below. |
| V12 a unit that can stall work offers a way out. | O2: work does not stop. O4: the owner decides at little effort. O5: each use is on the record. |

Six tensions with the objectives. Each is a decision of the owner or a stated cost, not a
silent change.

1. **O3 and V11.** O3 is met when "every `main` builds and passes its tests on each
   platform it supports". In v3 every unit does, for each change. No test of the
   units together comes before a roll.
   The way back acts only when a new version fails its health check.
   Two units that misunderstand each other while both look healthy show it in live work, and a person rolls back with one command.
   The owner decided this on 2026-12-20 ([README](README.md#decided-by-the-owner), 4).
2. **O3, O6 and the platforms of a unit.** A unit that runs only on the hub host is gated
   on that host's platform. That leaves a platform out, so by requirement 7 it is the
   owner's recorded choice. The record is in the unit's recipe, with who decided, when and
   why. The authority is a row of the root-owned landing settings. A platform is left out
   only where both say so, and a record counts only once `main` has it. For a platform
   that no builder can build, the owner's approval of the change that adds the record
   stands in for that. `checks` refuses a platform that the unit names or the release
   carries it on, and a package of the release, that is neither built nor recorded. The
   owner decided the principle on 2026-12-18
   ([README](README.md#decided-by-the-owner), 3).
3. **O7 and the lander.** The lander merges with git, an established tool. It no longer
   uses the forge's own merge. See the features drawn again.
4. **O1 and V6.** One feature is more changes, so more reviews. A contract change is a
   schema and examples: it could sit in the low tier of coordinator 10, which needs no
   model review.
5. **O3 and the override.** O3 asks that every `main` builds and passes its tests. An
   operator's override can land a change without that proof. The owner asked for it on
   2026-12-18, for faults and exceptional cases. Each override is recorded with what did
   not hold. The landed commit is still built and tested for its artifact, and deploy
   rolls only a version that passed, unless deploy's own way out is used as well.
6. **O3, O8 and the way out.** A way out sets a rule aside for one item: a hold, a cap, a
   proof before a roll. The owner asked for it on 2026-12-18, for the case that no rule
   foresaw. Each use names what it set aside, reaches the owner, and is counted, so one
   that recurs is mended by a rule.

## The lines that always hold

| Line of `design/3-architecture.md` | In v3 |
| --- | --- |
| An agent holds no forge credential and nothing that can move `main`. | Kept. It holds no hub credential either. An override, of the lander or of any other unit, is the operator's, and no seat can send one. |
| Only the owner channel carries the owner's words. | Kept: **owner** states them, from a face or from the operator marked as relayed. No way out writes them. |
| Only a builder states a build result. Only a reviewer of another family states a review result. | Kept for a build. Testing has left the builder (the owner, 2026-12-18), so a test result is stated only by the **tester**, in the same way. Builder 7 is drawn again in that part. No way out states a result or turns one: it sets the need for it aside. |
| `main` moves only through the landing gate, or by the owner's own hand. | Kept, with one more way through the lander, which the owner asked for on 2026-12-18. The operator's override lands one named head past the gate's evidence, and is recorded as that. `main` is still moved only by the lander or by the owner's own hand. The forge gives the right to push `main` to the lander's identity and to the owner. |
| Every receipt and every verdict is about one exact commit. | Kept. |
| Nothing that decides a matter lives only on the hub. | Kept, with one gap that is stated. The current rules document is on the hub and every revision is recorded on the forge, but a change takes effect at once and is recorded just after. See owner channel 6 below. A record that the forge adaptor set aside by a way out (`skip`) is in the same gap: it is on the hub, whole, and shows as not recorded until it is given again. |
| A part that publishes an event knows nothing of who listens. | Kept. |

## Component by component

| Page of `design/` | Features | Kept as written | Drawn again | Carried in v3 by |
| --- | ---: | ---: | --- | --- |
| Hub | 8 | 8 | | The hub, **contracts**, **kit**, **state** |
| Bridge | 6 | 5 | 2, in part | **bridge**, **deploy** (4) |
| Roles | 12 | 7 | 3, 5, 7, 9 and 11, in part | **roles**, **tree**, rows of **rules** |
| Seats | 8 | 6 | 1 and 2, in part | **seat adaptors**, **cap**, **bridge**, **coordinator**, **usage**, rows of **rules** |
| Coordinator | 15 | 12 | 1, 11 and 15, in part | **coordinator**, **watcher** (15), rows of **rules** |
| Scheduler | 3 | 3 | | **scheduler** |
| Review | 10 | 9 | 5, in part | A workflow: **coordinator**, **roles**, **builder**, **tester**, **usage** |
| Builder | 13 | 6 | 1, 6, 7, 10 and 12 in part; 2, 9 | **builder**, **tester**, **tree**, **cap**, **checks**, **roles** (11) |
| Forge | 12 | 11 | 3, in part | The forge, **forge adaptor**, **install**, **release** |
| Landing | 10 | 6 | 1, 2, 3; 10 in part | **lander**, **coordinator**, **roles**, **builder**, **release** |
| Owner channel | 16 | 11 | 4, 6, 8 and 12 in part; 11 | **owner**, **notifier**, **console**, **slack**, **cli** |
| Usage | 4 | 3 | 4, in part | **usage**, **bridge** |
| Install | 9 | 8 | 1 | **install**, **deploy**, **cli**, **rules** |
| Requirements | 7 | 6 | 3 | Every unit's two recipes |
| Total | 133 | 101 | 32 | |

A kept feature that lies inside one unit, such as a warm copy for a custom test (builder
13) or the commit and the push at a turn's end (roles 4), is stated in a few words on
that unit's card on page 3. v3 draws the boundaries and not a unit's insides.

Three pages change form:

- **Review** is a page of `design/` and a workflow of v3. The coordinator applies the
  review rules, the reviewer role makes the receipt, the builder runs the pre-check, the
  builder and the tester run a reviewer's custom tests, which `design/` calls probes, and
  usage counts the rounds.
- **Seats** is one page and five homes. A control seat's definition is a row of the
  rules document, and so is the mix of models that work is given to, so changing a model
  is one command. A worker's account and model are the coordinator's choice for its
  task. Running a vendor's model is a seat adaptor. Limits and the sandbox are **cap**.
  The state of a host's seats is the bridge's.
- **Install** keeps set-up and `doctor`. The upgrade of install 7 is **deploy**, which
  rolls one unit and not one host. Install 1 is drawn again, below.

The events of the hub page keep their meaning under the names of
[page 3](3-contracts.md):

| Event in `design/` | Contract in v3 |
| --- | --- |
| ready, receipt, blocked, question, run | `evt.roles.ready`, `.receipt`, `.blocked`, `.question`, `.run` |
| verdict | `evt.builder.built` (it built, or did not) and `evt.tester.verdict` (its release tests passed, or did not) |
| merged | `evt.lander.landed`. The lander publishes it for a merge by the owner's own hand as well, marked as the owner's. |
| failed, allowance-spent | `evt.bridge.turn` (failed, with the ending) |
| soft-limit | `evt.roles.limit` |
| usage | `evt.bridge.account` |
| escaped | `evt.roles.escaped` |
| stall | `evt.watcher.stall` |
| tick | `evt.scheduler.tick` |
| not run | `evt.builder.not_run`, `evt.tester.not_run` |

The controller's exceptions (roles 11) are kept, by another road. Its first sentence is
drawn again, under the seats that stand below: no seat has a capability. `design/` has the
controller subscribe to the `failed`, `soft-limit`, `allowance-spent` and `stall` events.
In v3 the coordinator reads them and sends on, as a note, each one that no rule settles.
The controller seat subscribes to nothing, and its bridge needs no right to read those
events. A bridge still reads `evt.scheduler.tick`, as its card says.

A build that was not run goes the same road (builder 8). `design/` has the controller and
the watcher pick it up. In v3 the watcher reports the wait, the coordinator asks for the
build again by rule, and it passes on what no rule covers. It is still not sent to the
author. A test run that was not run goes the same road.

## The features v3 draws again

Thirty-two features, in ten matters. The tenth, the chat, has a section of its own
([below](#the-chat)).

**One program (install 1).** `design/`: "One `hgl-ai` binary is the services, the bridge
with its roles and seats, the builder, the console and the command agents use."
v3: one artifact for each unit, behind the one command `hgl-ai`.
Why: one binary is one unit of build, test and deploy, and that is the loop the owner
asked to shorten. Given up: one file to install. **deploy** carries the versions instead.

**Who merges (landing 1, 2 and 3; forge 3 in part).** `design/`: the forge merges at a
named head when its required statuses pass; the lander runs a train and builds each change
on those ahead; "a rule holds even if hgl-ai has a bug".
v3: the lander checks the evidence and merges with git, one change at a time, only if
`main` is still the one proven.
Why: one owner of `main`. The order the owner approved on hgl-ai#2356 has "one landing
owner" as step 8, and the slices that planned the forge-merge route (hgl-ai#1045,
hgl-ai#1047) are closed. The content of that decision is still open; v3 proposes it.
Kept: the forge enforces who may push `main`; landing 4 to 9 hold as written; authors do
not chase `main`, more simply than before, because the lander never moves an author's
branch.
Given up: the forge's own check of the statuses at the merge, so a fault in the lander's
check is not caught by a second tool. And building ahead: a repository that is one unit
lands one change for each gate run when `main` moves under it. In hgl-ai a landing in one
unit still asks a waiting change of another unit for a new gate on the new `main`. Only
the work carries over: the builder and the tester answer from the work they have, where
nothing that the unit's build reads has changed.

**A release (landing 10, in part).** `design/`: "A release is a landing." The version
change goes through the same gate, with every integration step run.
v3: a release publishes a commit that has already landed, once every unit's whole recipe
has passed there. `design/` has the owner's tag mark it. In v3 the release unit tags it,
with no question to the owner when every proof is there. What was published is checked, as
written.
Why: a unit's version is its commit, so a roll has no version change to land. Only what is
published has a number: the next one after the last tag, or the one in the repository's
version file, whose change lands first, as any other. The owner decided on 2026-12-24 that
a release with every proof there needs no yes (hgl-ai#4341).

**What a gate runs (builder 2 and 9; requirement 3).** `design/` gives each repository
one recipe. Changed paths choose the gate steps. In v3 each changed unit of hgl-ai has
its own short recipe. In both designs hgl-ai runs integration tests outside the gate,
nightly, for releases and on request. Other repositories keep their path rules.
Why: the path lists select most steps for most changes and still miss tests (page 1;
hgl-ai#2356). Given up: choosing steps inside a unit. A repository that is one unit keeps
its one recipe and its path lists. Requirement 2 holds: an integration step covers one
area, and the paths it names are its unit's directory.

**Building and testing (builder 1, 6, 7, 10 and 12; roles 5 and 9; review 5; each in
part).** `design/`: the builder builds and tests, "by tool, the same way on every
platform". A role "asks a builder", and Ready follows "the builder's verdict" (builder 1,
roles 5 and 9). The builder "publishes each verdict", each about "one commit, merged onto
one `main`" (builder 6 and 7). "The builder's summary is the evidence that the change
builds and passes", and a probe is "the recipe's probe step" (review 5, builder 12).
Build output "is removed when the job is done" (builder 10).
v3, by the owner's word of 2026-12-18: a builder builds, and "if the code builds
correctly, its job is over". The **tester** tests what was built, on the artifacts, with
resources of its own, and states the verdict. A role's build runs on its own host unless
it says otherwise, in the task's own tree, and that tree keeps its build output until the
task ends. A `ready` build is of the head as that tree stands, with no merge onto `main`.
A probe is compiled by the builder and run by the tester.
Why, in the owner's words: "Testing and building, whilst related are not the same thing.
We should split the responsibility." And of the tree: "this should cache its builds so as
we iterate builds can use natural compiler caching of the build."
In v3 an implementor may also build and test its own change with Cargo in its turn
(hgl-ai#6517). Only the builder and tester supply proof for Ready and landing.
In both designs Ready follows a pass at that commit (roles 5). A gate's
evidence is about one commit merged onto one `main`, and the same work is never done
twice (builder 6). No agent can state a result (builder 7). A reviewer does not build,
and its challenge code runs on top of the exact commit, for it alone, with no verdict
(review 5, builder 12). Kept whole: a summary and not a log (builder 3), no agent waits
(builder 4), any platform from any host (builder 5), not run is not a failure (builder
8), for a test run as for a build, and a warm start (builder 13): a custom build goes to
the builder of the build that it names, and its summary says when it had to start cold.
Given up: one unit that says pass or fail for a commit. A gate's pass is two statements.
And a disk that is clean after every build: build output stays for the life of a task,
and the watcher reports a disk that fills.
Widened: a probe is a custom test, for an implementor as well as a reviewer, with scripts
as well as code. The debugger (builder 11, kept) works in the task's debug tree, at the
commit of the failed build, where it may change and compile code. It still commits nothing to
the branch. A test writer is a role beside it, which the owner put as "probably".

**The operator's work (owner channel 11; 12 in part).** `design/`: the operator "lands
what the rules have cleared through the lander's commands, deploys at the owner's word".
v3: the coordinator asks the lander and **deploy** rolls, with no person in either, but for
[what a landing cannot roll out](4-workflows.md#what-a-landing-cannot-roll-out). The
operator reads, relays the owner's words, and asks for a landing at the owner's word,
through the same gate.
Why: the owner's priority of 2026-12-18, that the operator only interacts. Owner channel
13 to 15 hold as written.
The operator's override is added to this, by the owner's word of 2026-12-18: "The lander
follows its landing rules, which must also include overrides from the operator". The
operator may have one named head landed though the rules have not cleared it. The lander
does the merge and holds the only right to push `main`, so landing 8 holds: the operator
holds no credential that can move `main`. For that one landing an override sets aside
what a landing otherwise needs: landing 4 and 7, the coordinator's review rules and
requirement 6. Those are counted as kept, because they hold for every landing that the
rules clear, and each override is recorded with what it set aside. `design/` has "a merge
by an administrator's override in the normal flow" under Never. An override is not the
normal flow: it is the stated exception. Owner channel 12 is "Relays, does not decide".
It holds but for the override. There the owner's text has the operator say when, so
owner channel 12 is drawn again in that part. v3 records who asked, and names the thread
where the request rests on the owner's word.
The owner made this general on the same day: "we need to provide similar corrective
tooling for each components data-set that would otherwise cause stalls in the workflow",
and "these overrides / tooling to work-around belong to the remit of the operator under
the direction of the user". v3 draws one pattern for every unit
([page 3](3-contracts.md#the-way-out)). Against `design/` it does three things. Owner
channel 11 has the operator use "the same commands and pages as everyone else: no back
door". A way out is a command that only the operator may use, so that clause is drawn
again with the rest of owner channel 11. It is still no back door: the unit acts, by its
own contract, and the operator gains no credential. Owner channel 12 is drawn again in
the part it already was: the operator says when, under the owner's direction. And for one
item a way out sets aside a feature that is otherwise kept: a hold (owner channel 10),
the cap and the review rules (coordinator 5, 9 and 11), Ready after a pass (roles 5),
work that is never done twice (builder 6), a release with every integration step run
(landing 10), a figure built from events (usage 1). Those are counted as kept, for the
reason given for the landing. Coordinator
8 already has it that the owner "can read and override" a routing decision. Owner channel
13 and 14 hold as written and carry the rest: a privileged step goes to the owner as one
command, and everything that the operator changes names it.

**A spent allowance (usage 4, in part).** `design/`: "the controller moves that seat's
work to a fallback".
v3: the coordinator binds the task's worker again on another account, by the mix and the
account order in the rules document, and the bridges hand its state over. What was
pushed is kept. The session is carried where the model stays the same and the runtime
can carry it (the owner, 2026-12-19, hgl-ai#2445).
Why: it is a rule, so it needs no model turn. The owner approved cutting hgl-ai#1028,
which built the controller's turn, on 2026-12-18. The rest of usage 4 holds: the owner
sets the order, and no move breaks a review's independence.

**Seats that stand (seats 1 and 2; roles 3, 7 and 11; coordinator 1, 11 and 15; bridge 2; each in part).**
`design/`: "A seat is family, model and thinking level, set by configuration", and it
carries its own record (seats 1 and 2). Ready work "goes to a free seat with the
capability it needs", and a reviewer is "a seat with the reviewer capability", with "the
lightest load" (coordinator 1 and 11). The watcher reports "an idle seat beside ready
work" (coordinator 15). "A review always starts fresh" (roles 7), and a reviewer "gets a
fresh worktree at the exact commit to review" (roles 3). The controller "decides which
seats have which capability" (roles 11). "A turn starts only when notes arrive" (bridge
2).
v3, by the owner's decision of 2026-12-19 (hgl-ai#2445): a worker is bound to one task
and cleared with it. The coordinator chooses its account and its model for that task,
from the mix in the rules document and from what each account has left, inside a limit
for each account. A task is started inside one count of tasks for the fleet, and holds
its place there until it lands (hgl-ai#2452), but for the time that it only waits for the
owner's answer (hgl-ai#4401). One reviewer worker takes every round of a pull request and
keeps its context, and a final round is a worker of its own.
The control seats still stand, under their names. A task has one tree on a host
for its work, and the role commits and pushes at the end of every turn (roles 4, kept). A
reviewer reads the exact commit in a tree of its own where the task's tree is a writer's
or in use (hgl-ai#8146, roles 3). It is kept from round to round and goes with the task's
place. A debug and a test that changes code have a tree apart. A task's state is of
two levels, the task's and the model's. When a worker is bound again, the task's moves
whole, and the session is carried wherever the model stays the same and the runtime can
carry it. What a seat knows before its task is text in layers: core, project and role.
Why, as the decision is recorded: workers are no longer named, standing seats "tied to
an account 'just in case'".
What holds in each: changing the model for a kind of work is still one line, and nothing
else notices (seats 1). What is known of a model's work is still counted from use (seats
2), for the account and the model that did it. Ready work is still taken up while there
is room, and the scarce models are kept for what only they can do (coordinator 1, roles
1). A reviewer is still chosen by rule, of another family, and is the same one as last
time (coordinator 11). The watcher still reports ready work that nothing takes up
(coordinator 15). A reviewer still has nothing of the author's session (review 6), and a
first review is still full and a later one a delta (coordinator 12). A reviewer still
reads the exact commit, and its challenge code is still on a probe branch (roles 3).
Later notes on a task still continue the same session (roles 7), now across accounts
too. Which model does which kind of work is still set in one place, and the controller
may still set it: it is the mix of the rules document, by role and class, and no
capability of a seat (roles 11). An idle seat still costs nothing, and a turn that
runs a model for work still starts only on a note (bridge 2). Two turns start with
none: the probe of a handover, which is one short question to a session that was
carried, and a round end that is owed, which runs no model. A seat can still be moved
and lose nothing (bridge 4): the handover is how.
Given up: a seat that is watched under one name from task to task, and a fresh reader and
a fresh worktree for each round of a review. The first round is fresh, and so
is a final round.

**When a rule takes effect (owner channel 6, in part).** `design/`: "Until it is recorded
it is not a rule."
v3: a change to the rules document takes effect at each reader's next decision, and the
forge adaptor records it on the forge just after. A record that fails is tried again and
reported.
Why: a hold or a cap must change in one step, also when the forge is slow or down. Given
up: for that moment the hub holds a rule that the forge does not. The rest of owner
channel 6 holds: an owner's answer is recorded once, in the owner's words, and is not
asked again.

## The chat

[Page 9](9-chat.md) adds the deputy, a role that answers the owner, and the gate in unit
**owner** that carries out what the owner allows (hgl-ai#3857). It is the tenth matter, and
draws again two features, each in part.

| `design/` | With the chat | Why |
| --- | --- | --- |
| Owner channel 4: "Slack equals the console." | The owner still answers, talks and closes a thread in either, and both show the same threads. A proposal that changes something is accepted on the page only, and a plain act, such as a hold, is done there only. | Slack has no passkey, so a tap there does not prove who tapped. |
| Owner channel 8: "Any other reaches the controller." | Any other conversation reaches the deputy. One about design still reaches the architect or a designer, and is answered in the same thread. | The owner's choice of 2026-12-23: a peer of the operator answers. |

What holds, and how:

- **Only the owner channel carries the owner's words.** A tap is a word of the owner. An act
  that the table lets through at once is marked as the deputy's, never as the owner's.
- **A decision reaches the record** (owner channel 6). It is written once on its issue, in the
  owner's own words. The line that the deputy made of them stands apart, marked.
- **Relays, does not decide** (owner channel 12). The deputy answers no question that is the
  owner's.
- **An agent holds no credential** and nothing that can move `main`. The deputy cannot even
  ask for a landing: **owner** asks for it, after the tap, and the lander's gate is the same.
- **Nothing that decides a matter lives only on the hub.** A decision with no issue goes to the
  one issue that a row of the rules names.
- **What is urgent goes out at once** (owner channel 3 and 16), until the owner sets an event to
  the stage `instead`. That event then waits some minutes for the deputy, and goes out with its
  own title and link, whatever the deputy says of it. A question that blocks work never waits.

## What this pass changed in v3

The first draft of v3 was drawn from the code. Read against `design/`, it had left
`design/` in these places without a reason. v3 now follows `design/` in each.

| `design/` | The first draft | v3 now |
| --- | --- | --- |
| Scheduler 2, coordinator 15: the scheduler only ticks; the watcher reads the picture and publishes stalls. | Stalls were the scheduler's, from deadlines that each unit set. | **watcher** is a unit. No unit asks for a deadline. |
| Owner channel 16: no part that publishes knows of the notifier. | Any unit could ask the owner unit to send an alert. | **notifier** is a unit that reads events. No unit asks it. |
| Bridge 5 and 6: the bridge sends on what a role gives it and stamps the seat and role. | **roles** published to the hub itself. | A role speaks to the hub only through its bridge. |
| Builder 4, roles 5: no agent waits on a build; Ready follows the pass. | A turn waited for its verdict. | The builder's or the tester's note starts the next turn. On a pass of the release tests of the build asked for Ready, Ready is published with no model run. |
| Roles 5: the forge adaptor opens or updates the pull request. | The role asked for it, then published Ready. | The adaptor opens it when it records Ready. |
| Hub, events: a question is an event. | A request to the owner unit. | `evt.roles.question`. |
| Owner channel 12: the operator relays the owner's answers, marked. | Only the console and Slack could. | The operator's command line may, marked as relayed. |
| Hub 5 and the sixth line: the hub is transport, not record. | The rules document and a version pin lived on the hub only. | Each revision is recorded on the forge. A pin is a row of the rules document. |
| Landing 4 and 7: the review the risk needs, no blocking thread, the owner's bar. | The lander asked for a receipt for every change and named no bar. | They are the lander's prerequisites, from the root-owned landing settings. The architect's bar is a sign-off at the head, `evt.roles.signoff`, and a clean receipt there. |
| Landing 9: a pin updater and a recipe refresher act after a merge. | Not drawn. | The builder takes the landed recipe. The coordinator sends a `pin` note, and the role that takes it runs no model. |
| Review 1 and 2: the pre-checks. Builder 11: the debugger. Coordinator 8: a new rule first runs without acting. | Not drawn. | Drawn: workflow 3, workflow 10 and the list of roles, the coordinator's card. |
| Seats 5, usage 1, review 10: soft limit, a login's usage, an escaped defect. | No contract carried them. | `evt.roles.limit` and `req.bridge.run`, `evt.bridge.account`, `evt.roles.escaped`. |
| Coordinator 13: a receipt covers one commit, and carries over a clean merge of `main`. | The lander's card tied the receipt to one `main` as well. | The receipt is at the head and carries over as written. The verdict is for the head on this `main`. |

## Where `design/` says two things

v3 says which it follows. The pages of `design/` are not edited here.

1. **Who merges.** `design/components/landing.md` says "The forge merges", with "A merge
   done by the lander that the forge could have done" under Never. Its section "Land asks"
   describes a lander service that lands by a conditional push. v3 follows the second.
2. **Who opens the pull request.** Roles 5 says the forge adaptor opens or updates it. The
   example on the same page has the role open it. v3 follows roles 5.
3. **Outcomes or mechanisms.** `design/README.md` says a feature is an outcome and not a
   mechanism. The "Land asks" section names settings, keys and a marker's lifetime. v3
   keeps such things on a unit's card or in its code.

## Where the code has not converged on `design/`

The plan to bring the code to `design/` is hgl-ai#999. 53 of its slices were open on
2026-12-18 (hgl-ai#2356). The rows below are the gaps that matter to v3.

| `design/` | The code on 2026-12-18 | v3 |
| --- | --- | --- |
| Only the forge adaptor writes to the forge (forge 9). | The adaptor is a command with no service. Policy code holds the forge interface: 61 read and 19 write methods, 158 uses in `gh` (page 1). | Kept. |
| The role commits, pushes and publishes Ready (roles 5). | The agent does these itself, by commands (hgl-ai#497, open). | Kept, but for who states the pass, which is drawn again. |
| No role builds or tests code itself (builder 1, roles 9). | An agent formats, lints and tests in its own turn, under a cap (`skill/SKILL.md`). | Only an implementor may build and test its change in its turn. The **builder** and **tester** still supply the proof. |
| One shared picture, built by the state projector (hub 3 and 8). | The projector's name is reserved and no service builds the picture. Three crates write the shared state (page 1). | Kept. |
| The routine flow runs by rule, with no model turn (coordinator 3). | The coordinator service runs. The controller seat, a model, still sends each review request and send-back and asks for each landing (the decision log of that day). | Kept. |
| The watcher publishes stalls (coordinator 15). | Stalls are not events yet (hgl-ai#1019, open). | Kept. |
| The usage service is the one part that counts (usage 1 to 3). | Not built (hgl-ai#1008 and hgl-ai#1009, open). | Kept. |
| A rule is set once (install 4). | A cap is in two host files. Eight places say who does what (hgl-ai#2356). The one document is planned (hgl-ai#1056, open). | Kept, as **rules**. |
| Every timer is a registered schedule (scheduler 1). | The scheduler runs. The train keeps a timer of its own. | Kept. |
| "Forgejo and GitHub are both supported" (forge 12). | The fleet has left GitHub for its own work. Whether to delete that provider is undecided (hgl-ai#1739, open). | Kept as written: one interface, no contract names a forge product, and Forgejo and GitHub are both providers, chosen for each repository in the forge adaptor's settings. hgl-ai#1739 would change `design/` and v3 together. |
| The forge merges; one train (landing 1 and 2). | Three switches in the settings and nine ways to land. One was used: the operator's script made all 490 landings of 11 to 18 December (hgl-ai#2356). | Drawn again. |
| One program (install 1). | Converged: one binary of 79 MB (page 1). | Drawn again. |
| The changed paths choose the steps (builder 9). | Converged: the changed paths choose among 74 steps, 56 of them integration steps (page 1). | Drawn again. |

The last two rows are the places where the code has reached `design/` and v3 leaves both.

## Words

v3 keeps the words of `design/README.md`. These change or are new.

| Word | In `design/` | In v3 |
| --- | --- | --- |
| Component | A part, described by what it does. | Unit: a part that is also built, tested, versioned and deployed alone. |
| Note | A typed message to a seat or a service. | A typed message to a seat. To a unit it is a request. |
| Seat | "A seat is a worker: one configured model", which stands under a name of its own. | Where a role runs its model. A control seat stands. A worker is a seat that is bound to one task, named by it and cleared with it. |
| Request | "A direct request stays direct." | A named contract that asks one unit for one thing. It gets a reply, and what the unit then did is an event. |
| Lander | Runs the train and publishes the gate status. The forge merges. | Moves `main`: checks the evidence and merges. |
| Train | The ordered line of approved changes, each built on those ahead. | Not used. A queue, one landing at a time. |
| Gate | The forge's checks, and one status from the lander for the rest. | The lander's check of the evidence. |
| Verdict | Pass, fail or not run for a build and its tests, for one commit on one `main` under one recipe. The builder states it. | The **tester**'s statement about the release tests of one build. That it built is the **builder**'s result. A gate's pass is both. Not run is an event of its own, the builder's or the tester's. |
| Recipe | The steps that build and test a repository. | Two for a unit: the build recipe and the release test recipe. |
| Probe | A role's own test code on top of a commit, run by a builder. | A custom test: the builder compiles it and the tester runs it. The probe branch keeps its name. |
| Override | Under Never, in the normal flow. | A way out: the operator's typed step for one named item, on the record. The landing override is the first. |
| Responder | A part that does one job when an event arrives. | Any unit that reads an event. |
| Contract, document, kit, face, release set, task's tree, test writer, way out, binding, a task's place, round end, level of state, handover, handoff record, context layer, topic | Not used. | [Page 3](3-contracts.md) and [page 5](5-build-and-change.md). |

## Method and limits

- I read each page of `design/` at `main` `c8003d3a` and marked each numbered feature kept
  or drawn again. "Kept" means the outcome holds in v3 as the feature states it. It does
  not mean v3 names the same mechanism.
- The counts are of numbered items. The Never lists and the examples were read and are not
  counted.
- The owner's input of 2026-12-18 on v3 (hgl-ai#2362) was written in after the first
  count. It moved nine features from kept to drawn again in part: eight for the builder
  and the tester, by the test that "who does it" is part of a feature, as it was for who
  merges, and owner channel 12 for the override. The override moved no feature of the
  landing page: it is an exception that its matter states.
- The owner's input of the same day on the way out was written in after that. It moved no
  feature: owner channel 11 and 12 were already drawn again, and what a way out sets aside
  for one item is counted as kept.
- The owner's decision of 2026-12-19 on workers (hgl-ai#2445) was written in after that.
  It moved nine features from kept to drawn again in part: seats 1 and 2, roles 3, 7
  and 11, coordinator 1, 11 and 15, and bridge 2. Roles 11 and bridge 2 were marked at
  the review of that change: the mix takes the place of a seat's capability, and a probe
  turn starts with no note. The handover and the context layers are added and move
  no feature: `design/` has neither.
- The owner's decision 15 of the same day, several accounts of a runtime under one user
  of a host, moved no feature. Usage 1 already has a row "for each login", and seats 1
  is drawn again above.
- The owner's ask of 2026-12-19 for the fleet seen by task (hgl-ai#2449) moved no feature.
  Usage 3 holds, with the account and the model in place of the seat as above, and so do
  owner channel 5 and hub 3 and 5. The row and the timeline are added. A feature that only
  names a seat, such as bridge 1, 3 and 4 or review 9, is counted as kept: a worker is a
  seat.
- The chat, which the owner agreed on 2026-12-23 (hgl-ai#3857), was written in after that. It
  moved two features from kept to drawn again in part: owner channel 4 and 8. The stage
  `instead` of `wakes` is not counted against owner channel 16, since the owner sets it event by
  event.
- The code column rests on page 1 and on the review of 2026-12-18 (hgl-ai#2356). I checked
  again that the adaptor has no service, that the projector's name is reserved with nothing
  behind it, and the three landing switches.
- Not checked: the Macs; the hosts' own settings files.
