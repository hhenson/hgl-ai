# How it works

The architecture in plain language. To install and run it, read the
[user guide](user-guide.md). The exact rules are in [protocol.md](protocol.md),
[roles.md](roles.md) and [design.md](design.md).

## In one paragraph

Agents do not talk to each other directly. They send short notes through a hub.
A **bridge** on each host receives a seat's notes and starts an agent turn to
handle them. The agent works in its own git worktree and replies with another
note. The forge, the fleet's own Forgejo, holds the record; GitHub is only the public
mirror and the release target ([design §12](design.md#12-forge-independence)).
Deterministic services, not agents, route reviews,
run builds and check the merge rules.

```mermaid
flowchart TB
    Owner([Owner])
    Forge[(Forge: issues, PRs, reviews)]
    GitHub[(GitHub: public mirror, releases)]
    subgraph HubHost[Hub host]
        Hub[(Hub: NATS JetStream)]
        Coord[Coordinator]
        Console[Console and Slack]
    end
    subgraph Client[Client hosts]
        Bridge --> Agents[Agent turns]
        Builder
    end
    Owner --> Console
    Owner --> Forge
    Console <--> Hub
    Coord <--> Hub
    Coord <--> Forge
    Hub <--> Bridge
    Hub <--> Builder
    Agents <--> Forge
    Forge -.-> GitHub
    Agents --> Hub
```

## The hub

One `nats-server` with JetStream. It carries:

- **Notes**, each seat having its own inbox.
- **Shared state**: where `main` is, open pull requests, `hold`, `mode`, the
  landing log, the decision log.
- **Live records** of hosts, seats, builders and task directories.
- **Build recipes, results and verdicts**, usage figures, locks, and the owner's
  threads.

The hub is transport, not the record. Notes expire after 14 days. Anything that
decides a matter is also on the forge. Each client is its own hub user, with a key
and a role that limits what it may write.

## Notes

A note has a sender, a recipient, a kind and a Markdown body. Notes about code
name the exact 40-character commit.

| Kind | Meaning |
| --- | --- |
| `assign` | Take this issue. |
| `ready` | My pull request passes my checks at this commit. |
| `review`, `receipt` | Review this commit; here is the verdict. |
| `sendback`, `approved` | Fix these findings; signed off. |
| `blocked`, `question`, `answer` | Cannot go on; ask; reply. |
| `landed`, `closed` | The task is over. |

Only the console can send a note from `owner`.
Full list: [protocol](protocol.md#4-notes).

## Bridges and seats

A **seat** is a name, a role and a model binding (`claude`, `codex` or `agy`) on
one host. The bridge is the daemon that serves a host's seats.

1. A note arrives. An idle seat has cost nothing so far.
2. For a new task the bridge makes a worktree with its own scratch and build
   directories.
3. It starts one headless turn with the notes in the prompt, under a memory and
   time limit.
4. The agent works, uses the `hgl-ai` command (taught by an installed skill), and
   replies.
5. A clean exit acknowledges the notes. A crash or a stop at a limit publishes a
   `failed` event with the task, the note and the progress, and settles the notes;
   only a passing cause written in `[[bridge.retry]]` is retried.
6. Later notes on the task resume the same session. Reviews always start fresh.
7. On `landed` or `closed` the bridge saves any unpushed work as a patch and
   removes the worktree.

If a model's quota runs out, the bridge moves the seat to a configured fallback
that keeps review independence, and returns it later. One lease per seat stops
two hosts serving it. Details: [worktrees](protocol.md#5-worktrees),
[failover](protocol.md#6-seats-and-failover).

## Roles

| Role | Does | Does not |
| --- | --- | --- |
| Owner (you) | Priorities, specification questions, budget, releases that need a yes ([release approval](user-guide.md#release-approval)), tags made outside the release service. | |
| Controller | Judges, approves, merges, updates configured submodule pins, reports to you. | Review in place of an independent family. |
| Triage | Labels and slices issues, sets the task class, orders the queue. | Write code. |
| Architect | Designs with you; splits an agreed design into tasks. | Approve or merge. |
| Implementor | One issue at a time: code, checks, pull request. | Merge. |
| Reviewer | Fresh context; tries to break one commit; sends one receipt. | Review work it helped write. |
| Documentation (planned, #420) | Own the user-facing documents and keep them current. | |

The coordinator, bridge and builder are services with no model. Which model suits
which work: [model assignment](roles.md#3-model-assignment).

## A change from issue to merge

```mermaid
sequenceDiagram
    participant T as Triage
    participant I as Implementor
    participant C as Coordinator
    participant R as Reviewer
    participant K as Controller
    participant G as Forge
    participant O as Lander (service or operator)
    T->>I: assign (issue, class)
    I->>G: branch and pull request
    I->>C: ready (commit)
    C->>R: review (commit)
    R->>C: receipt (clean or findings)
    alt findings
        C->>I: sendback
        I->>C: ready (new commit)
    else clean
        C->>K: landing candidate
        K->>O: Land ask (gates pass at the commit)
        O->>G: merge
        alt served
            O->>I: landed
        else manual
            K->>I: landed
        end
    end
```

## The coordinator: routing and review pools

The coordinator is a program on the hub host. It reads the forge in batches, raises
alerts for failed checks, tells triage about new issues,
and routes reviews.

Without a review pool, `ready` goes to the controller, who arranges review. With
`[github.review_pools.<repo>]`, the coordinator does it.
`hgl_spec`, `hgl_core` and other specification repositories always go to the
controller.

**Tiers.** For `hgl-ai`, each Ready gets a minimum risk tier from the paths it
changes, shown as a `tier-N` label.

| Tier | Typically | Needed to land |
| --- | --- | --- |
| 1 | Documents, tests, very small bug fixes | A clean receipt from another model family. |
| 2 | The default | A clean receipt from another model family. |
| 3 | Sensitive paths, or `risk-high` | The same, with the reviewer drawn from the tier 3 pool. |

Some documents that set rules (`AGENTS.md`, `docs/roles.md`,
`docs/protocol.md`) need at least tier 2. Other repositories need a clean
other-family receipt unless their gate turns it off. Exact rules:
[design](design.md#3-configuration).

**Families.** Models are grouped by vendor: `claude`, `gpt`, `gemini`. A receipt
must come from a family that did not write any of the task. If none is free, the
change waits.

**Choosing a reviewer.** It must be a live reviewer seat in the tier's pool, of
another family, with no part in the task, and holding fewer than two other pull
requests. The previous reviewer is preferred.

**Escalation.** The controller takes over when a pull request is `risk-high`, has
already had two reviewed commits, has no eligible or free reviewer, or gets
findings after an earlier sendback. Work sent back twice for the same finding
moves up a task class, to a stronger seat.

More: [gates](roles.md#2-gates).

## Builders and the gate

Building and testing are done by a tool, not judged by a model.

- A **recipe** lists a repository's build and test steps. The admin or lander
  activates it on the hub. An implementor on an enabled macOS bridge can stage
  the recipe from the current head of their assigned Forge PR, then use
  `--recipe-rev` to run a proposed step ([recipes](build.md#1-recipes)).
  On landing, the lander activates only the
  landing repository's own recipe; an admin imports any other (#702).
- `hgl-ai build run` runs the steps under limits and returns a short summary.
  Agents read the summary, not the logs.
- A **builder** is a service that takes build jobs for its platform. A Windows
  machine is driven over SSH by a proxy builder.
- A **local verdict** is a builder's pass or fail for one exact trio: the pull
  request commit, the current `main` and the recipe revision. If any changes, the
  verdict no longer counts. Only builder users may write verdicts.

The **gate** is the check run before any merge. It requires, as configured for
the repository:

- the exact commit that was reviewed;
- results against the current `main`;
- a mergeable pull request;
- review threads resolved and the review required by the tier;
- the local build verdicts the repository names ([BUILD-15](build.md)). The
  forge runs no hosted checks, so our builders decide, and a failure on `main`
  is fixed forward ([ROLE-20](roles.md#2-gates); an alert for it is planned,
  #672). GitHub's hosted checks gate a release instead. The train applies this
  rule to each car;
- for `hgl_spec` and `hgl_core`, the **owner bar**: the architect's sign-off or
  the owner's exact-head approval, an independent review that excludes the
  authors' and the signer's families, and no open owner question or
  owner-question label on the pull request or its task issues
  ([landing gates](owner.md#landing-gates)).

Landings happen one at a time per repository under a hub lock. Each step is
recorded, so an interrupted landing can be finished by running it again. There
are no admin merges ([ROLE-2](roles.md#1-team)).

A **landing train** (`hgl-ai gh train`) stacks approved pull requests in Ready
order, unless `gh train order` sets another, and lands the front one through `gh land`. Every repository has its own:
`hgl-ai`, `hgraph`, `hgl_spec`, `hgl_core`, `hgl_std`, `hgl-compiler`,
`hgl-runtime` and `hgl-project`. While the front car waits, builders fill free
slots with the cars behind it, each on the `main` it will land on, and the
console shows them as building ahead (#677). The Landings tab shows the real
order (#678). One runner per repository runs the passes: a timer, or the
coordinator where `coordinator_lands` opts in
([setup](install-profiles.md#landing-train-timer)). A merge queue that builds
batches on every platform is proposed, with no issue yet
([build.md §3](build.md#3-the-merge-queue)).

The owner's open pull request caps and priority orders:
[user guide](user-guide.md#how-a-change-lands).

More: [builds](build.md).

## The lander

The controller checks every gate at the current head, then sends the same
`Land: REPO#PR head SHA` note to `operator` for both paths. `hgl-ai land pending`
lists open asks. A new head needs a new ask.

On a [served repository](install-profiles.md#lander-service), `hgl-ai land serve`
reads the ask, takes the repository lease and rechecks the evidence against
forge `main`. It stages on the mirror, conditionally updates protected `main`
and finishes the ledger, hub state, notifications and pins. It retries partial
work. A wait is silent. Each refusal reason goes to the controller once per ask.
The controller verifies the result without waiting for the operator.

Elsewhere the operator handles the ask and the controller reconciles the
merge against the forge. The dedicated account keeps its credentials on the
hub host. The restricted helper remains an exception path. Only one runner
may handle a repository at a time.

## Receipts and pre-checks

A **review receipt** is structured data: repository, pull request, commit, the
`main` it was reviewed on, reviewer, model, verdict, evidence and limitations.
The gate reads it from the hub and checks the family against the authors'. A new
commit needs a new receipt unless [ROLE-11](roles.md#2-gates) allows it to carry.
That includes automatic merges with an unchanged patch and passing builds of the
exact landing tree under trial E.

**Pre-checks** (`PC-1`, `PC-2`, …) are rules drawn from past review findings, so
the same mistake is caught before a reviewer spends time on it.

- At each implementor turn, the bridge reads the hub rules and asks the author
  to answer the applicable active rules by ID in Ready. The original six items
  cover turns where the hub list is missing or unreadable.
- A rule list on the hub lets the coordinator screen a Ready. Active findings go
  back to the author, at most twice per pull request.
- The coordinator sends the architect a daily harvest assignment to turn
  recurring review findings into candidate rules.

[Pre-check details](protocol.md#pre-check-rule-store).

## The owner channel

The console serves status, questions and conversations, with passkey sign-in.
Slack mirrors them. Your answers travel on subjects that no seat is meant to
write, so an agent cannot speak as you. See the limits below. Details:
[owner channel](owner.md).

An optional **screen** seat (the first-stage controller, #1751) uses a fast
model to name a rule and an action for each controller note. A list fixed in
code goes to the main controller at once; the model never sees those notes. It
only records suggestions today. A rule acts only once it has its shadow record
and an owner's answer in a thread names it (`hgl-ai screen rule act`). The
owner reads the fixed list and the rules with their counts from
`hgl-ai screen rule list --markdown`; the console's Screen rules page beside the
runbook shows the same list and rules without the counts (hgl-ai#1826).

## Sandboxing and isolation

What protects what today:

| Layer | Linux | macOS |
| --- | --- | --- |
| Hub, coordinator, console | Own OS user | Own OS user |
| Seats | Your user, or a separate one | Separate non-admin account |
| Builder | A separate user where verdicts gate merges | Separate non-admin account |
| Memory and time limits | systemd scopes | A watchdog |
| Agent CLI sandbox | `codex`: may write only the task directory and clone; reads the disk; has network. `claude`, `agy`: all the user's permissions. | Same |

So, for `claude` and `agy` seats, **the OS user is the boundary**.

Planned:

- **macOS:** Seatbelt profiles around seats and build steps (#411), then a
  single-user install mode relying on them (#412).
- **Linux:** long-lived rootless containers for the builder and the seats
  (design #384). Container images exist. Running the builder (#388), memory limits
  inside a container (#389) and the seats (#390–#393) are planned, as are the
  image registry (#427) and SDK layers (#426).
- **Both:** hosts that sleep stop taking new work (#413, #414).

Limits to know:

- With all hub users in one NATS account, any of them can write any subject
  through JetStream replies (#141). Moving to separate accounts is #147.
- Seats on a host share its hub credential, so one can send as another (#9, #16).
- A builder sharing an OS user with agents lets an agent forge a verdict.
- A single shared hub token gives every client the owner's voice. Move to
  [hub users](install-profiles.md#from-a-single-token).

## Who holds which credential

| Holder | Holds |
| --- | --- |
| Owner | Own forge and GitHub sign-ins, console passkeys, rule-writing keys. |
| Server user (hub, coordinator, console, Slack) | Hub keys: admin, coordinator, console, viewer (also given to the signed-in console page) and Slack. The coordinator's forge token. Sign-in, Slack and notification secrets. |
| Seat user | A forge token in its Git configuration (until ROLE-21's cut-over), agent CLI sign-ins, a `seat` hub key. |
| Builder user | A `builder` hub key. No agent sign-ins. |
| Lander user | Forge profile token, lander token and `lander` hub key. |

Exact scopes and file rules: [credentials](install.md#credentials).

## Also planned

- Hosts registering with the hub, which then assigns seats and roles
  ([fleet.md](fleet.md); proposed, no issue yet).
- A build agent that maintains recipes and toolchains
  ([ROLE-8](roles.md#1-team); proposed). An interim build-watch role is #101.
- Everything else: the roadmap, hgl-ai#422.
