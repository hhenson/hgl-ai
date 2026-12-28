# Integration tests of control-seat turns

`sh integration/controller/run.sh` builds six programs and rehearses controller and
triage turns through them (hgl-ai#3676, hgl-ai#6451). It needs cargo, git,
nats-server and systemd-run on `PATH`, and Linux 6.12 with a user's systemd, as cap does.
It starts its own hub and needs no credential.

It joins five units, so it is in none of their suites. No gate and no periodic step runs
it yet: that needs a change outside `integration/`.

**Real:** the hub with the rights of `contracts/` and of each `unit.toml`; bridge, roles,
cap, state and rules; the front `hgl-ai`, with the command tree where install has it.

**Played:** the coordinator's decision and its `note.escalate` and `note.triage`, the forge's event that
opens the issue, the operator's first rules, and the seat adaptor. The adaptor's run is
the script `tests/controller/seat-claude.sh`. It judges nothing: it keeps what each
command gave, and the test reads that once the turn has ended.

The script runs, in one turn and in cap's sandbox:

1. `hgl-ai status` and `hgl-ai status demo#12`. The first has the task, the second its
   escalation. After the turn the task waits for the owner, with the coordinator's reason.
2. `hgl-ai rules set tasks_in_hand`. The change's event has the revision and the name of
   the controller's seat.
3. `hgl-ai rules set review`. Refused with the reason, and the rules stay as they are.
4. `hgl-ai state override rebuild`. Roles refuses it. The test sees each request that
   reaches the hub, and there are the two of 2 and 3 alone.
5. It looks for the hub's credential and the bridge's token: in its environment, its
   prompt, the arguments and the environments of the processes above it, the host file,
   and the files themselves. It finds neither. A launcher in front of the real roles
   keeps the token for the test, in a file that the run cannot read.

**Not covered:** the reason of the escalation in `hgl-ai status` during the turn, which
hgl-ai#3676 asks for. State shows a task as `CODING` while a control seat has a turn on
it, the controller's included, so the row has no reason until the turn ends, and the
task's own lines never have it (hgl-ai#5125).

The triage case sends the coordinator's `note.triage` to the control seat. Roles
fetches `main` from a local fixture repository and launches the adaptor in cap.
The adaptor reads its login file through the link in its session and sends its count.
The test checks the bytes it read and the bridge's clean turn-end event.

Both cases wait on events. `CONTROLLER_GUARD` (default 300) is the number of seconds after which
a hung run is stopped. A failed run prints the services' logs.
