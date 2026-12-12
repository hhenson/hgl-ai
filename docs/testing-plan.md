# Faster checks before merge

Proposal for owner review on hgl-ai#1942.
Keep deterministic checks on every proposed merge on Linux and macOS. Run the
real systems together once a night on each platform and again on the exact
release commit before publication. A change to a path must never bring a live
test back into the merge gate. This replaces the path rule in hgl-ai#305.

**Start with the split.** Integration and fixture steps took **29m20s** in
the cited Linux run. The five smaller repository checks took **59s** combined.
A broken interaction can then land and go undetected until the next nightly run.

## Owner decisions

Record answers on hgl-ai#1942.

1. **How long can a live regression go unnoticed?** Recommend nightly on both
   platforms, with a missing result escalated after 24 hours. Twice daily halves
   the usual discovery window and roughly doubles scheduled work.
2. **What stops after a failure?** Recommend holding releases on incomplete or
   failing evidence and pausing affected landings for a confirmed serious
   regression. Keep unrelated work moving. A blanket freeze also blocks
   unrelated fixes.
3. **Can an incomplete role image reach main?** Recommend moving the clean
   image build with its process tests, keeping a file inclusion check at merge.
   Keeping the compile at merge buys earlier detection at the cost below.

## Where the time goes

I checked the operator's sample with `hgl-ai --json build status 20261212-180950-9bc834`
and recipe revision 333915. This cold Linux run took 2,664.8s (44m24s in the
summary). Of 65 steps, 56 passed and nine were skipped. Their durations sum
to 2,219.0s. Measure setup, capacity waits and cleanup separately to explain
the remaining 445.8s. Reported CPU
totals 17.23 hours across processes. The 3,039 passes and one skip are parsed
results. Many steps use the `lines` parser, which counts no tests.

### Ranked by measured work that could leave the gate

These are upper bounds from whole steps, including compilation. Subtract the
cost of retained checks and charge the nightly runs separately. No change has
been benchmarked yet.

| Rank | Work in that run | Change and cost | First detected later |
| --- | --- | --- | --- |
| 1 | 29m20s, 740 CPU-min | Split 46 passing steps after `test`, excluding `web` and packaging. Inventory mixed targets, extract deterministic cases and build fake services. | Real JetStream delivery and permissions, Git and forge transactions, CLI and installer behaviour, signals, process cleanup, network and OS races |
| 2 | 2m06s, 24 CPU-min | Split `role-image-context`. Check required files against the copy rules at merge. Build from the filtered copy periodically, including Linux base source checks (`role-image-sources` skipped here). | Missing embedded inputs that only a build exposes, image tooling and base source failures |
| 3 | 59s, 31 CPU-min | Compile the checker once. Keep deployment, structure, test-time and timer scans. Move their subprocess self-tests and `test-workspace` fixtures. Keep the newer `test-sleeps` scan too. | Broken checker CLI, Git fixtures and warm runner behaviour |

Cross-check using four more passing cold pairs from December 12. Sum the same
rank 1 steps, also excluding the later `release-profile-override-integration`.
It only compares compile flags and stays at merge. Each pair shares a tree.

| Linux / macOS build IDs (prefix `20261212-`) | Linux | macOS |
| --- | ---: | ---: |
| `184243-10453a` / `184243-fd02c7` | 26m50s | 38m50s |
| `201340-3f377e` / `201340-5ed86b` | 25m10s | 30m49s |
| `204822-6e1cdc` / `202138-a459cb` | 26m45s | 29m08s |
| `220916-579a23` / `224452-8b3dc4` | 26m09s | 32m38s |

I replayed each first-parent diff since November 28 (UTC+4), including both
sides of renames, against the Linux PR recipe at `5d4807435`. The median was
39 of 64 steps across 667 commits. Of these, 175 selected at least 60 steps
and 118 touched the recipe, which selects 63 alone.
At `02a6a1b2` the median is 41 of 66 across 690 commits. Recipe edits select 65.
These are simulated selections. Keep broad checks for recipe changes.

## Order of work

### 1. Account for every test before changing triggers

Collect expected and executed names by package, target, feature set, platform,
profile and fixture layout. Include doctests, explicitly run ignored tests and
web tests. Compare the union of both new tiers with the old full selection.
Require a destination for every case and a reason for each manual exclusion.
Fail on an empty filter, missing tool, unexpected skip or missing result.

Keep formatting, all-target/all-feature Clippy, repository scans, deterministic
web tests and distribution comparison, default workspace tests and doctests
at merge. Separate a tool doing its job (Git reading the base, Cargo building
a harness) from a test launching a program. Audit helpers, shell fragments,
loopback sockets and optional live tests even when no server is installed.
Move Linux out-of-memory probes and process fixtures hidden inside the unit
step too. Put real fixtures behind `integration-tests` and require their
tools there. Run the gate suite with process launches and network access
denied to test code. Prove that a hidden helper that tries either fails.
Keep both platform verdicts on the exact proposed tree and recipe for each
stack member. A tip pass or identical patch can hide a broken intermediate tree.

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

### 3. Prove the schedule, then switch

Use builder schedules and receipts (`docs/build.md`, BUILD-21–24) with
controller notification. Record the pinned main commit,
recipe, platform and build ID per run. A scheduled job without PR fields maps
to `main` in `crates/build/src/selection.rs`. Include `main`, `nightly`,
`workflow-dispatch` and `release` on periodic steps. A nightly-only filter
would skip the scheduled job. Disable per-push live runs. If another job needs
the same `main` trigger on every push, give scheduled jobs a distinct trigger
before switching. Require complete results on the release commit itself.

Exercise a scheduled run and a missed or failed run before cutover. Check a
full PR, a matching path, a recipe edit and an unavailable diff all exclude
live tests. Confirm that both scheduled runs ignore paths and cannot supply
a merge verdict. Update the recipe, mirror workflow, design test rule,
agent instructions and build guide together.
Verify the imported revision. Keep on-demand reproduction outside the gate.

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
* Then optimize nightly compilation. The old recipe has 11 output groups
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

## If a nightly fails

The controller checks the final receipt for each expected platform, even if the
timer queued successfully. Open or update one issue per failure with the last
green and first red commits, test, environment, build IDs and relevant log
excerpt. Assign the component owner, or the builder owner for missing runs.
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
