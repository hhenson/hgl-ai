# Task branch and wrong-branch mending

A task has one authoritative branch name: `doc.forge.branch.v1`, stored at `doc.forge.branch.<repo>.<issue>` (hgl-ai#8803, hgl-ai#8865).
The handoff, the turn request and the host's tree record are copies of it and lose against it.

- Before opening a writable implementor or pin-updater tree, roles reads `doc.forge.branch.<repo>.<issue>` through the bridge relay.
- When the document matches the task's repository, issue and life, roles passes its `branch` as `create.branch` to `tree make`.
- On a fresh host or after `tree remove` and `tree reopen`, that claimed branch overrides any stale branch in the handoff or the host's removal record.
- When an existing checkout is registered on another branch, `tree make` refuses or reports a branch mismatch without mutating the tree, and roles retries `tree make` without `create.branch` so the existing tree opens normally.
- At round end before pushing (including owed pushes, pin turns, pass/override and unsent Ready paths), roles compares the checkout's registered branch against the claimed branch.
- When they differ, the checkout is clean and `HEAD` contains the claimed branch on `origin`, roles pushes `HEAD` to the claimed branch, switches the clean checkout to it, registers it via `cmd.tree.set-branch.v1` under the turn's active user and updates `work.json`.
- A dirty checkout or an active Git operation switches nothing and pushes nothing.
- When the work does not contain the claimed branch on `origin`, roles refuses once naming both heads, emits no Ready and switches nothing.

## Wrong-branch Ready mend (`cmd.roles.turn.v5`)

A `cmd.roles.turn.v5` `request.mend` mends a wrong-branch Ready refusal (`evt.forge.refused.v1` with `cause: "branch"`, `to: "worker"` and `expected_branch`) with no note and no model turn.

- Structural and schema violations in `request.mend` fail request parsing (exit 1).
- Semantic mismatches (task, life, head, PR, `expected_branch`, `ready_authors`, or non-worker refusal) end `prep-failed` (exit 0) before touching any tree.
- When the checkout is clean, stands at `ready.env.about.head` and contains `mend.branch.branch` on `origin`, roles pushes, switches, registers with `cmd.tree.set-branch.v1` and emits one `evt.roles.ready` preserving every field except `body.branch`.
- Any failure (dirty checkout, wrong `HEAD`, divergence, uncertain push or `set-branch` refusal) emits no Ready, sets `failure.ready_refused` with `ending.kind: "crashed"`, sets `record.mend` and never sets `forge_has: false` or `owed_host`.
