# The designer's read of a contract

### A seat's state that comes again

A bridge states what each seat does now (`idle`, `busy`, `held`, `limited` and so
on) over and over (#4679). Of a seat that is no reviewer such an `evt.bridge.seat`
is done at once, with one read, by which the task's row comes to know of each EVT
that it had an event in. Only `limited` of an implementor looks for another account
each time (see [the accounts](room.md#room)). For a reviewer it routes the task when it says something new: a
state, a hold, a binding number, a host, an account or a model. The times of its
turns are nothing new. A repeat can find that what stood in the way of a review or
of a closing note is gone, though no event says so. So it routes too, but only
once the last statement that was taken up is `seat_repeat_s` old, by the times of
the two events. The first statement in an EVT that was made again routes as well.
Any other repeat costs two reads. `doc.coordinator.seat.<seat>`
holds that last statement. It is saved after the route, so one that was cut is
taken up when it comes again. A binding that is written, cleared or released is
always taken up, and `cleared` removes the record.

### The designer's read of a contract

A change to `contracts/`, in a repository with units, needs the designer's read
before its last review, so before the only review of a one-stage path (#2693).
So does a change with a path that starts with an entry of `read_paths`, in any
repository (#5144). That is a list of the repository's row in the landing
settings, `github.gate.<repo>`, compared as `signoff_paths` is and over the same
paths. It adds to `contracts/`. Absent or empty, it asks for nothing. An empty
entry makes the file invalid. All below holds for both, also the rule's name. The
texts say "the change" where no contract is touched. Restart the coordinator after
a change of the setting.

It adapts `plan_item`, `review_note` and `decision_event` of
`crates/gh/src/routing.rs` and `routing/events.rs` at `9fb8f993`. The control
step is new. It is no reviewer kind and no receipt: it binds nobody and takes no
place in N. Earlier stages and the signoff do not wait for it.

Each visit of a head gets one `note.assign` to the designer's topic of the task,
then one `forward` decision with the rule `contract-read` that names the note.
The request is saved first, so a lost answer to either repeats neither. A new
head or another pull request gets a new request, and what came of the old one
counts no more. A change of the policy keeps the request.
If another push of the same commit puts a completed read outside the lander's
visit, a repeated Ready keeps the old request. Use the [operator's read step](operator.md#ask-the-designer-again).

The read holds by two events of one bridge that is not revoked:

- `evt.roles.done` of that topic, role `designer`, whose `about` has the task,
  `pr`, `head` and `step` of the request, and the ID of its note as `ask`. The
  note's text asks for these, and the lander requires the same. If it names a
  `note`, it is this one.
- the clean end of the turn whose `notes` has the request's note, at a later
  EVT place than the done.

| The designer | Next |
| --- | --- |
| has not finished | wait |
| sends `evt.roles.blocked` with the same `about`, `ask` or not | `sendback` to the author once the turn is over, unless a later done of the same turn lifts it |
| begins with `could not read` or `needs a human decision` | `escalate` after the turn ends |
| asks for more edits after `contract_rounds` completed author rounds | `escalate` with the round count |
| ends the turn without that done, or the turn fails, also after a `blocked` | `escalate`, with the text of the `blocked` |
| sends a `blocked` that is not from the bridge of that turn, or comes after its end | `escalate` with its text |
| is not configured, or not alone in its role | `escalate` |
| wrote part of the change, by the bridge's turns that can write | `escalate` |

Each `escalate` has the rule `contract-read` and goes out once the last review is
due. The request asks the designer to begin with `could not read` (or `cannot
read`) where that is so. The names of the runtime and the role can stand before it.
Any other `blocked` asks for edits.

One task, designer turn and reason give one escalation, whatever rules revision
reads them. A task with a hold label gets no new one until another designer turn
ends. If the refusal still stands when the hold goes, it is told once more. What was
told stays in the row (`routing.read_alerts`), also when another order takes the
place in the review's slot or the rules name another controller.

The edits go to the author as findings do (#6151, ["Send-backs"](sendbacks.md#send-backs)), with the rule
`contract-read`, or `receipt-findings` where review findings or an architect's
objection go with them. If a send-back for this head was out before the designer's
turn was over, one more takes its place, with the edits and what else still stands.
The note can extend past `sendback_note_bytes` to carry the designer's full text
within the note limit. Other findings keep up to a quarter of the ordinary
budget when there is room after the designer’s text. If the text is cut or EVT no longer has it, the note says so and the round
does not count as the author's. The send-back and escalation decisions name the
EVT place of the text. An escalation that cuts the designer’s text marks it with `Excerpt:` after the round count.

On the pull request, look for a comment beginning with `Designer contract read`.
Match the head and `EVT N` on its first line to the designer's reply,
`evt.roles.done` for `passed` or `evt.roles.blocked` for `blocked`. The
designer's masked text follows. Use the head in the comment even if the
pull request has since moved.

A later `done` in the same turn can lift a `blocked` reply. A successful
read opens the gate without a send-back or escalation. When either decision
cites a reply, use that reply's EVT position to find its comment.

Only a new head gets a new request. A Ready at the same one disputes nothing
and records one wait. Further refusals go to the author until the limit is reached. A successful read resets the count.

A last review that was asked for before the read held does not count, and is
asked for again, once: an answer to the early one that comes later asks for no
third. Its receipt can still take an earlier stage. The same holds for a first
review from before the read that a change of the policy makes the last.

The tests play the designer. The roles' part of the read is in `units/roles/README.md`
("Contract read"). The owner writes `read_paths` only when the coordinator, the
lander (#5145) and roles all serve it (`file.lander.landing.v1`).
