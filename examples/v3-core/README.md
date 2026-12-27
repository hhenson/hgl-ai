# Core on v3 (#6156)

These are fragments for review. No service loads them here. Keep the other
repositories, stricter rules, overrides and revocations in the installed files.

## Activation blocked

Keep Core on v2 with `followed = true` and v3 intake closed. Do not install
[rules.json](rules.json) or start handover until both checks below pass.

**Reviewer effort (hgl-ai#2948).** The contracts landed. The coordinator
still ignores `mix` effort for unbound reviewers. Every fresh Core review
escalates before either Astra or Carbon binds. The bridge also omits worker
effort, so the lander rejects the resulting receipts for missing
`receipt_effort`. Keep the `high` and `xhigh` selectors on both paths.

**Operator** — Require #2948 worker effort support to land in both
[`units/coordinator`](../../units/coordinator) and [`units/bridge`](../../units/bridge).
With those builds, rehearse a Claude-authored Core PR in isolation. Start
with a fresh, unbound Astra worker, then repeat with Astra unavailable
and a fresh Carbon worker. Trace the selected `mix` effort through
`req.bridge.bind`, the stored binding, `evt.bridge.seat`, the worker's
`--effort` and `receipt_effort` on `evt.roles.receipt.v2`. Record lander
acceptance for each binding and head. A pre-bound seat or synthetic receipt
cannot prove this. Verify both fixes are deployed before activation.

**Core recipe (hgl_core#766).** Core's `compiler` paths miss two inputs of
`core-run-output`. Add `scripts/check_run_output.py` and
`tests/core_conformance/run_output.json` in Core. Check each change alone
selects both steps and both `hgl.tar` and `sdk.tar` reach the Linux tester.
Ready uses main's root recipe with the candidate's revisions for matching
Git dependencies and the candidate's root test plan.

## Before handover

1. **Operator** — Save the current policy, settings and rules revision. Keep
   Core on v2. Create the `v3` label and merge the `start_labels` entry from
   [rules.json](rules.json) before admitting Core to the queue. Leave existing
   v2 issues untagged. Include Core in `repos` and check its work limit.
2. **Owner** — Merge [landing.toml](landing.toml) into the reviewed landing
   file with `followed = true`. Install it with `install landing FILE --policy`
   before adding Core to Forge. Confirm the coordinator, lander and adaptor
   share that file. While followed, v3 records merges and declines land asks.
3. **Operator** — Prepare [stage.toml](stage.toml) with the actual owner
   and adaptor writer ID. Merge `[receiver]` and `[forge]` only into the
   owner's `install landing FILE` input. Merge `[program.forge]` and its
   settings into that input and the roll's `install stage` input. Append
   only missing list entries. Set `replace = true` so staging can update
   the existing settings. For a [deploy pair](../../units/install/README.md#a-service-and-its-pair),
   keep `program.forge.path` and `sha256` set to the staged Forge binary
   and its digest. Deploy manages program upgrades.
4. **Operator** — Prepare clones with recursive access to the pinned
   `spec/hgl_spec`. Supply builder `git_urls` for `hgl-compiler`, `hgl_core`
   and `hgraph`, the pinned date source, Cargo, Git, flock, tar, Python and
   both SDK keys (`hgraph-sdks`, `hgraph-deps`). Linux testers also need
   g++-15 and `hgraph-deps`. Check that the compiler's `spec/hgl_core`
   gitlink agrees with the recipe's Core pin. Advance the language spec
   gitlink through a reviewed Core PR after the spec lands.

## Review and landing

**Operator** — Put the [`core` rule](rules.json) before any generic rule that
could match Core, including `gpt-only`. The first match wins. Preserve
stricter requirements for each risk class and use revision-checked edits.

The two paths request one [independent review](../../docs/owner.md), first
Astra high, then Carbon high if Astra is unavailable or ineligible. For each
complexity, matching `review` offers in `mix` must state `effort` as `high`
or `xhigh`. Check capacity outside the author and signer families and provide
exactly one noncontributing architect control seat.

| Change | Required evidence at the head |
| --- | --- |
| Outside `spec/` and `hgl/` | Independent clean review after any findings |
| Under `spec/` or `hgl/`, including the spec gitlink and either side of a rename | Same review plus independent architect sign-off |
| Outstanding owner question or `needs-owner` | Hold landing |

The [coordinator](../../units/coordinator/README.md) asks for sign-off
separately. The [lander](../../units/lander/README.md) checks
`evt.roles.signoff`. A later architect objection requires fresh sign-off.

1. **Operator** — Drain Core on v2. Keep intake held and ensure v2
   provisioning preserves the v3 lander's push right. Pause all v2 landings
   for the [full installer run](../../units/install/README.md#first-landing).
2. **Owner** — Run `install landing FILE` with Core still followed for
   the webhook, worker rights, receiver hooks and protected main.
3. **Operator** — Resume v2 outside Core. Restart the adaptor with the
   extended repository list. On each builder run
   `hgl-ai build recipe activate repository --repo hgl_core --host HOST`.
   Check doctor, worker access, `followed`, `ready` and `start-labels`.
4. **Owner** — Confirm [both activation checks](#activation-blocked) passed.
   Set Core alone to `followed = false` in the reviewed policy
   and run `install landing FILE --policy`. The v3 lander now owns automated
   main pushes. Workers push only task branches.
5. **Operator** — Verify doctor and release one issue with `ready`, `v3`,
   complexity and risk. The worker requests Ready with a headline and
   evidence. Verify the pushed head's repository build and release tests
   on one platform, PR tier, reviews and both platform verdicts on the
   actual merge tree. Record the landed event with `units = []` and no deploy.

To revert, hold intake and drain v3. The owner restores the previous
reviewed policy with Core followed before the operator resumes v2.
Removing the `start_labels` entry would admit every queued Core issue.
