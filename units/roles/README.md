# roles

`roles turn --request FILE --json` runs one implementor turn. The bridge
supplies the binding, deliveries and task context. It publishes the returned
messages and merges the returned parts of the handoff. The role has no hub
connection. Soft warnings go to stdout while the model runs. Decisions come
from the bridge on stdin.

The role takes the tree from `tree make` and the session directory from
the adaptor's `where`. Only those directories are writable under cap.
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

Run `sh ci/v3-gate.sh roles` from the repository root. Integration tests
run the built command against real Git and a bare remote with the kit
players for tree, cap and seat.
