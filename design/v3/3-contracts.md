# 3. The boundary contracts

Status: proposed. Names are proposals; the shape is what is offered for review.

One card for each unit. A card says what the unit owns, what it offers, what it reads, and
what it guarantees. A unit may depend on nothing that its card does not list.

## The five kinds of contract

| Kind | Written as | What it is | Who writes it |
| --- | --- | --- | --- |
| Event | `evt.<unit>.<name>` | A fact: what happened or was decided. It names no receiver. | Only the unit named. |
| Request | `req.<unit>.<name>` | Asks one unit to do one thing. The reply says accepted or refused, with the reason, or carries the value asked for. What the unit then did is an event. | Whoever the unit's card allows. |
| Note | `note.<seat>` | A typed message for the role in a seat. | The coordinator, the owner unit, a role, the builder (a build's summary, to the seat that asked). |
| Document | `doc.<unit>.<key>` | A current value with a revision. | Only the unit named. |
| Command | `hgl-ai <group> <verb>`, or "runs" | A program: arguments and a request file in, JSON and an exit code out. | The unit that owns the group. |

A file that one unit writes and another reads is a document kept on disk, and is listed as
one.

An event and a document are facts, and a fact has one writer (V2). A request and a note
are addressed: one unit or seat receives them, and the contract lists who may send. So
several units may send `req.builder.run`, and only the builder writes
`evt.builder.verdict`.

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
| **Offers** | Commands run by the builder before any compile: `change` (one change, one unit), `contracts` (inside a major version a contract only grows and has examples; a major version's files go only when no `unit.toml` names it), `units` (each `unit.toml` names contracts that exist; each platform that it names, or that the release list carries the unit on, is built by the unit's recipe or recorded there as left out; each package of the release list is built by the release unit's recipe or recorded there as left out; third-party versions that lag). |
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
| **Owns** | Notes to seats: assign, review (full, or a delta with the findings to check), signoff (to the architect seat, where the owner's bar is the architect's), sendback, landed, closed, pin. `evt.coordinator.decision` (task, step, reason). The `blocked` state of a task. |
| **Offers** | Nothing to call: it acts on events. Command: `hgl-ai coordinator why TASK`. |
| **Reads** | `evt.forge.*`, `evt.roles.*`, `evt.builder.verdict`, `evt.builder.not_run`, `evt.lander.*`, `evt.bridge.turn`, `evt.watcher.stall`, `doc.rules`, `doc.state.*`, `doc.usage.account.*`. The landing settings (what each risk tier needs, the owner's bar), which it can read and cannot write. Asks: `req.lander.land`, `req.bridge.run`, `req.builder.again`. |
| **Guarantees** | The same events and rules give the same decision, published with its reason. Landings are asked in Ready order, the owner's priorities first. One decision for each task, head and step. A review is asked when both the Ready and the pull request at that head have arrived. A failed turn runs again only by its decision, as a new note: nothing else retries a turn. What no rule covers goes to the controller seat as a note, once, with what could not be decided: a task, a failed turn, a passed soft limit, a spent allowance, a stall, or a build that was not run. A build that was not run is tried again by rule when the watcher reports the wait as a stall: a role's build with `req.builder.again`, a gate with a new `req.lander.land`. It goes to the controller seat only where no rule covers its reason. The controller seat subscribes to no event. When a change lands, the changes blocked on it are unblocked. A new rule first runs without acting: its decisions are published, marked as not acted on, until it is switched on. |
| **Never** | Calls the forge or git. Keeps a rule in code: a model name, a repository name, a cap. |

### lander

| | |
| --- | --- |
| **Job** | Moves `main`, one proven change at a time. |
| **Owns** | `main` of every repository. `evt.lander.status`, `evt.lander.landed`, `evt.lander.refused`. `doc.lander.queue.<repo>`. |
| **Offers** | `req.lander.land` (pull request, head). Commands: `hgl-ai land check`, `hgl-ai land pending`. |
| **Reads** | `evt.roles.receipt`, `evt.roles.signoff`, `evt.builder.verdict`, `evt.builder.not_run`, `evt.forge.pr` (the head, the risk tier, a merge by the owner's hand), `evt.forge.review` (the owner's approval, a blocking thread), `doc.owner.thread.*` (a question open on the change). The root-owned landing settings: what each risk tier needs, the platforms each unit's gate needs, and the owner's bar. Git, which gives two things on current `main` and in the head merged onto that `main`: the unit's recipe with the platforms it records as left out, and the release list. Asks: `req.builder.run` (gate). |
| **Guarantees** | A change lands only with the review that the landing settings ask for its risk tier, a pass on each platform of its unit's gate, for this head merged onto this `main`, no blocking thread, the owner's bar for the repository met, and no question to the owner open on the change. Where a review is asked, it is a clean receipt at this head from a family other than its author's; a receipt carries over a merge of `main` that touches none of the reviewed code. The owner's bar is one of two. The architect's bar is a sign-off at this head, published for a seat whose role is architect, and a clean receipt at this head. The owner's bar is the owner's own approval at this head. A gate that was not run shows as missing, with the builder's reason. When `main` moves, a receipt stands, because it is about the head, and the gate is asked again for the head on the new `main`. It merges only while the head and `main` are still the two that the evidence names. It merges the reviewed head and never pushes to an author's branch. One landing at a time for each repository. A landing cut short finishes once after a restart. The gate of a unit asks for each platform that the landing settings ask for the unit and each platform that the release list carries the unit on, on current `main` or in the merge, less those left out. The list only adds platforms: it takes none away from what the settings ask. A platform is left out of a unit's gate only where three things hold. The landing settings leave it out. The unit's recipe in this head merged onto current `main` records that, with who decided, when and why. And the record is not new: current `main` has it too. A new record counts in one case only: the gate for that platform was not run because no builder of that platform exists, and the owner approved this head. The record at the head alone counts for nothing. Where one of the three fails, the gate asks for the platform and the status says so. It works this out again for each gate it asks and once more before it merges, so a change of `main` or of the settings is seen. A refusal names the prerequisite that is missing or fails. The tier is the one triage set, raised to what the landing settings ask for the paths the change touches. A merge by the owner's own hand is not its to refuse: it records it as `evt.lander.landed`, marked as the owner's. |
| **Never** | Lands on evidence about another commit. Reads a setting from a place an agent can write. Does what follows a landing. |

### forge adaptor

| | |
| --- | --- |
| **Job** | Translates between the hub and the forge. |
| **Owns** | Every write through the forge API. `evt.forge.issue`, `evt.forge.pr`, `evt.forge.comment`, `evt.forge.review`. |
| **Offers** | `req.forge.write` (open an issue, comment, label), each with a key so it happens once. It is for a write that records no event. |
| **Reads** | The events it records: `evt.roles.*` (on `ready` it opens or updates the pull request; a sign-off is posted as a review at its head), `evt.coordinator.decision`, `evt.lander.*`, `evt.builder.verdict`, `evt.owner.answer`, `evt.rules.changed`, and `doc.rules` at the revision it names (a commit of the document as it stood then). The forge's webhooks. |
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
| **Guarantees** | On each tick of its schedule, one stall for each thing that is past its limit: a pull request that waits, an idle seat beside ready work, an unread inbox, a disk that is filling, a schedule that did not run, a restart hold that was not cleared, a host that was stopped for a reboot and not rebooted, a seat that waits on a build that was not run. So the scheduler is watched too. |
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
| **Reads** | Documents only: `doc.state.*`, `doc.rules`, `doc.usage.*`, `doc.builder.build.*`, `doc.owner.thread.*`, `doc.notifier.*`, `doc.lander.queue.*`, `doc.deploy.*`. Asks: `req.owner.answer`, `req.rules.set`, `req.lander.land`, `req.deploy.roll`. |
| **Guarantees** | Shows what the documents say and nothing else. Every owner action is one of the requests above, so it does what the command line does. |
| **Never** | Holds state of its own. |

## Work hosts

### bridge

| | |
| --- | --- |
| **Job** | Delivers each note to its seat by starting a turn. Starts, stops and hands over seats. |
| **Owns** | `evt.bridge.seat` (idle, busy, waiting, held, stopped, limited, off; held names the hold and the revision of the rules document it acts on). `evt.bridge.drain` (the host, the restart hold, the boot; stopped, or not stopped because the hold was cleared first). `evt.bridge.turn` (started, ended, failed, with the note and the ending). `evt.bridge.account` (what each login on the host has left). |
| **Offers** | Takes `note.<seat>` for its seats, the builder's `build` note among them. `req.bridge.run` (end a run, or let it go on to a new soft limit). Command: `hgl-ai bridge status`. |
| **Reads** | `doc.rules` (seats and their roles, holds, account order, the controller's text rules), `doc.usage.account.*`, `evt.scheduler.tick`. For a role that asks, a document: `doc.state.*`, `doc.rules`, `doc.owner.thread.*`, `doc.builder.build.*`. Runs: `roles turn`; a seat adaptor's `usage`. |
| **Guarantees** | A note goes to one turn, or stays. It is acknowledged when the turn's end, clean or failed, is published. A turn that dies is reported with its ending. A bridge that starts and finds a note whose turn it had started and not ended reports that turn as failed (restart) and does not start it again: the coordinator decides. Under a hold, a seat is reported held when its turn has ended. While the rules document carries a hold on a seat the bridge starts no turn for it, also after the bridge or the host has restarted. A host has one bridge, which starts every turn there. It reads the revisions of the rules document in order, so it sees every restart hold on its host, and it answers each with one `evt.bridge.drain`. Stopped: every seat of the host was held under the hold. From that step it starts no turn on that host for the rest of that boot, whatever the rules document says later and also if the bridge itself restarts, and it reports its seats stopped. Not stopped: it read the clear of the hold first, and it goes on as before. One unit both answers and starts turns, so no clear of the hold can fall between a stopped answer and a turn. A hand-over to a new version loses no note and no running turn. The turn request it gives **roles** carries the note, the seat and its role, and for the controller role the controller's text rules at the current revision. It publishes what a role hands it and nothing else, under its own hub identity, stamped with the seat and the role, which the model cannot set. It checks the role, since the hub cannot: it refuses a kind or a request that the role of that seat may not send. A receipt is a reviewer's, a sign-off is the architect's, and `req.rules.set`, `req.bridge.run` and `req.builder.again` are the controller's only. |
| **Never** | Reads a note's body. Decides who does what. Holds role logic: no branches, no prompts, no forge work. |

### roles

| | |
| --- | --- |
| **Job** | Runs one turn: prepares the task, runs the seat, checks and files the result. |
| **Owns** | `evt.roles.ready`, `evt.roles.receipt`, `evt.roles.blocked`, `evt.roles.done`, `evt.roles.signoff` (the architect's, at one head), `evt.roles.run`, `evt.roles.question`, `evt.roles.limit` (a run passed its soft limit), `evt.roles.escaped` (triage traced a defect to a landed change). The note kinds and their bodies. The skill text the agents read. |
| **Offers** | Command: `roles turn` (turn request in; checked messages and a turn result out). The agents' commands: `hgl-ai note send`, `hgl-ai ask`. A command of another unit that an agent types, such as `hgl-ai build run`, reaches the hub through the role and its bridge. |
| **Reads** | The turn request: the note, the seat and its role, and for the controller role the controller's text rules. Runs: **tree**, **cap**, a **seat adaptor**. Through its bridge: `req.builder.run`, `req.builder.log`, `req.forge.write`; for the controller role also `req.rules.set`, `req.bridge.run` and `req.builder.again`; and, for an agent's commands such as `hgl-ai status` and `hgl-ai thread list`, the documents `doc.state.*`, `doc.rules`, `doc.owner.thread.*` and `doc.builder.build.*`. Git push to the forge. |
| **Guarantees** | What a tool can set, the tool sets: sender, task, head. Only a checked message goes to the bridge. Ready is published only when the tree is clean, the head is pushed and the builder's `build` note says that a build of purpose `ready` passed at that head. Only the role asks for a `ready` build, when the agent says the work is done. A build that an agent asks for is `iterate`: its summary goes to the model, and a pass of it publishes nothing. No turn waits on a build: the builder's note starts the next turn. A receipt names one head. The agent holds no forge credential and no hub credential. |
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
| **Job** | Makes, lists and removes task checkouts. |
| **Owns** | A host's worktrees. |
| **Offers** | Commands: `hgl-ai tree make`, `list`, `remove`, `set-branch`. |
| **Reads** | Git. |
| **Guarantees** | One tree for each task and seat. A tree is removed only after its task landed or closed, and never with commits that are not on the forge. |
| **Never** | Decides when a task is over. |

### cap

| | |
| --- | --- |
| **Job** | Runs a command under memory and time limits and a sandbox. |
| **Owns** | Nothing. |
| **Offers** | Command: `hgl-ai cap SIZE --time DUR -- CMD`. One line when a soft limit is passed. One result line that names the limit hit and the peak. |
| **Reads** | The operating system's limits and sandbox. |
| **Guarantees** | A soft limit warns and the run goes on. The whole process tree stops at the hard limit. |
| **Never** | Raises a limit by itself. |

### builder

| | |
| --- | --- |
| **Job** | Runs a recipe on one commit and states the verdict. |
| **Owns** | `evt.builder.verdict`. `evt.builder.not_run` (the build, its reason). Notes to seats: `build` (the summary of a build that the seat asked for, with its purpose and, where it gave one, its verdict). `doc.builder.build.<id>`. Logs. Artifacts, by unit and version. |
| **Offers** | `req.builder.run` (a commit, or for a role on the builder's own host its worktree as it stands; purpose: iterate, ready, gate, probe, rehearsal, release, artifact), `req.builder.again` (a build that was not run), `req.builder.log` (a byte range; the reply carries the bytes). Commands: `hgl-ai build run`, `again`, `status`, `log`, `list`, `speed`. The recipe file, `units/<unit>/recipe.toml`. |
| **Reads** | Git fetch from the forge. `evt.lander.landed` (to build a landed unit's artifact, and to take the landed recipe). Runs: **checks**, **cap**. |
| **Guarantees** | A verdict names one commit, one `main`, one recipe and one platform, and the build it rests on. Every step runs under a cap. The work of a build is used again only when everything the unit's build reads is the same: the unit's merged tree, the contracts it names, the kit commit, the recipe, the platform and the toolchain. A verdict from such work is still stated for the commit and the `main` that were asked about. The compile cache is keyed by a fingerprint of all that changes its output: package, version, features, target, profile and compiler. A build of a commit that runs ends in a verdict, except a probe. A worktree build and a probe give no verdict and count for no change. Every build that a role asked for, and that runs, ends in a `build` note to that seat with the summary, and a probe's summary goes to that seat only. A build that cannot run is the one exception to both (builder 8): it ends in `evt.builder.not_run` with the reason, with no verdict and no `build` note, so nothing goes to the author. A seat that asked for it keeps waiting. Asked again (`req.builder.again`), the build runs for the same commit or worktree, the same purpose and the same asker as the first, and ends as any build does. No build ends in silence. A package's step that the release unit's recipe records as left out is skipped only where the recipe on the `main` of that build has the record too. The summary is a few lines. A failed build's tree and log are kept while a debug of it is asked. A probe starts from a copy of the cache of the build under it. |
| **Never** | Decides a landing. Is run by a model. |

## Fleet operations

### deploy

| | |
| --- | --- |
| **Job** | Decides and applies which version of each unit runs on each host. |
| **Owns** | `doc.deploy.set` (the release set). `doc.deploy.host.<host>` (what is installed). `evt.deploy.rolled`, `evt.deploy.rolled_back`. |
| **Offers** | `req.deploy.roll`. Commands: `hgl-ai deploy status`, `rollback`; `hgl-ai restart HOST`. |
| **Reads** | `evt.lander.landed`, `evt.builder.verdict` (gate, artifact, rehearsal), `evt.builder.not_run` (a rehearsal or an artifact build it waits for), `evt.<unit>.up` (a service's version and the boot of its host), each unit's `unit.toml` (its platforms; what it provides and consumes), `doc.rules` (version pins; whether its restart hold is still there), `evt.scheduler.tick` (the nightly rehearsal; asking again for a build that was not run), `evt.bridge.drain` (whether a host is stopped under its restart hold). Asks: `req.builder.run` (rehearsal), `req.builder.again`, `req.rules.set` (to set and clear a restart hold; the pin a roll-back leaves), `req.<unit>.health`. |
| **Guarantees** | A version is installed on a host only when it landed, its gate passed on that host's platform and the rehearsal passed. One unit at a time, and only it restarts. A rehearsal or an artifact build that it waits for and that was not run is asked again at its next tick, and the roll waits. A restart hold has no end, so it cannot lapse under a reboot. A host is rebooted only when its bridge has answered this restart hold with stopped (`evt.bridge.drain`). From that answer the bridge starts no turn in that boot, so a hold that is cleared after it cannot put a turn under the reboot: the reboot goes on. Where the bridge answers not stopped, because the hold was cleared first, deploy does not reboot and says why. Deploy decides on the bridge's answer alone, never on its own reading of the hold. A host with no bridge has no turn to wait for and is rebooted at once. The hold stays through the reboot. Deploy clears it when every service of the host has published `up` in the new boot: an `up` from before the reboot does not count, and a command publishes none. No version is rolled that stops providing a contract which an installed version of another unit, or one kept for roll-back, still consumes. The version before is kept and put back when health fails, and the unit is then pinned there, with the reason. A pin is a row of the rules document, so setting or lifting one is one command. |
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
| **Owns** | The public face. The release list, `units/release/release.toml`: the platforms it publishes for, the units it carries on each, and its own packages, each with the platform it is made on. `evt.release.published`. |
| **Offers** | Command: `hgl-ai release`. |
| **Reads** | `evt.lander.landed`, the builder's artifacts and verdicts, `evt.builder.not_run` (its own release build). Asks: `req.builder.run` (release: every unit's whole recipe at the commit to release), `req.forge.write` (an issue for what the public opened on GitHub). |
| **Guarantees** | Publishes only a commit that `main` holds and at which every integration step of every unit passed. It publishes what its list names and nothing else. A release build that was not run stops that release, and `hgl-ai release` says why. What it published is checked against what was built. What the public opens on GitHub reaches triage as an issue. |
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
| `req.builder.run` | a bridge for its roles, lander, deploy, release, the operator's command line |
| `req.builder.again` | coordinator, by rule; deploy, for a build it waits for; a bridge for its controller role; the operator's command line |
| `req.builder.log` | a bridge for its roles, the operator's command line |
| `req.forge.write` | a bridge for its roles, release |
| `req.bridge.run` | coordinator, by rule; a bridge for its controller role; the operator's command line |
| `req.owner.answer` | console, slack; the operator's command line, marked as relayed |
| `req.deploy.roll` | deploy itself, console, slack, the operator's command line |
