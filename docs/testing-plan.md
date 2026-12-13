# Faster checks before merge

Proposal for owner review on hgl-ai#1942. Run only deterministic tests at
merge. Run tests that depend on real time, processes or external services
periodically and on the exact release commit before publication. This
replaces the path rule in hgl-ai#305.

**Prioritize the split.** Integration and fixture steps took **29m20s** in
the cited Linux run. The five smaller repository checks took **59s** combined.
A broken interaction can then land and go undetected until the next nightly run.

## Owner decisions

Record answers on hgl-ai#1942.

1. **How long can a live regression go unnoticed?** Recommend nightly on both
   platforms, with a missing result escalated after 24 hours. Twice daily halves
   the usual discovery window and roughly doubles scheduled work.
2. **Which landings pause?** Recommend letting the controller hold affected
   PRs for a confirmed serious regression while fixes and unrelated work
   proceed. Releases always need complete passing results on their own commit.
3. **Can an incomplete role image reach main?** Recommend moving the clean
   image build with its process tests, keeping a file inclusion check at merge.
   Keeping the compile at merge buys earlier detection at the cost below.
4. **Run macOS on every PR?** Recommend retaining both platforms. The macOS
   `test` step alone cost 3m23s–13m52s per cold build below. Limiting macOS
   to selected paths risks missing shared-code regressions until nightly and
   needs an explicit exception under `design/4-non-functional.md` §§6–7.
5. **Check each PR in a stack?** Recommend paying that cost for each distinct
   proposed merge tree. Reuse results only under the existing tree and recipe
   rules. A passing tip or matching patch ID can hide a broken earlier tree.
6. **Which local fixtures stay?** Recommend keeping deterministic in-process
   HTTP servers on loopback. Require scripted equivalents before moving
   offline Git subprocess tests so the gate still checks the decision logic.

## Where the time goes

I checked the operator's sample with `hgl-ai --json build status 20261212-180950-9bc834`
and recipe revision 333915. This cold Linux run took 2,664.8s (44m24s in the
summary). Of 65 steps, 56 passed and nine were skipped. Their durations sum
to 2,219.0s. Measure setup, capacity waits and cleanup separately to explain
the remaining 445.8s. Reported CPU totals 17.23 hours across processes.
The 3,039 passes and one skip are parsed
results. Many steps use the `lines` parser, which counts no tests.

### Ranked by measured work that could leave the gate

These are upper bounds from whole steps, including compilation. Subtract the
cost of retained checks and charge the nightly runs separately. No change has
been benchmarked yet.

| Rank | Work in that run | Change and cost | First detected later |
| --- | --- | --- | --- |
| 1 | 29m20s, 740 CPU-min | Split 46 passing steps after `test`, excluding `web` and packaging. Inventory mixed targets, extract deterministic cases and build fake services. | Real JetStream delivery and permissions, Git and forge transactions, CLI and installer behaviour, signals, process cleanup, network and OS races |
| 2 | 2m06s, 24 CPU-min | Split `role-image-context`. Check required files against the copy rules at merge. Build from the filtered copy periodically, including Linux base source checks (`role-image-sources` skipped here). | Missing embedded inputs that only a build exposes, image tooling and base source failures |
| 3 | 59s, 31 CPU-min | Share the checker build. Keep all scans, including the newer `test-sleeps`. Add in-process rejection tests before moving subprocess self-tests and `test-workspace` fixtures. | Broken checker CLI, Git fixtures and warm runner behaviour |
| Unmeasured | Part of `test` | Replace local Git calls with scripted results at merge. Keep real repositories in periodic tests. | Worktree lifecycle, Git merge and patch identity, atomic release ref updates |

Four more passing cold pairs from December 12 share a tree within each pair.
Find `test` by name on each platform and sum from `tree-integration` onward
for rank 1. Exclude web, packaging and the later compile flag check
`release-profile-override-integration`. The last two columns show costs
outside rank 1.

| Linux / macOS IDs (prefix `20261212-`) | Linux rank 1 | macOS rank 1 | Linux `test` | macOS `test` |
| --- | ---: | ---: | ---: | ---: |
| `184243-10453a` / `184243-fd02c7` | 26m50s | 39m24s | 2m01s | 13m52s |
| `201340-3f377e` / `201340-5ed86b` | 25m10s | 31m28s | 2m07s | 4m36s |
| `204822-6e1cdc` / `202138-a459cb` | 26m45s | 29m26s | 2m08s | 3m23s |
| `220916-579a23` / `224452-8b3dc4` | 26m09s | 32m56s | 2m33s | 6m49s |

