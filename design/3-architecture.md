# Architecture

## The system

```mermaid
flowchart TB
    Owner([Owner])
    Operator[Operator<br/>local AI session]
    Slack[Slack]:::tool
    GitHub[(GitHub<br/>public face)]:::tool

    subgraph HubHost["Hub host"]
        Console[Console]
        Notifier[Notifier]
        Hub[(Hub<br/>NATS JetStream)]:::tool
        Coord[Coordinator]
        Projector[State projector]
        Sched[Scheduler]
        Watcher[Watcher]
        Usage[Usage service]
        Landing[Landing<br/>gate and train]
        Adaptor[Forge adaptor]
        Forge[(Forge<br/>Forgejo)]:::tool
    end

    subgraph WorkHosts["Work hosts: Linux, macOS, Windows"]
        Bridge[Bridge]
        Role[Roles]
        Seat[Seats]
        CLI[Vendor CLIs]:::tool
        Builder[Builder]
    end

    Owner <--> Console
    Owner <--> Operator
    Owner <--> Slack
    Operator <--> Hub
    Slack <--> Hub
    Console <--> Hub
    Hub -- "events, ticks" --> Notifier
    Notifier -- "push, digest, report" --> Owner
    Coord <--> Hub
    Projector <--> Hub
    Sched -- "ticks" --> Hub
    Watcher <--> Hub
    Usage <--> Hub
    Landing <--> Hub
    Hub <--> Bridge
    Hub <--> Builder
    Bridge <--> Role
    Role <--> Seat
    Seat <--> CLI
    Hub <--> Adaptor
    Adaptor -- "records; brings events back" --> Forge
    Role -- "git push" --> Forge
    Landing -- "updates branches" --> Forge
    Builder -- "fetches" --> Forge
    Forge -- "release" --> GitHub

    classDef tool stroke-dasharray: 5 5
```

Solid boxes are ours. Dashed boxes are established tools we lean on.

- The hub host runs the shared services. Work hosts run agents and builds. One machine can
  be both.
- The hub and the forge are part of hgl-ai: it installs and runs both.
- On a work host a turn passes through three layers. The bridge routes notes and tracks
  seats. The role is what we want done: it prepares the task, then checks and files the
  result. The seat is the worker that runs the model.
- Agents reach nothing but their role. They do not talk to each other, to the forge or
  to the owner.
- The forge is the record, and it does the merges. The hub is transport. Parts publish
  what they decide as events; the forge adaptor alone records them on the forge.
- Code moves by git, never over the hub. Roles check out, commit and push; builders
  fetch; the lander updates branches. All of them use git directly against the forge.
