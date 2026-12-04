# Seats

**Purpose.** A seat is a worker: one configured model, given as a model family, a model and
a thinking level. It is the one way to run that model, see what it is doing and get its
answer, whatever the vendor. A seat is not a role. A [role](roles.md) is what we want done,
and it is bound to a seat that has the capability for it.

**Leans on.** The vendors' agent CLIs. The operating system's limits and sandboxes.

**Ours.** The seat definitions, what is known about each seat, and one adapter for each
vendor's CLI.

## A seat

Three made-up seats:

```text
seat   family    model    thinking   cost         capabilities
w5     claude    opus     high       scarce       implementor [complex; any], architect
w17    gemini    flash    medium     plentiful    implementor [simple; low]
r13    kimi      k2       high       plentiful    reviewer [standard; ordinary]
```

A capability is a role made finer: the role and, for an implementor or a reviewer, the
[complexity; risk] it can take. The [roles](roles.md#which-seat) page says who sets them.

## Required features

1. **A seat is family, model and thinking level, set by configuration.** Changing the model
   behind a seat is one line. Nothing else notices. (O6)
2. **Each seat carries what is known about it.** Its cost, its qualities, its capabilities,
   and its record: tokens per landed change, findings against its work, failures. The
   record comes from use, not from opinion. (O1, O3, O5)
3. **Any agent CLI, one interface.** Run a prompt in a given worktree, in a new or continued
   session, and get back the answer, the session and the tokens used. A new vendor is a
   small adapter and a line of configuration. Nothing outside the seat knows the vendor.
   (O1, O6)
4. **The run is visible.** While a seat runs, its state is known: running, waiting on a
   tool, done. So are the time and memory used so far. (O5)
5. **Limits warn first; only the hard limit stops.** Each run has two limits on time, memory
   and disk:
   - **Soft limit:** the run publishes a `soft-limit` event, with the progress so far. The
     controller subscribes, and decides whether the run goes on, with a new soft limit, or
     is ended.
   - **Hard limit:** the run is stopped. This is the safety bound, so the host and the other
     runs carry on.

   So a run that is making progress is not cut off by a fixed number, and a runaway run
   still cannot harm the host. (O1, O2, O4)
6. **Failures are told apart.** A run says how it ended: done, crashed, stopped at a limit,
   or refused because the account's allowance is spent (with when it comes back). A crash
   or a stop is published as a `failed` event, a spent allowance as `allowance-spent`,
   with no receiver named. The seat retries by itself only where a written rule says the
   cause is passing, such as a network error or a vendor's rate limit, and publishes those
   too. Everything else is published at once: a blind retry rarely helps. (O1, O2)
7. **The model sees only what it is given.** The run is sandboxed to the worktree its role
   hands it. (O3, O4)
8. **Every run is published.** For each run the seat publishes a `run` event: tokens, time
   and the account used. The seat keeps no count. The [usage service](usage.md) adds up
   the cost of a landed change and the seat's record from these events. (O1, O5)

## Never

- Vendor knowledge outside the seat.
- A run that ends without saying how it ended.

## Example

The implementor role, bound to seat w5, asks it to run a prompt. After 40 minutes the run
passes its soft time limit. w5 publishes a `soft-limit` event with its last few actions, and
the controller lets it go on for 20 more minutes. The run ends done and returns the answer,
the session and 180k tokens. w5 publishes the tokens in a `run` event, and the usage service
adds them to w5's record.
