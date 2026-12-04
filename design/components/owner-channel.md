# Owner channel

**Purpose.** The one place where the owner sees the fleet and speaks to it.

**Leans on.** Slack. Passkeys and the usual sign-in providers. Phone push and email for
notifications. The forge's own pages for issues and diffs.

**Ours.** The console.

## Required features

1. **Live state in one place.** Hosts and seats, tasks, pull requests, builds, the train,
   the backlog and usage. A change shows as it happens. Each waiting item says what it
   waits for. (O5)
2. **A question comes ready to answer.** It has a title, a priority, the context, the
   options and a suggestion. The owner accepts the suggestion, picks another option or
   writes an answer. One tap is enough. (O4)
3. **Urgent now, the rest batched.** A question that blocks work (p1) notifies the owner at
   once.
   The others arrive in an hourly digest. An urgent one that could not be delivered is
   retried and shown as undelivered. (O2, O4)
4. **Slack equals the console.** The owner answers, talks and closes a thread in either.
   Both show the same threads. (O4)
5. **Status without asking.** A short report at a regular interval and after a notable
   event: what landed, what is in flight, what is blocked, what changed. (O1, O5)
6. **A decision reaches the record.** An owner's answer that decides something is posted
   once on the issue it concerns, in the owner's words. Until it is posted it is not a
   rule. Once posted it is not asked again. (O4, O8)
7. **Only the owner speaks as the owner.** The console needs a sign-in. No agent and no
   other service can send the owner's words. (O4)
8. **Design goes to the architect.** A design conversation reaches the architect. Any other
   reaches the controller. (O4)
9. **Why it did that.** The controller's decisions, its turns and the runbook it followed
   are there to read. (O5, O8)
10. **Stop and steer.** From here the owner pauses the fleet, or lets it finish what is
    running and start nothing new. The owner also sets priorities and reorders the train.
    (O4)

## Never

- An owner's decision that lives only in a chat thread.
- A page that needs an agent to explain it.

## Example

```text
[p1] demo #42: the issue does not say what an empty list returns
  a) An error   (suggested)
  b) Nothing
  [Accept a]  [Pick b]  [Other…]
```
