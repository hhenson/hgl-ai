# 3. The boundary contracts

Status: proposed. Names are proposals; the shape is what is offered for review.

One card for each unit. A card says what the unit owns, what it offers, what it reads, and
what it guarantees. A unit may depend on nothing that its card does not list.

## The five kinds of contract

| Kind | Written as | What it is | Who writes it |
| --- | --- | --- | --- |
| Event | `evt.<unit>.<name>` | A fact: what happened or was decided. It names no receiver. | Only the unit named. |
| Request | `req.<unit>.<name>` | Asks one unit to do one thing. The reply says accepted or refused, with the reason, or carries the value asked for. What the unit then did is an event. | Whoever the unit's card allows. |
| Note | `note.<seat>` | A typed message for the role in a seat. | The coordinator, the owner unit, a role, the builder and the tester (the summary of a build or a test run, to the seat that asked). |
| Document | `doc.<unit>.<key>` | A current value with a revision. | Only the unit named. |
| Command | `hgl-ai <group> <verb>`, or "runs" | A program: arguments and a request file in, JSON and an exit code out. | The unit that owns the group. |

A file that one unit writes and another reads is a document kept on disk, and is listed as
one.

An event and a document are facts, and a fact has one writer (V2). A request and a note
are addressed: one unit or seat receives them, and the contract lists who may send. So
several units may send `req.builder.run`, and only the builder writes
`evt.builder.built`.

These are the kinds of `design/` with two more names. Its note "addressed to a seat or a
service" is a note when it goes to a seat and a request when it goes to a unit. Its direct
requests, a role running its seat and a role or the lander asking a builder, are a command
and a request. An event is as `design/` has it: the unit that publishes it knows nothing of
who listens.

## What holds for every contract

1. **It is a schema with examples**, under `contracts/<unit>/`. The examples are messages a
   reader must accept and messages it must refuse.
2. **It only grows** inside a major version (V5). A new part is optional. A reader ignores
   parts and kinds it does not know.
3. **Every message carries the envelope:** an id, the kind, the time, the sender, the major
   version, and what it is about (repository, issue or pull request, head). The kit stamps
   it. The sender is the hub identity that published, and the hub checks it. A role's
   message also names the seat and the role it is from, which the bridge stamps.
