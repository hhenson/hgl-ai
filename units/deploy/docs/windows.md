# The pair command of Windows

So far only what the command decides is here (`src/pair.rs`).
No program does the steps yet, so deploy rolls nothing on Windows.

A pair is two services, slot `a` and slot `b`, of which one is in charge.
Windows does not let anybody replace the program of a running process, so each slot has a program of its own.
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
The same holds for a `back` beside the slot in charge.

| The journal | What `mend` does |
| --- | --- |
| `start b` | `b` was not proved: it is ended, its program is removed, and `a` stays in charge or starts again. |
| `switch b` | `b` was proved: it takes over. If it is unhealthy by now, it goes as above. |
| `a` | `a` starts again if it is down, and `b` is told to stop if it runs. |
| missing or unreadable | It refuses. Write `a` or `b` into it by hand. |

- A `mend` that is cut off is repeated.
- A restart of the host at any moment starts a slot that may serve.
- A slot of which the program is missing gets the one of the other slot, if that was in charge before.
- `roll` and `back` do not need a healthy slot in charge, as they can be the way out.

**The old process** finishes its work, and nobody waits for it.
Until its end `roll` is refused.
`back` does not wait: it ends the slot in charge, with its work, and starts it with the version before.
If that is cut off before the slot has the version before, `mend` starts the newer version again: repeat `back`.

**A `back` that is cut off while the journal says `start`** loses the version before, as `mend` cannot tell it from a new one.
Then `roll` it by its release.
