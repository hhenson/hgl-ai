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
  it could not decide. Every exception reaches that seat the same way: a failed turn, a
  passed soft limit, a spent allowance, a stall, a build that was not run. The controller
  seat subscribes to no event. It reads the picture as any agent does, through its bridge,
  with `hgl-ai status`.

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
    Ro-->>B: turn result (the pushed head, a build to ask for and its purpose)
    B->>Bu: req.builder.run (ready, head)
    B->>B: publishes evt.bridge.turn (ended), the seat waits on the build
    Bu->>B: note.SEAT build (ready, head, pass or fail, the summary)
    B->>Ro: runs roles turn (the build note)
    alt pass
        Ro->>Ro: checks the tree is clean and the head is the one that passed, runs no model
        Ro->>A: evt.roles.ready (head)
        A->>F: opens or updates the pull request
    else fail
        Ro->>Se: runs the seat adaptor with the builder's summary
    end
```

- Crosses: bridge, roles, tree, cap, seat adaptor, builder, forge adaptor.
- The bridge acknowledges the note when it has published the turn's end, clean or failed.
  A turn that dies is a failed turn. The coordinator decides, by rule, whether it runs
  again, and nothing else retries it (workflow 7).
- No turn waits on a build. The role pushes, asks for the build and ends the turn. The
  builder's `build` note starts the next turn, as `design/` has it (builder 4). The
  verdict is published as well, for the lander and the record.
- A build has a purpose. The role asks for a `ready` build when the agent says the work is
  done. On a pass of that build the role publishes Ready with no model run; on a failure
  the model gets the builder's summary.
- An agent that wants a build before it is done types `hgl-ai build run` and ends its turn
  the same way. That build is `iterate`, of a commit or of the worktree as it stands. Its
  summary goes to the model, and a pass of it never publishes Ready. A worktree build and a
  probe give no verdict: their summary comes back in the note, to that seat only.
- A build that cannot run gives neither a `build` note nor a verdict. It ends in
  `evt.builder.not_run`, with its reason. So nothing goes to the author (builder 8), and
  the seat keeps waiting. The coordinator requeues it by rule. When the watcher reports
  the wait as a stall, the coordinator asks the builder for the same build again
  (`req.builder.again`), and that run's `build` note starts the seat's next turn. Where no
  rule covers the reason, it passes the build to the controller seat, which can ask the
  same.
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
    A->>C: evt.forge.pr (the pull request, at that head)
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
- The coordinator asks for the review when it has both the Ready and the pull request at
  that head. If the adaptor is slow the review waits. It is never asked without a pull
  request to name.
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
- Where the owner's bar for a repository is the architect's (landing 7), the coordinator
  also sends the architect seat a `signoff` note. The sign-off is `evt.roles.signoff` at
  that head. The bridge publishes it only for a seat whose role is architect. The lander
  needs it and a clean receipt, both at the head it lands.

## 4. Build and gate

```mermaid
sequenceDiagram
    participant L as lander
    participant Bu as builder (each platform)
    participant K as checks
    participant F as Forge
    L->>Bu: req.builder.run (gate, head on main, each platform of the unit's gate)
    Bu->>F: git fetch
    Bu->>K: runs checks (one change one unit, contracts only grow)
    Bu->>Bu: finds the unit the change touches, runs that unit's recipe under cap
    Bu->>L: evt.builder.verdict (head, main, tree, recipe, platform, pass or fail)
```

- Crosses: lander, builder, checks, cap.
- The builder runs one unit's recipe: its unit tests, its contract tests and its own
  integration tier. Nothing of another unit is built or run.
- A verdict is evidence about one head merged onto one `main`. The work under it can be
  used again, whoever asked first, when everything the unit's build reads is the same: the
  unit's merged tree, the contracts it names, the kit commit, the recipe, the platform and
  the toolchain. The builder then states a new verdict for the head and `main` asked
  about, in seconds. So the author's build before Ready is usually the gate's work, and
  the gate's verdict is still its own.
- The platforms of a gate come from the root-owned landing settings and from the release
  list, not from the change. A platform is left out only where the settings leave it out
  and the unit's recipe records that, with who decided, when and why (requirement 7). The
  lander reads the record in the head merged onto current `main`, and counts it only if
  `main` has it too. A new record counts only for a platform that no builder can build,
  on the owner's approval of the head. So an older change cannot keep a record that
  `main` has dropped, a change that adds a record does not lower its own gate, and a unit
  that runs only on the Linux hub host is gated on Linux only once its record has landed
  and its row is set. The release list only adds platforms to a gate.
- A gate that was not run is `evt.builder.not_run`. The lander's status shows that gate as
  missing, with the builder's reason. When the watcher reports the wait, the coordinator
  asks the lander again by rule, and the lander asks for the missing gate with a new
  reading of what the gate needs.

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
    L->>F: git merge to main, only if the head and main are still the two proven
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
- When `main` moves, the receipt stands: it is about the head, and the head has not
  changed. The verdict does not stand, so the gate is asked again for the head on the new
  `main`. Where the move touched nothing that the unit's build reads, the builder answers
  from the work it has.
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
- Deploy rolls what runs: services and commands. A change to **contracts** or the **kit**
  has nothing to roll. It reaches a host inside the next unit built with it.
- A version that stops providing a contract is rolled only when no installed version of
  another unit, and none kept for roll-back, still consumes it. So a pin or a kept version
  holds a retirement back.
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
    participant X as each service
    participant C as coordinator
    O->>D: hgl-ai restart HOST
    D->>R: req.rules.set (a restart hold on that host's seats, with no end)
    R->>B: doc.rules (the new revision)
    B->>B: starts no new turn, lets running turns finish
    B->>D: evt.bridge.drain (stopped, the host, that hold, this boot), when the last turn has ended
    B->>B: starts no turn for the rest of this boot, whatever the rules say later
    D->>SM: reboots the host, on that answer only
    SM->>X: starts every service
    X->>X: resumes its durable consumer where it stopped
    B->>B: reads doc.rules, finds the hold, starts no turn
    X->>D: evt.UNIT.up (version, the new boot)
    D->>R: req.rules.set (clears its hold, when every service of the host is up in the new boot)
    R->>B: doc.rules (the hold is gone)
    B->>C: evt.bridge.turn (failed, restart) for a turn that did not survive
    C->>B: note.SEAT again for a turn that failed, by rule
```

- Crosses: deploy, rules, bridge, every unit, coordinator.
- One command for a planned restart. A crash is the same picture from "starts every
  service", with no hold to clear.
- The drain is answered by the one that starts turns. A host has one bridge. It reads the
  revisions of the rules document in order and answers each restart hold on its host
  once, with `evt.bridge.drain`. When the last turn of the host has ended and every seat
  is held under the hold, the answer is stopped. In the same step the bridge stops for
  the rest of that boot: it starts no turn there, whatever the rules document says later,
  and also if the bridge itself restarts. A turn that runs too long is the operator's to
  end or to wait for.
- Deploy acts on that answer alone and never on its own reading of the hold. So a clear
  of the hold by another hand has two possible orders, in the order the bridge reads
  them, and no third. The clear first: the bridge answers not stopped and goes on as
  before, deploy does not reboot, and `hgl-ai restart` says why. The stop first: the
  clear changes the document and starts nothing on that host, and the reboot goes on. No
  turn can start between a stopped answer and the reboot. After the reboot the bridge
  finds no hold and dispatch opens, as the clear asked.
- A host with no bridge has no turn to wait for, and deploy reboots it at once.
- A restart hold has no end. A hold that ended by itself could open dispatch between the
  last report and the reboot, and the host would go down under a new turn.
- The hold stays through the reboot. A bridge that starts reads the rules document, finds
  the hold and starts no turn. Deploy clears the hold when every service of the host has
  published `up` in the new boot. An `up` from before the reboot does not count. A command
  is not a service and publishes none.
- A restart hold that deploy has not cleared inside its stall limit is a stall. The watcher
  reports it, and `hgl-ai hold clear` lifts it in one step. A host that was stopped and
  not rebooted stays stopped, also when its hold is cleared: the clear takes effect there
  at the next boot. Its seats show as stopped and the watcher reports it. Running
  `hgl-ai restart` again, or a reboot by hand, ends it.
- One party runs a failed turn again: the coordinator, by rule, with a new note. The
  bridge acknowledges a note when it has published the turn's end, clean or failed. When
  it starts, it finds each note whose turn it had started and not ended, reports that turn
  as failed (restart), and does not start it again. So the hub's redelivery and the
  coordinator cannot both run a turn.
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
    R-->>A: doc.rules at that revision
    A->>A: records the revision as a commit of the document, with who asked and why
```

- Crosses: owner channel, rules, every reader of the rules document.
- One command. No code change, no host file, no restart, no deploy.
- The current document is on the hub and every revision is recorded on the forge. The
  adaptor reads the document at the revision that the event names, so two changes made
  while the forge is away become two commits. So the hub stays transport, as in `design/`:
  losing it loses no rule that was recorded. The change takes effect first and is recorded
  just after, so a hub lost in between loses that revision. `design/` has it the other way
  round: see page 7.
- A typed value (a cap, a pool, an account order, a hold, a schedule) is checked before it
  is written. A text rule reaches the controller seat with its next turn: the bridge reads
  the rules document and passes the controller's text rules in the turn request.
- The reason is the asker's own text, kept with the change. It is not the owner's words.
  Only the **owner** unit states those, from a face that proved who the owner is or from
  the operator, marked as relayed. A change that rests on an owner's ruling names the
  thread of that ruling.
- `hgl-ai rules revert N` puts back revision N. `hgl-ai rules log` shows every change with
  its reason.
- One exception, by the owner's ruling of 2026-12-18 on hgl-ai#2356 ("OK for now"): landing
  and gate settings stay in a root-owned file that the lander and the coordinator read and
  no agent can write, and changing them
  is an owner step with sudo.

## What a feature looks like across these workflows

A feature never adds a new crossing by itself. It is planned as: the contract that changes,
the unit that provides it, the units that read it. Each is one change, gated alone, landed
by workflow 5 and deployed by workflow 6. The contract lands first. The provider and the
readers are then worked side by side, and the coordinator unblocks each change when what it
waits on has landed. See [the build and change unit](5-build-and-change.md).
