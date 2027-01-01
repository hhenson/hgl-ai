# Integration tests and limits before live use

## Integration tests

`integration/live/service.rs` runs the service against a played coordinator,
builder, tester, bridge and a bare Git forge: one landing on JetStream, the
rest on the memory hub. `receiver.sh`, a hook of the bare forge, plays the
receiver: it answers questions and checks the identity, base, head, visit and facts
of each attempt. It does not read the hub, so the tests check the bound places
against the hub themselves. The lander is stopped at each write of a landing in
turn: the dispatch journal, the public queue, the status, the landed event
and the gate request. A cold evidence page holds one repository while another
pushes. Restarting with the journal still at `Dispatched` checks for one push
and one landed event. A held lease leaves the only round free for another
repository. Each write of a refusal fails in turn. Interrupted
evidence writes are unit tests of `history.rs`. `loss.rs` has the changes that land
past a loss and those that wait.

`merge.rs` has the operator's `merge`: an ask that waits for good and lands by the command
of its status, the refusals, a stop at each write, and an attempt of an override that is set
aside. The played receiver takes it without evidence, as the forge's does by its own tests
(`units/forge/tests/integration/receiver.rs`). The two together are the matter of
`integration/landing`: a unit's tests have no other unit.

`renew.rs` gives the played receiver another identity after a landing, and while an attempt
is not over. There and where the mark is lost the operator sets the attempt aside, and
the next ask lands.

`follow.rs` has a followed repository: a merge recorded once, over a restart and each write
that fails, and asks, overrides and a line set in the middle of an attempt that move nothing.
`byhand.rs` has merges by hand on a served one, a stack among them, and the lander's own
landing beside them, with others that Forge names the same merge for. `skip.rs` has a merge
that cannot be recorded, on either: the way past it, its refusals and an EVT made again.
`unread.rs` has each saved document that the lander rebuilds, from the unreadable value to the
work going on. `queue_renew.rs` has the dispatch document, which the operator renews: a bad ask,
a lost attempt that landed or did not, a pending drop, a wrong shape, a lease, a lost attempt
of an override, a failure of each write, and another lander after each step.

`tests/integration/matrix.rs` does so for the kit and the contracts, with three units on two
systems. `checks.sh` plays `hgl-ai-checks`. One result is withheld, one is of another
recipe, main moves, an inventory does not fit, the designer's read is late, and a head has
merged a newer main than the forge first shows, by whoever moved it. `tests/integration/wide.rs`
covers `wide.hours` (including midnight wrap), `wide.at_once` (including `0` and a running wide
gate behind a late ask), finishing a begun gate past the hours, waiting without holding up
other asks, live changes and bad values in the `settings` health check.

`read_paths.rs` has the same read for the owner's `read_paths` in a repository whose only row is
`repository`: with it and without it, a rename, a waived review, the architect's bar, and a line
that is added after the gate.

