# Why a task stands where it does

## Why a task stands where it does

`hgl-ai coordinator why REPO#N [--json]` shows a task's decisions as they were
published (`cmd.coordinator.why.v1`): trigger, rule, reason and candidates.
For a standing role it is `why --seat SEAT` (see ["Where each standing role serves"](accounts.md#where-each-standing-role-serves)).
The command reads no rules and no task row, so nothing is decided again, and
it writes nothing. A task is its issue: the PR is shown apart from it.

Worker-stop decisions include a bounded quotation of the worker's message.
To read the retained message, run `hgl-ai coordinator turn-message EVT`, using the
trigger number shown by `why`. It reads the complete blocked report or the
message that ended the turn. Both come from the shared hub, including for turns
on another host. The trigger event must still be retained.

Where the turn's end names the parts of its complete message
(`doc.bridge.turn-message.<end>.<part>`), the command checks each part and joins
them. If one is missing or invalid, it shows the summary in the turn record and
a last line that names the part. An older end, or one whose message could not be
stored, has the summary alone. A last line marks a summary that was cut. For an
end that does not say whether it was, the command judges by the length. If a
read fails, the command fails too, and does not take the part for missing.

For each Ready build with a recorded placement, `why` also shows its ID,
current host and reason. It reads these together from the builder's record
so that a takeover supersedes the original choice. At most `document_reads`
build records are read ahead, in batches where the hub has them. The names of all
builds are held. `history_reads` limits concurrent EVT reads. A build that cannot
be read is named and the others are shown. If the listing breaks off, all builds are
read again, one by one. If they cannot be listed again, a line gives both errors and
says that the placements are incomplete.

Two kinds of decision record the rules' revision, as `rules rN:` before the
reason: the orders of review routing (review, signoff, send-back, escalation
and the park of a pin update's send-back) and the land step. The others record
none, also where the rules decided them: an assignment (`queue-assign`) rests
on the mix, accounts and limits, and a candidate's tier on the tier rules. The
command shows them as they are and does not fill in a revision.

State's timeline gives the places of the decisions, and the place of the
task's own last event. It does not say how far state has read, so the command
reads each later EVT place, to show a decision that state has yet to fold.
That is one hub request for each event of every unit since the task's last
one, 64 at once, with the event's whole payload. A task that has been quiet
for long costs most, up to all that EVT keeps, which is 14 days.

A task without a timeline is unknown: exit 1. A decision that EVT no longer
has, that cannot be read or that breaks its contract is named on standard
error, and the others are shown.

`why.v1` has no field for the PR, the binding, the tier or the note. The text
form shows the PR and the binding. A v3 step's `--over` names no seat, so the
JSON leaves `over` out. `taken` is always empty: `doc.bridge.seat.v2` replaced
the document that held a release. `blocked` is `doc.coordinator.blocked.*`,
which nothing writes yet.

The command reads `[coordinator.hub]` of the host file, else its common
`[hub]`, as in the operator's file, and none of the service's other keys. The
program with no words, or with `serve` alone, is the service. The group with
no verb, `hgl-ai coordinator`, is refused.

It adapts `route list` and `route show` from `crates/hgl-ai/src/cmd/route.rs`
and the decision's fields from `crates/gh/src/routing/events.rs`, #2409's
sources at `564092aba6cbcb1e934fbae7079941e4eb86914e`. Differences: one task in
place of a repository or an ID, EVT in place of the routing stream, no
`--exceptions`, and no publishing. V2's sidecar test stays behind with the
sidecar.
