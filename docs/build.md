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

## 2b. Builder ownership (hgl-ai#766)

Status: proposed, not implemented. Rules BUILD-16 to BUILD-20.

**What exists (at 34e12cd0).** `HGL_LOCKS/builder.<label>` and a host `flock` admit one
serving process (BUILD-6). A job moved to another builder is fenced by its delivery
(`moved.build.<id>`, `owns_delivery`). Nothing fences a second process of the *same*
label, which holds the same label and the same delivery sequence:

- `run_put_claimed` reads the run's revision, checks `owns_delivery`, then writes at that
  revision. A holder that stalls after the read and resumes after another process took
  the lease writes over the successor's record: its loop reads the new revision and the
  check still passes. Verdict writes have the same shape.
- A stalled service cannot stop its children. Their records are in memory only
  (`orphans` in `exec/ssh.rs`; the process group in `crates/cap`), so a later process
  cleans `jobs/` and the Cargo cache under a child it cannot see. That child and the
  next job share a stable checkout path and a cache slot.
- A successor reaches a predecessor's files in two cases only: the next process on the
  same host (the `flock` is free, so the predecessor is dead), and a second proxy host
  serving the same remote.

- **BUILD-16 — Storage epoch.** A builder owns its storage from the write of an epoch,
  not from the lease.
  - **Prerequisite: the `builder` hub role.** A lane serves only with a hub user that
    may write `HGL_VERDICTS` (the probe of BUILD-15). Today a lane with a seat's
    credential serves ordinary jobs and refuses gate builds; under this rule it does
    not start, and `hgl-ai doctor` fails it first. Without that one credential a
    run-only successor could not fence a former holder's verdicts, and would have no
    store a seat cannot write for BUILD-17's owed receipts. A hub with one shared token
    passes the probe and is unchanged.
  - After the lease and before any other write or executor command, the process writes
    `run.e.<label>` in `HGL_BUILD` and `epoch.<label>` in `HGL_VERDICTS`: JSON
    `{"holder","at","generation","locks","prev"}`, the lease's creating revision and the
    identity of its `HGL_LOCKS`, as the landing epoch has (`docs/protocol.md` §8).
    `prev` is the generation and `locks` of the epoch it replaced, read in the same
    step. Both names lie inside the `builder` role's write subjects. Every scan of
    `run.` skips the first, `trim` included; scans of `verdict.` do not meet the second.
  - Each install is a BUILD-17 write: read the snapshot, read the epoch, stop on a later
    generation of the same `locks`, confirm the lease, write. A delayed former holder so
    cannot install after a later one.
  - Then one deliberately stale write (asserting the sequence before its epoch) must be
    refused with 10071. Otherwise the lane does not serve.
  - A missing epoch, or one that is not this process's, is a lost lease (BUILD-18).
  - Ownership of a bucket changes at its epoch, each bucket at its own. A former
    holder's write the store accepted before that bucket's epoch stands, also after the
    lease changed hands; the same write after it is refused. The successor reads
    builder state only after both epochs are in, so it decides on what stands.
