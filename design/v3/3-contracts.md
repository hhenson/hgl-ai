# 3. The boundary contracts

Status: agreed by the owner, 2026-12-18. The shape is what is agreed; the names are still
proposals. Workers that are bound to a task, in place of standing seats: decided by the
owner, 2026-12-19 (hgl-ai#2445). [Page 2](2-architecture.md#seats-and-workers) says what
a seat and a worker are, and the cards of rules, state, coordinator, usage, bridge,
roles, the seat adaptors, tree, cap, builder and tester are changed to it.

One card for each unit. A card says what the unit owns, what it offers, what it reads, and
what it guarantees. A unit may depend on nothing that its card does not list.

## The five kinds of contract

| Kind | Written as | What it is | Who writes it |
| --- | --- | --- | --- |
| Event | `evt.<unit>.<name>` | A fact: what happened or was decided. It names no receiver. | Only the unit named. |
| Request | `req.<unit>.<name>` | Asks one unit to do one thing. The reply says accepted or refused, with the reason, or carries the value asked for. What the unit then did is an event. | Whoever the unit's card allows. |
| Note | `note.<seat>` | A typed message for the role in a seat. A control seat is named by its own name and a worker by its role and its task, so a writer need not know which account or host has the work. | The coordinator, the owner unit, a role, the builder and the tester (the summary of a build or a test run, to the seat that asked). A bridge writes one kind, `moved`, and only at an override: it carries the id of a note that is on the hub and nothing of its own. |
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
   version, and what it is about (repository, issue or pull request, head; for a `moved`
   note, the note that it names). The kit stamps
   it. The sender is the hub identity that published, and the hub checks it. A role's
   message also names the seat and the role it is from, and for a worker the account and
   the model of its binding, which the bridge stamps.
   The time is the sender's clock. It is for a person to read and it orders nothing: a
   clock can step back. Order is the hub's. The hub keeps every event in one stream and
   every note in another, and gives each a place there: a number that only rises and
   that no two share. So any two events have an order, and any two notes. The kit hands
   a message to its reader with its place.
4. **One writer for each fact** (V2). The hub lets only the unit named publish an event or
   write a document. It accepts a request or a note only from the senders the contract
   lists ([who may ask what](#who-may-ask-what)), and the envelope says which one sent it.
   One case is stated apart. **roles** is a command and holds no hub identity, so the hub
   grants `evt.roles.*` to the bridges and to nothing else. **roles** forms and checks the
   message, and the bridge that ran the turn publishes it. The hub proves which bridge
   published. It cannot tell one role from another, so the bridge checks the role: it
   publishes a kind, or sends a request, only where the role of that seat may. The role of
   a control seat is a row of the rules document. The role of a worker is in its name,
   and a worker is there only by the coordinator's decision (`req.bridge.bind`).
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
- A unit that is a service answers `req.<unit>.override` and publishes
  `evt.<unit>.override`, as [the way out](#the-way-out) has it. The kit does both, for the
  ways that the unit's card lists, and keeps `doc.<unit>.aside.<id>`: each message that
  the unit set aside, whole.

These are not repeated in the cards.

## The way out

The owner, 2026-12-18: where an unexpected case stalls the work there must be a way out of
it, "either to override a constraint or re-write an envelope, or bypass a control that
would otherwise restrict the forward momentum of the work", and these "belong to the remit
of the operator under the direction of the user". The landing override was the first. This
section makes it one pattern for every unit: one contract, one command shape and one
record. Each card then says, under **Way out**, what can stall that unit and which way
gets past it.

A way out is one step by the operator that gets one named item past a stall. It is of one
of three kinds.

| Kind | What it does | Examples |
| --- | --- | --- |
| Override a constraint | One named item goes ahead though a check of the unit says no. | A head lands with a gate missing. A task is assigned over a cap. A version is rolled with no rehearsal. |
| Rewrite a record or an envelope | One record that the unit owns is corrected or removed. Or one note that waits is moved to another seat. | A stuck Land ask is dropped. A stale tree is removed. A note goes to another seat. |
| Bypass a control | One named item goes round a control that holds it. | One note is delivered to a held seat. A message that a unit cannot get past is set aside. |

**One contract.** `req.<unit>.override` carries the way, the item, the reason and, where
there is one, the thread of the owner's direction. The way is one of those that the unit's
card lists. The item is named exactly, and as the operator read it:

- A way that acts on a change names the pull request with its head.
- A way that removes a record which can change under its name takes the record's
  revision as well (`--at REVISION`): an ask in the lander's queue (`drop`) and a task's
  `blocked` state (`unblock`). The listing that shows the record shows its revision.
- A way of the bridge that names a note which waits (`deliver`, `drop`, `move`) takes
  the revision of the note's document, `doc.bridge.note.<id>`, as `hgl-ai bridge status`
  showed it. That document says which seat the note waits at, and a move changes it. A
  note that was never moved has no document yet, and the request says so (`--at none`).
- Any other item is named by its id or its key: a task, a build, a run, a
  message, a tree, a thread, an account. An id never names a second item. The unit
  checks that the item is still in the state that the way is for.

A way that writes a value takes it as the unit's contract says. The shape is one schema
for every unit, as the envelope is. A unit's own contract, `<unit>.override.v1`, lists
its ways and what each one names.

**One answer.** The reply says done or refused, with the reason. An override is answered
once, under the id of its request, and a refused one is spent. A unit acts at most once
for an id. Where it runs as more than one instance, its first step is a write that names
the request, made by the kit's put-if-revision, so two instances cannot both act. Where
no reply comes, the outcome is not known, and that is not a refusal: the unit may have
acted while the reply was lost, or it may still be at work. The command says so and
prints the id. The operator asks again under that id (`--id ID`), and the unit answers
what was done. Its record says the same. A request also carries the time until which
the command waits for the reply, and a unit that receives a request after that time
refuses it as late. That is judged before the unit's first write for the request: one
whose first write is made is finished, also where the unit is handed it again after
that time. So an override with no answer was either received in time, and its
record follows when the unit has finished, or it is never done. Only a new request has a
new id.

**One command shape.**
`hgl-ai <group> override WAY ITEM --reason "..." [--thread ID] [--id ID]`, in the command
group of the unit that owns the item. A way's own options are on its card.
`hgl-ai <group> override` alone lists that unit's ways. A service with no command group
of its own takes its unit's name.

**One record.** `evt.<unit>.override` says who asked, the reason, the thread, the way, the
item, done or refused, and what it changed: each constraint or control that was set
aside, or the record before and after. **state** folds it, and `hgl-ai status` lists the
overrides. The forge adaptor records it on the forge. The notifier puts it in the owner's
digest and report.

**Who.** The operator, under the owner's direction, and no other. The hub accepts
`req.<unit>.override` from the operator's identity alone. No seat can send one: a bridge
sends it for no role. The console and Slack do not send it. For a landing the lander
checks one thing more: that the root-owned landing settings name the sender.

What holds for every way out:

1. **One named item, once.** It changes no rule and no setting, so the next item is under
   the rules again. A standing change is a change to the rules document, which is one
   command as well ([workflow 8](4-workflows.md#8-an-owner-adjustment-to-the-rules)).
2. **The unit acts, not the operator.** The lander still merges and the bridge still
   starts the turn. The operator gains no credential and no account on a host. A way out
   is a contract of the unit, not a door round it.
3. **Only what the way names is set aside.** Everything else on the card holds under it.
   A card's guarantees hold for all that the rules move, and a way out is the stated
   exception to the ones that its row names.
4. **The item is as the operator read it.** The unit checks that in the step in which it
   writes. It refuses where a way acts on a change and the head has moved, where a
   record is no longer at the revision that the request names, or is there where the
   request says that there is none, and where the item is no
   longer in the state that the way is for. The operator then reads again. A way that
   removes a record matches the record, and not what the record is about: an ask for a
   head that is gone is dropped by the ask's own head and revision.
5. **No result is made or turned.** A receipt, a sign-off, a build's result, a verdict, a
   landing and the owner's words are stated only by their own writers, each about its
   one subject. For a receipt, a sign-off, a build's result, a unit's verdict and a
   landing that is one exact commit. For a rehearsal's verdict it is one release set,
   with each unit in it at its one commit. The owner's words are on their thread, which
   need name no commit. A way out sets the need for one aside, and the record says so.
   It never writes one in another's name, and never moves one to another subject or
   another task. A result that a fresh attempt replaces is not turned either: it stays
   as it was stated, and the later one counts ([builder](#builder), [tester](#tester)).
6. **A rewrite is checked and kept.** The new value is checked against the record's
   schema. It is a new revision, and the value before is in the override's record. An
   event is never rewritten. Where the schema itself is what stalls, a text rule of the
   rules document carries the case until the contract has grown.
7. **It stops at what is the owner's alone** ([below](#where-a-way-out-stops)).

Two ways are the same at every service, and the kit serves them. `skip MESSAGE` (bypass
a control): the unit sets aside one message that it cannot get past, and goes on with
the next. Nothing is lost by it. The kit keeps the message whole, in
`doc.<unit>.aside.<id>`, and the record names it. `unskip MESSAGE` (rewrite a record)
gives it to the unit again, once what stopped it is mended. It is answered done only
when the unit has done what the message asked of it. Otherwise it is refused, and the
message stays aside. So the two records are the fact: a message is set aside from the
record of its `skip` until the record of an `unskip` that was done. **state** folds
both into `doc.state.unit.<unit>`, and `hgl-ai status` lists what is set aside. `skip`
changes the order of the work and takes no duty away. A message that is given again
comes late, after those that went on. It is given with the place that the hub gave it
when it was first published, which the kit keeps with it. A unit that keeps the latest
of something keeps the place of the message that the value came from, and takes a
value only from a message with a later place. A value that an override wrote has the
place of the override's record. The unit goes neither by arrival nor by the envelope's
time. So a late message puts no old value over a newer one, also where a clock stepped
back between the two. **state** and the forge adaptor say on their cards what else
they do then, and the forge adaptor and the notifier how a message that must reach its
end does.

An envelope is rewritten in one place, at the bridge: `move NOTE SEAT` sends a note that
waits on to another seat. The seat is the one part of an envelope that a way out
corrects. The task and the head are what a note states, and they are not changed. Who
wrote the note is not restated either: the seat that it goes to is given the first note
itself, as the hub holds it, with the sender that the hub checked
([bridge](#bridge)).

A way out is for the case that no rule foresaw. One that is used again for the same cause
shows a fault in a rule or in a unit, and the fix is made there. The report counts the
overrides by unit and way, so the owner sees one that recurs.

### Where a way out stops

Some things are the owner's alone, and no way out reaches them. There the operator
prepares the step as one checked command, the owner runs it, and the operator reads back
the result, as `design/` has it (owner channel 13).

| The owner's alone | Why | The nearest way out |
| --- | --- | --- |
| The root-owned landing settings: what each risk tier needs, the platforms of a unit's gate, the owner's bar, who may override. | No agent can grant itself a merge (hgl-ai#2356, conflict 14). Changing one is the owner's step, with sudo. | `hgl-ai land override merge` gets one head past them and changes none of them. |
| A host's accounts, service definitions and credentials, and each unit's own table of the host file. The hub's identities and what each may publish. The forge's protection of `main` and of the lander's mark. | They are **install**'s, applied with the owner's rights. Every other rule rests on them. | None. A vendor login that has run out, a service that will not start and a new identity are the owner's steps. |
| The owner's tag on a release. | Only the owner publishes. | None stands in for the tag. `hgl-ai release override publish` works only at it. |
| The owner's words: an answer, an approval. | Only the **owner** unit states them. | The operator relays what the owner said, marked as relayed. `hgl-ai thread override close` closes a thread and states nothing. |

### Which units have a way out

A unit that owns a record or a control which can hold work back has a **Way out** row on
its card: state, coordinator, lander, forge adaptor, usage, owner, bridge, roles, tree,
builder, tester, deploy and release.

Some stalls need no override, because an ordinary command is already the one step: a row
of **rules** (`hgl-ai rules set`, `revert`, `hgl-ai hold clear`), a tick of the
**scheduler** (`hgl-ai schedule trigger`), a wait that the bridge ends (`req.bridge.run`),
and a build or a test run that was not run (`req.builder.again`, `req.tester.again`).

The other units hold no work back. **contracts**, **kit** and **cli** are files, a
library and a front. **console**, **slack**, **notifier** and **watcher** read, and stop
nothing: a message that one of them cannot get past is set aside, as at every service. A
seat adaptor and **cap** run one command and keep nothing. **checks** decides nothing by
itself: a check that is wrong is got past where its result is used, at the bridge
(`ready`), the lander (`merge`) and, for the artifact, the builder (`without`) with
deploy (`roll`). It is mended by a change to **checks**. **install** is the owner's own
step.

v3 does not promise that every stall has a way out. It promises that each unit says what
can stall it and gives a step past that, that every such step has the one shape, and that
every use is on the record. A stall that no way moves is a defect in that unit's
contract. The fix adds the way, as a contract change and then a change to the unit.

## Foundations

### contracts

| | |
| --- | --- |
| **Job** | States every boundary as a schema with examples. |
| **Owns** | Every schema and example. The envelope. The shape of an override, of its record and of a message that was set aside, the same for every unit. The hub's layout: streams, buckets, identities and who may publish what. |
| **Offers** | Files: `contracts/<unit>/<name>.v<N>.schema.json` and its `examples/ok`, `examples/bad`. |
| **Reads** | Nothing. |
| **Guarantees** | Inside a major version nothing is removed or made stricter. Every contract has at least one example of each kind. An example is never changed. |
| **Never** | Holds code, a default or a rule. |

### kit

| | |
| --- | --- |
| **Job** | Connects a unit to the hub, its settings and its health check. |
| **Owns** | Nothing on the hub. |
| **Offers** | A library: connect; publish an event; send a request; consume with acknowledgement, each message with its place in the hub's stream; get, put-if-revision and watch a document; read the unit's settings; serve health; answer an override, with the two ways that every service has (`skip`, `unskip`), keep what was set aside, and publish its record; one log format. For tests: a hub in memory, and a player that replays contract examples and checks what the unit publishes. |
| **Reads** | **contracts**: the envelope and the shapes of an override, of its record and of a message that was set aside, and nothing else. |
| **Guarantees** | Stamps the envelope. Delivers each message to a consumer at least once, with the place that the hub gave it, and keeps that place with a message that was set aside. Refuses a put on a stale revision. |
| **Never** | Holds a message type other than the envelope, the override and a message set aside, a rule of the flow, or a unit's setting. It stays small: today `proto`, `config` and `bus` are 59,883 lines; the kit's budget is a tenth of that. |

### checks

| | |
| --- | --- |
| **Job** | Checks the repository's own rules, by tool. |
| **Owns** | Nothing. |
| **Offers** | Commands run by the builder before any compile: `change` (one change, one unit; it reads a change's paths, so it runs in each build of a task's change, and has nothing to read in a build of `main` for an artifact or a release), `contracts` (inside a major version a contract only grows and has examples; a major version's files go only when no `unit.toml` names it), `units` (each `unit.toml` names contracts that exist; each platform that it names, or that the release list carries the unit on, is built by the unit's recipe or recorded there as left out; for each platform that the release list carries the unit on, the recipe builds the release's target with the release's build options, or records that as left out; each package of the release list is built by the release unit's recipe or recorded there as left out; third-party versions that lag). |
| **Reads** | The change's paths, **contracts**, every `unit.toml` and recipe, the release list (`units/release/release.toml`). |
| **Guarantees** | Runs in seconds. Each finding names the rule and the file. |
| **Never** | Builds a unit. |

## Flow services

### rules

| | |
| --- | --- |
| **Job** | Holds what the owner adjusts, and changes it in one step. |
| **Owns** | `doc.rules`, one document: caps; the count of workers, and the limit of an account or of one model on an account; the control seats (role, account, model, host); the model mix (for each role and class of task the models that take the work, and the accounts that offer each); account order and stops; holds, each with what it covers (the fleet, a host, an account, a role, a task or one seat), a reason and, where one is set, an end; freezes; who reviews what, and the stages of a review; priorities; schedules; stall limits; which events are urgent for the owner; version pins, each of a version and, where deploy set it after a roll-back, a build; the controller's standing rules as text. `evt.rules.changed`. |
| **Offers** | `req.rules.set` (key, value, reason, by; the thread of an owner's ruling, where the change rests on one). The document at its current revision and at each kept one. Commands: `hgl-ai rules show`, `set`, `log`, `revert`; `hgl-ai hold set`, `clear`, `list`. |
| **Reads** | `evt.scheduler.tick` (to end a hold at its time). |
| **Guarantees** | A typed value is checked before it is written. A change takes effect at each reader's next decision: no restart, no deploy. Every revision is kept with who asked and why. The forge adaptor then records each one on the forge as a commit of the whole document as it stood at that revision, which it reads by revision. So two changes made while the forge is away become two commits. A record that fails is tried again and reported. A lost hub loses no rule that was recorded; it can lose a revision made after the last record, which is the gap page 7 states. A replaced rule is gone, not marked. `revert` is one command. A hold is removed at its end, as a new revision, so no reader works out the time. A hold with no end stays until it is cleared. Only the owner channel (console, slack, or the operator's command line) and the controller seat may ask for a change, and each key says which; deploy may set and clear its own restart hold and set its roll-back pin. A change's reason is the asker's text. It is not the owner's words: those are stated only by the **owner** unit, and a change that rests on an owner's ruling names its thread. |
| **Never** | Holds a landing or gate setting. Those stay in a root-owned file (owner, 2026-12-18, hgl-ai#2356). |

### state

| | |
| --- | --- |
| **Job** | Builds the shared picture from events. |
| **Owns** | `doc.state.task.<repo>.<n>` (with its workers, and the account and the model of each), `doc.state.pr.<repo>.<n>`, `doc.state.seat.<seat>` (a control seat, or a worker with its task and its binding), `doc.state.host.<host>`, `doc.state.unit.<unit>` (a unit's overrides, and what it has set aside). |
| **Offers** | The documents. Commands: `hgl-ai status`, `hgl-ai state get`. |
| **Reads** | Every event. |
| **Guarantees** | A document is a fold of events and names the last one folded. Deleted and replayed, it comes out the same. Each waiting item says what it waits for. |
| **Way out** | What can stall: a picture that is behind, or that a fault left wrong. `rebuild KEY` (rewrite a record): one document is folded again from the events. A picture that is wrong because a fact is wrong is corrected at the unit that wrote the fact. A message that `unskip` gives again is folded in its place and not at the end: the documents that it touches are folded again from the events, as `rebuild` does. |
| **Never** | Decides anything. Is the only record of a decision. |

### coordinator

| | |
| --- | --- |
| **Job** | Decides the next step of each task, by rule, with no model. |
| **Owns** | Notes to seats: assign, review (full, or a delta with the findings to check), signoff (to the architect seat, where the owner's bar is the architect's), sendback, landed, closed, pin, and `debug` and `write-tests` (a role's ask, sent on to a worker that is bound for it). `evt.coordinator.decision` (task, step, reason, and for a step that binds a worker the binding). The choice behind each binding: the account, the model and the host of a worker. The `blocked` state of a task: what it waits on, with a revision. |
| **Offers** | Nothing to call: it acts on events. Command: `hgl-ai coordinator why TASK`. |
| **Reads** | `evt.forge.*`, `evt.roles.*`, `evt.builder.built`, `evt.builder.not_run`, `evt.tester.verdict`, `evt.tester.not_run`, `evt.lander.*`, `evt.bridge.turn`, `evt.watcher.stall`, `doc.rules`, `doc.state.*`, `doc.usage.account.*`, `doc.bridge.note.*` (whether a note of its own was dropped), `doc.bridge.seat.*` (the bindings in force, and whether a binding of its own was written). The landing settings (what each risk tier needs, the owner's bar), which it can read and cannot write. Asks: `req.lander.land`, `req.bridge.run`, `req.bridge.bind` (a worker's binding), `req.builder.again`, `req.tester.again`. |
| **Guarantees** | The same events and rules give the same decision, published with its reason. Landings are asked in Ready order, the owner's priorities first. A cap counts the open work in the picture, as coordinator 5 has it, and never the trees on a host. A task's work is done by workers, which the coordinator binds: its implementor, its reviewer and, where the rules ask for more stages of review, a worker for each (`review-final-<repo>#N` for a final round, `review-light-<repo>#N` for a light check). It binds a worker at the step that first needs it, and chooses three things. The model is from the rules: the mix for that role and the task's class, and for a review a family that no binding of the task's implementor has had. The account is one that offers the model, by the account order and by what each has left (`doc.usage.account.*`), and never one that is spent or stopped. The host is one that holds a login of that account, and where one of them holds the task's place, that one. The choice is a binding. It has a number, which rises with each binding of the worker. The coordinator asks the bridge of that host for it (`req.bridge.bind`), publishes the decision on the answer, with the binding, and only then sends the worker its note. Where no answer comes, the worker's document says whether the binding was written. A bind that is refused because a turn of the worker still shows as running is asked again when the document shows that turn's end. A worker whose role runs no model, the pin updater's, is bound to a host and to no account, and counts against nothing. It binds no worker past the count of workers or past a limit. The count is of the workers that are bound, in the whole fleet. A limit is of those bound to one account, or to one model on one account, and a control seat counts against the limit of its account and not against the count. Both are counted from the workers' documents (`doc.bridge.seat.*`), for the tasks that are open, with the binds that it has asked for and that are not answered. They are never counted from the picture, which can be behind, nor from the sessions or the trees on a host. A worker counts from its binding until its task is over, whether a turn of it runs or not, so a task keeps its place until it lands or closes (the owner, 2026-12-15, hgl-ai#2268). A debugger or a test writer counts until its report is sent. Where the count or a limit leaves no room the step waits, and the picture says for what. Room goes first to the work that is nearest a landing: a final review, then a review, then a task that is not started. A new task is started only while the count still has room for the reviews that the tasks already started will ask for, so implementors never hold every place while their changes wait for a reviewer. It binds no worker that a hold covers. A worker is bound again, under its own name, in three cases: its account has run out (`evt.bridge.turn`, failed with a spent allowance, or `evt.bridge.seat`, limited), its task has moved up a class (coordinator 14), or the operator's `step` says so. The new binding has the next number, and the bridge writes it only while no turn of the worker runs. The session is lost and what was pushed is kept: the new binding starts from the pushed branch and the task's notes ([bridge](#bridge), [roles](#roles)). No binding breaks a review's independence. An implementor is bound again only to a family that no reviewer of the task has, and a reviewer only to a family that no binding of the implementor has had. Where the rules leave no account for a worker that has run out, the worker stays as it is, the task waits until the allowance is back, and it goes to the controller seat once. One decision is in force for each task, head and step. A review is asked when both the Ready and the pull request at that head have arrived. A failed turn runs again only by its decision, as a new note: nothing else retries a turn. What no rule covers goes to the controller seat as a note, once, with what could not be decided: a task, a failed turn, a passed soft limit, a spent allowance, a stall, a build or a test run that was not run, or a landed unit that fails its artifact build or its release tests. A build or a test run that was not run is tried again by rule when the watcher reports the wait as a stall: a role's build with `req.builder.again`, a role's test run with `req.tester.again`, a gate with a new `req.lander.land`. An artifact's and a rehearsal's are **deploy**'s to ask again. It goes to the controller seat only where no rule covers its reason. The controller seat subscribes to no event. When a change lands, the changes blocked on it are unblocked. When a task is over, every worker of the task gets its `landed` or `closed` note, and the turn that the note starts clears the worker ([bridge](#bridge)). A role's ask for a debug or for tests (`evt.roles.asked`) is bound as a task's work is. The coordinator binds a worker for it, `debug-<repo>#N` or `tests-<repo>#N`, on a host that holds the build's tree, with a model that the mix gives for that work, and sends it a `debug` or a `write-tests` note that names the build, or the test run that is to be debugged, and who asked. The worker is cleared when its report is sent, and a second ask of that kind for the same task waits until then. Where no account on that host can do it, the ask goes to the controller seat, as a task that no rule covers does. A new rule first runs without acting: its decisions are published, marked as not acted on, until it is switched on. |
| **Way out** | What can stall: the count or a limit that leaves a task with no worker, a mix that gives a task no model or no account, a worker that is bound to an account, a model or a host that cannot do the work, a task `blocked` on a change that will not land, a step whose note was lost. `step TASK STEP` (override a constraint): the coordinator takes that one step now, at the head that the operator names, though the count, a limit, the mix, the order or its own earlier decision for that step stands against it. A step goes to the worker of its role for that task, by its name. Where that worker is not bound, or the operator names a binding (`--account ACCOUNT`, and where wanted `--model MODEL` and `--host HOST`), the step binds it so. It is published as any decision is, marked as an override. It names the decision that it replaces, which is in force no longer, and the coordinator then acts on nothing that a turn of the replaced decision publishes. The note of the replaced decision must be over first: its turn ended or failed, or the note was dropped. The coordinator wrote that note, and its end is on record: a turn that ended or failed is an event (`evt.bridge.turn`), and a drop is in the note's document (`doc.bridge.note.<id>`). It counts the note as over only on that record. Where the step binds the worker again, the bridge writes the new binding over the one before (`req.bridge.bind`, which names this step), and refuses while a turn of the worker runs, as the [bridge](#bridge) card has it. The coordinator asks for the binding last, when nothing else stands against the step, and publishes the step only on the answer. It acknowledges the override only when the step is published. So a step that was cut short between the two is handed to it again, the bind is answered done for the same step, and the step is published once. The bind is the step's first write. Handed a step after the time that the command waited, the coordinator reads the worker's document: where that names this step it finishes the step, and otherwise it refuses the step as late. A binding that is written for a step which was refused does no harm: it is the binding that the operator asked for, the worker's notes start their turns under it, and it is counted as any binding is. So that it is not left so in silence, the coordinator passes a task whose worker's document names a step that it refused to the controller seat, as one that no rule covers, and `hgl-ai coordinator why TASK` shows it. No note is moved when a worker is bound again. A note is addressed to the worker's name, so one that waits starts its turn under the new binding, and so does the answer to what the binding before had asked for: a build, a test run, a debug, tests, a question to the owner. The coordinator therefore needs no list of what the worker has in hand, and does not read the picture for it: a note that waits makes no event, and the picture can be behind. Where the new binding is on the host of the one before it has the same tree, and the bridge starts no turn in that tree until the note of a build or a run that the worker waits for has come, as for any wait. One that was not run is asked again by rule, as for any seat. `end BUILD`, `end RUN` or `req.bridge.run` ends the wait sooner. Where the coordinator refuses it names what stands in the way, and the operator ends that by its own step and asks again: `hgl-ai bridge override drop NOTE --at REVISION` for the note of the replaced decision where it waits, and `req.bridge.run` for a turn that runs. A note that was dropped starts no turn. One case cannot be ended: a turn on a host whose bridge does not answer. There the operator says so in the request (`--over`). The bridge that takes the bind then writes the binding over the turn that the document shows, which the record names. The note of that turn then counts as over too: its turn has started, so the note starts no other. From that write on the bridge of the first host starts no turn of the worker, and when it answers again the coordinator ends by rule a turn of the earlier binding that still runs there (`req.bridge.run`). Until then that turn can still push to the task's branch, and the record of the override says so. `unblock TASK` (rewrite a record): the `blocked` state is cleared. It names the revision of that state, which `hgl-ai coordinator why TASK` shows with what the task waits on. Where the task has since come to wait on another change, the revision has moved and the coordinator refuses. Neither makes a receipt count: what a landing needs is the lander's. |
| **Never** | Calls the forge or git. Keeps a rule in code: a model name, a repository name, a cap. |

### lander

| | |
| --- | --- |
| **Job** | Moves `main`, one change at a time, by the landing rules. |
| **Owns** | `main` of every repository, and beside it the lander's mark, a ref that only the lander moves. `evt.lander.status`, `evt.lander.landed`, `evt.lander.refused`. `doc.lander.queue.<repo>`. |
| **Offers** | `req.lander.land` (pull request, head). `req.lander.override` (the way `merge`: pull request, head, the reason; the way `drop`: an ask in its queue, by the pull request, the head that the ask was made for and the revision of its entry). Commands: `hgl-ai land check`, `hgl-ai land pending`, `hgl-ai land override`. |
| **Reads** | `evt.roles.receipt`, `evt.roles.signoff`, `evt.builder.built`, `evt.builder.not_run`, `evt.tester.verdict`, `evt.tester.not_run`, `evt.forge.pr` (the head, the risk tier, a merge by the owner's hand), `evt.forge.review` (the owner's approval, a blocking thread), `doc.owner.thread.*` (a question open on the change), `doc.builder.build.*` and `doc.tester.run.*` (whether the work under a result or a verdict was replaced). The root-owned landing settings: what each risk tier needs, the platforms each unit's gate needs, the owner's bar, and who may override. Git, which gives two things on current `main` and in the head merged onto that `main`: the unit's recipe with the platforms it records as left out, and the release list. Asks: `req.builder.run` (gate). |
| **Guarantees** | By the rules, a change lands only with the review that the landing settings ask for its risk tier, a pass on each platform of its unit's gate, for this head merged onto this `main`, no blocking thread, the owner's bar for the repository met, and no question to the owner open on the change. A pass on a platform is two statements about this head merged onto this `main`: the builder's, that it built, and the tester's verdict, that the unit's release tests passed on what was built. Each is the one in force: a result or a verdict whose work a fresh attempt replaced counts for nothing from that override on, whenever it arrives, and a verdict counts only with the build that it tested. The lander does not wait to be told of a replacement, since the fresh result may be stated for another asker. Before it merges it reads the record of the build and of the run that did the work under each statement (`doc.builder.build.<id>`, `doc.tester.run.<id>`). Where one says replaced, that pass is missing and the gate is asked again. Where a review is asked, it is a clean receipt at this head from a family other than every family that wrote the change, which the Ready names for each binding of the task's implementor; a receipt carries over a merge of `main` that touches none of the reviewed code. The owner's bar is one of two. The architect's bar is a sign-off at this head, published for a seat whose role is architect, and a clean receipt at this head. The owner's bar is the owner's own approval at this head. A gate whose build or tests were not run shows as missing, with the builder's or the tester's reason. When `main` moves, a receipt stands, because it is about the head, and the gate is asked again for the head on the new `main`. It merges only while the head and `main` are still the two that the evidence names. It merges the reviewed head and never pushes to an author's branch. One landing at a time for each repository. A landing cut short finishes once after a restart. The lander pushes a merge in one atomic push with its mark, a ref of its own beside `main`, and the push names the value that the mark had before. So the forge takes both or neither. A value of the mark is never used twice. The lander gives up a push of its own that gets no answer in the time that it allows one. A push with no answer, given up or cut short by a restart, is settled so. The lander first moves the mark, alone. A push that arrives after that is refused whole, because the mark is no longer what the push named. Then the lander reads `main`, which holds the merge or never will. Where it holds it, the ask is recorded as landed. Otherwise the landing is tried again by the rules. When the lander starts it moves the mark before anything else, so no push of an earlier run can still arrive. The gate of a unit asks for each platform that the landing settings ask for the unit and each platform that the release list carries the unit on, on current `main` or in the merge, less those left out. The list only adds platforms: it takes none away from what the settings ask. A platform is left out of a unit's gate only where three things hold. The landing settings leave it out. The unit's recipe in this head merged onto current `main` records that, with who decided, when and why. And the record is not new: current `main` has it too. A new record counts in one case only: the gate for that platform was not run because no builder of that platform exists, and the owner approved this head. The record at the head alone counts for nothing. Where one of the three fails, the gate asks for the platform and the status says so. It works this out again for each gate it asks and once more before it merges, so a change of `main` or of the settings is seen. `evt.lander.landed` names each unit that the landed change touches, with the platforms of that unit's gate, for a landing by the rules and for an override alike. By the rules that is one unit. A landing by an override, or by the owner's own hand, can touch more: an override can land a change that failed the check of one change, one unit, and that check is then among the prerequisites that did not hold. The event names every unit touched. A refusal names the prerequisite that is missing or fails. The tier is the one triage set, raised to what the landing settings ask for the paths the change touches. **An override is one of the landing rules** (the owner, 2026-12-18). It is the lander's [way out](#the-way-out) `merge`. `req.lander.override` names one pull request at one head and gives the reason. The lander obeys it only from a sender that the root-owned landing settings name as one that may override. They name the operator, from the lander's set-up on, and like every landing setting only the owner changes that. The lander then lands that head whatever else is missing or fails. An override goes ahead of the landings that wait for evidence, and waits only for a merge that is under way. It is answered once. Either it lands, and `evt.lander.landed` is marked as an override, with who asked, the reason and each prerequisite that did not hold. Or it is refused, with the reason, in the reply to the operator and in the override's record: the head has moved, or git cannot merge that head onto current `main`. A refused override is spent, and the operator sends a new one. An override sets the evidence aside and nothing else. It changes no setting, so the next change is under the rules again. What landed by an override is still proven before it is installed: **deploy** rolls a version only when it has built and passed its release tests at the landed commit. Only deploy's own way out, `roll`, sets that aside, as a second step with a record of its own. A merge by the owner's own hand is not its to refuse: it records it as `evt.lander.landed`, marked as the owner's. |
| **Way out** | What can stall: a prerequisite that cannot be met, such as a gate that cannot run, a reviewer family that is away or a defect in a check; an ask that stays in the queue for a head that is gone; a landing marked as under way that will not finish. `merge PR HEAD` (override a constraint): the override of the Guarantees. `drop PR HEAD` (rewrite a record): one ask leaves the queue. It is named as `hgl-ai land pending` lists it: the pull request, the head that the ask was made for and the revision of its entry. The lander matches the entry, and not the pull request as it is now: the head may have moved on since, and an ask for a head that is gone is what this way is for. Only `merge` checks the head against the pull request. The lander takes a `drop` in the order of its landings, and it gives up a push of its own that gets no answer, so no merge of its own is running then. An ask marked as under way is first settled against git, as the Guarantees have it: the mark is moved, so no push that was sent can still arrive, and `main` is read. Where `main` holds the merge the ask is recorded as landed. Otherwise it is dropped, and not tried again. |
| **Never** | Lands on evidence about another commit. Reads a setting from a place an agent can write. Takes an override from a seat. Does what follows a landing. |

### forge adaptor

| | |
| --- | --- |
| **Job** | Translates between the hub and the forge. |
| **Owns** | Every write through the forge API. `evt.forge.issue`, `evt.forge.pr`, `evt.forge.comment`, `evt.forge.review`. |
| **Offers** | `req.forge.write` (open an issue, comment, label), each with a key so it happens once. It is for a write that records no event. |
| **Reads** | The events it records: `evt.roles.*` (on `ready` it opens or updates the pull request; a sign-off is posted as a review at its head), `evt.coordinator.decision`, `evt.lander.*`, `evt.builder.built`, `evt.tester.verdict`, `evt.owner.answer`, `evt.rules.changed`, and `doc.rules` at the revision it names (a commit of the document as it stood then), every unit's `evt.<unit>.override`. The forge's webhooks. |
| **Guarantees** | Each event is recorded once. Forge events arrive in order for each issue and pull request, at least once. No contract of its names a forge product. When a task lands or closes, its branch and its probe branches are deleted. A label that lowers a change's risk tier is written only at the owner's word. An override is recorded on the issue or the pull request that it is about, and one that is about neither beside the revisions of the rules document. |
| **Way out** | What can stall: a record that the forge refuses each time, which holds back the records behind it for that issue or pull request; a webhook that was lost, so the hub lacks a fact of the forge. `skip` (every service has it): that one record is set aside, and the next go on. It is not lost and it is still owed, the record of an override and a revision of the rules document as any other: it shows as set aside until `unskip` gives it again and it is written. `unskip` writes the record in its place. Where that place takes no write any more, such as a pull request that is gone, the adaptor writes it beside the revisions of the rules document, whole, with its place named. So every record that was set aside has an end. After a revision of the rules document that is written late, the adaptor records the current revision once more, so the last commit is the document as it stands. `read REPO N` (rewrite a record): it reads the issue or the pull request on the forge and publishes its state again as events. The command group is `hgl-ai forge`. |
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
| **Guarantees** | On each tick of its schedule, one stall for each thing that is past its limit: a pull request that waits, ready work that has no worker though the count and the limits have room, a worker that is still bound after its task is over, an unread inbox, a disk that is filling, a schedule that did not run, a restart hold that was not cleared, a host that was stopped for a reboot and not rebooted, a seat that waits on a build or a test run that was not run, a record that the forge adaptor set aside and has not written. So the scheduler is watched too. |
| **Never** | Acts on a stall. Keeps a limit in its code. |

### usage

| | |
| --- | --- |
| **Job** | Counts what each account has left and what work costs. |
| **Owns** | `doc.usage.account.<id>` (left, reset time, forecast, and the hosts that hold its login). `doc.usage.cost.<repo>.<pr>`. `doc.usage.model.<account>.<model>` (the record of a model on an account: what its work cost, the findings against it, its failures). `evt.usage.spent`. |
| **Offers** | The documents. Command: `hgl-ai usage`. |
| **Reads** | `evt.roles.run` (a run's usage), `evt.bridge.account` (what a login has left), `evt.roles.receipt` (rounds of review), `evt.roles.escaped`, `evt.bridge.turn` (failures, a spent allowance), `evt.lander.landed`. |
| **Guarantees** | Every figure is counted from events. A worker is gone when its task is over, so the record that `design/` keeps for a seat (seats 2) is kept for the account and the model that did the work. |
| **Way out** | What can stall: a figure that says an account is spent when it is not, or a reset time that is wrong, so the bridge and the coordinator keep work off it. `rewrite ACCOUNT` (rewrite a record): what is left and the reset time are set as the operator gives them, marked as the operator's. They hold until that reset time: a reading of that login before it is recorded and does not replace them. They have the place of the override's record in the hub's stream, so an earlier reading that is given again later (`unskip`) does not replace them either. Which accounts are used, and in what order, are rows of the rules document. |
| **Never** | Stops a turn or chooses an account. The bridge and the coordinator read its documents and apply the rules. |

## Owner channel

### owner

| | |
| --- | --- |
| **Job** | Holds the owner's words: questions, answers and threads. |
| **Owns** | `doc.owner.thread.<id>`. `evt.owner.answer`, `evt.owner.said`. The notes that carry the owner's words to a seat. |
| **Offers** | `req.owner.answer` (from a face, or from the operator's command line, marked as relayed). Command: `hgl-ai thread`. |
| **Reads** | `evt.roles.question`. `doc.rules` (which seat a conversation goes to). |
| **Guarantees** | Only this unit states the owner's words, and only when they came through a face that proved who the owner is, or through the operator, marked as relayed by the operator. A question becomes one thread, with its options and its suggestion. An answer is recorded once, on its thread. |
| **Way out** | What can stall: a question that stays open on a change and that nothing will answer, because it was asked twice, was overtaken, or its asker is gone. `close THREAD` (rewrite a record): the thread is closed with no answer, marked as closed by the operator. It states no word of the owner: an answer is relayed, and never written by a way out. The command group is `hgl-ai thread`. |
| **Never** | Decides for the owner. |

### notifier

| | |
| --- | --- |
| **Job** | Tells the owner what happened. |
| **Owns** | `doc.notifier.item.<id>` (what was sent, and whether it arrived). `doc.notifier.report` (the latest status report). The delivery by push and email. |
| **Offers** | Nothing to call: no unit that publishes knows of it. |
| **Reads** | `evt.roles.question`, `evt.watcher.stall`, `evt.lander.landed`, `evt.deploy.rolled_back`, every unit's `evt.<unit>.override`, `evt.scheduler.tick` (digest, report), `doc.state.*`, `doc.rules` (which events are urgent). |
| **Guarantees** | An urgent item reaches the owner at once, or shows as not delivered and is tried again. A stall is pushed when it is still there on a later tick. The rest arrive in the digest. Every override reaches the owner: at once where a row of the rules document makes it urgent, and otherwise in the digest and in the report, which counts them by unit and way. An item that was set aside (`skip`) still reaches the owner: the next report names it as set aside, by its id and its kind. `unskip` sends it whole. |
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
| **Job** | Delivers each note to its seat by starting a turn. Sets up a worker when it is bound and clears it with its task. Starts, stops and hands over seats. |
| **Owns** | `evt.bridge.seat` (idle, busy, waiting, held, stopped, limited, off, and for a worker bound and cleared; a worker's names its task and its binding: the number, the account and the model; held names the hold and the revision of the rules document it acts on). `evt.bridge.drain` (the host, the restart hold, the boot; stopped, or not stopped because the hold was cleared first). `evt.bridge.turn` (started, ended, failed, with the note and the ending). `evt.bridge.account` (what each login on the host has left). `doc.bridge.note.<id>` (what became of a note: the seat that it was moved to, and its end, which is a turn or a drop). `doc.bridge.seat.<seat>` (what a seat has in hand: the turn of it that runs, and what its turns asked for and have no answer to; for a worker also its bindings, each with its number, its host, its account, its model, its session and the step that decided it, the notes of its turns that are over, and whether it was cleared). The `moved` note, which is no role's: it names a note in its envelope and has no body. |
| **Offers** | Takes `note.<seat>` for the control seats of its host and for the workers that are bound there, the builder's `build` note and the tester's `test` note among them. `req.bridge.run` (end a run or a wait, or let a run go on to a new soft limit). `req.bridge.bind` (a worker, the number of the binding, its account, its model and its host, and the step that decided it: the bridge of that host writes the binding and takes the worker's notes). Command: `hgl-ai bridge status`, which lists the seats, each worker with its task, its account and its model, and each note that waits, with the seat that it waits at and the revision of its document, or that it has none. It reads the hub, so it lists them also where a seat's own bridge is away. |
| **Reads** | `doc.rules` (the control seats and their roles, holds, the controller's text rules), `doc.usage.account.*`, `evt.scheduler.tick`. For a role that asks, a document: `doc.state.*`, `doc.rules`, `doc.owner.thread.*`, `doc.builder.build.*`, `doc.tester.run.*`. Runs: `roles turn`; a seat adaptor's `usage` and `forget`; **tree**, for an override (`tree remove`, `tree set-branch`). A note that an override moves or drops, fetched from the hub by its id. |
| **Guarantees** | A note goes to one turn, or stays. Before the bridge starts a note's turn it writes that end in `doc.bridge.note.<id>`: this turn. A drop by an override is written there too, and so is the seat that a note was moved to, by the bridge that takes the override. Every write is the kit's put-if-revision. The write that starts a turn is made only where the document is not there yet, or for a note that was moved at the revision that the bridge read. So a note has one end, a turn or a drop, whichever bridge writes first. The write of an override is made at the revision that the request names, which is the one that the operator read, and where the request says that there was no document, only where there is still none. The bridge does not read the revision for it again. So an override that was sent for a note at one seat does nothing once the note was moved, was dropped or has started its turn: the document is at another revision, the bridge refuses, and the operator reads again. The document keeps the request of every override that wrote it. So a request that is asked again finds its own write, whatever was written since, and is answered with what was done. One that was dropped starts no turn, on any host and after any restart: its bridge finds the document and acknowledges the note with no turn. One that was moved starts a turn only at the seat that the document names. One whose turn has started is not dropped and not moved. Each seat has one document, `doc.bridge.seat.<seat>`, under its name. Before the bridge starts any turn of a seat, whatever note or override starts it, it writes that turn there, and it writes the turn's end there too, each by the kit's put-if-revision at the revision that it read. It writes there first and the note's end second. Where the second write is refused, or the start is cut short between the two, no turn ran: the bridge takes the first write back, at once or when it starts again, and the note is as its own document has it. It publishes a turn's end before it writes it there, so the document shows no turn as over whose end is not on the hub. The document also lists what the seat's turns asked for and what a note is to answer: a build, a test run, a debug, tests, a question to the owner. The bridge sends each of these, and it writes the ask there before it sends it. The note that answers an ask names it, and the ask leaves the list when its answer starts a turn. A worker's document is the worker's, on whichever host it is bound, and it is there only by the coordinator's word. `req.bridge.bind` names the worker, the number of the binding, its account, its model and its host, and the step that decided it. The bridge of that host writes the binding in the document, at the revision that it read, and only where the number is the next one. It refuses while the document shows a turn that runs, which the reply names. So a turn that starts and a bind cannot both be written: the second finds the revision moved and reads again. A bind that is asked again for the same step is answered done. From that write on the worker is that host's. Its bridge takes the notes for the worker's name, and starts each turn in the session of that binding, in the task's tree. A bridge starts a turn of a worker only under a binding that names its own host and that is the one in force, and the write that starts the turn checks that. So the bridge of the host before starts no turn of the worker again. It has the seat adaptor forget the session of the binding that ended, and the task's place on its host stays until the task is over. A new binding ends nothing else. The list of asks is the worker's, and the answer to one is a note for the worker's name: it starts a turn under the binding in force, as a note that waited does. So a worker that is bound again loses its session and no note. Nothing is moved, nothing is barred, and nothing is left at a host that the worker has left. The first turn of a binding has no session to continue. Its turn request says so, and carries the notes of the worker's earlier turns, which the bridge fetches from the hub by the ids that the document lists. It names each one that the hub no longer holds. The bind is taken by the bridge of the host that it names, since that host is to run the worker. It writes over a turn that the document shows only where the request says so (`--over`), for a turn on a host whose bridge does not answer. When the task is over, the worker's `landed` or `closed` note starts the turn that clears it: the role runs no model and has **tree** remove the task's place on that host. The bridge then has the seat adaptor forget the session, writes the worker cleared and publishes that. A worker that was cleared starts no turn. A note that comes for it after that is ended by its bridge as a drop, which names the clearing, so no note waits for a worker that is gone. Its document stays, marked, so a bind that is asked again finds its answer, and only a bind with the next number binds that name again, for a later debug or a later ask for tests. A note is acknowledged when the turn's end, clean or failed, is published. A turn that dies is reported with its ending. A bridge that starts and finds a note whose turn it had started and not ended reports that turn as failed (restart) and does not start it again: the coordinator decides. Under a hold, a seat is reported held when its turn has ended. While the rules document carries a hold that covers a seat, by its name, its role, its task, its account or its host, the bridge starts no turn for it, also after the bridge or the host has restarted. A host has one bridge, which starts every turn there. It reads the revisions of the rules document in order, so it sees every restart hold on its host, and it answers each with one `evt.bridge.drain`. Stopped: every seat of the host was held under the hold. From that step it starts no turn on that host for the rest of that boot, whatever the rules document says later and also if the bridge itself restarts, and it reports its seats stopped. Not stopped: it read the clear of the hold first, and it goes on as before. One unit both answers and starts turns, so no clear of the hold can fall between a stopped answer and a turn. While a seat waits on a build or a test run that it asked for, the bridge starts no other turn in that task's tree: a note for that task stays until the note of the build or the run has come. The wait also ends with the task's own `landed` or `closed` note, and when `req.bridge.run` ends it. A hand-over to a new version loses no note and no running turn. The turn request it gives **roles** carries the note, the seat and its role, for a worker its binding, and for the controller role the controller's text rules at the current revision. It publishes what a role hands it and nothing else, apart from the `moved` note of an override, under its own hub identity, stamped with the seat and the role, and for a worker with the account and the model of its binding, none of which the model can set. A worker's Ready also names the family of every binding that the worker has had, from its document, so a review's independence is checked against all who wrote the change. It checks the role, since the hub cannot: it refuses a kind or a request that the role of that seat may not send. A receipt is a reviewer's, a sign-off is the architect's, and `req.rules.set`, `req.bridge.run`, `req.builder.again` and `req.tester.again` are the controller's only. It sends `req.<unit>.override` for no role. |
| **Way out** | What can stall: a hold or a spent allowance that keeps back one note that must go, such as the `landed` note that clears a worker and its task's place; a note whose turn can never start, or one that would start a wrong turn; a Ready that is held back by a release test or a check that is itself at fault; a tree that is stale or stands at the wrong branch. A way that names a note takes the revision of the note's document as `hgl-ai bridge status` listed it (`--at REVISION`, or `--at none` for a note that has no document yet), and the bridge writes at that revision only. `deliver NOTE` (bypass a control): the turn of that one note starts though the seat is held or limited. `ready TASK HEAD` (bypass a control): the bridge starts a turn in which the role publishes Ready for that head though no `test` note said pass, as the [roles](#roles) card has it. Neither starts a turn after a stopped answer, in that boot, nor a turn of a worker on a host that its binding does not name. `tree remove TREE` and `tree set-branch TREE BRANCH` (rewrite a record): the bridge runs **tree** on its host for the operator. `drop NOTE` (rewrite a record): a note that waits is given up. The bridge writes that as the note's end, so the note starts no turn, now or later. The note is kept whole as a message that was set aside (`doc.<unit>.aside.<id>`), and the record names it. It is not owed, since the note was given up, and `unskip` refuses it. A note that the hub no longer holds is dropped in the same way, by its id and the revision of its document, and nothing is kept of it. `move NOTE SEAT` (rewrite an envelope): a note that waits goes to the seat that the operator names. The bridge writes that seat in the note's document, and sends the seat a `moved` note, which names the first note in its envelope and has no body. It is the one note that a bridge writes, and it states nothing. The bridge that receives it reads `doc.bridge.note.<id>`, which must name this seat, fetches the first note from the hub, and starts the turn with it. It writes that turn as the note's end at the revision that it read. The bridge of the first seat leaves a moved note unacknowledged until the document shows its end, so the hub keeps it until then. So the turn has the first note itself: its body, its task, its head and its writer, which is the sender that the hub checked when the note was first sent. Nothing about the first note is taken from a bridge's copy, so by a move a bridge chooses the seat and nothing more. A note that was moved and still waits can be moved again, or dropped: the request names the first note at the revision that its document has after the move, and its document then names the new seat. A `drop` or a `move` that the operator sent before that move names the revision before it, and is refused. The `moved` note is keyed by the id of the override's request, so a move that was cut short is finished once when it is asked again. A note of the coordinator is not moved. Which seat has a step is the coordinator's decision: its note is dropped and `step` decides again, so the decision names the seat that has the work. `move` is for a note whose writer does not choose a seat again: a role's, the owner's, a builder's or a tester's. A note for a worker needs no move when the worker is bound again: it waits under the worker's name. `drop` and `move` need the hub only, and not the seat's host. So where the seat's own bridge is away, or no bridge serves the seat, another bridge takes the request, and the write is the same. A wait that will not end needs no override: `req.bridge.run` ends it. |
| **Never** | Reads a note's body. Decides who does what. Holds role logic: no branches, no prompts, no forge work. |

### roles

| | |
| --- | --- |
| **Job** | Runs one turn: prepares the task, runs the seat, checks and files the result. |
| **Owns** | `evt.roles.ready`, `evt.roles.receipt`, `evt.roles.blocked`, `evt.roles.done`, `evt.roles.signoff` (the architect's, at one head), `evt.roles.run`, `evt.roles.question`, `evt.roles.limit` (a run passed its soft limit), `evt.roles.escaped` (triage traced a defect to a landed change), `evt.roles.asked` (a role asks for a debug of one build or test run, or for tests of one build; it names no seat). The note kinds and their bodies. The skills the agents read: the `hgl-ai` command, and how to build, how to test and how to debug. |
| **Offers** | Command: `roles turn` (turn request in; checked messages and a turn result out). The agents' commands: `hgl-ai note send`, `hgl-ai ask`. An agent asks for a debug or for tests with `hgl-ai note send --kind debug` or `--kind write-tests`, which names the build, or for a debug of a test run that run, and no seat. A command of another unit that an agent types, such as `hgl-ai build run` or `hgl-ai test run`, reaches the hub through the role and its bridge. |
| **Reads** | The turn request: the note, the seat and its role, for a worker its binding (the account, the model, and the session to continue, or on a binding's first turn the notes of the turns before it), and for the controller role the controller's text rules. Runs: **tree**, **cap**, a **seat adaptor**. Through its bridge: `req.builder.run`, `req.builder.log`, `req.tester.run`, `req.tester.log`, `req.forge.write`; for the controller role also `req.rules.set`, `req.bridge.run`, `req.builder.again` and `req.tester.again`; and, for an agent's commands such as `hgl-ai status` and `hgl-ai thread list`, the documents `doc.state.*`, `doc.rules`, `doc.owner.thread.*`, `doc.builder.build.*` and `doc.tester.run.*`. Git push to the forge. |
| **Guarantees** | What a tool can set, the tool sets: sender, task, head. Only a checked message goes to the bridge. A worker's turn continues the session of its binding, in the task's tree, so nothing is prepared twice, and a reviewer keeps what it read from one round to the next. The first turn of a binding starts a new session from what is on record: the issue, the pushed branch and the notes of the worker's earlier turns. On a host that holds the task's tree the role leaves the tree as it stands, and tells the model what in it is not pushed. On a host that does not, it has **tree** make the tree at the pushed head. So an account that runs out costs the session and nothing that was pushed. A reviewer reads a copy at the exact head that its note names, and never the tree that the implementor works in. No agent runs a compiler or a test in its turn: a build goes through the builder and a test through the tester. By default the builder is the one on the seat's own host, and an agent that wants another platform or host says so. A custom build is the one exception: it goes to the builder of the build that it names. The tester places the tests: on that host, or on one that has what they ask for. Ready is published only when the tree is clean, the head is pushed and the tester's `test` note says that the release tests passed on a `ready` build at that head. Only the role asks for a `ready` build, when the agent says the work is done. A build that an agent asks for is `iterate` or custom, and a test run that it asks for is custom: the summary goes to the model, and a pass publishes nothing. No turn waits on a build or a test run: the builder's or the tester's note starts the next turn. A debugger and a test writer work in a copy of the built tree, which **tree** makes. Each may change code there, and has it built and tested as any role does. Only a debugger runs a built program itself, under the platform's debugger and **cap**. Neither pushes to the task's branch. Each sends a `report` note to the seat that asked: a debugger the cause and the change it proposes, a test writer its tests, on a probe branch, and what they showed. A receipt names one head. In the turn that a `landed` or a `closed` note starts at a worker the role runs no model: it has **tree** remove the task's place on that host, and the bridge then clears the worker. The agent holds no forge credential and no hub credential. |
| **Way out** | What can stall: a Ready that is held back by a release test or a check that is itself at fault. **roles** is a command, so its way out is reached through the bridge that runs it: `hgl-ai bridge override ready TASK HEAD`. In that turn the role checks that the tree is clean and that the head is pushed, runs no model, and publishes Ready for that head, marked as an override. Ready is the role's own statement that the work is done, and the role still makes it. The pass that Ready rests on is the tester's, and nothing states it: the mark says that it was set aside. |
| **Never** | Merges. Builds or tests code itself. Speaks to the hub. |

### seat adaptors

One unit for each vendor, one card.

| | |
| --- | --- |
| **Job** | Runs one vendor's model once, behind one interface. |
| **Owns** | Nothing on the hub. |
| **Offers** | Commands: `run` (a prompt in a worktree, under the login of the account and with the model that the request names, in a new or a continued session; lines out: started, usage, limit, and the result with its session), `usage` (what the account has left) and `forget` (a session: what the vendor's CLI kept for it is removed). |
| **Reads** | The vendor's CLI. |
| **Guarantees** | Every vendor gives the same shapes. A spent allowance, a refusal and a crash are told apart. The account and the model come with each run, so one adaptor on a host serves every control seat and every worker of its vendor. A session that was forgotten cannot be continued. |
| **Never** | Touches the hub or the forge. Keeps anything of a seat: a session is the vendor's, under the account's login, and the result names it. |

### tree

| | |
| --- | --- |
| **Job** | Keeps the one place of each task on a host: its tree, where it is worked and where it is built, and all that the task leaves there. |
| **Owns** | A host's task places: each task's tree and its copies, with the build output in them, and what the task's builds, test runs and workers leave on that host. |
| **Offers** | Commands: `hgl-ai tree make`, `copy`, `record`, `list`, `remove`, `set-branch`. |
| **Reads** | Git. |
| **Guarantees** | Everything that a task has on a host is in one place, named by the task (`hgl-ai#2734`) and by nothing else: not by a seat, an account or the builder. The place has the same name on every host that holds one. In it are the task's tree, the copies of that tree, the build output, the output and the logs of the task's builds and test runs on that host, and the scratch files of its workers. The task's implementor, its reviewers and its gate's builds share it (the owner, 2026-12-19). A task has one tree on a host. Where the task's implementor is bound on that host, the tree is the checkout that the role works in, and the builds that the role asks for run in it as it stands. So the code is checked out once and is built where it is worked. On any other host the tree is the checkout that the builder builds in. Every tree of a repository on a host shares one store of git objects. A tree keeps its build output from one build to the next, so the compiler builds again only what changed. Before a build of a role's tree, the builder has **tree** record the tree as it stands as a commit, kept under the build's id. That moves no branch and changes no file. So what a build was made from can be copied later, also where it held edits that were not committed and where the tree has since moved on. The record is not the task's work: it goes when the tree goes, and holds no tree back. A copy is a second tree of a task on a host, in the task's place, made for one named purpose that must not disturb the first: a review at one exact commit, a debug, a test that changes code, or the builds of commits that a role's tree does not stand at, such as a gate's merge. A copy is made at a commit, from the git objects that it shares, so a turn that is working in the tree does not touch it. A reviewer reads such a copy and never the tree. So it sees the exact pushed head, with no edit that is not committed, and it holds the implementor back in nothing. The reviewer has one copy, kept from round to round and put at each new head. Where the reviewer is bound on another host than the implementor, that host holds a place of the task under the same name, with the copy in it. A copy that is to be built starts from the build output that the last finished build left in the tree, never from a build that is running, and where the file system can share files it costs only what it changes. What is done in a copy reaches neither the task's tree nor its build output. The builder keeps one copy for a task's gates on a host. So a change is built in at most two trees there, and in the second only on the host where it is worked, and only when the work of the `ready` build cannot answer the gate. A debug and a test that changes code add a copy each, for as long as they last. A tree has one user at a time. A role's tree is used by its turns and by the builds that the role asked for. The bridge keeps those apart in the flow: it starts no turn in a tree while its seat waits for a build. **tree** holds the line in every other case: `tree make` takes a tree for one user, and refuses a second while the first has it. The builder's tree and each copy have one user. The one that made a copy has it removed when its purpose ends, and that removes the copy only. A worker that is bound again on the same host has the tree as the binding before left it. When the task is over its place is removed whole, on each host: in the turn that a `landed` or `closed` note starts at a worker there, and by the builder and the tester on their hosts. Whoever asks first removes it, and a later ask finds it gone. A place is removed only after its task landed or closed, and never with commits that are not on the forge. Nothing of a task is kept on a host under another name, so nothing of it stays there after that. For a build of `main` itself, an artifact or a release, **tree** keeps one place of each repository on a build host, with its tree and its build output. |
| **Way out** | What can stall: a place that stays after its task is over, because the note that would have cleared it started no turn; a tree that stands at the wrong branch. **tree** is a command, so its way out is reached through the service that runs it on that host: the bridge (`tree remove`, `tree set-branch`), or for a tree that the builder made, the builder (`tree remove`). By an override a tree, with the rest of its task's place, is removed though no `landed` or `closed` note cleared it. No work is lost by it: where the tree holds work that is not on the forge, **tree** first saves it on the host, outside the place, and the override's record says where. `tree set-branch` is refused on a tree that is not clean. Neither is done while a turn or a build has the tree: **tree** gives a tree to one user at a time. |
| **Never** | Decides when a task is over. Builds. |

### cap

| | |
| --- | --- |
| **Job** | Runs a command under memory and time limits and a sandbox. |
| **Owns** | Nothing. |
| **Offers** | Command: `hgl-ai cap SIZE --time DUR -- CMD`. One line when a soft limit is passed. One result line that names the limit hit and the peak. |
| **Reads** | The operating system's limits and sandbox. |
| **Guarantees** | A soft limit warns and the run goes on. The whole process tree stops at the hard limit. A role, the builder and the tester each run under it, with limits of their own. The one that runs it names what the run may write. For a worker's run that is its task's place on the host, and nothing of another task. |
| **Never** | Raises a limit by itself. |

### builder

| | |
| --- | --- |
| **Job** | Builds one tree and says whether it built. When the code builds, its job is over. |
| **Owns** | `evt.builder.built` (a build's result: built or failed). `evt.builder.not_run` (the build, its reason). Notes to seats: `build` (the summary of a build that the seat asked for). `doc.builder.build.<id>`. Logs. Artifacts: what each build that passed made, kept by build. |
| **Offers** | `req.builder.run` (a commit, or for a role its task's tree as it stands; purpose: iterate, ready, gate, custom, release, artifact; a platform or a host, where the asker wants one; what is to be tested once it has built), `req.builder.again` (a build that was not run, or one whose work was replaced), `req.builder.log` (a byte range; the reply carries the bytes). Commands: `hgl-ai build run`, `again`, `status`, `log`, `list`, `speed`. The build recipe file, `units/<unit>/recipe.toml`. A build's artifacts, to fetch by build. |
| **Reads** | Git fetch from the forge. `evt.lander.landed` (to build the artifact of each landed unit and to take each landed recipe). `evt.coordinator.decision` (a task is over: to give up its place on the builder's host, and its artifacts). Runs: **checks**, **tree**, **cap**. |
| **Guarantees** | It compiles and packs, and it runs no test. The steps of the build recipe are **checks**, format, lint, compile and pack, and "it built" means that all of them passed. It builds the unit, its test programs and its packages. The artifacts carry all that a test needs: the unit, its test programs, its release test recipe and its test scripts. For **deploy** that takes in the rehearsal's recipe and what it runs with. Every build that a role wants goes through a builder (builder 1). It runs on the builder of the role's own host, in the task's tree, unless the role names another platform or host. A build for a gate, a release or an artifact is of a commit, on a builder of each platform asked: the lander asks for a gate, the release unit for a release, and `evt.lander.landed` names each unit and its platforms for an artifact. A gate goes first to a builder that holds the task's tree. The builder makes no checkout of its own: **tree** keeps every tree, with its build output. A role's build runs in the role's tree as it stands. The builder first has **tree** record that state as a commit, and the build's result names it. A gate's build runs in the task's tree on a host where the task is not worked. On the host where the task is worked it runs in the one copy kept for the task's gates, and only where the work of the `ready` build cannot be used. An artifact or a release is built in the repository's tree of `main`. So a build compiles only what changed since the last build there. Every step runs under a cap. Every build that runs ends in `evt.builder.built`, which says built or failed and names what was built, the recipe, the platform and the build. For a gate, a release or an artifact that is one commit and the `main` it was merged onto. For a `ready` build it is the pushed head as the task's tree stands at it, with no merge: it counts for Ready and for no gate. For an `iterate` or a custom build on the role's own host it is the tree as it stood, by the commit recorded of it. On another host it is a commit that the role has pushed: its head, or for a reviewer's tests its probe branch. Either way it counts for no change. The work of a build is used again only when everything the unit's build reads is the same: the unit's merged tree, the contracts it names, the kit commit, the recipe, the platform, the toolchain and the steps that were skipped. For the release unit it is also the artifact of each unit that it packs, by the build that made it. The release unit packs each unit at the version that the tree asked about holds. It takes the complete artifact of that version and never one that was made without a step, and the result names the build of each. A result from such work is still stated for the commit and the `main` that were asked about, and it names the build whose work it states: the one that did the work, and never one that only stated it again. Work that `fresh` replaced is the exception. The builder's first step for that override is a write on the record of the build that did the earlier work, `doc.builder.build.<id>`: the work is replaced, and by which build. From that write on the builder holds the fresh work in place of the earlier for those inputs. The earlier answers no ask. An ask for the same inputs waits for the fresh build, or is built itself where the fresh build was not run. And every result that states the earlier work counts for nothing wherever it is read, whichever head, `main` or asker it was stated for and whenever it arrives. A verdict on its artifacts goes with it. The new result names the build whose work it replaces. No earlier result is changed. The fresh result is stated for one asker, and the replaced work may have been stated for others: a gate's work is stated again for the landed unit's artifact. So a reader does not learn of a replacement from the results that it reads, and the record is where it is read. The three that act on a result read the record of the build that did its work first, in the step in which they act: the lander before it merges, deploy before it asks for a rehearsal and before it rolls, and the release unit before it publishes, for its own build and for the build of each artifact in its packages. Where the record says replaced, the result is missing for that reader, and it asks again: the lander with a new gate ask, the release unit with a new release build, and deploy with `req.builder.again`. A build whose work was replaced is asked again as one that was not run is. The builder then answers as for any ask of those inputs, for the same commit, `main`, purpose and asker: from the fresh work, built or failed, or by a build of its own where the fresh build was not run. The compile cache for third-party packages is shared by the trees of a builder. It is keyed by a fingerprint of all that changes its output: package, version, features, target, profile and compiler. A custom build compiles and packs a role's own tests against the artifacts of the build they are for, and does not build the unit again. It goes to the builder that made that build, whatever host the role is on, so it has that build's artifacts and output at hand and compiles only the tests (builder 13). Where that builder no longer holds them, the custom build is cold: it fetches the artifacts and compiles against them, and its summary says so. The artifacts are the named build's own, kept by build. Build output in a tree or a copy is only a head start for the compiler, whichever build left it. `evt.builder.built` passes on what is to be tested once the code has built: the unit's release test recipe after a `ready`, a gate, a release or an artifact build, the tests the role named after any other, and nothing where the role named none. Every build that a role asked for, and that runs, ends in a note to that seat: the builder's `build` note with the summary where the build failed or nothing is to be tested, and otherwise the tester's `test` note. One case waits longer. Where the code built and the tester's run was not run, no note has come yet: the run ends in `evt.tester.not_run`, it is asked again (`req.tester.again`), and the `test` note of that run is the one that starts the seat's next turn. A build that cannot run is the one exception (builder 8): it ends in `evt.builder.not_run` with the reason, with no result and no note, so nothing goes to the author. A seat that asked for it keeps waiting. Asked again (`req.builder.again`), a build that was not run runs for the same commit or tree, the same purpose and the same asker as the first, and ends as any build does. The builder takes a role's tree through **tree**, which gives a tree to one user at a time. So where a turn has the tree by then, because the seat's wait was ended, the build is not run again and says so, and the role asks for a new build in that turn. No build runs in a tree under a turn. No build ends in silence. A step that a recipe records as left out, a package's or a release target's, is skipped only where the recipe on the `main` of that build has the record too. The summary is a few lines. Build output lives in a tree and goes with it. The log of a task's build is kept in the task's place on the builder's host and goes with it as well, and a build's record and its result are on the hub and stay. Artifacts are packed out of the tree and kept by the builder. When a change lands, the builder first keeps the landed unit's artifact, by its version and by the build that made it, from the gate's work where the tree is the same, for as long as **deploy** may install it or roll back to it. When the task is over it then has **tree** remove the task's place on its host, where a worker's turn has not removed it already, and drops the task's other artifacts. A debug of a failed build works in a copy of the tree that the build ran in, put at the commit that the build names. For a role's build that is the commit recorded of the tree as it stood, so an edit that was not committed is in the copy. |
| **Way out** | What can stall: a build that will not end; a failure that came from the host and not from the code, which the same inputs would give back; a step of the recipe, such as a check, that is itself at fault and leaves a landed unit with no artifact; a landed recipe that was not taken. `end BUILD` (rewrite a record): the builder that runs the build stops it and ends it as not run, with the reason, and its tree is free. Only that builder can. Where it does not answer, the outcome is not known and nothing is refused: it may have ended the build while the reply was lost, or it may not have had the request. The operator asks again under the same id, or restarts that host (`hgl-ai restart HOST`): a builder that starts ends as not run each build that it had started and not ended. An `end` that is asked for a build which has ended ends nothing. It is answered with what became of the build: done where the build ended as not run, by this request or by the restart, and refused where it ended with a result. `fresh BUILD` (bypass a control): it builds again though it holds work for the same inputs. It names a build, and the builder builds again what that build's result states, for the same commit and `main` or the same tree, the same purpose and the same asker. The new result is the builder's own. It is refused where the work that the named build states was already replaced, and the operator then names the newer build. A fresh build that was not run is asked again (`req.builder.again`), as any is. The earlier work is replaced from the override on, as the Guarantees have it, and the fresh result is the one that counts, built or failed. `without BUILD STEP` (override a constraint), for an artifact build only: the artifact of a landed unit is built again without one named step of its recipe. The result names the step that was left out and is marked. It is no proof. A marked artifact is kept apart from the unit's complete one, though both can be of one version and one platform: it is given only to an ask that names its build. So nothing takes it by the rules: deploy does not roll it and the release unit does not pack it. A rehearsal names each build of its set, so it runs a marked artifact where a host has one. Its verdict names that build and is no proof of that unit. Deploy's own way out, `roll`, can install it while the step is at fault, by naming that build. A `ready` or a gate build has no such way: those are the bridge's `ready` and the lander's `merge`. `recipe UNIT` (rewrite a record): it takes the unit's recipe from current `main` now. `tree remove TREE`, for a tree that it made. The command group is `hgl-ai build`. |
| **Never** | Runs a test. Decides a landing. Is run by a model. |

### tester

| | |
| --- | --- |
| **Job** | Tests what was built, on its artifacts, and states the result. |
| **Owns** | `evt.tester.verdict` (release tests of one build, or the rehearsal of one release set: passed or failed). `evt.tester.not_run` (the run, its reason). Notes to seats: `test` (the summary of a test run that the seat asked for, or that followed a build it asked for). `doc.tester.run.<id>`. Logs. |
| **Offers** | `req.tester.run` (what to test: a build, or for a rehearsal a release set, which names each unit at its version by the builds that made its artifact, one for each platform that the set is to run on, and the build of **deploy** whose artifact carries the rehearsal's recipe; what to run: named tests of the build's release test recipe, or the rehearsal; how many times), `req.tester.again` (a run that was not run, or one whose work was replaced), `req.tester.log` (a byte range; the reply carries the bytes). Commands: `hgl-ai test run`, `again`, `status`, `log`, `list`. The release test recipe file, `units/<unit>/tests.toml`. |
| **Reads** | `evt.builder.built` (a build that passed and says what is to be tested). `evt.coordinator.decision` (a task is over: to give up its place on the tester's host). The builder's artifacts, fetched by build. Runs: **cap**; **tree**, for a task's place. |
| **Guarantees** | It runs what a build made and compiles nothing. Its input is a build's artifacts, which carry the tests. It does not need the source that the build was made from. Testing is of two kinds. **Release testing** follows a required recipe, whole: the unit's `tests.toml` after a `ready`, a gate, a release or an artifact build that passed, and the rehearsal's recipe for a release set. That recipe is **deploy**'s own. The builder packs it into deploy's artifact with what it needs, as it packs every unit's tests, and the request names the build of deploy to take it from. That is the version of deploy in the set, so a roll of deploy itself is rehearsed under its own new recipe. The tester fetches each artifact by the build that the request names and needs nothing else. It ends in a verdict. **Custom testing** is what a role asks for while it works: tests of its own that a custom build packed, which are scripts or programs compiled against the unit's artifacts, or named tests of the release recipe, each run as many times as asked. It ends in a summary for that seat only. It gives no verdict and counts for no change. A verdict names what it tested and the test recipe. For a unit that is the build and, through it, the commit, the `main` where the build has one, the build recipe and the platform. For a rehearsal it is the release set, each unit at its version and by the builds that were run, and the build of deploy that the recipe came from. Release tests of a `ready` build count for Ready and for no gate, as that build does. A unit's release tests on the same artifacts under the same test recipe are run once: asked about again, the tester states the verdict from the work it has, and that verdict names the run whose work it states. A run that `fresh` replaced is the exception. The tester's first step for that override is a write on the record of the run that did the earlier work, `doc.tester.run.<id>`: the work is replaced, and by which run. From that write on the tester holds the fresh run in place of the earlier for those artifacts and that recipe. The earlier answers no ask. An ask for them waits for the fresh run, or is run itself where the fresh run was not run. And every verdict that states the earlier work counts for nothing wherever it is read, whenever it arrives. The new verdict names the run whose work it replaces. No earlier verdict is changed. A reader learns of it as for a build ([builder](#builder)). A verdict names the run that did its work, and the lander, deploy and the release unit read that run's record, with the record of the build that was tested, in the step in which they act. A run whose work was replaced is asked again as one that was not run is (`req.tester.again`), and the tester answers as for any ask of those artifacts and that recipe: from the fresh run, or by a run of its own where the fresh run was not run. A rehearsal is never answered from earlier work. Each request for one is run, the night's tick and each roll alike, and a pass of an earlier night or roll counts for neither. It is run once for its request: a request that is delivered twice gives one run. Tests run on the platform that the artifacts were built for. The tester's instances are one unit: one of them takes each build to test, one that runs that platform and has what the test recipe asks for. Where none can, the tester says so, as a run that was not run. Its resources are its own. Its hosts, its caps and what a test step may use, such as a real hub, are the tester's settings and the test recipe's, not the builder's, and a test host need not be a build host. Every step runs under a cap. Every run that a role asked for, or that follows a build a role asked for, and that runs, ends in a `test` note to that seat with the summary. A run that cannot run ends in `evt.tester.not_run` with the reason, with no verdict and no note. Asked again (`req.tester.again`), a run that was not run runs for the same build, the same tests and the same asker. No run ends in silence. The summary is a few lines: pass or fail for each step, and the failing tests. A failed run's artifacts and log are kept while a debug of it is asked. What a task's runs leave on a test host, their output and their logs, is kept in the task's place there, under the task's name, and goes when the task is over. A verdict and the record of a run are on the hub and stay. |
| **Way out** | What can stall: a run that will not end; a verdict that came from the host, or from a test that fails by chance, which the same artifacts would give back. `end RUN` (rewrite a record): the tester that runs it stops it and ends it as not run, and only that tester can. Where it does not answer, the outcome is not known, and it is settled as for a build: the operator asks again under the same id, or restarts that host, and a tester that starts ends as not run each run that it had started and not ended. An `end` for a run which has ended is answered with what became of the run. `fresh RUN` (bypass a control): the tests are run again though it holds a verdict for the same artifacts and recipe. It names a run, and the tester runs again what that run's verdict states, for the same build, the same tests and the same asker. The new verdict is the tester's own. It is refused where the work that the named run states was already replaced. The earlier run is replaced from the override on, and the fresh verdict is the one that counts, passed or failed. No way out turns a verdict. The failed one stays as it was stated, and a landing that cannot have its pass is the lander's `merge`. The command group is `hgl-ai test`. |
| **Never** | Compiles or changes code. Decides a landing. Is run by a model. |

## Fleet operations

### deploy

| | |
| --- | --- |
| **Job** | Decides and applies which version of each unit runs on each host. |
| **Owns** | `doc.deploy.set` (the release set). `doc.deploy.host.<host>` (what is installed, by version and by build). `evt.deploy.rolled`, `evt.deploy.rolled_back`. The rehearsal's recipe, `units/deploy/rehearsal.toml`. |
| **Offers** | `req.deploy.roll`. Commands: `hgl-ai deploy status`, `rollback`; `hgl-ai restart HOST`. |
| **Reads** | `evt.lander.landed`, `evt.builder.built` (artifact), `evt.tester.verdict` (artifact, rehearsal), `evt.builder.not_run` (an artifact build it waits for), `evt.tester.not_run` (an artifact's tests or a rehearsal that it waits for), `evt.<unit>.up` (a service's version and the boot of its host), each unit's `unit.toml` (its platforms; what it provides and consumes), `doc.rules` (version pins; whether its restart hold is still there), `evt.scheduler.tick` (the nightly rehearsal; asking again for a build or a rehearsal that was not run), `evt.bridge.drain` (whether a host is stopped under its restart hold), `doc.builder.build.*` and `doc.tester.run.*` (whether the work under a proof was replaced). Asks: `req.tester.run` (rehearsal), `req.builder.again`, `req.tester.again`, `req.rules.set` (to set and clear a restart hold; the pin a roll-back leaves), `req.<unit>.health`. |
| **Guarantees** | A version is installed on a host only when it landed, it built and passed its release tests at the landed commit on that host's platform, and the rehearsal passed. For a change that landed by the rules that proof is the gate's work, stated again for the landed commit. For one that landed by an override it is the first proof. A proof holds only while the work under it does. A fresh attempt replaces work whichever asker it is stated for, so the fresh result of a gate's build is no artifact result, and deploy is not sent it. Before deploy asks for a rehearsal, and again before it rolls, it reads the record of the build and of the run that did the work under each proof. Where one says replaced, that proof is missing. Deploy does not roll, `hgl-ai deploy status` names the work that was replaced, and deploy asks again at its next tick for what was replaced: `req.builder.again` where a build's record says so, and `req.tester.again` where a run's does. A verdict whose build was replaced needs no ask of its own: the artifact's new result is tested as any is. The answer is stated from the work that then holds, whatever it gave. What is installed is named by the build that made its artifact, as well as by its version, and the rules take a unit's complete artifact only. So where a host runs an artifact that was made without a step, `hgl-ai deploy status` says so, and the rules roll the complete artifact of that version over it once its proof is there. Where one landing touched more than one unit, each is built and proven by itself. They are rehearsed together, as one set with every new version, and then rolled one at a time, in the order that what each provides and consumes allows. Where no order allows it, because each needs the other's new version, the rules roll neither, and the step is deploy's way out. A version that fails it is not rolled, `hgl-ai deploy status` says why, and the coordinator passes the failure to the controller seat. The rehearsal is the tester's: it runs the release set together, from the artifacts that the builder keeps. Deploy's request names the builds of each unit in the set, one for each platform that it is to run on, which it has from `evt.builder.built`, and the build of deploy that carries the recipe. It counts a verdict only for that set under that recipe. One unit at a time, and only it restarts. A rehearsal, an artifact build or an artifact's tests that it waits for and that were not run are asked again at its next tick, and the roll waits. So is an artifact build, or an artifact's tests, whose work was replaced. A restart hold has no end, so it cannot lapse under a reboot. A host is rebooted only when its bridge has answered this restart hold with stopped (`evt.bridge.drain`). From that answer the bridge starts no turn in that boot, so a hold that is cleared after it cannot put a turn under the reboot: the reboot goes on. Where the bridge answers not stopped, because the hold was cleared first, deploy does not reboot and says why. Deploy decides on the bridge's answer alone, never on its own reading of the hold. The answer names the boot it was given in and protects that boot only. So deploy's agent on the host reboots only while that boot is still the host's own. Where the host is already in a later boot, by a hand or by a crash, the restart has happened: deploy does not reboot again, and goes on to wait for each service's `up` in the boot the host is in. A host with no bridge has no turn to wait for and is rebooted at once. The hold stays through the reboot. Deploy clears it when every service of the host has published `up` in a boot later than the one that the answer names, or with no bridge the one that its agent rebooted: an `up` from before the reboot does not count, and a command publishes none. No version is rolled that stops providing a contract which an installed version of another unit, or one kept for roll-back, still consumes. The version before is kept and put back when health fails, and the unit is then pinned there, by version and by build, with the reason. So the rules do not roll again the build that failed, also where it is of the version that was put back. A pin is a row of the rules document, so setting or lifting one is one command. |
| **Way out** | What can stall: a roll that waits for a proof that cannot be given, such as a rehearsal that fails by a fault of its own, or the check of what another unit still consumes. `roll UNIT VERSION` (override a constraint): that version is rolled though a proof is missing or fails, and the record names each one. The version must have landed and have an artifact for the host's platform. The record names the build whose artifact was installed, for each platform. It is still one unit at a time, its health is still checked, and the version before is still put back when health fails. An artifact that the builder made without a step (`without`) is no proof. It is rolled by this way only, and only where the request names its build (`--build BUILD`, one for each platform). With no build named, the way installs the complete artifact. A pin and a restart hold are rows of the rules document and need no override. |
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
| **Reads** | `evt.lander.landed`, the builder's artifacts, `evt.builder.built` and `evt.tester.verdict` (its own release build and the tests of it), `evt.builder.not_run` and `evt.tester.not_run` (the same), `doc.builder.build.*` and `doc.tester.run.*` (whether the work under its build, its tests and the artifacts that it packed was replaced). Asks: `req.builder.run` (release: every unit at the commit to release, with every unit's release tests to follow, whole), `req.forge.write` (an issue for what the public opened on GitHub). |
| **Guarantees** | Publishes only a commit that `main` holds and at which every integration step of every unit passed. It publishes what its list names and nothing else. A package holds complete artifacts only, each named by its build. A release build, or a test run of one, that was not run stops that release, and `hgl-ai release` says why. Work that was replaced stops it in the same way. Before the release unit publishes, it reads the record of the work under its release build, under each test run of it and under each artifact in its packages. Where one says replaced it publishes nothing and says which. The next `hgl-ai release` asks for the release build again, and that packs the artifacts that are in force. What it published is checked against what was built. What the public opens on GitHub reaches triage as an issue. |
| **Way out** | What can stall: a release that waits for an integration step that cannot pass or cannot run. `publish COMMIT` (override a constraint): it publishes that commit of `main` though a step is missing or fails, and the record names each one. Only at the owner's tag, which no way out stands in for. |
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
| Forge: Forgejo | Git, the API, webhooks, branch protection, the package registry. | Its configuration, in **install**. Only the **forge adaptor** uses the API. Only the **lander**'s identity and the owner may push `main`, and only the lander's its mark. |
| Vendor CLIs | Each vendor's own. | One **seat adaptor** each. |
| systemd, launchd | Service definitions. | Written by **install**, one for each unit. |

## Who may ask what

| Request | Allowed senders |
| --- | --- |
| `req.<unit>.health` | deploy, the operator's command line |
| `req.rules.set` | console, slack, the operator's command line; a bridge for its controller role; deploy for its restart hold and its roll-back pin only |
| `req.lander.land` | coordinator; console, slack and the operator's command line at the owner's word. Every one goes through the same gate |
| `req.<unit>.override` | the operator's command line, and no other. The lander also obeys it only from a sender that the root-owned landing settings name |
| `req.builder.run` | a bridge for its roles, lander, release, the operator's command line |
| `req.builder.again` | coordinator, by rule; deploy, for a build it waits for; a bridge for its controller role; the operator's command line |
| `req.builder.log` | a bridge for its roles, the operator's command line |
| `req.tester.run` | a bridge for its roles; deploy, for a rehearsal; the operator's command line |
| `req.tester.again` | coordinator, by rule; deploy, for a run it waits for; a bridge for its controller role; the operator's command line |
| `req.tester.log` | a bridge for its roles, the operator's command line |
| `req.forge.write` | a bridge for its roles, release |
| `req.bridge.run` | coordinator, by rule; a bridge for its controller role; the operator's command line |
| `req.bridge.bind` | coordinator, for a worker's binding: by rule, or for a `step` override |
| `req.owner.answer` | console, slack; the operator's command line, marked as relayed |
| `req.deploy.roll` | deploy itself, console, slack, the operator's command line |
