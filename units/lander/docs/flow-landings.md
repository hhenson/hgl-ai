# Recovering flow landings and scoped marks

## Recovering flow landings

Leave `[lander] write_v5` off until both slots run the recovery reader
from #7039 with the history fix from #7050. The Forge receiver and install
access window must also read v5 everywhere. Then roll the writer, enable
`write_v5 = true` on every holder and only then activate a flow row with a
`land` step. For a tested unit train enable Forge’s unit train admission
for the destination too. To roll back, remove the land steps first, then
disable writes. Keep the readers while a saved attempt or reachable mark
can name v5.

The destination switches when any land row can match its repository glob.
Other repositories keep their old marks and status text. An individual
landing uses a one-member train. Each member takes the first matching row
whole. A missing land step keeps the seven default needs. An explicit
empty list still requires the exact PR, task, visit, head, risk record
and clean merge chain. Line 5 asks for the combined build and release
pass only when testing is due. A test waiver needs a live waiver for
every member, including members that omitted testing. An omission alone
needs no waiver. The sign-off and review lines can be selected independently.

The status lines show omissions and waivers with the recorded setter,
reason and waiver deadline. The saved mark binds one rules revision for
the push. A changed revision, moved head or expired waiver invalidates
the decision. The next look judges again. After a refused push, Git
settlement comes first. Line 9 reports the receiver’s reason, including
the PR and need when supplied. Changed evidence triggers a new judgement.
Other refusals wait for the retry. Repeated refusals of a pinned gate or
the same gate-free decision call for operator attention. A receiver
refusal never fails a test.

A member that needs no tests waits outside the group until its landing
proofs hold. Independent changes can land while its review is pending.
Changes that carry its commits wait with it even if queued first. Later
changes with overlapping paths and changes that depend on it through a
saved gate also wait. Once a hold and test waiver expire, a change can
start its own gate while a review required only to join is still pending.

A missing test plan cannot waive the designer read of a contract when
the row requires the pull-request proof.
If the group needs a shared gate, each prefix must have a usable plan
for failure isolation. A gate-free prefix without a plan lands separately.
For a gate-free push, each merge announces only units changed against
its first parent that still have a manifest at that merge. Their platforms
come from those manifests, including when renewal has only the mark.
A change that would deploy more than one unit or names invalid deployment
platforms waits outside the group with the reason on line 1.

Recovery checks the repository, tasks, shared rules revision and complete
merge chain. Replay uses the accepted needs and exceptions, even after a
waiver expires. A member that omitted testing and supported another
member's test waiver reports both exceptions. The original event IDs
remain tied to the repository, pull request and merge.

## Plan for changes during a push (#6843)

Use the union of member dependencies from the earliest place per subject
(see `history::kinds`, `View::concerns` and `Decision::before`).

* Ready, receipt and signoff events and bridge turns can change authorship,
  independence or approval. Include blocked for an architect's bar, and
  done, blocked and coordinator decisions for a designer's read.
  A worker or topic turn belongs to its repository and task. Another task's
  turn cannot write this task's history or retract its review. Compare all
  names in envelope and body, including the seat, with every member's
  repository, task and PR. Role or head alone cannot prove independence.
* Forge PR events track visits and merges. Issues, comments and reviews
  can invalidate risk, including linked issues outside the repository.
  Builder built and not_run and tester verdict and not_run events can
  change the proof by work ID, including reused originals. A different task
  alone proves nothing for these dependencies.
* Keep exact revisions for rules (including freezes), member risk and all
  supporting build and test records. Bind the whole owner thread set as a
  new thread can block a member. Bridge seat documents help prove past
  gaps only. Keep the settings digest, Forge facts and source visits.

The lander reads each EVT place again from the saved train decision through
a fixed tail after rechecking every member. If there were turns, all must
be understood and unrelated to every member. Only then does the final
decision bind the turn subject through that common read. All other bounds
stay at their original places. Save the exact train mark under the lease
before pushing so recovery can compare it in full. A one-member v1 mark
uses the same final read. A failed read or save stops the push.

