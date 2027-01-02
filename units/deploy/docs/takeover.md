# A new process that stands by

A process can be healthy before it serves.
The second state reads the history beside the first one, and serves once that one has given it the writer lease (`units/state/README.md`, "Beside a running state").

It says so in its health, by the field `standby` of `health.v1`:

- `true`: it has not taken over, whatever became of the old process.
- `false`: it has taken over.

Only the process itself proves the takeover: `false`, in an answer from after the drain, with the ID of the process that the wait is for.

- What it said before the drain is asked for again.
- Another new process that takes its place proves it anew, in a later look.
- An answer without an ID can be one of the old process, and counts for nothing.
- The end of the old process is no proof: after a crash its lease has still to expire.

This holds for state, and for any unit that answers with the field.
Of state, an answer without the field proves nothing.
So a roll to a version of state from before the field (hgl-ai#8690, hgl-ai#8691) is taken back after `takeover_seconds`.
A version put back may be from before it, and could then never prove it. Of that one it is enough that no check of level `ok` has a detail that begins with `standby: `, which state has until it holds the lease.

A bridge, a builder or a forge adaptor only waits for the end of the old one's work, and a scheduler for a lease that another host can hold for good.
They leave the field out, and their roll is over after the drain.

While the process stands by:

- The order stays open and the unit `verifying`, or `restoring` in a roll-back. No other order begins meanwhile.
- `hgl-ai deploy status` shows `waits to take over` with what the process says, and with the reason of the last handoff that failed. The agent's log has each new reason.
- Two reasons are seen: the new process started again, or the old one answers its health with a check `handoff` that is not `ok`, whose detail is the reason. Either process can take a question, so in each pass the agent also asks until the old one answers, a few times at most. State does not give that check yet (hgl-ai#8595): until then a handoff that took too long is only in the log of the old process.
- The old process serves on. At each pass the agent asks it again to hand over, and waits for nothing: it leaves the file `again` in the stage, and `drain` then sends SIGTERM once more to an old slot that is still ending. Without that file a repeated `drain` signals nobody, as a second signal cuts the work of a bridge short.
- No healthy answer for `health_seconds`, or no takeover in `takeover_seconds`, takes the version back. Its failure has the reason, cut to the 200 bytes that rules takes with a pin.
- A process that is first found to serve after `takeover_seconds` is taken back too, also if the agent was away meanwhile, as with every limit of a roll.

The version put back also stands by first, since the old process still serves.
The roll-back is over once it has taken over.
It can still do so after `takeover_seconds`, if no look found it standing by then.
If it does not within the same limits, the unit is `broken` with the reason, and the old process serves on.
Have that one hand over or end, and then end the order.
An order of a broken unit ends only on the same proof.

The wait needs no certain helper.
To ask again needs the new `common.sh` and `pair.sh` in the unit's protected directory. An older helper, and that of a Mac, ask the old process once.
A unit that stands by has to take a repeated SIGTERM as the same request.
