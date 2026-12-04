# Hub

**Purpose.** One place through which every part of the fleet passes notes and events and
reads shared state, across machines and vendors.

**Leans on.** NATS JetStream: durable messages, key-value state, permissions for each user.

**Ours.** The kinds of note and event, what each piece of shared state means, and the state
projector.

## Required features

1. **A note always arrives, once.** A note sent to a seat is there when the seat next runs,
   even if its host was off or restarting. None is lost and none is acted on twice, so a
   restart never stalls or repeats work. (O2)
2. **Notes and events are short and typed.** A note is addressed to a seat or a service:
   assign, review, sendback. An event names no receiver: ready, receipt, verdict, blocked,
   question, merged, escaped. Each is one of a few kinds, and one about code names the
   exact commit. A tool can act on it without a model reading prose. (O1, O8)
3. **One shared picture.** Where `main` is, the open pull requests, who works on what, build
   results, the train and usage are each held once. The
   [state projector](#the-state-projector) builds the picture from events. Services, agents
   and the console read the same copy, so they cannot disagree and nobody spends a turn
   finding out. (O1, O5)
4. **Generic limits, by credential.** Each client (a bridge, a builder, the console, a
   service) has its own credential, and the hub lets it send only the kinds of note, event
   and state that kind of client may. So a bridge cannot write a build result, and only the
   console carries the owner's words. Which seat and role a message comes from, and what
   that role may say, the [bridge](bridge.md) and the [role](roles.md) enforce. (O3, O4)
5. **Transport, not record.** Notes expire. A part that decides a matter publishes it as
   an event on the hub, and the [forge adaptor](forge.md#the-forge-adaptor) records it on
   the forge. The hub records nothing itself, so losing its history loses no decision.
   (O2, O4, O8)
6. **An event names no receiver.** A part that decides or notices something publishes an
   event and knows nothing of who listens. Each responder subscribes and does its own
   work. An event waits for a responder that is away, as a note waits for a seat. A direct
   request stays direct: a role running its seat, a role or the lander asking a builder
   for a build. (O2, O6, O8)
7. **A seat can move.** Its inbox is on the hub. A seat stopped on one host and started on
   another carries on with its notes. (O2, O6)

## Events and who listens

```text
event                    published by              who listens
ready                    the implementor role      coordinator, forge adaptor
receipt                  the reviewer role         coordinator, forge adaptor, usage service
verdict                  the builder               the asking role or lander, forge adaptor
merged, and the forge's  the forge adaptor         coordinator, pin updater, recipe
other events                                       refresher, usage service, notifier
failed, soft-limit,      a seat's run, with its    controller, usage service, console,
allowance-spent          role's task and progress  forge adaptor where a record is needed
run                      a seat, for each run      usage service
usage                    a host, for its logins    usage service
question                 a role                    console, notifier
stall                    the watcher               controller, notifier
tick                     the scheduler             watcher, notifier, any part on a timer
```

The state projector listens as well, to build the shared picture.

## The state projector

A small service on the hub host. It builds the shared picture of feature 3 and does
nothing else.

8. **The picture is built from events.** The forge's own, which the forge adaptor brings,
   and assignments, verdicts, receipts, gate answers and merges. Its usage figures are the
   [usage service](usage.md)'s. The coordinator, the agents and the console read the
   picture. None of them maintains it, and none asks the forge to find out. (O1, O2, O5)

## Never

- Two hosts serving the same seat at once.
- An agent polling for work.
- A publisher that names who must act on its event.

## Example

A note names its receiver. An event does not.

```text
to r3 · review · demo #42 · commit 4f2a9c1…
Review this commit. It builds and passes on Linux and macOS.

event · allowance-spent · seat w5 · Claude, host A · returns in 2d
demo #40, turn 3: two files edited, nothing pushed
```
