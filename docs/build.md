# Builds

Status: proposed. §1, §2 (with BUILD-26), §2a, BUILD-15 and BUILD-16's role prerequisite are implemented
(`crates/build`, `crates/gh`);
§3, the merge queue, is not: today the controller sends the operator a Land ask once
the BUILD-15 gate verdicts pass at the exact head on current forge `main` (`docs/roles.md` ROLE-20;
`hgl-ai build gate REPO PR`), and the operator merges on the forge (`docs/roles.md` ROLE-2,
`docs/protocol.md` §4, §8). The forge runs no hosted checks; these builds are the pull
request's checks. GitHub's hosted checks gate a release to the public mirror, not a pull request
(owner decision H, `docs/design.md` §12.10). The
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
  so every host runs the same one; `hgl-ai build recipe show|edit|import|export|activate|check` manage it.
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
macos_debug = true                        # debugger tests within the same step sandbox
time = "40m"                              # default 60m
parser = "cargo"                          # default lines
needs = ["sdk:hgraph", "tool:cmake", "step:build"]
artifacts = ["$HGL_AI_BUILD_DIR/report.xml"]
```

- A step's `run` may be a table per platform: `run.default = "..."`, `run.windows = "..."`.
- `macos_debug = true` lets a profiled macOS builder step debug processes in that same
  sandbox. The default denies debugger task ports. The flag applies only to macOS
  builder-step profiles. Deploy a binary that supports it before staging or activating
  recipes that use it.
- A step may set `on = ["main", "release"]` (`main`, `release`, `pull-request`,
  `workflow-dispatch`, `nightly`) to run only for matching triggers. `main` is a build
  of the default branch with no pull request head; `release` is the release workflow or a
  release tag (`refs/tags/*`). Local/CI `hgl-ai build run` classifies `main`,
  `pull-request`, `release`, `workflow-dispatch`, and `nightly` from `GITHUB_REF`,
  `GITHUB_EVENT_NAME` and `--pr-base`. Remote jobs default to pull request (`verdict`,
  `issue > 0` or `base`) or `main` (otherwise). Version 5 jobs use the existing
  `worktree_trigger` wire field for `nightly`, `release_tag` or `manual`. Nightly
  and release jobs pin a recipe, ignore paths and run every applicable step.
  Manual `build run --steps` requests run just the named steps regardless of
  paths and `on`, including with `--recipe-rev` locally or on a builder. Local
  requests with `--pr-base`, `GITHUB_EVENT_NAME` or `GITHUB_REF` retain event
  and path filters on named steps unless a recipe revision is pinned. None of
  these jobs can write a PR verdict.
  Remote release jobs pin the active recipe and use the release trigger before
  publication. They request every platform step, bypass pass reuse and return
  a protected builder receipt. Each platform needs at least one release step.
  Only steps excluded by `on` may be skipped. The gate requires an NKey hub
  with builder grants and upgraded builders. On single-user builders, map
  each publishing hub user (the `user` in the admin or lander credential)
  to its public NKey in `single_user.seat_keys`. Keep the host and seat names
  mapped to their seat keys. A pending `gh bump` exits 3. Rerun it to
  resume. A lost or displaced delivery fails the attempt. Pull request builds
  skip `on = ["main", "release"]` steps as `skipped (main/release only)` even on a
  `full` gate build, and full-step gate counts exclude them unless a selected downstream
  step is skipped because its trigger-excluded prerequisite did not run (hgl-ai#1385).
  Persisted `StepSummary` records trigger skips in an optional `trigger_skip` field
  rather than new `StepSelection` variants so older summary readers ignore it safely.
  Because `Step` uses `#[serde(deny_unknown_fields)]`, an older `hgl-ai` cannot parse a
  recipe with `on`: deploy the updated binary to all builders, controller, lander, and
  reader hosts before activating an `on` recipe on the hub. If the lander itself
  cannot parse the file, `gh land` returns `PARTIAL`. Upgrade the lander and retry
  the landing. If only the builders lack support, the landing defers activation
  as described below.
- A recipe may declare generated files and the step that checks them, next to the
  steps: `[[generated]]` with `step = "conformance-map"` and
  `paths = ["tests/conformance/rule-map.json"]` (exact repository-relative files, no
  patterns). A declaration that names no step of the recipe is refused when the recipe
  is parsed (import, activation, `build run`). The gate carries a clean review over a
  change in those files alone when that step passed in a gate build of the exact tree
  that lands (ROLE-11, hgl-ai#1750). Deploy a binary that reads `[[generated]]`
  before activating a recipe that has one.
- A step may set `paths = ["crates/bridge/**", "Cargo.lock"]`. Any match selects it.
  Patterns are relative to the repository root. Git matches case by default.
  `GIT_ICASE_PATHSPECS=1` allows case-insensitive matches. `*` and `?` match within one
  path component, and a `**` component matches across directories. Deleted paths and
  both sides of moves count. A selected step also selects its prerequisites in the plan.
- A recipe may set a top-level `inert = ["CHANGELOG.md", "notes/**"]` (hgl-ai#1742): files
  no step reads, in the same patterns as `paths`. With an `inert` list (an empty one
  too), nothing is left out by omission: on a pull request build, a changed path that
  no step's `paths` and no `inert` pattern matches selects every step that has `paths`
  (`selection` `unnamed`, "a changed path no step or inert pattern names"). A change
  to inert files alone skips every step with `paths`; a step without `paths` still
  runs. Without `inert` a recipe plans as before, so a path no step names selects
  nothing. Release, tag, nightly, dispatch, `full` and unavailable-comparison builds
  run every step as ever. Because `Recipe` denies unknown fields, an older `hgl-ai`
  cannot parse a recipe with `inert`: deploy the new binary before activating one, as for
  `on`. `hgl-ai build recipe check --tracked DIR --recipe FILE [--strict] [--json]` needs no
  hub: it lists the tracked files of `DIR` that no step's `paths` and no `inert` pattern of
  `FILE` matches, and with `--strict` exits `1` while there is one.
- Iteration selection (hgl-ai#1698). A builder job with a base and no verdict, like a
  local `--pr-base` build, chooses its steps by `paths`; one naming `--steps` runs them
  all. A matched step with `env = { HGL_AI_TEST_SELECT = "changed-paths" }` gets
  `HGL_AI_CHANGED_PATHS`: the changed paths under its filter from the same exact-base
  comparison, space-separated; and `HGL_AI_CHANGED_ALL`: every changed path, so a shared
  input the filter leaves out still widens the choice. Every step gets both keys, empty
  without an offer, so a value in the builder's own environment never narrows a gate
  step; the runner removes both from every process it starts. A list over 2,000 paths or 64 KiB, or with a name outside
  `[A-Za-z0-9._/@+-]`, is not given and the step runs in full. The summary records the
  count (`tests chosen from N changed paths`). Such a summary is never a verdict (its
  pass or fail is written as `not-run`) and never full. A gate build never gives the
  list, so the landing gate runs each step's whole suite.
  The hgl-ai workspace `test` runner still builds every harness as the full suite does,
  then runs those of: the changed packages and packages compiling in one of their files;
  every package depending on those (normal, dev or build); and packages whose sources
  name a changed path or walk up from `CARGO_MANIFEST_DIR` with `.parent()`. A changed
  manifest, lockfile, `.cargo`, toolchain file or build script anywhere in the change,
  or a path under the filter outside every package, runs the full suite; the recipe's
  `test` paths include each of these, so one alone selects the step. The step log's `test selection:` line gives the choice;
  `hgl-ai-ci test-workspace --plan` prints it without running (`HGL_AI_CHANGED_ALL`
  defaults to `HGL_AI_CHANGED_PATHS` there).
  Git and process fixtures use the same selection. `test-workspace --fixture-skips`
  lists unaffected packages once per step. A missing offer or failed plan runs
  every command. Each timing line names the package, target and elapsed seconds,
  including compilation and failed attempts.
  The names come from reading the sources, not from proof: a miss surfaces at the gate.
- `test-schedule` lists the default and `integration-tests` workspace cases on
  nightly and release builds or on request with
  `hgl-ai build run --steps test-schedule`. It also lists each
  recipe command separately because a package build can resolve different
  dependency features. The default workspace and web tests run on every trigger.
  The v2 integration steps run nightly, before releases, or when named with `--steps`.
  The audit checks the trigger rules and each test step's package or focused paths.
  The release override test must appear in its release build. Empty filters and unscheduled cases
  fail discovery. Ignored default tests need an explicit `--ignored` selection
  or a manual exclusion. Run `cargo run --locked -p hgl-ai-ci -- test-schedule`
  for discovery alone.
  Every step of the platform except a closed list of non-test steps
  (`NOT_TEST_STEPS`, `web` and `test`) must hold a recognised `cargo test`
  command; a new non-test step needs its name added there. A `crates/ci` unit
  test reads the recipe this way on every gate, on Linux and macOS, with no
  test build, so a step the audit cannot read fails its own pull request.
- To audit execution in both tiers on one platform, run
  `cargo run --locked -p hgl-ai-ci -- test-inventory inventory.json` at the
  checkout root with the full recipe toolset. The command discovers and runs
  each Cargo and Vitest selection, including the checkout-local Cargo layout
  and the live viewer through `users_live`. Each JSON row identifies the
  expected case, destination, outcome and any exclusion reason.
  The audit uses the workspace runner, checks the unfiltered integration
  build for unscheduled cases and lists ignored cases separately. A manual
  exclusion needs a reason. A passing case never carries an exclusion.
  For migration checks, run the same binary with
  `test-inventory --list-only --baseline before.json` at the old checkout.
  Only baseline discovery can record a legacy gap as `unscheduled`.
  On the new checkout run
  `test-inventory --list-only --before before.json --allow-new-tests after.json`.
  By default parity rejects additions. The flag permits one selection per
  genuinely new test name and rejects repeated selections of existing cases.
  When auditing the pre-#1998 recipe, remove its empty
  `coord::harvest::tests::harvest_two_coordinators_share_one_schedule_and_follow_period_changes`
  filter first. It selected no cases and the audit rejects empty filters.
  Share the JSON file on the same platform. Give each checkout separate
  `CARGO_TARGET_DIR` and `CARGO_BUILD_BUILD_DIR` directories so Cargo cannot
  reuse the other checkout’s harnesses. Discovery alone gives no execution
  evidence. A moved workspace case must retain its harness, profile, layout
  and features with only `integration-tests` added.
- BUILD-15 compares the exact base commit to the prepared pull request merge.
  For a local or CI pull request build, check out that merge with its base available
  and pass `hgl-ai build run --pr-base SHA`. An absent or unusable comparison, including
  a dirty local checkout, runs all applicable steps. Other builds run fully, including
  GitHub `v*` tags, `workflow_dispatch`, and nightly (`schedule`), even when given
  `--pr-base`.
- The summary records why a path-filtered step was selected or omitted. For example,
  the summary can show `example-check skipped - (no changed paths matched)` and its
  passing gate verdict can include `skipped: example-check`. A missing tool or SDK for a
  selected step reports `not-run` with the prerequisite and blocks the gate.
- `needs`: `sdk:NAME` is met by `[builder.sdk] NAME = PREFIX` on the builder's host (steps
  see `HGL_SDK_NAME`); `tool:NAME` by a command on `PATH`; `step:NAME` by that earlier step
  passing; `source:NAME` by a staged `[[source]]`; `git:NAME` by a staged `[[git]]`.
  A missing prerequisite is
  *not run*, not a failure. A `tool:podman` on `PATH` whose `podman info` fails, or takes
  over 60 s, where the Linux step runs, as in a seat's turn sandbox, leaves its step *not run* with that
  error and stops no other step (hgl-ai#1842).
- For `sdk:hgraph-sdks`, configure both `hgraph-sdks` and `hgraph-deps`.
  To provision, the native builder account needs write access to the SDK directory, its
  parent and the dependency prefix. A missing prefix needs micromamba on PATH.
  At first start the builder marks existing installations once if it can write.
  A read-only cache serves tags with matching stamps and markers. A private
  staging directory that the builder cannot enter disables provisioning
  but leaves those tags available. On first start with a legacy read-only
  cache the builder keeps matching stamps in memory and rechecks them at use.
  Restart after granting write access to persist markers and provision new tags.
  `builder list` shows the tags and flags read-only caches at the latest heartbeat.
  Remove `HGL_HGRAPH_SDK` and `HGL_HGRAPH_DEPS` from service drop-ins.
  Builder steps discard inherited values before applying the recipe environment.
  - Only the active recipe authorizes provisioning. `HGL_HGRAPH_TAG_FILE`
    selects `HGRAPH_TAG` in the checkout or `compiler:HGRAPH_TAG` in the
    compiler pin. The value must be three decimal numbers separated by dots.
    With `--recipe-rev`, the requested revision supplies the steps and the
    compiler whose tag is read. The active pin supplies the installer scripts.
    Older recipes can reuse marked SDKs without installer metadata. Core and
    Std read the staged compiler's tag and the compiler reads its checkout.
    Builders omit unusable SDK layouts from their advertised capabilities.
  - On a miss under the tag lock, the builder checks that the recipe's
    `git:compiler` commit belongs to main and that its `scripts/` tree matches
    `HGL_HGRAPH_SCRIPTS_TREE`. It exports those scripts and the peeled tag
    from the configured `HGL_HGRAPH_REPO` read-only, without Git metadata.
    It stages the recipe's `date` archive and runs the pinned
    `scripts/provision-hgraph-sdk.sh TAG DIR` with the source, commit and
    dependency path. A separate lock protects first creation of that prefix.
  - The stage is a sibling of the SDK root. Release 0.9.35 uses relative
    CMake install destinations and loader-relative library paths. The installer
    also embeds the permanent dependency library path, so the SDK can move.
    After exit zero the builder verifies the tag, commit, configuration and
    dependency path, marks the installation and renames it into place. It
    sets incomplete SDKs aside and sweeps abandoned stages on startup.
  - The installer uses a private home and build-step limits. Multi-user macOS
    uses the fetch profile. Only dependency creation gets outbound HTTPS,
    DNS, access to the service account's local micromamba executable and
    writes to the dependency prefix. Compiler identification and ThinLTO
    probes keep their objects in the private stage. The installer can stat
    the shared Darwin temporary directory but cannot use its contents.
    Steps use the canonical SDK paths and get read grants only for verified,
    marked directories. Linux uses the
    build account with no filesystem sandbox. The builder rechecks the
    selected tag and commit before use. The marked inventory enters the pass
    reuse key. See `build log ID provision-hgraph-sdk.log`.
- `[[git]]` names a fleet repository (`repo`) and a full commit SHA (`rev`). The
  builder fetches each selected pin through its checkout transport into a job-local
  bare repository. Steps that need it receive `HGL_AI_GIT_NAME` with the mirror path
  (`-` becomes `_`). The mirror contains the pin and its tree, with no upstream remote
  or credentials. Set `cargo = true` to prefetch the pin's Cargo downloads for
  profiled macOS builders. Read those logs with `hgl-ai build log ID
  fetch-git-NAME/fetch-cargo.log`.
- `[[source]]` (hgl-ai#636) pins an archive that a step reads offline. It has a
  `name`, an `https:` `url` and the archive's `sha256`. Before the first step, the
  dependency fetch stages each source a selected step needs, in fresh run
  directories:
  - The archive is downloaded, or comes from this host's cache. The supervisor checks
    its digest before anything parses it.
  - A list child (the same `tar`, no network) lists it. Before extraction, the
    supervisor refuses entry types other than file, directory, link or hard link,
    names that are absolute or climb with `..`, and a link line without exactly one
    separator between name and target. It also refuses more than 200,000 entries
    (counting the parent directories tar creates), 4 GiB or 32 path components.
  - An extract child unpacks it, without network.
  - The supervisor walks the tree through handles. It refuses anything but
    directories, regular files and links, and a file hard-linked outside the tree. It
    also refuses a link that does not resolve to an entry of the tree, following the
    tree's own links, or that looks up through a file (`file/.`). Every component
    must match an entry byte for byte, so another spelling that APFS would accept
    (case, Unicode form) fails closed. A refused tree is removed at any depth.
  - The supervisor then moves the tree through directory handles into its store.

  Every step sees `HGL_AI_SOURCE_NAME` (`-` becomes `_`). Logs:
  `fetch-download-NAME.log` and `fetch-extract-NAME.log`.
  - Profiled macOS builder: the children run under the fetch profile with only their
    run directory, which is also their work root. The download alone has network; the
    listing and extraction have none, loopback included. The fetch probe checks both
    profiles. The tree goes to the fetch cache's `sources/<sha256>`, which only the
    supervisor writes and steps read read-only. Later builds reuse it.
  - Other local modes: steps can write what the builder can, so no tree is shared.
    The verified archive is cached in `<builder root>/sources/archives/`, checked again
    on every use, and fetched again when it no longer matches. Each build extracts its
    own tree into a directory it claims,
    `$HGL_AI_BUILD_DIR/hgl-ai-sources/b-<sha256 prefix>-<n>/<sha256>`, staged on that
    filesystem. `n` is 0, so the path is the same in each build, unless another live
    build shares the build directory: each keeps its own. A later build removes those
    of builds that ended.
  - A Windows remote does not stage sources.

  A digest mismatch, a refused archive or a failed download returns `not-run`.
  An older hgl-ai cannot parse a recipe with `[[source]]`. Deploy before importing.
- A step can opt into `cxx_cache = { source = "ccache-linux", mode = "plain" }`.
  Upgrade recipe readers before activation. The activation check requires
  recipe schema 6 or later on every live builder, including those for other
  platforms. Review-only runs need compatible readers on the selected builders.
  The named source pins a ccache distribution with one top-level directory.
  If staging or the tool probe fails the step uses its ordinary compiler.
  Foreground, remote, nightly, release and explicit `--cold` runs bypass this cache.

  All steps in a build share one 32 GB limit under `$HGL_AI_BUILD_DIR/ccache`,
  even when they use different tool archives. Repository and mode namespaces
  separate their objects. Each build starts fresh, including in a warm slot.

  A native lane also keeps up to `[builder] cxx_cache_gib` GiB of seeds and
  candidates (default 96, zero disables reads and collection). After all
  selected cache steps pass, the supervisor moves the build's cache out of
  the job and records the pre-step tree. It rejects links, special files
  and caches that ccache trimmed during the build. On macOS, steps with
  tracked profiles drain before publication. With session cleanup alone,
  the supervisor makes private APFS clones of the checked files so an
  open writer cannot change them. If cloning fails it skips publication.
  Only active-recipe builds qualify. A worktree or `--recipe-rev` run,
  including a review import, cannot contribute a candidate.
  A cache the supervisor does not take stays in the job for ordinary slot cleanup.
  If a passing v3 build's cache was to be saved and could not be, the summary says
  `C++ cache not saved: <reason>`. In v2, publication errors are logged.

  Before steps start, the supervisor fetches forge `main` through the lane's
  checkout transport. A matching tree on its first-parent history advances
  the seed only to a newer commit. The step summary names the selected
  seed even if all compiler calls bypass ccache.
  ccache reads this seed through its read-only file backend and stores hits
  in the fresh cache too. A failed lookup leaves ordinary compilation available.
  Eviction starts with the oldest candidates and skips all active readers.

  The supervisor keeps the store across lane takeovers. A v3 builder has it at
  `<work_root>/.builder/cxx-store`, beside the checkouts, since a rename into it
  crosses no mount there (hgl-ai#6257). It empties the former `cxx-store` in its
  own root. An
  incompatible index starts empty. An unindexed entry that is still in
  use or cannot be removed consumes the whole collection budget until a
  sweep reclaims it. Existing seeds remain readable. A profiled macOS step
  gets read-only access to its selected seed's `cache` directory alone,
  outside its work and cache grants. Each publication uses a fresh random
  directory name so a surviving process's grant cannot reach a later cache.
  On native Linux, steps run as the store owner, so another change's step
  can write the store as it can the SDK prefix (hgl-ai#2175).

  CMake uses `CMAKE_CXX_COMPILER_LAUNCHER`. Add `direct = true` for drivers
  invoking the step's `CXX` directly. GCC keys also cover the resolved
  front end and assembler.
  Subprogram overrides and precompiled header consumers bypass the cache.
  The launcher preserves semantic paths and the compiler's exit status.
  A step reports hits over cacheable calls alongside the uncacheable count,
  including bypassed objects, independently of Cargo freshness.
  When the log reconciles, `cxx_cache.breakdown` splits that count into
  `explicit_pch`, `implicit_pch`, `other_bypass` and the `ccache` remainder.
  Explicit requests include `-include-pch`, a forced PCH file or the compiler
  recipe's `-Winvalid-pch` with `-include`. They do not prove a PCH loaded.
  Only a positive GCC preprocessing marker counts as implicit. A plain forced
  include or inconclusive probe counts as another bypass. Opaque arguments
  such as response files leave the breakdown unknown and keep the aggregate
  counts. Missing breakdowns are unknown, including on older summaries.
  No compiler arguments or paths are reported in these counts.
- Steps see `HGL_AI_BUILD_ID`, `HGL_AI_SRC`, `HGL_AI_BUILD_DIR` (CMake trees go there),
  `CARGO_TARGET_DIR` and `TMPDIR`. Local task runs reuse one Cargo target and intermediate
  directory per checkout path and selected toolchain, across commits and dirty edits.
  Cargo fingerprints source changes and locks outputs shared by concurrent runs. Local
  Cargo outputs live under `--build-dir` (by default the task build directory). Values in
  `env` expand `$VAR` from these variables. Each selected step gets its own
  `TMPDIR` on the execution host (also `TMP` and `TEMP` on Windows). Steps
  that exchange files should use an explicit path under `HGL_AI_BUILD_DIR`.
- A step's optional `cargo_group` names a portable lowercase path component. The
  default group retains the existing Cargo paths. Each other group gets its own
  `target` and `intermediates` under `groups/<name>/`, including in a warm slot.
  Steps in the same group take turns. A consumer of another step's build outputs
  also needs a dependency on its producer.
- The hgl-ai workspace test step logs libtest case names. When Cargo reuses a test
  executable it compares one reused harness's test list with a cold build, and fails
  on a difference.
- Set `parallel_safe = true` only after checking shared outputs and declaring
  step dependencies. A selected step without this opt-in runs alone in recipe
  order. Native Linux and profiled macOS pools run up to eight opted-in steps per build,
  one per Cargo group, as their prerequisites pass. `[builder.parallel_revisions]`
  is accepted for compatibility and no longer controls overlap. Deploy updated
  recipe readers before importing the new fields.
- The hgl-ai recipe separates outputs as follows.
  - `test`, `clippy`, `web` and `fmt` use distinct groups. Formatting reads
    sources. Web installs and builds in step scratch and only compares tracked
    dist. Scans share `checks`. The filtered role image builds in `role-image`.
  - Integration invocations in the default group share Cargo fingerprints,
    including forge and CLI tests. Hub steps keep their own group. Each command
    builds its own targets with the requested features and filters. No
    command needs an earlier step's output. Live fixtures keep private servers,
    ports, accounts and stores. Only `build_cli` redirects both Cargo directories
    to the ignored checkout target. Both layouts run every `build_cli` case.
  - Only the musl step writes the release directory. No other step consumes it.
    All steps retain their individual names for `--steps`.
  - `v3` and `v3-hub` gate v3 (`contracts/`, `kit/`, `units/`), for pull requests
    only, by `ci/v3-gate.sh` in each package's own directory: format, clippy and the
    unit tier (hgl-ai#2382, `units/README.md`).
  - `v3-integration`, `v3-hub-integration` and `v3-landing-integration` run v3's
    integration tier on nightly and release builds, or for one head with
    `hgl-ai build run --platform linux --steps v3-integration --head SHA`
    (hgl-ai#3362). `v3-pack` runs each unit's `tests.toml` on its pack, with no checkout,
    as v3's tester does (hgl-ai#3712). `v3-gate-integration` proves `ci/v3-gate.sh` on the same builds
    (`ci/v3-gate-test.sh`, hgl-ai#3591). No other step names v3's paths.
    The gate keeps each target's pass under `HGL_AI_BUILD_DIR`. A retry in the same
    build, at the same tree and base, runs only the targets without one, and the file
    checks. The step passes only when every target has passed (hgl-ai#3322).
    `HGL_AI_V3_AT_ONCE` (default 4) is how many targets run side by side. The targets of
    a step share its Cargo outputs, so their builds take turns and their tests overlap,
    each with `HGL_AI_V3_TEST_SHARE` percent (default 50) of the step's test threads.
    Both are 1 to 100. `HGL_AI_V3_RELEASE_OPT` (0 to 3, default 0) is the optimisation
    level of the units' release builds, which the gate does not run.
    `HGL_AI_V3_TEST_SILENCE_SECONDS` (default 300, 0 for no limit) is how long one test
    program may write nothing. `ci/v3-silence.rs`, as Cargo's runner, then stops it and
    what it started. That fails its unit as `<unit>: test <name>`, and the other units
    still run. The name is from libtest's output, which names a running test at once with
    one test thread and after 60 seconds with more: a lower limit may name the program
    alone. Doc tests have no such limit: with a runner, rustdoc runs all merged examples
    in one process, and one that exits 0 hides the rest (hgl-ai#3583). All four are set in each step's `env`: a new recipe revision changes them for
    the next build. The log names the figures in force. A bad value gives the default.
    The two steps have a group each, so they overlap too.
- `artifacts` are copied to `<log dir>/artifacts/<step>/`; `junit` and `catch2` read the
  `.xml` ones (else the log). `lines` takes `patterns = { error = [...], warning = [...] }`
  with named groups `file`, `line`, `col`, `code`, `message`.
- Stored as written (comments kept) in `HGL_BUILD/recipe.<repo>`, history 64:
  `recipe show [--rev N]`, `recipe history`. `recipes/` in this repository holds the
  first ones. A repository's recipe is a file in its own `recipes/` directory (the drafts
  for others start in this repository's), changed by pull request. The dedicated
  lander imports changed `recipes/<repo>.toml` from the merge commit when its
  content is still on main. The landed note gives the active revision. A landing hook
  with the lander or admin hub credential can invoke the same commit-scoped activation
  directly with `hgl-ai build recipe activate <SOURCE_REPO> <MERGE_SHA> [--json]` (printing
  each `recipe.<target> revision <rev>` and commit SHA, or `unchanged`). Admins can import
  explicitly with `hgl-ai build recipe import FILE`. Activation, import and `recipe edit`
  check the original TOML fields against every live builder's reader schema.
  `builder list` shows the binary version. New heartbeats also report `recipe_schema`
  so development builds sharing a version can advertise different readers. For older
  heartbeats the version determines the schema. Unreported versions use the
  2026.12.8 schema. The `flakes` table and step fields `parallel_safe`, `memory_per_job_mib`
  and `job_budget_mib` first ship in 2026.12.9. `min_jobs` needs reader schema 9. Builders parse even default values and
  steps for other platforms. Upgrade the named
  builders first. This check covers builders only. The lander, the coordinator and
  every other `hgl-ai` that reads the recipe parse it strictly too, and a landing
  parses it before this check. Land a new field's support first, deploy it to the
  lander and coordinator, then land the first recipe that uses it (hgl-ai#3076). A refused edit prints the saved draft path for correction or import.
  `--allow-old-readers` overrides only this check and prints a warning.
  Activation and import also check every applicable step's `tool:` needs against every live
  builder's probe and name each
  confirmed missing tool, builder, step and platform install command (`apt`, `brew` or
  `choco`). Builders probe configured toolchains and tools required by active recipes
  for their platform. The heartbeat refreshes the probe after an activation. Tools absent
  from both advertised results are unprobed, including omissions on older builders, and
  allow activation.
  Retired, stale awake and power-expired records do not block; sleeping lanes within grace
  still count.
  Every changed pending recipe is checked before the first write. If a live builder
  cannot read a field or reports a required tool missing, `gh land` leaves all
  recipes at their previous revisions. The landing finishes and its `landed` notes
  and comment name each deferred recipe and the reason. Upgrade the builders or
  install the tools, run `hgl-ai build recipe activate <SOURCE_REPO> <MERGE_SHA>`
  and confirm with `hgl-ai build recipe check`. No landing retry is needed.
  Forge read, parse and compare-and-set failures still leave the landing `PARTIAL`.
  A refusal on retry also keeps the landing `PARTIAL` if recipe writes have
  started or an older landing record cannot rule them out. Fix the builder
  and retry the landing to finish the set.
  Standalone activation and import still refuse incompatible recipes. The `--allow-missing`
  override accepts missing tools with a warning. Confirming identical active
  bytes does not re-gate a landing retry after either override. Review imports do not activate and
  need no override. `builder list` and `doctor`
  report tools missing for active recipes per builder. `hgl-ai build recipe check [REPO] [--json]`
  compares active hub recipes against `recipes/<repo>.toml` pinned at `main` via the forge
  port (exiting `0` when all match and `1` on drift or missing files, naming the `main`
  commit SHA); active-hub `hgl-ai build run` invocations also run a best-effort fail-open
  drift check and warn on stderr if the active recipe differs from `main`. Seats read recipes
  and runs; builders keep `run.*`, with queued records still written by the coordinator/lander paths.

  Recipe reads use each source repository's working `[forge]` profile and its
  `[github.profile_tokens]` entry. `build recipe check` reads `HGL_AI_RECIPE_SOURCE_CONFIG`
  when set, else `/etc/hgl-ai/recipe-source.toml` when readable. During migration, set
  `HGL_AI_RECIPE_SOURCE_CONFIG` to the same config file for the drift check and landing hook, with the fleet repo
  list, working profiles and their read token files. `doctor` recipe rows and build
  advisories also use this override. Hub access uses the command's normal config.
  Activation fails if it cannot verify the merge and its first parent on the selected source.

- **BUILD-3 — Who writes them.** The build agent (`docs/roles.md` ROLE-8, proposed)
  proposes recipe changes as pull requests, provisions toolchains and SDKs on hosts, and
  diagnoses failures of the build itself. It never changes the code under build. Until it
  exists, a build that is *not run* goes to the controller.

## 2. Running a build

- **BUILD-4 — One command.** `hgl-ai build run REPO [--steps …] [--platform P]` runs the
  recipe in the current task's worktree, each step under its cap, the full log kept in the
  task directory. It prints a **summary** and writes it as JSON:
  - step status, wall time, CPU time, peak memory and skip reason. For pooled
    steps, `jobs` gives the dispatch grant and `cmake_jobs` a smaller explicit
    CMake limit when present. `cache` reports Cargo artifact freshness only.
    A hit can still require native compilation inside tests.
  - counts of passed, failed and skipped steps;
  - the first errors, deduplicated, each with file, line, code and message (at most 20);
  - failing tests with their assertion or panic message (at most 20), and counts of passed,
    failed and skipped;
  - warnings counted by kind;
  - the byte ranges of each error, for reading more.

  An agent reads the summary, not the log. The summary is bounded (at most 4 KiB of text;
  `summary.json` keeps 200 errors and failures). Steps run in recipe order; the first that
  does not pass skips the rest unless an iteration uses `--keep-going` (BUILD-15). Logs go to
  `$HGL_AI_TASK_DIR/build-logs/<id>/<step>.log` (stdout and stderr together), with
  `status.json` and `summary.json`; `hgl-ai build log ID STEP --bytes A-B` prints a range.
  On the build host it also finds retained logs in other task directories under the
  configured work root. Use `--log-dir` for logs saved elsewhere.
  The JSON summary and build receipt include `tree`, the 40-hex root tree ID of
  `checkout_sha` after any merge and before the steps run. For dirty local builds,
  it identifies the committed tree. Older summaries and runs without a checkout
  may omit it. A builder job's summary has `slot`: `warm` when it built in a slot
  its change kept on that builder, `cold` when it started from scratch; the text says
  which (hgl-ai#1065, hgl-ai#1066).
  Shared summaries omit host-local log paths; local status files retain them.
  A builder retry keeps its build ID. `attempt` numbers executions from 1.
  While waiting to retry, the run stays `running` with the interrupted steps
  and their attempt's `ended_at`. The next execution moves them into
  `previous_attempts` (last two, up to 256 steps each on the hub). Only the
  current steps count toward the result. Read an earlier log with
  `hgl-ai build log ID attempt-N/STEP`. Plain `STEP` selects the current log.
  For a plain request the CLI sends the hub's attempt number when available.
  Until the builder saves a matching status, it replies `build log is unavailable`.
  Older clients omit the number and older servers ignore it. In either case
  a plain request can still return the previous attempt's log.
  On a move, the destination continues the numbering. Each earlier attempt
  names the builder that serves its logs. The original builder keeps its
  local index until the logs are pruned.
  A failed step gets one retry before dependency and fail-fast decisions, on
  the same builder in the same checkout under the same caps. Time or memory
  limits, stops and unavailable steps get no retry. Before a gate retry,
  the worker checks the index and tracked files against the recorded tree,
  using a fresh Git index for the files. If verification fails, the first
  failure stands. The check shares the retry's time limit. Steps can run
  concurrently in the writable checkout. Unchanged artifacts from the first
  attempt stay with that attempt. A recovered step passes as `flaky`. The verdict names
  up to two flaky and two other retried steps and counts the rest. The summary
  keeps the failure in `first_attempt`, combines resource use, reports the first
  attempt's `cache` and counts diagnostics and tests from the final attempt. Read the earlier log with
  `hgl-ai build log ID STEP@first` and the final one with `STEP`.
  A local run compares the checkout's `origin` repository with the repository the
  build is for and the one its recipe names. A checkout of another repository is
  `not-run` before any step, naming both, so a missing manifest is not recorded as
  the recipe repository's failure (hgl-ai#887).
  Exit status 0 pass, 1 fail, 3 not run. Build ids are `YYYYMMDD-HHMMSS-xxxxxx` (UTC).
  To test a proposed step, run `hgl-ai build recipe import --review FILE`.
  An implementor on an enabled macOS bridge runs this in the assigned task turn,
  after pushing and opening the Forge PR. Pass `recipes/<repo>.toml` from its current
  head. The bridge checks the signed handoff, open PR head and exact file bytes.
  An admin, the lander or the controller can also stage a file directly. With no
  checkout, `hgl-ai build recipe import --review --repo REPO --pr N --head SHA` reads
  `recipes/<repo>.toml` from the forge at SHA (hgl-ai#1550). When PR N is in another
  repository, pass `--source-repo SOURCE` (hgl-ai#1659). Both names must be configured.
  SHA is the full head of open PR N in the source repository, or an earlier commit of
  its branch that the source's `main` lacks. A controller, lander or
  admin credential stores it directly. A seat credential, such as the controller's
  tree-less turn, hands it to the landing helper (`landing_via_sudo`). In a controller
  turn the authenticated bridge supplies the seat, checks the host install profile
  and invokes the helper outside the turn's sandbox. Upgrade the bridge with the CLI.
  If staging reports an indeterminate outcome, check the review revisions for the
  importing seat, target repository, source repository, PR and full head before
  retrying. A lost reply can follow a successful write.
  Activation stays with `build recipe activate` after the merge. The command
  returns a revision in `review-recipe.<repo>`, whose first line records the importing
  seat (`# imported-by: SEAT`). A revision read from a commit records its full head on
  the next line (`# head: SHA`), and the PR after it when one was named (`# pr: N`).
  A cross-repository import adds `source-repo: SOURCE` to the first line.
  `build recipe show --json` gives `head`, `pr`, and `source_repo`. When `source_repo` is
  null and `pr` is present, the PR belongs to `repo`. From the review checkout, run
  `hgl-ai build run REPO --recipe-rev REV --steps STEP`. Add `--platform P --head SHA
  --base BASE_SHA` to have a builder prepare the merge; no checkout is needed then.
  Explicit revision selection runs the named steps even if their path filters would
  skip them. Without `--steps` it names every step the revision has for the platform
  (hgl-ai#1550). The summary records
  the checkout SHA, imported revision and step results. Use `build recipe show REPO
  --rev REV` to inspect the import. An absent step reports `not-run` with
  `not_run_cause: "invalid-request"`: the requester's error, which build watch leaves
  out of triage. A valid step blocked by a missing need stays a `not-run` step.
  Gate jobs always read the current `recipe.<repo>` and refuse pinned revisions.

- **BUILD-5 — Detached.** `--detach` returns a build id at once; `hgl-ai build status ID`
  and `hgl-ai build wait ID` report progress and the summary. A long build costs an agent no
  tokens while it runs. Inside an agent turn a local `--detach` is refused (the bridge
  ends the turn's processes with it): `--platform P --detach` hands it to a builder.
  A `--platform P` request inside a turn returns once the builder records the job
  or JetStream confirms a new submission during drain. The builder notifies that seat and
  its receipt resumes the existing task session with a rendered summary. Outside a turn the
  existing waiting behavior is unchanged.
- **BUILD-6 — Elsewhere.** `--platform macos` (or `windows`) sends the build to a host of
  that platform through the bus (a `build` job); the builder service there runs it and
  returns the summary as a `receipt`. The agent's own host need not have that platform.
  - Base at admission (hgl-ai#2497). A pushed request with no `--base` that names a
    pull request or is built off the default branch merges onto the default branch's
    head, read from `origin` when the request is admitted; it prints `base: main <sha>
    (defaulted)` and the job carries that commit, so any builder selects its steps by
    path. Gate, named-step (`--recipe-rev` too), full, measurement and worktree jobs
    keep theirs.
    `--base none` builds with no base on purpose (every step runs); a seat's pull-request
    build is then refused (hgl-ai#2471). A pull-request request whose default head cannot
    be read is refused instead of running unselected.
  - `--platform auto` selects across platforms for iteration and pre-Ready checks
    (hgl-ai#1657). The plan must include a runnable step, support all requested
    names and have no known missing tool or required SDK. Ready builders
    take priority. Within that set, prefer those advertising all possible
    SDKs, then those covering the required keys, then older builders that
    report no keys. Within each group the lowest fraction of slots committed
    wins. A warm slot breaks ties. With no free slot, prefer an active queue to a
    draining one. A named platform limits the search to that platform.
    `--builder LABEL` pins a job. Landing still requires each configured platform.
  - Builders advertise in `HGL_HOSTS/builder.<label>` (platform, reachable, active,
    draining or retired, busy of slots, free disk, tool versions). The gate picks a ready
    one (it can start the job now), the one holding the change's build slot first, then the
    least busy (`--builder LABEL` to choose); with none ready, the job queues: the holder
    first, and an unreachable one holds the job until it is back. If no active builder can
    serve the job, a draining builder queues it until resume. The gate follows that same
    request through the drain and handover. A job no ready builder holds the slot of builds
    cold, and its summary says so. A gate counts the jobs a builder has been sent and not
    finished against its slots, as the heartbeat's busy counts only running ones
    (hgl-ai#1928). The sender and the gate say why a builder was chosen: explicit choice,
    free capacity or queue fallback, its load, and the slot holder.
  - The coordinator checks queued jobs on its recovery pass (hgl-ai#1931).
    It considers landing gates first, then Ready and ahead gates, then ordinary
    jobs, in publication order within each class. After five minutes on a lane,
    a queued gate can move even if its rank fits the advertised free slots.
    A shutdown retry ages from the recorded requeue. A replacement gets
    five minutes from its JetStream publication, including after recovery.
    A peer starting held jobs can still accept work in its remaining slots.
    A free peer of the same platform must meet the recipe,
    SDK, tool and projected-base constraints. The coordinator leaves shared
    admission ranks together. Explicit pins, host-local snapshots and unmarked
    older CLI requests stay on their builder.
    The coordinator verifies the original delivery and saves the replacement
    envelope with the source revision and sequence in `HGL_STATE/reoffer.pending`.
    It then compares and sets the queued
    `run.<id>`. A start or cancellation that won the revision ends the attempt.
    A winning move fences the original delivery in that same write. Recovery
    copies the fence to `moved.build.<id>` and publishes the verified job
    once with the same ID, notification, reply address, original enqueue time
    and gate context even if the source note has expired. The destination
    checks drain at claim as usual. If it
    fills or drains, a later pass can move the still-queued job again.
    `reoffered_from` explains a capacity move in the summary, the build list
    and the console. The build list, builder list, fleet health and console
    show queue depth by platform. Each queued ID counts once, including
    requests awaiting intake. `builder list --json` reports `platform_queued`
    on each row. Fleet health reports each build queued over 15 minutes,
    including requests awaiting intake. It requires an outstanding delivery
    or a committed handoff with a matching recovery record. A move keeps
    the same incident and wait.
  - Builders also advertise their `[builder.sdk]` key names, not paths (hgl-ai#1690;
    `builder list` shows them and the installed SDK tags at the last probe).
    The sender, `build compare` and the gate place a job only
    on a builder whose keys cover the `sdk:` needs of the steps the builder will run: its
    step selection, its trigger's `on` exclusions and the steps a running step needs. A
    gate build's path-filtered steps may be skipped by the change, which the sender cannot
    compare: their keys only prefer a builder, never refuse one, and a ready builder comes
    before that preference. Gate requests use an older builder that reports no
    keys only when none advertises them. With none, the request is
    refused at submit time naming the missing key. A build that
    still does not run for a missing SDK during preparation or on any step
    gets one retry from the gate or a waiting `build run --platform` without
    `--builder`. A detached or in-turn request gets the not-run receipt.
    The new builder must advertise every SDK key the selected steps need.
    Without step results it must cover every SDK the plan could select.
    If a read-only cache lacks the tag selected at checkout, the retry stays
    on a peer that advertises the tag or provisioning. The gate records
    the retry with its request, so the retry's own missing SDK is the verdict for any gate
    client, and acts on a not-run only once its final summary is written. Without that
    summary (its builder gone, or its record), the retry needs every key the job may need,
    and a spent retry is the verdict. `--cold` explicitly requests a fresh checkout and outputs,
  preserving the change's warm slot; it does not prefer the builder holding that slot. Cold
  jobs carry job format version 2, which an older builder rejects rather than silently
  building warm (hgl-ai#1066).
  A worktree job (`worktree`, hgl-ai#1321) builds a commit object made of a role's
  worktree as it stands: on no branch and not on `origin`, read by the local builder from
  `source`, the absolute path of a git directory or a `.bundle` file on that host (no `..`,
  no link on the path, no option or remote form). Git only reads the source and writes the
  object into the builder's clone, so the requester's worktree, index and refs are
  untouched; a builder of another OS user needs only read access to the source (git
  `upload-pack` applies no `safe.directory` check). It builds in the change's slot like any job, and never gives
  a verdict: `verdict` and `full` are refused, no `HGL_VERDICTS` key is written, and the
  summary says `worktree` (text `+worktree`). Worktree jobs use version 3 by default.
  Pinned worktree reviews use version 4 to carry the full trigger separately
  from the task number so older builders refuse an unsupported trigger.
  In a bridge turn, a plain `build run` on a clean task checkout whose HEAD
  matches an origin tracking ref uses `--platform auto`. Local-only options,
  including `--dir`, keep the existing local behavior. For local edits and
  unpushed changes the default is a foreground run in the turn. The seat
  waits for that summary. Local builds bypass
  builder admission and need no snapshot directory. A dirty local checkout
  has no verified tested tree.
  Only the host opted into the worktree trial with `[builder] worktree = true`
  submits a snapshot to the builder labelled `cfg.host`. The seat receives the
  recorded id and the receipt resumes the task. Explicit `--platform` requests
  use the builder queue independently of the trial.
  Each bridge reports its default in the host record's `seat_builds` field
  (hgl-ai#1797). `builder` returns after submission and `foreground` holds the
  turn. The controller prompt lists every host with seats on the
  `Seat builds: HOST MODE, ...` line, using `unreported` for an older bridge.
  When the host has a registered builder, a whole-recipe foreground run in
  an implementor's turn prints the reminder that the build holds the turn.
  Production submission uses a temporary index for `read-tree`, `add -A`,
  `write-tree` and `commit-tree -p HEAD`, then exports through a temporary repository into
  `<snapshot_dir>/<build-id>.bundle` (`[builder] snapshot_dir`, default
  `<work_root>/snapshots`; hgl-ai#1926). It changes no worktree file, real index or ref.
  Every newly created staging parent, including an absent work root, is made mode 0755;
  the staging directory is traversable and the published bundle mode 0444 regardless of the
  seat's umask. The builder fetches it read-only and removes that exact bundle on a terminal
  outcome, retaining it across retries. A rejected submission removes the
  bundle. After an uncertain acknowledgement the builder sweeps unused bundles
  a day after the notes retention period. Changed gitlinks and dirty submodules
  are refused. The builder verifies all checked-out pins recursively. Ordinary `request::send` does not write `HGL_BUILD/run.<id>`; the builder
  does (hgl-ai#1530). It takes the jobs in its inbox as they arrive, up to 64 beyond its
  running builds. It ranks held jobs in the same order as the coordinator.
  Identical waiting jobs share one place (BUILD-26).
  Each waiting job shows as `queued` with `queue_position` (1 next) and
  why it waits in `reason`, e.g. `3/3 slots busy` or, during a handover, `3/3 slots
  busy, 2 by outgoing PID N`; `build status` and `build list` show it, and the builder record's `waiting`
  (`builder list`: `queued N (why)`) counts them. A builder that stops, retires, hands over
  or sleeps returns the jobs it has not started to its inbox. A job the hub still counts as
  handed out that no process of the lane holds (one a former process took and did not
  return) is older than any job taken since: nothing newer starts until it comes back,
  at most its `ack_wait` later (`waiting for N earlier jobs a former builder process took
  to come back`). It pulls for it even with its queue full, handing the newest held job
  back for a second each time so the queue stays at its limit, and a process stops
  counting a finished job as its own before acknowledging it. The hub is read before the
  lane counts its own, from a fresh scan of its run registry (never the heartbeat's
  cached count); a read or scan that fails makes it wait. Only run files marked
  `# released before ack` count. An older builder acknowledges a job before it releases
  the run, so while any of its runs is live nothing starts (`waiting for N jobs of an
  older builder process to end`): during the handover that upgrades to this version the
  incoming builder waits for the old builder's running jobs to end. A run file that
  cannot be read makes it wait too. A job it handed back that is older than every job it
  holds starts first, once pulled again; one that ages out of the notes stream (14 days)
  meanwhile is never handed out again, and is forgotten, not waited for. Nothing whose
  delivery has aged out counts as the lane's own: a run outlives its delivery, and its
  credit would hide an older job (run files name their delivery's stream sequence).
  Each retained sequence counts once across held, handed-back and running jobs.
  A redelivery during a run goes back without a second credit. After release, a
  final job can replay publication without credit or a queue position because its ACK
  may arrive late. The builder keeps the saved result through publication of
  both the reply and any turn notification so redelivery can finish either.
  If the summary save fails, publication continues from memory. Without a local
  result on restart, the builder checks each recipient by delivery for both
  final and trimmed runs. If the builder crashed before the first receipt,
  it can send both from the verified `completion.<delivery>` for that job.
  A matching builder receipt can supply the missing copy. On an NKey hub it
  must be builder-protected or signed by this builder. Shared-token hubs retain
  ordinary receipt compatibility. This relay writes no run, verdict or event.
  A refused reply does not prevent sending the notification. If a retained
  receipt fails verification, the builder records that loss and can still send
  the other receipt from a verified completion. Transport failures remain
  retryable regardless of earlier handovers or queue returns.
  Without a usable copy or on permanent refusal, the builder logs the loss,
  records the latest one in `HGL_BUILD/completion.loss.<label>` when available
  and terminates the delivery so younger jobs can start. The builder releases
  saved logs for pruning after the hub confirms acknowledgement or termination.
  The bound: the builder inbox hands out at most H + slots + 4 jobs unacknowledged (H = its held limit,
  64; held, running, handed back and held elsewhere alike), set on the durable as
  `max_ack_pending`, so the lane holds at most H and remembers at most that many handed
  back, whatever the backlog; the rest wait in the inbox, and a job handed back still
  comes back at the cap. A durable that had more handed out when the lane opened (a
  former, higher cap) hands out nothing new until it is below the cap; the lane remembers
  at most that inherited count, which only shrinks. It cannot remember fewer: a job the
  hub counts and the lane cannot account for keeps the oldest waiting. An inbox read
  never drops what it took: it bounds itself and
  returns those jobs on a stall or an error. `build run --platform P
  --detach`, and a remote or worktree build inside a turn, normally wait up to 60 s
  for a run record. During drain a fresh JetStream publish acknowledgement returns
  the job ID even when all 64 places are taken. Its position appears in `build status`
  once the lane pulls it. The coordinator/lander comparison path still records
  its queued run before sending.
  A builder job's `queued_ms` measures the wait from dispatch or the latest
  requeue to this start. The hub's transition back to queued establishes
  the retry time even when an older builder kept the previous start stamp.
  Trimmed history gives a lower bound. An unknown wait is omitted.
  The builder record's `queue` and `hgl-ai builder list` show the last, mean and
  longest wait of the last 32 measured starts.
  - The job is a `build` note to `builder-<label>` at the exact head (optionally `--base`
    to merge onto). The builder checks it out in the change's build slot (below), or under
    `<work_root>/builder/jobs/` without one, from its clone in `clones/<repo>`
    (submodules too), runs the recipe, and removes the checkout, or a slot's `build`
    and `tmp` (cleanup is part of done). One build at a time unless `[builder] concurrency = N`.
    On a native builder, `[builder] step_memory_gib` enables the step pool and
    bounds its size. Linux admission reads `MemAvailable` less `step_reserve_gib`
    (default 24 GiB). On macOS the pool is at most physical memory less
    `step_reserve_gib` (default an eighth of it), so a build-only Mac can set a
    small reserve. Before launch the builder reserves the larger of
    the job count times `memory_per_job_mib` and the highest of the last
    `step_peak_runs` (default 10) passing peaks for this repository and step on the lane,
    the runs that completed last, plus
    `step_peak_margin_percent` (default 10%). The history term stops at the
    enforced step cap. On Linux the lane's builder processes on a host share
    these peaks in `.peaks`, beside the pool's ledger, so a running builder uses
    what the other measured during a handover (hgl-ai#3149). Without either estimate it
    reserves the step's kill limit, `memcap_gb`. Once it runs, the pool charges
    a step its live cgroup RSS. The growth it still expects is how far the
    reservation exceeds the most RSS seen in its slice so far (hgl-ai#2904).
    `MemAvailable` less the reserve stays the safety limit: it expects regrowth
    up to the whole reservation, since a step past one peak can reach another
    while a competing grant runs or a retry relaunches. On Linux the pool and
    `MemAvailable` each hold back `step_growth_percent` (0 to 100, default 25,
    rounded up) of that growth summed over the running steps, and at least
    `step_growth_largest_percent` (default 100) of the largest growth of one
    step (hgl-ai#3066). An RSS rise seen since the
    `MemAvailable` sample is already in use and counts whole. Peaks are short and rarely
    coincide: on a full builder the steps together grew by 8% of the sum at the
    median and 21% at p90. 100 holds all of it, 0 only the largest. Every figure here is a
    setting that the running builder reads again
    ([Admission figures](#admission-figures)). A step without both RSS reads
    around the `MemAvailable` sample (no slice yet, or a failed read) gets no RSS credit and no peak discount: both pay
    the larger of its reservation, the most it was seen to hold and any read
    that succeeded, which also counts toward that most. Admission
    reads local and peer RSS before and after `MemAvailable`.
    Smaller requests may pass a blocked step until it has waited
    `step_backfill_seconds` (default 120). After that only a step asking
    `step_small_mib` (default 1024) or less may, while the request does not fit
    and the steps that passed one this way hold at most `step_small_total_mib`
    (default 4096) together, both builders' counted (hgl-ai#3150). The waiting
    steps of both builders form one line by the time they joined, each sized for
    the memory and cores free at that check. An earlier step that could start
    goes first: any step of the same builder, and the other builder's once past
    its bound. A step never passes a protected request ahead of one that could
    start, in either builder and within its bound too. If a sibling takes its Cargo
    group or the build's last worker slot, the step leaves the pool queue.
    It rejoins at the tail when eligible again, retaining time already
    spent waiting toward the backfill bound. Other ready steps keep
    their positions and deadlines.
    While a running build's first ready step waits, its record's `admission`
    names the step, what holds it (`memory-pool`, `mem-available`,
    `backfill`, or `paused` during a handover, a peer's whole-pool hold or a
    cleanup), its request, the
    pool's size, charged and resident bytes, what `MemAvailable` allows, and
    the idle cores, which size jobs but never hold a step. A figure the check
    did not measure is left out and the line says so: a failed gate or
    sample, no `MemAvailable` reading (macOS gives the pool limit), idle cores
    before the first tick delta or from a fixed CPU share, or steps whose RSS
    was not read. A peer's protective whole-pool remainder counts as neither a
    step nor usage.
    `build status` shows it as a `waiting:` line. The record is rewritten when
    the step or reason changes, or a figure moves by 4 GiB. A record that is no
    longer running (finished, cancelled, or stopped by orphan recovery) and a
    recovered checkpoint carry no wait.
    A minimum charge above the pool maximum yields `not-run`.
    Launched steps report `start_offset_ms` from build start. For Windows
    payloads sent on stdin, both offset and duration start at the bootstrap
    acknowledgement. A missing acknowledgement leaves no offset. Pooled steps
    also report `admission_wait_ms`, summed over eligible capacity waits,
    including time acquiring the pool lock before joining the queue.
    A host OOM below the step limit stops the build as `not-run` with
    reason `host out of memory`. A recorded OOM kill needs local OOM evidence
    in the scope or step slice to count as a cap failure. A handled nested
    cap failure leaves a successful step intact. If a failed step lost its
    scope victim report, nested pressure alone cannot rule out a host OOM.
    Doctor warns on host OOM in the past 24 hours. The daily table includes
    the count and median admission wait from retained builder runs.
    A missing admission report leaves the PR table available.
    Queries select the last publication by header with five
    minutes for final publication after the window. Older single-account
    readers use submission IDs with a day of carry-in. Both filter on the
    actual completion timestamp. The daily report marks these metrics
    incomplete since delayed publications and long runs can escape the scan.
    During handover the incoming builder takes jobs up to `concurrency` less
    the outgoing builder's running builds (hgl-ai#1530). A profiled macOS
    lane queues jobs until a fresh run registry scan shows that all outgoing
    builds have drained. An older process could otherwise reuse a dead
    peer's reservation without checking its profile records. The pools publish
    reserved bytes in `logs/<label>.live/.pool.<pid>.<n>` (held with `flock`).
    Matching `.usage.pool.<pid>.<n>` files let peers credit resident memory
    and count assigned jobs. Missing or inconsistent details give no credit.
    A pool worker updates these details after launch so registration cannot
    delay supervision. Each pool publishes its head's join time and backfill
    deadline in `.wait.pool.<pid>.<n>` on the host monotonic clock. Later
    requests with earlier deadlines publish their own pairs alongside it
    in `.deadlines.pool.<pid>.<n>`. A leading newline in the head file marks
    this requirement. The writer truncates the head and writes the marker,
    then the supplemental file, then the head pair. Readers wait on a partial
    head. Older builders read only the pair and write it without the marker,
    so a reused path cannot claim a previous writer's supplemental file.
    `.asks.pool.<pid>.<n>` lists every waiting step with its times and what
    sizes it (hgl-ai#3150). The writer removes it first and writes it last. When
    it is missing, partial or of another head, as with an older builder, the size
    is unknown and a request past its bound pauses the other builder's grants.
    While outgoing steps drain, the ledger wake retries failed queue updates.
    The ledger fails closed: each check and write is made under the registry's
    `.gate`, a reservation counts only once written, and a gate, directory, read or
    parse error, or a held file with no byte count, admits no step until it clears. A
    record is the count and a newline, written last, so a write that stops part way is
    never read as a smaller count. A pool whose last write failed rewrites its own
    record first, under the gate, before it reads the others', so two torn pools recover. An
    idle pool does the same each heartbeat, so a peer is not stopped on a record its owner
    tore and left.
    On Linux each recorded slice covers nested scopes and stays charged
    until its subtree is empty. A pooled macOS daemon with `--require-seatbelt`
    first checks that two live profiles expose distinct process trees and
    readable RSS. If that probe fails the lane is serial and says why; each
    heartbeat with no profile cleanup pending probes again, after one
    heartbeat and then a doubling backoff up to `step_reprobe_heartbeats`
    (default 32, hgl-ai#2364). When it
    passes, builds that start afterwards run profiled, parallel steps; a build
    that ran a serial step stays serial to its end. `builder list` shows each
    local lane's step mode and reason from its record, without root. `doctor`
    reads the running daemon's current mode by PID and start token.
    With an older daemon it still verifies Seatbelt and reports that
    the serving mode is unavailable.
    A serial step on a lane that can profile takes its jobs from idle cores,
    bounded by its job estimate and budget; without profiles, a session keeps
    a fixed CPU share. If an estimated step's limit
    exceeds the serial pool and one job fits, it runs alone with its limit
    lowered to the pool size.

    Each macOS step gets a metadata-only rule for its launch record's lock.
    The watchdog checks that both files exist, verifies that the inherited
    profile allows metadata on the lock and denies it on the JSON record,
    samples the leader and matching workers, and signals workers by audit token.
    This includes workers that changed session or cleared their environment.
    The ledger holds the full step cap until the leader exits and a complete
    sweep finds no live worker, including after cancellation or a limit.
    Before opening the launch gate the daemon records the nonce, leader
    identity and cap. It reserves the entire pool against other builder
    processes before launch, so even a serial successor waits if a later
    cleanup update fails. Local steps still share the pool by cap.
    Admission checks every such record against live
    reservations under the pool gate. If a live peer's usage file is torn,
    a missing profile mapping pauses admission until repair. The sweep
    covers the builder UID. It pins every listed process and lists again
    until a listing holds only processes pinned before it, so a fork in
    another build is pinned in the next round rather than invalidating the
    census; an exit or PID reuse still can. While the step's leader runs, an
    incomplete process or RSS count is a lower bound: the memory cap applies
    to what it saw, and the step goes on. Only `step_census_seconds` since the
    step's start or its last complete count stops it (hgl-ai#3182). The first
    `step_census_retries` incomplete counts in a row are repeated after 50 ms,
    the next ones after the ordinary 500 ms. Once a stop has begun or the
    leader has exited, eight consecutive incomplete counts are a census abort.
    The affected build starts again in a fresh checkout after one more startup
    probe. It keeps parallel steps unless that probe fails, which makes the
    lane serial until a probe passes. A build that loses the count in both
    attempts ends `not-run` with that cause. Other builds finish
    their admitted steps under the original watchdogs. Until cleanup
    finishes, the lane reserves the rest of the pool against new grants,
    including from its successor. The step worker keeps signalling and
    checking the profile through handover. After a complete empty sweep
    it reaps the leader and retries record removal before releasing the
    reservation. The worker retries failed ledger updates through handover.
    The serving lane reports a published cleanup hold or an unreadable
    charged record as unreachable. If
    that persists, restore access to the original launch records so
    the worker can retry. An uncovered record, a known survivor past
    the KILL grace or a hard wait failure requires BUILD-19 takeover.
    Cargo, CMake and test jobs share idle cores from Darwin host CPU tick
    deltas across ready groups that fit in memory, bounded by the job
    estimate and step budget.
    Step CPU time comes from wait4 on its leader and includes the children
    the leader waited for.
    Local CLI, container and SSH builds also run sequentially.
    At dispatch Linux shares idle cores measured from host CPU counters
    over at least `step_cpu_sample_ms` (default 2 s) among ready groups. On
    both platforms the scheduler also samples on its ledger wake, each
    `step_poll_ms` (default 1 s), while steps run.
    The latest idle count caps the longer average so that a slow startup
    cannot hide a busy host. Dispatches within `step_cpu_burst_ms` (default
    250 ms) share that reading. Each grant stays fully charged until the latest
    sample starts at or after launch. If its start is older than those last two
    times together (1.25 s by default), all grants count. Each group gets at
    least `step_min_jobs` (default 2) jobs when memory allows. A job estimate
    limits `CARGO_BUILD_JOBS`, `CMAKE_BUILD_PARALLEL_LEVEL` and
    `RUST_TEST_THREADS` to what fits in free memory and the step limit.
    Set `job_budget_mib` below the limit to leave room for linkers and tests.
    A grant is fixed at launch and does not grow when other steps end. A step's
    `min_jobs` replaces that floor, so a long step launched on a busy host
    does not finish alone with two jobs (hgl-ai#3076). The operating system
    shares the cores while steps compete. Free memory and the job budget still
    bound the grant, which can then be lower. It needs `memory_per_job_mib` and
    must fit the job budget. A macOS lane without step profiles keeps its fixed
    share of the cores. The value is recipe data: change it by recipe revision.
    Smaller explicit environment settings still apply. Unpooled local runs
    honor explicit job budgets. Remote Cargo and libtest keep their defaults,
    with a concrete CMake budget for SDK scripts. The hgl-ai workspace runner
    divides the smaller of available CPUs, Cargo jobs and libtest threads
    among up to four simultaneous harnesses, at most eight threads each.
    Doctests run separately. The web step uses the thread limit for Vitest.
    One process takes a builder's jobs: it holds a `flock` on this host and the lease
    `HGL_LOCKS/builder.<label>` (holder `<host> pid <pid> (builder) id <host-id>`, taken
    over as PROTO-6 says) before it cleans, connects or takes a job; a second `builder
    run` refuses to start. The service hands over between two units on Linux and two
    LaunchDaemons on macOS (hgl-ai#1122, docs/install-profiles.md): the incoming builder
    (`--systemd-notify`, `--launchd-slot`) waits for the lock, the outgoing one gives up the lease and the lock on SIGHUP and finishes its
    builds. Each process holds its running builds in `logs/<label>.live/` and its cache
    slots with a `flock`, so neither cleans, evicts or reuses the other's. A lease lost, or not confirmed for half the bucket's
    `max_age`, or any lane that cannot serve, ends the whole service with an error, and
    the service manager restarts it. Checkouts and removals on one shared clone take
    turns.
  - The receipt (the summary JSON) goes to `r-<id>`, which the sender reads from the
    stream, and to `--notify SEAT`. Step logs and artifacts stay on the builder;
    `build log` requests up to 64 KiB of a summary-named file over the hub. The builder
    must be running and retain the run.
  - `hgl-ai builder drain|retire|resume LABEL` sets `HGL_STATE/builder.<label>`;
    `mode = drain` drains every builder. A drained lane records queued jobs and
    starts none. For binary deploys use `client install --builder-only --wait`
    directly. The A/B handover lets running jobs finish without a manual drain.
    A shutdown cancels running builds and returns
    their jobs to the inbox. A replaced binary does not: the builder takes no new job,
    lets the running ones finish and publish, then exits 75 and the service manager
    starts the new binary (hgl-ai#1136); a Linux builder with two units hands over to
    the other one instead (hgl-ai#1122). At startup and on the `builder-sweep` tick,
    the owner closes orphaned running or paused records as `stopped`. A sweep
    checks runs older than `[limits].turn_timeout`. Live jobs, saved builder results,
    and runs with inconclusive evidence stay on the hub. Builders telemetry
    omits the closed records. The builder also makes one pass over the leftover job
    directories and cache slots before taking jobs. Removal restores the owner's rights
    on read-only directories (hgl-ai#1707). A leftover it cannot remove stops no other
    job directory's removal, and does not
    hold the queue (hgl-ai#1250): the builder takes jobs, retries the pass each heartbeat
    beside them, keeping every job directory in use, and lends no slot until the cache
    is reconciled. Until the pass succeeds the record's `reason` (shown by `builder list`)
    says what is left. The requester can run `hgl-ai build cancel ID` on its
    own builder jobs. A controller or console hub credential can cancel any job.
    Select it for the command with `HGL_AI_HUB_CREDENTIAL`. With any credential the
    controller seat and `operator` can also cancel the coordinator's own gate jobs
    (requester `<coordinator>` or `<coordinator>, …`, hgl-ai#2617); the coordinator
    asks again for any verdict it still needs. Other jobs need their requester.
    A queued job becomes `not-run` atomically. If the builder claimed it first,
    the command records the request and caller on `run.<id>`. A builder advertises
    running stops on each claim and progress write with `stop_delivery`. During
    upgrades the command refuses running stops on older builders. The builder watches
    that key, signals active step process groups and waits for cleanup. It publishes
    `stopped` with reason `cancelled by <seat>` and releases the slot. An earlier
    failed step of this job keeps the result `fail`. On redelivery the builder
    recovers its own steps from the matching delivery's local status file.
    If a stop or publication has won the run revision, sleep grace expiry
    releases the lease and leaves the delivery in its original inbox. The result
    waits for that builder lane to resume. Only the builder can settle its steps.
    The builder saves the result locally or, if that fails, stages it in
    `completion.pending.<delivery>`. A sleep-capable builder makes that backup
    before checking for wake. A matching backup for the current delivery keeps
    the run active through startup, sweeps and stale stops until redelivery.
    Replay applies any accepted stop to the saved steps.
    The builder removes the temporary copy before acknowledging the delivery,
    including on replay. Once publication wins the run revision, later stops are refused.
    Use `build wait ID` for the result.

    Console telemetry shows a running build as stale only when the last hub
    write is older than every running step's per-attempt timeout. Progress
    records carry the dispatched `time_limit_secs`, including for `--recipe FILE`.
    A retry publishes progress when its budget starts, before checkout verification.
    For older records the console looks up the pinned recipe. With no pin it
    uses the current hub recipe's matching step on that platform as an estimate.
    An unknown limit or sleeping host prevents expiry. This display rule leaves
    the build record unchanged.

    Foreground builds stop with their turn or a signal.
    On the host that ran a foreground or native builder job, use
    `hgl-ai build stop --stale ID` to close a confirmed orphan without waiting for
    a sweep. Both paths leave an accepted cancellation or sealed result for the
    builder to publish. Pass `--log-dir DIR` for a legacy foreground run with retained
    custom logs. Proxy lanes reconcile once they can establish ownership on the remote.
  - A build slot (hgl-ai#1064) belongs to one change of one repository: `pr/<n>`, or
    `head/<sha>` for a job without a pull request. It is a directory in
    `cargo-cache/<platform>/` under the executor's work directory, with the change's
    checkout (`src`), its Cargo final outputs (`target`) and intermediates
    (`intermediates`, Cargo 1.91+), and the job's `build` and `tmp`. The next job of
    the change checks out in the same slot, updated in place (reset, checkout, `clean
    -ffdx`, then the base merge), so only the files that differ get a new time and
    Cargo rebuilds what depends on them. Two changes never share a slot, and a slot
    serves one job at a time: a second job of a busy change gets a new slot. `build`
    and `tmp` are removed when the job ends. A job that ends, passed, failed or not
    run, with no step stopped part way, keeps its slot once cleanup finishes
    (hgl-ai#1065); the builder record lists the slots held (`change_slots`). Set
    `cargo_cache_gib` in `[builder]` or `[[builder.remote]]` (default 32, zero to
    disable slots: each job then checks out fresh under `jobs/`). The builder evicts the
    least recently used idle slots, by last use, to that limit; a slot larger than the
    limit is not kept. Active jobs can temporarily exceed it.
- **BUILD-7 — Metrics.** Every run's summary is kept on the hub (`HGL_BUILD/run.<id>`, with
  a retention limit) so the console can chart build time, failure rate and peak memory per
  repository, step and platform. The hub keeps the first 20 errors and failures of each
  run, rewritten as steps finish, and the newest 1000 runs; `hgl-ai build list [--repo R]
  [--failed]`.

  `hgl-ai build list --flaky [--repo R] [--json]` reports flaky passes over
  completed step runs by repository, platform and step for the last seven
  days. A passed or failed step counts once, excluding reused builds.
  Before trimming, the hub retains those outcomes by build ID in nine days
  of rotating hourly slots (`HGL_STATE/build.flakes.*`), split across keys
  as they fill. The daily landing table uses seven local dates through the
  reported day. It flags incomplete or unavailable data and omits recommendations
  in that case. It recommends moving a step to the integration tier above 5%
  with at least 20 runs.

  `hgl-ai build speed [--since 1h] [--json]` reports Linux and macOS gate
  wall times for `[github.release].repo` and the automation repository.
  It joins retained `build list` summaries to their gate requests and counts
  executions that finished with pass or fail. Each row shows count, median,
  nearest-rank p90, and hosts for the requested and preceding equal windows.
  Windows include their end and exclude their start.

  The coordinator's `gate-speed` hub schedule posts the completed UTC hour
  to hgl-ai#1794. It waits for gate builds already running at the cutoff to
  publish their terminal records. After an outage it resumes unevaluated UTC
  hours in order, independently of forge posting. The outbox retries prepared
  reports and explicit refusals, including rate limits. An ambiguous write stays
  pending while reconciliation checks bounded batches for its marker and original
  writer. Forgejo reads use one-day timestamp ranges. Reconciliation saves its
  position and settles a match as soon as it sees one.
  After verifying the original sender stopped before dispatch or the forge
  definitively refused the write, requeue it with `hgl-ai build speed
  --retry-report YYYYMMDDTHH0000Z --confirmed-unsent` using the coordinator credential.
  The command checks from the original attempt and leaves the report pending if
  it cannot verify the full range within eight reads. For GitHub, the command
  requests up to 100 comments per page. It uses overlapping offset pages and
  checks that each page contains the previous page's last comment. A scan
  that follows a next link also needs a valid previous link on its final
  page before it can rearm a resend. Any last link on that page must point
  to the page itself. Earlier links that advertised more rows still count
  toward coverage. A full page without an explicit last link requires
  another overlapping read. A marker found on any page still settles the report.
  Windows outside carry-in archive retention, trimmed carry-ins, legacy samples,
  and unreadable or missing inputs produce partial coverage in the table and
  JSON. An orphan can publish a saved result while its delivery is still
  recoverable. A builder refusal bound to the delivery can settle report
  coverage even while older deliveries hold back the inbox's ACK floor.
  Settled or expired deliveries and unreadable handoff records make the
  affected coverage partial and allow later hours to advance.

  The first fully covered hour with authenticated builder completions and a release
  repository median strictly under 15 minutes on both platforms pages the owner.
  Provision the `gate-speed` tick consumer and the protected owner feed, reload
  hub grants, and upgrade the console before enabling the example schedule.
  The upgraded console reports the status of its dedicated page feed. Configure
  at least one notification channel. The feed keeps a page pending until a
  channel accepts it, including across a console rollback. A failed checkpoint
  retries in the same process without notifying again. A crash between channel
  acceptance and the checkpoint can still replay the page on channels without
  idempotency. The coordinator keeps the one-time page record under
  `coord.gate-speed.lift`. During the reviewed rollout, verify a live report
  comment in Forge and confirm receipt through the configured owner channel.

  Upgrade all recipe readers, including builders, landers and clients, before
  activating a recipe with `flakes`. Older readers reject the unknown field.
  Override either default in the active recipe with the top-level setting
  `flakes = { percent = 5, min_runs = 20 }`.

- **BUILD-15 — Gate builds.** Where `[github.gate.<repo>] verdicts` names local build
  verdicts, `gh land`, `gh merge-if-clean` and `gh train` ask for each one that has no `pass` or
  `fail` for the pull request's head on the current `main` under the current recipe: a
  `build` job with `verdict = "<name>"`, `issue` the pull request and `base` the `main`
  commit the gate read, to a ready builder of the platform the name stands for (`linux`,
  `macos` or `mac`, `windows`). The gate waits while it builds, is blocked by a `fail` or
  a `not-run`, and asks again when `main` moves or the recipe changes. Dry runs only
  read. On the forge, no hosted checks run; the applicable configured `[github.gate.<repo>]
  verdicts` (unless every changed path matches `verdicts_skip_paths`) are the pull
  request's checks, and an exempt pull request or car still needs its review
  (`docs/roles.md` ROLE-11) and mergeability on current forge `main` (`docs/roles.md`
  ROLE-20). Following cars build on their proposed main. Under the legacy GitHub PR gate
  and public release workflows, `hgl-ai` runs Linux GitHub Actions CI on pull requests
  and `main` (while release tags `YEAR.MONTH.COUNT` and manual `workflow_dispatch` CI runs
  also include macOS lint and tests; HPH, 2026-11-29, "only run a full set of platform
  builds when we do a release, and then run just linux builds for normal checkins. We can
  enforce full platform builds on our side", hgl-ai#342), and the legacy GitHub `hgl-ai`
  gate defaults to requiring a macOS fleet verdict unless every changed path matches
  `verdicts_skip_paths` (an exempt car under that GitHub gate still needs its review and
  hosted checks). The recipe runs on Linux and macOS.
  - **On the forge.** `hgl-ai build gate REPO PR` (and `hgl-ai build gate REPO --ahead PR...`
    for queued clean pull requests on successive projected bases) reads the repository
    through its configured `[forge]` profile with no GitHub sign-in (hgl-ai#1894).
    It checks `[github.gate.<repo>] verdicts` under the active recipe, skips them when
    every changed path matches `verdicts_skip_paths`, and reuses a passing verdict
    for an identical landing tree under the same recipe. With no hosted checks on
    Forgejo, those configured verdicts are the pull request's
    checks (`docs/roles.md` ROLE-20). `hgl-ai build recipe check` verifies that the active
    hub recipe matches forge `main`.
  - The builder refuses a verdict for another platform, a job without a pull request, a
    `base` that is not a commit, one limited to some steps, or one pinned to a recipe
    revision. It merges the head onto `base`, runs the current recipe with its path
    filters, and records the commit it merged onto (`base_sha` in the summary). A job
    with a final verdict for the exact pair and recipe skips checkout and all steps.
    The first step still failing after its one retry ends the gate with `fail`. The
    driver interrupts active siblings and reports unstarted selected steps as
    `skipped: earlier failure`.
    This applies even to older gate requests carrying `keep_going`.
  - A full verdict (hgl-ai#1073): a gate job with `full` runs every step of the recipe
    for its platform, none left out by path. It writes its verdict in the full key
    (`<pair>` over `<head> <main> r<rev> full`) with `scope=full` after `tree`. Only a
    build in which no step was chosen or left out by path is marked so; a path-chosen
    pass never counts as full, and a full verdict never fills the gate's key. A job
    with `full` and no verdict is refused.
  - It writes `HGL_VERDICTS/verdict.<repo>.<pr>.<name>.<pair>` and, until cutover, the same key in
    `HGL_STATE` (`docs/protocol.md` §8): the key of exactly what it judges, the head, the `main` commit and the recipe revision.
    It writes `running` once checked out, bounded by `until` (its steps' time limits and
    15 minutes). Then it writes `pass`, `fail` (the failing step) or `not-run` (why), with
    the build id, its label and `r<rev>@<delivery>` before the final `run.<id>`.
    The delivery is the build request’s JetStream sequence. After a handoff, the gate and
    builder check it before accepting a verdict or skipping a build. On `pass` and `fail`, `tree=<40 hex>` follows the recipe and
    delivery when the builder recorded the prepared checkout’s root tree, and
    `base-tree=<40 hex>` follows the scopes when it recorded the root tree of `<main>`. The gate and
    `build gate` prefer a final verdict in the new bucket, then a final legacy verdict.
    Otherwise they use the newest matching non-final copy by the hub's write time.
    Provision the new bucket and updated hub permissions before deploying these readers
    and builders.
  - In a key, `pass` and `fail` are final. A later build of the same pair replaces only
    `running` or `not-run` (compare-and-set on the key's revision). A build of anything
    else, a bogus head or a skewed clock writes another key, so nothing displaces a
    verdict the gate reads. Build ids order nothing; they only need to be unique.
  - After a failed gate, rerun with `build run REPO --platform PLATFORM --issue PR
    --head HEAD --base BASE --builder LABEL`, optionally `--cold` (hgl-ai#2190).
    During rollout select a builder updated for #2190. An older builder can
    pass without publishing rerun evidence. Use the failed job's PR and exact
    base SHA. For a projected base the builder reconstructs the recorded train
    and verifies its SHA. A retry runs every PR-applicable step's whole suite.
    A verified pass on the same head, base, tree, recipe revision and
    platform supersedes the failure only if its builder delivery sequence
    exceeds the failed verdict's delivery. A job requested earlier can count
    after a re-offer. If the gate itself moves to a later delivery, rerun
    after that delivery. Explicit step lists, narrowed tests and cached
    answers cannot count. The original verdict stays in its key. Cite the passing ID on
    `Builds:`. The gate and Land report both IDs.
  - A recipe update needs new verdicts: the gate reads the current revision's key, so a
    pass under an older recipe no longer counts.
  - The same tree keeps its verdict (hgl-ai#600). With the exact key empty, the gate,
    `build gate` and PC-2 merge the head onto the base they act on (`git merge-tree`
    on the exact commits). They take this pull request's `pass` for that verdict name
    under the current recipe whose `tree=` matches, before asking a build. The value
    must sit in its own key; a `fail` of that tree refuses reuse. A car built on its
    proposed main so survives the landings ahead of it; a changed tree builds again.
    - A step that sets `HGL_AI_REQUIRES_BASE` ties a pass to its base commit. With
      `HGL_AI_BASE_COMPARISON = "tree"` as well, the pass also counts on another base
      commit of the same root tree (hgl-ai#2932). Every such step that applies to the
      platform must opt in. It then promises to read the base's content only, never its
      commit ID, message, date or ancestry; `git merge-base HEAD <base>` is the base
      itself in a prepared checkout. The builder's `completion.<delivery>` must prove the
      verdict, its `tree=` and its `base-tree=`; anything absent or different builds again.
      hgl-ai's `v3` steps read ancestry and do not opt in, so an hgl-ai pass still holds
      for its base commit only.
    - A Land citation covers a required verdict only with a pass of the active recipe. On
      another base it covers one only where the gate would reuse it: this pull request's
      ordinary verdict, with the same veto. The check confirms each covering pass again
      at its end, and refuses if the recipe changed.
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
    The gate retries on another builder. A code failure needs an explicit rerun.
  - Verdict keys go on facts, never on a note's word (notes are not authenticated,
    hgl-ai#16). On a `landed` or `closed` note, a builder asks the forge for the pull
    request's state. Once the forge confirms a merge or closure, the builder purges the PR's
    verdicts and durable train requests. Its hourly sweep also finds PRs with only a
    request slot, including candidates closed before admission. Verdict keys and shared dispatch intents expire
    after 15 days, measured from the hub's write time. While the forge is on hold or
    unreachable, request slots stay queued for a later sweep.
  - **At Ready** (hgl-ai#1741). The coordinator reads each `ready` note, and for a
    repository whose gate names `verdicts` (and not `at_ready = false`) asks for them as
    `build gate` does, for the head the pull request still has (PC-1), marking each job
    `at_ready`. `HGL_STATE/coord.atready` claims the head by compare-and-set before the
    ask, so a redelivered Ready, two coordinators or a restart start one build (PC-10,
    PC-11). A Ready older than 6 h is left to the controller. Each look checks
    the forge for each PR with a queued or running Ready or coordinator
    ahead dispatch. A new PR head cancels both kinds of job for the old
    head without waiting for a new Ready. A running one
    ends `stopped` with reason `superseded by a Ready at <12-digit head>`.
    A stopped gate writes `not-run` with its reason. A gate that still needs
    the verdict asks again. A change to main alone leaves the job in place.
    A closure still cancels only queued Ready jobs here. A queued Ready stop
    applies only to the observed run revision. A builder claim wins against
    that stop and the next look checks the running job afresh. For a running
    Ready or an ahead job, the coordinator confirms the PR head and open state
    and marks the attempt `retiring` by compare-and-set. A landing either takes
    ownership first, including while paused for sleep, or asks for its own job.
    A retry carries earlier unsettled coordinator attempts and their PRs in the
    same dispatch write. The next look can finish their stops after a crash.
    If the original head returns before the stop commits, the coordinator
    advances the run revision to invalidate delayed stops before it releases
    retirement. Upgrade gate writers before the coordinator. A dispatch with
    a retirement or earlier attempts uses `fenced_sent` in place of `sent`
    so older writers reject it and cannot adopt the job or discard history.
    For an interrupted, unsent Ready at a restored head,
    `recover_send` tells the next Ready to send the original note if missing.
    A builder starts held landing gates before `at_ready` gates. A landing that finds
    the pair's build queued as `at_ready` cancels it and asks as its own, and waits for
    one already started. A `fail` of a build goes to the Ready's author as one note
    with the summary, at once. What a landing requires does not change: the verdict is keyed by
    head, `main` and recipe revision, and a pass counts only by that key or by the same
    tree (hgl-ai#600).
  - Each coordinator round also checks full task builds sent to a builder
    by the current implementor. `HGL_STATE/coord.task-heads` records a job
    only when its head matches the unique open PR on its registered branch.
    A later round confirms the replacement head with the forge and rechecks
    the submitter, branch and delivery before stopping that job. Reoffers and
    sleep handoffs trace back to the original delivery. A concurrent run
    write defers the stop until the next round confirms the head. Heads never
    observed on the PR, worktree snapshots and named-step runs are left alone.
    The receipt keeps the task number. `build run --measurement` on a pushed
    build requests a separate execution that survives pushes. These jobs
    use version 6. For detached measurements specify `--platform auto` or
    a platform explicitly. Placement, retries, reoffers and sleep handoffs
    require a builder heartbeat advertising `measurement_jobs`. Without one
    the client refuses the request before publishing and sleep expiry reports
    `not-run`.
  - `hgl-ai build gate REPO PR [--wait] [--timeout DUR]` and
    `hgl-ai build gate REPO --ahead PR... [--wait]` print the coordinator's landing
    order and cite its builds. A subset must follow that order. A reversed list
    asks for nothing. With `ahead` enabled, landing cars gate only on their stacked
    base (hgl-ai#2617). Each PR outside the queue, in either form, pinned or not, gets
    a reason and no build, with two exceptions checked on current `main`: a head still
    ejected at a gate failure (readmission) and a single open draft. A clean PR not
    yet projected waits for the queue. A head explicitly dropped from the train is
    refused. Ready also waits for a PR in `train.order.<repo>`.
    Pin a PR as `PR@HEAD` with `--ahead`. `--wait` includes queue refreshes and
    time waiting for an eligible builder slot. It checks every 30 s up
    to `--timeout` (default 2h). Exit 0 all pass, 1 failed or did
    not run, 3 building, blocked or missing.
    With `[github.gate.<repo>] ahead = false`, a single request asks on `main`
    and `--ahead` projects the supplied order up to the first conflict or invalid PR,
    cancelling obsolete queued jobs and listing superseded running ones.
    An explicit check of a held PR still honors its supplied head pin.
  - **A seat's gate** (hgl-ai#2471). A seat holds no forge credential, and on a Seatbelt
    host (`role-seat.sb`) cannot read one. `build gate REPO PR` in a seat, other than the
    controller's, asks the coordinator (`gh coord run`), which reads the forge with its
    own credential, starts the builds as above and answers with the same lines. The
    request has v3's shape (`req.coordinator.gate`): `HGL_STATE/gate.ask.<seat>.<id>`
    with the asker's id, answered once on `gate.ans.<seat>.<id>`, which only the
    coordinator may write; the seat deletes its ask after reading, and a look sweeps what
    is left after an hour. A seat gives up after 5 min with no answer (the builds go on).
    `--ahead` is the controller's. `doctor` on a macOS host with seats warns of each
    forge token file a seat cannot read (a path check, not a sandbox probe).
  - **No base, no seat build** (hgl-ai#2471). A builder refuses a pull-request build from a
    seat that carries no base, none of `--steps`, no verdict and no worktree: nothing
    would be compared, so every step would run (about 23 min for a change in `kit/`). It
    answers `not-run` naming `build gate`; `hgl-ai build run` refuses it before sending.
    `build run` gives a seat's PR build the default branch's head as its base (BUILD-6,
    hgl-ai#2497), so only `--base none` from a seat reaches this refusal.
  - **Clean queue** (hgl-ai#2057, #2072, #2274, #2617). With `ahead` enabled, only the
    coordinator projects PRs passing Land items 1–4 and 6–7. Holds remove a PR. A PR in
    `train.order.<repo>` needs no receipt the queue can read: the controller's order
    vouches for review, but a findings receipt at the head that no later clean answers
    still removes it, and Land still needs the receipt. The coordinator
    takes eligible PRs in `train.order.<repo>` order, skipping unavailable PRs.
    Unlisted PRs keep their recorded places. A changed head keeps an unlisted
    place only for the same projected tree. New and returning unlisted PRs join
    at the back, breaking simultaneous ties by PR number.
    A PR waits for its open ancestors. For shared unlanded history, projection
    and landing choose among tips whose ancestors have been placed, using
    train order then lowest PR number. Land retries once if the order changes
    during the target and peer scan. With both modes enabled, admitted train
    heads keep the order established by the train, including its fixed front.
    An explicit drop excludes that head from projection, landing and the
    batch peer list until readmission or a head change.
    Its strict descendants still wait for it. Neither the withdrawn tip nor
    those descendants can block a divergent peer on shared history alone.
    A legacy drop without a recorded head cannot exclude a specific revision.
    Train writers hold the gate queue lease from protected prefix selection
    through commit. A successor settles an interrupted edit before admission.
    Manual gates wait for the coordinator to
    refresh a projection made before an edit. On each Ready watcher pass the coordinator fills
    free builder slots in that order, even for one clean PR or an unchanged
    queue (hgl-ai#2111). Queued deliveries count against capacity before the
    next heartbeat. Trains and clean queues share a lease per platform.
    A Ready deferred to a projected head remains pending. When the queue
    releases the head, Ready can immediately ask for a standalone build on
    current main or retire the claim if the PR has closed. An unreadable
    order defers Ready only in the affected repository.
    Ready and manual requests share the queue lease. Each closes prior
    JetStream publish positions before scanning jobs and reserves a position
    before its final lease check. A delayed send cannot cross the next scan.
    When the PR head or main moves without changing the landing tree, Ready
    can join a live manual build. It checks and reports each joined verdict
    on the build's original head and base.
    Before the queue activates, a manual gate can still request a missing or
    lost build for the first clean PR on current `main`.
    The coordinator follows live queued and running jobs across builders.
    A changed base can reuse a job for the same PR, tree, verdict and recipe.
    Different PRs can share an exact head, base, platform and recipe. Lost or
    expired jobs follow the ordinary gate's retry rules. An ordinary refusal
    such as a missing tool ends automatic refill for that pair. Refill counts
    attempts across restarts, including the three-ask limit on cache misses.
    Once the forge
    confirms a PR landed or closed, the coordinator cancels its queued ahead
    jobs and asks builders to stop its running ones. Matching followers continue.
    When main moves other than by the front car landing on its tested tree, the
    coordinator also asks builders to stop its running jobs that left the
    projection (`cancelled by <coordinator>`): their trees are on a superseded main.
    A failure of the current projected tree goes to the Ready author and removes
    that PR. A new head readmits it. At the same head, reentry requires a pass
    on each required platform for that head merged onto main alone, under the
    current recipe, unless that diff is path-exempt; no new receipt is needed.
    The projected tree still needs its own gate. Recompute
    the suffix before judging its failures.
  - `hgl-ai build compare REPO PR NAME --head SHA --base SHA [--builder LABEL] [--timeout
    DUR]` is the nightly stale-cache guard (hgl-ai#1066). It uses the current recipe,
    asks for either the warm or cold gate build that is missing or expired, follows one
    already running within its bound, and compares the two judged verdicts. The cold key
    is separate from the warm (and either full) key, so neither overwrites the other. It prints both verdicts and
    `MATCH` or `DIFFERENT`; exit 0 means they agree, 1 that they differ, and 3 that a
    judged pair is unavailable. Schedule it after the warm gate build of the change.
    After fixing a builder fault that produced `not-run`, start a fresh
    `hgl-ai build gate REPO PR --wait`. Verify exit 0 and a `pass` for each required
    platform with the PR head, current `main` SHA and current `r<rev>` in its verdict.
    For a follower with a different proposed base, let the cars ahead land first. Run
    the command when the PR is evaluated against current `main`, then rerun the train.
  - Only a `builder` hub user writes verdicts; seat, coordinator and console users are
    refused. `builder run` connects with `[builder] credential` (else `hub.token`) and
    asks the hub whether its user may write verdicts (a probe write), so a bare NKey
    seed works. A builder whose user may not starts no lane and says why (BUILD-16);
    `hgl-ai doctor` fails it as `builder role`. `client install --token-file` refuses a
    builder credential, as it does the console's: it would let every seat of the host
    write verdicts.
  - Limitation: the hub knows a user, not a process. While a builder's OS user is also
    the agents' (they share a host account today), an agent can read the builder's
    credential and write a verdict. Keep that file readable only by an OS user no agent
    runs as. Separate OS accounts, and verdicts signed by the builder's key, are
    hgl-ai#16. On a hub with one shared token, any client can write a verdict.
- **BUILD-26 — Admission (hgl-ai#1662).** Identical non-gate builder jobs on
  one lane share one execution, whatever client sent them. At inbox acceptance and
  again at claim, before checkout, the lane computes the job's identity from the lane's label, repository, head,
  `base` commit, execution trigger, recipe revision, the effective step plan,
  `keep_going`, `cold`, worktree, and the lane's platform, arch, executor, image, SDK
  prefixes and the versions of its configured tools and of the tools the plan needs. A
  lane admits nothing before it has probed its configured tools. Requester, seat, issue
  number, build id and note time are not part of it. An explicit selection bypassing
  the base path filter stays distinct. The CLI pins the recipe revision it planned.

  Admission uses the lane's held deliveries and start order. Each delivery keeps
  its id and receipt through requeue and handover. Queued repeats show the leader's
  rank and id. A subscriber to running work or a recent pass needs no slot. Until
  the leader's claim resolves, its subscribers wait for that decision. The durable
  inbox retains every delivery until publication, so a restart repeats admission.
  During handover the incoming lane rechecks held identities for new leaders
  until the outgoing process releases its last slot.
  A subscriber that needs to run returns to the inbox for a slot.

  The builder checks the requested snapshot commit or prepared merge tree, the
  checked-out index and the worktree before steps run. A snapshot summary records
  the parent as `source_head`, the snapshot as `head` and the tested root as `tree`.
  Legacy head-only summaries cannot answer a request. The lane reads
  `HGL_BUILD/completion.admit.<digest>` (builder-written only) and, by compare-and-set
  on the revision read, **leads** (no record, its own record, the leader ended without
  a pass in the window, or the leader is gone), **follows** the running leader (its run
  shows `attached to build ID on LABEL`) and takes its pass or fail, or **answers** from
  the leader's pass if it ended within `[builder] reuse_pass_hours` (default 4, at most
  24; 0: attach only). The leader keeps its result under
  `completion.admit.<digest>.<id>` and the follower its leader in its job directory.
  The leader retries transient admission errors before publishing its final run.
  Once another job holds the record, the follower takes its leader's failure but never its
  pass (later runs may have been judged): it is admitted afresh, as a new job would be.

  **A pull request head (hgl-ai#2354).** An author job of a pull request's head (an
  issue, no `base`, no explicit steps or trigger, no worktree, no `keep_going`) and a
  gate job (`verdict`, not `full`, a `base` commit, no train base, no steps or pinned
  recipe) share one record. Its identity is the head's: repository, head, recipe revision,
  step plan, `cold` and the lane, with no base, pull request or verdict name. The gate
  admits only after its own checkout. The builder proves the checkout is the head
  itself, with `base` an ancestor, a clean status, an index on the head's tree and
  every submodule present at its commit. A merge commit, or any doubt, runs the gate
  as before. BUILD-15's same-tree veto is read next. It counts a `fail` of the same
  tree, recipe and verdict name in an ordinary pair key of the pull request, unless a
  verified rerun replaced it. A cold or full key's failure does not count. If a failure
  counts, or the read gives an untrusted answer, the gate leads the head's record,
  taking it over by revision. It then builds, so its result replaces the record's
  evidence. A vetoed gate follows nothing, so its `running` bound never cuts the
  takeover short. A takeover that keeps conflicting retries the gate. A transient hub error at the veto read or at admission retries the gate,
  as for an author job. A gate keeps the leader it observed at intake. That is an
  author job of its head that the lane dispatched and has not yet admitted, or a
  leader running then. A gate already held when such an author is dispatched observes
  it too. At the gate's claim, the leader that author's claim named decides it as if
  the gate had followed, even with `reuse_pass_hours = 0`. A leading gate's retry
  checkout proves the head again. If it cannot,
  the record ends unjudged or the run's binding is cleared; if neither can be done,
  the retry ends `not-run`. A gate holds its slot while it follows. Its `running`
  verdict is renewed at each attachment, with the leader's budget and 5 minutes, and
  again if it then runs. A renewal that failed is retried each poll, and a leader that
  re-leads its record under the same ID is shown again. The gate keeps the last bound
  it confirmed, starting with the one written before admission. Every hub read,
  renewal and poll while it waits ends two polls before that bound. The gate then
  leaves the admission and runs, so a slow or failing hub never carries it past the
  bound. Admission, these writes, the veto reads and the final stop read
  run in the job's stop budget (hgl-ai#1699). A stopped job starts no further liveness
  read. An answered gate then runs its own offline Cargo preflight. After it, the veto
  is read again: a failure recorded while the gate followed or ran its preflight
  refuses the pass, and the gate leads and builds. An ahead gate then reads its stop
  once more: a recorded stop wins, and an unreadable or undecodable queue gives no
  answer. The record names the leader's delivery (PC-11): only that
  delivery ends it, and only while no handoff has fenced it. A result from a fenced
  delivery answers no job, and nobody follows a fenced delivery still running: the
  record is taken over by its revision. Between kinds, and
  between gates, only a pass that ran every step answers. That means: checkout at the
  head, every planned step passed, except those the trigger leaves out, and none
  left out or narrowed by path. An author pass (no base, so no path selection) answers
  a gate. A gate's pass answers an author only where its path selection kept every
  step. A fail, a stop, a not-run or a partial plan answers no job of another kind,
  attached or not. A gate answered so writes its own verdict: its id, the leader's
  steps, `reused`, and the `base_sha` and `tree` of its own checkout. These rules
  apply to the head's shared record only. A `build run --base` that is not the head
  (a merge) keeps the one-kind rules: its failure answers its followers, and its pass
  chosen by path answers within the window.

  Guarantees:
  1. **Same work.** A job that did not run reports the result of an execution on its own
     lane with its own identity. An execution under another recipe revision never ends
     this identity's record with a pass or a fail: a leader records the key and revision
     it leads, each attempt clears that first, and a judged result ends the record only
     under the same revision.
  2. **No stale pass.** A fail, a not-run or a stopped build never answers a new job. A
     later run of the identity replaces the record, so an older pass answers nothing.
     The window runs from the end of the execution that ran; an answer extends nothing.
  3. **When in doubt, run.** On a hub error, a lost or unreadable local file, a restart,
     a redelivery, a recipe change or `dedupe = false`, the job retries, is admitted
     afresh as a new job would be, or runs. A second execution is the accepted cost.
  4. **Bounded wait.** A follower waits at most its leader's budget (its steps' time
     limits and 15 minutes); a leader whose builder is missing from three reads 5 s
     apart is taken over.
  5. **Gates proved, never weakened.** Full verdicts, projected train bases, gate
     reruns and a `base` that is not a commit are not admitted. A gate joins a head's
     record only as above. An answered author job writes no verdict. Every answered
     job's summary and receipt carry its own id and requester, the leader's steps and
     result, and `reused` (`from`, `host`, `how`: `attached` or `pass`). An answer
     never ends a record.
  6. **Proof.** The refusal and expiry paths are unit-tested on virtual time; an
     integration test shows a resubmit loop as one recipe run; `dedupe = false` turns
     admission off.

  Limits: one lane only (sharing across lanes, and a tool known only as "on PATH" that
  is upgraded on the lane inside the window, are hgl-ai#1747). A gate sent to another
  lane than its head's author job runs there. Each subscriber still uses one
  unacknowledged delivery within the inbox limit. After a leader is retried under another recipe revision, its old
  record stays running until its budget ends (hgl-ai#1748). Worktree snapshots are
  deterministic (fixed author, date and message), so the same worktree on the same HEAD
  is one commit and one identity. The builder sweep removes records and results 48 hours
  after their last write, except a record whose leader may still run. BUILD-15's
  limitation on a shared builder credential applies to these records too.

### Admission figures

Every figure of the step pool's admission rules is a setting under `[builder]`, a whole
number or `"off"`, which is 0 (hgl-ai#3066). All need `step_memory_gib`.

| Setting | Default | Range | What it sets | 0 or `"off"` |
| --- | --- | --- | --- | --- |
| `step_memory_gib` | unset: no pool | from 1 | Pool size, at most physical memory less the reserve | refused |
| `step_reserve_gib` | Linux 24, macOS an eighth of memory | from 0 | Memory kept for the host | no reserve |
| `step_peak_margin_percent` | 10 | from 0 | Headroom over a step's highest recent peak | none |
| `step_peak_runs` | 10 | 0-50 | Newest passing runs whose peaks count | peaks unused: a step asks for its jobs' memory, or its cap without a job estimate |
| `step_backfill_seconds` | 120 | from 0 | Wait before a request blocks later steps | it never blocks one that fits |
| `step_small_mib` | 1024 | 0-1048576 | Largest request that may still pass it | none may |
| `step_small_total_mib` | 4096 | 0-1048576 | What the steps that passed hold together | none may |
| `step_growth_percent` | 25 | 0-100 | Share of the summed expected growth held back | only the next row counts |
| `step_growth_largest_percent` | 100 | 0-100 | Least held back, as a share of the largest growth of one step | only the row above counts |
| `step_min_jobs` | 2 | 0-1024 | Fewest jobs of a step whose recipe has no `min_jobs` | one job |
| `step_sdk_jobs` | 4 | 0-1024 | Most jobs of an SDK preparation | the build's share of the cores |
| `step_max_parallel` | 8 | 0-1024 | Most steps of one build at a time | no limit |
| `step_cpu_sample_ms` | Linux 2000, macOS 1000 | 100-60000 | Shortest interval of the average idle-core reading | refused |
| `step_cpu_burst_ms` | 250 | 10-60000 | Dispatches this close share one idle-core reading | refused |
| `step_poll_ms` | 1000 | 100-60000 | How often a waiting build looks again | refused |
| `step_reprobe_heartbeats` | 32 | 0-1024 | macOS: longest wait between probes of a serial pool | no probe |
| `step_census_seconds` | 60 | 0-86400 | macOS: longest time a running step goes without a complete process count before it is stopped and its build starts again | never stopped for this |
| `step_census_retries` | 8 | 0-1024 | macOS: incomplete process counts in a row of a running step that are repeated at once | each waits the ordinary interval |

- The running builder checks the configuration file it was started with at each admission
  check and each heartbeat (30 s). A changed figure applies to waiting steps at once, with
  no restart or handover. A build with steps running looks each `step_poll_ms`.
  Running steps keep what they were granted; only `step_census_seconds` and
  `step_census_retries` apply to them too. A lowered `step_max_parallel` or
  `step_reprobe_heartbeats` applies to what is already queued or counting down. During a
  handover each builder reads its own file.
- A pool made smaller than a waiting step's request ends that step `not-run`, as at start.
- Only these settings are read again. The rest of the file, and adding or removing the
  pool, needs a handover.
- Each changed figure is one log line with the old and the new value.
- A file that does not load, or a value out of range, changes nothing: the last good
  figures stay. The log and `builder list` say so until the file is usable.
- `builder list` and the `figures:` line under a waiting build's `waiting:` line in
  `build status` show the figures in force and when they last changed.
- An older `hgl-ai` refuses a file with a setting it does not know. Add a new one only when
  every `hgl-ai` that reads the file has it.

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
  backoff. Each master takes a direct LAN path when one proves the remote's identity,
  else Tailscale (docs/lan-paths.md, Builder remotes). A job in flight when it drops is *remote unreachable*, not a failure, and is
  retried once on reconnect; jobs wait while it is down.

  To match a host's restart schedule, add a table under its remote entry in the
  proxy's `config.toml` and use `hgl-ai builder handover` to load it on a managed
  builder. The example starts the Sunday restart window at 02:00 UTC.

  ```toml
  [builder.remote.restart_window]
  cron = "0 2 * * 0"          # five-field scheduler cron
  tz = "UTC"                  # optional IANA time zone, defaults to UTC
  drain_before = "15m"
  duration = "30m"
  ```

  The lane stops taking new jobs at 01:45. Running jobs keep their ownership and
  can finish. The lane stays drained until SSH reports a boot from 02:00 onward,
  or until 02:30. The usual reachability checks still apply when the window ends.
  Manual drains, retirement and fleet drain still apply after the restart.

  `hgl-ai builder list` and the console show an expected restart if SSH drops
  between the scheduled start and end. A drop during the lead time or after the
  window keeps the usual unreachable diagnosis. SSH health checks read the remote OS boot time
  when available. The current record includes the previous boot time if the
  proxy observed a change during this builder service run. Keep the proxy and
  remote clocks synchronized. Configure actual restart policy on the remote host.

- **BUILD-13 — How it runs.** Git checks out the head in a build slot (or under
  `<work_dir>/jobs/`) on the remote; each step runs as `powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass
  -EncodedCommand <step>` (no machine-wide policy change), its output streamed back into
  the proxy's log and parsed there. The proxy enforces the time limit: on expiry or cancel
  it kills the remote tree (`taskkill /T /F`), then the session. No memory cap on Windows.
  The job directory is always removed, and of a slot its `build` and `tmp`; a shutdown
  kills the running tree, removes job directories and closes the connection.
  An `sh` remote needs no Perl or Python (hgl-ai#1445). A builder lane stages the
  proxy's own hgl-ai as `<work_dir>/bin/hgl-ai-helper-<hash>` (the hash of its bytes)
  before its takeover and after each reconnect: copied whole over the connection to
  a private name, then moved into place, and checked with `__remote-helper probe`. It
  starts each recorded command's session and reads and signals the remote's
  processes (`/proc` on Linux, libproc on macOS). The remote's `uname -s` and
  `uname -m` must name the proxy's own system and machine; otherwise the lane does
  not start and says which. The takeover removes other builds' helpers.
- **BUILD-14 — Debugging.** `hgl-ai build shell --platform P [REPO] [--head SHA]` opens an
  interactive shell in a fresh checkout on this host's builder of P (over ssh for a
  remote), removed when the shell ends. It checks out under `shells/`, which a builder's
  startup cleanup of `jobs/` leaves alone, and takes turns with the builder on the
  shared clone (a host lock, beside the remote's control socket for a proxy).

## 2b. Builder ownership (hgl-ai#766)

Status: proposed. Rules BUILD-16 to BUILD-20. Implemented: BUILD-16's `builder` role
prerequisite (slice 2, hgl-ai#775); BUILD-19 on the local executor (slice 5, hgl-ai#778):
the launcher (`exec/launch.rs`), records, scope, slice and session containers, the
replaceable roots (`jobs.<n>`, `clone.<n>`, `fetch.<n>`, `toolchain.<n>`,
`stepcache.<n>`, `sources.<n>`, build slots), a session lane's own rustup home
provisioned at its start (copied from the host's installed default where it has one),
the takeover before cleanup. Not yet: the remote (hgl-ai#779).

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
    may write `HGL_VERDICTS` (the probe of BUILD-15). A lane with a seat's credential
    does not start and says why, and `hgl-ai doctor` fails it (`builder role`). Without that one credential a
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
    the owed receipt; the verdict; the final run; the receipts; the owed receipt marked
    `sent`; the delivery acknowledged, with the hub's confirmation; the owed receipt
    deleted.
  - **The owed receipt is the commitment.** `owed.<label>.<id>` in `HGL_VERDICTS` holds
    the validated job, its JetStream delivery sequence, the bounded final summary and,
    for a gate build, the verdict to publish. Only the `builder` role writes that
    bucket, so its content is a builder's. Once the store accepted it, the result is
    committed, whatever becomes of `run.<id>`: that key is seat-writable and trimmed by
    retention, and is neither the source of a receipt nor the proof of one.
    - **Nothing final precedes it.** The final verdict is written after the owed
      record, from it. A stop after the owed record leaves a commitment the successor
      completes, the verdict first. A stop before it leaves a `running` verdict and
      run and no commitment, and then one of two things, by the custody decision below:
      on the same root, with the result saved on disk and custody held, the successor
      commits that result itself (its own owed record, then verdict, run and
      receipts); on a fresh root, or with custody not held, it abandons the run and
      the receipt is that refusal. In each case the gate, the run and the receipt
      agree, and the gate never reads a `pass` that the other two can then deny.
    - **Recovery completes owed records before any delivery is taken.** For each owed
      record of its label not yet `sent`, with the delivery still this builder's
      (`owns_delivery` at the stored sequence): write the verdict from the record
      unless the key is final; write `run.<id>` final from the record if the run is
      not final; send the receipts from the record to the recipients of the job stored
      in it; mark it `sent`. A run that is absent (trimmed) or was rewritten changes
      none of this. So a successor on another host sends what a paused or dead holder
      committed, also when that holder's verdict or final run was refused.
    - With the delivery handed off, the record is deleted and nothing is written or
      sent from it.
    - **A `sent` record is the evidence that its delivery was served**, and it stays
      until that is confirmed: the delivery of the stored sequence arrives and its
      acknowledgement is confirmed by the hub, or the stream no longer holds that
      sequence (the note expired). Until then no state of `run.<id>`, a trimmed one
      included, lets the job run again: before the local `claim` and before any write
      of the run, the lane reads the owed record, and a delivery whose sequence is the
      stored one is acknowledged and the record deleted. Nothing is built.
    - An owed record is completed only by recovery, or by the job flow holding the
      delivery of the stored sequence.
    - **While an owed record exists, its id is taken.** A delivery of another
      sequence with that id never claims, builds or writes a run, a verdict or an owed
      record, whatever `run.<id>` shows or lacks, and it never sends from or deletes
      the record. If it carries the stored job, field for field, it is the same
      request delivered again: it is acknowledged as served, and no second receipt is
      sent. If it carries another job (another `notify` included), it is terminated
      as an id used for another request, as `claim` refuses one today, and gets no
      receipt. The record stays for the delivery it names. Once that delivery is
      acknowledged and the record deleted, today's rules for an id apply again.
    - Partial sending: every recipient is sent again under the delivery's receipt id.
      The stream drops a repeat inside its duplicate window (24 h); after it a recipient
      can get the same receipt twice.
  - **A final run with no owed record.** A redelivered job whose run is final
    `not-run`, cancelled or abandoned, gets the refusal built from the validated job,
    as today (BUILD-6): a cancel that landed while the builder was down is answered at
    redelivery, by whichever process holds the label. The refusal is a function of
    the job and one of two reasons, so sending it again is the same receipt. Any other
    final run with no owed record owes nothing, and the delivery is acknowledged.
  - **A result on disk only.** At start a process on the same root can find a saved
    result whose run is still `running`. There is one custody decision, made after
    both epochs are installed and before any recovery write. The saved result names
    its writer's epoch (one generation for both buckets). It is published, through
    the end of a job above, only when in **both** buckets that epoch is this process's
    own or the `prev` its install read. If either bucket saw another holder, the
    result is dropped as a whole: the run is abandoned as a run without one is, and
    the verdict is `not-run`. The writer is dead in every case (the `flock`).
  - Not fenced, with the reason:

    | Write | Why |
    | --- | --- |
    | Receipts | sent only from an accepted owed record, or as the refusal built from the validated job; one id per delivery |
    | `trim`, and the purge of an ended pull request's verdicts | true whoever does them: retention, and the forge's answer |
    | `HGL_HOSTS/builder.<label>` and the power record | unchanged here. The record is rewritten each heartbeat and the inbox is the label's, so a stale one moves no job |
    | The legacy verdict copy in `HGL_STATE` | written after the accepted write in `HGL_VERDICTS`; a stale non-final copy can delay the gate until its `until`. Ends with the verdict cutover |
    | Foreground `build run` | no lane and no lease; its id is its own |


  - Two buckets are two epochs, not one instant. A former holder can have its owed
    receipt accepted in `HGL_VERDICTS` and its verdict or final run refused. The build
    was complete and no successor had touched the executor (BUILD-19), so the result
    stands: recovery writes the verdict and the final run from the owed record and
    sends its receipts.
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

  - A build that ended after its holder lost the storage gives no result: its verdict
    and owed receipt are refused, and its result on disk is dropped at the next start
    (BUILD-17). One whose owed receipt was accepted before the successor's epoch is
    committed, and the successor completes it.
  - Decision, no dead-man timer in the child. An unsupervised child shares nothing a
    successor uses, and its results are refused. A self-limiting step wrapper (killed when
    the service stops renewing it) would bound its CPU time. It costs a second
    supervisor on each executor, Windows included, and is not needed for correctness.
- **BUILD-19 — Executor ownership.** The executor is where children run and job files
  live: the work root of a local lane, the remote `work_dir` of a proxy lane. No command
  of a former holder changes it after a successor owns it, and a successor uses no path
  a former holder's child may still write.
  - The claim is about succession. What a command's leftover process can do to the
    next job of the *same* service is today's and is not changed here.
  - **Every child is recorded.** Each process the lane starts that can change the
    executor goes through one launcher: Git in `prepare` and on the shared clone, the
    toolchain installer, the dependency fetch, recipe steps, cleanup, cache eviction,
    kills. None is started another way (a test reads the executors for a direct
    spawn). Before the command runs, the launcher writes a record: its container, a
    nonce that is also in the command's environment, and its **writable roots**. The
    record is removed when the command has ended and its container is empty.
  - **Writable roots** are everything the operation may write, not the path it is
    aimed at:

    | Operation | Roots |
    | --- | --- |
    | checkout, a step, one job's cleanup | that job's checkout and cache slot |
    | Git on the shared clone | the clone |
    | the toolchain installer of a profiled macOS builder (`exec/toolchain.rs`) | the toolchain root: the rustup home and its install lock |
    | the dependency fetch of a profiled macOS builder (`exec/fetch.rs`) | the fetch cache: `cargo/`, `npm/` and its run directory |
    | a recipe source's download, listing and extraction (`exec/source.rs`) | its run directory; the supervisor moves the tree into its store |
    | `clean_all`, cache cleaning and eviction | the whole parent: `jobs/`, the cache |

    Each root is a directory the lane names itself (`jobs.<n>`, a slot id, `clone.<n>`,
    `fetch.<n>`, `toolchain.<n>`), so it can be replaced. The rustup home so becomes the
    lane's own: the builder sets `RUSTUP_HOME` to its toolchain root for the installer
    and for steps, and the install lock lies inside that root, so a new root has a new
    lock over a new installation. A lane whose children could write a root it cannot
    replace (a rustup home it does not own) does not serve.
  - **A new toolchain root is provisioned before the lane takes a job.** An empty
    rustup home has no default, and a checkout without a pin is built with the
    default (`ensure` installs only a pin). So the lane installs a default into each
    new root and sets it there: `[builder] rust_default` when configured, else the
    channel the host's own rustup home names as its default, read once and never
    written. With neither, the lane does not serve, and says which is missing. The
    default has the base components `ensure` adds to a pin. The builder record's tool
    versions are read from the new root.
  - **Containers.** A child's descendants stay in its container when the child exits.

    | Executor | Container | Proves it empty |
    | --- | --- | --- |
    | Local, Linux with cgroups (`crates/cap`) | a cgroup | yes |
    | Remote, PowerShell | a named Job Object | yes |
    | Local without cgroups (macOS); remote, `sh` | a session | no: a descendant can leave a session |

  - **Signals need ownership.** A process is signalled only when it is positively the
    recorded command's: a member of its cgroup or Job Object, or in its session and
    carrying its nonce. Never because it has a file open or its working directory
    under a root: another slot's step, a `build shell` or a foreground build may read a
    shared root, and is left alone. An unidentified user of a root is a reason to
    replace the root, not to kill.
  - **A successor uses a former holder's root only on proof.** At a takeover, for the
    roots the former holder used:
    - On an executor whose container proves emptiness: kill what each record's
      container holds. Roots with no record, and roots whose records' containers are
      then empty, are kept. A root whose container will not empty is replaced.
    - On a session executor nothing proves that no writer is left, for a command cut
      off and for one that ended by itself alike: a descendant can have left the
      session and can open its former output again. So recorded sessions are killed
      and **every** root is replaced: the lane takes the next `jobs.<n>`, slot ids,
      `clone.<n>`, `fetch.<n>` and `toolchain.<n>`, all empty, and deletes the old ones
      at this start and each later one. A writer that survived writes where nothing
      is built or read.
    - Replacing a parent replaces everything under it, so a surviving `clean_all`
      cannot reach a successor's checkout.
  - **The cost, stated.** On macOS and on an `sh` remote, the first build after every
    restart of the builder service installs its toolchain, fetches its dependencies,
    clones and builds cold. Linux with cgroups and Windows keep their caches. Two
    ways to keep them on macOS are not in this design and need their own: a container
    that proves (a dedicated OS user for a lane's children), or roots whose write
    access can be withdrawn (a volume per root, detached by force and attached at a
    new path). A scan for leftover processes is not one of them: it cannot see a
    process that left the session and cleared its environment.
  - **Local.** The `flock` is the owner: a second process on the host means the first is
    dead. Takeover runs before `clean_all`.
  - **Remote.** Ownership is the highest marker `owner/<locks>.<generation>` under
    `work_dir`, made by exclusive create at takeover. A late former holder's marker is
    lower and changes nothing.
    - Every recorded command writes its record, then reads the highest marker, and exits
      unless it is its own.
    - Takeover: create the marker, then apply the rules above to the records of lower
      markers, repeating until none is left, then clean.
    - Order makes it safe without a remote lock. A command records before it checks; a
      takeover creates before it lists. A command that passed its check was recorded
      before the marker, so the takeover sees it. One that checks after exits.
    - `build shell` (BUILD-14) is not a builder command: it is not recorded and not
      killed.
  - Startup order: lease, epochs (BUILD-16), the custody decision for results on disk,
    executor takeover, owed records, recovery of runs, cleanup, then jobs.
- **BUILD-20 — Tests.** Scripted time in unit tests; real processes and lease expiry in
  the periodic integration tier (hgl-ai#1942).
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
  - A result on disk only, the run still `running`, a restart on the same root. With
    the writer's epoch as `prev` in both buckets: published once, run and verdict. With
    another holder between in both: dropped. With another holder that installed the
    run epoch and stopped before the verdict epoch: dropped as a whole. In each
    dropped case the run is `abandoned` and the verdict the gate reads is `not-run`.
  - A committed result, the holder stopped before any receipt, then before the second
    of two: a successor on another root sends each recipient the committed result
    before it takes a delivery. The same with the final run trimmed out of retention,
    and with it rewritten by a seat's user: the same receipts, and the rewritten run
    is not replaced. The same with the holder's final run refused: the successor
    writes the final run from the owed record. A handed-off delivery: nothing is sent.
  - *One execution through retention.* A fresh-root successor completes an owed record;
    the final run is trimmed, also immediately after recovery restored it; then the
    original delivery arrives. It is acknowledged from the `sent` record, the step
    count stays one, and the record goes only after the confirmed acknowledgement.
    With the delivery never arriving, the record goes when the stream no longer holds
    its sequence.
  - *The gate, the run and the receipt agree.* A gate build stopped after the owed
    record and before the verdict: the successor writes `pass`, the final run and the
    original receipt, all the committed result. Stopped before the owed record, with
    the result saved on disk: a successor on the same root holding custody writes its
    own owed record, then `pass`, the final run and the receipt; a successor on a
    fresh root, and one on the same root without custody, leaves no final verdict,
    the run is `abandoned` and the receipt is that refusal. In none is a `pass`
    readable while the run or receipt denies it.
  - *A second delivery of the id while the first is owed.* Recovery marks A's record
    `sent`, retention trims the run, and delivery B with the same id arrives before A
    redelivers. With A's job: B is acknowledged, no step runs, no receipt is sent.
    With another `notify`: B is terminated, no step runs, B's recipient gets nothing
    and the record is unchanged. Then A arrives: acknowledged, the record deleted.
    The step count is one throughout, and A's recipients have exactly their receipt.
  - A second request reusing the id, head and builder with another `notify`, arriving
    before the original redelivery: it gets no receipt from the owed record and does
    not delete it; the first request's recipients get theirs.
  - A queued run cancelled while the builder is down, between delivery and claim: the
    redelivery sends the `cancelled` refusal to the validated requester, on the same
    root and on a fresh one (`restart_abandons_owned_runs_and_skips_cancelled_deliveries`
    keeps passing).
  - A lane with a seat's credential does not start, with the installed role grants;
    `doctor` names it. A `builder` user serves an ordinary job.
  - Local, the service killed while Git in `prepare` updates the checkout: the next
    start does not reach `clean_all` or a job while that Git is alive.
  - On a proving container, a wrapper that completed by itself, having left a
    background worker: the worker is killed, the record goes when the container is
    empty, and the roots are kept across a restart.
  - On a session executor, a wrapper that completed by itself, having left a worker
    that left the session and cleared its environment, invisible to any scan; restart
    the lane; the successor opens its slot; the worker then writes its former output
    path. The write lands in a replaced root and the successor's slot is untouched.
    The same for a command cut off by the takeover with its recorded session empty.
  - *Two slots.* One slot's step reads the shared fetch cache while another slot's
    fetch ends: the reader is not signalled and finishes. At a takeover a `build
    shell` reading a root is not signalled; a former holder's step is, under its own
    record only.
  - A `clean_all` that survives a failed kill: the successor builds under another
    `jobs.<n>`, and the survivor's deletes do not reach it. A fetch child cut off on a
    profiled macOS builder: the successor fetches into another `fetch.<n>`.
  - A takeover during a toolchain installation on a profiled macOS builder: the
    successor installs into another `toolchain.<n>` under that root's own lock, and
    its first step runs the toolchain of that root (`rustup which`), not the
    interrupted one. A rustup home the lane does not own: the lane does not serve.
  - *An unpinned checkout on a fresh toolchain root*: a checkout with a `Cargo.lock`
    and no `rust-toolchain` file, after a takeover replaced the root: the dependency
    fetch resolves and the first step runs, both with the provisioned default
    (`rustup default` in that root). With no configured default and none in the
    host's rustup home: the lane does not start.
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
5. `crates/build/src/exec/local.rs`, `toolchain.rs`, `crates/cap`: the launcher,
   records, containers, replaceable roots and the lane's own rustup home, local.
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
  pass, it lands each pull request in order (the forge merge at its approved head, `landed.log`,
  `main`, pins, `landed` notes) and takes the next batch. Platform results are recorded as
  the gate verdicts `hgl-ai gh land` reads.
- **BUILD-10 — Failure.** When a batch fails, the service bisects it (each half on the
  failing platform) to the pull request that breaks it, sends that author a `sendback` with
  the summary's errors, and goes on with the rest. A failure that no pull request explains
  (a toolchain, a flaky test, a full disk) goes to the build agent and holds the queue.
- **BUILD-11 — Releases.** A release is a merge-queue session for a version change: the same
  three-platform build, then the release workflow and the owner's tag (release tags stay
  with the owner).

## 3a. Nightly builds (hgl-ai#2001, hgl-ai#2003)

Install the `nightly-build` entry from `examples/hgl-fleet.toml` on the scheduler
alongside `fleet-health`. Upgrade builders and the coordinator, refresh hub
permissions and provision the tick durable before enabling the schedule.
The example runs daily at 02:00 UTC. On the coordinator, set
`fleet.nightly_repos` as in that example to include the compiler. Only
watched repositories participate. The farm itself stays enabled by default.

For each due slot the coordinator pins each repository's live forge `main`
and checks its active recipe byte for byte against `recipes/<repo>.toml`
on the farm's main branch. It reserves both cold Linux and macOS jobs in
`HGL_BUILD/nightly.<repo>.<due-unix-seconds>` before dispatch. The farm
keeps its original `nightly.<due-unix-seconds>` key. A duplicate or manual
tick resumes each pair independently. The
coordinator alone writes the record, including the platform, commit, recipe
revision, build ID, delivery sequence, start and outcome. A recipe mismatch
or unavailable lane records `not-run`. Nightly and release jobs require a protected
builder receipt or authenticated recovery for the delivery. They take no notify seat.

Fleet health checks the farm from schedule registration. For additional
repositories the coordinator records activation times in `HGL_BUILD/nightly.active`.
Absent runs count from activation, including periods with no tick. Existing
reservations remain visible across reactivation. For each repository, platform and period the controller gets one
alert after 24 hours without a start or result. A failure or `not-run` gets
its own alert, even if the run was already reported missing.
Send missing runs and builder faults to the operator. For test failures
record the last good and first bad commits, platform, test, build IDs and
log excerpt on the issue. For a confirmed serious regression apply the
[landing hold](protocol.md#4-notes) to affected PRs. Reproduce and verify
the fix with a targeted run, then confirm the full suite before closing.

### Compiler test tiers

Activate the recipe and enable the compiler schedule before landing the
compiler test split. Linux and macOS share `clippy`, `test` and `test-full`.
On nightly and release builds, verify that `test-full` replaces `test` and
that `sdk-full` (`macos-sdk-full` on macOS) replaces the plain SDK sample.
The macOS SDK steps run one case per admitted job, up to 12 plain or 10
sanitized cases, with one native build job per case. Older checkouts
already run the full suite without the new flags. On PRs touching native
inputs the only sanitizer steps are the runtime's build and its ctest. The
sanitized SDK cases (`sdk-sanitize-full`, `macos-sdk-sanitize-full` on macOS)
and sanitized macOS Core (`macos-core-cases-sanitize`) run only on nightly and
release builds (the compiler's issue 3783). Check a runtime change and a parser-only
change against the PR base when verifying rollout.

A pull request whose landing tree changes a path under the recipe's `[release]` `paths`
(the release note's directory) is a release cut (hgl-ai#2441). The delta is the merge of
the head onto the base against that base, as the builder compares it, and a same-head
rerun counts. The builder plans the gate build as the nightly: `test-full`, `sdk-full`
and `sdk-sanitize-full` (the `macos-` steps on macOS, with `macos-core-cases-sanitize`)
replace `test` and the plain SDK sample. Placement keeps as hard only the SDKs both
plans need. A recipe with steps
for a platform and no `[release]` step there, on any trigger, is refused. When every `[release]` `steps`
of its platform passed, the builder writes `scope=release` in its verdict (after
`scope=full`); that protected value, never the run record, is the evidence. A recipe it
cannot read stops the write. The merge gate, the land check and the final review dispatch
take a `pass` of a release cut only with it; a reduced pass is `not-run`, and a reused
pass of the same tree must carry it too. A change that cannot be classified (no Git read,
a conflict) accepts no `pass`. A release cut is gated whatever `verdicts_skip_paths` says,
at dispatch as at the gate. Other pull requests keep the reduced gate. A recipe with
`[release]` needs builders of recipe schema 7: activation refuses it while an older
reader is live, so a recipe declares `[release]` only after a builder that reads it is
deployed; the compiler's recipe declares its release notes (`docs/releases`) and the
nightly's steps of each platform. The merge gate, `build gate`, the ahead and
Ready schedulers, the land check and the Land citations all classify the cut, and a cut
precedes a `verdicts_skip_paths` exemption in each. Only a caller that gives the verdict
read no landing trees (`InspectAhead`) does not.

### Earlier builder timer proposal (hgl-ai#766, superseded)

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

Run `cargo run --locked -p hgl-ai-ci -- image build all` from a Linux
checkout with rootless Podman. Use `builder` or `seats` in place of `all`
to build one role and its toolchain, or `check-base-sources` to classify the
base image's Ubuntu sources only. The command prints the local tag and
OCI manifest digest for each image. It checks the installed versions offline
as the role user on a read-only root, including a deliberately wrong NATS pin,
and runs the builder image's native and container lanes on the same commits.
`image context` builds hgl-ai from the files `containers/context.ignore` admits.

`containers/versions.toml` lists supported native platforms, the Ubuntu
base digest, Ubuntu package names (with any minimum versions), Rust toolchains and CLI pins.
Pass `--artifact-lock FILE` to the build to select another lock. Its
`artifact_sources` path is relative to the lock and names the NATS URL template,
Ubuntu source families and mirrors, base repository, agent archive origin and
local image tag prefix. Copy both files to change a mirror and retain the digests.
CI selects the same NATS inputs with the `ARTIFACT_LOCK` repository variable
and `image nats PLATFORM`.
Source URLs are credential-free and appear in build output.
The Linux deps recipe selects the uv URL and SHA-256 for the host architecture
from the step environment.

Ubuntu packages carry no exact versions (hgl-ai#1554): Ubuntu removes superseded
`-updates` and `-security` versions, so an exact pin stops resolving after each
security update. Each install stage takes the archive's current versions from the
Azure, archive or ports mirrors in turn; APT verifies them with Ubuntu archive keys.
`[apt_minimum]` sets a floor (dpkg `>=`) only where one is needed, each with its
reason; the install and the image check fail below it. For traceability the build
output lists every package each stage installs with its version, the image check
prints the requested packages' versions, and the image keeps its full list in
`/usr/share/hgl-ai/ubuntu-packages.txt`.
The static
`hgl-ai` binary is built from this checkout with Cargo.lock. Update its
version in the image lock when the workspace version changes.

The recipes accept `HGL_SDK_HGRAPH` and `HGL_SDK_HGRAPH_DEPS` at runtime.
A supplied conda prefix must appear at its original build path. SDK placement
and registry selection remain open on hgl-ai#384.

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
manager environment. Its isolation probes run the image's own
`/usr/local/bin/hgl-ai __podman-probe` inside the container, as the container
user and through `hgl-builder-step` as the step user; they report by exit
status only. An image older than this probe fails both probe checks until it is
rebuilt from this revision. From a client, compare the same pushed commit and imported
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
