# 4. The key workflows

Status: proposed.

Each workflow shows the units it crosses and the contract at each crossing. Names are those
of [the contracts](3-contracts.md): `evt.` is an event, `req.` a request, `note.` a note to
a seat, `doc.` a document, and "runs" a command. In the pictures a name in capitals, such as
`note.SEAT`, stands for one seat or unit. Every message passes through the hub; the hub is
left out of the pictures.

An event names no receiver. In the pictures its arrow points at the unit that reads it in
that workflow.

Four things hold in all of them:

- A unit acts on a message it reads and states what it did as an event. It calls no other
  unit.
- The forge adaptor records events on the forge by itself. No unit asks it to, except for
  a write that records no event: a new issue, a comment, a label.
- **state** folds every event into the picture. It is drawn only where a unit reads it.
- A role speaks to the hub only through the bridge that ran it. In the pictures an arrow
  from **roles** to a hub unit is a checked message that the role hands to its bridge, and
  that the bridge stamps and publishes.

## 1. Task intake and dispatch

```mermaid
sequenceDiagram
    participant F as Forge
    participant A as forge adaptor
    participant S as state
    participant C as coordinator
    participant R as rules
    participant U as usage
    participant B as bridge
    F->>A: webhook, issue labelled ready
    A->>S: evt.forge.issue
    S-->>C: doc.state.task
    R-->>C: doc.rules (caps, capabilities, holds, account order)
    U-->>C: doc.usage.account
    S-->>C: doc.state.seat (who is free)
    C->>B: note.SEAT assign
    C->>A: evt.coordinator.decision (task, step, reason)
    A->>F: label claimed, one comment
```

- Crosses: forge adaptor, state, coordinator, bridge. Reads: rules, usage.
- The coordinator decides from three documents and one event. The same inputs give the same
  decision.
- No rule fits: the coordinator sends the task to the controller seat as a note, with what
  it could not decide.

## 2. A turn

```mermaid
sequenceDiagram
    participant B as bridge
    participant Ro as roles
    participant T as tree
    participant Se as seat adaptor
    participant F as Forge
    participant Bu as builder
    participant A as forge adaptor
    B->>B: note.SEAT arrives, hold and usage checked (doc.rules, doc.usage.account)
    B->>Ro: runs roles turn (turn request)
    Ro->>T: runs tree make
    Ro->>Se: runs the seat adaptor (run request, under cap)
    Se-->>Ro: started, usage, result
    Ro->>F: git push
    Ro-->>B: turn result (the pushed head, a build to ask for)
    B->>Bu: req.builder.run (iterate, head)
    B->>B: publishes evt.bridge.turn (ended), the seat waits on the verdict
    Bu->>B: evt.builder.verdict (head)
    B->>Ro: runs roles turn (the verdict)
    alt pass
        Ro->>Ro: checks the tree is clean and the head is the one that passed, runs no model
        Ro->>A: evt.roles.ready (head)
        A->>F: opens or updates the pull request
    else fail
        Ro->>Se: runs the seat adaptor with the builder's summary
    end
```

- Crosses: bridge, roles, tree, cap, seat adaptor, builder, forge adaptor.
- The bridge acknowledges the note only when the turn result is in. A turn that dies leaves
  the note in place.
- No turn waits on a build. The role pushes, asks for the build and ends the turn. The
  verdict starts the next turn. On a pass the role publishes Ready with no model run; on a
  failure the model gets the builder's summary.
- An agent that wants a build before it is done types `hgl-ai build run` and ends its turn
  the same way.
- The model sets nothing a tool can set. The role sets the task and the head, and the
  bridge stamps the seat and the role.
- A spent allowance is a result of the seat adaptor, not a crash. The bridge marks the seat
  limited and publishes `evt.bridge.turn` (failed, allowance). The coordinator moves the
  task by rule.

## 3. Review

```mermaid
sequenceDiagram
    participant Ro as roles (author)
    participant C as coordinator
    participant R as rules
    participant B as bridge
    participant Rv as roles (reviewer)
    participant A as forge adaptor
    participant L as lander
    Ro->>C: evt.roles.ready (head)
    R-->>C: doc.rules (who may review what)
    C->>B: note.REVIEWER review (pull request, head, full or delta)
    B->>Rv: runs roles turn
    Rv->>C: evt.roles.receipt (head, clean or findings)
    Rv->>A: evt.roles.receipt
    A->>A: posts the review at that head
    alt findings
        C->>B: note.AUTHOR sendback (findings, head)
    else clean
        C->>L: req.lander.land (pull request, head)
    end
```

