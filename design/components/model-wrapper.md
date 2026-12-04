# Model wrapper

**Purpose.** One way to run any model, see what it is doing, and get its answer, whatever
the vendor.

**Leans on.** The vendors' agent CLIs. The operating system's limits and sandboxes.

**Ours.** One adapter for each vendor's CLI behind one interface.

## Required features

1. **Any agent CLI, one interface.** Run a prompt in a given worktree, in a new or continued
   session, and get back the answer, the session and the tokens used. A new vendor is a
   small adapter and a line of configuration. Nothing above the wrapper knows the vendor.
   (O6, O1)
2. **The run is visible.** While a model runs, the wrapper knows its state: running, waiting
   on a tool, done. It also knows the time and memory used so far. (O5)
3. **Limits warn first; only the hard limit stops.** Each run has two limits on time, memory
   and disk:
   - **Soft limit:** the wrapper reports it, with the progress so far. The controller
     decides whether the run goes on, with a new soft limit, or is ended.
   - **Hard limit:** the wrapper stops the run. This is the safety bound, so the host and the
     other runs carry on.

   So a run that is making progress is not cut off by a fixed number, and a runaway run
   still cannot harm the host. (O1, O2, O4)
4. **Failures are told apart.** The wrapper says how a run ended: done, crashed, stopped at a
   limit, or refused because the account's allowance is spent (with when it comes back).
   It retries by itself only where a written rule says the cause is passing, such as a
   network error or a vendor's rate limit, and it reports those too. Everything else goes
   up at once. A blind retry rarely helps. (O1, O2)
5. **The model sees only what it is given.** The run is sandboxed to the worktree the seat
   model hands it. (O3, O4)
6. **Every run is counted.** Tokens, time and the account used are recorded for each run,
   so the cost of a landed change can be added up. (O1, O5)

## Never

- Vendor knowledge outside the wrapper.
- A run that ends without saying how it ended.

## Example

The seat model asks the wrapper to run a prompt for w5 on the Claude adapter. After 40
minutes the run passes its soft time limit. The wrapper reports this with the last few
actions, and the controller lets it go on for 20 more minutes. The run ends done, and the
wrapper returns the answer, the session and 180k tokens.