- An event names no receiver. Each responder does one job: the state projector builds the
  shared picture, the usage service counts, the watcher publishes stalls, the notifier
  tells the owner. The scheduler only publishes ticks. See
  [who listens](components/hub.md#events-and-who-listens).
- GitHub is the public face. It changes only when the owner releases.

## A change, from issue to `main`

```mermaid
flowchart LR
    Issue([Issue]) --> Triage[Triage<br/>sets complexity and risk]
    Triage --> Assign(Coordinator<br/>binds it to a free seat<br/>with the capability)
    Assign --> Write[Implementor<br/>writes the change]
    Write --> Push(Implementor role<br/>commits, pushes,<br/>opens the pull request)
    Push --> Build(Builder<br/>builds and tests)
    Build -- "fail" --> Write
    Build -- "pass" --> Route(Coordinator<br/>pre-checks, picks a reviewer)
    Route --> Review[Reviewer<br/>another model family]
    Review -- "findings" --> Write
    Review -- "clean" --> Train("Lander<br/>the train: built on<br/>main plus those ahead")
    Train --> Merge(Forge<br/>merges in order)
    Merge --> Main([main])
```

Square boxes spend model tokens. Round boxes are tools and spend none. A model sizes the
work, a model writes it, a model reviews it. Everything between is a tool.

## People and roles

| Who | Does | Never |
| --- | --- | --- |
| Owner | Sets priorities and budget, answers questions, decides the specification, tags releases. | |
| Operator | Works the system as the owner's hand, through the same commands as everyone. Relays the owner's words, marked as relayed. Prepares a privileged step as one command for the owner to run. | Decides for the owner. Uses a back door. |
| Architect | Designs with the owner. Writes the specification and signs off its own changes, as an author does. Splits an agreed design into tasks. | Merges. Approves work it did not write. |
| Triage | Labels and orders issues, and sets each one's complexity and risk. Batches questions for the owner. | Writes code. |
| Implementor | One issue at a time: code and pull request. Asks a builder for every build. | Merges. Builds or tests the code itself. |
| Debugger | On request, debugs a failed build beside the builder. Reports the cause and a proposed fix. | Commits to the branch. |
| Reviewer | Starts fresh, tries to break one commit, gives one receipt. Runs its challenge code as probes on a builder. | Reviews work its own family wrote. Builds or tests code itself. |
| Controller | Decides which seats have which capability. Handles what the rules could not. Reports to the owner. | Does the routine flow. Decides for the owner. |

The owner is a person. The [operator](components/owner-channel.md#the-operator) is a local
AI session at the owner's side. The rest are [roles](components/roles.md), each bound to a
[seat](components/seats.md) with the capability for it.

## Components

| Component | Purpose | Why it must exist | Leans on | Ours |
| --- | --- | --- | --- | --- |
| [Hub](components/hub.md) | Carries notes, events and shared state between hosts. | Agents on different machines and vendors must hand work over without polling or talking directly. (O1, O2, O5) | NATS JetStream | The kinds of note and event. What the shared state means. The state projector, which builds the shared picture from events. |
| [Bridge](components/bridge.md) | Delivers notes to the right seat, tracks the host's seats, and starts, stops and hands them over. | Work must reach a seat without a model polling, and an upgrade must lose nothing. (O1, O2, O5) | The hub, systemd and launchd | The host's seat table. |
| [Roles](components/roles.md) | What we want a worker to do. A role prepares the task, runs its seat, then checks and files the result. | The model should only think. Branch, forge and checking work must be done one way, by tools. (O1, O2, O3, O8) | git, the vendors' skill files | The roles, their shared steps, which seats have which capability. |
| [Seats](components/seats.md) | The workers. Each is a family, a model and a thinking level, run behind one interface, with its cost, qualities, capabilities and record. | Vendors change and strong models are scarce. Limits, failures and costs must be seen the same way for all. (O1, O2, O6) | The vendors' agent CLIs, OS limits and sandboxes | Seat definitions, one adapter per vendor. |
| [Coordinator](components/coordinator.md) | Runs the routine flow by rules, review included. | Routing by a model costs tokens and goes wrong. (O1, O2, O5) | The hub | The routing rules and the review rules: independence, risk tiers, which reviewer, full or delta. The watcher, which publishes stalls. |
| [Scheduler](components/scheduler.md) | Says when each timed job is due, by publishing a tick. | Timers kept inside the parts cannot be seen or triggered in one place. (O2, O5, O8) | The hub | The registered schedules and their ticks. |
| [Review](components/review.md) | Catches defects before `main`, at the least cost: mechanical pre-check, an optional light-model pre-check, then a model review. | AI-written code needs a check by a different model, and that check must not repeat itself. (O1, O3) | The forge's pull-request reviews | The pre-checks, what a reviewer does, the request and the receipt. |
| [Builder](components/builder.md) | Builds and tests every change, by tool, on every platform. Reports in a few lines. Debugs a failure on request. | A build is mechanical: an implementor never builds, and no model runs a build or reads its log unless asked to debug. (O1, O3) | Each repository's build tools and debuggers, ssh, the forge's commit statuses | Recipes, summaries, verdicts, the debug request and report. |
| [Forge](components/forge.md) | Holds the record: code, issues, pull requests, reviews, merges. Part of hgl-ai, installed and configured by it. | The fleet's volume needs a record we control, and its protections enforce our rules for `main`. (O2, O3, O4, O7) | Forgejo. GitHub for the public face and publishing. git | Its whole configuration and operation. The forge adaptor, which records events and brings the forge's events back, through one interface to any forge. The release back to GitHub. |
| [Landing](components/landing.md) | Gets approved changes onto `main` in order, each proven on the `main` it lands on. The lander runs the train. The forge does the merge. | Changes that pass alone can still break `main` together. (O1, O2, O3) | Forgejo's merge at a named head, merge when checks pass, branch protection and required statuses | The lander: the train and the checks the forge cannot express. The pin updater and the recipe refresher, which act after a merge. |
| [Owner channel](components/owner-channel.md) | Where the owner sees the fleet and speaks to it: the console, Slack, or the operator, a local AI session at the owner's side. | The owner must decide and see without reading logs or asking an agent to explain. (O4, O5) | Slack, passkeys, phone push and email, the forge's own pages, a local agent session | The console. The notifier. The operator's inbox, skill and limits. |
| [Usage](components/usage.md) | Knows what each subscription has left and what the work costs. | Tokens cannot be reduced if they are not counted. (O1, O5) | Each vendor CLI's own usage report, the hub's events | The usage service: one record per account, the forecast, the cost of a landed change. |
| [Install](components/install.md) | Sets up, checks and upgrades a fleet. | A fleet on many machines must be repeatable, and not tied to this one. (O2, O6, O7) | Homebrew, systemd and launchd, a private network, OS accounts | The installer, `doctor`, the upgrade. |

## Lines that always hold

- An agent holds no forge credential and nothing that can move `main`.
- Only the owner channel carries the owner's words.
- Only a builder states a build result. Only a reviewer of another family states a review
  result.
- `main` moves only through the landing gate, or by the owner's own hand.
- Every receipt and every verdict is about one exact commit.
- Nothing that decides a matter lives only on the hub.
- A part that publishes an event knows nothing of who listens.
