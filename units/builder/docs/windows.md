# Windows

## One local step on Windows

On Windows x64 MSVC, `hgl-ai-builder build-one TREE STEP` reads
`TREE/recipe.toml` and runs the named Windows step in PowerShell, under
the step's `cwd`. Recipe variables apply first, then step variables. The
builder joins the kit's private kill-on-close Job Object before starting
PowerShell. All three local modes limit each step's total committed memory
to `memcap_gb` (default 32 GiB). The Git fetch job uses the default.
Windows refuses allocations beyond the limit. The step's exit code still
determines its result.
If setup fails, the step never starts. The builder returns PowerShell's exit
code. A supervisor outside the job holds the checkout. After builder exit
or forced termination it ends remaining job processes and waits for the
job to empty before releasing the checkout. If the supervisor itself dies
during a step, kill-on-close ends the job and a nonempty checkout lock
file blocks reuse until cleanup is verified.

Use a trusted, writable prepared tree on a local drive with its tools on
PATH and prerequisites in place. The builder reserves
`TREE/.hgl-ai-checkout.lock` before reading the recipe. A second invocation
on that tree fails while the supervisor holds the lock. The tree, recipe, step
directory and locks must be free of reparse points, including their parents.

On Windows the builder root has separate locks for intake (`builder.lock`)
and each build (`live/BUILD_ID`). Giving up intake leaves a draining builder's
build and checkout locks intact. Lock files stay in place. Windows releases
the locks when the handles close, including on forced process exit.

`build-one` runs as the caller with the caller's environment, without
checkout, isolation, time limits, packing or fleet service.
Run `cargo test --locked --features integration --test integration_installed`
to exercise an offline build, a compiler error, both cleanup paths, lock
contention, the limit seen by a PowerShell child and junction rejection.

### Local Windows service on a prepared tree

`hgl-ai-builder builder serve --prepared ROOT TREE` takes one trusted
checkout per instance. Use a private, writable local root. Keep instances
sharing it in the same Windows session. This mode uses local input and
output only. It neither fetches a commit nor joins the fleet.

The first reply is `{"status":"active"}`, preceded by
`{"status":"standby"}` if another instance holds intake. Send one JSON
object per line on stdin and read one reply per line on stdout. Step
stdout is discarded. Diagnostics go to stderr.

| Request | Effect |
|---|---|
| `{"cmd":"run","id":"20261227-110000-123456","step":"compile"}` | Claims the build ID and checkout before reporting `running`. Reused IDs and busy checkouts are refused. |
| `{"cmd":"status"}` | Reports intake state and the number of this instance's owners. |
| `{"cmd":"status","id":"20261227-110000-123456"}` | Reports the build across restarts and handovers. |
| `{"cmd":"cancel","id":"20261227-110000-123456"}` | Signals the owner, even on an older instance, and returns the settled result. |
| `{"cmd":"wait","id":"20261227-110000-123456"}` | Blocks this input stream until the result is available. |
| `{"cmd":"drain"}`, `{"cmd":"resume"}` | Refuse or resume new work. Running builds continue. |
| `{"cmd":"handover"}` | Releases intake, replies `handover` and exits once its owners finish. EOF does the same without a reply. |

Each owner holds its file in `ROOT/live` through job cleanup, checkout
release and the local result write. A successor can use another tree
while that owner finishes. Killing the service stops its unfinished jobs.
An admitted ID left without a complete final result or a live owner reads
as `stopped`. Completed steps report `pass` or `fail` and their exit code.

A step that reaches its `time` (default 60m) is ended with all its
processes and reports `fail` without an exit code. Its checkout is then free.
This holds for all modes of `builder serve`.

### Fetch and publish on Windows

`hgl-ai-builder builder serve --fetch ROOT SOURCE` uses the same local
service controls. Supply a local Git repository or a credential-free
HTTPS URL at startup. Use a private root and only trusted commits. The
recipe runs as the caller, without sandboxing or fleet enrollment.

Send `{"cmd":"run","id":"20261227-110000-123456","head":"<commit>"}`
with the full lowercase Git commit ID. The owner fetches into a new
`ROOT/jobs/ID/src`, checks the fetched and detached commit IDs and the
clean tree, then runs the root `recipe.toml` in order for Windows x64.
An unavailable revision ends as `not-run` without running a recipe, and so
does a fetch that takes more than 60m. A
failing step ends the build with its exit code. One that reached its time
limit says so in its log and as the step's `reason`. Tools must be on PATH.
SDK, archive and additional Git dependency staging are unavailable here.