- **BUILD-17 — Fenced writes.** Every builder write and delete of `run.<id>`, of a
  verdict key and of an owed receipt is one optimistic step over its bucket.
  1. Read the bucket stream's last sequence `N`.
  2. Read the epoch; it must be this process's.
  3. Read the key and what else the decision needs (the handoff for `owns_delivery`).
  4. Publish with `Nats-Expected-Last-Sequence: N`.

  - The store refuses the write (10071) when anything was written to the bucket after
    `N`: a successor's epoch, a cancel, a handoff, another builder's run. Refused, the
    process starts again at 1, at most 16 times, then reports a transient error. A write
    with no answer starts again as well; the key shows whether it landed.
  - The sequence of an accepted write may serve as the next `N`: nothing lies between.
    One writer per bucket in a process, so its slots do not refuse each other.
  - This replaces the per-key revision check for builder writes. One publish carries one
    expected-sequence header, so the key's revision and an epoch cannot both be asserted;
    the stream's sequence asserts both, with everything read after `N`. Requesters, the
    canceller and the handoff keep their per-key writes. Cancel against start stays one
    winner: whichever lands first refuses the other.
  - The stream form, as TIMER-18 chose: a delete at the tip never takes the stream's
    last sequence back.
  - **The fence is for one label's succession.** A handoff to another builder writes
    `HGL_BUILD` and `HGL_STATE`, never `HGL_VERDICTS`, so it cannot refuse a verdict
    write already under way. That stays with the readers: the gate, `build gate` and
    the builder count a verdict only through `effective_verdict`, which checks its
    builder and delivery against the handoff, as today. No consuming path drops it.
  - A final run stays final: a builder write never replaces a final `run.<id>`.
  - A job's first step runs only after its `running` write was accepted.
  - **The end of a job**, in order: the result saved on disk with the writer's epoch;
    the verdict; the owed receipt; the final run; the receipts; the owed receipt
    deleted; the delivery acknowledged.
  - **Owed receipts.** `owed.<label>.<id>` in `HGL_VERDICTS` holds the bounded final
    summary and its delivery. Only the `builder` role writes that bucket, so its content
    is a builder's; `run.<id>` is seat-writable and is never the source of a receipt.
    - A redelivered job whose run is final: with no owed receipt, nothing is owed and
      the delivery is acknowledged, as today. With one, and `run.<id>` final with that
      result (id, status, `ended_at`), and the delivery still this builder's
      (`owns_delivery`): the receipts are sent from the owed record to the job's own
      recipients (`reply_to`, `notify`, from the validated job), then it is deleted and
      the delivery acknowledged. So a successor on another host sends what a paused or
      dead holder committed and did not send.
    - An owed receipt whose run is not that result (the final run was refused, or the
      run was abandoned) is deleted and nothing is sent from it.
    - Partial sending: every recipient is sent again under the delivery's receipt id.
      The stream drops a repeat inside its duplicate window (24 h); after it a recipient
      can get the same receipt twice.
  - **A result on disk only.** At start a process on the same root can find a saved
    result whose run is still `running`. It publishes it only when the result's epoch
    is its own or its `prev`: the writer owned the storage until this process took it,
    and the writer is dead (the `flock`). Any other saved result is dropped, and the
    run is abandoned as a run without one is. The verdict follows the same decision.
  - Not fenced, with the reason:

    | Write | Why |
    | --- | --- |
    | Receipts | sent only from an owed record whose final run was accepted; one id per delivery |
    | `trim`, and the purge of an ended pull request's verdicts | true whoever does them: retention, and GitHub's answer |
    | `HGL_HOSTS/builder.<label>` and the power record | unchanged here. The record is rewritten each heartbeat and the inbox is the label's, so a stale one moves no job |
    | The legacy verdict copy in `HGL_STATE` | written after the accepted write in `HGL_VERDICTS`; a stale non-final copy can delay the gate until its `until`. Ends with the verdict cutover |
    | Foreground `build run` | no lane and no lease; its id is its own |

  - Two buckets are two epochs, not one instant. A former holder can have a final
    verdict accepted in `HGL_VERDICTS` and its final run refused in `HGL_BUILD`. That
    verdict is the result of a build no successor touched (BUILD-19), so it stands; its
    owed receipt is deleted, and the requester gets the successor's `abandoned`.
  - Limit: a seat's hub user may write `run.>` today, so it can write an epoch and stop
    a builder. It can already overwrite any run. Per-process identity is hgl-ai#16.
