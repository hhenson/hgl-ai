# An operator's step

## An operator's step

`hgl-ai coordinator override step REPO#N assign --reason TEXT [--account
ACCOUNT [--model MODEL] [--over]]` starts one task, or gives its worker one more turn
(#3644). `hgl-ai coordinator override step REPO#N land --reason TEXT` asks for
its landing again (#3908), `review` asks its reviewer again (#3722, below),
`read` asks the designer again (#7703, below), and
`closed` ends a task whose merge has no record (#4308, below).
Only the operator can take a step. `read` sends v4 of `req.coordinator.override`.
The other steps send `override.coordinator.v2`. `--id` names the request: the same
one twice is one step.
`--wait` is how long the command waits for the answer
(`override_request_seconds` of the live rules, else of the host file, else 300).

`assign`, `land`, `review`, `read` and `closed` are served. Every other step, the way
`unblock`, and an `assign` with `to`, `carried` or `wrote` are refused as not
served yet. Nothing writes the state that `unblock` clears.
So `unit.toml` does not list the contract in `provides`. Of v3 the ways of v2 are taken as
they were, and those of a standing role (see ["Where each standing role serves"](accounts.md#where-each-standing-role-serves)).

| The task | The step |
| --- | --- |
| has no worker | binds one and assigns now, ahead of the tasks that wait |
| has a worker | sends one more `note.assign` with the operator's reason. Binding, session and branch stay |
| has a worker, and `--account` is given | binds that worker again, on this account, and sends the note there |
| has a worker with a note that no turn has taken, and `--account` is given | binds that worker again, on this account. The note that waits goes with it, and no other is sent |

`land` makes a new land step at the head that state shows, with no new review.
The review, the signoff and the lander's own gate still have to hold. It is
refused if the task is over, the change has moved, the lander still has the
ask, the operator dropped this head, or the review no longer holds. Its
decision is marked `override` and names the request.

Against a step that binds, these do not stand: N, the repository cap, account
limits and usage, a hold, an open question to the owner, `start_labels`, a
missing place in the queue, the label `bundled` and the review plan (room for
every review, by a reviewer who stays independent). The
command prints what was set aside, from the kit's record of the request, and
the decision's reason names it too. Where N is full, the repository cap is not
looked at. The candidate with the fewest against it is taken, then the order
of the mix. One on a host whose bridge does not answer a bind comes last. The task counts toward N from then on. A step that binds needs a
class, and an account and model that the mix offers: for that class, or for
any class if `--model` names the model.

If the newest fault that the lander found at the current head is a merge
conflict, the note of an `assign` is a `note.sendback` with `conflict.base`, in
each of the three cases (#3086). The base is the `main` of that refusal, also
where `main` has moved on since. The same holds where the forge says that the
head does not merge, with the newest `main` as the base, also with no Ready and
whatever `forge_conflicts` is (#4428). If the forge has not said so yet, `hgl-ai
forge override read REPO PR --reason TEXT` makes it state the pull request as it
is now. It can say so of a head that it still checks. The worker then merges a
`main` that does not conflict, and nothing else is held up.

A conflict only with another change in the landing group is no conflict with
`main`. The refusal names that change. The note of an `assign` is then a plain
`note.assign` with no base, unless the forge has said since that the head does not
merge with `main`. An operator's `land` is refused while the head waits
for that change, and the refusal names it.

A hold is set aside for the bind alone. The bridge starts no turn under it, so
the note waits until the hold ends, also for a worker that is bound already.

An `assign` is refused, with what stands in the way, while a turn of the worker
runs, while its last note is not over (`doc.bridge.note.*` has no end) and no
`--account` is given, and once the task is over. With `--account` such a note needs
no `drop` before (#7128): it keeps its findings or results, and the decision names
it. For this the step also reads what the bridges said since the last event in the
task's timeline, which state can have yet to fold. The operator's reason is then in the decision alone, and so are the head and the
base of a merge conflict that the step would have sent back. A bind that the bridge refuses refuses the step
too, and the task waits on as before. The row keeps the refused request and reason
so that recovering its wake gives the same answer without another bind.

The step is saved in the task's row before anything goes out, and its IDs come
from the request. A restart finishes it once. Its decision has the rule
`override` and names the request. If a bind has no answer after `step_tries`,
the command says that the outcome is not known. The bind stays open and keeps
its place in N and on the account. It is finished when the bridge states it, or
by the next step for the task, which is then refused and says so.

Without either, a timer tries it again (#3585). `doc.coordinator.steps` lists
each step from before its bind goes out until it is over. A watcher publishes a
`step-again` decision when `step_retry_seconds` have passed, which the
coordinator consumes to ask once more. No answer then holds up no other event:
the step waits for the next time. If the bridge refuses the bind, one `park`
decision says so, and the task waits on as before. Then the tasks that wait are
offered the room. The health check `open-steps` warns while a step has no
answer, and `why` shows each new try.

### An event that stops the unit

`hgl-ai coordinator override skip MESSAGE --reason TEXT` sets aside one message
that the unit cannot get past, which holds up every task. `unskip MESSAGE` gives
it again. The kit serves both, and its health check names the message.

### A worker on a host that is gone

`assign --account ACCOUNT --over` is for a worker whose host does not answer and
will not soon (#4308). The account is one on another host. By `--over` the
operator vouches that the first host is away. What it goes over is printed and
in the decision:

- **a turn that the worker's document shows.** The bridge of the new host writes
  the binding over it, and the turn's end as `displaced`. If the first host still
  runs, that turn can push until it ends;
- **a round end that the first host owes.** The next turn starts without it;
- **a bind that got no answer**, by rule or by a step. The bridge of the new host
  makes its number void, so it binds nothing if it still arrives. Then the worker
  is bound anew. If the first host wrote it after all, that step is finished
  instead, and the command says so.

If the step is refused after a bind was made void, the refusal names that bind.
A last note that no turn has taken goes with the worker, as without `--over`.

### End a task whose merge has no record

`hgl-ai coordinator override step REPO#N closed --reason TEXT` ends a task whose
pull request merged and which the lander never records, as after `hgl-ai land
override skip-merge` (#4308). It frees the task's place and tells each seat with
`note.closed`, as any end does. It states no landing: the decision is `closed`,
has the rule `override` and names the merge that has no record. If the lander
records the merge later, that corrects the end.

It is refused, with the reason, while the issue is open, while a pull request of
the task can still land, and once the task is over. It is served for a followed
repository too, since it starts and lands nothing.

### Ask the designer again

`hgl-ai coordinator override step REPO#N read --pr N --head HEAD --reason TEXT`
renews a completed [designer's read](contract-read.md#the-designers-read-of-a-contract)
when the branch returns to the same commit. Use the open PR and its full head
after the coordinator has seen the push and the lander has seen the visit.
The step requires a current Ready for a change that needs the read.

The request follows
[`override.coordinator.v4`](../../../contracts/coordinator/override.coordinator.v4.schema.json),
with `step: read`. The coordinator saves it, sends a new
`note.assign` and records a `contract-read` decision that supersedes the old
one. Its trigger is the last EVT place seen before the note. Retry with the
same `--id` to finish an interrupted step. The designer must answer the new
note and end the turn cleanly before the final review is requested again.

### Ask a reviewer again

`hgl-ai coordinator override step REPO#N review --pr N --head HEAD --reason
TEXT` sends the review request that stands once more (#3722), for a reviewer
that ended its turn with no receipt, failed or is blocked. The same worker gets
a new `note.review` in the binding it has, for the same head and with the same
stamp. The text adds the operator's reason. A receipt for either note answers
the request.

It is refused, with the reason, if

- the open pull request or its head is another, or the newest Ready is;
- no review request stands for it, or it is not out yet;
- the bridge does not show the reviewer in the binding that was asked;
- a turn of the reviewer runs, or its last note is not over;
- the task is over;
- it has `--account`, `--model`, `to`, `over`, `carried` or `wrote`, which are
  not served yet.

A hold is set aside as for `assign`: the note waits until it ends. The order is
saved first, then the note goes out, then the decision, which has the rule
`override`, names the request, the worker and the note, and supersedes the
order before it. A cut one is finished by the same request, the task's next
event or the timer. If the note is not out by then, and the request it repeats
is gone, or a receipt for any of its notes has come since, nothing is sent, and
one `park` decision says so.

### Set aside a detached writer line

If the writer chain has a single detached line, an operator can allow review
of the current head with
`hgl-ai coordinator override step REPO#N review --pr N --head HEAD --set-aside COMMIT --reason TEXT`.
Use the detached tip reported by `why`. The override is scoped to that PR and
head. The decision records the operator's reason and names
the tip in `detached_writer_head`. Review routing still counts the families
of all the writers, including those on the detached line.