- Crosses: roles, coordinator, bridge, forge adaptor, lander. Reads: rules.
- A receipt names one head. A push makes `evt.forge.pr` (head moved), and every unit that
  holds a receipt or a verdict for the old head drops it. One exception, as in `design/`: a
  receipt carries over a merge of `main` that touches none of the reviewed code. The lander
  makes no such merge, so this arises only when an author merges `main` to settle a
  conflict.
- The first review of a change is full. A re-review is a delta: the named findings and
  their fix.
- The mechanical pre-check has already run when the reviewer is asked. It is the first
  steps of the recipe, so its findings came back to the author with the verdict, at no
  reviewer cost. A finding that recurs is added there.
- Where a row of the rules document asks for it, a light seat first checks the change
  against a short list. That is one more review note, to a cheaper seat.
- Which family reviews which author, and when a second review is asked, are rows of the
  rules document. Changing them is workflow 8. What a landing needs for each risk tier is
  a landing setting, which the owner sets and the coordinator and the lander both read.

## 4. Build and gate

```mermaid
sequenceDiagram
    participant L as lander
    participant Bu as builder (each platform)
    participant K as checks
    participant F as Forge
    L->>Bu: req.builder.run (gate, head on main, the unit's platforms)
    Bu->>F: git fetch
    Bu->>K: runs checks (one change one unit, contracts only grow)
    Bu->>Bu: finds the unit the change touches, runs that unit's recipe under cap
    Bu->>L: evt.builder.verdict (head, main, tree, recipe, platform, pass or fail)
```

- Crosses: lander, builder, checks, cap.
- The builder runs one unit's recipe: its unit tests, its contract tests and its own
  integration tier. Nothing of another unit is built or run.
- A verdict for the same tree, recipe and platform is reused, whoever asked first. So the
  author's build before Ready is usually the gate's build.
- A unit that runs only on the Linux hub host is gated on Linux only.

## 5. Landing

```mermaid
sequenceDiagram
    participant C as coordinator
    participant L as lander
    participant Bu as builder
    participant F as Forge
    participant A as forge adaptor
    participant B as bridge
    C->>L: req.lander.land (pull request, head)
    L->>L: checks the evidence (the review its risk tier needs at this head, a pass on each platform for this head on this main, no blocking thread, the owner's bar)
    L->>A: evt.lander.status (each prerequisite holds, is missing or fails)
    opt main moved since the verdict
        L->>Bu: req.builder.run (gate, head on the new main)
        Bu-->>L: evt.builder.verdict
    end
    L->>F: git merge to main, only if main is still the one proven
    L->>A: evt.lander.landed (head, main before, main after)
    A->>F: closes the issue, one comment
    L->>C: evt.lander.landed
    C->>B: note.AUTHOR landed
    C->>C: unblocks the next change of the feature
```

- Crosses: coordinator, lander, builder, forge adaptor, bridge.
- The lander is the only unit with the right to push `main`. It lands one change at a time
  for each repository.
- The lander merges the reviewed head and never pushes to an author's branch. So the head
  that a receipt names is the head that lands, and an author does not chase `main`. Only a
  real conflict goes back to the author.
- The lander's job ends at the merge. What follows is done by the units that read
  `evt.lander.landed`. The builder takes the landed recipe. The coordinator closes the
  task and, where another repository pins the landed one, sends a `pin` note. The role
  that takes a `pin` note runs no model, and its change goes through the gate like any
  other.
- A merge by the owner's own hand goes round the lander, by the owner's right on the
  forge. The lander records it as `evt.lander.landed`, marked as the owner's, so what
  follows a landing follows it too.
- When a change lands, the coordinator clears `blocked` on the changes that waited on it.
  That is how a feature moves down its dependency order with nobody watching.

## 6. Deploy

