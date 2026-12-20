# State

State projects EVT in stream order. It reads no notes and publishes no
task transitions. Run the service with `serve` and the kit's `[state.hub]`
settings. Read the fleet with `hgl-ai status`, a timeline with
`hgl-ai status REPO#N`, or a document with `hgl-ai state get KEY`.
The key may omit `doc.state.`. Use `--json` for structured output.

## Source

Copied and adapted from v2 commit `96f595fd1f04a002f9e6fa3b825232375ef8ba10`
as split in hgl-ai#2391. All paths below are relative to the v2 source tree.

- `gh` table and pipeline rows become PR documents. Forge events supply
  observations and explicit task links. Lander supplies the gate result.
- `gh` tasks, routing capacity and lifecycle, state joins, backlog and
  coordinator publication supply the task fold, replay and conditional writes.
- `bus` host and power records supply the fleet view. `forge` backlog order,
  `hgl-ai` state commands and `proto` redaction supply the read side.
- The event projector, unit history, timeline and editable thread are new.
  The kit owns transport and conditional writes. The contracts supply wire types.

## Recovery and limits

The single writer indexes accepted events under private
`doc.state.event.<place>` keys. An entry stays pending until the document
writes succeed. Recovery replays committed entries in order, excluding
events set aside by state. Unskip restores the original place. A writer
checks its replay generation, coverage and the document revision before
replacing a row. A late event may lower the row's last contributing place.

Parts precede their header and the timeline precedes the task. A skip
can leave an empty first timeline because the kit cannot delete it.
Closed PRs stay available for historical joins and leave the task's
current PR selection. The rebuild override restores
one task, PR, seat, host or unit. Preserve the index with the durable
consumer. The kit has no bounded EVT scan or acceptance timestamp, so the
index grows with history and its first hub write supplies the observation time.
The CLI applies timeline retention using the hub clock. Expired documents
remain in storage because the kit has no delete operation.

Host `tree_inventory` keeps all heartbeat rows without paths. The v1
`trees` field accepts only rows with the required seat or build data.
Legacy note fields require a string seat. Worker bindings remain structured.

Run `sh ci/v3-gate.sh --hub state` on Linux. The default tests use a
scripted hub. Feature `integration` adds the program and live JetStream.
