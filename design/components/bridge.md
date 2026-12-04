# Bridge

**Purpose.** On each host, deliver notes to the right seat, know which seats are live, and
start, stop and hand over seats. It holds almost no logic of its own.

**Leans on.** The hub for notes. systemd and launchd to run it as a service.

**Ours.** The host's seat table and the delivery of notes to it.

A turn on a work host passes through three layers. The bridge is the bottom one.

```mermaid
flowchart LR
    Hub[(Hub)]:::tool <--> Bridge[Bridge<br/>routes notes, tracks seats]
    Bridge <--> Seat[Seat model<br/>prepares, finishes, checks]
    Seat <--> Wrapper[Model wrapper<br/>runs the model]
    Wrapper <--> CLI[Vendor CLI]:::tool
    Seat -- "worktree, branch, pull request" --> Forge[(Forge)]:::tool

    classDef tool stroke-dasharray: 5 5
```

- **[Seat model](seat-model.md):** the role's logic. It gets the task ready, runs one
  iteration, then checks and files the result.
- **[Model wrapper](model-wrapper.md):** one way to run any model and see what it is doing.

## Required features

1. **Notes reach the right seat.** A note for a seat on this host goes to that seat's model,
   in order. A note for a seat that is not here waits on the hub. (O2)
2. **An idle seat costs nothing.** The bridge starts a seat's turn only when notes arrive.
   One batch of notes starts one turn, and a seat runs one turn at a time. (O1)
3. **The host's seats are always known.** Every seat on the host is listed with its state:
   idle, in a turn on which task, waiting, or stopped and why. The owner and the controller
   see it on the hub. (O5)
4. **Start, stop and hand over lose nothing.** A seat can be started, stopped or moved to
   another host. An upgraded bridge takes over as the running turns finish. No turn is
   killed by an upgrade. (O2)
5. **Only checked messages go out.** The bridge sends on what a seat model gives it: results,
   failures, limit warnings and spent allowances. It sends each to whoever the message
   names, the controller included. It adds nothing and decides nothing. (O2, O8)

## Never

- Role logic in the bridge: no branches, no prompts, no forge work, no reading of results.
- A note lost or delivered twice in a restart or a handover.

## Example

A `review` note arrives on the hub for seat r3. The bridge sees r3 is idle on this host and
gives the note to r3's seat model. When the seat model hands back a receipt, the bridge
sends it on. Then it marks r3 idle again.
