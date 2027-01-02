# A new process that stands by

A process can be healthy before it serves.
The second state reads the history beside the first one, and serves once that one has given it the writer lease (`units/state/README.md`, "Beside a running state").

It says so in its health, by the field `standby` of `health.v1`:

- `true`: it has not taken over. Deploy waits, also where the old process is gone or the helper does not tell.
- `false`: it has taken over. That counts in an answer from after the drain, of the process that the roll started. One from before it is asked for again.

State does not set the field yet (hgl-ai#8690, hgl-ai#8691).
An answer without it is read by its text: a check of level `ok` whose detail begins with `standby: `.
Deploy then waits while both hold: the process says it, and the helper sees the old process of this host still at work.
For that `drain` of the Linux helper prints `pending` for a unit with `hands_over yes` until its old slot has ended.

- Once a process was seen to stand by, an answer with neither the field nor the text proves no takeover. Deploy waits on, and signals nobody for it.
- The end of the old process is equal proof there. It ends only once its handoff was accepted, or with a crash, and then nothing on this host keeps the new one from taking over.
- A scheduler says `standby: ` while another host holds its lease, for good if need be. It leaves the field out, and its old process here has ended, so its roll is over.
- A bridge, a builder or a forge adaptor only waits for the end of the old one's work and says neither. Its roll is over after the drain, whatever the helper prints.

While the process stands by:

- The order stays open and the unit `verifying`, or `restoring` in a roll-back. No other order begins meanwhile.
- `hgl-ai deploy status` shows `waits to take over` with what the process says, and with the reason of the last handoff that failed. The agent's log has each new reason.
- Two reasons are seen: the new process started again, or the old one answers its health with a check `handoff` that is not `ok`, whose detail is the reason. State does not give that check yet (hgl-ai#8595): until then a handoff that took too long is only in the log of the old process.
- The old process serves on. At each pass the agent asks it again to hand over, and waits for nothing: it leaves the file `again` in the stage, and `drain` then sends SIGTERM once more to an old slot that is still ending. Without that file a repeated `drain` signals nobody, as a second signal cuts the work of a bridge short.
- No healthy answer for `health_seconds`, or no takeover in `takeover_seconds`, takes the version back. Its failure has the reason, cut to the 200 bytes that rules takes with a pin.
- A process that is first found to serve after `takeover_seconds` is taken back too, also if the agent was away meanwhile, as with every limit of a roll.

The version put back also stands by first, since the old process still serves.
The roll-back is over once it has taken over.
It can still do so after `takeover_seconds`, if no look found it standing by then.
If it does not within the same limits, the unit is `broken` with the reason, and the old process serves on.
Have that one hand over or end, and then end the order.
An order of a broken unit does not end while the installed version says `standby` true. The text alone does not hold it, as it can be that of a scheduler.

An older helper does not print `pending` and does not know `again`, and neither does the helper of a Mac.
With those a roll of a unit without the field is over after the drain, as before. One that says `standby` true is waited for, but the old process is not asked again.
So a host gets the wait with the new `common.sh` and `pair.sh` in the unit's protected directory.
A unit that stands by, by the field or the text, has to take a repeated SIGTERM as the same request.
