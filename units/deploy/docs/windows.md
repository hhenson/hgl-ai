# The pair command of Windows

So far only what the command decides is here (`src/pair.rs`).
No program does the steps yet, so deploy rolls nothing on Windows.

A pair is two services, slot `a` and slot `b`, of which one is in charge.
Windows does not let anybody replace the program of a running process, so each slot has a program of its own.
Beside each program is a mark: `fresh`, `proved` once it was in charge and healthy, or `rejected` while `back` replaces it where it is.
The journal says which slot is in charge, by the rules of `src/slots.rs`, which the Mac's helper uses too.

| Word | What it does |
| --- | --- |
| `look` | Says which slot is in charge, what `back` goes to, whether the old process still works, and what the pair needs. It changes nothing. |
| `roll` | Puts the new version into the idle slot and starts it beside the old one. Once it is healthy it is in charge, and the old one is told to stop. |
| `back` | Does the same with the version before, which the other slot still has. |
| `mend` | Ends what was cut off. |

Each is a function of the two slots, the journal and health, and gives a list of steps.
The caller does them in order and stops at the first that fails.

**After a cut of a `roll`**, also by a restart of the host, `look` says `mend`, and `roll` and `back` refuse until that is done.
The same holds for a `back`.
Only where the slot in charge is unhealthy, a `roll` may follow at once.

| The journal | What `mend` does |
| --- | --- |
| `start b` | `b` was not healthy yet: it is ended, and `a` stays in charge or starts again. |
| `switch b` | `b` was healthy: it takes over. If it is unhealthy by now, it goes as above. |
| `a` | `a` starts again if it is down, and is proved if it was not. If it is `rejected`, it gets the version of `b`. `b` is told to stop if it runs. |
| missing or unreadable | It refuses. Write `a` or `b` into it by hand. |

- A `mend` that is cut off is repeated.
- A restart of the host at any moment starts a slot that may serve, if one of the two had a program before the `roll`.
- On an empty pair, with no program in either slot, nothing served before the `roll`. A restart starts nothing until the new version is healthy and set to start at boot. A `mend` before the journal says `switch` leaves the pair empty: `roll` again.
- Once the journal says `start`, `mend` itself does not start the new version again. A restart of the host still can, until `mend` has turned off its start at boot. The next `mend` ends it.
- A new version that was not proved is removed. The version before stays on the host until a `roll` has put another one in its place.
- A slot in charge without a program gets the one of the other slot. If there is none, `look` says `roll`.
- `roll` and `back` do not need a healthy slot in charge, as they can be the way out.

**The old process** finishes its work, and nobody waits for it.
Until its end `roll` is refused.
`back` does not wait: it ends the slot in charge, with its work, and starts it with the version before.
If that is cut off, `mend` goes on with it.
