# 2. The target architecture

Status: agreed by the owner, 2026-12-18. Workers that are bound to a task, in place of
standing seats: decided by the owner, 2026-12-19 (hgl-ai#2445, decisions 1 to 15), and
drawn [below](#seats-and-workers), with the two levels of a task's state, the handover
and the layers of context. The fleet seen by task: asked by the owner, 2026-12-19
(hgl-ai#2449), and drawn [there](#the-fleet-seen-by-task) too. What the decisions left open is read on the
[README](README.md#workers-in-place-of-standing-seats).
The chat, agreed by the owner on 2026-12-23 (hgl-ai#3857), is written in: the **deputy**, the
role that answers the owner, unit **owner** carrying out an act, and the owner's preferences in
the rules document in place of the layers ([page 9](9-chat.md)).
The **integration** unit, agreed by the owner on 2026-12-25 (hgl-ai#3932, q-d223602b), is
written in.

v3 starts from [`design/`](../README.md). The picture below is the system diagram of
`design/3-architecture.md` drawn again. Its thirteen boxes of ours are all here, each as a
unit, and fourteen units are added. Ten boxes keep the job `design/` gives them; the
landing box, the seats box and the builder box change within. Eleven of the fourteen
added units are work that `design/` describes inside a component page; only **kit**,
**checks** and **integration** are new.
[Page 7](7-from-design.md) reads every feature of `design/` against v3.

## The rules of v3

Every other page follows from these. Each is short enough to check by looking.

| Rule | Statement |
| --- | --- |
| **V1. One job, one unit.** | A unit is one directory with its own manifest, lock file, recipe, version and artifact. It does one job. |
| **V2. One writer for each fact.** | Every event, document and file has exactly one unit that writes it. A request or a note is addressed to one unit or seat, whose contract lists who may send it. The hub's permissions enforce both. A role's events are formed by **roles** and published by its bridge: the hub knows the bridge, and the bridge checks the role. |
| **V3. Units meet only at contracts.** | A contract is a message, a document, a command or a file, with a schema and examples. No unit links another unit's code. |
| **V4. Code has one home.** | What one unit needs lives in that unit. What two or more need lives once, in a library that lists its users. A unit or a library builds against the contracts and the libraries that list it, by path in its own tree, and against nothing else of ours. A library owns no fact: no contract, no hub identity, no process, no settings file. |
| **V5. A contract grows, it does not change.** | Inside a major version a contract only gains optional parts, and a reader ignores what it does not know. A break is a new major version, served beside the old one until the last reader has moved. |
| **V6. One change, one unit.** | A feature is a list of changes, one for each unit it affects, in dependency order. No change crosses units. A change of a unit or a library may also add or remove its own name in the list of users of a library that it starts or stops using. |
| **V7. A unit's gate builds and tests that unit only.** | On the platforms that unit runs on, against the contracts and not against other units' code. |
| **V8. A unit deploys alone.** | Its version is rolled out and only it restarts. |
| **V9. Fleet rules are data.** | What the owner adjusts lives in one rules document on the hub and changes by one command. No unit keeps a fleet rule in its code or in a host file. |
| **V10. Every unit is operated the same way.** | One way to start, stop, see the health and the version of any unit. The owner and the operator use one command, `hgl-ai`, and one status table. |
| **V11. A roll has release tests and an automatic way back.** | A version is rolled once it has passed its release tests. No test of the units together comes before it. A version that fails its health check is replaced by the one before, with no person in it. [A table](4-workflows.md#what-a-landing-cannot-roll-out) lists what does not roll by itself. The way back does not catch two units that misunderstand each other while both look healthy. That shows in live work, and a person rolls back with one command. |
| **V12. A unit that can stall work offers a way out.** | A unit that owns a record or a control which can hold work back offers one step past it: for one named item, by the operator under the owner's direction, on the record. All of them have one shape. |

## The system

```mermaid
flowchart TB
    Owner([Owner])
    Operator[Operator<br/>local AI session]
    SlackApp[Slack]:::tool
    GitHub[(GitHub<br/>public face)]:::tool

    subgraph OC["Owner channel"]
        Console[console]
        Slack[slack]
        OwnerU[owner<br/>questions, answers, threads]
        Notifier[notifier<br/>alerts, digest, report]
    end

    subgraph Flow["Flow services, hub host"]
        Rules[rules<br/>the fleet rules document]
        Coord[coordinator<br/>decides the next step]
        State[state<br/>the shared picture]
        Lander[lander<br/>moves main]
        Sched[scheduler<br/>ticks]
        Watcher[watcher<br/>stalls]
        Usage[usage<br/>accounts and cost]
        Adaptor[forge adaptor<br/>the only forge API caller]
    end

    Hub[(Hub<br/>NATS JetStream)]:::tool
    Forge[(Forge<br/>Forgejo)]:::tool
    Integration[integration<br/>integration tier, hub host]

    subgraph Work["Work, build and test hosts: Linux, macOS, Windows"]
        Bridge[bridge<br/>delivers notes, runs seats and workers]
        Roles[roles<br/>one turn]
        Seats[seat adaptors<br/>one per vendor]
        CLIs[Vendor CLIs]:::tool
        Builder[builder<br/>builds a tree]
        Tester[tester<br/>tests what was built]
        Tree[tree<br/>one place for each task]
        Cap[cap<br/>limits and sandbox]
    end

    subgraph Ops["Fleet operations"]
        Deploy[deploy<br/>which version runs where]
        Install[install<br/>host set-up and doctor]
        Release[release<br/>the public face]
        Cli[cli<br/>the hgl-ai command]
    end

    Owner <--> Console
    Owner <--> SlackApp
    Owner <--> Operator
    SlackApp <--> Slack
    Operator --> Cli
    Cli <-- "commands, as the operator" --> Hub
    Release <--> Hub
    Install -- "sets up hosts, applies the hub's layout" --> Hub
    Console <--> Hub
    Slack <--> Hub
    OwnerU <--> Hub
    Notifier <--> Hub
    Notifier -- "push, digest, report" --> Owner
    Rules <--> Hub
    Coord <--> Hub
    State <--> Hub
    Lander <--> Hub
    Sched <--> Hub
    Watcher <--> Hub
    Usage <--> Hub
    Adaptor <--> Hub
    Hub <--> Bridge
    Hub <--> Builder
    Hub <--> Tester
    Hub <--> Integration
    Hub <--> Deploy
    Bridge -- "runs, and sends on its checked messages" --> Roles
    Roles -- "runs" --> Seats
    Seats -- "runs" --> CLIs
    Bridge -- "runs, for a login's usage and for a handover" --> Seats
    Roles -- "runs" --> Tree
    Bridge -- "runs, for an override" --> Tree
    Roles -- "runs" --> Cap
    Builder -- "runs" --> Tree
    Builder -- "runs" --> Cap
    Builder -- "artifacts" --> Tester
    Tester -- "runs" --> Cap
    Tester -- "runs" --> Tree
    Adaptor <-->|"API, webhooks"| Forge
    Roles -- "git push" --> Forge
    Builder -- "git fetch" --> Forge
    Integration -- "git fetch" --> Forge
    Lander -- "git: merge to main" --> Forge
    Release <-- "a release out, issues in" --> GitHub
    Deploy -- "installs a unit's version" --> Work
    Deploy -- "installs a unit's version" --> Flow

    classDef tool stroke-dasharray: 5 5
```

Solid boxes are our units. Dashed boxes are established tools. An arrow to the hub is a
contract of messages and documents. "runs" is a contract of a command: one program starts
another and reads its result. Git and the forge API are the forge's own contracts.

A role does not speak to the hub. It hands its checked messages to the bridge that ran it,
and the bridge stamps and sends them, as in `design/`. **cli** holds no hub identity of its
own: a command typed by the operator runs as the operator. Not drawn: the builder runs
**checks** before any compile.

What every unit builds against:

```mermaid
flowchart BT
    Kit[kit<br/>hub client, settings, health] --> Contracts[contracts<br/>schemas and examples]
    Unit[any unit] --> Kit
    Unit --> Contracts
    Unit --> Lib[a library<br/>that lists the unit]
    Lib --> Contracts
    Lib -->|where that one lists it| Lib2[another library]
    Lib2 --> Contracts
    Checks[checks<br/>the repository's own rules] --> Contracts
```

That is the whole build-time graph (V4).
The kit is the library whose list is every unit.
A library may list another library as a user, and never in a circle.
The gate of a library follows its users to the end: the library, each user that it lists, and for a listed library its users too.

## The units

| Unit | Its one job | The facts only it writes | Runs on |
| --- | --- | --- | --- |
| **contracts** | States every boundary as a schema with examples. | The contracts. | Nowhere: data. |
| **kit** | Connects a unit to the hub, its settings and its health check. | Nothing. | Inside each unit. |
| **checks** | Checks the repository's own rules: one change, one unit; a contract only grows; a context layer keeps to its cap. | Nothing. | The builder. |
| **rules** | Holds what the owner adjusts, and changes it in one step. | The rules document. | Hub host. |
| **state** | Builds the shared picture from events. | The picture: tasks, each with its row and its timeline, pull requests, seats, hosts. | Hub host. |
| **coordinator** | Decides the next step of each task, by rule, with no model. | Assignments, review requests, send-backs, land requests. Which account and model works each task. | Hub host. |
| **lander** | Moves `main`, one change at a time, by the landing rules. | `main` and the lander's mark beside it. The landing record. | Hub host. |
| **forge adaptor** | Translates between the hub and the forge. | Everything written through the forge API. Forge events on the hub. | Hub host. |
| **scheduler** | Says when each timed job is due, by a tick. It does none of the work. | Ticks. | Hub host. |
| **watcher** | Looks for what is stuck and says so. | Stalls. | Hub host. |
| **usage** | Counts what each account has left and what work costs, by task, model, account and host. | The usage record. | Hub host. |
| **owner** | Holds the owner's words: questions, answers and threads. Carries out what they allow, by one table. | Threads and answers. Decisions, and what became of each proposal. | Hub host. |
| **notifier** | Tells the owner what happened: what is urgent at once, the rest in a digest and a report. | What was sent, and whether it arrived. | Hub host. |
| **console** | Shows the fleet to the owner and takes the owner's input, on the web. | Nothing: it reads documents and sends requests. | Hub host. |
| **slack** | The same, in Slack. | Nothing. | Hub host. |
| **bridge** | Delivers each note to its seat by starting a turn. Sets up a worker when it is bound, hands its state over when it is bound again, and clears it with its task. Starts, stops and hands over seats. | A host's seat states. What each seat has in hand, a worker's bindings and its handoff record. A handover's bundle. Turn starts and ends. | Every work host. |
| **roles** | Runs one turn: prepares the task and its context, runs the seat, checks and files the result, and ends the round: it commits and pushes. | Ready, receipt, blocked, done, question, an ask for a debug or for tests. | Every work host. |
| **seat adaptors** | Run one vendor's model once, behind one interface, and carry a session from one binding to the next. One unit for each vendor. | A run's result and usage. | Every work host. |
| **tree** | Keeps the one place of each task on a host: its one tree, where it is worked and built, the trees of its readers and for what must not disturb that one, and all that the task leaves there. | A host's task places: the trees, with their build output, and what a task's builds, test runs and workers leave. | Every work, build and test host. |
| **cap** | Runs a command under memory and time limits and a sandbox. | Nothing. | Every work, build and test host. |
| **builder** | Builds one tree and says whether it built. | Build results, build records, logs, artifacts. | Every work host and every build host. |
| **tester** | Tests what was built, on its artifacts, and states the result. | Verdicts, test records, logs. | Every host that tests: a work host, a build host, or one kept for tests. |
| **integration** | Runs, each night and before a release, the tests that the tester's sandbox cannot. | What each such run gave. | Hub host, in a login of its own. |
| **deploy** | Decides and applies which version of each unit runs on each host. | The release set. Installed versions. | Hub host, and an agent on every host. |
| **install** | Sets a host up once, and runs `doctor`. | Accounts, service units and credentials on a host. | Every host. |
| **release** | Keeps the public face on GitHub: a release goes out, and what the public opens there comes in. | The public face. The release list. | Hub host. |
| **cli** | Is the one command, `hgl-ai`. It hands each command group to the unit that owns it. | Nothing. | Every host. |

The controller, triage, architect, designer, deputy, implementor, reviewer, debugger and
test writer are roles that **roles** runs in a seat. They are not units. The coordinator is a
unit and uses no model. The pin updater of `design/` is a role as well, one that runs no
model: its change goes through the gate like any other.

## Seats and workers

The owner's decision of 2026-12-19, as hgl-ai#2445 records it: workers are no longer
named, standing seats that are tied to an account "just in case". The fleet keeps a count
of active workers, which the owner refined on the same day: it counts the active issues,
the work more than the workers (hgl-ai#2452). For each task the coordinator selects the
account and the model, the task is bound to that instance, and when the task clears, the
worker and its state are cleared.

A **seat** is where a role runs its model: one session, of one account and one model, on
one host, served by that host's bridge. A note is addressed to a seat by its name. v3 has
two kinds of seat.

| | A control seat | A worker |
| --- | --- | --- |
| Its role | Controller, triage, architect, designer or deputy. | Implementor, reviewer, debugger or test writer. |
| It is there | Always. | From the step that first needs it until its task is over. |
| Its name | Its own, which it keeps: the controller, triage, the architect, the designer, the deputy. | Its role and its task: `impl-hgl-ai#2734`, `review-hgl-ai#2734`, `review-final-hgl-ai#2734`. |
| Its account, model and host | The coordinator selects a place from the role’s ordered list. See [the places of a standing role](../../contracts/README.md#the-places-of-a-standing-role). The deputy has a menu of models in its place, each with its accounts in order: the owner picks the model, for a message or a thread. | Chosen by the coordinator for that task, from the rules and from what each account has left. |
| Its state | A session for each topic that it works on, and for a topic that changes files that task's tree ([below](#context-in-layers)). The deputy keeps none. | Of two levels: the task's, which the tree is, and the model's, which the session is ([below](#the-two-levels-of-state)). Both stay in place while the task is open, and both are cleared with it. |

The designer is a control role of its own, with a layer of its own
([below](#context-in-layers)). It states no sign-off: that is the architect's, so no seat
signs off its own change. The operator keeps its name as well. It is not a seat: it is the
owner's local session, which types `hgl-ai` and is served by no bridge.

The **deputy** is the operator's peer, and a seat: it answers the owner in the chat, with the
operator's view of the whole. It reads much and changes nothing itself. What it wants done it
proposes, and unit **owner** has it done at once, on the owner's tap or never, as a table in
the rules says. It has a section of its own in the rules and no row among the control seats,
and a hold on all seats leaves it out unless the hold names it, as with the controller
([page 9](9-chat.md#the-deputy)).

1. **A worker is named by its task.** `impl-`, `review-` and `review-final-` are the
   owner's names, and so are `debug-<repo>#N` for a debugger and `test-<repo>#N` for a
   test writer. A task has one worker of a name at a time. So a note for a task's
   implementor is addressed to `impl-<repo>#N` by a writer that knows neither the account
   nor the host. The written name is for a person. In a contract a worker is its parts:
   its role, its repository and its number, and no unit reads them out of the name
   ([page 3](3-contracts.md#what-holds-for-every-contract), point 8).
2. **The fleet has a count, and an account a limit.** The rules document holds one count
   for the fleet, N, and a limit for an account, or for one model on an account: one
   Claude on the Agy account at a time, for example. N counts tasks, and not workers (the
   owner, 2026-12-19, hgl-ai#2452). A task takes one place of N from the decision that
   starts it until it lands or closes, whether a turn of it runs or not (the owner,
   2026-12-15, hgl-ai#2268). One exception: a task that waits for the owner's answer, with
   nothing else of it going on, gives up its place until a turn takes the answer (the
   owner, 2026-12-24, hgl-ai#4401). That turn does not wait for N, so for a time more
   tasks than N can be in hand, and no new one starts until the count is below N. A task's
   workers take no further place, so a task in review holds one place, as a task that is
   still being written does. A limit counts the workers that are bound to its account,
   each from the step that binds it until its task is over, whether a turn of it runs or
   not. A debugger and a test writer are the one exception.
   Each stays bound until its task is over, and counts in the limit only while an ask of
   it is open. A later ask takes its room there again before its note is sent, and waits
   where there is none. A standing role uses room at its current place and takes no
   place of N. A task that it works itself, a change to a layer, takes one place only
   while a worker is bound for it, as its reviewer is (hgl-ai#4401).
3. **The coordinator chooses for each task.** The model comes from the rules: the mix of
   models for the role and the task's class, the family that may review a change, and the
   model of a final review. The coordinator follows the order of offers, then compares
   remaining allowance. An offer groups equal accounts for one model, which can occur
   in several offers. Each login has one host ([below](#an-account-is-a-login)). Where that leaves
   more than one, the coordinator takes first a host where the task has been worked, by
   the bindings of its workers, and then, among those and among the others alike: the host
   of the worker's last binding, the fewest workers bound, the first by name. No account
   waits for work under a seat of its own. A task with an open question to the owner is
   not started, and one that is started gets nothing new until the answer is there (the
   owner, 2026-12-24, hgl-ai#4503). A task is started only while N has room for
   it and its reviews can still be bound: for each stage that the rules ask of it, an
   account of a family that wrote none of it, with room in its limit. A review takes no
   place of N, so none waits for N.
4. **A worker is bound.** Its choice is a binding, with a number. Every turn of the
   worker continues the binding's session, in the tree that **tree** gives for the turn.
   Nothing is set up again from turn to turn. A debugger and a test writer are bound at the task's first ask for
   one and stay bound until the task is over, so a second debug of a task has the
   context of the first. A later ask that names a build on another host binds the worker
   again, there.
5. **One reviewer for a pull request.** `review-<repo>#N` is bound at the first review of
   a change and takes every later round, so it keeps its context from round to round. A
   final round, where the rules ask for one, is a worker of its own,
   `review-final-<repo>#N`, with none of that context.
6. **An account that runs out is no stop.** The coordinator binds the worker again: the
   same name, another account, the next number. The bridge hands the worker's state over
   ([below](#the-handover), [workflow 12](4-workflows.md#12-a-worker-is-bound-again)).
   What is the task's moves whole: nothing that was committed and pushed is lost. The
   session goes with the model. To another account of the same model it is carried,
   where the runtime is proven to carry it. Where the model changes, or the runtime
   cannot, the new binding starts from the task's state.
7. **Everything of a task on a host is the task's.** Its tree, its build output, the
   output and logs of its builds and test runs, and what its workers leave are in one
   place, named by the task (`hgl-ai#2734`). The task's implementor, its reviewers and
   its gate's builds share it. It is cleared when the task is, and nothing of the task
   stays on a host under another name.
8. **One tree for the work, and one for each reader beside it.** A task has one tree on a
   host, where it is worked and built. Where that tree is a writer's or in use, a turn
   that only reads, such as a reviewer's, gets a tree of its own at the commit that its
   note names (hgl-ai#8146). The writer's tree can be ahead: it is neither moved nor
   claimed. The reader's tree has no build output, is kept for its next rounds and is
   cleared with the task's place. The turns of a task on a host still run one at a time
   (hgl-ai#8157). What makes that safe is a step and not a habit: every turn ends with
   the role's round end, which commits what the turn left and pushes it. The model does
   not choose that step and cannot leave it out. So between turns the tree is clean at a
   pushed head, and a review starts only from the head that its note names. A reviewer's
   run may write nothing in the tree that it reads. A round end that failed is owed: its
   push did not reach the forge. The bridge of that host runs it again, with no model,
   and the worker's next turn there pushes what is owed. The work stays the turn's that
   left it, whoever commits or pushes it: it is recorded under that turn's binding and
   family, and the next turn starts where it ends. Until then no other worker takes a
   turn in that tree, and the worker is bound again only on its own host: a commit that
   was not pushed is on one host only, and a clean tree does not show it.
9. **What would disturb the tree has a tree of its own.** Testing that changes code and
   debugging never run in the task's tree. Each has a tree with its own build output,
   named by the task with a suffix: `hgl-ai#2734-test` and `hgl-ai#2734-debug`. They are
   the task's and are cleared with it. A test writer and a debugger work there.
10. **The picture names them.** `hgl-ai status` shows which account and model works
    which task.

Where a task's workers are on different hosts, each host holds a place of the task under
the same name. The rule of one tree for a task on a host stands for the primary tree,
where the task is worked and built. The trees beside it, a reader's among them, are no
exception to it ([tree](3-contracts.md#tree)).

### An account is a login

Several accounts of one runtime under one user of a host are a standard feature, for
every runtime and not for one as an exception (the owner, 2026-12-19, decision 15).

1. **An account is one login.** It has a directory of its own on a host, under one user
   of that host. It is signed in from afar, by a device code or a pasted code. The rules
   document has a row for it: its host and the user there, its runtime, its plan and its
   limits.
2. **Every seat adaptor says how it points its CLI at a login's directory,** by a
   variable of the environment or a flag of that CLI. The adaptor's contract asks for
   it. It is a capability that the adaptor declares, as it declares its others:
   available or not available.
3. **Not available is no fault.** Where a runtime's CLI cannot keep a login outside its
   default place, the adaptor says so. The rules document then refuses a second account
   of that runtime under one user of a host, and a further account of it goes under
   another user of a host.
4. **A login that is missing or not signed in is refused when its row is written**
   (hgl-ai#2433). It is never found by a turn that fails. A login is set up on its host
   first, with its runtime and its user (`hgl-ai install login`). The bridge of the host
   reports it, with what its adaptor can do, and the row is checked against that.
5. **Every login is an account of its own to usage,** with its own figures. So the
   coordinator chooses among accounts, and not only among models.
6. **A further user of a host is no second host.** The host keeps its one bridge, which
   starts each turn under the user that the account's row names. That user has no
   bridge, no hold and no place of its own: the users of a host share its places. So a
   restart still drains one bridge for the machine. A control seat is placed by its
   account: its host and its user are the account's.

### The two levels of state

Everything that a task has is of one of two levels (the owner, decision 10). The level
says what happens to it when a worker is bound again and when the task is over.

| | The task's | The model's |
| --- | --- | --- |
| What it is | What any model can go on from. | What only one model can use. |
| Bound to | The task. It moves with the task to every binding. | The worker and its model. It moves to another account of that model, and it is not kept when the model changes. |
| Named | By the task, `hgl-ai#2734`. A part that is one worker's is named by the worker, `impl-hgl-ai#2734`. | By the model and the worker, `<model>-[impl-hgl-ai#2734]`, or the model and a control seat’s topic or name. No account is in the name. |
| On a host | The task's place: its trees, their build output, the test output, the logs. | The vendor's session or thread, with its context and what the vendor's CLI caches for it, under the login of the binding's account. |
| On the forge | The issue, the branch, the pull request, the reviews and their findings. | Nothing. |
| On the hub | The task's notes, events and records. The task's text, as a document: the issue with its thread, the reviews and their findings. Each worker's document and its handoff record. | Nothing but a session in a handover's bundle, until the handover is over. |
| It ends | With the task: the place is removed and the handoff record with it. The record on the forge and on the hub stays. | When the model changes, and with the task. |

Every contract that holds state of a task or of a worker says in its schema which level
it is of, and **checks** refuses one that does not. So a new binding and the clearing at
a task's end each go down a list. Nothing is carried or removed by judgement.

The provider's prompt cache is of neither level. It is the provider's, and it is lost at
every change of account. The cost is one first turn at the full price.

A worker's **handoff record** is the task's. It is a short text in a fixed shape: what is
done, what is next, what is open and what was found. The role keeps it current at every
round end, and does not write it when a worker is bound again: an account can run out
before its agent can write anything. The model gives the text with the turn's result. The
role adds what a tool can state: the head, the commits of the turn and what the turn asked
for. So the record has two parts, the model's and the role's. The model's part names the
turn that wrote it, and only a turn whose model gave a text replaces it. A turn that
failed, and one that ran no model, replaces the role's part alone. So a turn that a spent
allowance cut short loses nothing that an earlier turn left.

### The handover

When a worker is bound again, its state moves by one protocol (the owner, decision 11).
The bridge drives it and the seat adaptors carry it. A worker never moves its own state.

| Step | Whose | What it does |
| --- | --- | --- |
| `quiesce` | The bridge of the binding that ends. | Only at a round end: no turn of the worker runs, its trees are committed, and the forge has the push. A worker whose round end is owed, because its push was refused, is bound again only on its own host, where the tree holds the work. That handover does not wait for the push: the bundle names the last head that the forge has and says that a round end is owed. The new binding's first turn pushes it, as the work of the turn that left it, and the old session is released only after that. From this step on the bridge starts no turn under that binding. |
| `export` | That bridge, which runs its seat adaptor. | Writes the handover's bundle. It holds the task's state by reference: the task, the worker, the pushed head, the revision of the handoff record that the worker's document names as in force, and the versions of the context layers. And it holds the session, in the vendor's own form, tagged with the runtime, the runtime's version, the model and the account. The bridge puts the bundle on the hub, so it reaches another host. |
| `accepts` | The seat adaptor of the new binding. | Names the levels at which it can take the bundle, best first: `task-only` always, and `full` or `replay` where it has proven them for that pair. |
| `import` | The same. | Builds the new binding's session at the first of those levels. |
| `verify` | The role, in a probe turn that the bridge of the new binding starts. | Asks the new session which note started the last turn in which its model ran, which only the session knows. The bridge gives the answer to expect with the turn request, from the worker's document, and the role keeps it out of the prompt. Where it fails, `import` and `verify` run again at the next level that the adaptor named. A probe turn has no round end and writes nothing of the task. |
| `release` | The bridge of the binding that ended. | Only after the new binding is proven: by `verify` at `full` and at `replay`, and at `task-only` by its first turn that ends with a result of its model. Then that binding's copy of the session is deleted, and the bundle with it. |

| Level | When | What the new binding starts from |
| --- | --- | --- |
| `full` | The same runtime and model, another account. | The session as it is. Its files are copied under the new login and continued there. |
| `replay` | The same runtime, another model. | A new session of the new model, with the history sent again as text. What only the first model can read, such as signed reasoning, is left out. |
| `task-only` | Another runtime. Also where the bundle has no session, because the first host does not answer or its export failed. | A new session from the task's state alone: the context layers, the issue with its thread, the findings of its reviews, the pushed branch and the handoff record. All of them are documents or on the forge, and none expires. |

A runtime is a vendor's CLI, and so one seat adaptor. An adaptor accepts `full` or
`replay` only for a pair that its own tests prove, by a probe of that runtime. Until then
it names `task-only` alone. A level that it does not name is never tried: a failed probe
at `full` goes to `task-only` where `replay` is not proven. Not proven on 2026-12-19:
signed or encrypted reasoning items that are replayed under another account, and whether
Agy can continue a session under another login at all.

`task-only` needs nothing of the binding that ended. All that it reads is on the forge
and on the hub, and the handoff record is current from the last round end. So an account
that is spent and a host that is away hold no handover back. There is no session to
prove at that level. The proof is the new binding's first turn that ends with a result of
its model, and the session of the binding before is kept until then. So where the new
account or the new model fails at once, the worker can still be bound to one that
carries the session.

Every step is guarded by the binding's number. A binding that is not yet proven may be
replaced by a new bind. It is then void, what it imported is forgotten, and the new
handover starts from the last binding that was proven. A turn that was written over
has no handoff record in force when it ends: the worker's document names the record in
force, by its revision, in the same guarded write that ends a turn, and a reader takes
no other. A copy of a session under a login is one binding's, so a release that comes
late deletes its own binding's copy and no other, also where the worker has since come
back to that login.

A task's end releases what is left. Clearing a worker ends every binding of it, proven
or not: each bridge whose host a binding names has that binding's copy of the session
forgotten and its bundle removed, with no probe and no model turn, at once or when it is
back. So a session that was kept because the binding after it was never proven does not
outlive its task.

Each binding's record says at which level its session was carried, or that it was not
kept, and why. A standing role can move by rule, on a controller’s request or by an
operator’s pin. The bridge hands over each topic at its next note. See [the places of a standing role](../../contracts/README.md#the-places-of-a-standing-role).
Each topic has its own document, bindings, session and bundle.

### Context in layers

What a seat knows before it reads its task is text in layers (the owner, decisions 12 to
14). The three widest are the base. They serve every role, a worker's as well, so a new
task has less to find out again.

| Layer | Holds | Bound to | Lives |
| --- | --- | --- | --- |
| **Core** | What holds for all work: the working rules, the principles of the foundation. | The fleet. | The wrapper repository, `context/core.md`. Its working rules and its foundation page are the start. |
| **Project** | One project's conventions, architecture, rulings and pitfalls. | A repository. | That repository, so that a member project can be used alone. Its `AGENTS.md` and its docs are the start. |
| **Role** | A role's standing knowledge: rulings, past decisions with their reasons. | The role. The designer is a role of its own, so its layer is not the architect's. | One file for each role, beside the core in the wrapper: `context/roles/<role>.md`. A row of the rules document names the place. |
| **Topic** | One issue: its thread, the handoff record, the findings. | The issue and the seat: `designer-hgl-ai#2445`, `impl-hgl-ai#2734`. | The forge and the hub, where it is held in documents, which do not expire as notes do. The bridge gives it to a new session with the turn request. It is of the task's level, and it ends when the issue closes. |
| **Session** | The live session for that topic. | The model: `<model>-[designer-hgl-ai#2445]`. | With the vendor's CLI, under a login. It is of the model's level. |

1. **Loaded in order.** A session starts with the core, then the project, then the role,
   then its topic. **roles** loads the three base layers whole, each at a named version
   and with the same bytes in every session, before anything of the topic. So the
   provider's prompt cache serves them again in every session. A layer changes only by a
   new version.
2. **A narrower layer adds to a wider one and may not contradict it.** A conflict is not
   settled in silence. The role that meets one reports it, and until the narrower layer is
   mended the record decides. A worker reports it in the `layer` lines of its handoff,
   since it can open an issue in its task's repository only. Any other role opens an issue.
3. **A topic has its own context.** A new topic starts from the base. A return to a
   topic continues that topic's session. So topics that are worked side by side neither
   mix nor lose state. For a worker the topic is its task. A control seat is given the
   list of its open topics after the base, from its own document. The list is not
   written in a layer, so a layer changes only by a reviewed change. A control seat's
   note that names no issue opens no topic: a `distil` note names a layer, and a triage
   pass (`note.triage`, [workflow 16](4-workflows.md#16-a-triage-pass)) names a
   repository; each runs in a session of its own, from the base, which is forgotten when
   the turn ends.
4. **The base grows only by distillation.** When a topic closes, its seat proposes a short
   change to its role's layer, or none. Which control roles do so is a row of the rules
   document: the architect and the designer first (decision 12). For the others the
   closing note clears the topic with no model run. A worker's lines reach the architect
   seat as a `distil` note, and none is sent where the worker had no line. That note names
   a layer and no task, so it opens no topic. The notes of a day go into one turn. Its
   session is its own, starts from the base and is forgotten when the turn ends. The
   change is reviewed as any change is. Three layers have one reader more: the architect
   signs off the designer's, and the designer reads the architect's and the core. Nothing
   is appended by a tool ([workflow
   13](4-workflows.md#13-a-topic-closes-and-a-layer-grows)).
5. **A layer is a memory aid, not the record.** Decisions stay in issues and rulings.
   Where a layer and the record disagree, or two topics do, the record decides.
6. **A layer stays small by its form** (decision 14). It is an index: one line for each
   topic, with a pointer, and the full text is read only when a task needs it, as a skill
   is. The house style is terse: one fact on a line, rule ids such as LIB-16 and FND-12,
   and a glossary that defines each term once. Its file holds nothing but [these
   lines](#the-file-of-a-layer). A table or a command goes into a document that a line
   points to.
   There is no special token format: a hosted model reads text only, invented shorthand
   takes more tokens and is understood worse, and a lossy compressor drops the exact
   wording that a rule needs.
7. **A layer is measured.** Each has its own [cap in tokens and its own
   keeper](#caps-and-keepers), the role that looks after it, both stated at the head of
   its file. **checks** refuses a change that takes a layer past its cap.
   Lines go, or are merged or reworded, to save room only after a back-test, `hgl-ai
   backtest`, has replayed recorded questions against the short and the full text. The
   command is **roles**', which alone builds the start of a session. It is built when a
   layer passes three quarters of its cap, and until then no layer is shortened for room.
   A line whose record changed, was withdrawn or was wrong goes as in any change.
8. **A layer is kept fresh.** A line names the record that it rests on: a rule id, an
   issue or a path in the same repository. A ruling that changes is followed by a change
   to the lines that name it. A session that started under an older version is given the
   change with its next turn.
9. **The deputy keeps no session.** A chat has no work in progress: its state is its thread.
   So each turn of the deputy starts from the base, as the turn of a `distil` note or a
   triage pass does, then takes the thread's record from the turn request, and its session
   is forgotten when the turn ends. It has no topic, no handoff record and no handover. So
   the owner can pick another model for any message, and a restart loses nothing.

**The owner's preferences are in no layer.** They are `ways`, lines in the rules document that
the owner sees on one page and corrects himself (the owner, 2026-12-23, hgl-ai#3857, in place
of that part of decision 13). They load after the three base layers and before the topic, at a
named revision, and the layers point to them. A running session gets a change with its next
turn. Until `ways` are built ([page 9](9-chat.md#order-of-the-work), step 8), the preferences
stay where they are now.

**In the pool.** A base layer is bound to no task, no worker, no account and no model.
It needs no place on a host and counts against nothing: the role reads it from its
repository, at the version that `main` has. A control seat's work on one issue is a
topic, and a topic has the shape of a worker: a name of the seat and the issue, a
document, bindings and a session of its own, state of the two levels, and a handover of
its own when its account or its model changes. It differs in two
things. The seat keeps its own name, which its notes are addressed to. And a topic counts
for nothing by itself. The seat is in the limit of its account once, whatever its topics.
A task that the seat works itself takes a place of N only while a worker is bound for it
([above](#seats-and-workers), point 2).

**In a handover.** The base and the topic are text, so they are the same for every
account, model and runtime. The bundle names them and never copies them: the base by the
version of each layer, the topic by the task, the pushed head and the revision of the
handoff record. So every level keeps them, `task-only` as well, and only the session is
carried as content. A new session, at `replay` or at `task-only`, starts with the layers
in their order. A runtime that can fork a session which already holds the base may do so
for each topic. That saves tokens and changes nothing else.

#### The file of a layer

```markdown
<!-- hgl-ai:layer core; cap 6000; keeper architect -->
# Core

- Search the earlier rulings before you ask the owner. [WRK-1]
- A unit test uses virtual time and starts no process. [WRK-11, hgl-ai#305]

## Glossary

- Ready: the author's statement that a head passes its checks.
```

- The first line names the layer (`core`, `project <repo>`, `role <role>`), its cap and its
  keeper. The figures here are an example.
- After it come headings, list items of one line, and blank lines. Anything else is refused,
  since text without a record would get in.
- An item is one fact, 400 characters at most, with its records in brackets at the end.
  A line of the glossary has none, and a term stands there once.
- The files are public: no host details, no credential, no local path.

#### Caps and keepers

The first caps, in tokens (the owner, 2026-12-25, hgl-ai#2451). A later change of a cap is a
reviewed change of that layer's file.

| Layer | Cap | Keeper | Who reads a change, beside the review by another family |
| --- | --- | --- | --- |
| Core | 6,000 | The architect | The designer |
| A project's | 8,000 | The architect | Nobody |
| The architect's | 20,000 | The architect | The designer (the owner, 2026-12-25) |
| The designer's | 20,000 | The designer | The architect, by a sign-off |
| Every other role's | 8,000 | The architect | Nobody |

So the architect starts with at most 34,000 tokens and a worker with 22,000.

### The fleet seen by task

With every worker bound to a task, the fleet is read from the task's side (the owner,
2026-12-19, hgl-ai#2449). The data is two tables.

| | The row | The timeline |
| --- | --- | --- |
| What it is | The current state: one row for each task. | The history: one row for each event that bears on the task, in the hub's order. |
| Its source | It is derived from the events of the timeline. | The events themselves. Each is stated by the unit where it happened, is appended and is never changed. |
| Its writer | **state**, and no other: `doc.state.task.<repo>.<n>`. | Each event has its one writer. **state** keeps the pivot of them by task: `doc.state.timeline.<repo>.<n>`. |
| It shows | The task, its one state and since when, the pull request and its head, the round of review, each worker as `model@account` with its host, its binding and what it has cost so far, and the progress of what runs. | The time, each change of state, each binding and each handover, the progress of each build, test run, review and landing, the findings, and each note as the bridge took it: its kind, its sender, its seat and how it ended. A note's text is not kept there. |

A task is in one state at a time.

| State | The task is in it while |
| --- | --- |
| `QUEUED` | It is ready and no worker is bound for it yet. |
| `CODING` | A turn of its implementor runs, and the task has had no send-back since its last Ready. So does a control seat's turn on a task that it works itself. |
| `FIXING` | A turn of its implementor runs, or such a turn of a control seat, and the task has had a send-back since its last Ready. |
| `REVIEWING` | A turn of one of its reviewers runs. |
| `DEBUGGING` | A turn of its debugger runs. |
| `BUILDING` | A build of it runs, and no turn. |
| `TESTING` | A turn of its test writer runs. Or a test run of it runs, and no turn and no build. |
| `LANDING` | The lander has its merge under way. |
| `WAITING` | Nothing of it runs. The row says for what: a review, a sign-off, a build or a test run that was not run, its turn in the lander's queue, the owner, a hold, room in the count or in a limit, an allowance, another change, a turn to start, a family that can review or an owed push. |
| `DONE` | It landed or closed. |

1. **No role writes the row** (V2). **state** derives it from events, as it derives the
   whole picture. Deleted and folded again, it comes out the same.
2. **One state, by a fixed order.** Where more than one thing of a task runs, the row
   shows the first of these: a landing, a turn (an implementor's or a control seat's
   own work, then a reviewer's, then a debugger's, then a test writer's), a build, a
   test run. So a test writer's turn beside a build shows as `TESTING`. An implementor's
   turn is `CODING` or `FIXING` by what came last for the task, a Ready or a send-back,
   and not by the note that started it: a turn on the note of a failed build or test run
   is the one or the other so. The progress still shows each thing that runs.
3. **A change of state is a reading, not a new fact.** It is read from the event that
   caused it: a turn that started, a build that ended, a receipt. The timeline's row of
   that event names the change. So **state** publishes no event of its own for it, and
   a picture that is built again has the same changes at the same events.
4. **Progress is stated by the unit that does the work.** The builder states a build's:
   for each platform the steps done of the total, the step that runs, and the time so far
   against the usual time of that recipe. The tester states a run's: the tests passed,
   failed and left, and the suite that runs. Each states the start of its work and its
   end as well, a custom run too, so the row shows a run of one suite while it runs and
   drops it when it ends. The lander states an ask's place in its
   queue. A review's is its round, its time and its tokens so far, from the events that
   are there already.
5. **The set of progress fields is open.** A progress event has one shape for every
   unit: the work, the task, and a list of named fields. **state** copies the latest
   list into the row and reads no field of it. So a new kind of work adds its own fields
   and the table keeps its shape.
6. **A cost is usage's.** **usage** counts the tokens and the cost of each run, for the
   task, the worker and its binding, a final reviewer's as any other, and states them.
   **state** shows them and counts nothing.
7. **The same events pivot other ways.** **usage** counts them by model, by account, by
   host, by role and by class of task: the time and the cost of a task, its rounds of
   review, the findings. Those figures are what the model mix is set by, and what a
   trial of two models on one class of task is read from.
8. **Seen in three places, each with its own renderer:** the console's task view, where a
   click on a row opens the task's timeline; `hgl-ai status`, which prints the
   table, and `hgl-ai status TASK`, which prints the timeline; and the owner's status
   report, which carries the table.
   All three read the rows that **state** writes.
   Each chooses, orders and words what it shows in code of its own: the console in `units/console/web/model.js`, the command in `units/state/src/command.rs`, the report in `units/notifier/src/report.rs`.
   So they can differ in what they show.
   The console also derives: it orders the queue by its own copy of the command's rule, and judges from the age of the last sign of life whether a service or a machine is silent.
9. **History is not the record.** What decides a matter is on the forge, as before. A
   timeline is kept while its task is open, and after that for as long as a row of the
   rules document says. The figures of **usage** are sums, and stay.

This is v3 only. v2 keeps its seats until the switch
([page 8](8-rehearsal-and-switch.md)).

Building, testing and debugging are skills as well: text that **roles** gives a seat, so
that its model knows how to ask for a build, how to write and run a custom test, and how
to debug. Only the implementor may use Cargo in its turn to build and test what it
changed ([workflow 2](4-workflows.md#2-a-turn)). The **builder** and **tester** still
supply the proof for Ready and landing. A debugger and a test writer work in the
task's debug tree and its test tree. v3 only names the three skills, which the owner accepted on
2026-12-18: their text is written as part of the implementation design.

A way out is a contract, not a unit. Every unit that can hold work back offers the same
request, `req.<unit>.override`, and states the same record
([page 3](3-contracts.md#the-way-out)). Only the operator may send it.

Review is a workflow, not a unit. The coordinator binds the reviewer. The reviewer role
in **roles** makes the receipt. The lander decides which receipt counts, from the
root-owned landing settings. The rules document holds what the owner adjusts in one step:
who reviews what.

## Dependencies

**Build time.** A unit depends on the contracts and the libraries that list it, the kit
among them, and nothing else of ours (V4).
The kit depends on the contracts for two things: the envelope every message carries, and
the shapes that the way out has for every unit.

**Run time.** A unit depends on the units whose contracts it reads. The chains are:

| Chain | Why it must be this deep |
| --- | --- |
| Every unit needs the hub. | It is the only transport. |
| coordinator and watcher read **state** and **rules**. | A decision needs the picture and the rules. Each reads documents; neither calls the other. |
| coordinator reads **usage** and the bridge's record of each worker, and asks a bridge for a binding. | A binding needs what each account has left and the bindings that are in force. A worker runs only where the bridge of its host has written its binding. |
| lander needs the builder's result, the tester's verdict and, where the risk tier asks for one, a reviewer's receipt. | `main` moves only on proof, or on the operator's override, which is the lander's way out. |
| tester needs the builder's artifacts. | A test runs what was built. It does not need the source. |
| bridge runs roles, roles runs a seat adaptor, the adaptor runs a vendor CLI. | A turn is three jobs: deliver, do the role's work, run the model. Each is a command contract, so each can change alone. The account and the model come with each run, so an adaptor keeps nothing of a seat. |
| roles reads the context layers from git: the wrapper, the task's repository and the place of the role's layer. | A session starts from text that is the same for every account, model and runtime. |
| deploy needs the builder's artifact and the tester's verdict on it. | Only a version that built and passed its release tests is installed. Deploy's way out is the stated exception. |

A unit that is down holds back only what reads its contracts. The hub keeps its messages
until it is back.

## What does not change

- The mission and the objectives O1 to O8 of `design/`.
- The thirteen boxes of its system diagram. Ten keep their job as written.
- All seven lines that always hold in `design/3-architecture.md`: the third with the
  tester named, the fourth with the operator's override and the sixth with one gap, all
  stated on page 7. Among them: an agent holds no forge credential, only a builder states
  a build result and only the tester a test result, `main` moves only through the lander
  or by the owner's own hand, and nothing that decides a matter lives only on the hub.
- 101 of the 133 numbered features and requirements of `design/`. The thirty-two that
  v3 draws again are listed, each with its reason, on [page 7](7-from-design.md).
- The established tools: NATS JetStream, Forgejo, git, systemd and launchd, the vendors'
  agent CLIs.
- The roles, and the commands the agents and the operator type. `hgl-ai note send` stays
  `hgl-ai note send`. The control seats keep their names. One role is added, the
  deputy.

## What changes, against today's code

This table is against the code, not against `design/`. The code has not converged on
`design/`: [page 7](7-from-design.md#where-the-code-has-not-converged-on-design) says where.

| Today | v3 |
| --- | --- |
| 26 crates in one workspace, one lock file, one version. | 27 units, counting the seat adaptors as one, each with its own manifest, lock file and version. No workspace over them. |
| One binary holds every service and command. | One artifact for each unit. `hgl-ai` is a small front that hands over to them. |
| Units meet in Rust types: `proto`, `config`, `bus`. | Units meet in contracts: schemas with examples. Each unit keeps its own types for the messages it uses. |
| Every service's settings are in one crate, and fleet rules are in host files and in code. | A unit reads its own settings table. Fleet rules are in the rules document. |
| `gh` holds the coordinator, the gate, the train, routing and the forge client. | coordinator, lander, forge adaptor and state are four units. |
| 61 forge methods are visible to policy code. | Only the forge adaptor sees the forge API. The rest read events and documents. |
| Every command lives in one crate that links 23 others. | Each unit owns its command group. |
| One recipe of 74 steps. | One short recipe for each unit, in two parts: how it is built, and its release tests. |
| An agent may compile and test in its own turn, under a cap (`skill/SKILL.md`). The builder builds and tests in one job. | Only the implementor may build and test its change in its turn. **builder** builds the pushed head in the task's tree. **tester** tests the artifacts with its own resources. |
| A feature is one change across 3.1 crates on average. | A feature is one change for each unit, in order. |
| Named seats stand on a host, each tied to one account and model, whether there is work or not. A reviewer starts fresh each round. | Control seats stand. A worker is bound to its task, on the account and model that the rules choose for it, and is cleared with the task. One reviewer keeps its context for a pull request. |
| A task's tree, its build directories and its logs are named by the seat or the builder that made them. A reviewer has a checkout of its own. | Everything of a task on a host is in one place, named by the task and cleared with it. One tree for the work, and a tree apart for each reader where that one is a writer's or in use, for a debug and for tests that change code. |
| A task's session is kept for each login. A move to another login starts without it, from what the agent left in the tree. | State is of two levels, the task's and the model's. A handover carries the task's whole, and the session wherever the model stays the same and the runtime can carry it. |
| The fleet is watched by seat: which seat is idle, busy or held, and what it has in hand. | The fleet is read by task: one row for each task with its state, its workers and its progress, and a timeline of every event behind it. |
| What a seat knows from task to task is what its vendor's CLI keeps under one login. | Context in layers of text: core, project, role and topic. They are versioned, capped and the same for every account, model and runtime. |
| Every change is gated on Linux and macOS. | A unit is gated on the platforms it runs on, where the owner has set that. |

Where today's code falls, for orientation only. Migration is planned apart from these
pages, now that the owner has agreed the architecture.

| Unit | Today's crates |
| --- | --- |
| contracts, kit | `proto`, `config`, `bus`, `output`, `test-hub` |
| coordinator, lander, forge adaptor, state | `gh`, `forge` |
| rules | New. Today: host files, the controller's rules file, `gh` policy code. |
| scheduler, watcher, usage, owner, notifier, console, slack | `bus` (scheduler), `watchers`, `usage`, `owner`, `notify`, `console`, `slack` |
| bridge, roles, seat adaptors, tree, cap | `bridge`, `roles`, `seats`, `tree`, `cap`, `seatbelt` |
| builder, tester | `build`, `build-client`, `lan` |
| integration | New. Today: the nightly and release integration steps in `ci`. |
| deploy, install, release | `install`, `release`, `packaging/` |
| cli | `hgl-ai` |
| checks | `ci` |