- **BUILD-18 — After a lost lease.** The lease is lost when a refresh says so, when none
  was confirmed for half of `max_age` (both exist), or when a BUILD-17 step finds the
  epoch not its own (new).
  - The lane stops. It writes nothing more to the hub: no run, verdict, owed receipt or
    receipt, and no "queued again" record. It does not ack, nak or extend its
    deliveries; `ack_wait` returns them, and the successor sends what is owed
    (BUILD-17).
  - It kills each child and waits for it to be gone:

    | Lane | The service is running | The service is paused | The service is dead |
    | --- | --- | --- | --- |
    | Local | kills each recorded child, then removes its job directories and cache leases (it still holds the `flock`) | the child runs on, with no time limit. The successor is on another host and shares nothing with it. On resume: the first column | the next process on this host takes the executor over before it cleans (BUILD-19) |
    | Remote | kills its recorded children through a guarded command (BUILD-19), then closes its sessions. A remote with a newer owner refuses the command | the successor's takeover deals with them before its first job. With no successor on that remote: as local | the same takeover |

  - A build that outlived the lease gives no result: its run write is refused, and its
    result on disk is dropped at the next start (BUILD-17).
  - Decision, no dead-man timer in the child. An unsupervised child shares nothing a
    successor uses, and its results are refused. A self-limiting step wrapper (killed when
    the service stops renewing it) would bound its CPU time. It costs a second
    supervisor on each executor, Windows included, and is not needed for correctness.
- **BUILD-19 — Executor ownership.** The executor is where children run and job files
  live: the work root of a local lane, the remote `work_dir` of a proxy lane. No command
  of a former holder changes it after a successor owns it, and a successor uses no path
  a former holder's child may still write.
  - **Every child is recorded.** Each process the lane starts that can change the
    executor goes through one launcher: Git in `prepare` and on the shared clone,
    recipe steps, cleanup, cache eviction, kills. None is started another way (a test
    reads the executors for a direct spawn). Before the command runs, the launcher
    writes a record: its container, and the paths it may write (the job checkout, the
    cache slot, the clone). The record is removed when the command has ended and its
    container is empty.
  - **Containers.** A child's descendants stay in its container when the child exits.

    | Executor | Container | Proves it empty |
    | --- | --- | --- |
    | Local, Linux with cgroups (`crates/cap`) | a cgroup | yes |
    | Remote, PowerShell | a named Job Object | yes |
    | Local without cgroups (macOS); remote, `sh` | a session | no: a descendant can leave a session |

  - **Takeover**, for each record of a former holder: kill what its container holds. If
    the container proves empty, its paths are free. If not (no proof on that executor,
    or the kill failed), its paths are **retired**: the checkout id and the cache slot
    are never issued again, the clone is made again under a new directory, and the old
    directories are deleted at this start and each later one. A writer that escaped
    then writes where no job is built. The cost is one cold build of that slot.
    Only a command in flight at the takeover leaves a record, so a clean restart
    retires nothing.
  - **Local.** The `flock` is the owner: a second process on the host means the first is
    dead. Takeover runs before `clean_all`.
  - **Remote.** Ownership is the highest marker `owner/<locks>.<generation>` under
    `work_dir`, made by exclusive create at takeover. A late former holder's marker is
    lower and changes nothing.
    - Every recorded command writes its record, then reads the highest marker, and exits
      unless it is its own.
    - Takeover: create the marker, then take over the records of lower markers,
      repeating until none is left, then clean.
    - Order makes it safe without a remote lock. A command records before it checks; a
      takeover creates before it lists. A command that passed its check was recorded
      before the marker, so the takeover sees it. One that checks after exits.
    - `build shell` (BUILD-14) is not a builder command: it is not recorded and not
      killed.
  - Startup order: lease, epochs (BUILD-16), executor takeover, recovery of runs and
    owed receipts, cleanup, then jobs.
