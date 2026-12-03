# Builds

Status: proposed. §1, §2, §2a and BUILD-15 are implemented (`crates/build`, `crates/gh`);
§3, the merge queue, is not: today the controller lands with `hgl-ai gh land`
(`docs/protocol.md` §8). The
current rules are in `docs/protocol.md`, `docs/roles.md` and `docs/design.md`.

Building and testing is deterministic work: a tool runs it, an agent only writes and
repairs the instructions and reads the summary.

## Rust test stacks

Cargo sets `RUST_MIN_STACK` to 2 MiB in `.cargo/config.toml`. Scripted and live
test threads get the same stack under `cargo test`, the workspace runner, the
build recipe and CI. The merge train conflict test also sets its thread size
explicitly so it keeps the 2 MiB regression check from #423 even if the harness
stack changes.

Every workspace crate inherits `clippy::large_futures = "deny"`. Clippy checks
awaited futures against the 32 KiB threshold in `clippy.toml`. Box a large
future at its await or move its bulky state onto the heap.

## 1. Recipes

- **BUILD-1 — A recipe per repository.** A recipe names the steps that build and test a
  repository on each platform. It lives on the hub (`HGL_BUILD/recipe.<repo>`, versioned)
  so every host runs the same one; `hgl-ai build recipe show|edit|import|export` manage it.
- **BUILD-2 — Steps.** Each step has a name, a command, its working directory, environment,
  the platforms it runs on, a memory cap and a time limit (`hgl-ai cap`), what it needs
  first (an SDK, a toolchain, an earlier step), and a **parser** for its output:

  | Parser | Reads |
  | --- | --- |
  | `cargo` | `--message-format=json` diagnostics and `cargo test` results |
  | `gcc`, `clang`, `msvc` | compiler and linker errors and warnings |
  | `ctest`, `catch2`, `junit` | test cases, failures and their assertions |
  | `hgl-test` | `hgl test` rejection and executable case results |
  | `lines` | lines matching configured patterns, as a fallback |

```toml
repo = "hgl-compiler"
env = { CARGO_TERM_COLOR = "never" }     # every step

[[step]]
name = "test"
run = "cargo test --workspace --locked --message-format=json"
platforms = ["linux", "macos", "windows"] # default: all
cwd = "."                                 # in the checkout
memcap_gb = 64                            # default 32; no cap on a Windows remote
address_limit = false                     # sanitizers: no per-process address limit
time = "40m"                              # default 60m
parser = "cargo"                          # default lines
needs = ["sdk:hgraph", "tool:cmake", "step:build"]
artifacts = ["$HGL_AI_BUILD_DIR/report.xml"]
```

- A step's `run` may be a table per platform: `run.default = "..."`, `run.windows = "..."`.
- A step may set `paths = ["crates/bridge/**", "Cargo.lock"]`. Any match selects it.
  Patterns are relative to the repository root. Git matches case by default.
  `GIT_ICASE_PATHSPECS=1` allows case-insensitive matches. `*` and `?` match within one
  path component, and a `**` component matches across directories. Deleted paths and
  both sides of moves count. A selected step also selects its prerequisites in the plan.
- BUILD-15 compares the exact base commit to the prepared pull request merge.
  For a local or CI pull request build, check out that merge with its base available
  and pass `hgl-ai build run --pr-base SHA`. An absent or unusable comparison, including
  a dirty local checkout, runs all applicable steps. Other builds run fully, including
  GitHub `v*` tags, `workflow_dispatch`, and nightly (`schedule`), even when given
  `--pr-base`.
- The summary records why a path-filtered step was selected or omitted. For example,
  the summary can show `integration skipped - (no changed paths matched)` and its
  passing gate verdict can include `skipped: integration`. A missing tool or SDK for a
  selected step reports `not-run` with the prerequisite and blocks the gate.
- `needs`: `sdk:NAME` is met by `[builder.sdk] NAME = PREFIX` on the builder's host (steps
  see `HGL_SDK_NAME`); `tool:NAME` by a command on `PATH`; `step:NAME` by that earlier step
  passing. A missing SDK or tool is *not run*, not a failure.
- Steps see `HGL_AI_BUILD_ID`, `HGL_AI_SRC`, `HGL_AI_BUILD_DIR` (CMake trees go there),
  `CARGO_TARGET_DIR` and `TMPDIR`. The runner sets both `CARGO_TARGET_DIR` and
  `CARGO_BUILD_BUILD_DIR` per checkout path and Git tree. Dirty and unidentified
  local checkouts start cold. Local Cargo outputs live under `--build-dir`
  (by default the task build directory). Values in `env` expand `$VAR` from these variables.
- The hgl-ai workspace test step logs libtest case names. When Cargo reuses a test
  executable it compares one reused harness's test list with a cold build, and fails
  on a difference.
- `artifacts` are copied to `<log dir>/artifacts/<step>/`; `junit` and `catch2` read the
  `.xml` ones (else the log). `lines` takes `patterns = { error = [...], warning = [...] }`
  with named groups `file`, `line`, `col`, `code`, `message`.
- Stored as written (comments kept) in `HGL_BUILD/recipe.<repo>`, history 64:
  `recipe show [--rev N]`, `recipe history`. `recipes/` in this repository holds the
  first ones. A repository's recipe is a file in its own `recipes/` directory (the drafts
  for others start in this repository's), changed by pull request. The dedicated
  lander imports changed `recipes/<repo>.toml` from the merge commit when its
  content is still on main. The landed note gives the active revision. Admins
  can import explicitly with `hgl-ai build recipe import FILE`. Seats and builders
  read recipes and keep `run.*`.

- **BUILD-3 — Who writes them.** The build agent (`docs/roles.md` ROLE-8, proposed)
  proposes recipe changes as pull requests, provisions toolchains and SDKs on hosts, and
  diagnoses failures of the build itself. It never changes the code under build. Until it
  exists, a build that is *not run* goes to the controller.

## 2. Running a build

