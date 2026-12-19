---
name: hgl-landing
description: Run or verify the HGL fleet landing stack on the forge, including admission, Ready restacking, exact-tree gates, controller handoffs, and unattended landing acceptance.
---

# HGL landing

Use the fleet Forge as the record for PRs, receipts, and merges. Read ROLE-2,
ROLE-11, ROLE-20, and ROLE-26 in the hgl-ai checkout's `docs/roles.md`,
BUILD-15 in `docs/build.md`, and `skill/controller-runbook.md` for the
source rules.

On every takeover, reconcile live state before applying policy. Compare raw
revision N from `hgl-ai runbook show --json` with the full archive from
`hgl-ai runbook show --revision N --json` on the same hub, including cadence.
Use N only on an exact match. If its archive is explicitly absent, N is
pending. Verify the immediate predecessor N−1 and confirm the controller
is serving that policy and cadence before using it. Otherwise pause for
owner repair. Stop on conflicts, gaps or unreadable state. Follow the
takeover and recovery checks in `docs/owner.md` §5.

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
- Apply #2324 across repositories, including the compiler. For GPT-only work
  route to independent Neon first and use Sol as fallback. A valid Neon
  review needs neither a special grant nor Sol. Require a clean first
  review with authenticated reviewer and model at the current head.
  Require an additional clean high-effort Astra final from a distinct
  reviewer exactly when the code is complex, exclusively GPT-authored and
  Sol is the sole valid reviewer at that head. All other work, including
  mixed-family work, needs a reviewer outside every contributor family.
  Preserve findings and reviewer independence.
  Stop if deployed checks disagree. Never bypass a gate.
- At routing, each tick and before counting a receipt, the controller checks
  every Ready and final review request, including automatic Astra finals and
  replacement reviewers. Recompute the approved projection from live Forge
  main, the ordered predecessor heads and the PR head. Check the request
  against those exact commits and the resulting tree. A routing decision
  alone gives no proof of the checkout.
- Send the verified projection to the assigned reviewer if context is
  missing. Replace a wrong request using `--kind review --issue PR` at
  the full head. Require the reviewer to reproduce and review that tree
  and record the inputs and tree in the receipt evidence. Stop on conflicts
  or mismatches. Repeat for affected successors whenever a head or
  predecessor changes, lands or moves. Refresh affected reviews unless
  ROLE-11 carry is proven. Route hand resolutions for review.
- Check the effective verdict policy before dispatch. Stop if unreadable.
  With zero configured verdicts or all paths exempt, skip gate requests
  and retain the projection, Land and tree checks below.
  Otherwise allow eligible protected `at_ready` builds alongside review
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

## Owner-authored PRs

Ordinary Land refuses owner authorship even after registration. Never
send an ordinary ask or prepare a direct force-merge. Before L2 cutover,
verify the protected path in isolation under #2153 comment 77140 and
#2322. Both Forge main push and merge allowlists must name only the lander.
If the route is unavailable or unverified, record the blocker, stop the
handoff and keep cutover disabled. Each assigned replacement needs its own
owner authorization and genuine task attribution. It cannot prove this path.

After verification and authorized activation, the owner registers the real
task and PR. Verify attribution before counting reviews. The controller
checks all applicable prerequisites in tick step 9 and hands the evidence
to the owner. Only the owner issues the distinct protected request. Bind
the owner decision and request to the repository, PR, exact head, live main
and resulting tree. The sole lander holds the repository lease and rechecks
that binding, attribution, ROLE-11 review, required sign-off, current
Linux and macOS protection for that tree, holds and all other applicable
prerequisites immediately before merging. Stop on stale or missing evidence.
Reconcile the request and merge before retrying. Verify step 5 below.
Runbook publication remains a separate owner action.

## Land and reconcile

1. At the approved position, verify the exact head, live Forge main, and
   resulting tree. With zero configured verdicts or all paths exempt,
   proceed to step 2 without a build request. Otherwise use the current
   recipe and required verdicts for that tree. A speculative verdict becomes landing evidence
   only when it verifies against the live landing tree. Reuse valid evidence
   and request only missing gates. A different projection calls for
   reconciliation before another dispatch.
2. Run `hgl-ai land check REPO PR HEAD`. For owner-authored PRs stop
   here and follow the protected procedure above. For ordinary PRs
   require all nine prerequisites in tick step 9 before proceeding.
3. The controller sends an authenticated note to `operator` beginning
   `Land: REPO#PR head SHA`. Omit the `Builds:` line for zero configured
   verdicts. For configured verdicts include `Builds: PLATFORM ID, ...` or
   use `Builds: none` only if every changed path matches `verdicts_skip_paths`.
   The bridge checks the ask for up to 120 s before publishing it; a refusal
   publishes nothing. "Outcome unknown" means the reply or the hub's
   acknowledgement was lost after submission; a retry may publish another copy,
   which the open queue folds into the first ask at that head. Verify the exact
   retained ask via `hgl-ai land pending --json`, including before retry after a
   lost reply. Reconcile any merge first.
4. Recheck live main, head, order, holds and recipe. Run
   `hgl-ai land verify-builds REPO PR HEAD --tree TREE` without build IDs
   even when the retained ask has no citations. It also requires each
   required verdict's confirmed gate pass of that tree on live main and,
   on refusal, names the tree and the head's builds (hgl-ai#2553). With no
   open ask, run `hgl-ai land verify-builds REPO PR HEAD` for the same gate
   check. Then, immediately before writing, confirm via
   `hgl-ai land pending --json` that the same sequence, repository, PR,
   head and citations remain open. Stop and reconcile any mismatch,
   change, withdrawal, failed read or failed command. Until cutover the
   retained operator uses `forge-land.sh` as lander with the expected
   closure guard.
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
- A routed Ready and an automatic final review both omit the prefix.
  Verify that the controller supplies it and rejects a main-only receipt
  for a different tree. Change a predecessor under the same PR head and
  repeat. Require fresh evidence unless ROLE-11 and BUILD-15 permit reuse.
- A withdrawn item keeps its slot and its true dependents wait while eligible
  independent work advances. Its corrected Ready head can rejoin.
- A green exact position becomes an actionable landing once. A retry
  reconciles any existing handoff or merge before it sends or writes again.
  A verified merge releases one slot and advances the stack.

Track canonical Ready to stack admission, clean review to dispatch
for gates still missing at review,
and actionable handoff to merge. Report the actual blocker for a waiting
PR. Follow #2153 per repository. Block cutover until the owner-authored
path above is proven. Stop retained script execution before
enabling the service. Confirm service stop and lease release before manual
rollback. Record a refused ask without landing writes and one protected
merge with matching Forge, hub and mirror SHA, one ledger entry and one
notification. Require #2148's 24 hours with owner and operator disconnected,
covering landing, deployment, gate measurements and fault handling.