- **BUILD-20 — Tests.** Scripted time in unit tests; real processes and lease expiry in
  the path-gated integration tier (hgl-ai#305).
  - **The acceptance case** (live NATS JetStream, real processes, `locks_max_age` of
    seconds). Builder P serves label L and runs job J with a live child. `SIGSTOP` P. The
    lease expires. S, on another work root and host id, takes L: its epochs are written,
    `run.J` becomes `not-run`, abandoned, and the redelivered J gets that refusal as its
    receipt. P's child is still alive. `SIGCONT` P. Then: P's next write of `run.J` is
    refused; `run.J`'s history has no value of P after S's epoch; P wrote no verdict and
    sent no receipt, ack or nak; P's child is gone; P exits with the lost lease.
  - **Both sides of each epoch**, at the store, scripted (live NATS JetStream). For a
    run write and for a verdict write: after the lease changed and before that
    bucket's epoch, the former holder's write is accepted and the successor's recovery
    reads it; after the epoch, the same snapshot is refused, with the key's revision
    unchanged. With the successor paused between its two installs: one bucket accepts
    and the other refuses. A late epoch install and a delete are refused.
  - Cancel against start, and handoff against a progress write: one winner each.
  - Handoff against a final verdict: the former builder's verdict write is accepted in
    `HGL_VERDICTS`, and the gate does not count it (`effective_verdict`).
  - An unrelated write refuses the holder once; it reads again and writes.
  - A result on disk only, the run still `running`, a restart on the same root: with
    the writer's epoch as `prev` it is published once, run and verdict. With another
    holder between, it is dropped, the run is `abandoned` and the verdict `not-run`.
  - A committed final run, the holder stopped before any receipt, then before the
    second of two: a successor on another root sends each recipient the committed
    result; the final run's revision does not move. A run rewritten by a seat's user
    changes no receipt. An owed receipt without its final run sends nothing.
  - A lane with a seat's credential does not start, with the installed role grants;
    `doctor` names it. A `builder` user serves an ordinary job.
  - Local, the service killed while Git in `prepare` updates the checkout: the next
    start does not reach `clean_all` or a job while that Git is alive.
  - On each container kind, a recorded child that left a background worker and exited
    before the takeover: a proving container kills the worker and frees the paths; a
    session retires them, and the next job gets another checkout id and slot.
  - Remote, with a scripted remote in a directory: a paused proxy with a live child; a
    second proxy takes the remote before its first job, and the first proxy's cleanup
    and kill commands exit on the marker check. A lower marker created late changes
    nothing. A command that checks just before the marker is seen by the takeover.
  - A recorded container id reused by an unrelated process is not signalled.

**Evidence.** A spike on a local nats-server 2.15.3 over the raw protocol, on a stream
with a KV bucket's limits, not on the hub: the stalled holder's write, late epoch and
purge are refused with 10071 while the run's revision is unchanged; cancel and start
give one winner; an unrelated write refuses once; purging a marker at the tip leaves the
last sequence unchanged. An epoch on a subject filter that leaves out the written key
also works, but takes the one header the key's revision needs. Nothing else here has
run: the builder, executor and credential rules are proposed.

**Slices**, in an order that keeps `main` working. None touches `crates/bridge`.

1. `crates/bus`: the fenced step for `HGL_BUILD` and `HGL_VERDICTS` (snapshot, epoch
   check, asserted publish, the stale-write check) and the epoch install bound to the
   lease. Live tests at the store. No caller yet.
2. `crates/hgl-ai`, `crates/build`: `doctor` fails a builder without the `builder`
   role; then the lane does not start without it. Operators move credentials between
   the two.
3. `crates/build`: epochs at lane start; run writes through slice 1; a final run stays
   final; the saved result's epoch; BUILD-18's stop. The acceptance case, local.
4. `crates/build`: verdict writes through slice 1; owed receipts.
5. `crates/build/src/exec/local.rs`, `crates/cap`: the launcher, records, containers
   and retirement, local.
6. `crates/build/src/exec/ssh.rs`: owner markers, guarded commands, the takeover.
7. Docs: `docs/protocol.md` §8 (the epoch and owed keys), BUILD-6, BUILD-15's
   credential text, and the builder row of `docs/design.md` §10.5.

Slices 3 and 4 need 1 and 2. Slices 5 and 6 are independent of 1 to 4. hgl-ai#766
closes with slice 7 and the scheduled-build design (§3a, hgl-ai#771).

**Not covered.** Delivering a scheduled build to a builder is §3a (hgl-ai#771). After
this section, a builder `call` whose action touches only the executor and its own run
record has a fence at both.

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
