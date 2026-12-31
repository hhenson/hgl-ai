# The SSH lane and records of remote commands

For an SSH lane set `host` to the executor's name. The proxy holds the
records, logs and packed artifacts. Set `remote.root`, `remote.tree`,
`remote.checks` and `remote.cap` to paths on the executor. The lane checks
all three commands there before taking ownership. Tree owns the checkout
and its removal. The proxy stages requested inputs in remote scratch.
A stop and a step's time limit also end the setup of the step, such as the copy of
the helper to the executor.
A checkout stays with its build until every remote command that may write
there is proven gone. The build answers at once, and the builder tries to
free the checkout again every `waits.kept_retry` and at its next start.
After a normal end the builder also ends each process that left its
command's session, by the record's nonce in its environment. It finds
none that has started with another environment or whose environment
cannot be read, and on macOS none at all.
The commands that take, prepare and free the checkout of a `build shell`
are recorded under the marker of the builder that owns the remote. The
interactive session itself is not: nothing ends or waits for what it
leaves running. The proxy notes these commands, and those of the builder
except its steps, in `remote-commands` until their end is proven. So the
builder and the shells end what any of them has lost. A shell needs a
builder that has started on the remote, and is refused while one is still
ending the commands of its predecessor.
Local tree and checks requests also wait for a recorded launch permit.
They run outside cap and synchronously wait for their helpers. A normal
return and an empty process group release their record. If a request is
interrupted, the builder keeps the record through restart. A bounded sweep
cannot establish that a Git writer has exited. For checks the record covers
its checkout. A tree mutation may have created a checkout whose path the
builder never received, so it fences all checkouts on that host until
the command is verified gone and the record settled (see [Past a stall](../README.md#past-a-stall))
or the host restarts.

An interrupted read-only `tree list` record stays until `build override settle` or a host
restart and blocks no checkout or other cleanup.
Automatic settlement is left out here because neither the recorded slice nor a walk through
`/proc` proves that the listing's session is empty.

A restart applies the same rule to the records of the former builder. It
stops each cap that still runs and, on Linux, all that it finds of the
command. A checkout is free again once cap has reported its result
(`records/<nonce>.out`). On macOS cap does this only after it has seen that
nothing is left. On Linux the kernel must also show that the slice of that
builder start (`app-hgl_ai_builder_<records>_<start>.slice`, or inside the slice that the
builder itself is in, `HGL_AI_SLICE`) is empty, with the slices of its builds in it: cap
puts its scope there, and so does each cap that the command starts. A cap
that was killed, or on Linux one that ran without a systemd scope, gives no
proof. That holds too for a cap that ends without its result, or by any
signal, while its builder runs (#3219), except where its status says that
nothing ran (2, 125, 126, 127). Before cap starts, the gate in its place
notes in the same file that it waits, and then that it opens: one that ended
while it waited ran nothing. A status 1 is
kept, as cap also gives it for processes that outlive their KILL. `build shell`
takes no checkout where a command of the builder may still write.
While such a command keeps a builder from making a new checkout, its sign of
life says so at once (`refuses`), and work goes to an equal peer first; a
release only to one that has all its inputs. An artifact request that was
passed to such a builder still goes by the packages.
Not seen: a process that the user's service manager started for the
command outside that slice. Without proof tree is not asked to make, copy
or remove a checkout where the command may write, nor to make a new one if
the command may write outside the listed checkouts. The error names the
record. A restart of the host clears it, and no process gets a signal for
it. A record that does not say in which start of the host it ran (from an
older builder, or unreadable) counts from the builder start that first
finds it (`records/<nonce>.boot`): restart the builder, then the host.
Otherwise first make sure that the command is gone, then settle the record
(see [Past a stall](../README.md#past-a-stall)).
SSH steps use cap on Linux. macOS needs a native builder and Windows
awaits the three commands (#2596).
Each host starts with `concurrency` slots (at least one). Set
`builder.slots.HOST` live to let more builds start immediately or let
existing work finish before filling a smaller limit. A free slot takes work
regardless of processor use. Among eligible hosts with free slots, prefer
the lowest one-minute load. Missing readings do not block work.
