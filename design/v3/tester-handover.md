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

Validate `cancel` against `doc.lander.cancel.BUILD` as today. For that
request, `override end` or task closure on a held run, the successor writes
a private `doc.tester.end.RUN`. The holder watches from the current value,
cancels and saves the outcome. Wait outside the intake lock for the result
or lock release. The first committed outcome stands. Check pending ends on
recovery and before dispatch. Clear them only after a terminal record.
Task cleanup waits for release.

## What waits

- Before admitting work, count each old execution against the live slot
  limit and reserve its task. With one place the next run waits. With two,
  another task can start. A follower waits for its leader without a place.
- Count both testers' grants under the shared ledger lock. Use #6308
  for step order. For ordinary work the predecessor decides until it
  has no waiter. Then the successor can grant what fits while old steps
  run. Gate priority stays with the pool. Report which step holds up
  a grant and how much memory is free.
- Share the scratch mount and deduct its memory once from the host pool.
  Each run keeps its own directory and socket addresses. Mount setup and
  sweeping all scratch wait for exclusive use. Changes to scratch settings
  and rolls across incompatible lock or ledger formats wait for idle.

## If either dies

Watch each held run for release. On release or startup, recover dead
launch records before freeing places or scratch. Leave live commands
alone. Protect new records from the sweep. Pause grants while a
dead tester's caps are unaccounted for, including on macOS. If exit is
unproven, retain claims and report cap recovery.

Reread the run. Restore a saved result and finish pending sends under
the same IDs, or end interrupted execution as `not-run`. Wake waiters.
If the successor dies, its replacement does this, also on rollback.

**Integration tests to add on Linux and macOS.** Hold one step across a
roll. Observe the other task start with two places and report a wait
with one. Read the old log and exercise `cancel` and `end`. Kill each
tester in turn during overlap. The surviving run finishes once and the
dead one's place returns after recovery.
