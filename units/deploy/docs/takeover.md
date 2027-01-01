# A new process that stands by

A process can be healthy before it serves.
The second state reads the history beside the first one, and serves once that one has given it the writer lease (`units/state/README.md`, "Beside a running state").

It says so in its health: a check of level `ok` whose detail begins with `standby: `.
The unit ends saying it once it holds what it waited for, and not before.
So a healthy answer without it, of the process that the roll started, is deploy's proof of the takeover.
A bridge, a builder or a forge adaptor that only waits for the end of the old one's work does not say it, and its roll is over after the drain.

While the process stands by:

- The order stays open and the unit `verifying`, or `restoring` in a roll-back. No other order begins meanwhile.
- `hgl-ai deploy status` shows `waits to take over` with what the process says, and with the reason if a handoff failed that the agent could see: the new process started again. The log of the old process has the others.
- The old process serves on. At each pass the agent asks it again to hand over, and waits for nothing: it leaves the file `again` in the stage, and `drain` then sends SIGTERM once more to an old slot that is still ending. Without that file a repeated `drain` signals nobody, as a second signal cuts the work of a bridge short.
- No healthy answer for `health_seconds`, or no takeover in `takeover_seconds`, takes the version back. Its failure has the reason.

The version put back also stands by first, since the old process still serves.
The roll-back is over once it has taken over.
If it does not within the same limits, the unit is `broken` with the reason, and the old process serves on.
Have that one hand over or end, and then end the order.
An order of a broken unit does not end while the installed version stands by.

An older helper does not know `again`.
The roll then still waits for the takeover, but a handoff that failed is not asked for again.
The helper of a Mac has no second signal either.
A unit that says `standby: ` has to take a repeated SIGTERM as the same request.
