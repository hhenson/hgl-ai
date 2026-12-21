# Coordinator

Slice 1 of #2409 moves the worker picker, rotation, admission and decision
from v2 at `9176d7662c1a0b140d9fd489eb2748e4d367b543`. Sources are
`crates/gh/src/routing/{worker,class,rotation,cap,cap/lifecycle,events}.rs`,
`crates/bridge/src/completion.rs` (failover) and
`crates/hgl-ai/src/cmd/gh.rs` (service and picker entry).

The kit runs the service. The host file supplies `[coordinator.hub]`,
`coordinator.bind_seconds` and `[coordinator.families]` (model to family).
The rules supply the mix and limits. Offers are ordered. Within one offer,
accounts compete by remaining allowance, task and worker history, host load,
host name and login. Each review row for the class requires a distinct
worker. Admission requires room for all reviews at once. For work in
hand, the picker counts how many tasks can land by fitting each task's
remaining reviews together and releasing its slots on landing. It takes
the first candidate in preference order that maximizes this count and
waits if every choice would lower it. A new writing family must leave
an independent family with a configured account for each unbound review,
even during a hold. A pending handover keeps both bindings in force for
independence checks.

An issue label change supplies the class. If the queue has folded later
events, the coordinator checks the task timeline and reads intervening
issue events for the latest labels. Missing evidence leaves the trigger
for redelivery. State slots and open pull requests count toward the repository
cap. Bridge bindings and live reservations supply the pool counts.

The revision of `doc.coordinator.pool` serializes admission. It holds live
reservations and the latest task row. Before changing tasks the coordinator
copies that row to its own document, preserving replay and closure history.
Retries keep the step and use fresh request IDs. After an uncertain attempt,
a refused retry holds room until the bridge document shows the binding or
confirms its number was made void. If a turn is running, the coordinator
saves the wait for its end with the pending step before requesting a void.
Recovery checks the decision and assignment by ID
before publishing either again.

A later debugger or test-writer ask reserves its current binding by ask ID.
Opening the ask transfers the slot to the task row in one pool revision.
Completion or cancellation releases only the matching ask. The task row
keeps ended IDs per helper until closure so replay cannot take the slot
again. Tests exercise the reservation methods directly until ask routing
is wired.

Run `sh ci/v3-gate.sh --hub coordinator` on Linux. Tests use the kit in
memory. The player supplies a worker inbox after checking its parts against
the published decision. Live delivery requires #2493 for the kit to accept
a worker address. The integration tier follows in the last slice.
