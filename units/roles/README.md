# roles

`roles turn --request FILE --json` runs one implementor or reviewer turn. The bridge
supplies the binding, deliveries and task context. It publishes the returned
messages and merges the returned parts of the handoff. The role has no hub
connection. Soft warnings go to stdout while the model runs. Decisions come
from the bridge on stdin.

The role pairs each successful `tree make` with `tree free` for the same user.
An account-local task lock covers both commands so a concurrent retry
cannot release the active turn's claim. If release fails, the role keeps
the commit and push facts and restores the previous waits.
The implementor can write the checkout and the session directory from
the adaptor's `where` under cap.
A journal beside the checkout records the writer and starting head before
launch. The bridge supplies the end envelope ID in `owed.turn` to finish an
interrupted round. A refused push leaves the local commit pending and the
last pushed head in the handoff. If the commit itself is blocked, the role
checkpoints the earlier writer's eligible changes before launching a repair.
If that checkpoint fails, the role keeps the earlier writer's journal and
refuses to launch the replacement.
Rejected and conflicted paths stay in the checkout. The repair starts at
the checkpoint and carries its own writer's stamp. A round end alone runs
no model.

Inside the turn, `note send --kind ready --body-file FILE [--unit UNIT]`
requests a release build at the pushed head. The unit defaults to the
repository name. A local acknowledgement has sequence zero. The role
records the requested build ID in `asked` and checks the tester's `build`.
The bridge assigns the envelope ID separately (#2565). Only a matching
tester pass on a clean, pushed head yields Ready, without running a model.

## Review

A reviewer takes the task by issue at the head of one `note.review.v2`.
The PR number comes from the note. Only the binding's session directory
is writable. A later round can resume that worker's session. It checks
the delta only when the earlier commit is available, the head changed
and both main and the stack predecessor match the earlier scope.
Roles returns run proof even when the receipt fails. Round one always
starts fresh with the task thread, including a retry with that binding.

Roles pins a branch base from origin once per review or uses the requested
commit directly. It supplies the Git patch on stdin so the model needs no
access to the shared clone. A full review uses the merge base. A stack or
fix delta starts at its exact predecessor. An unreadable patch or a prompt
over 16 MiB fails preparation.

`note send --kind receipt --body-file -` takes one JSON review on stdin.
The role checks the receipt against the request, binding and clean checkout.
It returns the event only after a successful run and a final checkout check.
The bridge publishes it and the forge posts it. No task round end runs.

## Source

Moved from v2 at `9176d7662c1a0b140d9fd489eb2748e4d367b543` for #2487.

- `crates/tree` supplies work, Git, locking and recovery with their tests.
  The role calls the round end directly in place of the v2 work CLI.
- `crates/roles` supplies the turn, prompt, task class, note checks, soft
  limits and bounded audit. The kit commands and bridge request replace
  linked services, session selection and direct publication.
- `crates/bridge` supplies the per-turn listener. `crates/hgl-ai` supplies the
  in-turn note client and target checks. Redaction comes from `crates/proto`.

The v3 binding, request and result conversion, two-part handoff, and
Ready on a tester pass are new. Roles reads the summary in the adaptor's
optional `capture` file under the binding's `captures` directory (#2501).
It also accepts inline `handoff` or `summary`. On failure or missing text
it omits the model part. Usage fingerprints the binding account because
the run result gives no vendor account identifier (#2566).

For #2654 the review cases come from v2 at
`564092aba6cbcb1e934fbae7079941e4eb86914e`. The review checkout, launch,
completion, prompt and note checks in `crates/roles` use the same command
boundaries as #2487. The task and recipient checks of `crates/hgl-ai`
now use the binding and delivery. `ReviewReceipt` from `crates/proto` takes
worker parts. The round, receipt, lock and real Git tests follow those changes.

Excluded v2 tests for this slice include review sets and latest-of-many
creation (one PR and delivery), detached merge creation and removal
(tree and #2655), wide audit and controller routing (separate roles),
publication and retry (bridge), and writer branch reuse (implementor).
Invalid stamps fail before launch. A missing earlier commit widens the review.

Run `sh ci/v3-gate.sh roles` from the repository root. Integration tests
run the built command against real Git and a bare remote with the kit
players for tree, cap and seat.
