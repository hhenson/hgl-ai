# Bridge

**Purpose.** On each host, deliver notes to the right seat, know the state of the host's
seats, and start, stop and hand over seats. It holds almost no logic of its own.

**Leans on.** The hub for notes. systemd and launchd to run it as a service.

**Ours.** The host's seat table and the delivery of notes to it.

On a work host a turn passes through three layers. The bridge is the outer one.

```mermaid
flowchart LR
    Hub[(Hub)]:::tool <--> Bridge[Bridge<br/>routes notes, tracks seats]
    Bridge <--> Role[Role<br/>prepares, finishes, checks]
    Role <--> Seat[Seat<br/>runs the model]
    Seat <--> CLI[Vendor CLI]:::tool
    Role -- "git push" --> Forge[(Forge)]:::tool

    classDef tool stroke-dasharray: 5 5
```

- **[Role](roles.md):** what we want done. It prepares the task, runs its seat once, then
  checks and files the result.
- **[Seat](seats.md):** the worker. One way to run any model and see what it is doing.

## Required features

1. **Notes reach the right seat.** A note for a seat on this host goes to the role bound to
   that seat, in order. A note for a seat that is not here waits on the hub. (O2)
2. **An idle seat costs nothing.** A turn starts only when notes arrive. One batch of notes
   starts one turn, and a seat runs one turn at a time. (O1)
3. **The host's seats are always known.** Every seat on the host is listed with its state:
   idle, in a turn on which task, waiting, or stopped and why. The owner and the controller
   see it on the hub. (O5)
4. **Start, stop and hand over lose nothing.** A seat can be started, stopped or moved to
   another host. An upgraded bridge takes over as the running turns finish. No turn is
   killed by an upgrade. (O2)
5. **Only checked messages go out.** The bridge sends on what a role gives it: results,
   and its seat's `run`, `failed`, `soft-limit` and `allowance-spent` events. A note goes
   to the seat or service it names. An event names no receiver: whoever subscribes acts
   on it. (O2, O8)
6. **Every message says who sent it.** The bridge stamps each message with the seat and
   role it came from; the model cannot set them. It refuses a kind of message the role
   may not send. So no seat can pose as another or speak as the owner. Beyond that it
   decides nothing. (O3, O4)

## Never

- Role logic in the bridge: no branches, no prompts, no forge work, no reading of results.
- A note lost or delivered twice in a restart or a handover.

## Example

A `review` note arrives on the hub for seat r3. The bridge sees r3 is idle on this host and
gives the note to the reviewer role bound to r3. When the role hands back a receipt, the
bridge sends it on. Then it marks r3 idle again.