Subtracting ranks 1 and 2 from summed macOS step times leaves 5m08s–16m29s
per member before further changes. Under contention hgl-ai#1939 reports
19m44s for `test` alone. Measure the new gate under concurrent builds.

I replayed each first-parent diff since November 28 (UTC+4), including both
sides of renames, against the Linux PR recipe at `5d4807435`. The median was
39 of 64 steps across 667 commits. Of these, 175 selected at least 60 steps
and 118 touched the recipe, which selects 63 alone.
At `02a6a1b2` the median is 41 of 66 across 690 commits. Recipe edits select 65.
These are simulated selections. Keep broad checks for recipe changes.

## Order of work

Run sections 1–3 in parallel. **Switch triggers only after** accounting for
every moved case, adding deterministic replacements and guard tests, resolving
the hgl-ai#1920 cases below and proving scheduled runs, alerts and release checks.
No real-time or real-process test may remain in the gate. Continue removing
existing waits in periodic tests and reviewing baseline flags after the switch
(hgl-ai#1072, hgl-ai#1941). Section 4 can proceed independently.

### 1. Account for every test before changing triggers

Collect expected and executed names by package, target, feature set, platform,
profile and fixture layout. Include doctests, explicitly run ignored tests and
web tests. Compare the union of both new tiers with the old full selection.
Require a destination for every case and a reason for each manual exclusion.
Fail on an empty filter, missing tool, unexpected skip or missing result.

Keep formatting, all-target/all-feature Clippy, repository scans, deterministic
web tests and distribution comparison, default workspace tests and doctests
at merge. Audit helpers and production calls too. The baseline misses indirect
launches. Keep Cargo launching harnesses and Git reading the scan base.
No per-test sandbox exists. Review each fixture and enforce the split with
feature selection, test inventories and the existing source checks.

* Keep in-process HTTP fakes in forge and notify when they need no external
  service, wall clock or polling. Check bridge and release helpers too.
* Script Git outcomes for tree recovery, review carry and release fencing.
  Move actual Git, Linux out-of-memory probes, child processes and live hubs
  behind `integration-tests`. Add explicit periodic targets where missing.
* In `crates/ci`, feed each scan valid and violating inputs with a fake base.
  Require rejection of a deployment literal, structural violation, unit process
  launch, test sleep and production timer loop. Feed the workspace runner a
  failed harness and a missing test. Prove the merge suite catches a disabled
  check before moving the corresponding end-to-end test.

### 2. Keep the important failures reproducible at merge

At `02a6a1b2`, summing column three of `ci/test-time-baseline.tsv` gives 116
flags in 44 files (74 process, 22 clock, 19 sleep, one hub), down from 118.
Some merely construct commands. Across tiers `ci/test-sleeps-baseline.tsv`
counts 383 sleeps, 147 polls and 313 timeouts or clock comparisons in 108 files.
These overlapping counts include hang guards. Review each, lower both baselines
with each conversion and enforce zero actual violations, including in web tests.

* Start with the intermittent failures in hgl-ai#1920.
  In `crates/build/tests/jobs.rs` alone there are 44 sleep, 15 poll and 56 timeout
  flags. Subscribe before submitting work. Hold a step on a channel or pipe,
  observe start and running verdict (hgl-ai#1939),
  acknowledge drain, release it and await the matching receipt. Record both
  admission and actual start order (hgl-ai#1933).
  Investigate reversals and missing receipts as possible product defects.
* Use paused Tokio or an injected clock for inbox deadlines, retries, leases,
  bus timers and soft limits. Advance just before and through expiry. Test both
  omitted pushes by identity with scripted deliveries, then check them on the
  real timeline periodically. Real server expiry needs a server event.
* Apply the wait rule (hgl-ai#1941) in both tiers. Replace polling,
  sleeping children and generic timeouts with
  notifications, stream events, EOF or completion barriers. Replace web
  `vi.waitFor` and the live viewer's timer loop with store notifications.
  Use the outer step cap to diagnose hangs. Never treat silence as success.

### 3. Build and prove two missing controls

**Scheduled builds.** BUILD-21–24 in `docs/build.md` are an unimplemented
proposal superseded by scheduler ticks (hgl-ai#1018). Builders currently
handle sweep and probe ticks only. Register a nightly schedule in
`[[scheduler.schedules]]`. Add a durable subscriber in the coordinator.
For each due period, pin live forge `main` once for both platforms (hub
`main` can be stale, hgl-ai#1592). Verify the imported recipe against that
commit. Record the period, commit, recipe revision and one request per
platform on the hub before dispatch. Resume the same requests on restart
or duplicate ticks. Record build IDs, start times and final results.

Extend remote jobs and `crates/build/src/selection.rs` to carry explicit
nightly, release and manual triggers. A plain remote job without PR fields maps
to `main` today. Select live steps only for nightly, release and explicit
manual runs. Ignore paths there and keep results separate from PR verdicts.

**Release enforcement.** Add a shared check in `crates/release`. In
`release_back/promote.rs`, request full Linux and macOS builds of the
prepared commit from `refs/release/<attempt>`. Require both fleet passes
alongside the hosted candidate checks before updating public `main`.
Apply the same fleet check before tag publication through `bump`. Recheck
on resume. Match trusted builder results to commit, recipe revision,
platform and complete required step list. Missing, skipped, failed or stale
evidence blocks publication. Ensure the mirror workflow runs required
hosted checks on candidate pushes. Those checks alone omit fleet coverage.

**Before switching**, test duplicate and missed ticks, restart, a missing
receipt, a changed release commit and a failed platform. Show that only two
complete matching platform passes permit release. Compare actual case lists
on both platforms before removing live PR steps. Verify full PRs, matching
paths, recipe edits, unavailable diffs and ordinary main pushes all exclude
live tests. Update the recipe, mirror workflow, design rule, agent instructions
and build guide together. Verify activation on the fleet.

### 4. Parallelize within the available capacity

* Run platforms independently. On Linux enable `builder.parallel_revisions`
  after auditing outputs and dependencies. Overlap workspace tests (167s),
  Clippy (80s), web (23s) and formatting (5s) in separate output groups.
  At unchanged speeds that saves at most 108s for these four. Reserve memory
  and divide CPU first. Keep macOS steps serial until the builder can account
  for their children safely.
* The workspace already runs up to four harnesses with up to eight threads each
  by default. Budget both together across simultaneous builds. Split slow
  binaries by measured case duration, start long groups first and keep exclusive
  resources serial. Isolate ports, stores and accounts. Keep dedicated servers
  for restart, expiry and permissions tests.
* Optimize nightly compilation. The old recipe has 11 output groups
  including web and packaging. Reuse builds within compatible feature sets.
  Check name and outcome parity before combining filters. Keep both `build_cli`
  target layouts, feature-only `install_lock` and `closed_stdout`, and the
  extra owner-question tests in `gh-gate-integration`. Keep narrow rerun commands.
  A single all-features archive changes what compiles.

No additional coverage should move in this phase. Shared builds, smaller debug
info and caching need paired trials for time, memory and diagnostic quality.
The runner checks a cold test list only for a reused artifact. Keep that check.
Build `20261212-215722-28284f` already reports a warm slot. The summaries
cannot price recompilation separately or support a ten-minute promise.

## If a nightly fails or never starts

Extend the coordinator's independent `fleet-health` tick check. Compare
expected periods from the schedule with durable platform records, even
when there is no record at all. Send the controller one priority note per
incident on failure or `not-run`, or when a start or final result is missing
24 hours after it was due. Route missing runs and builder faults through
the controller to the operator.

For test failures, triage opens or updates an issue with last good and first
bad commits, test, platform, builds and log excerpt. The controller assigns
an implementor via `pick-worker`, prioritizing P1 faults. Under decision 2,
the controller records affected PRs on the issue, applies forge `hold`
labels and withdraws pending Land asks. Check active holds before each new
ask and at the operator's final merge check. Clear them only on verified
recovery recorded on the issue.

Reproduce the failing group at that revision and narrow the intervening merges.
Revert or fix a regression promptly. Add a deterministic failing-then-passing
case where possible and keep the live reproducer. For a missing image input,
add it to the file check. For a checker bug, add a minimal input it must reject.
For a fixture race, fix synchronization. A green retry alone leaves the issue
open. Verify the fix on the affected platform and close after the full
scheduled suite passes.

Compare before and after on the same trees, cache state and load per platform.
Report median and 95th percentile wall time, queue and setup time, CPU, peak
memory, retries, missed cases and time to repair. Include daily scheduled cost.
Repeat the earlier ten pairs of concurrent full runs outside the merge gate.
Keep optimizations only if they reduce measured time without lost cases or
new failures. Revert a bad parallel or cache setting independently of the split.
