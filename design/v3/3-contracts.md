# 3. The boundary contracts

Status: proposed. Names are proposals; the shape is what is offered for review.

One card for each unit. A card says what the unit owns, what it offers, what it reads, and
what it guarantees. A unit may depend on nothing that its card does not list.

## The five kinds of contract

| Kind | Written as | What it is | Who writes it |
| --- | --- | --- | --- |
| Event | `evt.<unit>.<name>` | A fact: what happened or was decided. It names no receiver. | Only the unit named. |
| Request | `req.<unit>.<name>` | Asks one unit to do one thing. The answer is an event. | Whoever the unit's card allows. |
| Note | `note.<seat>` | A typed message for the role in a seat. | The coordinator, the owner unit, a role. |
| Document | `doc.<unit>.<key>` | A current value with a revision. | Only the unit named. |
| Command | `hgl-ai <group> <verb>`, or "runs" | A program: arguments and a request file in, JSON and an exit code out. | The unit that owns the group. |

A file that one unit writes and another reads is a document kept on disk, and is listed as
one.

## What holds for every contract

1. **It is a schema with examples**, under `contracts/<unit>/`. The examples are messages a
   reader must accept and messages it must refuse.
2. **It only grows** inside a major version (V5). A new part is optional. A reader ignores
   parts and kinds it does not know.
3. **Every message carries the envelope:** an id, the kind, the time, the sender, the major
   version, and what it is about (repository, issue or pull request, head). The kit stamps
   it. The hub checks the sender against the identity that published.
4. **One writer** (V2). The hub refuses a publish to a subject the sender does not own.
5. **A handler may run twice.** A unit acknowledges a message after it has published the
   result, and keys its work by the message's id.

## What holds for every unit

- It builds against **contracts** and **kit** only.
- It reads its own table of the host file, `[<unit>]`, and no other.
- It answers `req.<unit>.health` with its version and a list of checks, and publishes
  `evt.<unit>.up` when it starts. The kit does both.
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
| **Offers** | A library, one for each language in use: connect; publish an event; send a request; consume with acknowledgement; get, put-if-revision and watch a document; read the unit's settings; serve health; one log format. For tests: a hub in memory, and a player that replays contract examples and checks what the unit publishes. |
| **Reads** | **contracts**: the envelope only. |
| **Guarantees** | Stamps the envelope. Delivers each message to a consumer at least once. Refuses a put on a stale revision. |
| **Never** | Holds a message type other than the envelope, a rule of the flow, or a unit's setting. It stays small: today `proto`, `config` and `bus` are 59,883 lines; the kit's budget is a tenth of that. |

### checks

| | |
| --- | --- |
| **Job** | Checks the repository's own rules, by tool. |
| **Owns** | Nothing. |
| **Offers** | Commands run by the builder before any compile: `change` (one change, one unit), `contracts` (a contract only grows and has examples), `units` (each `unit.toml` names contracts that exist; third-party versions that lag). |
| **Reads** | The change's paths, **contracts**, every `unit.toml`. |
| **Guarantees** | Runs in seconds. Each finding names the rule and the file. |
| **Never** | Builds a unit. |

## Flow services

### rules

| | |
| --- | --- |
| **Job** | Holds what the owner adjusts, and changes it in one step. |
| **Owns** | `doc.rules`, one document: caps; seats (model, account, role); capabilities; account order and stops; holds, each with a reason and an end; freezes; who may review what; schedules; the controller's standing rules as text. `evt.rules.changed`. |
| **Offers** | `req.rules.set` (key, value, reason, by). Commands: `hgl-ai rules show`, `set`, `log`, `revert`; `hgl-ai hold set`, `clear`, `list`. |
| **Reads** | Nothing. |
| **Guarantees** | A typed value is checked before it is written. A change takes effect at each reader's next decision: no restart, no deploy. Every revision is kept with who and why. A replaced rule is gone, not marked. `revert` is one command. Only the owner channel and the controller seat may ask for a change, and each key says which. |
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
| **Owns** | Notes to seats: assign, review, sendback, landed, closed. `evt.coordinator.decision` (task, step, reason). The `blocked` state of a task. |
| **Offers** | Nothing to call: it acts on events. Command: `hgl-ai coordinator why TASK`. |
| **Reads** | `evt.forge.*`, `evt.roles.*`, `evt.builder.verdict`, `evt.lander.*`, `evt.bridge.turn`, `evt.scheduler.*`, `doc.rules`, `doc.state.*`, `doc.usage.account.*`. Asks: `req.lander.land`. |
| **Guarantees** | The same events and rules give the same decision, published with its reason. One decision for each task, head and step. What no rule covers goes to the controller seat, once, with what could not be decided. When a change lands, the changes blocked on it are unblocked. |
| **Never** | Calls the forge or git. Keeps a rule in code: a model name, a repository name, a cap. |

### lander

