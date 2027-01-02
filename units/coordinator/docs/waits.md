# What a task waits for

A worker that is blocked can name what it waits for, in `waits_for` of its `evt.roles.blocked` (#7239, #7240).
The coordinator then keeps the wait in the task's row and states it in `doc.coordinator.waiting.<repo>.<n>`.
It tells nobody and starts no turn.
The end of that turn is no stall.

This holds for the implementor and for a reviewer with a standing request, in a repository that v3 serves.
A task has one wait: a later one takes its place, whoever said it.
A list that fails a reader check and one beside `commit_refused` count as absent, so the words go to the controller as before.
So do those of a helper and of a pin updater, since nothing can start a helper again and a pin updater's block has its own check.

## When an entry is over

| Entry | Over when |
| --- | --- |
| `issue`, an issue | its task has landed, by the coordinator's own row; where it has no row, by `doc.state.task` |
| `issue`, a pull request | it has merged or landed, also where nothing proves whose it is |
| `thread` | it is answered, withdrawn or closed |
| `operator`, or a kind that this version does not know | never by itself |

Once all are over, the worker gets one note that says what ended each, such as `demo#41 has landed as COMMIT`: an implementor a `note.assign`, a reviewer its `note.review` again.
Its decision has the rule `wait-over`.
It is a step like an operator's, with IDs from the blocked event, so a cut start is finished once.
It waits for the end of a turn that runs, and for an open question to the owner.
The answer to the worker's own question starts a turn by itself, so no second one is sent.
A question is the worker's own while the bridge's document of its seat has it in `asks`: the thread has only a written name, which can be that of two seats.
Only where no turn has taken that answer after `worker_stop_reminder_seconds` does the coordinator start the worker.

A landing, a closure, an opening and each event of a pull request are events of the coordinator, which then looks at the tasks that wait for that one.
A landing from before the wait is found as the wait is written.
A thread gives no event: a watcher publishes one `wait-thread-over` decision for each.
Each scheduler tick looks at every wait again.

## When the wait ends otherwise

Other work for the worker, another turn of it for a note, or the end of the task ends the wait and deletes the document.
Other work is another note to the implementor, a bind by `step assign`, or a review request in place of the one that the reviewer had.
It counts at once, also under a hold that keeps the turn from starting.
The same list again keeps its `since` and what was told of it, in any order and whoever names it.

## When the controller is told

Each of these gives one `worker-blocked` escalation, and the wait stays:

- an issue or a pull request is closed with no landing. If it is opened again and lands, the task starts. If it closes again, that is told again;
- tasks wait for each other. One of them is told of, with the ring. Rings that share a task are one, and are told again only when a task joins or its wait began anew. A pull request stands for its task, so a ring can close when that is proved.

A start that is refused is told once too, unless the route asks anew by itself.
A turn or a note that is not over is no refusal: its end starts the worker.
The refusal is saved with the step that it ends, and the document stays until it is told.

A worker that was started because its list was over, and names the same list again, gives no wait: its words go to the controller.
