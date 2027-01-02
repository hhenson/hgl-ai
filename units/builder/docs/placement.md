# Placement: where a build runs

When placement cannot tell whether a repository change touches a release
path, it prefers a host that can run both plans. Otherwise it tries the
pull request plan first. Checkout checks the SDKs for the actual plan
before execution. If a different host is needed, the build keeps its ID
and moves to an eligible peer. An explicit host pin prevents a move.
A host that was away can reclaim the build once its old attempt has
stopped. A host that already checked the plan and lacked an SDK is
excluded from further transfers of that build.

## Placement

With one hub identity leave `peers` empty. For the per-host layout
(#2680), `host` must match the suffix of the builder's hub identity.
In each host file add one `[builder.peers.<host>]` per other installed
builder. Set `platform` (`linux` or `macos`), `arch` (`x86_64` or
`aarch64`), `slots` (default one) and `sdks` (an array of SDK keys,
default empty). Match the peer's actual settings. The local row comes
from the executor. Drain is a queue fallback. Retired and handing-over
builders take no new work. Work that only a builder in handover could run ends as
work whose builder is away does (below): its successor is about to start (#3219).

Set `[builder.waits] ready_placement = true` on participating builders to
place new Ready requests and [authors' own builds](#an-authors-own-build) through the coordinator. This live switch defaults
to false. Enable it only after Bridge and Roles understand Ready alternatives.
Explicit hosts keep their route. A platform pin limits the candidates.
Otherwise the default and the other complete pairs offered by Roles are
eligible. A repository build with no platform uses the recipe's targets.

Each candidate needs a current sign listing the repository, the unit's own
recipe on that host with a step for its target, a live tester there (by the
tester's `alive.v1`, `silent_after` included) and both queue snapshots.
`doc.builder.recipes.<host>` lists each host's recipes by digest, with the
texts in `doc.builder.recipe-text.<digest>`. Full queues count. A pair of which
either half drains is only the fallback. A pair whose plan takes a reserved
check name is left out if another offered pair has none. Windows is never
placed: its tester cannot read the files of such a build yet. A Ready for
Windows alone keeps its former way.

Builder and coordinator each serve one request at a time. So neither waits for
the other in one: the builder accepts a Ready, or an `again` of one, and
refuses it at once without a pair. Before it answers, `doc.builder.build.<id>`
is there, queued at that builder and with `placing`, which no builder starts.
So the lander's stops, `status` in a turn and every other reader of the builds
find it. The builder that accepted it then asks the coordinator, or any other
while that one is away, and saves the choice in `placing.choice`. The chosen host
checks eligibility again and writes its own start in place of that record.
Another choice is made only once that host is not eligible. All of this survives
a restart and a switch change. A stop, the end of its task or `end`, which any
builder can do, ends it as not run. The event of that end is tried until it is
sent. A retry of the coordinator that another build has answered with a result
meanwhile ends without an event. Where the hub does not say whether it took the
accepted record, the reply waits until it does.

An `again` that is delivered again keeps the time of its first delivery in
`doc.builder.first-asked.<id>`, and so its build ID. A stop of the former build
ends a retry of the coordinator, but none that a seat or an operator asks for.

An `again` keeps a host that the first asker named, but not one that the kit
passed the ask to. After `absent_for`, a takeover chooses again. A takeover, a
rebuild and an `again` of the coordinator go to active pairs only.

A build ID that is promised before its record is held in
`doc.builder.reserved.<id>`. It is first wanted, and held once there is neither
a record nor a landed artifact's claim. Every other build looks for that note
after its own record or claim: a wanted note goes, and before a held one the
build goes. A landing then takes its next ID, also once the holder has its
record.

When the tester fences an automatic release after its grace period, the
original pass keeps its files. Its replacement link commits one rebuild ID, held
before that. The fence ends that ask alone: work that it shares stands for the
others. Only a fence of an automatic release run by the whole agreed plan
counts, also of a retry of one, and with no other build that answers the ask.
One that may still answer is waited for. No other run of the tests on the fenced
build counts, with a result or without: the fence voids them. `fresh` of a build
that has such a link is refused. `fresh` of the work that it shares keeps the link
as the answer. `fresh` of a build that shares work first notes itself there in
`freshening`, which holds up the fence and which no reader goes by. `replaced`
follows once the work is replaced and that build is submitted, as another one can
have its ID until then. If the work is not replaced, the refusal or the next start
takes the note back. A linked rebuild starts only with the proof of its target,
its asker, its pair and the fence, however it came into the queue. A retry of it
needs the same proof, and `again_of` has to lead back to it, from each record to
the one under that very ID. A link that also has
an `override` proves nothing.

A fence with `ready_budget` says that the tester refused the run before any
step, as one step has a larger `memcap_gb` than that host has for steps. A
report that the run or the pass contradicts is no fence. Before the link one
builder reads `artifacts/pack/tests.toml` from the host of the pass. Its digest
has to be the run's `recipe_rev`, and the named step the first with the largest
limit of its own among those that the plan runs. The file has to be of that
repository and unit, and the plan one that the tester takes. Rows of the run may
name only steps that are left out, each as the plan does, and never the refused step, also after the link. While the file cannot be read
the fence waits. The link proves this check from then on. The rebuild goes only
to a pair whose tester is live, is not the one that refused, and has an
`in_force.pool_bytes` of at least `required_bytes`. This holds for the choice,
for the look before the start, for a takeover and for an `again` of the rebuild.
An `again` that names a fit host is placed there too, so its tests run there.
On the host that refused, the rebuild never starts. Without such a pair it
waits. Builders ask each other for that file, so grant the builder
`req.builder.artifact` before deploying this, and deploy all builders before a
tester writes `ready_budget`.

Builders follow tester records from startup and retry missing successors
at `look_retry` until a live pair can rebuild under the original request. A
stop or the end of the task ends it. An ask that names a life of its task ends
with a close after that place in EVT.

### An author's own build

With `ready_placement` on, an `iterate` build that an implementor asks for is accepted and placed as a Ready is (hgl-ai#8069).
A platform or processor in the ask limits the hosts.
A named host or tree keeps its route, and so does a build for Windows alone.
The coordinator ranks the same pairs, with these differences:

- The recipe is that of the commit where this builder knows it, else the one that is installed on the host in question.
- A host counts only with a TEST slot for the repository (`builder.test_slots.<host>.<repo>`) that its builder has in force.
  Its builds are counted by all its places or by these slots, whichever are fuller.
  One that is known to end for a newer ask of the author takes none of these slots, also while it still runs.
- For a build with `manual`, `builder.author_step_slots` in force there counts in the same way, where it is set.
  A host whose `builder.author_steps` lacks a named step is left out while another one allows them, also one that is draining. If each one lacks one, the ask is refused. A build that was accepted before the rules changed still gets a host.
  With zero of these slots a host comes last, and the build waits there.
  Without `ready_placement` the author's own host gives way in the same two cases, to a live peer that by its limits in force takes the build.
  A live peer that does not tell its limits yet comes before a host that is known to refuse the steps, and after one where the build waits. It checks them itself.
  A build of an absent host moves to one with zero of these slots only if no other builder is better. One without a TEST slot, or that cannot serve the recipe or could not run the build before, is not better.
- A host that has compiled this unit of the task before, and still has the files, comes first, the last one before older ones.
  It gets the build without a question to the coordinator if the expected wait there is at most `waits.warm_wait`.
  That wait is how many builds have to end first, times the median time of the last 20 builds of the repository there, over the places.
  Each other build of the task there, which has the one checkout first, adds that time once, and the longer of the two waits counts.
  One that is known to end for a newer ask of the author adds nothing.
  Where nothing tells that time, only a host where it starts at once is preferred.
- A build in a copy of the checkout, and one with an output directory of its own (`cold`, `measurement`, `fresh`), makes no host such a one.
  Nor does a build of the second kind look for one.
- Without a pair the build goes its former way, to the author's own host where that can run it.
  So do a unit that no host has a recipe of yet, and a step that only the commit has where its recipe is not known here.

The record says why in `author_placement`: `ready_placement` is the contract's for a Ready alone.
A newer ask of the author ends one that has no host yet.
After `absent_for` such a build is placed again, also where its host was the author's own.
The tester places the test run by its own order among the hosts of that platform, and does not keep it on the host of the build yet.

While it takes requests, a builder writes `doc.builder.sign.<host>` every
`waits.alive_every`, and at once when its waits, its remote executor or
`refuses` change. Before it stops taking requests it withdraws the sign, so its peers take it
as away at once. SIGTERM and SIGINT are such a stop: the builder ends after its
running builds, or at once as a standby ([Running](../README.md#running)).
At startup and after each successful `recipe activate`, the builder lists
`buildable_repositories` in its sign (#6505). A repository needs one installed
recipe with a step for the executor's platform and architecture. Snapshots
do not count. An empty list means none. An absent list means unknown, as
with an older builder, a scan in progress or a failed directory read.
Scans allow beats and withdrawal, and a share of the recipes goes on across
beats. A failed sign write leaves snapshot
sharing intact and the next beat retries with the latest list. Placement
still checks the requested unit, steps and SDKs.

The sign says how long it holds (`waits.alive_for`) and whether the
builder can run a build now (`runs`). Its age is by the hub's times alone: a
reader writes `doc.builder.mark.<its host>` to learn the hub's time. Once
the sign is too old, or while it does not run builds, the peers take the
builder as away and give it no work. An artifact claim that it has not
submitted moves to a live builder that can serve it. A submitted one stays until
its builder has been away for `waits.absent_for` (below).
With no live builder for it, a request or a landed artifact ends as not run
with the builders and the reason. Any builder finishes such a result if the
one that wrote it stops. A release whose inputs only a builder that is away
has ends the same way. `again` places it anew, and a builder that comes
back does not run it by itself. This has no `no-builder` cause, which says
that no builder could run it, whether up or away. The landed task's place
stays until the retry has a result or no builder that could run it is left:
each is retired or no longer in the host file. A read or retry of work on a
builder whose sign is too old is refused with the reason. One without its
executor still gives its logs and artifacts. The kit keeps the first
destination of a request, so one passed on just before its builder goes down
gets no answer: ask again under a new envelope id. Of a `log` or `artifact`
request, which only reads, it keeps no document (#4858). Update all builders
together, as one from before this rule gives no sign of life.

A builder that is away for a short time, as a laptop that sleeps, keeps its builds.
After `waits.absent_for` a peer takes over each queued and running one, without a
person (hgl-ai#6162):

- The peer must be up, take work now (no drain) and be able to run the build, by the
  rules for a new request. The build gets the platform and CPU that it had. A
  build whose ask names a host, a checkout or the artifact of a build stays, as does
  one that a worker asked of the builder beside it by naming no platform and that was not placed by room. So does a
  release until a peer knows its packages and has them all, and one that has chosen its
  packages already. They wait for their builder, or for `override end` ([Past a stall](../README.md#past-a-stall)).
- It keeps its ID and what was asked, and starts from the beginning. `moved` in its
  record has each former builder and the time. Whoever waits for the build
  gets one result, from the new builder.
- If the former attempt had chosen the commit of main to compare with, the new one uses
  the same commit and recipe (`resolved`), wherever main is by then. If it cannot, the
  build ends as not run with the reason. A peer takes the build only if it can do what
  that recipe needs. Without a copy of that recipe it leaves the build where it is.
- The built-in checks are no part of that. Each host has its own choice of the program
  ([The rules of main](recipes.md#the-rules-of-main)), so a build that moved is judged by that of its
  new builder.
- One write at the revision that the peer read decides. Of two peers one gets the
  build. The peer looks at the sign right before it. A builder that is back by that look,
  or that writes the record before the peer does, keeps its build. A sign between the
  look and the write is too late: the builder then stops its attempt.
- After that write each write of the former builder fails, so its late result is not
  told. Once it is back it stops its attempt, frees the checkout and drops the files.
- What the lander cancelled meanwhile, and a build of a task that has ended, ends as
  not run on the peer.
- A pass or a failure that the builder saved and did not tell before it went away waits
  for it. The lander takes a result only from the builder that made it. That a build did
  not run is told by the peer.
- A builder that never gave a sign, or whose sign holds, loses nothing. One that was
  told to stop renews its withdrawn sign while its last builds run, also at once when the
  waits change. That sign says for how long they are its own (`keeps_secs`, as long as
  `waits.alive_for`). After a handover it does so too, except while a sign of the new
  builder holds. A builder that stops also counts the builds that another one here finishes.
- The new build of a `fresh` that was saved and not submitted waits for its builder.
- Update all builders together: one from before this rule does not know that a build it
  had can be another's when it comes back.

The sign was at `doc.builder.alive.<host>` before, which is now the kit's
`alive.v1` (#4020). A builder deletes its own old sign there at its start. Update
all builders together: an older one and a new one each find no sign of the other
that holds, take it as away and give it no work.

Keep each service root outside checkouts, and checkouts outside it. On every per-host instance
install each unit's landed recipe as `<root>/placement/<unit>` for `hgl-ai`
and as `<root>/placement/repo=<repo>/<unit>` for any other repository.
Run `recipe activate UNIT --host HOST` on behalf of each instance, with
`--repo REPO` for a repository other than `hgl-ai`, to refresh that copy
and keep a snapshot under `<root>/placement/<sha>/`.
Activation and startup share commit-specific snapshots on the hub.
Ready uses the installed main recipe. A request that names a recipe
commit uses only data for that commit. The lane verifies the checkout.

A request that names a test twice in `test.steps`, or none, is refused: the
tester would refuse the event, and the asker would wait for good. A build
that an older builder accepted so ends as not run with the cause
`invalid-request`.

For pre-activation lookups, set `[builder.placement_sources]` entries
by repository to existing, up-to-date Git object stores on each
executor. Use full repositories with the required commits and history.
Placement reads them without making a tree or fetching. If an object
is missing or a candidate recipe or package list is invalid, the lane
checks it at checkout on the requested platform.

A release needs an exact package list from the configured Git source
or from `recipe activate release --host HOST` at the release commit.
Activation saves the required versions in `packages.json`. Placement
requires all inputs on one host. A landed release waits for pending
builds that could supply the required versions. The host with complete
inputs can take over an unsubmitted claim. Owners record directory
presence at completion and startup. The destination rechecks local
directories before admission and verifies versions and files at checkout.

A landed package goes to the builder that has most of the others of its
commit's list. Of builders with equally many, the one with more built at that
commit comes first. A build of another commit that still waits or runs counts too,
once its version is known from its record, a snapshot or the Git source. So the
packages of consecutive landings meet on one host, which can pack the release.

The kit forwards a shared request once. The builder that it passed an artifact
request to looks at the packages again. If another builder has more of them by
now, it refuses the request and names that one: ask again, with `--host HOST` to
be sure of it. On a tie, or where the request names its builder, it stays.
Without the recipe of the commit, only a builder with all the SDKs of this one
counts.

Reads and retries follow saved work. For a `no-builder` result, one whose
builder was away, or an unpinned release missing inputs, retry uses the original request and
current inventory. A worker defaults to its own installed builder, a
tree pins its host and a custom build follows the named artifact. Each
landed platform has one hub claim. Its revision fences reassignment,
submission and terminal settlement. The committed claim can restore a
missing build record on restart. Whoever makes or moves a claim wakes the builder it is for,
which takes it at once: its own delivery of the landing can come much later, as a builder that
has just joined first reads all earlier events (#6591). Each builder also looks through its
claims every `waits.claim_look`. As often it looks at their ages, apart from that: one without a
build after `waits.claim_late` is a warning in its log, once, and of the `artifact claims` check
in its health. Each host waits for all platforms
before removing its own task place. Completion wakes pending cleanups. A
pending join also retries after 30 seconds if a wake fails or tree
removal is busy.

### One fixed main

An operator runs `hgl-ai build run --purpose main --repo REPO --head SHA`.
The default covers every unit with a unit.toml at that commit, the root recipe and the kit and contracts directories where present.
Every request lists the entire batch with all build IDs. A refused pair leaves the batch incomplete.
Add `--unit UNIT` for a partial run without a batch matrix.
The result lists the batch and the build ID of each platform.
A refusal on one platform leaves the accepted IDs on the hub.

Set `builder.main_platforms.<repo>.platforms` in the operator's and builders' host settings to the landing matrix.
An entry under `builder.main_platforms.<repo>.units.<unit>` overrides it for `repository`, `kit` or `contracts`.
For example, an array can contain `linux-x86_64` and `macos-arm64`.
Run the full command where the builder can read the tree. Each unit under `units/` gets its platforms from that commit’s `unit.toml`.

Each builder verifies ancestry against freshly fetched main before acceptance.
The build uses the requested commit's recipes and runs behind foreground work.
A passing record reserves one tester run and lists its plan under `handoff`.
Acceptance and build success alone give no test verdict.
