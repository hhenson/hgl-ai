# 4. The key workflows

Status: agreed by the owner, 2026-12-18. Workers that are bound to a task, in place of
standing seats: decided by the owner, 2026-12-19 (hgl-ai#2445, decisions 1 to 15).
Workflows 1, 2, 3, 4, 5, 9, 10 and 11 are changed to it, and workflows 12 and 13 are new.
Workflow 14, the fleet seen by task, was asked by the owner on 2026-12-19 (hgl-ai#2449).
Workflow 15, the chat, and the last point of workflow 8 were agreed by the owner on 2026-12-23
(hgl-ai#3857). In workflow 6, the rights before a roll and the standby follow the architect's
ruling of 2026-12-23 (hgl-ai#4065). In workflow 3, a dispute at the same head was decided
by the owner on 2026-12-22 (hgl-ai#3082); the Ready's text and new comments in later
rounds, merging `main` into the branch (workflow 2) and delta reviews after `main` moved
follow the architect's ruling of 2026-12-23 (hgl-ai#3082). Workflow 16, a triage pass,
follows hgl-ai#4061.

Each workflow shows the units it crosses and the contract at each crossing. Names are those
of [the contracts](3-contracts.md): `evt.` is an event, `req.` a request, `note.` a note to
a seat, `doc.` a document, and "runs" a command. In the pictures a name in capitals, such as
`note.SEAT`, stands for one seat or unit. `note.impl-TASK` is a note for a task's
implementor, and `note.review-TASK` one for its reviewer: a worker is named by its role
and its task, `<repo>#N` ([page 2](2-architecture.md#seats-and-workers)). Every message
passes through the hub; the hub is left out of the pictures.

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
    F->>A: webhook, issue with a start label
    A->>S: evt.forge.issue
    S-->>C: doc.state.task
    R-->>C: doc.rules (caps, the count and the limits, the model mix, holds, account order)
    U-->>C: doc.usage.account (what each account has left, and the host of its login)
    B-->>C: doc.bridge.seat (the bindings in force), evt.bridge.seat (limited, bound, cleared)
    C->>B: req.bridge.bind (impl-TASK, its first binding, the account, the model, this host)
    B-->>C: done, the binding is written
    C->>A: evt.coordinator.decision (task, step, reason, the binding)
    C->>B: note.impl-TASK assign, which names that decision
    A->>F: records the decision where configured
```

- Crosses: forge adaptor, state, coordinator, bridge. Reads: rules, usage.
- The coordinator decides from the picture, the rules, what each account has left and the
  bindings in force. The same inputs give the same decision.
- The coordinator checks `start_labels` where set and binds a worker for the task,
  `impl-<repo>#N`. The mix gives the model for the class. The coordinator compares
  remaining allowance within an offer. Each account is one login on one host (the
  owner, 2026-12-19, decision 15), so the account gives the host. Where the order and what
  is left leave more than one account, the coordinator takes first a host where the task
  has been worked, which the bindings of the task’s workers show. Then, among those hosts
  and among the others alike: the host of the worker's last binding, the fewest workers
  bound, the first by name. That is the history of the bindings and no reading of the
  places: a place that only a build made gives no preference. The bridge of that host
  writes the binding, and the worker's first note follows.
- A task is started only while the fleet's count, N, has room for it. N counts the
  tasks in hand and not their workers: a task takes one place from this decision until
  it lands or closes (the owner, 2026-12-19, hgl-ai#2452), but for the time that it only
  waits for the owner's answer (the owner, 2026-12-24, hgl-ai#4401). A worker is bound
  only while its account's limit has room. Where N or the limit has none the task waits,
  and `hgl-ai status` says for what.
- A task with an open question to the owner is not started, and one that is started gets
  nothing new until the question is answered, withdrawn or closed (the owner, 2026-12-24,
  hgl-ai#4503). A turn that runs finishes, and the turn that takes the answer is not held.
  The task then goes on by itself.
- A new task is started only while its reviews, and those of the tasks with a place of N,
  can still be bound. A review takes no place of N. For each stage that the rules ask of
  a task it takes an account that offers a model of a family which wrote none of that
  task, with room in its limit. Room in N does not show it: two implementors can hold
  the only accounts of two families, where each one's review needs the other's. A task
  that cannot be started so waits, and `hgl-ai status` names the stage and the family
  that it waits for.
- The decision is published before the note that it sends, and the note names it. So a
  note never arrives ahead of its reason, and a restart between the two sends the note
  of a decision that is on the hub.
- No rule fits: the coordinator sends the task to the controller seat as a note, with what
  it could not decide. Every exception reaches that seat the same way: a failed turn, a
  passed soft limit, a spent allowance, a stall, a build or a test run that was not run.
  The controller seat reads the picture through its bridge with `hgl-ai status`.
  A worker’s commands cannot list or read documents through that relay.

## 2. A turn

```mermaid
sequenceDiagram
    participant B as bridge
    participant Ro as roles
    participant T as tree
    participant Se as seat adaptor
    participant F as Forge
    participant Bu as builder (this host)
    participant Te as tester
    participant A as forge adaptor
    B->>B: note.SEAT arrives, hold and usage checked (doc.rules, doc.usage.account)
    B->>Ro: runs roles turn (turn request)
    Ro->>T: runs tree make (the task's tree, kept from the turn before)
    opt assign, send-back without conflict.base (unless the branch has left its about.head), or matched ready failure
        Ro->>F: clean merge of origin's main (if [roles] merge_main)
    end
    Ro->>Se: runs the seat adaptor (run request, under cap)
    Se-->>Ro: started, usage, result
    Ro->>F: the round end: commits what the turn left, clean merge of origin's main if a ready build is asked, git push
    Ro-->>B: turn result (the pushed head, the handoff record, the Ready plan)
    alt tested-alone (default)
        B->>Bu: req.builder.run (ready, the task's tree at the pushed head)
        B->>B: writes the handoff record, publishes evt.bridge.turn (ended), the seat waits
        Bu->>T: runs tree make (the same tree), and builds in it
        Bu->>Te: evt.builder.built (ready, head, built, the artifacts, the release tests to follow)
        Te->>Te: runs the unit's release tests on the artifacts
        Te->>B: note.SEAT test (ready, head, pass or fail, the summary)
        B->>Ro: runs roles turn (the test note)
        alt pass
            Ro->>Ro: checks the tree is clean and the head is the one that passed, runs no model
            Ro->>A: evt.roles.ready (head)
            A->>F: opens or updates the pull request
        else fail
            Ro->>Se: runs the seat adaptor with the tester's summary
        end
    else flow omits tested-alone
        B->>B: writes the handoff record, publishes evt.bridge.turn (ended)
        B->>A: evt.roles.ready (pushed head)
        A->>F: opens or updates the pull request
    end
```

- Crosses: bridge, roles, tree, cap, seat adaptor, builder, tester, forge adaptor.
- The bridge acknowledges the note when it has published the turn's end, clean or failed.
  A turn that dies is a failed turn. The coordinator decides, by rule, whether it runs
  again, and nothing else retries it (workflow 7).
- Before each Ready the implementor runs the test programs of the crates it changed,
  the project's list checks and the cases the issue names (hgl-ai#6517). Where the
  project calls for a selection, it runs the programs that cover the change. It can
  build and test with Cargo, fix a failure and run again in the same turn. It still
  hands in if a check is unavailable or it believes a failure is unrelated, naming
  the check and the reason in Ready.
- Only the builder and tester supply the build result and verdict for Ready and landing.
  For a unit the role chooses the host’s OS and processor or the first platform listed
  in `unit.toml`, unless the author selects another. The builder uses the pushed commit.
  The tester runs the tests on a compatible host.
- The build runs in the task's own tree, the one the agent works in. No second checkout
  is made. The tree keeps its build output from one build to the next, so each build
  compiles only what changed.
- While a seat waits on a build or a test run that it asked for, the bridge starts no
  other turn in that task's tree. A note for that task stays until the note of the build
  or the run has come. Task closure ends the wait. An `assign` ends it once no try
  can give a result. The operator can end it with `bridge end wait` (`req.bridge.run`).
- No turn waits for the builder or tester. The role pushes, asks for the build and ends
  the turn. A note starts the next turn, as `design/` has it (builder 4): the tester's
  `test` note when the code built, the builder's `build` note when it did not. The
  build's result and the verdict are published as well, for the record.
- The builder's job is over when the code builds. The tester then runs the unit's release
  tests on what was built.
- The author gives a one-line headline. The bridge uses the Ready needs fixed at
  turn start. With `tested-alone` the role asks for a `ready` build and publishes Ready
  on the matching release pass without a model run. On failure the model gets the
  summary. A live waiver for this head can end the wait. A flow omitting that need
  allows Ready on push. [Pin updates](../../units/roles/README.md#pins) use their own
  push check and no Ready build.
- An implementor ends a turn with `hgl-ai roles run-build` to ask for an `iterate`
  build of the pushed head. With `--tests A,B` the request names steps of the unit's
  test recipe. The tester takes that selection from `evt.builder.built` on success.
  The summary goes to that seat and a pass never publishes Ready.
- A build or a test run that cannot run gives no note and no result. It ends in
  `evt.builder.not_run` or `evt.tester.not_run`, with its reason. So nothing goes to the
  author (builder 8), and the seat keeps waiting. The coordinator requeues it by rule.
  The watcher triggers `req.builder.again` or `req.tester.again` for a worker’s outstanding
  ask. The coordinator counts tries from the original ask under `stall_limits.not_run_tries`.
  Exhaustion or an invalid request goes to the controller. A new assignment can end the
  wait. The reply of a run that still counts starts the next turn.
- The model sets nothing a tool can set. The role sets the task and the head, and the
  bridge stamps the seat and the role.
- **Every turn ends with the round end** (the owner, 2026-12-19). The role commits what
  the turn left and pushes it, and forms the worker's handoff record, which the bridge
  writes. Neither is the model's choice, and a turn that failed ends so too, one that a
  spent allowance ended among them. So between turns the tree is clean at a pushed head,
  and the handoff record is current before anything can go wrong. `design/` has the
  commit and the push at the end of every turn (roles 4). v3 makes it a step that no
  turn can leave out, since a tree that is shared rests on it.
- **A round end that failed is owed.** A push that the forge refused, or a restart that
  cut the turn short, leaves commits or edits on one host only. The turn's end says that
  its round end is not done, and the worker's document says so, with the host. That host's
  bridge runs the round end again, alone, with no note and no model: at once, and when it
  starts. Where the forge still refuses, the worker's next turn there is given the
  refusal, and its round end pushes what is owed. Work that a turn left is that turn's,
  whoever commits or pushes it. The turn's end stays as it was published, once. That its
  round end was done is a statement of its own, which names the turn that owed, its
  binding, its family and the head committed for it. The next turn starts at that head.
  Until the forge has the push, no other worker takes a turn in that tree, and the worker
  is bound again only on its own host. The watcher reports one that stays owed. Where the
  host is gone, the operator's `step` with `--over` binds the worker over it, and the
  record says that work was left on that host.
- **The role brings `main` into the task's branch** (the architect, 2026-12-23,
  hgl-ai#3082). At the start of a turn that takes an assignment, a send-back without
  `conflict.base`, or a matched failure of a `ready` build or test, the role merges the tip
  of origin's `main` when it has moved. This excludes a send-back whose
  `about.head` names a head the branch has left (hgl-ai#7324). A Ready build can be
  running at the present head. A landing conflict carries its own `conflict.base`.
  The prompt names the commit and the files both sides changed. For a `ready` build the
  role merges origin’s `main` again at the round end before pushing, so the build, Ready
  and review share a head. Other turns leave `main` alone, including the pass turn and
  review rounds. A `ready` build or a review may be running at the head, and
  moving the head before a review would make a new head with no build and no Ready (the
  merge before the `ready` build covers it, and the gate builds on the `main` of that
  moment). Only a clean merge is kept: on a conflict the role undoes it, goes on without
  it, and names the conflicted files in the prompt. A failed run undoes a merge that
  nobody worked on, and a merge does not overwrite an ignored local file. Controlled by
  `[roles] merge_main` in the host file, default `true`, read at each use.
- A worker's turn continues its session, in the tree that **tree** gives for the turn: the
  task's, or one apart, such as a reader's. The turn request carries the binding:
  the account, the model and the session. A new session starts with the context layers in
  their order: the core, the project's, the role's, and then the task
  ([page 2](2-architecture.md#context-in-layers)). The task's text comes with the turn
  request: the issue with its thread, the findings of its reviews and the handoff
  record. The bridge takes them from documents, which do not expire as notes do.
- A spent allowance is a result of the seat adaptor, not a crash. The bridge marks the seat
  limited and publishes `evt.bridge.turn` (failed, allowance). The coordinator binds the
  worker again on another account, by rule, and the bridges hand its state over
  (workflow 12).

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
    R-->>C: doc.rules (who may review what, the stages of a review, the model mix)
    opt the first review of this change
        C->>B: req.bridge.bind (review-TASK, an account and a model of another family)
    end
    C->>B: note.review-TASK review (pull request, head, full or delta, and in later rounds the Ready's text)
    B->>Rv: runs roles turn (the reviewer's session, a tree clean at that head)
    Rv->>C: evt.roles.receipt (head, clean or findings)
    Rv->>A: evt.roles.receipt
    A->>A: posts the review at that head
    alt findings
        C->>B: sendback note to the seat that wrote, impl-TASK or a control seat (findings, head)
        opt first Ready at the same head after findings (dispute, once for each head and stage)
            Ro->>C: evt.roles.ready (the same head, naming the disputed findings and why)
            C->>B: note.review-TASK review (same stage reviewer, the same head, delta, that receipt's findings, the Ready's text)
            B->>Rv: runs roles turn (the same session, answer each disputed finding)
            Rv->>C: evt.roles.receipt (the same head, clean or findings, disputes)
            Rv->>A: evt.roles.receipt
            A->>A: posts the review at that head
            alt findings
                C->>B: sendback note (findings, head, only a new head enters review again)
            else clean, next review stage required
                C->>B: next stage review note, e.g. review-final-TASK (binding if first, pull request, the same head)
            else clean, last stage
                C->>L: req.lander.land (pull request, head)
            end
        end
    else clean, next review stage required
        C->>B: next stage review note, e.g. review-final-TASK (binding if first, pull request, head)
    else clean, last stage
        C->>L: req.lander.land (pull request, head)
    end
```

- Crosses: roles, coordinator, bridge, forge adaptor, lander. Reads: rules.
- The coordinator asks for the review when it has both the Ready and the pull request at
  that head. If the adaptor is slow the review waits. It is never asked without a pull
  request to name.
- A receipt names one head. A push makes `evt.forge.pr` (head moved) and the new
  head needs its own gate. A stage accepting `merge` can count a clean receipt
  across a merge of `main` only under the [lander’s carry rule](../../units/lander/docs/sources.md#sources).
  Prove the visits and both findings cutoffs, disjoint changes at every step and
  the same full PR diff by path, mode and object ID. This applies to a conflict
  repair or a routine merge by **roles** (workflow 2). A merge of `main` after findings
  still makes a new head with no clean receipt, so a later Ready enters a delta review
  (with an empty delta where nothing else changed).
- The first review of a change is full. A re-review is a delta: the named findings and
  their fix. A later round stays a delta although `main` moved (the architect, 2026-12-23,
  hgl-ai#3082): **roles** compares the merge of the earlier reviewed head and `main` with
  the merge of the new head and the same `main`, so the difference is what the author
  changed. The prompt names the old and the new `main`, and the files of the change that
  `main` changed too; if the author only took in `main`, the delta is empty and the prompt
  says so. If either merge conflicts, or the stack predecessor differs, the review shows
  the whole diff.
- **In every round after a reviewer's first, the reviewer hears the author's answer and
  new issue comments** (the architect, 2026-12-23, hgl-ai#3082). Every later review note,
  at a new head as well as in a dispute at the same head, carries the text of the Ready it
  is for in its `text`, quoted as the author's words. The coordinator reads it from the
  event stream (`EVT`) at the Ready's place, and if `EVT` no longer has it the note says
  so. That text is not part of what makes an ask new: a second Ready at a head that is
  being reviewed asks for no second review. The reviewer's prompt says that the Ready is
  the author's claim, and a ruling counts only where it is a comment on the issue or text
  on `main`. New comments come from **roles**, not from the coordinator: the bridge gives
  a reviewer the task's thread in every round, and in a later round **roles** prints each
  comment made or edited since the note of the reviewer's previous round (from the turn's
  history, the newest `note.review` with another id, or all comments if none is there).
- One reviewer for a pull request (the owner, 2026-12-19). `review-<repo>#N` is bound at
  the first review of the change and takes every later round, in the session that it
  has. So it keeps its context from round to round, and is cleared with the task. It has
  nothing of the author's session, as review 6 has it, and its family is one that wrote
  none of the change.
- **Who wrote a change is what the bridge recorded,** not what a Ready says (the
  architect, hgl-ai#2420, comment 85606). The bridge stamps every turn with the family
  of its model and with whether it could write the task's branch (`evt.bridge.turn`).
  The author's families are those of all such turns: the implementor's, under each of
  its bindings, and a control seat's on a task that it works itself. The coordinator
  chooses the reviewer against them and the lander checks the receipt against them.
- **A part of that history is not enough.** Each such turn's end names the head at which
  it started and the head that its round end left. The lander counts a review only where
  the turns that it holds make an unbroken chain from `main` to the reviewed head. A turn
  whose event was lost or set aside, and a push by another hand, break the chain. Then who
  wrote the change is not known, the review is missing, and the status names the head at
  which the chain breaks. The bridge can give the missing turns again from the workers'
  documents (`hgl-ai bridge override turns TASK`), which keep each turn's end as it was
  published.
- **A link is the turn that wrote, not the turn that pushed.** A turn's end names the head
  that its round end left, pushed or not. Where a first account could not push and a
  second pushes its commit with a fix, the first turn's link ends at that commit and the
  second starts there. The first turn's end is never published again: where it left its
  work uncommitted, the head of its link is in the bridge's statement that its round end
  was done, which the chain then needs too. With the first turn's end missing the chain
  breaks, so the first family never reviews its own work.
- A send-back goes to the seat that wrote: `impl-<repo>#N`, or for a task that a control
  seat works itself, a design or a change to a layer, that seat. Such a task has no
  implementor, and none is bound for it. A pin update's worker answers nothing: what fails
  on its change goes to an implementor that the coordinator binds for it (workflow 5).
- A final round, where the rules ask for one, is a worker of its own,
  `review-final-<repo>#N`. It is bound when the reviewer's receipt is clean, and it has
  none of the reviewer's context. Which changes get a final round, and which model takes
  it, are rows of the rules document: today that is the Astra final. The lander is asked
  when the last stage is clean.
- **A Ready at the same head after a send-back is a dispute** (the owner, 2026-12-22,
  hgl-ai#3082, thread `q-cfef3acf`: the coordinator asks the same reviewer once to answer
  each disputed finding, and after that round only a new head enters review again). By the
  architect's readings of that ruling (hgl-ai#3082, 2026-12-22 and 2026-12-23), a dispute
  is the first Ready at head `H` after a send-back for findings at `H`; a Ready at `H`
  after a failed gate or a conflict changes nothing. A send-back for findings tells the
  author how to dispute and that it runs once for each head. The ask is a delta review at
  `H` to the reviewer that sent the change back, in its session. The note carries that
  receipt's findings at `H` (not omitting receipts at the current head) and the Ready's
  `text`, which names the disputed findings and says why; the coordinator does not read
  them, so no contract changes (`evt.roles.ready` and `note.review` have what is needed).
  The prompt tells the reviewer to answer each disputed finding rather than reviewing the
  whole diff again. The answer is a receipt at `H`: clean moves the change on, to the
  final round or the lander (clean only if nothing stands); findings go back once more,
  and that send-back says that only a new head enters review again. `disputes` records the
  outcome of each finding with a rule id, and the verdict decides. This runs once for each
  head and each stage: the coordinator records the ask as its decision for `H`, so
  `coordinator why TASK` shows it and a restart does not ask again, and a later Ready at
  `H` waits for a new head (a merge of `main` makes a new head, so it does not limit an
  author who disputes again after `main` moved; each such round costs a build and a review
  of an empty delta). A final round takes the same route: `review-final-<repo>#N` answers
  a dispute of its own findings. Under the architect bar, an architect's objection
  (`evt.roles.blocked` at that head) goes back to the author as findings do. If the
  send-back quotes some of the objection's own text, the first Ready at the same head
  disputes it and prompts one new sign-off request. An empty objection or a send-back
  with only a heading or truncation notice waits for a new head or the architect's
  sign-off. A second objection goes back once more. Only a new head then enters review.
- A review starts only from the head that its note names. On the host where the task is
  worked, **tree** gives the reviewer a tree of its own at that head, also when the
  implementor's tree is ahead of it (hgl-ai#8146). The implementor's tree is neither moved
  nor claimed. On a host where the task is not worked, the first reader takes the task's
  tree, put at that head, if nobody has it. Where a build or another reader does, it gets
  a tree of its own there too. So the reviewer sees no edit that is not committed. Its run
  writes nothing in the tree that it reads. Its own tree has no build output, is kept for
  its next rounds and goes with the task's place ([tree](3-contracts.md#tree)).
- The two turns still do not overlap: while a reviewer's turn runs, the bridge starts no
  turn of the implementor on that host (hgl-ai#8157).
- On the default Ready path the build recipe's mechanical pre-check has run before
  review. Its summary goes to the author. A finding that recurs is added there.
- A reviewer does not build or test. Code that it writes to challenge the change is a
  custom test (workflow 9), on a probe branch of its own, as review 5 and builder 12 have
  it. It writes that code in the task's test tree, never in the task's tree.
- Where a row of the rules document asks for it, a light check comes first, against a
  short list. That is one more review note, to a worker of its own on a cheaper model,
  `review-light-<repo>#N`.
- Which family reviews which author, and when a second review is asked, are rows of the
  rules document. Changing them is workflow 8. The coordinator checks the live join needs
  and the lander checks the landing needs. See [flow at join and landing](../../contracts/README.md#flow-at-join-and-landing).
- Where the applicable policy requires the architect’s sign-off, the coordinator
  also sends the architect seat a `signoff` note. On a dispute the note names the
  objection by its EVT place, quotes it and carries the author's Ready text. The sign-off
  is `evt.roles.signoff` at that head. The bridge publishes it only for a seat whose role
  is architect. The designer is a role of its own and states none. The lander needs it and a clean
  receipt where required, both at the head it lands.

## 4. Build, test and gate

```mermaid
sequenceDiagram
    participant L as lander
    participant Bu as builder (each platform)
    participant K as checks
    participant T as tree
    participant Te as tester
    participant F as Forge
    L->>Bu: req.builder.run (gate, head on main, each platform of the unit's gate)
    Bu->>F: git fetch
    Bu->>T: runs tree make or copy (a tree of the task on this host, at the merge)
    Bu->>K: runs checks (one change one unit, contracts only grow)
    Bu->>Bu: finds the unit the change touches, builds it by its build recipe, under cap
    Bu->>L: evt.builder.built (head, main, tree, recipe, platform, built or failed)
    opt full gate
        Bu->>Te: evt.builder.built (built, the artifacts, the release tests to follow)
        Te->>Te: fetches the artifacts, runs the unit's release test recipe, under its own caps
        Te->>L: evt.tester.verdict (the build, the test recipe, pass or fail)
    end
```

- Crosses: lander, builder, checks, tree, cap, tester.
- Building and testing are two jobs with two owners (the owner, 2026-12-18). The builder
  builds one unit by its build recipe, and when the code builds its job is over. The
  tester runs the selected release tests on the artifacts. A nightly tick selects the
  nightly suites separately, with no release verdict for a gate, Ready or roll.
- The tester needs the artifacts and not the source. It runs with resources of its own:
  its own caps, and another host where the tests need one.
- A full gate's pass on a platform is two statements about the gated tree on one `main`:
  the builder's, that it built, and the tester's verdict. The work under either can be
  used again, whoever asked first, when everything the unit's build reads is the same: the
  unit's merged tree, the contracts it names, the kit commit, the recipe, the platform,
  the toolchain and the steps that were skipped. For the release unit that takes in the
  build of each artifact it packs. The builder then states a new result for the head and
  `main` asked about, in seconds. The tester finds the same artifacts under the same test
  recipe and states a new verdict from the work it has. Work that a fresh attempt
  replaced, by an override, is never used so, and a result that states it counts for
  nothing from that override on. The record of the work says that it was replaced, and
  the lander reads that record before it merges, since the fresh result may be stated
  for another asker. A gate goes first to a builder
  that holds the task's tree. So on the author's platform the gate's work is usually the
  work of the `ready` build, and the gate's result is still its own.
- **tree** normally prepares the gate merge from the two commits the build names.
  Only a builder's gate can use the [advertised staged head](../../units/tree/README.md)
  by fast-forward from a base on `main` ancestral to that head. Away from the author's
  host the builder can use the task's tree for that gate.
  On the author’s host the work of the `ready` build can answer the gate where the merge
  changed nothing that the unit's build reads. Only where it did does the builder build
  in the task's gate tree, `<repo>#N-gate`, which starts from the tree's build output.
- The landing settings choose the gate and its platforms. See [which gate](../../units/lander/docs/gate.md#which-gate)
  and [the test plan](../../units/lander/docs/review.md#a-step-left-out) for selection and
  omissions. A repository gate can select steps by paths. Compile-only proof records
  the tree and base for work ahead. The live [group policy](../../contracts/README.md#compile-group-gates)
  reader is pending.
- A gate whose build or tests were not run is `evt.builder.not_run` or
  `evt.tester.not_run`. The lander's status shows that gate as missing, with the reason.
  A refusal can start a wait for a new landing request. The coordinator counts retries
  under the live stall limits. A fresh look on the new `main` can use work that still
  counts. See [work that was not run](../../units/coordinator/docs/not-run.md#work-that-was-not-run).

## 5. Landing

```mermaid
sequenceDiagram
    participant C as coordinator
    participant O as Operator
    participant L as lander
    participant Bu as builder and tester
    participant F as Forge
    participant A as forge adaptor
    participant B as bridge
    alt by the evidence
        C->>L: req.lander.land (pull request, head)
        L->>A: req.forge.refresh-risk and any required req.forge.refresh-owner-review
        L->>L: checks the applicable needs, exact head, base and evidence
        L->>A: evt.lander.status (each prerequisite holds, is missing or fails)
        opt main moved since the gate
            L->>Bu: req.builder.run (gate, head on the new main)
            Bu-->>L: evt.builder.built, then evt.tester.verdict
        end
        L->>F: protected update of main and mark after the receiver checks the evidence
    else by the operator's override
        O->>L: req.lander.override (merge, pull request, head, the reason)
        L->>L: checks the landing settings name this sender and the head is the one named
        L->>A: evt.lander.status (each prerequisite as it stands, set aside by the override)
        L->>F: protected update of main and mark after the receiver checks the attempt
    end
    L->>A: evt.lander.landed (head, main before, main after, each unit touched and its gate's platforms, and for an override who, why and what did not hold)
    A->>F: closes the issue, one comment
    L->>C: evt.lander.landed
    C->>B: note.WORKER landed, to every worker of the task, which clears it
```

- Crosses: coordinator, lander, builder, tester, forge adaptor, bridge.
- The lander can land a train together. The receiver checks the proposed update at commit.
  See [the last check](../../contracts/README.md#last-check-before-the-atomic-update).
- **The landing rules include the operator's override** (the owner, 2026-12-18). It is
  one command, `hgl-ai land override merge PR HEAD --reason "..."`, and one typed record:
  this pull request, at this head, with who asked and why. It is the first of the ways
  out, which every unit has in the same shape (workflow 11). The lander then lands that head
  though a prerequisite is missing or fails. It is the one step for a fault in the flow
  itself or an exceptional case: a gate that cannot run, a reviewer family that is away,
  a defect in a check.
- An override sets the evidence aside and nothing else. It goes ahead of the landings
  that wait for evidence, and waits only for a merge that is under way. It is answered
  once. Either it lands, marked as an override on the hub and on the forge with each
  prerequisite that did not hold, so it can be found and looked at again. Or it is
  refused, with the reason: the head has moved, or git cannot merge it onto current
  `main`. A refused override is spent. An override changes no rule.
- One change, one unit (V6) is among what an override can set aside. `checks` refuses a
  change that crosses units, so its builds fail and it cannot land by the rules. Landed
  by an override, it is recorded with that check among what did not hold, and
  `evt.lander.landed` names every unit that it touches. Each of them is then built and
  proven at the landed commit. That build does not run the check again: it is a check of
  a change, and an artifact is built of a unit on `main`. They are rolled
  one at a time (workflow 6).
- What landed by an override is proven before it is installed. Every landed unit is built
  and tested for its artifact at the landed commit, and deploy rolls only a version that
  passed (workflow 6). Only deploy's own way out sets that aside, as a second step with a
  record of its own (workflow 11). A change to **contracts** or the **kit** has no
  artifact: it meets its proof in the next build of a unit that uses it.
- The administrator controls the landing file and who may override. The hub accepts a
  landing override from the operator’s identity alone. The bridge sends none for a role.
  A live rule changes the policy for subsequent decisions. A single override leaves the
  policy in force. See [workflow 8](#8-an-owner-adjustment-to-the-rules).
- The lander merges the reviewed head and never pushes to an author's branch. So the head
  that a receipt names is the head that lands, and an author does not chase `main`. Only a
  real conflict goes back to the author.
- When `main` moves, the receipt stands: it is about the head, and the head has not
  changed. The gate does not stand, so it is asked again for the head on the new `main`.
  Where the move touched nothing that the unit's build reads, the builder and the tester
  answer from the work they have.
- The lander publishes `evt.lander.landed`. The builder takes the landed recipe. The
  coordinator closes the task and, where another repository pins the landed one, sends
  a `pin` note. The role that takes it runs no model and its change goes through the gate
  like any other. Its worker is `pin-<repo>#N`, bound to a host and to no account.
  Its turns are stamped as any worker’s, with no family. Its push adds no writer to
  the chain. Where no family wrote a change, a receipt of any family counts.
  The pin worker runs under the bridge’s own user.
- **A pin update that fails becomes a task.** The pin worker answers no finding. Where the
  gate fails on a pin update, or a review of it has findings, the coordinator sends it
  nothing and binds an implementor for the change, `impl-<repo>#N`. That is the start of a
  task: it is made only while N has room and the reviews can still be bound, and the task
  holds a place of N from that decision (the architect, hgl-ai#2447, comment 87071). Until
  then the pin update waits for room in the count, and the picture says so. The
  implementor's first note is the send-back, and it works on from the head that the pin
  worker pushed.
- A merge by the owner's own hand goes round the lander, by the owner's right on the
  forge. The lander records it as `evt.lander.landed`, marked as the owner's, so what
  follows a landing follows it too.
- In a repository that v3 serves, a blocked implementor, or a blocked reviewer with a
  standing request, can name [what it waits for](../../contracts/README.md#what-a-blocked-task-waits-for).
  The coordinator keeps that in `doc.coordinator.waiting.<repo>.<n>`, and starts the
  worker again once every entry is over ([waits](../../units/coordinator/docs/waits.md)).
- A landing clears the task's workers. Each gets its `landed` note, and the turn that the
  note starts runs no model: what the worker's handoff record holds for a context layer
  is sent on (workflow 13), the task's place on that host is removed, the session is
  forgotten, the handoff record goes and the worker is gone. On a host that has no
  worker of the task, the builder or the tester has the place removed. A place goes
  whole, and only when no turn, build or test run has a tree of it: the builder and the
  tester end what they still run of a task that is over as not run, and whichever held
  the place removes it then. A mark stays on the host, so work that arrives late makes
  no place for that task again. A gate's merge that a failed gate left in the gate tree
  holds no place back: it is made from two commits that the forge holds. Only a worker's
  own work that the forge lacks does.
- Clearing a worker ends every binding of it. A session that an earlier binding kept,
  because the one after it was never proven, is forgotten then, with its bundle, by the
  bridge of its host: at once, or when that host is back. No model runs for it.
- From the landing on the task holds no place of N, and its workers count in no limit. A
  task that closes is cleared the same way.

## 6. Deploy

```mermaid
sequenceDiagram
    participant L as lander
    participant Bu as builder
    participant Te as tester
    participant D as deploy
    participant I as install (the hub's host)
    participant H as deploy agent (each host)
    participant X as the unit
    participant N as notifier
    L->>Bu: evt.lander.landed (each unit touched, main, the platforms of its gate)
    Bu->>D: evt.builder.built (artifact of the unit at its version)
    Bu->>Te: evt.builder.built (the same, with the release tests to follow)
    Te-->>D: evt.tester.verdict (the artifact, at the landed commit)
    opt unit is rolled by deploy (not install, integration, console or release)
        D->>I: runs install rights (the files of each version in use)
        I-->>D: the hub has the rights that this version needs
        D->>H: req.deploy.roll (unit, version)
        H->>X: installs the version, starts it beside the old process
        X-->>H: health (version, checks)
        alt healthy
            H->>X: tells the old process to stop
            H->>D: evt.deploy.rolled
        else not healthy
            H->>X: installs the version before, stops the new process
            H->>D: evt.deploy.rolled_back
            D->>D: pins the unit at what was put back, by version and build (req.rules.set, with the reason)
            H->>N: evt.deploy.rolled_back, which the notifier pushes to the owner
        end
    end
```

- Crosses: lander, builder, tester, deploy, install, the unit itself, rules, notifier.
- After a roll-back the unit stays pinned at what was put back, by version and build.
  The pin is a row of the rules document: the owner sees it with its reason and lifts it
  in one command.
- One unit is rolled at a time, and only it restarts.
- Deploy rolls a version only when it built and passed its release tests at the landed
  commit. After a landing by the rules, the builder and the tester state that from the
  gate's work, in seconds. After an override it is the first proof, and a version that
  fails it is not rolled: `hgl-ai deploy status` says why, and the coordinator passes the
  failure to the controller seat. Before it rolls,
  deploy reads the record of the work under each proof. Work that a fresh attempt
  replaced is no proof, also where the fresh result was a gate's: deploy asks again and
  is answered from the fresh work. The landing names each unit that it touched and the
  platforms of that unit's gate, and each artifact is built on each of them. By the rules
  a landing touches one unit. One by an override can touch more: each is proven so, and
  they are rolled one at a time.
- Deploy rolls what runs: services and commands, but for **install**, **integration**,
  **console** and **release**, which a person renews. A change to **contracts**, the **kit**
  or a library has nothing to roll. Its gate builds and tests the units that use it, also
  through another library, and rolls none of them. It reaches a host inside the next unit built with it, so by a landing
  of that unit, which is built with the kit and the libraries of its own commit (V4).
  [What a landing cannot roll out](#what-a-landing-cannot-roll-out) lists each such step.
- A version that stops providing a contract is rolled only when no installed version of
  another unit, and none kept for roll-back, still consumes it. So a pin or a kept version
  holds a retirement back.
- A roll has release tests and an automatic way back (V11).
  No test of the units together comes before it.
- The way back acts only when a new version fails its health check.
  It does not catch two units that misunderstand each other while both look healthy.
  That shows in live work, and a person rolls back with one command, `hgl-ai deploy rollback UNIT`.
  The fix is in the unit that is wrong.
  Where the contract's examples did not cover the case, the missing example is added first.
- A change to the rules document is not a deploy.

### Rights before the version that needs them

- A unit's rights on the hub are made from its `unit.toml` and the `hub.toml` files of
  **contracts**. The build's record carries them, as they stand at the landed commit.
- Before a roll, deploy runs `install rights` on the hub's host. The hub reads its file
  again, and no connection closes. The unit waits until the hub has the new rights. If
  the hub refuses them, it keeps the old ones, and `hgl-ai deploy status` says why.
- **A right comes with the first version that has it and goes with the last.** The
  versions that count are those in use: wanted, installed or kept for roll-back. So the
  version before finds its rights when it is put back.
- **A version brings the rights of its own unit and of no other.** Example: a landing
  takes `req.forge.find` from the bridge. The right goes when no bridge in use has it,
  after two rolls of the bridge. If each version brought the rights of all units, it
  would stay until every unit had rolled twice.
- **A landing cannot give every right.** The [install card](3-contracts.md#install) lists
  what `install rights` may give. All else stays a person's step, `install apply`.
  Otherwise one landed line could give an agent the operator's ways or the owner's word.
  Example: a landing lets the bridge send `req.rules.set`. The new bridge waits,
  `hgl-ai deploy status` names the right, and all other units roll.

### What a landing cannot roll out

Each step here needs a person after the landing, or before the next one can pass.
The last column says what is missing, and decides nothing.

| Step | Who does it today | Why | What would make it automatic |
| --- | --- | --- | --- |
| **A newer `install`** | The operator stages the reviewed build in the service login of each host. Root runs a reviewed copy for the steps that are root's. | It gives the rights on the hub, and its own list says which ones deploy may have given. A landed line could widen that list. | The list kept by root, apart from the program, so that a new version cannot widen it. |
| **The `integration` unit** | Nobody yet: the tree has its contracts and no unit. The [install card](3-contracts.md#install) plans `install integration FILE`, as root. Until then `ci/v3-nightly.sh` runs the tier. | Its login has more rights than the tester's sandbox. | A helper of root's for that login, which takes only a proven order of deploy. |
| **`console` and `release`** | Root, with `install console FILE` and `install release FILE`. | Each has a login of its own, with keys that no agent may reach. A helper that the hub's login may use would end that. | An agent of deploy in that login, which takes deploy's signed order and nothing else from the hub's login. |
| **A fix in the kit, a library or the contracts** | An author, with a landing of each unit that needs it. For an urgent fix the operator orders them. | A landing of the kit, a library or the contracts names no unit, so nothing is rolled. A unit's version is the commit that last changed the unit. | A version that counts the kit, the libraries and the contracts too, and a landing that names each unit built with them. |
| **A right beyond the unit's own** | A person, with `install apply`. The unit waits, and the others roll. | One landed line could else give an agent the operator's ways or the owner's word. | Nothing should, for those. A harmless request can join install's own list, by a newer `install`. |
| **One more unit on a host** | Root makes its place: `install pairs FILE` on Linux, the script of `install mac-pairs` on a Mac. Then the operator stages the agent with the unit in its list and restarts it, on Linux after `install pair UNIT`. A new identity needs `install apply` first. Install refuses `slack` and `seat-kimi`: they are not in its list of units that deploy can roll. | The place, its helper and the sudo rule are root's, so that a new program cannot write what it is put back to. | One step of root's that makes the places of all units of the host's platform, and an agent that takes up a unit once its place is there. |
| **What stands around a program:** its settings, its service definition, the host's own copy of `unit.toml`, deploy's helpers of root | The operator, with `install stage` and `install pair UNIT`. Root, for the helpers and for the definitions on a Mac. | A roll replaces the program alone. Deploy itself needs no staged `unit.toml` or `release.toml`: it takes both from the version's build record. The host's copy is another one: the front finds a unit's commands by it, and a roll leaves it as it was staged. | The host's copy renewed from the build record, and service definitions carried in the artifact. The settings and the helpers stay a person's. |
| **A version whose build record has no `files`,** from before builders kept them | The operator, with its reviewed manifests under `[manifests.<commit>]` in `install stage`. | Deploy judges a version by its `unit.toml` and `release.toml`, and a record without `files` does not have them. | Nothing is missing: each newer record has them. |
| **A broken `recipe.toml` on `main`,** of a unit or of the root | The operator lands the repair at its exact head, with the reason: `hgl-ai land override merge PR HEAD --reason TEXT` ([the operator's override](#5-landing)). A broken `tests.toml` needs none: the change's own is used. | A gate builds by the recipe of `main`, so that a change cannot choose its own proof. That holds for the repair too. | A gate that proves a new recipe before it lands, or one that builds a repair by the last recipe that worked. |
| **A skill staged by digest** | The operator, with `[skills.<name>]` in `install stage`: a path and a SHA-256. | The host takes only the text that was reviewed. Skills in the program of **roles** roll with it, and its skill index reads `main`. | The same way for these: in the program of **roles**, or read from `main`. |
| **The first start on Windows, and each roll there** | An administrator runs `hgl-ai-deploy-windows roll`. On a new host the administrator first lays out the pair of services by hand ([the setup](../../units/deploy/docs/windows.md#the-setup-of-a-pair)). No live roll has been tried yet (hgl-ai#6347). | No `unit.toml` lists Windows, and no order of deploy reaches a host there. | Windows among the platforms of the units, a builder and a tester for it, and an agent there that calls the command. |

### A roll with work under way

A stop of the bridge would cut its turns, one of the builder its builds, and one of the
tester its tests. So their new process starts as a standby, and the old one finishes. This
is between two processes of one unit. The handover of a worker is
[workflow 12](#12-a-worker-is-bound-again).

```mermaid
sequenceDiagram
    participant H as deploy agent
    participant Old as the old bridge
    participant New as the new bridge
    participant D as deploy
    H->>New: starts it beside the old one
    New-->>H: ready, evt.bridge.up, health (a standby, with no seat, note or request)
    alt healthy
        H->>Old: stop (to the bridge alone, not to its turns)
        H->>D: evt.deploy.rolled
        Old->>New: each seat, when it is idle
        New->>New: takes notes and requests, starts turns
        Old->>Old: finishes its turns, publishes each end, then ends
    else not healthy
        H->>H: installs the version before
        H->>New: stop
        H->>D: evt.deploy.rolled_back
        Old->>Old: goes on and has lost nothing
    end
```

- **Until the old process is told to stop, nothing has changed for it.** A new version
  that fails its health is stopped, and the old process goes on without a restart. In a
  unit with no standby it is restarted there. One case differs. Both processes start from
  one file, so an old one that crashed in that time was started again as the new version.
  Its `up` says so, and it is restarted on the version that was put back.
- **The roll does not wait for the old process to end.** On `host-1` v2's old bridge
  needed 2.5 to 111 minutes to end. If the roll waited for that, no other unit could roll
  in that time. Only the next roll of the same unit waits, and it then takes the newest
  landing.
- **Health proves that a standby starts, not that it works.** If a new bridge fails with
  its first turns, the roll is over, and the next one would wait for the old bridge. So
  `hgl-ai deploy rollback bridge` does not wait: the new process is restarted on the
  version before. That cuts the turns that it runs, and the old bridge finishes its own.
- **An old process that crashes after the stop is not started again.** The new bridge
  then takes its seats and reports their turns as failed (restart), and the coordinator
  decides.
- The builder does the same with its builds. On Linux and macOS the tester's standby takes
  over the work once all that the old tester still has are runs past their preparation, if
  the two can work side by side. It starts tests beside those runs only with a memory pool
  and a free place. Without a pool it starts none until they have ended. Otherwise,
  and always on Windows, it waits until the old tester has ended, so for that time the
  host starts no test. The [tester](3-contracts.md#tester) card has the exceptions.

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
    D->>SM: reboots the host, on that answer only, and only while the boot it names is still the host's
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
- The drain is answered by the one that starts turns. A host has one bridge, also where
  more than one user of the host holds logins (decision 15): it starts every turn of
  the machine, each under its account's user. It reads the
  revisions of the rules document in order and answers each restart hold on its host
  once, with `evt.bridge.drain`. When the last turn of the host has ended and every seat
  is held under the hold, the answer is stopped. In the same step the bridge stops for
  the rest of that boot: it starts no turn there, whatever the rules document says later,
  and also if the bridge itself restarts. A turn that runs too long is the operator's to
  end or to wait for.
- During a roll of the bridge the host has two bridge processes. The old one answers until
  it is told to stop, and from then on the new one answers for both. It says stopped only
  when the old one has ended and it has no turn of its own. Otherwise the host would go
  down under the old bridge's turns.
- Deploy acts on that answer alone and never on its own reading of the hold. So a clear
  of the hold by another hand has two possible orders, in the order the bridge reads
  them, and no third. The clear first: the bridge answers not stopped and goes on as
  before, deploy does not reboot, and `hgl-ai restart` says why. The stop first: the
  clear changes the document and starts nothing on that host, and the reboot goes on. No
  turn can start between a stopped answer and the reboot. After the reboot the bridge
  finds no hold and dispatch opens, as the clear asked.
- A stopped answer protects its own boot and no other. It names the boot, and deploy's
  agent on the host reboots only while that boot is still the host's own. An answer can
  be late: the hold is cleared and the host is rebooted by hand before deploy has it. The
  bridge of the new boot may then have started turns, and a second reboot would go down
  under them. So deploy treats a host in a later boot as restarted. It does not reboot,
  and it waits for each service's `up` in the boot the host is in.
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
  coordinator cannot both run a turn. After a roll it does this for each seat as it takes
  it, so a turn that the old bridge still runs is not reported as failed.
- Nothing is lost, because a unit acknowledges a message only after it has published the
  result. Nothing is done twice, because every handler keys its work by the message's id.
- A unit keeps nothing only in memory that another unit needs. **state** can be deleted and
  rebuilt from the events.
- A restart loses no binding. A worker's document is on the hub, and its session and its
  task's place are on the host's disk.

## 8. An owner adjustment to the rules

```mermaid
sequenceDiagram
    participant Ow as Owner
    participant Ch as owner or operator
    participant R as rules
    participant C as coordinator, bridge, any reader
    participant L as lander
    Ow->>Ch: change the train membership of a repository
    Ch->>R: rules set lander.train_repositories.REPO true with reason
    R->>R: checks the value against the rules schema
    R->>L: req.lander.check-rules (current and proposed rules)
    L-->>R: introduced faults and warnings
    alt new fault or required check unavailable
        R-->>Ch: refuses the change
    else change accepted
        R->>C: doc.rules (the new revision)
        R->>R: keeps the revision and decision in the log
    end
```

- Crosses: owner channel, rules, every reader of the rules document.
- One command. No code change, no host file, no restart, no deploy.
- The hub holds the current document. The rules service keeps the revisions, attribution
  and reasons. A controller’s change names the seat from its envelope.
- A typed value (a cap, the count of tasks, a limit, the model mix, an account order, a
  hold, a schedule) is checked before it is written. A change to the mix holds for the
  next worker that is bound, and a worker that is bound keeps its binding. A text rule
  reaches the controller seat with its next turn: the bridge reads the rules document
  and passes the controller's text rules in the turn request.
- The reason is the asker's own text, kept with the change. It is not the owner's words.
  Only the **owner** unit states those, from a face that proved who the owner is or from
  the operator, marked as relayed. A change that rests on an owner's ruling names the
  thread of that ruling.
- `hgl-ai rules revert N` puts back revision N. `hgl-ai rules log` shows every change with
  its reason.
- **Live landing settings** (hgl-ai#6694, hgl-ai#7597). The operator or the owner after
  a tap can change `lander` rows with `rules set`. The lander reads them at its next
  look. Missing entries inherit service settings, then built-in defaults. Removing an
  override restores inheritance. The service checks local limits and keeps the last good
  settings on a bad read. See [live rules](../../units/lander/docs/settings.md#live-rules).
- The live rows cover figures, batch size, wide gates, recipe waits, gate behavior, hold
  labels, train membership and version-five marks. The contract also specifies
  `compile_ahead`, `group_proof` and `write_scoped`. The live `group_proof` reader is
  pending. Existing compile-only work can precede a full gate. The current reader takes
  compile limits and scoped marks from the service file. See [the lander settings](../../units/lander/docs/settings.md)
  and [flow landing marks](../../contracts/README.md#flow-landing-marks) for rollout.
  The administrator controls credentials, hub rights, receiver authorization, protected
  destinations and the landing file, including gate targets and override authority.

## 9. A custom test

```mermaid
sequenceDiagram
    participant Ro as roles (test writer)
    participant B as bridge
    participant Bu as builder (the one of that build)
    participant Te as tester
    Ro->>Ro: the test writer runs hgl-ai roles run-tests --steps A,B
    Ro-->>B: turn result (the tests, the build they are for, how many times)
    B->>Bu: req.builder.run (custom, the tests, against the artifacts of that build)
    B->>B: publishes evt.bridge.turn (ended), the seat waits
    Bu->>Te: evt.builder.built (custom, built, the tests packed, these tests to follow)
    Te->>Te: fetches the artifacts of both builds, runs the tests, under its own caps
    Te->>B: note.SEAT test (custom, the summary)
    B->>Ro: runs roles turn (the test note)
```

- Crosses: roles, bridge, builder, tester, cap.
- The tester runs two kinds of tests (the owner, 2026-12-18). Release testing follows the
  required recipes and gives the verdicts (workflow 4). An implementor or reviewer asks
  for custom tests while developing a feature. The test writer requests the custom
  build with `hgl-ai roles run-tests`.
- A custom test is a script, or code compiled against the unit's standard artifacts. The
  builder compiles and packs it, and does not build the unit again. The tester runs it on
  the artifacts, and does not need the source.
- A custom build goes to the builder that made the build under test, also for a reviewer
  on another host. So it starts warm, from that build's artifacts and output (builder
  13). Where that builder no longer holds them, the custom build is cold and its summary
  says so.
- The role sends the test selection through the bridge in `req.builder.run`. The
  tester takes it from `evt.builder.built`. The bridge's separate `req.tester.run`
  support is a [sender right](3-contracts.md#who-may-ask-what), outside this turn path.
- The summary goes to the seat that asked and to no other. A custom test gives no verdict
  and counts for no change. The run still states its start and its end as events
  (`evt.tester.run`), as every run does, so the task's row shows it while it runs. It is
  the probe of `design/` (builder 12 and 13), for an implementor as well as a reviewer. A
  reviewer's test code is on a probe branch on top of the exact commit, so a finding names
  a commit that anyone can run.
- A custom build that cannot be compiled ends in the builder's `build` note, as any
  failed build does.
- **Tests by another seat.** A role can also ask for tests to be written and run:
  `evt.roles.asked` (tests, the build, what to test, how many). At the task's first such
  ask the coordinator binds a worker for it, `test-<repo>#N`, with a model that the mix
  gives for that work, and sends it a `write-tests` note. That test writer works as a
  debugger does (workflow 10), in the task's test tree, `<repo>#N-test`, where it may
  change and compile code. For a gate build the test copy starts at the merge it built.
  The role checks the build record and reports the tests to the seat that asked. It stays
  bound until the task is over, so a later ask for tests has the context of the first.
- **Testing that changes code never runs in the task's tree** (the owner, 2026-12-19).
  The test tree has build output of its own, is the task's and is cleared with it. A
  reviewer's own test code is written there too.

## 10. A debug

```mermaid
sequenceDiagram
    participant Ro as roles (implementor)
    participant C as coordinator
    participant B as bridge (the host of the failed build)
    participant D as roles (debugger)
    participant T as tree
    participant Bu as builder (that host)
    participant Te as tester
    Ro->>C: evt.roles.asked (debug, the failed build or test run)
    opt the task's first debug
        C->>B: req.bridge.bind (debug-TASK, on the host of the failed build)
    end
    C->>B: note.debug-TASK debug (the build or the test run, its summary, who asked)
    B->>D: runs roles turn
    D->>T: runs tree copy (the task's debug tree, at the commit that the failed build names, from the task's tree and its build output)
    D->>D: runs the seat with the debugging skill, the full log of that build or run and the platform's debugger
    loop while the cause is not found
        D->>Bu: req.builder.run (iterate, the debug tree at the head that its round end pushed, the tests to follow)
        Bu->>Te: evt.builder.built (built, the artifacts)
        Te->>B: note.SEAT test (the summary), which starts the debugger's next turn
    end
    D->>Ro: note.ASKER report (the cause, the change it proposes)
    D->>C: evt.roles.done
```

- Crosses: roles, coordinator, bridge, tree, builder, tester, cap.
- Debugging is a skill, and a seat over a debug tree (the owner, 2026-12-18). The seat
  is a worker, `debug-<repo>#N`, bound on the host of the failed build, so a platform
  that the implementor cannot reach can still be debugged (builder 11). A build host
  that is to be debugged on has a login of an account that the mix gives for debugging,
  and so a bridge. Where it has none, the ask goes to the controller seat.
- The worker is bound at the task's first debug and stays bound until the task is over,
  with its session and its tree (the owner, 2026-12-19, decision 9). So a second debug of
  a task has the context of the first. Between asks it counts in no limit, and it never
  takes a place of N: the task has its one place. So a later ask takes room as a bind
  does: its note is sent only while the account's limit has room, and the ask waits
  otherwise. An ask is open until the debugger's `evt.roles.done`, which names it and
  which the coordinator reads. The report is a note to the asker and can wait at a held
  seat, so nothing is counted by it. A later ask that names a build on another host binds
  the worker again, on that host (workflow 12), and a debug tree is made there.
- Debugging never runs in the task's tree (decision 8). The debug tree is the task's
  own, `<repo>#N-debug`, with build output of its own. It is put at the commit that the
  failed build names and starts from the build output of the task's tree. The builder
  builds a pushed commit there, so the debugger has exactly what was built,
  and it does not matter that a later turn has moved the task's tree on. A gate's build
  is of a merge that is pushed nowhere. Its result names the head and the `main`, and
  **tree** makes that merge again from the two, which the forge holds. A debug of a
  failed test run works over the tree of the build that was tested. The ask, the note and
  the debugger's turn name that run, so where two runs on one build failed, the debugger
  has the tests and the log of the one that was meant. The debugger may change code
  there. That host's builder compiles only what the debugger changed, and the tester
  runs the tests. The round end pushes to a probe branch of the task.
- Apart from the implementor's checks in workflow 2, only a debugger runs a program
  built from a change in its turn, under the platform's debugger and **cap**.
- Nothing it does reaches the task's tree or its branch. Its report names the cause and
  carries the change it proposes. The implementor decides and makes the fix, as `design/`
  has it.
- A debug spends tokens only when it is asked for. The long log is read once, by the role
  that needs it.
- The debug tree and the worker stay when the report is sent. Both go with the task.

## 11. A way out

```mermaid
sequenceDiagram
    participant Ow as Owner
    participant O as Operator
    participant U as the unit that owns the item
    participant A as forge adaptor
    participant N as notifier
    Ow->>O: direction, in plain words
    O->>O: reads what is stuck (hgl-ai status) and the unit's ways (hgl-ai GROUP override)
    alt a way of the unit
        O->>U: req.UNIT.override (way, the item as it was read, by head or revision or id, the reason, the thread)
        U->>U: the hub has checked the sender, and the unit checks that the item is as named
        alt done
            U->>U: acts itself, for that one item
            U->>A: evt.UNIT.override (done, who, why, the way, the item, what was set aside or the record before and after)
        else refused
            U->>A: evt.UNIT.override (refused, the reason)
        end
        A->>A: records it on the forge
        U->>N: evt.UNIT.override, for the owner's digest and report
    else the owner's alone
        O->>Ow: one checked command to run with sudo, and why
        Ow->>Ow: runs it
        O->>O: reads back the result
    end
```

- Crosses: the operator, the unit that owns the item, forge adaptor, notifier. **state**
  folds the record.
- The owner, 2026-12-18: where an unexpected case stalls the work there must be a way out,
  "either to override a constraint or re-write an envelope, or bypass a control", and it
  belongs "to the remit of the operator under the direction of the user". The pattern is
  on [page 3](3-contracts.md#the-way-out): one request, one command shape, one record.
- The operator finds the stall as anyone does. `hgl-ai status` says what each waiting item
  waits for, and the watcher has reported it. `hgl-ai <group> override` lists the ways of
  the unit that holds it.
- The direction is the owner's. The operator asks when it is unclear, and the record
  names the thread where the direction is on one. Nothing checks the direction itself:
  only the operator's identity can send the request, and every use reaches the owner in
  the digest and the report.
- One named item, once. The unit acts, by its own contract, and the operator gains no
  credential. No rule and no setting changes, so the next item is under the rules again.
  A standing change is workflow 8.
- The item is as the operator read it: a pull request with its head, a Land ask, a
  `blocked` state or a note that waits with its revision, anything else by its id. The
  unit checks that as it writes, and refuses where it no longer holds.
- Where no reply comes, the outcome is not known, and that is no refusal. The operator
  asks again under the same id, and the unit, which acts at most once for an id, answers
  what was done. A request that its unit receives after the time that the command waits
  is refused as late.
- No result is made or turned: no receipt, no build's result, no verdict, no word of the
  owner. A way out sets the need for one aside and says so.
- A way out that is used again for the same cause shows a fault in a rule or in a unit.
  The report counts the overrides by unit and way.

What is stuck, and the step that gets past it:

| What is stuck | The step | Kind |
| --- | --- | --- |
| A hold keeps back one note that must go. | `hgl-ai bridge override deliver NOTE --at REVISION` | Bypass |
| A hold that should no longer be there. | `hgl-ai hold clear` | No override |
| A tree that is stale, or at the wrong branch. | `hgl-ai bridge override tree remove TREE`, `tree set-branch TREE BRANCH`; `hgl-ai build override tree remove PLACE` on its host | Rewrite |
| The count, a limit or the mix leaves a task with no worker, or its worker is on an account that cannot do the work. | `hgl-ai coordinator override step TASK assign --account ACCOUNT` | Override |
| A question to the owner is open on a task, and one step of it must go on all the same. | `hgl-ai coordinator override step TASK assign`, `review` or `land` (for a question whose `issue` names the task, its pull request or an issue it closes, the lander still refuses until `hgl-ai thread override close THREAD` or `hgl-ai land override merge PR HEAD`) | Override |
| A worker waits for work over without a result. | `hgl-ai coordinator override step TASK assign` starts it again | Override |
| A host is gone with an assignment pending. | `hgl-ai coordinator override step TASK assign --account ACCOUNT` keeps the original note without a drop or second note. See [the operator's step](../../units/coordinator/docs/operator.md#an-operators-step). | Override |
| A Land ask is stuck in the queue. | `hgl-ai land override drop PR HEAD --at REVISION --ask-id LAND_ID` from `pending` | Rewrite |
| The lander's last attempt cannot be settled, and holds up the next ones. | `hgl-ai land override set-aside`, with the arguments that line 1 of a waiting ask shows | Rewrite |
| A merge by another hand cannot be recorded, and those after it wait. | `hgl-ai land override skip-merge PR EVENT`, as the health check `landing` shows it | Bypass |
| A review, a sign-off or a gate cannot be had. | `hgl-ai land override merge PR HEAD` | Override |
| A Ready is held back by a test or a check that is at fault. | `hgl-ai bridge override ready TASK HEAD` | Bypass |
| A failure came from the host and would be given back. | `hgl-ai build override fresh BUILD`, `hgl-ai test override fresh RUN` | Bypass |
| A build or a run will not end, or holds a tree. | `hgl-ai build override end BUILD`, `hgl-ai test override end RUN` | Rewrite |
| A landed unit has no artifact, because a step of its recipe is at fault. | `hgl-ai build override without BUILD STEP`, then `hgl-ai deploy override roll UNIT VERSION --build BUILD` | Override |
| A landed recipe was not taken. | `hgl-ai build override recipe UNIT` | Rewrite |
| The note document is unreadable, even if the message is readable. | Only `hgl-ai bridge override drop NOTE --at REVISION` | Rewrite |
| A note with a readable document is queued for the wrong seat, or is dead. | `hgl-ai bridge override move NOTE SEAT --at REVISION`, or `drop NOTE --at REVISION`. Move only to a control seat or a worker of its own task. A moved answer ends the first seat’s wait only if it still counts. Never move a coordinator note. For a pending assignment on a lost host use the account step above. For a dead coordinator note, drop it and use `step` to decide again. | Rewrite |
| A message that a unit cannot get past. | `hgl-ai <group> override skip MESSAGE`, and `unskip MESSAGE` once the fault is mended | Bypass, rewrite |
| An account shows as spent and is not. | `hgl-ai usage override rewrite ACCOUNT` | Rewrite |
| A question that nothing will answer blocks a change. | `hgl-ai thread override close THREAD` | Rewrite |
| A roll waits for a proof that cannot be given. | `hgl-ai deploy override roll UNIT VERSION` | Override |
| A roll under way is broken on its host, or its host is gone, and no other roll starts. | `hgl-ai deploy override end FLIGHT` | Rewrite |
| A release stops. | `hgl-ai release status` names the command to go on | See [release](3-contracts.md#release) |
| The picture is behind, or wrong. | `hgl-ai state override rebuild KEY` | Rewrite |
| The hub lacks a fact of the forge. | `hgl-ai forge override read REPO N` | Rewrite |
| The lander lacks a turn that wrote a change, so its chain of turns has a gap. | `hgl-ai bridge override turns TASK` | Rewrite |
| A value of the rules document: a cap, an account order, a version pin. | `hgl-ai rules set`, `revert` | No override |
| A protected landing setting, an account on a host or a credential. | Administrator’s step | Out of reach |

Every step takes `--reason`. The revision is the one that the listing showed. For a note it
is that of the note’s document, or `none` where no document exists.

The three stalls of hgl-ai#2372, which had no way out or only a workaround on 2026-12-18
([page 1](1-baseline.md#stalls-and-their-ways-out-today)):

| The stall | By the rules of v3 | By a way out |
| --- | --- | --- |
| Trees of closed issues stay on a host whose seats are held. | The hold is unchanged: it keeps back the `closed` note. In v3 the tree goes in the turn that the note starts. Today the bridge removes it itself, with no agent turn. | `hgl-ai bridge override tree remove TREE`, from any host: the bridge of the tree's host runs it. |
| A hold queues the clean-up notes. | Unchanged. | `hgl-ai bridge override deliver NOTE --at REVISION` starts that one turn under the hold. |
| The cap counts the trees of closed issues. | Gone: a cap counts the open work in the picture, N the tasks that are open and a limit their workers, never trees. | Where a count is wrong all the same, `hgl-ai coordinator override step TASK assign --account ACCOUNT`. |

Whether a hold should keep back a clean-up note at all is the question of hgl-ai#2372. v3
leaves the rule as it is and gives the step.

## 12. A worker is bound again

```mermaid
sequenceDiagram
    participant S1 as seat adaptor (the first)
    participant B1 as bridge (the first host)
    participant C as coordinator
    participant R as rules
    participant U as usage
    participant B2 as bridge (the new host)
    participant S2 as seat adaptor (the new)
    participant Ro as roles
    S1-->>B1: the result of a run, the account's allowance is spent
    B1->>B1: the role's round end: the tree is committed and pushed, the handoff record is written
    B1->>C: evt.bridge.turn (failed, allowance, the round end done at that head), evt.bridge.seat (limited)
    R-->>C: doc.rules (the model mix, the limits, the account order)
    U-->>C: doc.usage.account (what each account has left)
    C->>B2: req.bridge.bind (impl-TASK, its second binding, another account, its model, this host)
    B2->>B2: writes the binding in doc.bridge.seat, only while no turn of the worker runs and no round end is owed on another host
    B2-->>C: done
    C->>B2: note.impl-TASK, the step again (evt.coordinator.decision names the new binding)
    B1->>S1: runs export (the session, tagged with the runtime, its version, the model, the account)
    B1->>B2: doc.bridge.bundle (the session, and the task's state by reference)
    B2->>S2: runs accepts (the bundle's tags)
    S2-->>B2: the levels that it can take, best first
    alt a level with a session: full or replay
        B2->>S2: runs import at that level
        B2->>Ro: runs roles turn (the probe, with no note, the answer to expect in the turn request)
        Ro-->>B2: the session is proven, or import runs again at the next level that was named
        B2->>B2: writes the level and proven in the binding, publishes evt.bridge.seat (bound)
        B1->>S1: runs forget (the first binding's copy of the session), and removes the bundle
        B2->>Ro: runs roles turn (the note, in the session that was carried)
    else task-only, also where no bundle came
        B2->>B2: writes the level in the binding, not yet proven, publishes evt.bridge.seat (bound)
        B2->>Ro: runs roles turn (the note, in a new session from the task's state)
        Ro-->>B2: turn result, with a result of the model
        B2->>B2: writes proven in the binding
        B1->>S1: runs forget (the first binding's copy of the session), and removes the bundle
    end
```

- Crosses: seat adaptors, bridge, coordinator, roles, tree. Reads: rules, usage.
- An account that runs out in the middle of a task is no stop (the owner, 2026-12-19). The
  coordinator binds the task's worker again: the same name, another account, the next
  number. The two bridges of the picture are one where both logins are on one host.
- The worker's state moves by the handover
  ([page 2](2-architecture.md#the-handover)): `quiesce`, `export`, `accepts`, `import`,
  `verify`, `release`. The bridges drive it and the seat adaptors carry it. A worker
  never moves its own state (decision 11).
- **The handover starts from a round end.** The turn that the spent allowance ended has
  ended as every turn does: the role committed and pushed what it left, and the handoff
  record is current. The role needs no allowance for that. So nothing of the worker is
  only in a session or only on a host.
- **What is the task's moves whole** (decision 10). The task's place stays where it is.
  A new binding on the same host works in the tree as the round end left it, clean at
  the pushed head. On another host the tree is made at that head.
- **The session goes with the model, not with the account.** To another account of the
  same model on the same runtime it is carried as it is (`full`): its files are copied
  under the new login and continued there, and only the provider's prompt cache is
  lost. To another model of the same runtime the history is sent again as text
  (`replay`). To another runtime nothing of the session goes (`task-only`), and the new
  binding starts from the context layers, the issue with its thread, the findings of its
  reviews, the pushed branch and the handoff record. The bridge gives the text with the
  turn request, from documents that do not expire. So the coordinator takes first an
  account that offers the same model on the same runtime.
- **An adaptor carries only what is proven.** It accepts `full` or `replay` only where
  its own tests prove that its runtime carries a session so. `accepts` names the levels
  that it can take, best first. Until a probe has proven more it names `task-only`
  alone, which is decision 4 as it was first worded: the session is not kept, and what
  was committed and pushed is.
- **A probe turn proves the new session** before any work is given to it. The role asks
  the session which note started the last turn in which its model ran. The bridge gives
  the answer to expect with the turn request, from the worker's document, and it is
  kept out of the prompt. Where the probe fails, the next level that the adaptor named
  is tried, and never one that it did not name. A probe turn has no round end and
  writes nothing of the task.
- **At `task-only` the first turn is the proof.** There is no session to probe. The
  binding is proven when a turn of it ends with a result of its model.
- **Nothing is deleted before the proof.** The first bridge has its adaptor forget the
  first binding's copy of the session only when the new binding is written as proven, at
  `task-only` as at any level. So where the new account or the new model fails in its
  first turn, the worker can still be bound to an account that carries the session. A
  handover that was cut short is done again from `export`: every step before `release`
  can run twice.
- **Every step names its binding.** A bind may replace a binding that is not yet proven.
  That one is void, what it imported is forgotten, and the new handover starts from the
  last binding that was proven. The worker's document names the handoff record in force,
  by its revision, in the same guarded write that ends a turn, and a reader takes no
  other. So a turn that `--over` wrote over has no handoff record named and no round end
  written when it ends, whenever its writes arrive. A turn's end is decided in the
  worker's document before it is published. The bind that writes over a turn decides that
  turn's end, displaced, and the bridge that took the bind publishes it. So the hub has
  one end for such a turn, and the worker's next turn waits for no host that is away. A
  copy of a session under a login is one binding's. So a release that comes late removes
  its own copy and no other, also where the worker has gone from a first account to a
  second and back.
- `task-only` needs nothing of the first binding. So a first host that does not answer
  holds no handover back. Its bridge forgets its copy of the session when it is back and
  the new binding is proven.
- The binding's record says at which level the session was carried, or that it was not
  kept, and why. `hgl-ai status` shows it.
- No note is moved. A note is for the worker's name, so one that waits, and the answer to
  a build or a test run that the binding before asked for, starts its turn under the new
  binding.
- The same step binds a worker again in three more cases: its task moved up a class
  (coordinator 14), where the model changes and the level is `replay` at most; a later
  ask of a debugger or a test writer names a build on another host (workflow 10); and
  the operator's `step` names a binding (workflow 11).
- A review stays independent. An implementor is bound again only to a family that no
  reviewer of the task has, and a reviewer only to a family that wrote none of the
  change. The bridge stamps each turn with its family, and the lander checks a receipt
  against the families of all the turns that could write the task's branch (workflow
  3).
- **A writer is bound again only where a review stays possible.** What admission
  checked is checked again here: an implementor goes to a family that has not yet
  written only where, for each stage that the task still needs, a family is left that
  wrote none of the change, with an account. Otherwise a second family that writes
  could use up the last one that could review.
- Where the rules leave no other account, the worker stays as it is and the task waits:
  for the allowance to come back, or for a family that can review. The picture says
  which. The coordinator passes it to the controller seat once.
- The bridge writes a binding only while no turn of the worker runs. A worker whose round
  end is owed is bound again only on its own host (workflow 2). So the coordinator takes
  only accounts on that host for it, before it ranks them. Where none there has room, the
  task waits for the push or for the allowance, and the picture says so. That is the case
  of an account that ran out in a turn whose push the forge refused. The handover does not
  wait for the push: the bundle names the last head that the forge has and says that a
  round end is owed. The new binding's first turn is given the refusal. It first does the
  owed round end, which is recorded as the work of the turn that left it, under the first
  account's family: that turn's end stays as it was published, and the bridge states apart
  that its round end is done, with the head. Its own work starts at that head, and its
  round end pushes both. The old session is released only when the new binding is proven
  and that push is done.
- **The task's end releases what is left.** A binding at `task-only` that no turn with a
  model follows is never proven: the pass of a `ready` build and the `landed` note run
  none. So the clearing of the worker ends every binding, and each bridge has the
  copies and the bundles of its host removed then (workflow 5). A turn or an owed
  round end on a host whose bridge does not answer is the operator's to write over
  (`step`, `--over`).
- A standing role can move by rule, by `req.coordinator.move` or by an operator’s pin.
  The bridge follows the chosen place and hands over each topic at its next note.
  See [the places of a standing role](../../contracts/README.md#the-places-of-a-standing-role).

## 13. A topic closes and a layer grows

```mermaid
sequenceDiagram
    participant C as coordinator
    participant B as bridge
    participant Ro as roles (the seat of the topic)
    participant F as Forge
    participant Bu as builder and checks
    participant Rv as the layer's reviewer
    participant L as lander
    C->>B: note.SEAT landed or closed (the task of the topic)
    Note over B,Ro: only a role that distils has this turn (doc.rules): for any other the bridge clears the topic
    B->>Ro: runs roles turn (the topic's session)
    Ro->>Ro: the model proposes a short change to its role's layer, or says that it has none
    Ro->>F: req.forge.write (a task for the change, in the layer's repository, with the proposed lines)
    B->>B: clears the topic: the session is forgotten, the handoff record goes
    C->>B: note.SEAT assign (the layer's task, a topic of its own)
    B->>Ro: runs roles turn (stamped for that task)
    Ro->>F: the round end: git push (the task's branch)
    Note over Ro,L: the change is built, reviewed and landed as any change (workflows 2 to 5)
    Bu->>Bu: checks layers: the layer is under its cap, each line names its record
    Rv->>L: the sign-off or the designer's read that this layer needs
    L->>F: git merge to main, which is the layer's new version
```

- Crosses: coordinator, bridge, roles, builder, checks, lander.
- The layers are on [page 2](2-architecture.md#context-in-layers): core, project and
  role are the base, and a topic and its session lie over them.
- **The base grows only by distillation** (the owner, 2026-12-19, decision 12). When a
  topic closes, its seat's last turn on it proposes a short change to its role's layer,
  or none. Nothing is appended by a tool.
- **Not every control role distils.** Decision 12 is for the long-lived roles, first the
  architect and the designer. Which roles they are is a row of the rules document, and
  extending it is the owner's (hgl-ai#2451, question 7). For any other control role, as
  triage, the closing note clears the topic with no turn and no model run.
- **The change is a change like any other.** It has a task of its own, which the role
  opens (`req.forge.write`) before a line of the layer is changed. The closing turn can
  propose a change and open its task, but it changes no file and pushes nothing. The task
  is given to the seat that proposed it, as a topic of its own. It takes a
  place of N only while a worker is bound for it, as its reviewer is, so it is given
  without waiting for N. The turn that writes and pushes the
  change is stamped for that task. So the lander has the writer of a layer's change under
  the task's own number, as for every change. A topic whose task is a change to a layer
  proposes nothing more when it closes. The change is made in the repository that holds
  the layer, and is built, reviewed and landed there. The architect signs off a change to
  the designer's layer. The designer reads a change to the architect's or to the core,
  as it reads a change to a contract (the owner, 2026-12-25, hgl-ai#2451). What the lander
  needs for it is a landing setting, as for every change: `signoff_paths` for the first
  and `read_paths` for the second (hgl-ai#5142 to #5145).
- **A worker distils through the architect.** A worker's handoff record has a part for
  what it would add to a layer: a pitfall, a convention that it had to find out. When
  the worker is cleared, its role sends those lines to the architect seat as a `distil`
  note, with no model run. The architect proposes a change to the project's layer or to
  that role's, or none. Its proposal opens a task in the same way, and that turn pushes
  nothing. No note is sent where the worker had no line. A `distil` note
  names the layer and no task, so it opens no topic (as a triage pass does for a
  repository, [workflow 16](#16-a-triage-pass)), and each of its lines names the
  record that it rests on. Its turn runs in a session of its own, from the base, and the
  bridge has that session forgotten when the turn ends. So a note that comes after the
  task has closed, or from a task that the architect never worked on, opens nothing
  again and leaves nothing to clear.
- **The workers' lines come once a day** (hgl-ai#2451, question 8; hgl-ai#5110, #5111).
  Without the schedule each note has a turn at once. The bridge keeps the `distil` notes
  until the next tick of the schedule `distil`, and one turn takes all that wait, 50 at
  most. The rest go into the turn after it. So a line that several workers sent is seen
  as such, which is the best sign that it belongs in a layer. The turn opens one task at
  most for a layer, and where one is open it comments there. A layer that cannot be used
  is named with the reason, and the others go on. A turn that dies before it opened a
  task runs once more.
- **The designer's layer is its own.** The designer is a control role of its own, so the
  rule of one layer for a role gives it one, and the architect another.
- **A layer has a cap and a keeper,** stated at the head of its file. `checks layers`
  refuses a change that takes it past the cap, or that adds a line which names no
  record. Lines are taken out, merged or reworded to save room only after a back-test,
  `hgl-ai backtest`, has replayed recorded questions against the short and the full
  text. A line whose record changed, was withdrawn or was wrong goes as in any change.
- **A new version is read by the next session that starts.** A session that is live is
  given the change with its next turn. The base comes first in every session and
  changes only by version, so the provider's prompt cache serves it again.
- **A layer is no record.** The decision stays in its issue or its ruling, and the line
  names it. Where a layer and the record disagree, the record decides, and the role
  that meets the conflict reports it ([page 2](2-architecture.md#context-in-layers),
  point 2).
- A ruling that changes is followed by a change to the lines that name it, by the same
  road.

## 14. A task's row and its timeline

```mermaid
sequenceDiagram
    participant X as bridge, roles, builder, tester, lander
    participant U as usage
    participant S as state
    participant V as console, hgl-ai status, notifier
    participant Ow as Owner
    X->>S: an event of the task (a binding, a note taken, a turn's start or end, a receipt, a run's start, progress or end, a landing's status)
    X->>U: evt.roles.run (a run's usage, with the task and the binding)
    U->>S: evt.usage.cost (the task, the worker, the binding, so far)
    S->>S: appends the event to the task's timeline, and reads the task's state from it
    S->>V: doc.state.task (the row)
    V->>Ow: the table, one row for each task
    Ow->>V: opens one task
    S-->>V: doc.state.timeline (the task's history)
    V->>Ow: the timeline
```

- Crosses: every unit that states an event of a task, usage, state, and the three places
  that show the table: console, cli, notifier.
- The fleet is read from the task's side (the owner, 2026-12-19, hgl-ai#2449). The data
  is two tables ([page 2](2-architecture.md#the-fleet-seen-by-task)): the row, which is
  the current state of a task, and the timeline, which is every event behind it.
- **One writer** (V2). **state** derives the row and keeps the timeline. No role writes
  either, and no unit is asked for its part: each states its events as before, and the
  row follows.
- **A task is in one state at a time:** `QUEUED`, `CODING`, `FIXING`, `REVIEWING`,
  `DEBUGGING`, `BUILDING`, `TESTING`, `LANDING`, `WAITING` with what it waits for, or
  `DONE`. Where more than one thing of a task runs, the row shows the first of: a
  landing, a turn (an implementor's or a control seat's own work, a reviewer's, a
  debugger's, a test writer's), a build, a test run. A test writer's turn is `TESTING`,
  beside a build too. An implementor's turn is `FIXING` where the task has had a
  send-back since its last Ready, and `CODING` otherwise, whatever note started it.
- **A change of state is read from the event that caused it.** The timeline's row of
  that event names the change. No event is published for the change itself.
- **Progress is the unit's own event,** in one shape with an open list of fields:
  `evt.builder.progress`, `evt.tester.progress`, and the place in the queue in
  `evt.lander.status`. The row shows the latest and the timeline keeps each. Work
  states its start and its end as events too, a custom test run among them
  (`evt.tester.run`), so the row shows a run of one suite and drops it when it ends.
- **A note is in the timeline by events.** **state** reads no note. The bridge states
  each note that it takes for a seat, with its kind and its sender, and how the note
  ended (`evt.bridge.note`). So the history is the same when it is built again, also
  after the notes have expired.
- **A cost is usage's.** The row shows what each binding has cost so far, a final
  reviewer's too, as `evt.usage.cost` states it.
- **A binding and a handover are rows of the timeline** (`evt.bridge.seat`, bound, with
  the level), so a task's history shows every account and model that worked it.
- **Other pivots are usage's.** The same events, counted by model, account, host, role
  and class of task, give the time and the cost of a task for each. The model mix is set
  by them, by workflow 8.
- The console's task view, `hgl-ai status` and the owner's status report read the same
  documents. Each has its own renderer, so they can differ in what they show.
- A timeline is history and no record. It is kept for as long after its task as the
  rules document says.

## 15. The owner asks in the chat

[Page 9](9-chat.md#one-message-from-the-owner-to-the-change) follows one message.
This picture has every way that an act can go.

```mermaid
sequenceDiagram
    participant Ow as Owner
    participant P as console
    participant O as owner
    participant B as bridge
    participant D as roles (the deputy)
    participant X as the unit that the act asks
    participant A as forge adaptor
    Ow->>P: a message, with the model for it
    P->>O: req.owner.answer
    O->>B: note.deputy said
    B->>D: runs roles turn (the base layers, the thread's record)
    D-->>O: evt.roles.question (the answer, with its links)
    D-->>O: evt.roles.proposed (an act, to which the bridge adds the id of the note)
    O->>O: did that note carry the owner's words? reads the act's row in doc.rules
    alt at once
        O->>X: the act's request
        X-->>O: the reply
    else on the owner's tap
        O->>P: doc.owner.thread (a card with the sentence, the value now and then)
        Ow->>P: taps
        P->>O: req.owner.answer (accept, with the passkey session)
        O->>X: the act's request
        X-->>O: the reply
    else never, or no row
        O->>O: refuses it
    end
    O->>P: doc.owner.thread (done with its link, or refused and why)
    O-->>A: evt.owner.decided (where the owner decided something)
    A->>A: writes it on its issue, the owner's message quoted
```

- Crosses: console, owner, bridge, roles, rules, forge adaptor, and the unit that the act
  asks: rules, forge adaptor, lander, deploy, builder, tester or bridge.
- **The deputy changes nothing itself.** Its bridge refuses it every request that writes. What
  it wants done is a proposal, and unit **owner** makes the request.
- **The model does not say who asked.** The bridge names the note that started the turn, and
  **owner** finds in its own record whether that note carried the owner's words.
- **A rule can need the tap where the table says at once.** **rules** refuses a key that it
  keeps from the controller when the request does not say that the owner tapped. Then **owner**
  shows a card, and the picture goes on at the tap.
- **A landing goes through the same gate as any other** (workflow 5), and a deploy by the
  rules of workflow 6. The tap stands for the owner's word and for no evidence.
- **A stop loses nothing.** The request's id is made from the proposal's, so what was begun is
  finished once, by **owner** at its start.
- A turn of the deputy keeps no session, so a restart in the middle of a chat needs no
  handover.
- Later an event can start the turn as well: **notifier** sends a `wake` note for it, by a row
  of the rules. Then no words of the owner are behind an act, and the column "on its own" of
  the table holds.

## 16. A triage pass

```mermaid
sequenceDiagram
    participant Sc as scheduler
    participant F as Forge
    participant A as forge adaptor
    participant C as coordinator
    participant B as bridge
    participant Ro as roles (triage)
    alt on the schedule
        Sc->>C: evt.scheduler.tick (the schedule in doc.rules.triage)
    else enough new issues
        F->>A: new issue opened
        A->>C: evt.forge.issue (issue-opened)
    end
    C->>C: checks doc.rules.triage and doc.coordinator.triage.<repo> (one pass at a time)
    C->>C: writes doc.coordinator.triage.<repo> (pass, note id from cause and repo)
    C->>B: note.SEAT triage (repo, no issue, cause; optional since and opened)
    alt note dropped before a turn starts
        B->>C: evt.bridge.note (dropped)
    else turn starts
        B->>Ro: runs roles turn (no topic, no tree; read-only main from shared clone; base layers)
        Ro->>B: relay req.forge.find (list open issues, show one whole, search)
        B->>A: req.forge.find (v2, stamped with triage role)
        A-->>B: issues and threads (from its copy)
        B-->>Ro: reply
        Ro->>B: relay req.forge.write (new issue, comment, label, close_issue in this repo)
        B->>A: req.forge.write (v3, stamped with triage role)
        A->>F: writes on the forge (each keyed, once)
        A-->>B: done
        B-->>Ro: reply
        Ro->>Ro: forgets the session
        alt clean pass with count and session forgotten
            Ro->>B: evt.roles.done (count, naming the repository alone)
            B->>C: evt.bridge.turn (ended)
        else turn fails, no count, or session cleanup fails
            B->>C: evt.bridge.turn (failed, no count)
        end
    end
    C->>C: marks the pass ended in doc.coordinator.triage.<repo>
```

- Crosses: scheduler, forge adaptor, coordinator, bridge, roles.
- **Two causes, one pass at a time for a repository** (hgl-ai#4061, #4553). `doc.rules.triage`
  names the repositories (`repos`), the count (`new_issues`, 10) and the schedule
  (`schedule`, default triage). A pass starts on an `evt.scheduler.tick` of that schedule (one per
  repository; a tick past its `not_after` is dropped) or once `new_issues` newly opened issues
  since the last pass (neither reopened nor created before the last pass started) are still
  open. While a pass is under way, no second one starts for that repository: issues opened
  meanwhile count for the next pass, and a tick meanwhile is dropped.
- **No task, no topic, no tree.** A pass binds no worker, takes no place of N, and has no
  task row and no decision. `note.triage` names the repository and no issue, so it opens no
  topic at the seat (as `note.distil`, [workflow 13](#13-a-topic-closes-and-a-layer-grows)):
  its turn runs in a session of its own, from the three base layers (with the pass's
  repository as the project layer), over a read-only copy of `main`'s files from the host's
  shared clone, with no round end and no handoff. The role forgets the session before and
  after the run.
- **Reads and writes through the relay.** Through the bridge, the turn sends `req.forge.find`
  (v2: search, list open issues, show one whole; not limited to the pass's repository) and
  `req.forge.write` (v3: new issue, comment, label, and `close_issue`, which among roles only
  triage may ask, beside the operator) for the pass's repository alone; `ask` and any write to
  another repository are refused.
- **End and failure.** The model ends the pass with `note send --kind done`
  (`evt.roles.done`, naming the repository alone); without it, or if forgetting the session
  fails or an end stops it, the turn fails and gives no count. `evt.bridge.turn` (ended or
  failed) or `evt.bridge.note` (dropped before a turn starts) marks the pass ended in
  `doc.coordinator.triage.<repo>`. A failed pass is not retried: the next cause starts
  another. If enough new issues opened during the pass, its end starts the next pass at once.
- **Restart and ways out.** The coordinator writes `doc.coordinator.triage.<repo>` before
  sending `note.triage`, with the note's ID made from the causing event and the repository,
  so a redelivery sends the same note once. A waiting pass that does not start is ended by
  `hgl-ai bridge override drop NOTE --at REVISION|none --reason TEXT`; a running turn ends by
  its limits or `req.bridge.run` (`end`).

## What a feature looks like across these workflows

A feature never adds a new crossing by itself. It is planned as: the contract that changes,
the unit that provides it, the units that read it. Each is one change, gated alone, landed
by workflow 5 and deployed by workflow 6. The contract lands first. The provider and the
readers are then worked side by side. An implementor that is blocked on others of these
changes can name them as [what it waits for](../../contracts/README.md#what-a-blocked-task-waits-for),
and is started again when all of them have landed.
See [the build and change unit](5-build-and-change.md).
