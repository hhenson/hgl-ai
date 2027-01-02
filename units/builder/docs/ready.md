# Ready builds and the comparison base

## Ready builds on current main

Each repository defaults to `head`. To opt in, set the same live host-file
setting on all builders that serve the repository once every reader is
deployed ([Ready on current main](../../../contracts/README.md#ready-on-current-main)):
testers accept `evt.builder.built.v4`, state, release and deploy accept both
`evt.builder.built.v4` and `evt.tester.verdict.v2`, and the coordinator
handles Ready conflicts and `evt.tester.verdict.v2`. The gate proof readers
in lander and the forge receiver also have version checks.

```toml
[builder.waits.ready_mode]
hgl-compiler = "merged"
```

Set the value to `"head"` or remove the entry to return to head-only builds.
The builder reads the choice when a Ready gets its slot. In `merged` mode
it fetches main in a detached pool checkout and records the commit before
asking tree for the same merge as a gate. The branch stays untouched.
A Batch tip keeps its existing checkout policy. A build that changes hosts
or waits again keeps its choice. Later landings trigger no new work for
that Ready.

A merged Ready uses the build recipe at the pinned main commit, just
like a gate. The merged checkout supplies the test list and matching
dependency revisions under [the pin rules](recipes.md#the-pins-of-a-build).
The rules for targets with a reviewed plan still apply. The v4
result names the author's `head`, the pinned `base_sha` and the merged
`tree`. Tests use the packed files of that build. A merge conflict ends
before any step and publishes `evt.builder.not_run.v1` with `conflict.head`,
`conflict.base_sha` and the first 20 distinct conflicting paths in UTF-8
byte order. Coordinator handles notification by head.

## Comparison base

A step with `HGL_AI_REQUIRES_BASE` in its env receives the job's
prepared base as `HGL_AI_BASE_SHA`, or `none` without one. The recipe
and caller cannot set that variable. A gate or merged Ready prepares its pinned
base, and a head-only Ready prepares the commit it compares against (the merge base
of its head and `main`, recorded in `base`). Without a comparison base,
a strict step (any value other than `fallback`) is skipped with that
reason and the build is not red; a `fallback` step still runs its own
comparison. On an implicit iteration with no base, placement ignores
the strict step's SDKs and tools, and does not pick a host where
nothing else would run. Such a build has not run in full. A marked
recipe adds the base to the work and admission identity. Without a
base, a fallback may read a ref that moves while it runs, so the job
shares and replays no result. Its Ready result answers a gate only when
the Ready job had a prepared base, and only for that exact base
(#5687).

In `[builder].judge_repository`, a Ready build at a Batch tip stores no Ready key. Its gate
must prove the chain and routing PR first. Other repositories also omit
the key at a Batch tip when the Ready pass could answer a full gate.
Every non-`repository` unit uses `ready.v7`. For `repository`, unjudged
full plans use `ready.v6`, while non-full plans and
`[builder].judge_repository` keep `ready.v5`. A gate accepts only keys from
the policy that applies to it.

## The steps of a whole repository

A gate or Ready build of the unit `repository` has one plan for the steps of
both recipe files (#3548): the landed `recipe.toml`, with the checkout's pins
(The pins of a build), and the checkout's own `tests.toml`. It follows v2's
rules for `on`, `paths` and `needs`. `inert` is read from `recipe.toml`,
`[release]` from `tests.toml`, and each counts for both files. No other build
has a plan, and no path leaves out a step of one.

- A gate or merged Ready is compared with its base, head-only Ready with the merge base of its head and
  the fetched main. The record and the event name that commit in `compared`,
  and `test_plan` has a row for each test step of this platform and processor.
  Reused work has both too. These results use `evt.builder.built.v2` except for merged Ready results, which use v4.
- No path leaves out a step if the change touches `recipe.toml` or
  `tests.toml`, if `full` is asked, or if any part of the comparison gives no
  answer. In the last case `compared` is absent.
- A change to a `[release]` path runs the night's steps. So does a build
  without a comparison if there is a `[release]`, since it may be such a cut.
- A step name in both files, also with the candidate's `recipe.toml`, ends the
  build as not run. To move a step to the other file, give it a new name.
- `compared` and `full` are part of the work key if a step of either file has
  `paths` or there is a `[release]`: the same tree on another main is other
  work. A Ready result answers a gate only for the same `full`, and not if it
  is older than this rule.
- No step is offered the changed paths (`HGL_AI_TEST_SELECT`): each that runs
  runs whole. `tests.toml` is packed even if every step is left out.
- Placement does not read `tests.toml`. It chooses a host without counting the
  SDKs that only a night's build step needs.
