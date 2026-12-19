# 2. The target architecture

Status: agreed by the owner, 2026-12-18. Workers that are bound to a task, in place of
standing seats: decided by the owner, 2026-12-19 (hgl-ai#2445), and drawn
[below](#seats-and-workers). What that decision left open is read on the
[README](README.md#workers-in-place-of-standing-seats).

v3 starts from [`design/`](../README.md). The picture below is the system diagram of
`design/3-architecture.md` drawn again. Its thirteen boxes of ours are all here, each as a
unit, and thirteen units are added. Ten boxes keep the job `design/` gives them; the
landing box, the seats box and the builder box change within. Eleven of the thirteen
added units are work that `design/` describes inside a component page; only **kit** and
**checks** are new.
[Page 7](7-from-design.md) reads every feature of `design/` against v3.

## The rules of v3

Every other page follows from these. Each is short enough to check by looking.

| Rule | Statement |
| --- | --- |
| **V1. One job, one unit.** | A unit is one directory with its own manifest, lock file, recipe, version and artifact. It does one job. |
| **V2. One writer for each fact.** | Every event, document and file has exactly one unit that writes it. A request or a note is addressed to one unit or seat, whose contract lists who may send it. The hub's permissions enforce both. A role's events are formed by **roles** and published by its bridge: the hub knows the bridge, and the bridge checks the role. |
| **V3. Units meet only at contracts.** | A contract is a message, a document, a command or a file, with a schema and examples. No unit links another unit's code. |
| **V4. Two layers under a unit, no more.** | A unit builds against the contracts and the kit, at published versions. Nothing else of ours is under it. |
| **V5. A contract grows, it does not change.** | Inside a major version a contract only gains optional parts, and a reader ignores what it does not know. A break is a new major version, served beside the old one until the last reader has moved. |
| **V6. One change, one unit.** | A feature is a list of changes, one for each unit it affects, in dependency order. No change crosses units. |
| **V7. A unit's gate builds and tests that unit only.** | On the platforms that unit runs on, against the contracts and not against other units' code. |
| **V8. A unit deploys alone.** | Its version is rolled out and only it restarts. |
| **V9. Fleet rules are data.** | What the owner adjusts lives in one rules document on the hub and changes by one command. No unit keeps a fleet rule in its code or in a host file. |
| **V10. Every unit is operated the same way.** | One way to start, stop, see the health and the version of any unit. The owner and the operator use one command, `hgl-ai`, and one status table. |
| **V11. The whole is proven at the rehearsal.** | The units run together, at the versions about to be deployed, before a deploy and every night. Not on every change. |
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
    Hub <--> Deploy
    Bridge -- "runs, and sends on its checked messages" --> Roles
    Roles -- "runs" --> Seats
    Seats -- "runs" --> CLIs
    Bridge -- "runs, for a login's usage and to forget a session" --> Seats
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
    Checks[checks<br/>the repository's own rules] --> Contracts
```

That is the whole build-time graph. Its depth is two, for every unit.

## The units

| Unit | Its one job | The facts only it writes | Runs on |
| --- | --- | --- | --- |
| **contracts** | States every boundary as a schema with examples. | The contracts. | Nowhere: data. |
| **kit** | Connects a unit to the hub, its settings and its health check. | Nothing. | Inside each unit. |
| **checks** | Checks the repository's own rules: one change, one unit; a contract only grows. | Nothing. | The builder. |
| **rules** | Holds what the owner adjusts, and changes it in one step. | The rules document. | Hub host. |
| **state** | Builds the shared picture from events. | The picture: tasks, pull requests, seats, hosts. | Hub host. |
| **coordinator** | Decides the next step of each task, by rule, with no model. | Assignments, review requests, send-backs, land requests. Which account and model works each task. | Hub host. |
| **lander** | Moves `main`, one change at a time, by the landing rules. | `main` and the lander's mark beside it. The landing record. | Hub host. |
| **forge adaptor** | Translates between the hub and the forge. | Everything written through the forge API. Forge events on the hub. | Hub host. |
| **scheduler** | Says when each timed job is due, by a tick. It does none of the work. | Ticks. | Hub host. |
| **watcher** | Looks for what is stuck and says so. | Stalls. | Hub host. |
| **usage** | Counts what each account has left and what work costs. | The usage record. | Hub host. |
| **owner** | Holds the owner's words: questions, answers and threads. | Threads and answers. | Hub host. |
| **notifier** | Tells the owner what happened: what is urgent at once, the rest in a digest and a report. | What was sent, and whether it arrived. | Hub host. |
| **console** | Shows the fleet to the owner and takes the owner's input, on the web. | Nothing: it reads documents and sends requests. | Hub host. |
| **slack** | The same, in Slack. | Nothing. | Hub host. |
| **bridge** | Delivers each note to its seat by starting a turn. Sets up a worker when it is bound and clears it with its task. Starts, stops and hands over seats. | A host's seat states. What each seat has in hand, and a worker's bindings. Turn starts and ends. | Every work host. |
| **roles** | Runs one turn: prepares the task, runs the seat, checks and files the result. | Ready, receipt, blocked, done, question, an ask for a debug or for tests. | Every work host. |
| **seat adaptors** | Run one vendor's model once, behind one interface. One unit for each vendor. | A run's result and usage. | Every work host. |
| **tree** | Keeps the one place of each task on a host: its tree, where it is worked and where it is built, and all that the task leaves there. | A host's task places: the trees, with their build output, and what a task's builds, test runs and workers leave. | Every work, build and test host. |
| **cap** | Runs a command under memory and time limits and a sandbox. | Nothing. | Every work, build and test host. |
| **builder** | Builds one tree and says whether it built. | Build results, build records, logs, artifacts. | Every work host and every build host. |
| **tester** | Tests what was built, on its artifacts, and states the result. | Verdicts, test records, logs. | Every host that tests: a work host, a build host, or one kept for tests. |
| **deploy** | Decides and applies which version of each unit runs on each host. | The release set. Installed versions. | Hub host, and an agent on every host. |
| **install** | Sets a host up once, and runs `doctor`. | Accounts, service units and credentials on a host. | Every host. |
| **release** | Keeps the public face on GitHub: a release goes out, and what the public opens there comes in. | The public face. The release list. | Hub host. |
| **cli** | Is the one command, `hgl-ai`. It hands each command group to the unit that owns it. | Nothing. | Every host. |

The controller, triage, architect, implementor, reviewer, debugger and test writer are
roles that **roles** runs in a seat. They are not units. The coordinator is a unit and
uses no model. The pin updater of `design/` is a role as well, one that runs no model: its
change goes through the gate like any other.

## Seats and workers

The owner's decision of 2026-12-19, as hgl-ai#2445 records it: workers are no longer
named, standing seats that are tied to an account "just in case". The fleet keeps a count
of active workers. For each task the coordinator selects the account and the model, the
task is bound to that instance, and when the task clears, the worker and its state are
cleared.

A **seat** is where a role runs its model: one session, of one account and one model, on
one host, served by that host's bridge. A note is addressed to a seat by its name. v3 has
two kinds of seat.

| | A control seat | A worker |
| --- | --- | --- |
| Its role | Controller, triage or architect. | Implementor, reviewer, debugger or test writer. |
| It is there | Always. | From the step that first needs it until its task is over. |
| Its name | Its own, which it keeps: the controller, triage, the architect, the designer. | Its role and its task: `impl-hgl-ai#2734`, `review-hgl-ai#2734`, `review-final-hgl-ai#2734`. |
| Its account, model and host | A row of the rules document. | Chosen by the coordinator for that task, from the rules and from what each account has left. |
| Its session and its tree | Its own. | The task's. They stay in place while the task is open, and they are cleared with it. |

The designer is a second seat of the architect's role. The operator keeps its name as
well. It is not a seat: it is the owner's local session, which types `hgl-ai` and is
served by no bridge.

1. **A worker is named by its task.** `impl-`, `review-` and `review-final-` are the
   owner's names. A debugger is `debug-<repo>#N` and a test writer `tests-<repo>#N`. A
   task has one worker of a name at a time. So a note for a task's implementor is
   addressed to `impl-<repo>#N` by a writer that knows neither the account nor the host.
2. **The fleet has a count.** The rules document holds one count of workers for the
   fleet, N, and a limit for an account, or for one model on an account: one Claude on
   the Agy account at a time, for example. A worker counts from the step that binds it
   until its task is over, whether a turn of it runs or not. So a task keeps its place
   until it lands or closes (the owner, 2026-12-15, hgl-ai#2268).
3. **The coordinator chooses for each task.** The model comes from the rules: the mix of
   models for the role and the task's class, the family that may review a change, and
   the model of a final review. The account is one that offers that model, by the
   account order and by what each account has left. The host is one that holds a login
   of that account. No account waits for work under a seat of its own.
4. **A worker is bound.** Its choice is a binding, with a number. Every turn of the
   worker continues the binding's session, in the task's tree. Nothing is set up again
   from turn to turn.
5. **One reviewer for a pull request.** `review-<repo>#N` is bound at the first review of
   a change and takes every later round, so it keeps its context from round to round. A
   final round, where the rules ask for one, is a worker of its own,
   `review-final-<repo>#N`, with none of that context.
6. **An account that runs out is no stop.** The coordinator binds the worker again: the
   same name, another account, the next number. The session is lost. What was committed
   and pushed is not: the new binding starts from the pushed branch and the task's notes
   ([workflow 12](4-workflows.md#12-a-worker-is-bound-again)).
7. **Everything of a task on a host is the task's.** Its tree, its build output, the
   output and logs of its builds and test runs, and what its workers leave are in one
   place, named by the task (`hgl-ai#2734`). The task's implementor, its reviewers and
   its gate's builds share it. It is cleared when the task is, and nothing of the task
   stays on a host under another name. A worker's session is the vendor's, under the
   login of its account, and is forgotten when the worker is cleared.
8. **The picture names them.** `hgl-ai status` shows which account and model works
   which task.

A reviewer reviews the exact pushed head, never the implementor's edits that are not
committed. It reads a copy at that head, made in the task's place from the same git
objects, so it holds the implementor back in nothing. Where the two workers are on
different hosts, each host holds a place of the task under the same name
([tree](3-contracts.md#tree)).

This is v3 only. v2 keeps its seats until the switch
([page 8](8-rehearsal-and-switch.md)).

Building, testing and debugging are skills as well: text that **roles** gives a seat, so
that its model knows how to ask for a build, how to write and run a custom test, and how
to debug. No role compiles or tests in its own turn. A build goes through the **builder**
and a test through the **tester**. A debugger and a test writer are workers over a copy
of a built tree. v3 only names the three skills, which the owner accepted on
2026-12-18: their text is written as part of the implementation design.

A way out is a contract, not a unit. Every unit that can hold work back offers the same
request, `req.<unit>.override`, and states the same record
([page 3](3-contracts.md#the-way-out)). Only the operator may send it.

Review is a workflow, not a unit. The coordinator binds the reviewer. The reviewer role
in **roles** makes the receipt. The lander decides which receipt counts, from the
root-owned landing settings. The rules document holds what the owner adjusts in one step:
who reviews what.

## Dependencies

**Build time.** A unit depends on the contracts and the kit and nothing else of ours (V4).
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
| deploy needs the builder's artifact and the tester's verdicts on it and on the rehearsal. | Only a version that built, passed its release tests and was rehearsed is installed. Deploy's way out is the stated exception. |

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
- 106 of the 133 numbered features and requirements of `design/`. The twenty-seven that
  v3 draws again are listed, each with its reason, on [page 7](7-from-design.md).
- The established tools: NATS JetStream, Forgejo, git, systemd and launchd, the vendors'
  agent CLIs.
- The roles, and the commands the agents and the operator type. `hgl-ai note send` stays
  `hgl-ai note send`. The control seats keep their names.

## What changes, against today's code

This table is against the code, not against `design/`. The code has not converged on
`design/`: [page 7](7-from-design.md#where-the-code-has-not-converged-on-design) says where.

| Today | v3 |
| --- | --- |
| 26 crates in one workspace, one lock file, one version. | 26 units, counting the seat adaptors as one, each with its own manifest, lock file and version. No workspace over them. |
| One binary holds every service and command. | One artifact for each unit. `hgl-ai` is a small front that hands over to them. |
| Units meet in Rust types: `proto`, `config`, `bus`. | Units meet in contracts: schemas with examples. Each unit keeps its own types for the messages it uses. |
| Every service's settings are in one crate, and fleet rules are in host files and in code. | A unit reads its own settings table. Fleet rules are in the rules document. |
| `gh` holds the coordinator, the gate, the train, routing and the forge client. | coordinator, lander, forge adaptor and state are four units. |
| 61 forge methods are visible to policy code. | Only the forge adaptor sees the forge API. The rest read events and documents. |
| Every command lives in one crate that links 23 others. | Each unit owns its command group. |
| One recipe of 74 steps. | One short recipe for each unit, in two parts: how it is built, and its release tests. |
| An agent may compile and test in its own turn, under a cap (`skill/SKILL.md`). The builder builds and tests in one job. | No agent compiles or tests. **builder** builds, in the task's own tree. **tester** tests what was built, with its own resources. |
| A feature is one change across 3.1 crates on average. | A feature is one change for each unit, in order. |
| Named seats stand on a host, each tied to one account and model, whether there is work or not. A reviewer starts fresh each round. | Control seats stand. A worker is bound to its task, on the account and model that the rules choose for it, and is cleared with the task. One reviewer keeps its context for a pull request. |
| A task's tree, its build directories and its logs are named by the seat or the builder that made them. | Everything of a task on a host is in one place, named by the task and cleared with it. |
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
| deploy, install, release | `install`, `release`, `packaging/` |
| cli | `hgl-ai` |
| checks | `ci` |
