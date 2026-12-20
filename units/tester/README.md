# Tester

Runs the packed programs of a passing unit build. A release run reads
the whole platform recipe in `artifacts/pack/tests.toml`. Nightly ticks
select the night-only suites on the newest artifact of each unit.
Named runs can repeat a test. Only release runs produce verdicts.

Copied from v2 at `5d60fb4daba39ed7ed9fe02f3c1be9c20906ca61`.
The shared run path uses the landed #2406 port of v2
`d7c9aae8c2aa433fae99d4eed35cde1fc1e745fd`. See #2405 for the split.

| v2 source | Tester |
| --- | --- |
| build driver, schedule, admission, step and scripted tests | driver and driver/ |
| build exec, records and orphan handling | exec, cap, container and procs |
| build parse, summary, log, store, live and lock | same modules and parser fixtures |
| build service, jobs and admit | service, lane, plan, admit and integration |
| build-client recipe, summary, flakes, request and store | recipe, client, flakes, plan and service |
| build command | cli and render |

The kit owns delivery. The hub run document holds the frozen ask and
result. The admission document points at the run that did the work.
Fresh marks that run replaced before dispatching its successor.
Restart finishes pending sends and ends interrupted work as not run.

## Running

`hgl-ai-tester test serve` uses the kit hub settings and a `[tester]`
section with `host`, `root`, `contracts` and the `tree` executable.
`resources` and `sdk` are optional. `HGL_AI_CAP` selects the cap program.
Task output lives in the task's place. Only the local log index records
its path. An applied close or landing releases the place through tree.

Run `cargo test --locked` for unit and contract tests. With
`--features integration` the suite also runs the installed command and
packed programs with the kit hub, a simulated builder and test doubles
for cap and tree. It uses no live JetStream.
