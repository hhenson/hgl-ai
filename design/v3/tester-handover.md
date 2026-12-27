# A new tester starts runs while the old one finishes

Proposal for hgl-ai#6191 to change [the tester's roll](3-contracts.md#tester).
On 27 December the new tester started nothing from the roll at 18:10
until the last old run ended at 18:39. **Release `tester.lock` as soon
as the old tester has stopped taking work. Keep a lock per run until it
finishes**, as for the builder (#4955, #6205).

## One tester takes work

Keep #6265's stop rule. Stop wins even against a simultaneous grant.
Leave waiters queued. Cancel fetches, remove partial files and return
those runs under the same IDs without a second start event. The successor
resolves uncertain returns from their markers alongside other work.
Runs past preparation finish with their own program (#6190).

Stop the kit, discovery, nightly work and resource reports. Before
releasing `tester.lock`, settle outstanding claims and wait for blocking
cleanup, even on a second signal that ends running tests.

The successor alone takes requests and events, resumes the saved nightly
plan and queue, and writes `doc.tester.resources.HOST` for both. Both
follow changes to step limits. The run's `host` remains its owner on the
hub. There is no separate tester owner document.

## One tester finishes each run

Keep the existing `Live` lock through publication retries and scratch
cleanup. The successor skips held runs on dispatch, recovery and pruning.
It serves logs by run ID from the shared index. Results keep the original
ask and seat address.

Serialize intake, closure and reopening under one lock per task shared
by all testers on the host. On each attempt, take the lock and recheck
the task and run. Hold it through the launch permit or result commit
and release it before waiting to retry. For a current close decision,
mark the affected runs closed by revision before saving the task closure.
Earlier results stand. A closed run can neither launch nor commit a pass,
even after reopening.

For `cancel` (validated against `doc.lander.cancel.BUILD`), `override end`
or closure, write a private `doc.tester.end.RUN` for each held run. Its
holder watches from the current value, cancels and saves the outcome.
Release task and intake locks before waiting for the result or run lock.
Check pending ends on recovery and before dispatch. Clear them only after
a terminal record. Task cleanup waits for release.

## What waits

- Before admitting work, count each old execution against the live slot
  limit and reserve its task. With one place the next run waits. With two,
  another task can start. A follower waits for its leader without a place.
- Count both testers' grants under the ledger lock. In #6308 the
  predecessor decides ordinary grants until it has no waiter. Then the
  successor grants what fits. Gate priority stays with the pool. Show
  the waiting step, requested and free memory and the queue reason.
  A peer's marker says only that it has waiters.
- Share the scratch mount and deduct its memory once from the host pool.
  Each run keeps its own directory and socket addresses. Mount setup and
  sweeping all scratch wait for exclusive use.
- Wait for idle before changing scratch settings, enabling or disabling
  the pool, or crossing incompatible lock or ledger formats. Downgrading
  to a version unaware of overlap requires idle even if formats match.
  A helper rollback while the original holds `tester.lock` just stops
  the standby.

## Recovery

Use the ledger lock as a host lock even without a pool. Under it both
testers check launch records at every grant and launch permit, before
discounting any dead ledger. Mark a missing cap result under that lock
before releasing the charge. A mark or an orphaned record blocks both
launchers, even during publication retries or before a crash notice.

The mark or orphaned record itself wakes the holder of `tester.lock`
to recover the cap, even while the run's owner holds `Live`. Wait for
cap to exit outside the ledger lock so other steps can return their
charges. Taking the record lock alone proves no exit.

On proof of exit, remove the record and its mark under the ledger lock.
Once all such records are clear, wake both launchers to resume. The
run's owner finishes publication and releases `Live`. If only
`hgl-ai restart HOST` can prove exit, retain the claims, block launches
and report the required restart in both testers' `health`.

Watch each held run for release. On release or startup, recover orphaned
commands before freeing places or scratch. Protect new records from the
sweep and leave live commands alone. Reread the run. Restore a saved
result and finish pending sends under the same IDs, or end interrupted
execution as `not-run`. Wake waiters. A replacement after a crash or
rollback does the same.

**Integration tests to add on Linux and macOS**

- Hold a step across a roll. Observe another task start with two places
  and wait with one. Read the old log. Exercise `cancel`, `end` and
  closure racing a launch or pass.
- With two places, hold one run in each of two testers and roll again.
  The third tester waits until either run releases its place.
- With both testers alive, reject a cap result on a status mismatch.
  Verify recovery from the saved result before `Live` is released,
  without a restart. With no proof, check both health reports and
  that new launches stay blocked.
- Kill each tester in turn. Neither can launch past an unproven exit.
  After recovery the surviving run finishes once and the dead one's
  place returns.