```mermaid
sequenceDiagram
    participant L as lander
    participant Bu as builder
    participant D as deploy
    participant H as deploy agent (each host)
    participant X as the unit
    participant N as notifier
    L->>Bu: evt.lander.landed (unit, main)
    Bu->>D: evt.builder.verdict (artifact of the unit at its version)
    D->>Bu: req.builder.run (rehearsal of the release set with the new version)
    Bu-->>D: evt.builder.verdict
    D->>H: req.deploy.roll (unit, version)
    H->>X: installs the version, restarts that unit only
    X-->>H: health (version, checks)
    alt healthy
        H->>D: evt.deploy.rolled
    else not healthy
        H->>X: installs the version before, restarts
        H->>D: evt.deploy.rolled_back
        D->>D: pins the unit at the version before (req.rules.set, with the reason)
        H->>N: evt.deploy.rolled_back, which the notifier pushes to the owner
    end
```

- Crosses: lander, builder, deploy, the unit itself, rules, notifier.
- After a roll-back the unit stays pinned at the version before. The pin is a row of the
  rules document: the owner sees it with its reason and lifts it in one command.
- One unit is rolled at a time, and only it restarts.
- The rehearsal is the one place where units run together (V11). A failure there means a
  contract lacks an example. The fix adds the example, then fixes the unit.
- A change to the rules document is not a deploy.

## 7. Restart and recovery

```mermaid
sequenceDiagram
    participant O as Operator
    participant D as deploy
    participant R as rules
    participant B as bridge
    participant SM as systemd or launchd
    participant X as each unit
    participant C as coordinator
    O->>D: hgl-ai restart HOST
    D->>R: req.rules.set (a hold on that host's seats, which lifts by itself)
    R->>B: doc.rules (the new revision)
    B->>B: starts no new turn, lets running turns finish
    D->>SM: reboots the host when its turns have ended (doc.state.seat)
    SM->>X: starts every unit
    X->>X: resumes its durable consumer where it stopped
    X->>C: evt.UNIT.up (version)
    B->>C: evt.bridge.turn (failed, restart) for a turn that did not survive
    B->>B: the hold is over, because this bridge started after it was set
    C->>B: note.SEAT again for a turn that failed, by rule
```

- Crosses: deploy, rules, bridge, every unit, coordinator.
- One command for a planned restart. A crash is the same picture without the first five
  lines.
- Nothing is lost, because a unit acknowledges a message only after it has published the
  result. Nothing is done twice, because every handler keys its work by the message's id.
- A unit keeps nothing only in memory that another unit needs. **state** can be deleted and
  rebuilt from the events.

## 8. An owner adjustment to the rules

```mermaid
sequenceDiagram
    participant Ow as Owner
    participant Ch as console, slack or operator
    participant R as rules
    participant C as coordinator, bridge, any reader
    participant A as forge adaptor
    Ow->>Ch: "hgl-ai may have 6 open pull requests"
    Ch->>R: hgl-ai rules set caps.open_prs.hgl-ai 6 --reason "..."
    R->>R: checks the value against the rules schema
    R->>C: doc.rules (the new revision)
    C->>C: uses the new value at its next decision
    R->>A: evt.rules.changed (key, revision, by, reason)
    A->>A: records the revision as a commit of the document, with who asked and why
```

- Crosses: owner channel, rules, every reader of the rules document.
- One command. No code change, no host file, no restart, no deploy.
- The current document is on the hub and every revision is on the forge. So the hub stays
  transport, as in `design/`: losing it loses no rule. The change takes effect first and
  is recorded just after. `design/` has it the other way round: see page 7.
- A typed value (a cap, a pool, an account order, a hold, a schedule) is checked before it
  is written. A text rule is read by the controller seat at its next turn.
- `hgl-ai rules revert N` puts back revision N. `hgl-ai rules log` shows every change with
  its reason.
- One exception, by the owner's ruling of 2026-12-18 on hgl-ai#2356 ("OK for now"): landing
  and gate settings stay in a root-owned file that the lander and the coordinator read and
  no agent can write, and changing them
  is an owner step with sudo.

## What a feature looks like across these workflows

A feature never adds a new crossing by itself. It is planned as: the contract that changes,
the unit that provides it, the units that read it. Each is one change, gated alone, landed
by workflow 5 and deployed by workflow 6, and the coordinator starts the next when the one
before has landed. See [the build and change unit](5-build-and-change.md).
