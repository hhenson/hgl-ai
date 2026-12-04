# Seats

**Purpose.** Give each kind of work to the cheapest model that does it well, and keep every
agent inside one role.

**Leans on.** The vendors' agent CLIs and their skill files.

**Ours.** The roles, listed in the [architecture](../3-architecture.md#people-and-seats).
The one skill that teaches agents the `hgl-ai` command. The controller's runbook.

## Required features

1. **A seat is a name, a role and a model, set by configuration.** The model behind a seat
   can change and nobody else notices. (O6)
2. **The size of a task picks its seat.** Triage marks each task simple, standard or complex.
   Simple work goes to a light model and complex work to a strong one. A task sent back
   twice for the same finding moves up one size. (O1, O3)
3. **Work is spread across subscriptions.** Each vendor's allowance does the work it is best
   at. The scarcest models are kept for what only they can do. (O1, O2)
4. **One skill, one command.** Every agent, whatever its vendor, learns the same few
   `hgl-ai` commands from one installed skill. Their output is terse. There is one way to
   do each thing. (O1, O8)
5. **One task and nothing else.** An implementor does what its issue lists. A defect it meets
   on the way is filed, not fixed. (O1, O8)
6. **Stop, do not guess.** An agent that meets a question its issue or the specification
   does not settle, or a refusal from a tool, says Blocked and takes its next task. It
   never works around a refusal. It never settles a question that is the owner's. (O3, O4)
7. **The controller handles exceptions only.** Routine routing, sendbacks and landings do
   not pass through it. It wakes for what the rules could not handle and takes those in
   batches. Examples: a turn past its soft limit (it reads the progress and lets it go on
   or ends it), and a crashed turn (it finds the cause before anything is retried). It follows a written runbook that the owner can read. (O1, O5)
8. **Who did what is always known.** Every change, comment and receipt names the seat and
   the model that made it. So independence can be checked and cost counted. (O1, O3)

## Never

- An agent merging, or approving its own work.
- An agent speaking for the owner.
