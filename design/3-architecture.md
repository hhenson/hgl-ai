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
        Hub[(Hub<br/>NATS JetStream)]:::tool
        Coord[Coordinator]
        Landing[Landing<br/>gate and train]
        Forge[(Forge<br/>Forgejo)]:::tool
    end

    subgraph WorkHosts["Work hosts: Linux, macOS, Windows"]
        Bridge[Bridge]
        Role[Roles]
        Seat[Seats]
        Agents[Agent turns<br/>vendor CLIs]:::tool
        Builder[Builder]
    end

    Owner <--> Console
    Owner <--> Operator
    Operator <--> Hub
    Owner <--> Slack
    Slack <--> Hub
    Console <--> Hub
    Coord <--> Hub
    Landing <--> Hub
    Hub <--> Bridge
    Hub <--> Builder
    Bridge <--> Role
    Role <--> Seat
    Seat --> Agents
    Role -- "branches, pull requests" --> Forge
    Coord -- "reads" --> Forge
    Landing -- "merges" --> Forge
    Builder -- "fetches" --> Forge
    Forge -- "release" --> GitHub

    classDef tool stroke-dasharray: 5 5
```

Solid boxes are ours. Dashed boxes are established tools we lean on.

- On a work host a turn passes through three layers. The bridge routes notes and tracks
  seats. The role is what we want done: it prepares the task, then checks and files the
  result. The seat is the worker that runs the model.
- Agents reach nothing but their role. They do not talk to each other, to the forge or
  to the owner.
- The hub host runs the shared services. Work hosts run agents and builds. One machine can
  be both.
- The forge is the record. The hub is transport: nothing that decides a matter lives only
  there.
- GitHub is the public face. It changes only when the owner releases.

## A change, from issue to `main`

```mermaid
flowchart LR
    Issue([Issue]) --> Triage[Triage<br/>sets complexity and risk]
    Triage --> Assign(Coordinator<br/>binds it to a seat with the capability)
    Assign --> Write[Implementor<br/>writes the change]
    Write --> Push(Implementor role<br/>commits, pushes, opens the pull request)
    Push --> Build(Builder<br/>builds and tests)
    Build -- "fail" --> Write
    Build -- "pass" --> Route(Coordinator<br/>pre-checks, picks a reviewer)
    Route --> Review[Reviewer<br/>another model family]
    Review -- "findings" --> Write
    Review -- "clean" --> Train(Lander<br/>builds it on top of those ahead;<br/>the forge merges in order)
    Train --> Main([main])