| | |
| --- | --- |
| **Job** | Moves `main`, one proven change at a time. |
| **Owns** | `main` of every repository. `evt.lander.status`, `evt.lander.landed`, `evt.lander.refused`. `doc.lander.queue.<repo>`. |
| **Offers** | `req.lander.land` (pull request, head). Commands: `hgl-ai land check`, `hgl-ai land pending`. |
| **Reads** | `evt.roles.receipt`, `evt.builder.verdict`, `evt.forge.pr`. The root-owned landing settings. Git. Asks: `req.builder.run` (gate). |
| **Guarantees** | A change lands only with a clean receipt from a family other than its author's, and a pass on each platform of its unit, all for this head on this `main`. One landing at a time for each repository. A landing cut short finishes once after a restart. A refusal names the prerequisite that is missing or fails. |
| **Never** | Lands on evidence about another commit. Reads a setting from a place an agent can write. |

### forge adaptor

| | |
| --- | --- |
| **Job** | Translates between the hub and the forge. |
| **Owns** | Every write through the forge API. `evt.forge.issue`, `evt.forge.pr`, `evt.forge.comment`, `evt.forge.review`. |
| **Offers** | `req.forge.write` (open an issue, open a pull request, comment, label), each with a key so it happens once. |
| **Reads** | The events it records: `evt.roles.*`, `evt.coordinator.decision`, `evt.lander.*`, `evt.builder.verdict`, `evt.owner.answer`, `evt.rules.changed`. The forge's webhooks. |
| **Guarantees** | Each event is recorded once. Forge events arrive in order for each issue and pull request, at least once. No contract of its names a forge product. |
| **Never** | Decides. Lets another unit hold a forge API credential. |

### scheduler

| | |
| --- | --- |
| **Job** | Says when. |
| **Owns** | `evt.scheduler.tick` (job), `evt.scheduler.stall` (what, how long). |
| **Offers** | `req.scheduler.deadline` (set, cancel). Command: `hgl-ai schedule list`, `trigger`. |
| **Reads** | `doc.rules` (the schedules). |
| **Guarantees** | A tick missed while it was down fires once. A deadline not cancelled becomes exactly one stall. |
| **Never** | Does the work a tick stands for. |

### usage

