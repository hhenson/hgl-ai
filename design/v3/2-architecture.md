# 2. The target architecture

Status: agreed by the owner, 2026-12-18.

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
        Bridge[bridge<br/>delivers notes, runs seats]
        Roles[roles<br/>one turn]
        Seats[seat adaptors<br/>one per vendor]
        CLIs[Vendor CLIs]:::tool
        Builder[builder<br/>builds a tree]
        Tester[tester<br/>tests what was built]
        Tree[tree<br/>one tree for each task]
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
    Bridge -- "runs, for a login's usage" --> Seats
    Roles -- "runs" --> Tree
    Bridge -- "runs, for an override" --> Tree
    Roles -- "runs" --> Cap
    Builder -- "runs" --> Tree
    Builder -- "runs" --> Cap
    Builder -- "artifacts" --> Tester
    Tester -- "runs" --> Cap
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
| **coordinator** | Decides the next step of each task, by rule, with no model. | Assignments, review requests, send-backs, land requests. | Hub host. |
| **lander** | Moves `main`, one change at a time, by the landing rules. | `main` and the lander's mark beside it. The landing record. | Hub host. |
| **forge adaptor** | Translates between the hub and the forge. | Everything written through the forge API. Forge events on the hub. | Hub host. |
| **scheduler** | Says when each timed job is due, by a tick. It does none of the work. | Ticks. | Hub host. |
| **watcher** | Looks for what is stuck and says so. | Stalls. | Hub host. |
| **usage** | Counts what each account has left and what work costs. | The usage record. | Hub host. |
| **owner** | Holds the owner's words: questions, answers and threads. | Threads and answers. | Hub host. |
| **notifier** | Tells the owner what happened: what is urgent at once, the rest in a digest and a report. | What was sent, and whether it arrived. | Hub host. |
| **console** | Shows the fleet to the owner and takes the owner's input, on the web. | Nothing: it reads documents and sends requests. | Hub host. |
| **slack** | The same, in Slack. | Nothing. | Hub host. |
| **bridge** | Delivers each note to its seat by starting a turn. Starts, stops and hands over seats. | A host's seat states. Turn starts and ends. | Every work host. |
| **roles** | Runs one turn: prepares the task, runs the seat, checks and files the result. | Ready, receipt, blocked, done, question, an ask for a debug or for tests. | Every work host. |
| **seat adaptors** | Run one vendor's model once, behind one interface. One unit for each vendor. | A run's result and usage. | Every work host. |
| **tree** | Keeps the one tree of each task on a host: where it is worked and where it is built. | A host's task trees, with their build output. | Every work and build host. |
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

Building, testing and debugging are skills as well: text that **roles** gives a seat, so
that its model knows how to ask for a build, how to write and run a custom test, and how
to debug. No role compiles or tests in its own turn. A build goes through the **builder**
and a test through the **tester**. A debugger and a test writer are seats that work over a
copy of a built tree. v3 only names the three skills, which the owner accepted on
2026-12-18: their text is written as part of the implementation design.

A way out is a contract, not a unit. Every unit that can hold work back offers the same
request, `req.<unit>.override`, and states the same record
([page 3](3-contracts.md#the-way-out)). Only the operator may send it.

Review is a workflow, not a unit. The coordinator chooses the reviewer. The reviewer role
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
| lander needs the builder's result, the tester's verdict and, where the risk tier asks for one, a reviewer's receipt. | `main` moves only on proof, or on the operator's override, which is the lander's way out. |
| tester needs the builder's artifacts. | A test runs what was built. It does not need the source. |
| bridge runs roles, roles runs a seat adaptor, the adaptor runs a vendor CLI. | A turn is three jobs: deliver, do the role's work, run the model. Each is a command contract, so each can change alone. |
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
- 112 of the 133 numbered features and requirements of `design/`. The twenty-one that v3
  draws again are listed, each with its reason, on [page 7](7-from-design.md).
- The established tools: NATS JetStream, Forgejo, git, systemd and launchd, the vendors'
  agent CLIs.
- The roles, and the commands the agents and the operator type. `hgl-ai note send` stays
  `hgl-ai note send`.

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