```

Square boxes spend model tokens. Round boxes are tools and spend none. A model sizes the
work, a model writes it, a model reviews it. Everything between is a tool.

## People and roles

| Who | Does | Never |
| --- | --- | --- |
| Owner | Sets priorities and budget, answers questions, decides the specification, tags releases. | |
| Operator | The owner's interactive assistant. Reads the state, deploys, runs what the owner asks, steps in where the tooling cannot. | Stands in for the normal flow. |
| Architect | Designs with the owner. Splits an agreed design into tasks. | Approves or merges. |
| Triage | Labels and orders issues, and sets each one's complexity and risk. Batches questions for the owner. | Writes code. |
| Implementor | One issue at a time: code and pull request. Asks a builder for every build. | Merges. Builds or tests the code itself. |
| Debugger | On request, debugs a failed build beside the builder. Reports the cause and a proposed fix. | Commits to the branch. |
| Reviewer | Starts fresh, tries to break one commit, gives one receipt. | Reviews work its own family wrote. |
| Controller | Decides which seats have which capability. Handles what the rules could not. Reports to the owner. | Does the routine flow. Decides for the owner. |

The owner is a person. The operator is a model session at the owner's side. The rest are
roles, each bound to a seat: a worker with the capability for it.

## Components

| Component | Purpose | Why it must exist | Leans on | Ours |
| --- | --- | --- | --- | --- |
| [Hub](components/hub.md) | Carries notes and shared state between hosts. | Agents on different machines and vendors must hand work over without polling or talking directly. (O1, O2, O5) | NATS JetStream | The kinds of note. What the shared state means. |
| [Bridge](components/bridge.md) | Delivers notes to the right seat, tracks which seats are live, and starts, stops and hands them over. | Work must reach a seat without a model polling, and an upgrade must lose nothing. (O1, O2, O5) | The hub, systemd and launchd | The host's seat table. |
| [Roles](components/roles.md) | What we want a worker to do: prepares the task, then checks and files the result. Bound to a seat with the capability. | The model should only think. Branch, forge and checking work must be done one way, by tools. (O1, O2, O3, O8) | git, the forge's API, the agent CLIs' skill files | The roles, their shared steps, which seats have which capability. |
| [Seats](components/seats.md) | The workers. Each is a family, a model and a thinking level, run behind one interface, with its cost, qualities, capabilities and record. | Vendors change and strong models are scarce. Limits, failures and costs must be seen the same way for all. (O1, O2, O6) | The vendors' agent CLIs, OS limits and sandboxes | Seat definitions, one adapter per vendor. |
| [Coordinator](components/coordinator.md) | Runs the routine flow by rules, review included. | Routing by a model costs tokens and goes wrong. (O1, O2, O5) | The forge's API, the hub | The routing rules and the review rules: independence, risk tiers, which reviewer, full or delta. |
| [Review](components/review.md) | Catches defects before `main`, at the least cost: mechanical pre-check, an optional light-model pre-check, then a model review. | AI-written code needs a check by a different model, and that check must not repeat itself. (O3, O1) | The forge's pull-request reviews | The pre-checks, what a reviewer does, the request and the receipt. |
| [Builder](components/builder.md) | Builds and tests every change, by tool, on every platform. Reports in a few lines. Debugs a failure on request. | A build is mechanical: an implementor never builds, and no model runs a build or reads its log unless asked to debug. (O1, O3) | Each repository's build tools and debuggers, ssh, the forge's commit statuses | Recipes, summaries, verdicts, the debug request and report. |
| [Forge](components/forge.md) | Holds the record: code, issues, pull requests, reviews, merges. Part of hgl-ai, installed and configured by it. | The fleet's volume needs a record we control, and its protections enforce our rules for `main`. (O2, O3, O4, O7) | Forgejo. GitHub for the public face and publishing. git | Its whole configuration and operation. One interface to any forge. The release back to GitHub. |
| [Landing](components/landing.md) | Gets approved changes onto `main` in order, each proven on the `main` it lands on. The forge does the merge. | Changes that pass alone can still break `main` together. (O3, O2, O1) | Forgejo's merge, merge-when-green, branch protection and required statuses | The train, the checks the forge cannot express, what follows a merge. |
| [Owner channel](components/owner-channel.md) | Where the owner sees the fleet and speaks to it: the console, Slack, or the operator, a local AI session at the owner's side. | The owner must decide and see without reading logs or asking an agent to explain. (O4, O5) | Slack, passkeys, phone push and email, the forge's own pages, a local agent session | The console. The operator's inbox, skill and limits. |
| [Usage](components/usage.md) | Knows what each subscription has left and what the work costs. | Tokens cannot be reduced if they are not counted. (O1, O5) | Each vendor CLI's own usage report | One record per account. The cost of a landed change. |
| [Install](components/install.md) | Sets up, checks and upgrades a fleet. | A fleet on many machines must be repeatable, and not tied to this one. (O6, O2, O7) | Homebrew, systemd and launchd, a private network, OS accounts | The installer and `doctor`. |

## Lines that always hold

- An agent holds no forge credential and nothing that can move `main`.
- Only the owner channel carries the owner's words.
- Only a builder states a build result. Only a reviewer of another family states a review
  result.
- `main` moves only through the landing gate, or by the owner's own hand.
- Every receipt and every verdict is about one exact commit.
- Nothing that decides a matter lives only on the hub.
