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
worker. Admission and reviewer selection check that the remaining stages
fit both limits. A class change still checks every bound or pending reviewer.

An issue label change supplies the class. To start a task, its queue row
must name that label event in `folded`. A later fold alone cannot prove
the class. State slots and open pull requests count toward the repository
cap. Bridge bindings and live reservations supply the pool counts.

The revision of `doc.coordinator.pool` serializes admission. It holds live
reservations and the latest task row. Before changing tasks the coordinator
copies that row to its own document, preserving replay and closure history.
Retries keep the step and use fresh request IDs. A refusal releases room
unless the bridge already wrote the binding. A running turn defers the
choice until its end. Recovery checks the decision and assignment by ID
before publishing either again.

Run `sh ci/v3-gate.sh --hub coordinator` on Linux. Tests use the kit in
memory. The player supplies a worker inbox after checking its parts against
the published decision. Live delivery requires #2493 for the kit to accept
a worker address. The integration tier follows in the last slice.
