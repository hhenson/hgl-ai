---
name: hgl-landing
description: Run or verify the HGL fleet landing stack on the forge, including admission, Ready restacking, exact-tree gates, controller handoffs, and unattended landing acceptance.
---

# HGL landing

Use the fleet Forge as the record for PRs, receipts, and merges. Read ROLE-2,
ROLE-11, ROLE-20, and ROLE-26 in the hgl-ai checkout's `docs/roles.md`,
BUILD-15 in `docs/build.md`, and `skill/controller-runbook.md` for the
source rules. Read `hgl-ai runbook show` for active hub rules and reconcile
live state on every takeover.

## Publish merged runbook changes

Hand off to the owner for the guarded CLI procedure in `docs/owner.md`
§5. Compare the active revision, archive, fleet duties, rendered policy
and cadence before approving that exact preview. Reconcile a changed
base or policy before trying again. Use the separate guarded archive
repair if only the active copy exists. Verify both copies after writing.

## Manage the stack

- Count each task once through verified landing or explicit termination.
  Pace admission by landings and downstream capacity. Respect pauses.
  Until #2268 is enforced, reconcile held slots separately from picker
  output. Only repairs to a current landing fault or to a specific item's
  landing blocker can exceed the cap. Record the reason and follow tick
  step 5 for claimability, capability and seat checks even at the cap.
- Add each canonical Ready at the live head to the linear stack immediately,
  even on conflict. Record position and conflict, send resolution to the
  author and retain the slot. Recover missed Ready entries each tick.
  Reconcile duplicates and withdrawals first.
- Verify `hgl-ai gh train order REPO show` against the Ready stack. Use
  `set`, `move` or `remove` after an in-flight landing settles. Keep true
  predecessors first. Advance independent clean work past delays when
  useful. Withdraw stale or out-of-order asks before asking for the new
  front. Apply stack order on both manual and automated paths. Use clean
  receipt order only for independent work outside a stack.
- Record the exact reviewed head, main, approved predecessor and projected
  tree. On predecessor or head changes reproject successors and refresh
  affected reviews unless ROLE-11 carry is proven. Route hand resolutions
  for review. Allow eligible protected `at_ready` builds alongside review
  under ROLE-10 and BUILD-15 (default unless disabled). Require clean
  review and applicable exact-tree protection before handoff. While
  #2274 is pending, compare the coordinator projection with the approved
  tree before dispatch. Stop on divergence and reconcile first. With ahead
  enabled the coordinator snapshot controls order and an absent target can
  build on main alone. Only with ahead disabled can the explicit sequence
  `hgl-ai build gate REPO --ahead PR@HEAD ...` set the projection.
- For fundamental rework record head, dependencies and reason. Hold the
  withdrawn item, all still-blocked dependents even after clean restacks,
  and affected batches before withdrawing their asks. Exclude them on both
  paths, retain slots, send findings back and restack independent work.
  Re-enter on corrected canonical Ready. Check dependencies before lifting
  withdrawal holds. Require refreshed review and gates, including a rebuilt
  batch head and its own evidence for affected batches.

## Land and reconcile

1. At the approved position, verify the exact head, live Forge main, and
   resulting tree. Use the current recipe and required protected platform
   verdicts for that tree. A speculative verdict becomes landing evidence
   only when it verifies against the live landing tree. Reuse valid evidence
   and request only missing gates. A different projection calls for
   reconciliation before another dispatch.
2. Run `hgl-ai land check REPO PR HEAD`. For owner-authored PRs the
   controller verifies every applicable prerequisite under tick step 9.
   Prerequisite 7 refuses these authors by design. Give the owner the exact
   force-merge command with verified evidence and stop without a Land ask.
   For ordinary PRs require all nine prerequisites before proceeding.
3. The controller sends an authenticated note to `operator` beginning
   `Land: REPO#PR head SHA` with `Builds: PLATFORM ID, ...` or
   `Builds: none` only where the protocol permits. Verify the exact retained
   ask via `hgl-ai land pending --json`, including before retry after a lost
   reply. Reconcile any merge first.
4. Recheck live main, head, order, holds and recipe. Run
   `hgl-ai land verify-builds REPO PR HEAD --tree TREE` without build IDs
   so the verifier reads the current ask's citations. Immediately before
   writing, confirm via `hgl-ai land pending --json` that the same sequence,
   repository, PR, head and citations remain open. Stop and reconcile any
   change, withdrawal or failed read. Until cutover the retained operator
   uses `forge-land.sh` as lander with the expected closure guard.
5. Verify the Forge merge and intended closures. Reconcile the single
   landing record, recipe/pin effects, and author notification where
   applicable. Confirm the slot release, reproject the next candidate, and
   act on the next eligible handoff. A status request is an observation of
   that work.

## Preserve quality in automation

Use the same evidence and decisions as the manual runner. Verify that the
service refuses missing evidence without landing writes, lands one eligible
PR once, records the exact merge and its required effects, and recovers
safely after partial execution or a lost reply. Reconcile the recorded ask
and merge before retrying with uncertain publication. An old head or base,
a changed order or hold, and stale or incomplete reads must exercise the
appropriate revalidation or refusal path.

Verify these transitions without a status prompt.

- Canonical Ready enters the stack even on conflict. A tick recovers a
  missed Ready. At clean review reconcile the selected tree and active
  recipe, reuse matching verdicts and request only missing gates.
  Test both a completed Ready gate and one still running without
  duplicating work.
- A newer head or a changed predecessor triggers a new projection.
  Identical-tree evidence can carry. A changed tree needs matching evidence.
- A withdrawn item keeps its slot and its true dependents wait while eligible
  independent work advances. Its corrected Ready head can rejoin.
- A green exact position becomes an actionable landing once. A retry
  reconciles any existing handoff or merge before it sends or writes again.
  A verified merge releases one slot and advances the stack.

Track canonical Ready to stack admission, clean review to dispatch
for gates still missing at review,
and actionable handoff to merge. Report the actual blocker for a waiting
PR. Follow #2153 per repository. Stop retained script execution before
enabling the service. Confirm service stop and lease release before manual
rollback. Record a refused ask without landing writes and one protected
merge with matching Forge, hub and mirror SHA, one ledger entry and one
notification. Require #2148's 24 hours with owner and operator disconnected,
covering landing, deployment, gate measurements and fault handling.
