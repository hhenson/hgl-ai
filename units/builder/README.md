# Builder

Builds a pushed unit head or a gate merge. A passing build includes the
programs and release test files. The tester runs them.

Ported from v2 at `d7c9aae8c2aa433fae99d4eed35cde1fc1e745fd`.
The matching source map and the reasons for adapting the service, CLI
and launch boundaries are on #2406.

| v2 source | Builder |
| --- | --- |
| build service, publication, admit and jobs | service, service/owner, lane, admit and the integration proof |
| build driver, selection, exec, parse, summary, log, store, live and lock | same modules, including the scripted driver, executor and parser tests |
| build-client recipe, request, summary and selection | recipe, request, client (including preflight) and placement |
| cap remote helper, LAN resolver and process records | cap, lan, procs and exec |
| build and builder commands, build speed | cli |

The kit owns delivery and override records. The build document holds the
ask and result. A private admission document names the execution for a
fingerprint. Read the original execution's replacement marker before
using any answer. Only a builder's private log index contains log paths.

## Running

`hgl-ai-builder builder serve` reads the kit's hub settings and
`[builder]`. Set `host`, `root`, `contracts`, `toolchain` (the installed
compiler fingerprint), `tree` and `checks`. The last two are executable
paths. `HGL_AI_CAP` selects the cap program. Optional `sdk`, `git_urls`,
`resources`, `rust_default` and `remote` configure the executor.

For an SSH lane set `host` to the executor's name. The proxy holds the
records, logs and packed artifacts. Set `remote.root`, `remote.tree`,
`remote.checks` and `remote.cap` to paths on the executor. The lane checks
all three commands there before taking ownership. Tree owns the checkout
and its removal. The proxy stages requested inputs in remote scratch.
SSH steps use cap on Linux. macOS needs a native builder and Windows
awaits the three commands (#2596).
For local step admission set `resources.concurrency`. An optional
`resources.step_pool_gib` caps the pool after the host reserve.

Set `sccache` to the local wrapper executable and run a server outside
the step sandbox per compiler and platform. Set its `SCCACHE_DIR` to
`<root>/sccache/<namespace>` and `SCCACHE_SERVER_UDS` to `socket` there.
The namespace is the hex SHA-256 of the platform, toolchain fingerprint
and trimmed Git listing of the root and unit Rust pins, separated by NUL.
Cold and measurement builds and lanes without a listening server bypass
the wrapper.

The build group accepts `run --request FILE`, `again ID`, `status ID`,
`list`, `log ID`, `speed`, `shell ID`, `recipe FILE`, `recipe activate UNIT`
and `override WAY ITEM [STEP] --reason REASON`. The operator sends both
override and recipe activation requests under the operator identity.

At task end the builder runs `tree remove KEY --json`. If tree reports
`not-on-forge`, the builder acknowledges the event and saves the pending
cleanup. The task's logs and artifacts remain available across restarts.
Only the operator's `tree-remove` override passes `--salvage`. It records
the path tree returns for saved work and finishes pending cleanup, keeping
any artifacts still used by a successful build of main.

Until #2411, run `builder drain`, `retire`, `resume` and `handover` on
the builder host as the service user with the same host file as `serve`.
These four controls use the builder's hub identity to update its private
control record at the revision read.
A run returns the build id. There is no foreground build or wait command.

## Test programs

Cargo test programs are in `pack/tests/<name>`. Where targets share a
name, the integration test takes that path first, then the library, then
the binary. Other programs take a target kind suffix such as `.bin`.
A tracked `tests/<name>/` directory that would overwrite the program
travels intact under `pack/test-sources/<name>/`. Additional outputs for
the same target kind go under `pack/variants/<index>/`.

## Proof

Run `sh ci/v3-gate.sh builder`. The integration feature uses real Git
and child programs, one worker and the kit's hub in memory. The cap,
checks and tree programs are fixtures. No live JetStream is needed.
The player asks one worker with saved build records, logs and artifacts.
The integration test compiles a Cargo binary and a failing test program.
It checks the packed executables, progress, one result, fetching a
program, reuse, replacement and asking again. The test program and the
release test recipe are packed without running either.