| | |
| --- | --- |
| **Job** | Counts what each account has left and what work costs. |
| **Owns** | `doc.usage.account.<id>` (left, reset time, forecast). `doc.usage.cost.<repo>.<pr>`. `evt.usage.spent`. |
| **Offers** | The documents. Command: `hgl-ai usage`. |
| **Reads** | `evt.roles.run` (a run's usage), `evt.lander.landed`. |
| **Guarantees** | Every figure is counted from events. |
| **Never** | Stops a turn. The bridge and the coordinator read its documents and apply the rules. |

## Owner channel

### owner

| | |
| --- | --- |
| **Job** | Holds the owner's words, and gets the fleet's words to the owner. |
| **Owns** | `doc.owner.thread.<id>`. `evt.owner.answer`, `evt.owner.said`. The delivery of alerts, the digest and the status report by push and email. |
| **Offers** | `req.owner.ask` (question, options, suggestion), `req.owner.tell` (alert or report), `req.owner.answer` (from a face only). Commands: `hgl-ai ask`, `hgl-ai thread`. |
| **Reads** | `evt.scheduler.tick` (digest, report). |
| **Guarantees** | Only this unit states the owner's words, and only when they came through a face that proved who the owner is. An answer is recorded once, on its thread. An urgent item reaches the owner, or shows as not delivered. |
| **Never** | Decides for the owner. |

### console and slack

Two units, one card: each is a face of the owner channel.

| | |
| --- | --- |
| **Job** | Shows the fleet to the owner and takes the owner's input: on the web, in Slack. |
| **Owns** | Nothing. |
| **Offers** | Pages and messages to a person. |
| **Reads** | Documents only: `doc.state.*`, `doc.rules`, `doc.usage.*`, `doc.builder.build.*`, `doc.owner.thread.*`, `doc.deploy.*`. Asks: `req.owner.answer`, `req.rules.set`, `req.lander.land`, `req.deploy.pin`. |
| **Guarantees** | Shows what the documents say and nothing else. Every owner action is one of the requests above, so it does what the command line does. |
| **Never** | Holds state of its own. |

## Work hosts

### bridge

| | |
| --- | --- |
| **Job** | Delivers each note to its seat by starting a turn. Starts, stops and hands over seats. |
| **Owns** | `evt.bridge.seat` (idle, busy, held, limited, off). `evt.bridge.turn` (started, ended, failed, with the ending). `doc.bridge.host.<host>`. |
| **Offers** | Takes `note.<seat>` for its seats. Command: `hgl-ai bridge status`. |
| **Reads** | `doc.rules` (seats, holds, account order), `doc.usage.account.*`. Runs: `roles turn`. |
| **Guarantees** | A note goes to one turn, or stays. It is acknowledged only when the turn's result is published. A turn that dies is reported with its ending. A hand-over to a new version loses no note and no running turn. |
| **Never** | Reads a note's body. Decides who does what. |

### roles

| | |
| --- | --- |
| **Job** | Runs one turn: prepares the task, runs the seat, checks and files the result. |
| **Owns** | `evt.roles.ready`, `evt.roles.receipt`, `evt.roles.blocked`, `evt.roles.done`, `evt.roles.run`. The note kinds and their bodies. The skill text the agents read. |
| **Offers** | Command: `roles turn` (turn request in, turn result out). The agents' commands: `hgl-ai note send`, `hgl-ai build run`, `hgl-ai ask`. |
| **Reads** | Runs: **tree**, **cap**, a **seat adaptor**. Asks: `req.builder.run`, `req.forge.write`, `req.owner.ask`. Git push to the forge. |
| **Guarantees** | What a tool can set, the tool sets: sender, task, head. Ready is refused unless the tree is clean, the head is pushed and the builder's verdict passes at that head. A receipt names one head. The agent holds no forge credential. |
| **Never** | Merges. Builds or tests code itself. |

### seat adaptors

One unit for each vendor, one card.

| | |
| --- | --- |
| **Job** | Runs one vendor's model once, behind one interface. |
| **Owns** | Nothing on the hub. |
| **Offers** | Commands: `run` (run request in; lines out: started, usage, limit, result) and `usage` (what the account has left). |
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
| **Offers** | Command: `hgl-ai cap SIZE --time DUR -- CMD`. One result line that names the limit hit and the peak. |
| **Reads** | The operating system's limits and sandbox. |
| **Guarantees** | The whole process tree stops at the limit. |
| **Never** | Raises a limit. |

### builder

| | |
| --- | --- |
| **Job** | Runs a recipe on one commit and states the verdict. |
| **Owns** | `evt.builder.verdict`. `doc.builder.build.<id>`. Logs. Artifacts, by unit and version. |
| **Offers** | `req.builder.run` (commit, purpose: iterate, gate, probe, rehearsal, artifact), `req.builder.log` (a byte range). Commands: `hgl-ai build run`, `status`, `log`, `list`, `speed`. The recipe file, `units/<unit>/recipe.toml`. |
| **Reads** | Git fetch from the forge. `evt.lander.landed` (to build a landed unit's artifact). Runs: **checks**, **cap**. |
| **Guarantees** | A verdict names one commit, one `main`, one tree, one recipe and one platform. Every step runs under a cap. The same tree, recipe and platform are built once. A build ends in a verdict or in "not run", never in silence. The summary is a few lines. |
| **Never** | Decides a landing. Is run by a model. |

## Fleet operations

### deploy

| | |
| --- | --- |
| **Job** | Decides and applies which version of each unit runs on each host. |
| **Owns** | `doc.deploy.set` (the release set). `doc.deploy.host.<host>` (what is installed). `evt.deploy.rolled`, `evt.deploy.rolled_back`. |
| **Offers** | `req.deploy.roll`, `req.deploy.pin`. Commands: `hgl-ai deploy status`, `pin`, `rollback`; `hgl-ai restart HOST`. |
| **Reads** | `evt.lander.landed`, `evt.builder.verdict` (artifact, rehearsal), each unit's health. Asks: `req.builder.run` (rehearsal), `req.rules.set` (a restart hold), `req.owner.tell`. |
| **Guarantees** | Only a landed, gated and rehearsed version is installed. One unit at a time, and only it restarts. The version before is kept and put back when health fails. A pin is one command. |
| **Never** | Changes a rule other than its own restart hold. |

### install

| | |
| --- | --- |
| **Job** | Sets a host up once, and runs `doctor`. |
| **Owns** | A host's accounts, service definitions and credentials. The hub's identities and streams, applied from **contracts**. The forge's configuration. |
| **Offers** | Commands: `hgl-ai install`, `hgl-ai doctor`. Root steps as one script to review and run. |
| **Reads** | Every unit's health. |
| **Guarantees** | Running it twice changes nothing. `doctor` knows nothing of a unit's insides: it sums up the health each unit reports. |
| **Never** | Takes part in the routine flow. |

### release

| | |
| --- | --- |
| **Job** | Publishes a release to GitHub. |
| **Owns** | The public face. `evt.release.published`. |
| **Offers** | Command: `hgl-ai release`. |
| **Reads** | `evt.lander.landed`, the builder's artifacts and verdicts. |
| **Guarantees** | Publishes only what `main` holds and every integration step passed for. |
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
| Forge: Forgejo | Git, the API, webhooks, branch protection, the package registry. | Its configuration, in **install**. Only the **forge adaptor** uses the API. Only the **lander** may push `main`. |
| Vendor CLIs | Each vendor's own. | One **seat adaptor** each. |
| systemd, launchd | Service definitions. | Written by **install**, one for each unit. |

## Who may ask what

| Request | Allowed senders |
| --- | --- |
| `req.rules.set` | console, slack, the operator's and the controller's command line; deploy for its restart hold only |
| `req.lander.land` | coordinator; console and slack for the owner's own merge |
| `req.builder.run` | roles, lander, deploy, the operator's command line |
| `req.forge.write` | roles, coordinator, owner |
| `req.owner.ask`, `req.owner.tell` | any unit and any role |
| `req.owner.answer` | console, slack |
| `req.deploy.roll`, `req.deploy.pin` | deploy itself, console, slack, the operator's command line |
| `req.scheduler.deadline` | any unit |
