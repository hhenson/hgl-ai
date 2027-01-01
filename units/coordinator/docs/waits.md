# What a task waits for

A worker that is blocked can name what it waits for, in `waits_for` of its `evt.roles.blocked` (#7239, #7240).
The coordinator then keeps the wait in the task's row and states it in `doc.coordinator.waiting.<repo>.<n>`.
It tells nobody and starts no turn.
The end of that turn is no stall.

This holds for the implementor of a task in a repository that v3 serves.
A list that fails a reader check, one beside `commit_refused` and one of another worker count as absent, so the words go to the controller as before.

## When an entry is over

| Entry | Over when |
| --- | --- |
| `issue`, an issue | its task has landed, by the coordinator's own row; where it has no row, by `doc.state.task` |
| `issue`, a pull request | it has merged or landed |
| `thread` | it is answered, withdrawn or closed |
| `operator`, or a kind that this version does not know | never by itself |

Once all are over, the implementor gets one `note.assign` that says what ended each, such as `demo#41 has landed as COMMIT`.
Its decision has the rule `wait-over`.
It is a step like an operator's, with IDs from the blocked event, so a cut start is finished once.
It waits for the end of a turn that runs, and for an open question to the owner.
The answer to the worker's own question starts a turn by itself, so no second one is sent.
Only where no turn has taken that answer after `worker_stop_reminder_seconds` does the coordinator start the worker.

A landing, a closure and a merge are events of the coordinator, which then looks at the tasks that wait.
A landing from before the wait is found as the wait is written.
A thread gives no event: a watcher publishes one `wait-thread-over` decision for each.
Each scheduler tick looks at every wait again.

## When the wait ends otherwise

Another note to the implementor, another turn of it for a note, or the end of the task ends the wait and deletes the document.
A later list takes the place of the earlier one, and the same list keeps its `since`.

## When the controller is told

Each of these gives one `worker-blocked` escalation, and the wait stays:

- an issue or a pull request is closed with no landing. If it is opened again and lands, the task starts;
- tasks wait for each other. The one that closes the ring is told of, with the ring.

A worker that was started because its list was over, and names the same list again, gives no wait: its words go to the controller.