- **BUILD-4 — One command.** `hgl-ai build run REPO [--steps …] [--platform P]` runs the
  recipe in the current task's worktree, each step under its cap, the full log kept in the
  task directory. It prints a **summary** and writes it as JSON:
  - per step: status, wall time, CPU time, peak memory, cache hit or miss;
  - the first errors, deduplicated, each with file, line, code and message (at most 20);
  - failing tests with their assertion or panic message (at most 20), and counts of passed,
    failed and skipped;
  - warnings counted by kind;
  - the byte ranges of each error, for reading more.

  An agent reads the summary, not the log. The summary is bounded (at most 4 KiB of text;
  `summary.json` keeps 200 errors and failures). Steps run in recipe order; the first that
  does not pass skips the rest unless `--keep-going`. Logs go to
  `$HGL_AI_TASK_DIR/build-logs/<id>/<step>.log` (stdout and stderr together), with
  `status.json` and `summary.json`; `hgl-ai build log ID STEP --bytes A-B` prints a range.
  On the build host it also finds retained logs in other task directories under the
  configured work root. Use `--log-dir` for logs saved elsewhere.
  The JSON summary and build receipt include `tree`, the 40-hex root tree ID of
  `checkout_sha` after any merge and before the steps run. For dirty local builds,
  it identifies the committed tree. Older summaries and runs without a checkout
  may omit it.
  Shared summaries omit host-local log paths; local status files retain them.
  Exit status 0 pass, 1 fail, 3 not run. Build ids are `YYYYMMDD-HHMMSS-xxxxxx` (UTC).
  To review a proposed step before changing the gate, an admin inspects its commands
  and runs `hgl-ai build recipe import --review FILE`. This returns a revision in
  `review-recipe.<repo>`. From the review checkout, run
  `hgl-ai build run REPO --recipe-rev REV --steps STEP`. Add `--platform P --head SHA
  --base BASE_SHA` to have a builder prepare the merge. Explicit revision selection
  runs the named steps even if their path filters would skip them. The summary records
  the checkout SHA, imported revision and step results. Use `build recipe show REPO
  --rev REV` to inspect the import. An absent step reports `not-run`.
  Gate jobs always read the current `recipe.<repo>` and refuse pinned revisions.

- **BUILD-5 — Detached.** `--detach` returns a build id at once; `hgl-ai build status ID`
  and `hgl-ai build wait ID` report progress and the summary. A long build costs an agent no
  tokens while it runs. Inside an agent turn a local `--detach` is refused (the bridge
  ends the turn's processes with it): `--platform P --detach` hands it to a builder.
- **BUILD-6 — Elsewhere.** `--platform macos` (or `windows`) sends the build to a host of
  that platform through the bus (a `build` job); the builder service there runs it and
  returns the summary as a `receipt`. The agent's own host need not have that platform.
  - Builders advertise in `HGL_HOSTS/builder.<label>` (platform, reachable, active,
    draining or retired, busy of slots, free disk, tool versions). The sender picks a ready
    one (`--builder LABEL` to choose); an unreachable one holds the job until it is back.
  - The job is a `build` note to `builder-<label>` at the exact head (optionally `--base`
    to merge onto). The builder checks it out under `<work_root>/builder/jobs/` from its
    clone in `clones/<repo>` (submodules too), runs the recipe, and removes the checkout
    (cleanup is part of done). One build at a time unless `[builder] concurrency = N`.
    One process serves a builder: it holds a `flock` on this host and the lease
    `HGL_LOCKS/builder.<label>` (holder `<host> pid <pid> (builder) id <host-id>`, taken
    over as PROTO-6 says) before it cleans, connects or takes a job; a second `builder
    run` refuses to start. A lease lost, or not confirmed for half the bucket's
    `max_age`, or any lane that cannot serve, ends the whole service with an error, and
    the service manager restarts it. Checkouts and removals on one shared clone take
    turns.
  - The receipt (the summary JSON) goes to `r-<id>`, which the sender reads from the
    stream, and to `--notify SEAT`. Step logs and artifacts stay on the builder;
    `build log` requests up to 64 KiB of a summary-named file over the hub. The builder
    must be running and retain the run.
  - `hgl-ai builder drain|retire|resume LABEL` sets `HGL_STATE/builder.<label>`;
    `mode = drain` drains every builder. A shutdown cancels running builds and returns
    their jobs to the inbox. On restart a builder marks its abandoned running jobs
    `not-run` before accepting deliveries. `hgl-ai build cancel ID` cancels a queued
    build atomically. A builder reports the cancellation when it receives that job.
  - Cargo 1.91+ reuses intermediates in `cargo-cache/<platform>/` under the executor's
    work directory. A cache slot belongs to one repository and one job at a time.
    It uses a stable checkout path under `jobs/`, with a fresh checkout and fresh final
    outputs for every job. Its intermediates are partitioned by checkout path and prepared
    Git tree, including the base merge. Only passing jobs that finish cleanup leave reusable slots.
    Set `cargo_cache_gib` in `[builder]` or `[[builder.remote]]` (default 32, zero to
    disable). The builder evicts the least recently used idle slots to that limit.
    Active jobs can temporarily exceed it.
- **BUILD-7 — Metrics.** Every run's summary is kept on the hub (`HGL_BUILD/run.<id>`, with
  a retention limit) so the console can chart build time, failure rate and peak memory per
  repository, step and platform. The hub keeps the first 20 errors and failures of each
  run, rewritten as steps finish, and the newest 1000 runs; `hgl-ai build list [--repo R]
  [--failed]`.