4. **One writer for each fact** (V2). The hub lets only the unit named publish an event or
   write a document. It accepts a request or a note only from the senders the contract
   lists ([who may ask what](#who-may-ask-what)), and the envelope says which one sent it.
   One case is stated apart. **roles** is a command and holds no hub identity, so the hub
   grants `evt.roles.*` to the bridges and to nothing else. **roles** forms and checks the
   message, and the bridge that ran the turn publishes it. The hub proves which bridge
   published. It cannot tell one role from another, so the bridge checks the role: it
   publishes a kind, or sends a request, only where the role of that seat may. The role of
   a seat is a row of the rules document.
5. **A handler may run twice.** A unit acknowledges a message after it has published the
   result, and keys its work by the message's id.

## What holds for every unit

- It builds against **contracts** and **kit** only.
- It reads its own table of the host file, `[<unit>]`, and no other. The one shared file is
  the root-owned landing settings, which the lander and the coordinator read.
- A unit that is a service answers `req.<unit>.health`: the reply carries its version and
  a list of checks. It publishes `evt.<unit>.up` when it starts, with its version and the
  boot of its host. The kit does both. A unit
  that is a command and not a service (roles, a seat adaptor, tree, cap, checks, cli)
  answers `<command> health` instead and holds no hub identity. A command typed by the
  operator runs under the operator's own hub identity. A command typed by an agent reaches
  the hub through its role and that role's bridge.
- **contracts** and **kit** are not deployed. They are files and a library that a unit is
  built with, so they have no health and no version on a host. A change to either restarts
  nothing: it reaches a host inside the next unit that is built with it and rolled.
- It writes its own `unit.toml` and no other unit's. **checks**, **deploy** and **cli**
  read it.
- Its commands take `--json` and use the same exit codes: 0 done, 1 failed, 3 a gate is
  not met, 10 the hub cannot be reached.

These are not repeated in the cards.

## Foundations

### contracts

| | |
| --- | --- |
| **Job** | States every boundary as a schema with examples. |
| **Owns** | Every schema and example. The envelope. The hub's layout: streams, buckets, identities and who may publish what. |
| **Offers** | Files: `contracts/<unit>/<name>.v<N>.schema.json` and its `examples/ok`, `examples/bad`. |
| **Reads** | Nothing. |
| **Guarantees** | Inside a major version nothing is removed or made stricter. Every contract has at least one example of each kind. An example is never changed. |
| **Never** | Holds code, a default or a rule. |

### kit

| | |
| --- | --- |
| **Job** | Connects a unit to the hub, its settings and its health check. |
| **Owns** | Nothing on the hub. |
| **Offers** | A library: connect; publish an event; send a request; consume with acknowledgement; get, put-if-revision and watch a document; read the unit's settings; serve health; one log format. For tests: a hub in memory, and a player that replays contract examples and checks what the unit publishes. |
| **Reads** | **contracts**: the envelope only. |
| **Guarantees** | Stamps the envelope. Delivers each message to a consumer at least once. Refuses a put on a stale revision. |
| **Never** | Holds a message type other than the envelope, a rule of the flow, or a unit's setting. It stays small: today `proto`, `config` and `bus` are 59,883 lines; the kit's budget is a tenth of that. |

### checks

| | |
| --- | --- |
| **Job** | Checks the repository's own rules, by tool. |
| **Owns** | Nothing. |
| **Offers** | Commands run by the builder before any compile: `change` (one change, one unit), `contracts` (inside a major version a contract only grows and has examples; a major version's files go only when no `unit.toml` names it), `units` (each `unit.toml` names contracts that exist; each platform that it names, or that the release list carries the unit on, is built by the unit's recipe or recorded there as left out; for each platform that the release list carries the unit on, the recipe builds the release's target with the release's build options, or records that as left out; each package of the release list is built by the release unit's recipe or recorded there as left out; third-party versions that lag). |
| **Reads** | The change's paths, **contracts**, every `unit.toml` and recipe, the release list (`units/release/release.toml`). |
| **Guarantees** | Runs in seconds. Each finding names the rule and the file. |
| **Never** | Builds a unit. |

## Flow services

### rules

| | |
| --- | --- |
| **Job** | Holds what the owner adjusts, and changes it in one step. |
| **Owns** | `doc.rules`, one document: caps; seats (model, account, role); capabilities; account order and stops; holds, each with a reason and, where one is set, an end; freezes; who reviews what; priorities; schedules; stall limits; which events are urgent for the owner; version pins; the controller's standing rules as text. `evt.rules.changed`. |
| **Offers** | `req.rules.set` (key, value, reason, by; the thread of an owner's ruling, where the change rests on one). The document at its current revision and at each kept one. Commands: `hgl-ai rules show`, `set`, `log`, `revert`; `hgl-ai hold set`, `clear`, `list`. |
| **Reads** | `evt.scheduler.tick` (to end a hold at its time). |
| **Guarantees** | A typed value is checked before it is written. A change takes effect at each reader's next decision: no restart, no deploy. Every revision is kept with who asked and why. The forge adaptor then records each one on the forge as a commit of the whole document as it stood at that revision, which it reads by revision. So two changes made while the forge is away become two commits. A record that fails is tried again and reported. A lost hub loses no rule that was recorded; it can lose a revision made after the last record, which is the gap page 7 states. A replaced rule is gone, not marked. `revert` is one command. A hold is removed at its end, as a new revision, so no reader works out the time. A hold with no end stays until it is cleared. Only the owner channel (console, slack, or the operator's command line) and the controller seat may ask for a change, and each key says which; deploy may set and clear its own restart hold and set its roll-back pin. A change's reason is the asker's text. It is not the owner's words: those are stated only by the **owner** unit, and a change that rests on an owner's ruling names its thread. |
| **Never** | Holds a landing or gate setting. Those stay in a root-owned file (owner, 2026-12-18, hgl-ai#2356). |

### state

| | |
| --- | --- |
| **Job** | Builds the shared picture from events. |
| **Owns** | `doc.state.task.<repo>.<n>`, `doc.state.pr.<repo>.<n>`, `doc.state.seat.<seat>`, `doc.state.host.<host>`. |
| **Offers** | The documents. Commands: `hgl-ai status`, `hgl-ai state get`. |
| **Reads** | Every event. |
| **Guarantees** | A document is a fold of events and names the last one folded. Deleted and replayed, it comes out the same. Each waiting item says what it waits for. |
| **Never** | Decides anything. Is the only record of a decision. |

### coordinator

| | |
| --- | --- |
| **Job** | Decides the next step of each task, by rule, with no model. |
| **Owns** | Notes to seats: assign, review (full, or a delta with the findings to check), signoff (to the architect seat, where the owner's bar is the architect's), sendback, landed, closed, pin, and `debug` and `write-tests` (a role's ask, sent on to a seat that can do it). `evt.coordinator.decision` (task, step, reason). The `blocked` state of a task. |
| **Offers** | Nothing to call: it acts on events. Command: `hgl-ai coordinator why TASK`. |
| **Reads** | `evt.forge.*`, `evt.roles.*`, `evt.builder.built`, `evt.builder.not_run`, `evt.tester.verdict`, `evt.tester.not_run`, `evt.lander.*`, `evt.bridge.turn`, `evt.watcher.stall`, `doc.rules`, `doc.state.*`, `doc.usage.account.*`. The landing settings (what each risk tier needs, the owner's bar), which it can read and cannot write. Asks: `req.lander.land`, `req.bridge.run`, `req.builder.again`, `req.tester.again`. |
| **Guarantees** | The same events and rules give the same decision, published with its reason. Landings are asked in Ready order, the owner's priorities first. One decision for each task, head and step. A review is asked when both the Ready and the pull request at that head have arrived. A failed turn runs again only by its decision, as a new note: nothing else retries a turn. What no rule covers goes to the controller seat as a note, once, with what could not be decided: a task, a failed turn, a passed soft limit, a spent allowance, a stall, a build or a test run that was not run, or a landed unit that fails its artifact build or its release tests. A build or a test run that was not run is tried again by rule when the watcher reports the wait as a stall: a role's build with `req.builder.again`, a role's test run with `req.tester.again`, a gate with a new `req.lander.land`. An artifact's and a rehearsal's are **deploy**'s to ask again. It goes to the controller seat only where no rule covers its reason. The controller seat subscribes to no event. When a change lands, the changes blocked on it are unblocked. When a task is over, every seat that worked it gets its `landed` or `closed` note. A role's ask for a debug or for tests (`evt.roles.asked`) is bound as a task is: to a free seat with that capability on a host that holds the build's tree, by a `debug` or a `write-tests` note that names who asked. Where no seat there can do it, the ask goes to the controller seat, as a task that no rule covers does. A new rule first runs without acting: its decisions are published, marked as not acted on, until it is switched on. |
| **Never** | Calls the forge or git. Keeps a rule in code: a model name, a repository name, a cap. |

### lander

| | |
| --- | --- |
| **Job** | Moves `main`, one change at a time, by the landing rules. |
| **Owns** | `main` of every repository. `evt.lander.status`, `evt.lander.landed`, `evt.lander.refused`. `doc.lander.queue.<repo>`. |
| **Offers** | `req.lander.land` (pull request, head). `req.lander.override` (pull request, head, the reason). Commands: `hgl-ai land check`, `hgl-ai land pending`, `hgl-ai land override`. |
| **Reads** | `evt.roles.receipt`, `evt.roles.signoff`, `evt.builder.built`, `evt.builder.not_run`, `evt.tester.verdict`, `evt.tester.not_run`, `evt.forge.pr` (the head, the risk tier, a merge by the owner's hand), `evt.forge.review` (the owner's approval, a blocking thread), `doc.owner.thread.*` (a question open on the change). The root-owned landing settings: what each risk tier needs, the platforms each unit's gate needs, the owner's bar, and who may override. Git, which gives two things on current `main` and in the head merged onto that `main`: the unit's recipe with the platforms it records as left out, and the release list. Asks: `req.builder.run` (gate). |
| **Guarantees** | By the rules, a change lands only with the review that the landing settings ask for its risk tier, a pass on each platform of its unit's gate, for this head merged onto this `main`, no blocking thread, the owner's bar for the repository met, and no question to the owner open on the change. A pass on a platform is two statements about this head merged onto this `main`: the builder's, that it built, and the tester's verdict, that the unit's release tests passed on what was built. Where a review is asked, it is a clean receipt at this head from a family other than its author's; a receipt carries over a merge of `main` that touches none of the reviewed code. The owner's bar is one of two. The architect's bar is a sign-off at this head, published for a seat whose role is architect, and a clean receipt at this head. The owner's bar is the owner's own approval at this head. A gate whose build or tests were not run shows as missing, with the builder's or the tester's reason. When `main` moves, a receipt stands, because it is about the head, and the gate is asked again for the head on the new `main`. It merges only while the head and `main` are still the two that the evidence names. It merges the reviewed head and never pushes to an author's branch. One landing at a time for each repository. A landing cut short finishes once after a restart. The gate of a unit asks for each platform that the landing settings ask for the unit and each platform that the release list carries the unit on, on current `main` or in the merge, less those left out. The list only adds platforms: it takes none away from what the settings ask. A platform is left out of a unit's gate only where three things hold. The landing settings leave it out. The unit's recipe in this head merged onto current `main` records that, with who decided, when and why. And the record is not new: current `main` has it too. A new record counts in one case only: the gate for that platform was not run because no builder of that platform exists, and the owner approved this head. The record at the head alone counts for nothing. Where one of the three fails, the gate asks for the platform and the status says so. It works this out again for each gate it asks and once more before it merges, so a change of `main` or of the settings is seen. `evt.lander.landed` names the unit and those platforms, for a landing by the rules and for an override alike. A refusal names the prerequisite that is missing or fails. The tier is the one triage set, raised to what the landing settings ask for the paths the change touches. **An override is one of the landing rules** (the owner, 2026-12-18). `req.lander.override` names one pull request at one head and gives the reason. The lander obeys it only from a sender that the root-owned landing settings name as one that may override. They name the operator, from the lander's set-up on, and like every landing setting only the owner changes that. The lander then lands that head whatever else is missing or fails. An override goes ahead of the landings that wait for evidence, and waits only for a merge that is under way. It is answered once. Either it lands, and `evt.lander.landed` is marked as an override, with who asked, the reason and each prerequisite that did not hold. Or it is refused, with the reason, as `evt.lander.refused` and in the reply to the operator: the head has moved, or git cannot merge that head onto current `main`. A refused override is spent, and the operator sends a new one. An override sets the evidence aside and nothing else. It changes no setting, so the next change is under the rules again. What landed by an override is still proven before it is installed: **deploy** rolls a version only when it has built and passed its release tests at the landed commit. A merge by the owner's own hand is not its to refuse: it records it as `evt.lander.landed`, marked as the owner's. |
| **Never** | Lands on evidence about another commit. Reads a setting from a place an agent can write. Takes an override from a seat. Does what follows a landing. |

### forge adaptor

| | |
| --- | --- |
| **Job** | Translates between the hub and the forge. |
| **Owns** | Every write through the forge API. `evt.forge.issue`, `evt.forge.pr`, `evt.forge.comment`, `evt.forge.review`. |
| **Offers** | `req.forge.write` (open an issue, comment, label), each with a key so it happens once. It is for a write that records no event. |
| **Reads** | The events it records: `evt.roles.*` (on `ready` it opens or updates the pull request; a sign-off is posted as a review at its head), `evt.coordinator.decision`, `evt.lander.*`, `evt.builder.built`, `evt.tester.verdict`, `evt.owner.answer`, `evt.rules.changed`, and `doc.rules` at the revision it names (a commit of the document as it stood then). The forge's webhooks. |
| **Guarantees** | Each event is recorded once. Forge events arrive in order for each issue and pull request, at least once. No contract of its names a forge product. When a task lands or closes, its branch and its probe branches are deleted. A label that lowers a change's risk tier is written only at the owner's word. |
| **Never** | Decides. Lets another unit hold a forge API credential. |

### scheduler

| | |
| --- | --- |
| **Job** | Says when each timed job is due, and does none of the work. |
| **Owns** | `evt.scheduler.tick` (job). |
| **Offers** | Nothing to call. Command: `hgl-ai schedule list`, `trigger`. |
| **Reads** | `doc.rules` (the schedules). |
| **Guarantees** | Every timer in the fleet is a schedule here. A tick missed while it was down fires once. |
| **Never** | Does the work a tick stands for. |

### watcher

| | |
| --- | --- |
| **Job** | Looks for what is stuck and says so. |
| **Owns** | `evt.watcher.stall` (what, since when, which limit). |
| **Offers** | Nothing to call: no unit knows of it. |
| **Reads** | `evt.scheduler.tick`, `doc.state.*`, `doc.rules` (the stall limits). |
| **Guarantees** | On each tick of its schedule, one stall for each thing that is past its limit: a pull request that waits, an idle seat beside ready work, an unread inbox, a disk that is filling, a schedule that did not run, a restart hold that was not cleared, a host that was stopped for a reboot and not rebooted, a seat that waits on a build or a test run that was not run. So the scheduler is watched too. |
| **Never** | Acts on a stall. Keeps a limit in its code. |

### usage

| | |
| --- | --- |
| **Job** | Counts what each account has left and what work costs. |
| **Owns** | `doc.usage.account.<id>` (left, reset time, forecast). `doc.usage.cost.<repo>.<pr>`. `doc.usage.seat.<seat>` (a seat's record). `evt.usage.spent`. |
| **Offers** | The documents. Command: `hgl-ai usage`. |
| **Reads** | `evt.roles.run` (a run's usage), `evt.bridge.account` (what a login has left), `evt.roles.receipt` (rounds of review), `evt.roles.escaped`, `evt.bridge.turn` (failures, a spent allowance), `evt.lander.landed`. |
| **Guarantees** | Every figure is counted from events. |
| **Never** | Stops a turn. The bridge and the coordinator read its documents and apply the rules. |

## Owner channel

### owner

| | |
| --- | --- |
| **Job** | Holds the owner's words: questions, answers and threads. |
| **Owns** | `doc.owner.thread.<id>`. `evt.owner.answer`, `evt.owner.said`. The notes that carry the owner's words to a seat. |
| **Offers** | `req.owner.answer` (from a face, or from the operator's command line, marked as relayed). Command: `hgl-ai thread`. |
| **Reads** | `evt.roles.question`. `doc.rules` (which seat a conversation goes to). |
| **Guarantees** | Only this unit states the owner's words, and only when they came through a face that proved who the owner is, or through the operator, marked as relayed by the operator. A question becomes one thread, with its options and its suggestion. An answer is recorded once, on its thread. |
| **Never** | Decides for the owner. |

### notifier

| | |
| --- | --- |
| **Job** | Tells the owner what happened. |
| **Owns** | `doc.notifier.item.<id>` (what was sent, and whether it arrived). `doc.notifier.report` (the latest status report). The delivery by push and email. |
| **Offers** | Nothing to call: no unit that publishes knows of it. |
| **Reads** | `evt.roles.question`, `evt.watcher.stall`, `evt.lander.landed`, `evt.deploy.rolled_back`, `evt.scheduler.tick` (digest, report), `doc.state.*`, `doc.rules` (which events are urgent). |
| **Guarantees** | An urgent item reaches the owner at once, or shows as not delivered and is tried again. A stall is pushed when it is still there on a later tick. The rest arrive in the digest. |
| **Never** | Decides. Sends because a publisher asked it to. |

### console and slack

Two units, one card: each is a face of the owner channel.

| | |
| --- | --- |
| **Job** | Shows the fleet to the owner and takes the owner's input: on the web, in Slack. |
| **Owns** | Nothing. |
| **Offers** | Pages and messages to a person. |
| **Reads** | Documents only: `doc.state.*`, `doc.rules`, `doc.usage.*`, `doc.builder.build.*`, `doc.tester.run.*`, `doc.owner.thread.*`, `doc.notifier.*`, `doc.lander.queue.*`, `doc.deploy.*`. Asks: `req.owner.answer`, `req.rules.set`, `req.lander.land`, `req.deploy.roll`. |
| **Guarantees** | Shows what the documents say and nothing else. Every owner action is one of the requests above, so it does what the command line does. |
| **Never** | Holds state of its own. |

## Work hosts

### bridge

| | |
| --- | --- |
| **Job** | Delivers each note to its seat by starting a turn. Starts, stops and hands over seats. |
| **Owns** | `evt.bridge.seat` (idle, busy, waiting, held, stopped, limited, off; held names the hold and the revision of the rules document it acts on). `evt.bridge.drain` (the host, the restart hold, the boot; stopped, or not stopped because the hold was cleared first). `evt.bridge.turn` (started, ended, failed, with the note and the ending). `evt.bridge.account` (what each login on the host has left). |
| **Offers** | Takes `note.<seat>` for its seats, the builder's `build` note and the tester's `test` note among them. `req.bridge.run` (end a run or a wait, or let a run go on to a new soft limit). Command: `hgl-ai bridge status`. |
| **Reads** | `doc.rules` (seats and their roles, holds, account order, the controller's text rules), `doc.usage.account.*`, `evt.scheduler.tick`. For a role that asks, a document: `doc.state.*`, `doc.rules`, `doc.owner.thread.*`, `doc.builder.build.*`, `doc.tester.run.*`. Runs: `roles turn`; a seat adaptor's `usage`. |
| **Guarantees** | A note goes to one turn, or stays. It is acknowledged when the turn's end, clean or failed, is published. A turn that dies is reported with its ending. A bridge that starts and finds a note whose turn it had started and not ended reports that turn as failed (restart) and does not start it again: the coordinator decides. Under a hold, a seat is reported held when its turn has ended. While the rules document carries a hold on a seat the bridge starts no turn for it, also after the bridge or the host has restarted. A host has one bridge, which starts every turn there. It reads the revisions of the rules document in order, so it sees every restart hold on its host, and it answers each with one `evt.bridge.drain`. Stopped: every seat of the host was held under the hold. From that step it starts no turn on that host for the rest of that boot, whatever the rules document says later and also if the bridge itself restarts, and it reports its seats stopped. Not stopped: it read the clear of the hold first, and it goes on as before. One unit both answers and starts turns, so no clear of the hold can fall between a stopped answer and a turn. While a seat waits on a build or a test run that it asked for, the bridge starts no other turn in that task's tree: a note for that task stays until the note of the build or the run has come. The wait also ends with the task's own `landed` or `closed` note, and when `req.bridge.run` ends it. A hand-over to a new version loses no note and no running turn. The turn request it gives **roles** carries the note, the seat and its role, and for the controller role the controller's text rules at the current revision. It publishes what a role hands it and nothing else, under its own hub identity, stamped with the seat and the role, which the model cannot set. It checks the role, since the hub cannot: it refuses a kind or a request that the role of that seat may not send. A receipt is a reviewer's, a sign-off is the architect's, and `req.rules.set`, `req.bridge.run`, `req.builder.again` and `req.tester.again` are the controller's only. It sends `req.lander.override` for no role. |
| **Never** | Reads a note's body. Decides who does what. Holds role logic: no branches, no prompts, no forge work. |

### roles

| | |
| --- | --- |
| **Job** | Runs one turn: prepares the task, runs the seat, checks and files the result. |
| **Owns** | `evt.roles.ready`, `evt.roles.receipt`, `evt.roles.blocked`, `evt.roles.done`, `evt.roles.signoff` (the architect's, at one head), `evt.roles.run`, `evt.roles.question`, `evt.roles.limit` (a run passed its soft limit), `evt.roles.escaped` (triage traced a defect to a landed change), `evt.roles.asked` (a role asks for a debug of one build or test run, or for tests of one build; it names no seat). The note kinds and their bodies. The skills the agents read: the `hgl-ai` command, and how to build, how to test and how to debug. |
| **Offers** | Command: `roles turn` (turn request in; checked messages and a turn result out). The agents' commands: `hgl-ai note send`, `hgl-ai ask`. An agent asks for a debug or for tests with `hgl-ai note send --kind debug` or `--kind write-tests`, which names the build and no seat. A command of another unit that an agent types, such as `hgl-ai build run` or `hgl-ai test run`, reaches the hub through the role and its bridge. |
| **Reads** | The turn request: the note, the seat and its role, and for the controller role the controller's text rules. Runs: **tree**, **cap**, a **seat adaptor**. Through its bridge: `req.builder.run`, `req.builder.log`, `req.tester.run`, `req.tester.log`, `req.forge.write`; for the controller role also `req.rules.set`, `req.bridge.run`, `req.builder.again` and `req.tester.again`; and, for an agent's commands such as `hgl-ai status` and `hgl-ai thread list`, the documents `doc.state.*`, `doc.rules`, `doc.owner.thread.*`, `doc.builder.build.*` and `doc.tester.run.*`. Git push to the forge. |
| **Guarantees** | What a tool can set, the tool sets: sender, task, head. Only a checked message goes to the bridge. No agent runs a compiler or a test in its turn: a build goes through the builder and a test through the tester. By default the builder is the one on the seat's own host, and an agent that wants another platform or host says so. The tester places the tests: on that host, or on one that has what they ask for. Ready is published only when the tree is clean, the head is pushed and the tester's `test` note says that the release tests passed on a `ready` build at that head. Only the role asks for a `ready` build, when the agent says the work is done. A build that an agent asks for is `iterate` or custom, and a test run that it asks for is custom: the summary goes to the model, and a pass publishes nothing. No turn waits on a build or a test run: the builder's or the tester's note starts the next turn. A debugger and a test writer work in a copy of the built tree, which **tree** makes. Each may change code there, and has it built and tested as any role does. Only a debugger runs a built program itself, under the platform's debugger and **cap**. Neither pushes to the task's branch. Each sends a `report` note to the seat that asked: a debugger the cause and the change it proposes, a test writer its tests, on a probe branch, and what they showed. A receipt names one head. The agent holds no forge credential and no hub credential. |
| **Never** | Merges. Builds or tests code itself. Speaks to the hub. |

### seat adaptors

One unit for each vendor, one card.

| | |
| --- | --- |
| **Job** | Runs one vendor's model once, behind one interface. |
| **Owns** | Nothing on the hub. |
| **Offers** | Commands: `run` (a prompt in a worktree, in a new or a continued session; lines out: started, usage, limit, and the result with its session) and `usage` (what the account has left). |
| **Reads** | The vendor's CLI. |
| **Guarantees** | Every vendor gives the same shapes. A spent allowance, a refusal and a crash are told apart. |
| **Never** | Touches the hub or the forge. |

### tree

| | |
| --- | --- |
| **Job** | Keeps the one tree of each task on a host: where it is worked and where it is built. |
| **Owns** | A host's task trees, with the build output in them. |
| **Offers** | Commands: `hgl-ai tree make`, `copy`, `list`, `remove`, `set-branch`. |
| **Reads** | Git. |
| **Guarantees** | A tree belongs to a task, not to a seat and not to the builder. A task has one tree on a host. Where a seat on that host has the task, it is the checkout that the role works in, and the builds that the role asks for run in it as it stands. So the code is checked out once and is built where it is worked. On a host where no seat has the task, it is the checkout that the builder builds in. Every tree of a repository on a host shares one store of git objects. A tree keeps its build output from one build to the next, so the compiler builds again only what changed. A copy is a second tree of a task on a host, made for one named purpose that must not disturb the first: a review at one exact commit, a debug, a test that changes code, or the builds of commits that a role's tree does not stand at, such as a gate's merge. A copy is made at a commit, from the git objects that it shares, so a turn that is working in the tree does not touch it. A copy that is to be built starts from the build output that the last finished build left in the tree, never from a build that is running, and where the file system can share files it costs only what it changes. What is done in a copy reaches neither the task's tree nor its build output. The builder keeps one copy for a task's gates on a host. So a change is built in at most two trees there, and in the second only on the host where it is worked, and only when the work of the `ready` build cannot answer the gate. A debug and a test that changes code add a copy each, for as long as they last. A tree has one user at a time. A role's tree is used by its turns and by the builds that the role asked for, and the bridge keeps those apart. The builder's tree and each copy have one user. The one that made a copy has it removed when its purpose ends, and that removes the copy only. Removing a task's tree removes every copy of it on that host as well. A role has its tree removed in the turn that a `landed` or `closed` note starts, and the builder the trees that it made, when the task is over. A tree is removed only after its task landed or closed, and never with commits that are not on the forge. For a build of `main` itself, an artifact or a release, **tree** keeps one tree of each repository on a build host, with its build output. |
| **Never** | Decides when a task is over. Builds. |

### cap

| | |
| --- | --- |
| **Job** | Runs a command under memory and time limits and a sandbox. |
| **Owns** | Nothing. |
| **Offers** | Command: `hgl-ai cap SIZE --time DUR -- CMD`. One line when a soft limit is passed. One result line that names the limit hit and the peak. |
| **Reads** | The operating system's limits and sandbox. |
| **Guarantees** | A soft limit warns and the run goes on. The whole process tree stops at the hard limit. A role, the builder and the tester each run under it, with limits of their own. |
| **Never** | Raises a limit by itself. |

### builder

| | |
| --- | --- |
| **Job** | Builds one tree and says whether it built. When the code builds, its job is over. |
| **Owns** | `evt.builder.built` (a build's result: built or failed). `evt.builder.not_run` (the build, its reason). Notes to seats: `build` (the summary of a build that the seat asked for). `doc.builder.build.<id>`. Logs. Artifacts: what each build that passed made, kept by build. |
| **Offers** | `req.builder.run` (a commit, or for a role its task's tree as it stands; purpose: iterate, ready, gate, custom, release, artifact; a platform or a host, where the asker wants one; what is to be tested once it has built), `req.builder.again` (a build that was not run), `req.builder.log` (a byte range; the reply carries the bytes). Commands: `hgl-ai build run`, `again`, `status`, `log`, `list`, `speed`. The build recipe file, `units/<unit>/recipe.toml`. A build's artifacts, to fetch by build. |
| **Reads** | Git fetch from the forge. `evt.lander.landed` (to build a landed unit's artifact and to take the landed recipe). `evt.coordinator.decision` (a task is over: to give up the trees it made for it, and its artifacts). Runs: **checks**, **tree**, **cap**. |
| **Guarantees** | It compiles and packs, and it runs no test. The steps of the build recipe are **checks**, format, lint, compile and pack, and "it built" means that all of them passed. It builds the unit, its test programs and its packages. The artifacts carry all that a test needs: the unit, its test programs, its release test recipe and its test scripts. Every build that a role wants goes through a builder (builder 1). It runs on the builder of the role's own host, in the task's tree, unless the role names another platform or host. A build for a gate, a release or an artifact is of a commit, on a builder of each platform asked: the lander asks for a gate, the release unit for a release, and `evt.lander.landed` names the platforms for an artifact. A gate goes first to a builder that holds the task's tree. The builder makes no checkout of its own: **tree** keeps every tree, with its build output. A role's build runs in the role's tree as it stands. A gate's build runs in the task's tree on a host where no seat has the task. On the host where the task is worked it runs in the one copy kept for the task's gates, and only where the work of the `ready` build cannot be used. An artifact or a release is built in the repository's tree of `main`. So a build compiles only what changed since the last build there. Every step runs under a cap. Every build that runs ends in `evt.builder.built`, which says built or failed and names what was built, the recipe, the platform and the build. For a gate, a release or an artifact that is one commit and the `main` it was merged onto. For a `ready` build it is the pushed head as the task's tree stands at it, with no merge: it counts for Ready and for no gate. For an `iterate` or a custom build it is a tree as it stood, and it counts for no change. The work of a build is used again only when everything the unit's build reads is the same: the unit's merged tree, the contracts it names, the kit commit, the recipe, the platform, the toolchain and the steps that were skipped. For the release unit it is also the artifact of each unit that it packs, by version. The release unit packs each unit at the version that the tree asked about holds, and the result names those versions. A result from such work is still stated for the commit and the `main` that were asked about. The compile cache for third-party packages is shared by the trees of a builder. It is keyed by a fingerprint of all that changes its output: package, version, features, target, profile and compiler. A custom build compiles and packs a role's own tests against the artifacts of the build they are for, and does not build the unit again. `evt.builder.built` passes on what is to be tested once the code has built: the unit's release test recipe after a `ready`, a gate, a release or an artifact build, the tests the role named after any other, and nothing where the role named none. Every build that a role asked for, and that runs, ends in a note to that seat: the builder's `build` note with the summary where the build failed or nothing is to be tested, and otherwise the tester's `test` note. A build that cannot run is the one exception (builder 8): it ends in `evt.builder.not_run` with the reason, with no result and no note, so nothing goes to the author. A seat that asked for it keeps waiting. Asked again (`req.builder.again`), the build runs for the same commit or tree, the same purpose and the same asker as the first, and ends as any build does. No build ends in silence. A step that a recipe records as left out, a package's or a release target's, is skipped only where the recipe on the `main` of that build has the record too. The summary is a few lines. Build output lives in a tree and goes with it. Artifacts are packed out of the tree and kept by the builder. When a change lands, the builder first keeps the landed unit's artifact by version, from the gate's work where the tree is the same, for as long as **deploy** may install it or roll back to it. When the task is over it then has **tree** remove the trees that it made for the task, and drops the task's other artifacts. A debug of a failed build works in a copy of the tree that the build ran in, put at the commit that failed. |
| **Never** | Runs a test. Decides a landing. Is run by a model. |

### tester

| | |
| --- | --- |
| **Job** | Tests what was built, on its artifacts, and states the result. |
| **Owns** | `evt.tester.verdict` (release tests of one build, or the rehearsal of one release set: passed or failed). `evt.tester.not_run` (the run, its reason). Notes to seats: `test` (the summary of a test run that the seat asked for, or that followed a build it asked for). `doc.tester.run.<id>`. Logs. |
| **Offers** | `req.tester.run` (what to test: a build, or for a rehearsal a release set at named versions; what to run: named tests of the build's release test recipe, or the rehearsal; how many times), `req.tester.again` (a run that was not run), `req.tester.log` (a byte range; the reply carries the bytes). Commands: `hgl-ai test run`, `again`, `status`, `log`, `list`. The release test recipe file, `units/<unit>/tests.toml`. |
| **Reads** | `evt.builder.built` (a build that passed and says what is to be tested). The builder's artifacts, fetched by build. Runs: **cap**. |
| **Guarantees** | It runs what a build made and compiles nothing. Its input is a build's artifacts, which carry the tests. It does not need the source that the build was made from. Testing is of two kinds. **Release testing** follows a required recipe, whole: the unit's `tests.toml` after a `ready`, a gate, a release or an artifact build that passed, and the rehearsal's recipe, which **deploy** keeps, for a release set. It ends in a verdict. **Custom testing** is what a role asks for while it works: tests of its own that a custom build packed, which are scripts or programs compiled against the unit's artifacts, or named tests of the release recipe, each run as many times as asked. It ends in a summary for that seat only. It gives no verdict and counts for no change. A verdict names what it tested and the test recipe. For a unit that is the build and, through it, the commit, the `main` where the build has one, the build recipe and the platform. For a rehearsal it is the release set: each unit at its version. Release tests of a `ready` build count for Ready and for no gate, as that build does. The same artifacts under the same test recipe are tested once: asked about again, the tester states the verdict from the work it has. Tests run on the platform that the artifacts were built for. The tester's instances are one unit: one of them takes each build to test, one that runs that platform and has what the test recipe asks for. Where none can, the tester says so, as a run that was not run. Its resources are its own. Its hosts, its caps and what a test step may use, such as a real hub, are the tester's settings and the test recipe's, not the builder's, and a test host need not be a build host. Every step runs under a cap. Every run that a role asked for, or that follows a build a role asked for, and that runs, ends in a `test` note to that seat with the summary. A run that cannot run ends in `evt.tester.not_run` with the reason, with no verdict and no note. Asked again (`req.tester.again`), it runs for the same build, the same tests and the same asker. No run ends in silence. The summary is a few lines: pass or fail for each step, and the failing tests. A failed run's artifacts and log are kept while a debug of it is asked. |
| **Never** | Compiles or changes code. Decides a landing. Is run by a model. |

## Fleet operations

### deploy

| | |
| --- | --- |
| **Job** | Decides and applies which version of each unit runs on each host. |
| **Owns** | `doc.deploy.set` (the release set). `doc.deploy.host.<host>` (what is installed). `evt.deploy.rolled`, `evt.deploy.rolled_back`. The rehearsal's recipe, `units/deploy/rehearsal.toml`. |
| **Offers** | `req.deploy.roll`. Commands: `hgl-ai deploy status`, `rollback`; `hgl-ai restart HOST`. |
| **Reads** | `evt.lander.landed`, `evt.builder.built` (artifact), `evt.tester.verdict` (artifact, rehearsal), `evt.builder.not_run` (an artifact build it waits for), `evt.tester.not_run` (an artifact's tests or a rehearsal that it waits for), `evt.<unit>.up` (a service's version and the boot of its host), each unit's `unit.toml` (its platforms; what it provides and consumes), `doc.rules` (version pins; whether its restart hold is still there), `evt.scheduler.tick` (the nightly rehearsal; asking again for a build or a rehearsal that was not run), `evt.bridge.drain` (whether a host is stopped under its restart hold). Asks: `req.tester.run` (rehearsal), `req.builder.again`, `req.tester.again`, `req.rules.set` (to set and clear a restart hold; the pin a roll-back leaves), `req.<unit>.health`. |
| **Guarantees** | A version is installed on a host only when it landed, it built and passed its release tests at the landed commit on that host's platform, and the rehearsal passed. For a change that landed by the rules that proof is the gate's work, stated again for the landed commit. For one that landed by an override it is the first proof. A version that fails it is not rolled, `hgl-ai deploy status` says why, and the coordinator passes the failure to the controller seat. The rehearsal is the tester's: it runs the release set together, from the artifacts that the builder keeps. One unit at a time, and only it restarts. A rehearsal, an artifact build or an artifact's tests that it waits for and that were not run are asked again at its next tick, and the roll waits. A restart hold has no end, so it cannot lapse under a reboot. A host is rebooted only when its bridge has answered this restart hold with stopped (`evt.bridge.drain`). From that answer the bridge starts no turn in that boot, so a hold that is cleared after it cannot put a turn under the reboot: the reboot goes on. Where the bridge answers not stopped, because the hold was cleared first, deploy does not reboot and says why. Deploy decides on the bridge's answer alone, never on its own reading of the hold. The answer names the boot it was given in and protects that boot only. So deploy's agent on the host reboots only while that boot is still the host's own. Where the host is already in a later boot, by a hand or by a crash, the restart has happened: deploy does not reboot again, and goes on to wait for each service's `up` in the boot the host is in. A host with no bridge has no turn to wait for and is rebooted at once. The hold stays through the reboot. Deploy clears it when every service of the host has published `up` in a boot later than the one that the answer names, or with no bridge the one that its agent rebooted: an `up` from before the reboot does not count, and a command publishes none. No version is rolled that stops providing a contract which an installed version of another unit, or one kept for roll-back, still consumes. The version before is kept and put back when health fails, and the unit is then pinned there, with the reason. A pin is a row of the rules document, so setting or lifting one is one command. |
| **Never** | Changes a rule other than its own restart hold and roll-back pin. |

### install

| | |
| --- | --- |
| **Job** | Sets a host up once, and runs `doctor`. |
| **Owns** | A host's accounts, service definitions and credentials. The hub's identities and streams, applied from **contracts**. The forge's configuration. |
| **Offers** | Commands: `hgl-ai install`, `hgl-ai doctor`. Root steps as one script to review and run. |
| **Reads** | Every unit's health. |
| **Guarantees** | Running it twice changes nothing. `doctor` knows nothing of a unit's insides: it sums up the health each unit reports. The forge and the hub are backed up off their host, and a restore is practised. |
| **Never** | Takes part in the routine flow. |

### release

| | |
| --- | --- |
| **Job** | Keeps the public face on GitHub: a release goes out, and what the public opens there comes in. |
| **Owns** | The public face. The release list, `units/release/release.toml`: the platforms it publishes for, with the target and the build options of each, the units it carries on each, and its own packages, each with the platform it is made on. `evt.release.published`. |
| **Offers** | Command: `hgl-ai release`. |
| **Reads** | `evt.lander.landed`, the builder's artifacts, `evt.builder.built` and `evt.tester.verdict` (its own release build and the tests of it), `evt.builder.not_run` and `evt.tester.not_run` (the same). Asks: `req.builder.run` (release: every unit at the commit to release, with every unit's release tests to follow, whole), `req.forge.write` (an issue for what the public opened on GitHub). |
| **Guarantees** | Publishes only a commit that `main` holds and at which every integration step of every unit passed. It publishes what its list names and nothing else. A release build, or a test run of one, that was not run stops that release, and `hgl-ai release` says why. What it published is checked against what was built. What the public opens on GitHub reaches triage as an issue. |
| **Never** | Publishes without the owner's tag. |

### cli

| | |
| --- | --- |
| **Job** | Is the one command, `hgl-ai`. |
| **Owns** | The name, the shared flags and the exit codes. |
| **Offers** | `hgl-ai <group> ...` runs the unit that owns the group. `hgl-ai help` lists every group installed. |
| **Reads** | The `commands` line of each installed `unit.toml`. |
| **Guarantees** | A group belongs to one unit. A command means the same on every host. |
| **Never** | Holds logic. |

## The established tools

| Tool | Its own contract | What is ours |
| --- | --- | --- |
| Hub: NATS JetStream | Subjects, streams, key-value buckets, identities with publish and subscribe rights. | The layout, in **contracts**. Applied by **install**. |
| Forge: Forgejo | Git, the API, webhooks, branch protection, the package registry. | Its configuration, in **install**. Only the **forge adaptor** uses the API. Only the **lander**'s identity and the owner may push `main`. |
| Vendor CLIs | Each vendor's own. | One **seat adaptor** each. |
| systemd, launchd | Service definitions. | Written by **install**, one for each unit. |

## Who may ask what

| Request | Allowed senders |
| --- | --- |
| `req.<unit>.health` | deploy, the operator's command line |
| `req.rules.set` | console, slack, the operator's command line; a bridge for its controller role; deploy for its restart hold and its roll-back pin only |
| `req.lander.land` | coordinator; console, slack and the operator's command line at the owner's word. Every one goes through the same gate |
| `req.lander.override` | the operator's command line, and no other. The lander obeys it only from a sender that the root-owned landing settings name |
| `req.builder.run` | a bridge for its roles, lander, release, the operator's command line |
| `req.builder.again` | coordinator, by rule; deploy, for a build it waits for; a bridge for its controller role; the operator's command line |
| `req.builder.log` | a bridge for its roles, the operator's command line |
| `req.tester.run` | a bridge for its roles; deploy, for a rehearsal; the operator's command line |
| `req.tester.again` | coordinator, by rule; deploy, for a run it waits for; a bridge for its controller role; the operator's command line |
| `req.tester.log` | a bridge for its roles, the operator's command line |
| `req.forge.write` | a bridge for its roles, release |
| `req.bridge.run` | coordinator, by rule; a bridge for its controller role; the operator's command line |
| `req.owner.answer` | console, slack; the operator's command line, marked as relayed |
| `req.deploy.roll` | deploy itself, console, slack, the operator's command line |
