# Hub

**Purpose.** One place through which every part of the fleet passes notes and reads shared
state, across machines and vendors.

**Leans on.** NATS JetStream: durable messages, key-value state, permissions for each user.

**Ours.** The kinds of note, and what each piece of shared state means.

## Required features

1. **A note always arrives, once.** A note sent to a seat is there when the seat next runs,
   even if its host was off or restarting. None is lost and none is acted on twice, so a
   restart never stalls or repeats work. (O2)
2. **Notes are short and typed.** A note is one of a few kinds, such as assign, ready,
   review, receipt, sendback, blocked, question and landed. A note about code names the
   exact commit. A tool can act on it without a model reading prose. (O1, O8)
3. **One shared picture.** Where `main` is, the open pull requests, who works on what, build
   results, the train and usage are each held once. Services, agents and the console read
   the same copy, so they cannot disagree and nobody spends a turn finding out. (O1, O5)
4. **Generic limits, by credential.** Each client (a bridge, a builder, the console, a
   service) has its own credential, and the hub lets it send only the kinds of note and
   state that kind of client may. So a bridge cannot write a build result, and only the
   console carries the owner's words. Which seat and role a message comes from, and what
   that role may say, the [bridge](bridge.md) and the [role](roles.md) enforce. (O3, O4)
5. **Transport, not record.** Notes expire. Whatever decides a matter is put on the forge
   by the part that made the decision, when it makes it. The hub records nothing itself,
   so losing its history loses no decision. (O2, O4)

   ```text
   decision                     put on the forge by        as
   Ready, the pull request      the implementor role       the pull request and a comment
   a receipt                    the reviewer role          a review at the exact commit
   a build verdict              the builder                a commit status
   the gate answer, a merge     the lander, the forge      a required status, the merge
   an owner's decision          the owner channel          a comment on its issue
   a routing or controller      the coordinator or the     one line on the issue or pull
   decision                     controller                 request it concerns
   ```
6. **Schedules live here.** Everything that runs on a timer is registered on the hub. The
   owner and the controller can see when each last ran and when it runs next, and can
   trigger it. A schedule that does not run raises an alert. (O2, O5)
7. **A seat can move.** Its inbox is on the hub. A seat stopped on one host and started on
   another carries on with its notes. (O2, O6)

## Never

- Two hosts serving the same seat at once.
- An agent polling for work.

## Example

```text
to r3 · review · demo #42 · commit 4f2a9c1…
Review this commit. It builds and passes on Linux and macOS.
```