- **BUILD-15 — Gate builds.** Where `[github.gate.<repo>] verdicts` names local build
  verdicts, `gh land`, `gh merge-if-clean` and `gh train` ask for each one that has no `pass` or
  `fail` for the pull request's head on the current `main` under the current recipe: a
  `build` job with `verdict = "<name>"`, `issue` the pull request and `base` the `main`
  commit the gate read, to a ready builder of the platform the name stands for (`linux`,
  `macos` or `mac`, `windows`). The gate waits while it builds, is blocked by a `fail` or
  a `not-run`, and asks again when `main` moves or the recipe changes. Dry runs only
  read. hgl-ai runs Linux CI on pull requests and `main`; its default gate requires a
  macOS fleet verdict unless every changed path matches `verdicts_skip_paths`.
  An exempt car still needs its review and hosted checks. Following cars build on
  their proposed main. Release tags (`YEAR.MONTH.COUNT`) also run macOS lint and tests (HPH,
  2026-11-29, "only run a full set of platform builds when we do a release, and then
  run just linux builds for normal checkins. We can enforce full platform builds on
  our side", hgl-ai#342). Manual CI runs also include macOS. The recipe runs on
  Linux and macOS.
  - The builder refuses a verdict for another platform, a job without a pull request, a
    `base` that is not a commit, one limited to some steps, or one pinned to a recipe
    revision. It merges the head onto `base`, runs the current recipe with its path
    filters, and records the commit it merged onto (`base_sha` in the summary). A job
    with a final verdict for the exact pair and recipe skips checkout and all steps.
  - It writes `HGL_VERDICTS/verdict.<repo>.<pr>.<name>.<pair>` and, until cutover, the same key in
    `HGL_STATE` (`docs/protocol.md` §8): the key of exactly what it judges, the head, the `main` commit and the recipe revision.
    It writes `running` once checked out, bounded by `until` (its steps' time limits and
    15 minutes). Then it writes `pass`, `fail` (the failing step) or `not-run` (why), with
    the build id, its label and `r<rev>@<delivery>` before the final `run.<id>`.
    The delivery is the build request’s JetStream sequence. After a handoff, the gate and
    builder check it before accepting a verdict or skipping a build. On `pass` and `fail`, `tree=<40 hex>` follows the recipe and
    delivery when the builder recorded the prepared checkout’s root tree. The gate and
    `build gate` prefer a final verdict in the new bucket, then a final legacy verdict.
    Otherwise they use the newest matching non-final copy by the hub's write time.
    Provision the new bucket and updated hub permissions before deploying these readers
    and builders.
  - In a key, `pass` and `fail` are final. A later build of the same pair replaces only
    `running` or `not-run` (compare-and-set on the key's revision). A build of anything
    else, a bogus head or a skewed clock writes another key, so nothing displaces a
    verdict the gate reads. Build ids order nothing; they only need to be unique.
  - A recipe update needs new verdicts: the gate reads the current revision's key, so a
    pass under an older recipe no longer counts.
  - The same tree keeps its verdict (hgl-ai#600). With the exact key empty, the gate,
    `build gate` and PC-2 merge the head onto the base they act on (`git merge-tree`
    on the exact commits). They take this pull request's `pass` for that verdict name
    under the current recipe whose `tree=` matches, before asking a build. The value
    must sit in its own key; a `fail` of that tree refuses reuse. A car built on its
    proposed main so survives the landings ahead of it; a changed tree builds again.
  - Gate clients share a dispatch intent in `HGL_STATE/gate.build.<digest>` for the
    repository, head, main, current recipe revision and platform. Concurrent requests
    attach to one build ID. Recovery resumes an interrupted dispatch with that ID.
    Under the landing lock, the train fills free builder slots with approved followers,
    stopping at a conflict. Each job uses main plus all preceding cars. For a clean
    merge that exists only in the projection, the job carries its ordered source commits
    in `train_base`. A builder advertising `projected_bases` recreates those merges
    and verifies the requested base SHA before checkout. The console shows queued
    and running follower jobs as **building ahead**.
    Landing and train dry runs report the missing builds without taking that lock.
  - The gate replaces abandoned builds, including a running job whose builder has
    missed two minutes of heartbeats. A macOS builder using the builder-step profile
    checks its Cargo cache offline before running a gate checkout with a root
    `Cargo.lock`. A cache miss or a network-denied dependency fetch yields `not-run`.
    The gate retries on another builder. A code failure remains final for its pair.
  - Verdict keys go on facts, never on a note's word (notes are not authenticated,
    hgl-ai#16). On a `landed` or `closed` note, a builder asks GitHub for the pull
    request's state. Once GitHub confirms a merge or closure, the builder purges the PR's
    verdicts and durable train requests. Its hourly sweep also finds PRs with only a
    request slot, including candidates closed before admission. Verdict keys and shared dispatch intents expire
    after 15 days, measured from the hub's write time. While GitHub is on hold or
    unreachable, request slots stay queued for a later sweep.
  - `hgl-ai build gate REPO PR [--wait] [--timeout DUR]` does the same by hand. It prints
    each verdict for the head on the present `main` and asks for the missing or lost ones.
    `--wait` asks again each 30 s round, up to `--timeout` (default 2h). Exit 0 all pass,
    1 one failed or did not run, 3 still building or missing.
    After fixing a builder fault that produced `not-run`, start a fresh
    `hgl-ai build gate REPO PR --wait`. Verify exit 0 and a `pass` for each required
    platform with the PR head, current `main` SHA and current `r<rev>` in its verdict.
    For a follower with a different proposed base, let the cars ahead land first. Run
    the command when the PR is evaluated against current `main`, then rerun the train.
  - Only a `builder` hub user writes verdicts; seat, coordinator and console users are
    refused. `builder run` connects with `[builder] credential` and asks the hub whether
    its user may write verdicts (a probe write), so a bare NKey seed works. A builder
    whose user may not reports gate builds not run. `client install --token-file`
    refuses a builder credential, as it does the console's: it would let every seat of
    the host write verdicts.
  - Limitation: the hub knows a user, not a process. While a builder's OS user is also
    the agents' (they share a host account today), an agent can read the builder's
    credential and write a verdict. Keep that file readable only by an OS user no agent
    runs as. Separate OS accounts, and verdicts signed by the builder's key, are
    hgl-ai#16. On a hub with one shared token, any client can write a verdict.

## 2a. Proxy builders

- **BUILD-12 — A remote over ssh.** A host without hgl-ai (Windows) is built by a proxy
  builder on a Linux or macOS host, configured there only:

  ```toml
  [[builder.remote]]
  platform = "windows"
  ssh = "winbox"              # an alias from the user's ssh configuration
  work_dir = "C:/hgl-ai/work"
  shell = "powershell"        # or sh
  label = "win1"              # default <host>-<platform>
  ```

  It is a builder like any other (`builder-win1`, its own record with `proxy`). The proxy
  owns one OpenSSH master connection per remote (control socket in
  `<data_dir>/builder/ssh/`, mode 0700), checks it on its heartbeat and reconnects with
  backoff. A job in flight when it drops is *remote unreachable*, not a failure, and is
  retried once on reconnect; jobs wait while it is down.
- **BUILD-13 — How it runs.** Git checks out the head under `<work_dir>/jobs/` on the
  remote; each step runs as `powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass
  -EncodedCommand <step>` (no machine-wide policy change), its output streamed back into
  the proxy's log and parsed there. The proxy enforces the time limit: on expiry or cancel
  it kills the remote tree (`taskkill /T /F`), then the session. No memory cap on Windows.
  The job directory is always removed; a shutdown kills the running tree, removes job
  directories and closes the connection.
- **BUILD-14 — Debugging.** `hgl-ai build shell --platform P [REPO] [--head SHA]` opens an
  interactive shell in a fresh checkout on this host's builder of P (over ssh for a
  remote), removed when the shell ends. It checks out under `shells/`, which a builder's
  startup cleanup of `jobs/` leaves alone, and takes turns with the builder on the
  shared clone (a host lock, beside the remote's control socket for a proxy).

## 3. The merge queue

- **BUILD-8 — Queue.** An approved pull request (`approved` at its exact head) joins the
  repository's merge queue (`HGL_STATE/queue.<repo>`), in approval order.
- **BUILD-9 — Sessions.** The merge-queue service takes the next batch of queued pull
  requests that merge cleanly together (or one, for a change marked to land alone), merges
  them onto the current `main` in an integration branch, and sends that one head to the
  builder of every platform the recipe names (Linux, macOS, Windows). When all platforms
  pass, it lands each pull request in order (`gh` merge at its approved head, `landed.log`,
  `main`, pins, `landed` notes) and takes the next batch. Platform results are recorded as
  the gate verdicts `hgl-ai gh land` reads.
- **BUILD-10 — Failure.** When a batch fails, the service bisects it (each half on the
  failing platform) to the pull request that breaks it, sends that author a `sendback` with
  the summary's errors, and goes on with the rest. A failure that no pull request explains
  (a toolchain, a flaky test, a full disk) goes to the build agent and holds the queue.
- **BUILD-11 — Releases.** A release is a merge-queue session for a version change: the same
  three-platform build, then the release workflow and the owner's tag (release tags stay
  with the owner).

## 3a. Scheduled builds (hgl-ai#766)

Status: proposed, not implemented. Rules BUILD-21 to BUILD-25. A builder timer has two
prerequisites, and hgl-ai#766 tracks both: the storage and executor fence (§2b,
BUILD-16 to BUILD-20, hgl-ai#770) and this section. Both need the timer service
(`docs/design.md` §10).

**Shape.** A scheduled build is a timer `call` to the builder service. The service
then queues an ordinary `build` job in its own inbox. The timer delivers no job. So
the fire is verified, expired and ordered by the timer's registrant path (TIMER-10),
which the train runner uses too, and the job reaches the inbox loop as any job does.
An earlier revision of §10 had the timer publish the job; review listed what that
would need (the comment on hgl-ai#766). Each point, and where it went:

| Point | Here |
| --- | --- |
| Who resolves and pins the commit of `main` per fire; what when absent | the builder, from `HGL_STATE/main`, pinned by the schedule record; absent is a recorded failure and no job (BUILD-22) |
| A job id in the builder's format, from the fire; fields a timer job may not set | BUILD-23; no field comes from the fire (BUILD-21) |
| Proof that the inbox is the registering builder's own, local and proxy | the service queues only for a lane it serves under its epoch (BUILD-22) |
| The inbox loop verifying the timer's signature, dropping an expired job, taking the newest fire; the inbox filter cutover | no signature and no filter change in the inbox loop; the expiry is in the schedule record (BUILD-23, BUILD-24) |

- **BUILD-21 — A schedule is the builder's configuration.**

  ```toml
  [[builder.schedule]]
  name = "nightly-hgl-ai"     # the timer's <name> (docs/design.md §10.3)
  repo = "hgl-ai"
  label = "mac1"              # a lane of this host; default its local lane
  cron = "0 2 * * *"          # any schedule form of TIMER-5
  expire = "20h"              # at most the schedule's shortest period
  notify = "controller"       # optional: one seat told of the result
  ```

  - At start the service registers each as a `call` timer of its own hub user, action
    `build <name>`, and lists those actions in `act.<user>`. A timer of its user whose
    action is no longer configured is cancelled. The owner and the controller may
    register one `--for` the builder's user; the generator refuses an action not
    listed (TIMER-16).
  - The fire's `data` is the name and nothing else. Every job field comes from the
    configuration on the builder's host: `repo`, the lane, `notify`. Never set:
    `verdict`, `issue`, `base`, `train_base`, `recipe_rev`, `steps`. `reply_to` is the
    build's own `r-<id>`, as `BuildJob::check` requires; nobody waits on it. `requester` is the fire's id,
    `timer.<user>.<name>.g<gen>.<seq>`.
  - `max_run` is 5 min: the action is the queueing, not the build.
- **BUILD-22 — The action and the schedule record.** The decision for a fire is one
  durable record, `sched.<id>` in `HGL_VERDICTS`. Only the `builder` role writes that
  bucket (BUILD-16), retention of runs does not touch it, and nothing else rewrites
  it. `run.<id>` shows the job as for any build and decides nothing here.

  On an admitted claim (TIMER-10), inside `start_within`:
  1. Derive the id (BUILD-23) and read `sched.<id>`.
     - Present for this fire: go to 5. Nothing is read from the configuration or from
       `main` again.
     - Present for another fire, or absent with a `run.<id>` present: `done`,
       `failed: build id in use`. Nothing is written.
  2. The schedule's lane must be one this process serves, with its lease and epochs
     (BUILD-16). Otherwise `done`, `failed: lane not served`.
  3. Read `HGL_STATE/main` and take the repository's line, a 40-hex commit. The
     outcome is `queued <id> <head>`; with no line, a malformed one or a failed read
     it is `failed: no main commit for <repo>`. No branch name is used.
  4. Create `sched.<id>` by a BUILD-17 write that requires the key absent. It holds:
     the fire's id; the **outcome**; the **owning label** and its inbox, for every
     outcome; for `queued`, the **whole `BuildJob`**; `notify`; `expires`;
     `keep_until`; and its progress, at first empty. This write is the decision. It
     pins commit, repository, lane, `notify` and expiry.
  5. Complete the record if this process owns its label (below), then `done` with the
     stored outcome.

  - **One fire, one outcome.** `done` always carries the outcome stored in step 4.
    `queued` stays `queued` when the build later fails, expires or is trimmed: the
    timer's outcome is the queueing, as a note's is its publication (TIMER-21), and
    the build's result is the run and the receipt. A change of configuration or of
    `main` between two admissions changes later fires only. Two outcomes write
    nothing and are not pinned: `lane not served` and `build id in use` can differ
    on a retry, until the generator has recorded a `done`.
  - **Completion** is the work of the process that owns the stored label: the action
    in step 5, the lane holding the job's delivery, and the reconciler at lane start
    and each minute, which reads every schedule record of its label. It needs no
    second admission. Progress is kept in the record, each step by a BUILD-17 write
    made **before** the work it names, so what was done or begun is never inferred
    from `run.<id>`, which may be trimmed:

    | Field | Set | Then |
    | --- | --- | --- |
    | `published_at` | after the job was published and its queued run refreshed | no further publish. It is bookkeeping only: what is outstanding is read from the stream (BUILD-24) |
    | `started` | by the lane holding the delivery, before its `running` write (BUILD-24) | the record is that delivery's alone: the reconciler leaves it |
    | `ending: <cause>` | before a schedule is ended without a build | the final run, the notice, `ended`, in that order, resumed from here whatever the run shows |
    | `ended` | last | nothing more is written, published or sent, whatever the run shows or lacks |

    - **To end without a build**: outcome `failed`; or `queued`, not `started`, with
      `now >= expires`; or a foreign run under the id (BUILD-23). This comes
      **before** any publication, so a record first read at or after its expiry
      publishes no job, with or without a queued run. Set `ending`; write `run.<id>`
      final `not-run` (BUILD-24 gives its reason) unless it is final or foreign; send
      the notice (below); set `ended`. A record with `ending` and no `ended` is
      resumed at each scan: the run again if it is absent, the notice again, `ended`.
    - **To publish**: outcome `queued`, no `published_at`, no `ending`, not expired.
      Create `run.<id>` queued, marked scheduled (BUILD-24), if it is absent; publish
      the stored job to the stored inbox with `Nats-Msg-Id: build.<id>`, by the fenced
      publish below; refresh the queued run; set `published_at`. The refresh is a
      BUILD-17 write
      made only when, in its snapshot, the run is still this schedule's own queued
      run: it never follows a `running` or final run, and a process that lost the
      label cannot make it.
    - **`ending` outranks `started`.** A record with `ending` and no `ended` is
      finished by whoever reads it first, the reconciler or the delivery: the final
      run if it is absent, the notice, `ended`. What is due for it is the notice,
      which either can send under its one id, so a delivery acknowledged after the
      reconciler finished it has lost nothing.
    - **A `started` record with no `ending` belongs to its delivery.** The reconciler
      does not expire it, end it or send for it. Only the flow that holds the delivery
      sets `ended`, and always before its confirmed acknowledgement, so a delivery
      that is owed a receipt is never acknowledged silently because a scan got there
      first. The delivery is
      unacknowledged until then, so it comes back after any stop, and the lane
      decides by what it finds (BUILD-24). A build that ran is so never turned into
      an expiry, also after its run was trimmed.
    - The record is deleted when it is `ended` and `now >= keep_until`, or when it is
      older than the notes' `max_age`, after which no delivery of it can arrive.
      `keep_until` is the later of `expires` and the first admission plus `max_run`
      and one hour, so the decision outlives every admission of its fire.

    So a stop anywhere after step 4 ends in a published job or in a notice within a
    minute of the label being served, by this process or its successor. A label
    nobody serves keeps its record until one does.
  - **The notice.** A schedule that ends without a build has no commit and no
    delivery, so it cannot be a `receipt` (`publish_receipt` and `Note::validate`
    require a commit) and is not one of #770's owed receipts. It is a `note` from the
    label's inbox to `notify`, with the repository and no head: `[builder] Scheduled
    build not run: <name> <id>: <reason>`. Its `Nats-Msg-Id` is `sched.<id>.end`. With
    no `notify` nothing is sent; the outcome is in the timer's state and the run.
    Nobody waits on `r-<id>` for a scheduled build, so nothing is sent there. A stop
    between the send and `ended` repeats the send within a minute, and the stream
    drops it; only a label unserved for longer than the duplicate window (24 h) can
    repeat a notice once.
  - **What authorizes a job in the inbox** is the schedule record: the note is the
    stored job, byte for byte, to the stored inbox, and the lane checks it at
    consumption (BUILD-24).
  - **The publish is fenced in the notes stream.** The run and verdict epochs do not
    reach a publish, so it has a fence of its own, on the inbox subject:
    1. Read the last sequence `N` on the label's inbox subject. If the subject is
       empty, send a `note` to the inbox and read again: **a publish never asserts
       zero.**
    2. Confirm this process owns the label (its epoch, BUILD-16) and that
       `sched.retired.<label>` is absent.
    3. Publish with `Nats-Expected-Last-Subject-Sequence: N`.

    A process taking the label, after its epochs and before it serves, sends a `note`
    to the label's own inbox. So does `schedules retire`, after writing
    `sched.retired.<label>`. Every lane acknowledges a `note` in its inbox and does
    nothing with it, the lane at `main` today included. A publisher that read `N`
    before that note is refused by the store (10071); one that reads it after finds
    the epoch or the retired key in step 2. So a former holder paused before its
    publish, and resuming at any later time, publishes nothing: no duplicate window
    is relied on. Any other message to the inbox also refuses the publish, once; it
    reads again.
    - **The condition cannot come true twice.** The stream gives each sequence once,
      so "the last message on this subject is `N`", for a nonzero `N`, holds from that
      message until the next one and never again: not after later messages, and not
      after every message on the subject has aged out, when the last sequence reads
      zero. Zero is the one value that recurs, each time the subject empties, the
      fence note with it. That is why it is never asserted. The priming note is
      unfenced and harmless: a lane acknowledges it and does nothing.
    - This holds within one notes stream. A hub store made again restarts its
      sequences; as for the landing fence (`docs/protocol.md` §8), schedules are
      retired before a store is replaced.
  - The action is safe to repeat. A repeated publish is dropped by the stream inside
    its duplicate window; `published_at` stops the reconciler repeating it later; and
    the inbox loop holds one request per id and builds a final run no more.
  - A process that lost the lane cannot decide: step 4 is refused (BUILD-17).
  - Limit: a seat's hub user can write `HGL_STATE/main`, so it can choose the commit.
    It can already ask any builder to build any commit. A scheduled build writes no
    verdict.
- **BUILD-23 — Job id and expiry.**
  - **A scheduled id is in a space of its own.** It has the build id's form
    (`check_build_id`): the fire's `due` date, then its hour **plus 30**, minute and
    second, then the first 6 hex digits of the SHA-256 of the fire's id
    (`20261203-320000-1a2b3c` for 02:00:00). `new_build_id` is a clock time, whose
    hour is below 24. Ids order nothing (BUILD-15). Two fires meeting in one id is
    step 1's refusal or step 4's refused create.
  - **Ordinary entry points refuse the scheduled space.** Every place that takes or
    makes an id for an ordinary build checks it with one function that refuses an
    hour of 24 or more: the foreground `build run --id`, the detached restart, the
    sender (`request::send`), the gate's dispatch, `build cancel` and the lane for a
    job with no schedule record.
  - **When both exist all the same** (an older command line, a seat's direct write):
    a run belongs to whoever created it. A schedule never writes a run that is not
    its own (its fire as `requester` and the marker). Step 4 refuses when it reads a
    foreign `run.<id>`, and completion that finds one ends the schedule without a
    build, `build id in use`, leaving that run as it is. The two stores cannot be
    written in one step, so this is arbitration after the fact, not a reservation.
  - **The limit with an older writer.** `run.<id>` is seat-writable and an older
    command line writes it without a condition. No older code *makes* a
    scheduled-space id; one arrives only when a person types it as `--id`. If one
    does, in either order:
    - the older write first: the schedule ends `build id in use`, as above;
    - the schedule's marked run first, then the older write over it: the foreground
      build owns the key from then on. What the schedule does depends on how far it
      had come, and no step is ever started over a foreign run:

      | The overwrite lands | Outcome | Told |
      | --- | --- | --- |
      | before `started` | ended without a build, `build id in use`, at the next scan or at its delivery | `notify`, by the notice |
      | after `started`, before the `running` write was accepted | the `running` write finds a foreign run and is not made; no step starts; ended without a build, `build id in use`. A redelivery on any root, a fresh one included, finds `started` and a foreign run and does the same | `notify`, by the notice |
      | after the `running` write, the build under way in a live lane | the build finishes; its BUILD-17 writes do not replace the foreign run | the job's recipients, by its receipts (the owed record) |
      | after the `running` write, the build cut off, then redelivered | not built again; ended, `build id in use`; the foreign run is not rewritten as abandoned | `notify`, by the notice |

    Neither order builds a commit nobody asked for or leaves a job without an end.
    There is no gate for this: it needs a hand-typed id from a 30-hour clock.
  - `expires` is a field of the schedule record: `due` plus `expire`, a compact UTC
    time. `BuildJob` and its version do not change.
  - A job is expired when `now >= expires`.
  - Registration refuses an `expire` longer than the schedule's shortest period;
    equal is allowed. So at the instant a later scheduled fire is due, every earlier
    job of that schedule is expired: after an outage at most the newest scheduled job
    builds. A manual `fire` can add one more build; whoever fired it asked for it.
- **BUILD-24 — The inbox loop.**
  - **Every `build` delivery is checked against `sched.<id>`**, before the local
    `claim` and before any write of the run.
    - A record is present: the delivered job must be the stored job, field for
      field, `requester` included, this lane the stored label, and the record not
      `ended`. Otherwise the delivery is acknowledged, nothing runs and the run is
      not touched. Which path is taken depends on the record, never on what the
      delivery says of itself.
    - No record, and the id is in the scheduled space or the `requester` has a timer
      fire's form: acknowledged, not run. **No run is written or ended**: a missing
      record authorizes nothing.
    - No record otherwise: an ordinary job, as today.
  - **Expiry is decided at the queued-to-running write.** The lane reads its clock
    after every wait (a free slot, a wake, a reachable remote) and immediately before
    the write of `running`. With `now >= expires` it ends the schedule without a
    build (BUILD-22: `ending`, the final run, the notice, `ended`) and acknowledges.
    Otherwise it sets `started` in the record, then writes `running`. A job that
    became `running` in time builds to its end.
  - **A delivery that finds its record `started`** (a redelivery after a stop) is
    decided by the run and the owed record, in this order. Each ends with `ended`,
    then the confirmed acknowledgement.

    | Found | The build | Done | Due |
    | --- | --- | --- | --- |
    | `ending` set | being ended without a build; a stop fell inside it | the final run if absent, the notice, `ended` | the notice, once under its id |
    | an owed record for this sequence | ended and committed | BUILD-17 completes it | its receipts, already sent or sent now |
    | a run that is not this schedule's (BUILD-23) | overtaken by a foreign writer | ended without a build, `build id in use`; the run is left | the notice |
    | the run still this schedule's queued run | never began: the stop fell between `started` and `running` | decided again as at first: with `now >= expires` ended without a build, else built | the notice, or the build's receipts |
    | the run `running`, final `abandoned`, or absent | began and was cut off | never built again; the run is `abandoned` (recovery wrote it, or the lane does) | the `abandoned` refusal built from the validated job, as a receipt, on BUILD-17's ordinary path | The clock is the host's, compared with
    the generator's `due`; skew moves the cut by the skew and decides only whether a
    late build runs.
  - It verifies no timer signature. The fire was verified before the record was made.
  - No inbox filter changes and nothing is cut over: the job arrives on the subject
    `build` jobs use today.
  - Local and proxy lanes are the same path. An unreachable remote holds the job, as
    today, until `expires`.
  - **A scheduled job never leaves its label.**
    - *No handoff.* A coordinator moves only the jobs a lane lists in its sleep
      record. The lane does not list a scheduled delivery there. With the lane asleep
      or gone the job waits in the label's inbox, and the label's next owner builds it
      or ends it at its expiry. So no lane chosen by a handoff, of any version or
      joining at any time, receives one, and the coordinator needs no change.
    - *A lane that does not know schedules* can serve the label only by a rollback
      of this builder. It must not build an outstanding scheduled job, since it would
      ignore the expiry. **A rollback first retires the label's scheduled
      deliveries.** `hgl-ai builder schedules retire LABEL`, run with the builder
      that knows schedules still serving:
      1. It writes `sched.retired.<label>` and then sends the fence `note` to the
         inbox. From that note on, no process can publish a scheduled job to this
         label (BUILD-22), whenever it wakes. `schedules resume LABEL` removes the key.
      2. It cancels the label's schedule timers and ends every record with no
         `started`.
      3. It reads the stream, not the records: every message on the label's inbox
         subject above the inbox consumer's acknowledgement floor. It waits until
         none of them is a `build` job with a scheduled-space id. So a publication
         whose bookkeeping was never written, and one whose record was already
         deleted at `keep_until`, are both seen for as long as the message is pending
         and the stream holds it.

      It exits 0 only then: no scheduled delivery is left for any lane to take, and
      none can be added. The install guide's downgrade steps run it first, and `doctor`
      on the builder reports what step 3 finds. An older binary cannot be made to
      check this, so it is a rule for the operator, with the command as its proof.
    - *Second line, not a guarantee.* If a rollback skips that step, the old lane
      builds only when `run.<id>` is absent, and the run is kept in a form it refuses.
      This narrows the exposure and does not close it: a stop between the publish and
      the refresh leaves the run older than its note, and a run of a build that
      completed is trimmed as any other. Those are the limits of skipping the step.
      - The run is written with `base: "scheduled"`, which the job does not have.
        `run_job` at `main` today refuses a delivery whose `base` differs from its
        run's ("existing run belongs to another request"): it acknowledges and
        builds nothing. The lane that knows schedules reads the marker as such.
      - Retention does not remove it first. `store::trim` at `main` keeps a run that
        is not final, and a final `not-run` whose reason is `cancelled while queued`
        or `abandoned after builder restart`, while it is younger than the notes'
        `max_age`. So a schedule ended without a build writes its final run with the
        reason `cancelled while queued` (the cause, `expired` or the missing commit,
        is in the schedule record and the notice), and the queued run is refreshed
        after the publish, so that once `published_at` is set it is not
        older than its note.
- **BUILD-25 — Tests.** Scripted time; an admitted fire is a value handed to the
  action, so no generator runs in unit tests.
  - No line for the repository in `main`, a malformed line: a `failed` record, a final
    `not-run` run, a notice, no job.
  - *The notice through the real sender and receiver*: a missing-main schedule with
    `notify` set: the seat's inbox receives a valid `note` with no head (live NATS
    JetStream, `Note::validate`), once. With no `notify`: nothing is sent. No message
    goes to `r-<id>`.
  - *Stop before the first notification*: stop after the final missing-main run and
    before the notice; restart with no further admission: the notice arrives once and
    the record is `ended`.
  - *A completed, trimmed failure beyond retention*: the record is `ended`, its run is
    trimmed, the notice has left the stream; the reconciler runs for longer than the
    duplicate window: no run is recreated and nothing is sent.
  - *Trim between attempts*: a missing-main fire for an old `due`; the run is trimmed
    before `done` arrived; `main` appears; the fire is admitted again. `done` is the
    same failure and nothing is built.
  - *Lost `done`, readmission after completion*: the job was queued, `done` was lost,
    the build failed, the fire is admitted again. `done` is `queued <id> <head>`.
  - Two admissions of one fire with `main`, `repo`, the lane, `notify` and `expire`
    all changed between them: one record, one job, the first values, the first inbox.
  - A stop between steps 4 and 5, restart after the claim's deadline and before
    `expires`, no further admission: the reconciler creates the run, publishes once
    and the job builds.
  - *Expiry before first publication*: stop after step 4, resume at `expires`, once
    with no run and once with the queued run already created: in both no job is
    published, the run ends, one notice with the one id `sched.<id>.end`.
  - *Stop inside an expiry*: after `ending` and before the final run; after the final
    run and before the notice; after the notice and before `ended`. Each restart, with
    no delivery and no admission, finishes: one final run, one notice, `ended`.
  - *A completed build is never reported expired*. `ended` precedes the
    acknowledgement, so the stops are: after the receipts and before `ended`; and
    after `ended` and before the acknowledgement. Restart on a fresh root past
    `expires`, once with the final run retained and once with it trimmed. In the
    first the redelivery finds `started` and #770's owed record, sets `ended` and is
    acknowledged; in the second it finds `ended` and is acknowledged. In neither is
    anything expired, a run recreated, a notice sent or a step run again.
  - *Stop inside an expiry decided at the delivery*: a redelivery finds `started` and
    its queued run at or after `expires`, writes `ending` and the final run, and
    stops before the notice. The record holds `started` and `ending`. The reconciler
    finishes it (the notice, `ended`); the redelivery, arriving before or after the
    scan, sends nothing twice and is acknowledged after `ended`.
  - *A build cut off*: `started`, no owed record, the run `running`, the service
    restarted, and the reconciler has scanned before the redelivery: the record is
    still not `ended`. The redelivery sends the `abandoned` refusal as a receipt to
    the validated job's recipients, sets `ended`, and is acknowledged with the hub's
    confirmation. No notice, no second build. The same with the run trimmed.
  - *Stop between `started` and `running`*: the run is still queued and no owed record
    exists. Redelivered before `expires`: it builds once. Redelivered at or after
    `expires`: ended without a build, the notice is sent, no receipt. In neither does
    the reconciler act on the record.
  - *The refresh does not regress a run*: the lane claims the job between the publish
    and the refresh: the refresh is skipped and the run stays `running`. A former
    holder's refresh after a successor's epoch is refused.
  - Takeover between steps 4 and 5 (live NATS JetStream): the former holder's publish
    after the successor's fence note is refused, with its snapshot taken before the
    note and after it; the successor's reconciler publishes. One job runs, the stored
    one. A former holder's step 4 after the epoch is refused and nothing is published.
  - *A stop after the stream accepted the job and before `published_at`*, the delivery
    pending, restart at or after `expires`: nothing is published again, the schedule
    ends with its notice, and the pending delivery is acknowledged unbuilt when it
    arrives. `retire` in that state sees the pending message and waits for it.
  - *The check is bound to the record*: a delivery for a scheduled id with another
    `requester`, with one field changed, or to another lane: acknowledged, not run,
    the run and the record unchanged, before any local claim.
  - *No record, no write*: a delivery with a timer `requester` or a scheduled id and
    no record, while a queued run with that id exists on the label: acknowledged, and
    that run is unchanged.
  - *Ids*: `new_build_id` over a day of clock times never yields an hour of 24 or
    more; a scheduled id passes `check_build_id`. Each ordinary entry point refuses a
    scheduled-space id, `build run --id` among them. Two fires colliding in the 6
    digits: one record, the other `build id in use`.
  - *Both exist*: a run with a scheduled-space id written straight to the store (an
    older command line) between steps 1 and 4: the schedule ends `build id in use`
    with its notice, publishes nothing, and that run is unchanged. Written before
    step 1: step 4 refuses and nothing is created.
  - *The marked run first, then an older foreground write with that id*: before
    `started`, the schedule ends `build id in use`, its delivery is acknowledged
    unbuilt and the foreground run is unchanged. After `started` and before the
    `running` write, with the foreground run already `pass`: no step starts, the
    notice goes to `notify`, the run stays `pass`; the same on a fresh-root
    redelivery. After the `running` write in a live lane: the build finishes, does not
    replace the foreground run, and its receipts are sent. Cut off after the
    `running` write and redelivered: not built again, the notice, the run unchanged.
  - A lane not served: nothing is created.
  - A fire whose `data` carries extra fields, a `verdict` among them: the job has none.
  - Expiry: `now == expires` at the `running` write is `expired`; one tick earlier
    builds. A wake wait that spans `expires` ends `expired`. `expire` equal to the
    period, two fires, identical clocks: at the second `due` the first is `expired`.
    `expire` over the period is refused at registration.
  - Three fires queued through an outage: one builds, two are `expired`.
  - *No handoff*: a lane sleeps with a scheduled and an ordinary job in flight. Its
    sleep record lists the ordinary one only. The coordinator at `main` before this
    change hands that one off and releases the record (live NATS JetStream). A lane
    without schedules that joins later and is the sole replacement gets no scheduled
    job. The scheduled job is built or expired by the label's next owner.
  - *Rollback after `schedules retire`* (live NATS JetStream, the builder at `main`
    before this change): with a queued scheduled job behind two ordinary ones, with
    one interrupted between the publish and the refresh, with one building, and with
    one whose `ended` record was deleted at `keep_until` while its delivery is still
    pending: `retire` returns 0 only when no scheduled job is above the
    acknowledgement floor; it does not return while one is. The old builder then
    receives no scheduled delivery and runs no scheduled step.
  - *A publisher that wakes after the retirement*: a former holder paused before its
    publish resumes after `retire` returned, after the duplicate window, and after the
    completed run was trimmed. Its publish is refused. No message passes the
    certified floor, and the old builder runs nothing.
  - *An inbox empty from the start, through the fence's expiry* (live NATS JetStream,
    a short `max_age`): the subject has no message. The publisher primes it, reads a
    nonzero `N` and pauses. `retire` writes its key and its note and returns. Every
    message on the subject then ages out, the fence note and the primer included, so
    the last sequence reads zero. The publisher resumes: refused. A publisher built
    to assert zero in the same history is accepted, which is the case the rule
    exists for. The same with one ordinary job arriving after the expiry: refused.
  - *Rollback without it*, the second line: the run queued and marked; the schedule
    ended while the delivery waits, then more than 1000 newer runs written and `trim`
    run. In each the run is still there, the old builder acknowledges the delivery
    and runs no step. The interrupted publish with its run aged out is the stated
    limit, and is not claimed.
  - A proxy lane: the job goes to the remote's label and waits while it is unreachable.
  - Live NATS JetStream: the duplicate publish is dropped; the job is taken from the
    inbox by the ordinary loop.

**Evidence.** A spike on a local nats-server 2.15.3 over the raw protocol, on a stream
of many subjects with a duplicate window, not on the hub: a publish asserting the inbox
subject's last sequence is refused (10071) after a note to that inbox and accepted at
a fresh snapshot; a note to another seat does not disturb it; a repeat inside the
window returns the first sequence; and the messages above a floor on one subject can
be read in order. On a subject emptied again, an assertion of zero was accepted a
second time and a nonzero one was refused, also after a later message. Nothing else
here has run.

**What the timer design changes when this lands** (`docs/design.md` §10): the builder
row of TIMER-16 becomes "`call` to itself, actions `build <name>`"; the action table's
builder entry names BUILD-16 to BUILD-19 as the fence and says the build itself runs
later, outside the timer; the admin provisions a `timer-<user>` consumer and grants
for each builder user (TIMER-19, TIMER-20). The service holds `timer.reg.<user>`.

**Slices.** After §2b's slices 1 to 4 (the fenced step, the `builder` role, fenced run
writes, owed receipts).

1. `crates/proto`, `crates/bus`, `crates/build`, `crates/hgl-ai`, `crates/gh`: the
   scheduled id and the check at ordinary entry points; the fenced publish and the
   takeover's fence note; the schedule record, its
   completion, the notice and the reconciler; the inbox loop's check, the expiry at
   the `running` write, the scheduled run's marker and the sleep record's omission.
   Records are made by tests only. Needs no timer, and does not change the job
   envelope or the handoff.
2. `crates/config`, `crates/build`, `crates/hgl-ai`: `[[builder.schedule]]`, the action
   as a function of an admitted fire, and `builder schedules retire` with `doctor`'s
   report and the install guide's downgrade step, with BUILD-25's scripted tests.
   Needs no generator.
3. `crates/build`: the registrant (claims, `done`, the `act` list, registration and
   cancellation at start). Needs the timer service's registrant path.
4. Docs: the §10 rows above, `docs/protocol.md` §8 (the key), BUILD-6, the user guide.

**Not covered.** A cache prune and a toolchain probe are `call` actions that touch only
the executor and their own record. BUILD-19 fences them; their actions are specified
when they are wanted.

## 4. What this replaces

The landing scripts, the desk's regression sets (now recipe steps), the three platform gate
scripts and the hand-run three-machine landing. The controller still judges and approves;
the merge queue does the merging.

## Linux role images

Run `python3 containers/build.py all` from a Linux checkout with rootless
Podman and Python 3.11 or newer. Use `builder` or `seats` in place of `all`
to build one role and its toolchain. The command prints the local tag and
OCI manifest digest for each image. It checks the installed versions offline
as the role user on a read-only root, including a deliberately wrong NATS pin.

`containers/versions.toml` lists supported native platforms, the Ubuntu
base digest, dated Ubuntu snapshot, package versions, Rust toolchains and CLI pins.
APT verifies package sources with Ubuntu archive keys. A quick snapshot probe
precedes bounded attempts against Azure, archive and ports mirrors. Mirrors may
have different contents, but every attempt uses the same exact package pins.
The static
`hgl-ai` binary is built from this checkout with Cargo.lock. Update its
version in the image lock when the workspace version changes.

The recipes accept `HGL_SDK_HGRAPH` and `HGL_SDK_HGRAPH_DEPS` at runtime.
A supplied conda prefix must appear at its original build path. SDK placement
and registry selection remain open on [#384](https://github.com/hhenson/hgl-ai/issues/384).

### Linux Podman builder

The opt-in builder uses the rootless Podman store of `hgl_build`. Supply a
builder image from this revision (build it as that user or publish it to a
registry), its **manifest digest**, a hub address reachable from the container,
and a labelled builder-role NKey. The installer derives `<host>-podman` from
the existing native label. Review and apply the one owner script on the host:

```sh
hgl-ai client install --builder-runtime podman --host "$native_label" \
  --hub "$hub_url" --token-file "$builder_credential" \
  --builder-image "$builder_image_at_digest" --print-root-steps > install-builder.sh
sudo sh install-builder.sh
```

The script provisions the role account, subordinate IDs and linger, installs
the user Quadlet, and starts its service. Rerun it for a credential or digest
change. The native builder continues serving. The credential volume is private
and read-only in the service. Checkout, recipe commands, cache operations and
artifact reads run as UID 1000. The separate log volume holds the daemon's
flock, host ID and results. JetStream still grants the lease for the label.

Run `hgl-ai doctor --builder-runtime podman` as `hgl_build` with its user
manager environment. From a client, compare the same pushed commit and imported
recipe revision on each explicit label:

```sh
for label in "$native_label" "$native_label-podman"; do
  hgl-ai --json build run "$repo" --platform linux --head "$head" \
    --builder "$label" --recipe-rev "$revision" --steps "$steps"
done
```

Compare the head, recipe revision, overall status and per-step statuses. The
container lane is excluded from automatic builder selection during comparison.
The image test runs a passing and a failing head through both executor paths
on a private JetStream and checks a recipe step's credential access. The
production comparison uses the deployed labels and the fleet's recipes.