Steps receive `HGL_AI_BUILD_ID`, `HGL_AI_SRC` and `HGL_AI_BUILD_DIR`.
Declare artifacts relative to the step directory or under
`$HGL_AI_SRC/` or `$HGL_AI_BUILD_DIR/`. The last component accepts
`*` and `?`. Each pattern must match. Each step may keep 100 regular
files totaling 256 MiB. Reparse points, multiply linked files and
colliding output names are refused. If one path of a step is refused, none
of that step's artifacts is published. Those of earlier steps stay.

The `env` of the recipe and of a step can refer to these three variables,
`CARGO_TARGET_DIR` and `CARGO_BUILD_BUILD_DIR`, as in
`CACHE = "$HGL_AI_BUILD_DIR/cache"`. A value set there wins over the
builder's.

`wait` and `status` return the published result, including the requested
head and whether it was verified. A single rename exposes
`ROOT/results/ID/result.json`, `build.log` and `artifacts/STEP/` while
the owner holds both locks. The combined log and each step's log are
redacted, whatever their length. A line of 4 MiB or more is withheld, and a
byte that is not UTF-8 reads as `?`. Workspaces remain under `ROOT/jobs`
after completion.

### Windows artifact builds over the hub

`hgl-ai-builder builder serve` takes `host`, private `root`, `repo`, `unit`
and trusted `source` from `[builder]` and connects with `[hub]`. It accepts
operator `req.builder.run.v2` artifact requests for that Windows x64 unit.
The source and fetch restrictions above apply. The root recipe must
name both the configured repository and unit. Hub builds fetch history
to identify the last first-parent change to the unit, ignoring kit-only
lock refreshes. The special `release` pack is unsupported here.

A step named `pack` must
publish `tests.toml`. That step preserves subdirectories such as `tests/`
and `bin/`. The tester takes the pack from the successful build event.

The service takes only requests addressed to this `host`, health included. It
never takes shared requests, which stay for the other builders, also during
standby and handover. With no other builder they get no answer. The caller of a
log or artifact request can leave the host out: another builder then passes it
on to the host in the build's record while this service gives the kit's sign of
life (`doc.builder.alive.<host>`), and else refuses it with the reason (#6397).
That sign offers the service no shared builds.
`build run --platform windows --host HOST` and the operator's `build log` and
`build artifact` of a Windows build name it. They fail at once if that builder has given
no sign of life, or if another builder's newer sign shows that its own no longer holds.

At the start of each build the service passes its `[kit] job_look_again` in force,
a live override included, to the process that owns the build. That value holds for
all jobs of the build. The local modes and `build-one` read the host file for each job.
`HGL_AI_LOG=hgl_ai_builder=debug` shows on stderr the value for each job of `builder serve`.

The service answers health, step log and artifact requests. It resumes
pending build records after restart and reuses completed publications.
A build whose result is over 4 MiB ends as `not-run` with the reason that its
inventory exceeds the hub limits. One without a result reads as interrupted.
Start the replacement alongside the old service. Standby answers health
and published reads. Ctrl+Break to the old service group drains its current
build and leaves queued IDs for the replacement.

For Windows Service Control Manager (SCM), use
`hgl-ai-builder.exe builder serve --service` in each own-process entry.
A and B share the builder account, `HGL_AI_HOST_FILE` and root. Both report
running once healthy, including standby. Check the instance ID from `up`
against health to identify the active builder. Stop or preshutdown drains
like Ctrl+Break. The old builder holds `builder.lock` through drain. Set
`[kit] scm_stop_hint` to cover the longest build left to finish.

### Roll back the Windows hub service

Before running a release without the pending index, stop both instances.
With the current binary and the service's host file and account, run
`hgl-ai-builder builder prepare-rollback`. Proceed only on success. The
command takes the intake lock and removes this host's backfill checkpoint.
Start only the older release until the next upgrade. If a newer instance
started in between, stop both and repeat the command.

An older release can acknowledge work without indexing it. If it ran
without this procedure, run the same command with both instances stopped
before restarting the newer release. Its first takeover scans the build
records again and recovers any pending work.
