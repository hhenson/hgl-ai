# Core on v3 (#6156)

These are fragments for review. No service loads them here. Keep the other
repositories, stricter rules, overrides and revocations in the installed files.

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
   and adaptor writer ID. Append missing list entries in the installation
   and roll settings. Keep the new receiver and access grants for the owner.
4. **Operator** — Prepare clones with recursive access to the pinned
   `spec/hgl_spec`. Supply builder `git_urls` for `hgl-compiler`, `hgl_core`
   and `hgraph`, the pinned date source, Cargo, Git, flock, tar, Python and
   both SDK keys (`hgraph-sdks`, `hgraph-deps`). Linux testers also need
   g++-15 and `hgraph-deps`. Check that the compiler's `spec/hgl_core`
   gitlink agrees with the recipe's Core pin. Advance the language spec
   gitlink through a reviewed Core PR after the spec lands.

**Check hgl_core#766 first.** Core's `compiler` paths miss two inputs of
`core-run-output`. Add `scripts/check_run_output.py` and
`tests/core_conformance/run_output.json` in Core. Check each change alone
selects both steps and both `hgl.tar` and `sdk.tar` reach the Linux tester.
Ready uses main's root recipe with the candidate's revisions for matching
Git dependencies and the candidate's root test plan.

## Review and landing

The [rules](rules.json) propose an independent review for Core. The
first matching rule wins. Preserve applicable review stages and selectors
when merging this condition into the current policy. Check each risk class
and use revision-checked edits. Provide a reviewer outside the author and
signer families and exactly one noncontributing architect control seat.
Check availability in the order given in [the review guidance](../../docs/owner.md)
for Core, Astra high then Carbon high.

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
4. **Owner** — Set Core alone to `followed = false` in the reviewed policy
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
