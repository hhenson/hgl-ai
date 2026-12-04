# Owner channel

**Purpose.** Where the owner sees the fleet and speaks to it: directly, through the console
and Slack, or through the operator, a local AI session working at the owner's side.

**Leans on.** Slack. Passkeys and the usual sign-in providers. Phone push and email for
notifications. The forge's own pages for issues and diffs. A local agent session (such as
Claude Code) for the operator.

**Ours.** The console. The notifier. The operator's inbox, its skill and its limits.

```mermaid
flowchart LR
    Owner([Owner]) <--> Console[Console]
    Owner <--> Slack[Slack]:::tool
    Owner <--> Operator[Operator<br/>local AI session]
    Console <--> Hub[(Hub)]:::tool
    Slack <--> Hub
    Operator <--> Hub
    Hub -- "events, ticks" --> Notifier[Notifier]
    Notifier -- "push, digest, report" --> Owner
    Operator -- "lands through the lander,<br/>reads" --> Forge[(Forge)]:::tool
    Operator -- "privileged step,<br/>one command" --> Owner

    classDef tool stroke-dasharray: 5 5
```

## Required features

1. **Live state in one place.** Hosts and seats, tasks, pull requests, builds, the train,
   the backlog and usage, from the shared picture. A change shows as it happens, and so
   does each failure, limit and spent allowance. Each waiting item says what it waits for.
   (O5)
2. **A question comes ready to answer.** It has a title, a priority, the context, the
   options and a suggestion. The owner accepts the suggestion, picks another option or
   writes an answer. One tap is enough. (O4)
3. **Urgent now, the rest batched.** The [notifier](#the-notifier) pushes a question that
   blocks work (p1) to the owner at once. The others arrive in its hourly digest. An
   urgent one that could not be delivered is retried and shown as undelivered. (O2, O4)
4. **Slack equals the console.** The owner answers, talks and closes a thread in either.
   Both show the same threads. (O4)
5. **Status without asking.** The notifier writes a short report at a regular interval and
   after a notable event: what landed, what is in flight, what is blocked, what changed.
   (O1, O5)
6. **A decision reaches the record.** An owner's answer that decides something is
   published by the console, or by the operator when it relays it. The forge adaptor
   records it once on the issue it concerns, in the owner's words. Until it is recorded it
   is not a rule. Once recorded it is not asked again. (O4, O8)
7. **Only the owner speaks as the owner.** The console needs a sign-in. No agent and no
   other service can send the owner's words. The operator only relays them (feature 12).
   (O4)
8. **Design goes to the architect.** A design conversation reaches the architect. Any other
   reaches the controller. (O4)
9. **Why it did that.** The controller's decisions, its turns and the runbook it followed
   are there to read. (O5, O8)
10. **Stop and steer.** From here the owner pauses the fleet, or lets it finish what is
    running and start nothing new. The owner also sets priorities and reorders the train.
    (O4)

## The operator

The operator is a local AI session the owner works with, on the owner's own machine. The
owner talks to it in plain words. It reads the fleet, does the owner's routine work and
brings back what needs the owner.

11. **Works the system as the owner's hand.** It reads the state, lands what the rules have
    cleared through the lander's commands, deploys at the owner's word, checks a claim
    before acting on it, and answers the controller in its own inbox. It uses the same
    commands and pages as everyone else: no back door. (O1, O2, O5)
12. **Relays, does not decide.** It carries the owner's answers to the fleet, marked as the
    owner's words relayed by the operator. It never answers a question that is the
    owner's, and asks when a request is unclear. (O4)
13. **Privileged steps go to the owner as one command.** Where a step needs the owner's
    rights (sudo, a hub-admin credential, a service unit), the operator prepares it as a
    single, checked command for the owner to run, and reads back the result. It does not
    work around a refusal. (O4)
14. **Leaves a trail.** Everything it lands, sends or changes names it as the operator, so
    the owner and the controller can tell its actions from the fleet's. (O5, O8)
15. **Brief and plain.** It reports what changed and what needs the owner, in a few lines,
    with the question ready to answer. (O1, O5)

## The notifier

The notifier tells the owner what happened. It decides nothing, and no part that publishes
knows of it.

16. **Events in, notifications out.** The notifier subscribes to `question`, `stall` and
    `merged` events and to the [scheduler](scheduler.md)'s ticks. It pushes what is urgent
    at once: a question that blocks work, or a stall the controller has not cleared by the
    next tick. On a tick it sends the digest of the
    rest. On a tick, and after a notable event, it writes the status report. (O2, O4, O5)

## Never

- An owner's decision that lives only in a chat thread.
- A page that needs an agent to explain it.
- The operator deciding for the owner, or holding a credential that can move `main`
  outside the landing identity's rules.

## Example

```text
[p1] demo #42: the issue does not say what an empty list returns
  a) An error   (suggested)
  b) Nothing
  [Accept a]  [Pick b]  [Other…]
```

The owner, at the operator's prompt: "land it". The operator lands `demo #189` at its
reviewed head and publishes "owner, relayed by the operator: land", which the forge
adaptor records on the issue. It tells the controller to release its hold.