`ahead/train/` has the shared trains. For a repository with units `units.rs` has the plan, the
v4 mark, a failed unit with its member dropped, and a restart after the save of the jobs (`train_sent`)
and after that of the decision (`attempt`). `trial.rs` has the
service loop from the switch on to the switch off (#6506): a stack that grows under its gate,
a `main` moved by hand, a new head, a closed change, and the lists of lander and Forge a step
apart. `receiver.sh` plays Forge's list, not its proof of the units: the tests of
that are in `units/forge/src/receiver/train/`, and no test has the two together.

`ahead.rs` has three asks whose gates overlap, a `main` that moves under a gate, also under
one that then fails, a restart between the gates, the order of the landings, which
units pass one that waits and which do not, a gate that no builder takes, two asks for one unit and the figure `gates_ahead`. `ahead/stack.rs` has the gates
on top of others: over a restart, a failure, a conflict, one that leaves, one that is late, a
landing past them, a change of the checks below and on top, the figure `stack_ahead`, a base that the forge
lost or does not let go, a fence that another holder moved, and a drop in the middle of a look.

A scripted clock (`Watched` in `service.rs`) tells when a landing loop rests, and a test then
moves the time. The timer of the risk rechecks runs beside the rounds and does not count as rest
(`RISK_RETRY`). A rest that has ended counts no more. A test asserts a status or a gate at a
rest, so a wrong one fails at once.

News ends a rest before its time, also news that came during the round before it. So a rest
names no attempt. `tries` in `service.rs` does: each request for a read of the risk with its
time and deadline, and the statuses after it. `Idle::round_after` tells of each rest of the
landing loop, whatever its length (`ROUND_REST`), so a wrong delay or decision fails at once. Where a test needs the whole delay, the played builder states
its events first (`EventsFirst`), and its answer is held until the lander has read them.

The integration tier runs isolated NATS servers and bare Git repositories.
Played peers publish the request, gate events, work documents and rules.
After a push, the test moves the source branch, replaces the lease holder
and Git workspace twice, changes the policy and checks for one landed
event with the saved judgement.
A second case publishes a late risk change after the fenced save and checks
that neither Git ref moves. The fixture checkpoints ten events with their
original places under a private lander lease before deleting them from EVT.
After takeover, a gap or stale prefix blocks retry. Reloading the checkpoint
keeps the higher tier in force even though the surviving snapshot omits it.
Another case opens an owner question after the fenced save and checks
both refs before the next holder reconciles the missed push.

## Limits before live use

- The forge must run the receiver with `landing-attempt.v1` (#3358) and with
  hub reads of every bound stream (`contracts/receiver/hub.toml`).
- Each refresh writes the risk document again, also when nothing changed. One
  between the last read and the push gives a hub refusal, which counts. The count
  keeps the refused subject.
- The receiver does not cover the labels of a task that moved to another
  repository. Only its events and the risk document do.
- The receiver refuses a question that names an issue which is gone. If the risk
  document still names it, the ask waits with that reason until the forge reads
  the risk again: after an event, at a reconciliation or for another asker.
- A change on the forge that is neither published to the hub nor among the
  receiver's facts, and that came before the question, is not seen.
- The visit cutoff compares the forge's reflog clock with the hub's storage clock.
  Clock skew shifts the boundary by that difference. If an old evidence page omitted the
  storage time and the event has expired from EVT, that event earns no credit on a
  timed visit. An older receiver still requires fresh evidence after observation.
- A push that failed before a restart is counted as not known whether pushed, though its
  reason may have been shown. A lander from before #4511 does not read a journal with such
  an attempt in its count.
- The hub keeps the documents of each spent ask, drop, pull request and dropped head,
  every evidence page and the index. Their number grows, but no document does. An
  interrupted write can leave parts of the index that nothing names.
- A forge v1 review with `owner = true` identifies the reviewer. It cannot
  show whether the approval was dismissed, superseded or deleted. Until
  #2960 and the forge publisher (#2392) supply the current decision on this
  PR and head, refuse `bar = "owner"` and the exception for a new omission
  even when the builder reports `no-builder`.
- Dispatch tests use one unit and explicit verdicts.
  All platform omissions are refused pending checks of protected settings,
  recipes on main and the staged merge, the release list and builder capability.
  The builder's own statement supplies the build recipe revision. The
  test recipe revision is the digest of the staged merge's `tests.toml`.
- The kit and the contracts were proved against played peers only (#2695).
- No contract gives the platforms on which a release carries each unit, so a release adds
  none. A platform that a `unit.toml` names, and neither its row nor the repository's
  `verdicts`, is not reported: `linux-arm64` has no builder.
- For a first unit the lander does not read the reviewed plan. The builder holds the
  change to it.
- Once `units/release/release.toml` has a `[[release.platform]]` row with units, neither
  `units/release/` nor the kit has a gate: packed inputs are not planned yet (#4358).
- v2 refuses the ordinary landing of a pull request that the owner's account wrote
  (`holds_status`). `evt.forge.pr.v1` and `doc.forge.risk.v1` name no author, so the
  lander lands it like any other. #2410 asks for v2's prerequisites.
- The staged ref of a change that was refused or closed stays on the second host. So
  does that of a landed one if its delete fails or the lander stops before it.
- Revocations come from `landing.revoked`. A revoked signoff's effect on a
  landing already judged is #2972.
- Not done: `land check`.
- The coordinator does not read the record of `set-aside` yet, so roll #4324 before this
  version. Before that, [ask again by hand](ways-out.md#an-attempt-that-holds-up-the-others).
- A merge by another lander or by hand whose event is gone from EVT before the lander read it
  is not recorded. The log names the places.
- Paths outside configured prefixes currently contribute tier 2 (#2924).
  Recorded origins, new sensitive files and `tier3_new_exceptions` still need
  the rest of v2's path checks (#2929). A tier 2 waiver can be wrong for those files.
- A question names its issue by a short or a qualified name. One with the same
  repository name and number blocks even if the owner differs.
- The refresh proves what the forge showed when the adaptor read it. A change
  after that read is missed where its webhook is late or never comes (#2962).
- The coordinator reads label events until #2409. For a task labelled before
  the hub existed, its view of the class and the lander's can differ.
- An issue's events carry no owner. A `risk-high` event of another owner's
  repository with the same name and number counts too, which can only raise
  the tier. The document's subjects stay apart by full name.
- EVT retains 14 days and the judge needs it from place 1. There is no
  starting place to set: nothing can show what an unread place held.
  1. Start the lander within 14 days of the hub's first event.
  2. Before the first landing, its `evidence` health check must be ok: read
     through the newest place, with none missing.
  3. If place 1 is gone by then, nothing lands. Ask the architect. Do not
     set a place by hand.

  A range lost later stops only the changes that it can be about ([above](ways-out.md#a-loss)).
  An evidence head that is unreadable or gone is [made anew](ways-out.md#a-saved-document-that-cannot-be-read).
  Where the saved time of the bridge's stream is lost with it, or facts are lost or given up and
  EVT no longer has the places from before that time was saved, nothing lands past the loss but by
  `merge`.
- The forge adaptor writes the risk document (`units/forge`). Where it does not run, or has
  not read a pull request yet, that ask waits at line 1.
