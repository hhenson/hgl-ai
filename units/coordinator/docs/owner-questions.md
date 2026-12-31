# A question to the owner

### A question to the owner

A task with an open question to the owner gets nothing new until the question is
answered, withdrawn or closed (the owner, 2026-12-24, hgl-ai#4503). A question is
the task's if

- its `issue` names the task's issue or its pull request, matched as the lander
  does: the repository by its last part, in any case; or
- its ID stands in the text of the task's issue, as state holds it
  (`doc.state.thread.*`). A text that is too large for state names none.

A task that has not started gets no worker and takes no place. An applied `park`
names each question, `for` the `owner`. A bind that is out already is finished.
For a task that has begun, the question holds back review, sign-off, contract
read, send-back, repeated request, build or test asked again, word of a Ready that
the builder refused and turns at the controller's word. It holds back landing
asks when join requires `no-hold`. One `park` that is `not-acted` names the
questions, and state goes on to show where the task stands. A turn that runs
finishes, and the bridge starts the turn that takes the answer. The controller is
still told of a worker that stands still. What came meanwhile is kept, and counts
after the answer.

`doc.coordinator.held` lists the tasks that are held. The watcher follows it, the
questions and the texts of the issues, and publishes an `owner-question-over`
decision when a question of a task is over. The coordinator then looks again. If
none is left, work in hand goes on, and a task that has yet to start is offered
room with the others, in the usual order.

`step REPO#N assign`, `review` or `land` takes that one step all the same, and the
hold stays for the rest. That is so for a first review or landing too, which the
hold kept back: `review` binds the reviewer that the rules pick, and is refused
if no review is due. `land` checks the same live join requirements as an automatic ask. What the step
set aside names the question. The lander still refuses a change with an open question
that names it. A question that nothing will answer is closed with
`hgl-ai thread close`.
