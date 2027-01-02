# Shared trains

### Shared trains (#6010)

Off by default. A repository with the sole gate target `repository` lands
its trains by v2 marks, one with units by v4 marks. Roll Forge's receiver
of that version, Tree on every builder, Rules, Coordinator and all Lander
recovery readers before enabling the writer. For units also list the
repository in Forge's `[receiver].unit_train_repositories`, in the same
drained change: Forge refuses the marks of the other kind.
Keep the newer readers through rollback. Before setting or reverting
`train_main`, follow [the Rules procedure](../../rules/README.md#switch-the-train-review-base).

1. Set `[lander.figures] batch = 0`. Verify the settings health check.
   Drain earlier individual gates and their tests, retry work, pending
   sends, unsettled pushes and publication. Stop any hand train. Saved
   `gates` rows record history. On selection the lander waits for running
   builds and release tests, even after a change of main.
2. Set `train_repositories = ["demo"]` in `[lander]` for the served project
   and `trains = 4`, then `batch = 16` in `[lander.figures]`. Use the same
   settings for every holder. One train per selected repository owns a
   place through publication. The private hub document `doc.lander.trains`
   reserves places by revision before gate admission. Lease expiry frees
   none. The journal sets `train_place` before reserving and clears it
   after release. This fences a delayed admission on takeover, even
   when switching to `followed`. A damaged roster is
   [rebuilt](ways-out.md#a-saved-document-that-cannot-be-read) at the next admission
   or release. That can bring back a place given up at that very moment:
   the next admission that finds no place free drops each one whose
   journal reads and marks none. Individual repositories without a
   reservation skip it. Line 5
   reports a wait for capacity. Individual gates elsewhere are outside
   this count. Neither `gates_ahead` nor wide hours schedule trains.
3. For a graceful stop, set `trains = 0` and let admitted trains finish.
   For handoff, set `batch = 0`. The next look settles prior pushes,
   waits for issued work and releases the gate without starting another
   train push. Selected repositories keep unlanded asks queued even
   with a passing individual gate. Wait for no saved attempt in
   progress, no `train_gate` or running work and no place in the roster.
   Keep the pause through the hand merges and their Forge reports.
   Remove the project from the list before restoring `batch = 1` for
   individual gates. These figures apply across repositories.

Local quick checks and a train override accepting an external pass or
waiver remain separate work. Never substitute
individual `override merge` pushes for one verified train.

Before asking the receiver about queued heads, the lander checks each against
published `main`. If it cannot establish the base for one head, that ask
waits on line 1 while independent asks can proceed. Incomplete merge
history still holds the whole train. The lander states a separate refusal
for each confirmed conflict and forms the train from the remaining asks
in the same look. A pinned gate still gets
its decision before the waiting group. Where landing rules apply, queued
heads are checked for dependencies before that decision. A missing risk
record keeps descendants waiting until the ancestor's rules can be judged.
When the record returns, testing can start while review is pending if the
join rules allow it. An expired review wait still requires the review.
Visits to unqueued pull requests can wait. A skipped visit stays unknown until
a later look can ask about the open pull request.

#### A member that changes (#7897)

- **Before the group is saved** and its first build is asked for, the lander reads each
  member once more: its head on the forge, whether it is open, and its hold labels. It reads
  the events since the look from EVT itself, as its own index can be behind, and the risk
  document of each. One that changed is left out, and line 9 says why. So is one whose labels
  are not known just now, as while Forge reads them again. Under landing rules such a member
  takes along all that depend on it, as in the look. So does one that is held and needs no
  tests, as no gate of its own protects the others.
- Those behind it are judged again on the shorter prefix, without a new question to the
  receiver, and the rest forms the group in the same pass. That takes time too, so the group
  is read again until nothing changed. If nobody is left, each is told why, and the next look
  follows once the lander has the news.
- **A new head, or a close, while the group builds** ends the group: it cannot land any
  more. Its builds and tests that still run are stopped and not waited for (#8493), and the
  rest gets a new gate.
- **A hold while the group builds** stops no build, as the label can go again. If it goes
  before they end, the group goes on. Else the group ends with them, and the rest gets a new
  gate. Only [a search](trains-red.md#a-red-train) ends at once, with its builds.
- **Which labels count until when** (#8492):

  | Label of a member | Counts until | Then |
  | --- | --- | --- |
  | in `hold_labels`, such as `hold` | the push | the group does not land |
  | of an open question to the owner, or an open thread | the push | the group does not land |
  | in `wait_labels`, which only delays a start | its gate is saved | ignored: the gate goes on, and the change lands once it has passed |

  A label in both lists is a hold. Before the gate is saved both lists are read again too: one
  that changed since the look counts at once (#8630). `wait_labels` count for a group's gate, for an
  individual one and for a stack of them alike. They count again where a new gate is due:
  the group or its platforms changed, its search is stale, or `main` moved. The member is
  then left out, and line 7 names the label. An individual gate has begun while the builder
  has work of it, or once one of its platforms has passed. A change that needs no tests starts no gate, so
  it lands under such a label, but joins no group that needs a gate.
- **A label the forge told of but has not read yet** leaves the risk document behind the
  pull. A finished gate then stays whole for up to `figures.risk_seconds`, and line 5 of its
  members says so. Nothing lands meanwhile. Once the labels are read, the table above decides; if they are not
  read in time, the group is formed without the member.
- **Before the push** there is no further read: the [landing](../README.md#service) has Forge
  read the labels of each member again, and the receiver compares the heads itself.
- A compile ahead for the next train reads only the head again before it is sent.

Within one workspace the lander keeps Git results by object ID, including
conflicts, paths and the parents used to check writers. Each formation reads
the queued refs together and shares the merge history, rules and owner
threads. It selects the evidence of every waiting change once, and again only
when a new index replaces the one it read. A page that cannot be read does not
stop the judgement of the changes before the first one that needs it. That one
ends the look, also for the changes after it, and admissions not yet published
wait for a later look. It reads each pull's risk document once. Up to
`figures.train_reads` pulls can be read at once. Decisions still follow admission order.

The lander asks the receiver again before reading evidence for admission.
A branch can leave and return to the same head, or the task or closing
issues can change without a new commit. The final checks before a push
read the live refs and evidence again.

The health check `landing_to_gate` shows each repository's last interval
in milliseconds from first observing a successful landing to sending the next
gate request. Settlement retries count toward the wait. The sample uses
the send time once the hub confirms dispatch, even if no builder replies.
A hub error leaves the wait open. The check also shows the current wait,
including time with an empty queue. A later landing starts a new interval. Samples start
over when the service restarts.

The dispatch journal records
the first parent, visit and overlapping PRs for each member in `train`.
Each look judges them again, then tries new asks in queue order.
Each member must lack only the gate on its proposed first parent. Line 9
shows that parent, the member's place and the tip. The status's `main` stays
at published main. A conflict waits beside the train and line 6 names the
first member whose merge conflicts. A restart rebuilds the same commits
from the same base and heads.

Above a predecessor, a stage can select `train_main` (#6020). With
`stacked`, only an exact receipt on published main qualifies. Otherwise
each stage keeps its own base check. A prefix wait appears on line 9
while line 2 reports the standalone review.

For a single repository target the gate keeps the tip under
`refs/landing/ahead/`. It checks that the comparison from published main
covers every path that a member's merge changes, then asks once per
platform. A path of the branch may be absent where its merge leaves it as
it was, because main or an earlier member holds the same edit. The gate
then asks for a full build, so that no step for that path is left out. A
member whose merge changes nothing at all waits. When a gate, or the one
compiled ahead behind it, goes without a ready member, line 5 says why, and
repeats it while that member waits. A restart forgets it until the next
formation. Members that need
different triggers (pull request or nightly) use separate gates. A change
to the root `recipe.toml` or `tests.toml` lands alone. The builder selects
steps and triggers from the tip. An edit can change which checks cover
the other members, and Forge requires a separate gate for each such edit,
even for two edits in a row.

When the first ready change needs that gate, the lander first tries to
form a train of other ready changes on published main. Saved predecessors,
stacked heads and shared paths keep dependent changes behind the edit.
The edit goes first when fewer than `figures.recipe_min_others` can pass
it or `figures.recipe_max_trains` trains have landed ahead of it. Line 5
shows both limits and the count. The dispatch journal counts each landing
once, including after a restart. The choice applies at formation, before
the gate is pinned.

Later arrivals wait in the next train. The journal saves each request before sending and the reply
separately. A second copy of the gate and job IDs (`train_sent`) protects
the tip ref during queue repair. A main move waits for the old builds and
release tests, including automatic retries. A build under one of its IDs
whose record names another asker is not its work and holds up nothing,
also where the builder's refusal was lost (#6588). A record that does
not say whose it is does hold it up. A withdrawal can stop the train's own
work. Work with a saved stop holds up nothing, whether or not its host has answered (#8493). A fenced miss keeps the same group for revalidation.
Line 9 counts failed pushes of the current gate, including those without a
reason. Settlement saves the count in `train_refusals` across restarts.
Replacing the gate resets it. An attempt stopped before pushing or lost
on takeover adds nothing.

A failed gate stops its other jobs and looks for [the change at
fault](trains-red.md#a-red-train). With `gate.stop_on_failure = false` it waits for their end first. A conflict on main ends the ask. A conflict only with a predecessor
waits. A changed base, visit, membership or piece of evidence discards the search.

The integration-only preview can stop with the pass pinned.
Dispatch refreshes every
member's risk and records one decision under the lease. It judges each
member again and checks the revisions behind the shared build and tests.
For two or more members, one v2 mark binds the earliest bound per hub
subject and each member's Forge answer. A single push advances the mark
and moves main from the published base to the tip. One member uses v1, or v9 where [`write_v9_repositories`](flow-landings.md#scoped-landing-marks) names the repository.
With units it is a v4 mark, also for one member, and names the build and
the verdict of each unit and platform of the gate. Each member proves its
own targets by that shared gate.

In a repository with units the branch and first-parent changes must agree
on the target. The kit adds the inventory of that merge. Each active
member's status shows the ordered union. Later admissions keep their own
targets and wait for the next gate.

Each pair gets one full request at the tip against published main, sent,
saved and retried like those of `repository`. Read
the kit and contracts test plans on published main and other tests at
the tip. If the gate includes the root, both changes of every member
must select the same trigger as the comparison with published main.
Split before a mismatch or a root recipe edit. A root recipe edit
rides alone.

A pair passes by one build and one release verdict of the services
themselves, which answer a request that the saved gate sent, a retry
included. Every record behind them has to be a full gate of the same
final PR, published main, tip and tree. That includes the producers of
reused work, which have to state the same inputs. Ready work, a prefix's
gate and a replaced producer do not count, even with the same tree. A
unit has one build recipe on all its platforms, and no event or record
proves two pairs. Forge refuses the same at the push. Line 5 says why a
pass does not count.

#### On and off for hgl-ai alone (#6506)

**Off is the default and stays so until the operator starts the trial.** Two lists switch
it. Each program reads its file again by itself: no restart, and no other repository
pauses. `figures.batch` (16) and `figures.trains` (4) keep their defaults. Both count for
all repositories, so do not use them as the switch of one.

Once, before the first time:

- The versions above are in place, and hgl-ai is served here (`followed` is not set).
- The Forge receiver has `landing_settings`, `[receiver.hub]` and
  `judge_repository = "hgl-ai"`. The last alone switches nothing on.

Each list has two places, and **each step below, on and off, changes both**: the live file
that the step names, and the input file of `install landing`. Its next run writes the live
ones from there, so a list left on in it comes back after the switch off. There the lander's
is in `[program.lander.settings]` (also in the file of `install stage`, if that installs the
lander), and Forge's, with `judge_repository`, in `[receiver.settings]`.

**On**, in this order. A repository listed already stays in the list.

1. `[lander]` in the host's settings file of every lander:

   ```toml
   train_repositories = ["hgl-ai"]
   ```

   The health check `settings` shows the list. Gates of single changes end first: line 5
   and the landing health check list the blocking builds. A passed build with
   no automatic test claim waits separately from queued or running work.
   None of these gates starts a landing any more. Then one gate starts for the whole stack.
2. `[receiver]` in the settings file of Forge's receiver, before that gate ends:

   ```toml
   unit_train_repositories = ["hgl-ai"]
   judge_repository = "hgl-ai"
   ```

**Off**, at any time, also under a running gate:

1. Take `hgl-ai` out of the lander's list. With no other repository in it:

   ```toml
   train_repositories = []
   ```

   The same in `[program.lander.settings]`.

   The train does not land any more. Its builds and tests end by themselves, then it gives
   up its place, and every ask that is still open gets a gate of its own. A push under way
   is settled first.
2. Wait until `doc.lander.trains` does not name `hgl-ai`. Then take it out of Forge's list,
   and leave `judge_repository` as it is:

   ```toml
   unit_train_repositories = []
   ```

   The same in `[receiver.settings]`.

Between the two steps Forge refuses the pushes of the other kind. That loses no ask and no
gate: the lander tries again, and lands once the second list follows. It does not land
anything until then, so do not leave it at one step.

While it is on:

- [A red train](trains-red.md#a-red-train) sends its change back, and the rest goes on. Past
  `figures.red_builds` the train waits, and the health check `landing` names it. Then find
  the member, and take it out with `hgl-ai land override drop` and the values of
  `hgl-ai land pending`. The rest gets a new gate.
- A change of `kit` or `contracts` in the stack makes its gate the wide one. The label
  `hold` keeps such a change out.
