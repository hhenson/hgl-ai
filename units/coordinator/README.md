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
worker. Admission matches those workers against both limits together.

An issue label change supplies the class. State supplies queue membership
and open pull requests. Bridge documents and the coordinator's pending
reservations supply the counts. The private `doc.coordinator.pool` revision
serializes admission. Each retry uses a fresh bind request ID for the same
step. An unanswered bind keeps its reservation until resolved or the task
ends. A refusal releases it. Decision and note IDs survive redelivery.

Run `sh ci/v3-gate.sh --hub coordinator` on Linux. Tests use the kit in
memory. The player supplies a worker inbox after checking its parts against
the published decision. Live delivery requires #2493 for the kit to accept
a worker address. The integration tier follows in the last slice.
