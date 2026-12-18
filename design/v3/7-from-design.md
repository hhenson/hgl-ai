# 7. v3 against `design/`

Status: proposed.

The owner, 2026-12-18: "the existing design is a good starting point, though we still have
not converged on that". So v3 starts from `design/`, not from the code. This page reads
`design/` against v3 and says what is kept, what is drawn again and why. It treats neither
as agreed: where `design/` says two things it says so, and where the code has not reached
`design/` it says that too.

What was read: the system diagram, the 8 objectives, the 7 lines that always hold, the 126
numbered features of the 13 component pages and the 7 non-functional requirements. A
feature is cited as its page and number, such as "bridge 5".

## The short answer

- **Kept as `design/` writes them:** the mission, all 8 objectives, all 7 lines (the sixth
  with one stated gap), all 13 boxes of the system diagram (eleven with their job as
  written), and 121 of the 133 numbered features and requirements.
- **Drawn again:** 12 features, which are seven matters. They are listed
  [below](#the-features-v3-draws-again), each with its reason and what it gives up.
- **Added:** what `design/` does not have. A unit is also the unit of build, test and
  deploy. A boundary is a schema with examples. One change touches one unit. The whole is
  proven at a rehearsal.
- **Corrected on this pass:** the first draft of v3 was drawn from the code, and in
  thirteen places it had left `design/` without a reason. v3 now follows `design/` there.
  They are listed [below](#what-this-pass-changed-in-v3).

## The system diagram, box by box

Every box of ours in `design/3-architecture.md` is a unit of v3. Eleven keep the job as
`design/` states it. The landing box and the seats box change within.

| Box in `design/` | Unit in v3 | What v3 adds to it |
| --- | --- | --- |
| Console | **console** | It holds no state: it reads documents and sends requests. |
| Notifier | **notifier** | Which events are urgent is a row of the rules document. |
| Coordinator | **coordinator** | It never calls the forge or git, and keeps no rule in its code. |
| State projector | **state** | Its picture can be deleted and built again from the events. |
| Scheduler | **scheduler** | The schedules are rows of the rules document. |
| Watcher | **watcher** | The stall limits are rows of the rules document. |
| Usage service | **usage** | Nothing. |
| Landing | **lander** | It merges, and it runs no train. See the features drawn again. |
| Forge adaptor | **forge adaptor** | It is the only holder of a forge API credential. |
| Bridge | **bridge** | It is the one hub identity for a host's turns. |
| Roles | **roles** | It is a command: a turn request in, checked messages out. |
| Seats | **seat adaptors** | One unit for each vendor. Limits go to **cap**, and a seat's definition to **rules**. |
| Builder | **builder** | A verdict also names the tree and the platform. |

Twelve units are added. Ten are work that `design/` describes inside a component page.

| Unit added | Where `design/` has that work |
| --- | --- |
| **contracts** | Hub, "Ours": the kinds of note and event, and what the shared state means. |
| **rules** | Install 3 and 4 (configuration; a rule is set once). Roles, "Which seat". The coordinator's rules. |
| **owner** | Owner channel 2, 4, 6 and 7: questions, threads, the owner's words. |
| **slack** | Owner channel 4: Slack equals the console. |
| **tree** | Roles 3 and 4: one issue, one branch, one worktree. |
| **cap** | Seats 5 and 7, builder 10: limits and the sandbox. |
| **deploy** | Install 7: an upgrade loses no work. Bridge 4. |
| **install** | The install page. The diagram does not draw it. |
| **release** | Forge 5 and 6: the release back, and outside contributions. Landing 10. |
| **cli** | Install 1: the command that agents use. |
| **kit** | Nowhere. New. |
| **checks** | Nowhere. New. |

## The objectives

`design/` says that a rule which cannot be traced to an objective has no reason to exist.
The eleven rules of v3 trace as follows.

| Rule of v3 | Serves |
| --- | --- |
| V1 one job, one unit. V4 two layers under a unit. | O8: code that reads one way. |
| V2 one writer for each fact. | O8: no two settings or commands disagree. O3 and O4: the hub refuses the wrong writer. |
| V3 units meet only at contracts. V5 a contract grows. | O6: an interface names a result. O2: an upgrade loses nothing. |
| V6 one change, one unit. V7 a unit's gate is that unit. | O8: "A change to hgl-ai lands as easily as a change to any other repository". Today its gate is 21 to 49 minutes (page 1). |
| V8 a unit deploys alone. | O2. |
| V9 fleet rules are data. | O4: the owner decides at little effort. O6: nothing fixed in the code. |
| V10 every unit is operated the same way. | O5 and O8. |
| V11 the whole is proven at the rehearsal. | O3, with the tension below. |

Four tensions with the objectives. Each is a decision of the owner or a stated cost, not a
silent change.

1. **O3 and V11.** O3 is met when "every `main` builds and passes its tests on each
   platform it supports". In v3 every unit does, for each change. The units together are
   proven before a deploy and every night, not for each change. The owner decided this on
   2026-12-18 ([README](README.md#decided-by-the-owner), 4).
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

## The lines that always hold

| Line of `design/3-architecture.md` | In v3 |
| --- | --- |
| An agent holds no forge credential and nothing that can move `main`. | Kept. It holds no hub credential either. |
| Only the owner channel carries the owner's words. | Kept: **owner** states them, from a face or from the operator marked as relayed. |
| Only a builder states a build result. Only a reviewer of another family states a review result. | Kept. |
| `main` moves only through the landing gate, or by the owner's own hand. | Kept. The gate is the lander. The forge gives the right to push `main` to the lander's identity and to the owner. |
| Every receipt and every verdict is about one exact commit. | Kept. |
| Nothing that decides a matter lives only on the hub. | Kept, with one gap that is stated. The current rules document is on the hub and every revision is recorded on the forge, but a change takes effect at once and is recorded just after. See owner channel 6 below. |
| A part that publishes an event knows nothing of who listens. | Kept. |

## Component by component

| Page of `design/` | Features | Kept as written | Drawn again | Carried in v3 by |
| --- | ---: | ---: | --- | --- |
| Hub | 8 | 8 | | The hub, **contracts**, **kit**, **state** |
| Bridge | 6 | 6 | | **bridge**, **deploy** (4) |
| Roles | 12 | 12 | | **roles**, **tree**, rows of **rules** |
| Seats | 8 | 8 | | **seat adaptors**, **cap**, **bridge**, rows of **rules** |
| Coordinator | 15 | 15 | | **coordinator**, **watcher** (15), rows of **rules** |
| Scheduler | 3 | 3 | | **scheduler** |
| Review | 10 | 10 | | A workflow: **coordinator**, **roles**, **builder**, **usage** |
| Builder | 13 | 11 | 2, 9 | **builder**, **cap**, **checks** |
| Forge | 12 | 11 | 3, in part | The forge, **forge adaptor**, **install**, **release** |
| Landing | 10 | 6 | 1, 2, 3; 10 in part | **lander**, **coordinator**, **roles**, **builder**, **release** |
| Owner channel | 16 | 14 | 6 in part; 11 | **owner**, **notifier**, **console**, **slack**, **cli** |
| Usage | 4 | 3 | 4, in part | **usage**, **bridge** |
| Install | 9 | 8 | 1 | **install**, **deploy**, **cli**, **rules** |
| Requirements | 7 | 6 | 3 | Every unit's recipe |
| Total | 133 | 121 | 12 | |

A kept feature that lies inside one unit, such as a warm probe (builder 13) or a continued
session (roles 7), is stated in a few words on that unit's card on page 3. v3 draws the
boundaries and not a unit's insides.

Three pages change form:

- **Review** is a page of `design/` and a workflow of v3. The coordinator applies the
  review rules, the reviewer role makes the receipt, the builder runs the pre-check and
  the probes, and usage counts the rounds.
- **Seats** is one page and four homes. The definition of a seat is a row of the rules
  document, so changing a model is one command. Running a vendor's model is a seat
  adaptor. Limits and the sandbox are **cap**. The state of a host's seats is the bridge's.
- **Install** keeps set-up and `doctor`. The upgrade of install 7 is **deploy**, which
  rolls one unit and not one host. Install 1 is drawn again, below.

The events of the hub page keep their meaning under the names of
[page 3](3-contracts.md):

| Event in `design/` | Contract in v3 |
| --- | --- |
| ready, receipt, blocked, question, run | `evt.roles.ready`, `.receipt`, `.blocked`, `.question`, `.run` |
| verdict | `evt.builder.verdict` |
| merged | `evt.lander.landed`. The lander publishes it for a merge by the owner's own hand as well, marked as the owner's. |
| failed, allowance-spent | `evt.bridge.turn` (failed, with the ending) |
| soft-limit | `evt.roles.limit` |
| usage | `evt.bridge.account` |
| escaped | `evt.roles.escaped` |
| stall | `evt.watcher.stall` |
| tick | `evt.scheduler.tick` |
| not run | `evt.builder.not_run` |

The controller's exceptions (roles 11) are kept, by another road. `design/` has the
controller subscribe to the `failed`, `soft-limit`, `allowance-spent` and `stall` events.
In v3 the coordinator reads them and sends on, as a note, each one that no rule settles.
The controller seat subscribes to nothing, and its bridge needs no right to read those
events. A bridge still reads `evt.scheduler.tick`, as its card says.

A build that was not run goes the same road (builder 8). `design/` has the controller and
the watcher pick it up. In v3 the watcher reports the wait, the coordinator asks for the
build again by rule, and it passes on what no rule covers. It is still not sent to the
author.

## The features v3 draws again

Twelve features, in seven matters.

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
unit still asks a waiting change of another unit for a new verdict on the new `main`. Only
the build work carries over: the builder states that verdict from the work it has, where
nothing that the unit's build reads has changed.

**A release (landing 10, in part).** `design/`: "A release is a landing." The version
change goes through the same gate, with every integration step run.
v3: a release publishes a commit that has already landed, once every unit's whole recipe
has passed there. The owner's tag marks it and what was published is checked, as written.
Why: a unit's version is its commit, so there is no version change to land.

**What a gate runs (builder 2 and 9; requirement 3).** `design/`: one recipe for each
repository; the changed paths choose the steps.
v3: one short recipe for each unit of hgl-ai; the changed unit chooses; a unit's
integration tier runs when that unit changes.
Why: the path lists select most steps for most changes and still miss tests (page 1;
hgl-ai#2356). Given up: choosing steps inside a unit. A repository that is one unit keeps
its one recipe and its path lists. Requirement 2 holds: an integration step covers one
area, and the paths it names are its unit's directory.

**The operator's work (owner channel 11).** `design/`: the operator "lands what the rules
have cleared through the lander's commands, deploys at the owner's word".
v3: the coordinator asks the lander and **deploy** rolls, with no person in either. The
operator reads, relays the owner's words, and asks for a landing at the owner's word,
through the same gate.
Why: the owner's priority of 2026-12-18, that the operator only interacts. Owner channel
12 to 15 hold as written.

**A spent allowance (usage 4, in part).** `design/`: "the controller moves that seat's
work to a fallback".
v3: the bridge and the coordinator move it by the account order in the rules document.
Why: it is a rule, so it needs no model turn. The owner approved cutting hgl-ai#1028,
which built the controller's turn, on 2026-12-18. The rest of usage 4 holds: the owner
sets the order, and no move breaks a review's independence.

**When a rule takes effect (owner channel 6, in part).** `design/`: "Until it is recorded
it is not a rule."
v3: a change to the rules document takes effect at each reader's next decision, and the
forge adaptor records it on the forge just after. A record that fails is tried again and
reported.
Why: a hold or a cap must change in one step, also when the forge is slow or down. Given
up: for that moment the hub holds a rule that the forge does not. The rest of owner
channel 6 holds: an owner's answer is recorded once, in the owner's words, and is not
asked again.

## What this pass changed in v3

The first draft of v3 was drawn from the code. Read against `design/`, it had left
`design/` in these places without a reason. v3 now follows `design/` in each.

| `design/` | The first draft | v3 now |
| --- | --- | --- |
| Scheduler 2, coordinator 15: the scheduler only ticks; the watcher reads the picture and publishes stalls. | Stalls were the scheduler's, from deadlines that each unit set. | **watcher** is a unit. No unit asks for a deadline. |
| Owner channel 16: no part that publishes knows of the notifier. | Any unit could ask the owner unit to send an alert. | **notifier** is a unit that reads events. No unit asks it. |
| Bridge 5 and 6: the bridge sends on what a role gives it and stamps the seat and role. | **roles** published to the hub itself. | A role speaks to the hub only through its bridge. |
| Builder 4, roles 5: no agent waits on a build; Ready follows the pass. | A turn waited for its verdict. | The builder's note starts the next turn. On a pass of the build asked for Ready, Ready is published with no model run. |
| Roles 5: the forge adaptor opens or updates the pull request. | The role asked for it, then published Ready. | The adaptor opens it when it records Ready. |
| Hub, events: a question is an event. | A request to the owner unit. | `evt.roles.question`. |
| Owner channel 12: the operator relays the owner's answers, marked. | Only the console and Slack could. | The operator's command line may, marked as relayed. |
| Hub 5 and the sixth line: the hub is transport, not record. | The rules document and a version pin lived on the hub only. | Each revision is recorded on the forge. A pin is a row of the rules document. |
| Landing 4 and 7: the review the risk needs, no blocking thread, the owner's bar. | The lander asked for a receipt for every change and named no bar. | They are the lander's prerequisites, from the root-owned landing settings. The architect's bar is a sign-off at the head, `evt.roles.signoff`, and a clean receipt there. |
| Landing 9: a pin updater and a recipe refresher act after a merge. | Not drawn. | The builder takes the landed recipe. The coordinator sends a `pin` note, and the role that takes it runs no model. |
| Review 1 and 2: the pre-checks. Builder 11: the debugger. Coordinator 8: a new rule first runs without acting. | Not drawn. | Drawn: workflow 3, the builder's card and the list of roles, the coordinator's card. |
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
| The role commits, pushes and publishes Ready (roles 5). | The agent does these itself, by commands (hgl-ai#497, open). | Kept. |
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
| Request | "A direct request stays direct." | A named contract that asks one unit for one thing. It gets a reply, and what the unit then did is an event. |
| Lander | Runs the train and publishes the gate status. The forge merges. | Moves `main`: checks the evidence and merges. |
| Train | The ordered line of approved changes, each built on those ahead. | Not used. A queue, one landing at a time. |
| Gate | The forge's checks, and one status from the lander for the rest. | The lander's check of the evidence. |
| Responder | A part that does one job when an event arrives. | Any unit that reads an event. |
| Contract, document, kit, face, rehearsal, release set | Not used. | [Page 3](3-contracts.md) and [page 5](5-build-and-change.md). |

## Method and limits

- I read each page of `design/` at `main` `c8003d3a` and marked each numbered feature kept
  or drawn again. "Kept" means the outcome holds in v3 as the feature states it. It does
  not mean v3 names the same mechanism.
- The counts are of numbered items. The Never lists and the examples were read and are not
  counted.
- The code column rests on page 1 and on the review of 2026-12-18 (hgl-ai#2356). I checked
  again that the adaptor has no service, that the projector's name is reserved with nothing
  behind it, and the three landing switches.
- Not checked: the Macs; the hosts' own settings files.
