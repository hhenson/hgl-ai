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
APT verifies package sources with Ubuntu archive keys. A snapshot probe retries
with backoff before bounded attempts against Azure, archive and ports mirrors.
Mirrors may have different contents, but every attempt uses the same exact package pins.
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