The receiver still refuses any later matching message under its locks,
including a turn between that final read and the atomic push. To cover
that interval, first version the mark contract (#6844), then deploy Forge
readers and recovery (#6845) before enabling a new writer (#6850). Keep
old marks strict. See [scoped landing marks](#scoped-landing-marks) for
the writer.

For the new mark, under the same source and database locks, make the last
hub check before the atomic main and mark update against a fixed EVT tail.
Read every sequence after the earliest EVT bound through that tail inclusive.
Apply each subject's own lower bound. Validate stream identity and coverage
after reading. Refuse gaps, unreadable messages, unknown versions of bound
events, conflicting names or uncertain scope. Only pass a later bound event
when its validated dependencies are disjoint from every member. Start with
turns. Keep the strict check wherever the mark lacks enough information to
prove disjointness. The tail is the EVT decision point. Later arrivals have
the same race as today's final read.

Script the receiver with 200 unrelated turns (both refs advance), a member
reviewer's withdrawal among them, and an unreadable place (neither ref
moves in either failure). Until rollout, shorten the retry after a refused
push and report refusals on line 9 of each active train member.

## Scoped landing marks

With `[lander] write_scoped = true`, or the rule `lander.write_scoped`, which goes
before it, a landing by the default rules names the
task of each member, so that the receiver can tell later events of other tasks
(#6850, "Scoped landing marks" in `contracts/README.md`):

| Landing | Mark |
| --- | --- |
| a group, or one member, with a unit gate | v7 `units` instead of v4 |
| a group of two or more with a repository gate, no build of it [compiled ahead](trains-compile.md#compiling-ahead) | v7 `repository` instead of v2 |
| a group of one with a repository gate, no build of it compiled ahead, in a repository of `write_v9_repositories` | v9 instead of v1 |
| one change outside a group, of a repository whose only row is `repository`, passed on the `main` that it lands on | v6 instead of v1 |
| any other single change, any other group, a [stack](gates-ahead.md#gates-ahead), an override, a fence | as before |
| a destination with a land step | v5, as before |

A build compiled ahead keeps the old mark: it needs its events, and v7
`repository` and v9 cite none. The gate of a group of one runs on its merge, and
v6 needs work on the head of the PR. So it has a mark and a switch of its own
(#7777): a host with `write_scoped` on writes no v9 before the repository is in
`write_v9_repositories`.

The task is the one that the change was judged for, or the PR where the ask
names none. The exact mark is saved under the lease before its only push,
also for v6 (`scoped` in the record). Restart, renewal and the recognition of
earlier landings compare or read the whole mark. The set-aside of a group does
so too where the primary has its history. That of a single, v1 or v6, does not:
it rests on the operator's outcome and on `main`. A `waiver` mark has no writer
and is not read, as the receiver refuses it.

For strict marks (v1, v2 and v4), the lander checks the final EVT interval
against every member and advances all event bounds together. A later event
on a bound subject can still refuse the push.

**What passes is for the receiver.** The contract text lets only turns of other
tasks pass. The receiver in this repository (`hub/scoped/others.rs` of
`units/forge`) also passes other events, such as a label on an issue outside
the group (#7131), if the risk records show all that the members rest on.
Which of the two a deployed receiver does depends on its build. An event about
a member is refused by both. The scripted receiver of the tests here checks
neither later events nor the work behind a gate.

Order of the rollout, as the lander cannot check the first two steps:

1. The Forge receiver (#6845) and the install access window (#6909) read v6
   and v7 everywhere, and the receiver has `landing_settings`.
2. Both slots of the lander run this reader. Keep `write_scoped` off until a run
   against the real receiver under turn traffic has passed and its result is
   recorded on #7138.
3. Set the rule `lander.write_scoped` to true, or `write_scoped = true` on every
   holder. It counts from the next look.
4. For v9 deploy the receiver (#7776), the access window (#7811) and this lander in
   both slots. `write_scoped` can stay on. Keep the repository out of
   `write_v9_repositories` until a run of v9 against the real receiver has passed
   and its result is recorded on #8347. The run on #7138 does not cover v9.
5. Add the repository to the receiver's `repository_train_repositories`, and only then
   to `write_v9_repositories` on every holder.

Where the rules set `lander.group_proof` of a listed repository to `compile`, or its
`lander.train_repositories` to false, a group of one keeps v1, as the receiver would
refuse its v9 mark.

To roll back set the rule `lander.write_scoped` to false first, or empty `write_v9_repositories` for
v9 alone. Keep the readers while a saved attempt or a reachable mark can name v6, v7
or v9: an older lander cannot settle one.
