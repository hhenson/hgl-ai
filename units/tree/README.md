# tree

Moved with tests from v2 `main` at `96f595fd1f04a002f9e6fa3b825232375ef8ba10`
(#2394). Sources are tree, proto's task records and validation, bridge's turn
lock, config's lock directory, seatbelt's confined removal, the builder's
checkout and clonefile copy, and the local tree commands. Only the kit is linked.

The binary takes the words after `hgl-ai`, including `tree`. Its host file's
`[tree]` table supplies `host`, absolute `work_root` and `clone_url` with a
`{repo}` placeholder. Optional `branch_prefix` defaults to empty and
`stale_after` to `3d`. Listing is local. Staleness uses age only.

Under the work root, `.tasks/<repo>#N` holds the primary tree and its
`-test`, `-debug` and `-gate` siblings. Each directory has `src`, `build`
and `tmp`. The first copy seeds its build directory from the idle build
output of the primary tree. Main builds use `.main/<repo>`. One bare clone
serves the repository. Legacy seat directories still list, rebind and remove.

A stable lock serializes changes to the place. `make` and `copy` leave the
tree's user in `user.json` until a matching `free`. A reviewer needs `at`.
To replay a gate in test or debug, supply `from_build` and the finished
builder summary in `build_result` for comparison with both merge commits.
Tree has no hub identity and stores no build records.

Ordinary `remove` checks every claim and verifies worker edits and commits
against Git. `remove PLACE --override` saves recoverable work outside the
place before removal. Renaming the whole place commits removal. A retry
finishes Git cleanup and leaves a mark for the task.

Run `sh ci/v3-gate.sh tree` from the repository root. The integration
feature exercises the binary with isolated local Git repositories.
