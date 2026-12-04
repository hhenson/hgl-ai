# Coordinator

**Purpose.** Run the normal flow of work by rules, with no model.

**Leans on.** The forge, as the source of facts. The hub, to tell everyone else.

**Ours.** The routing rules.

## Required features

1. **Ready work reaches a free seat.** New issues go to triage. A task that is ready goes to
   an idle seat with the capability it needs. No ready task sits while such a seat is free, unless the cap of
   feature 5 holds it. (O1, O2)
2. **A Ready change gets a reviewer at once.** The reviewer is chosen by rule: another model
   family, no part in the task, the lightest load, and the same reviewer as last time where
   there was one. (O1, O3)
3. **Results are routed by rule.** Findings go straight back to the author. A clean receipt
   goes to landing. No model turn sits in between. (O1)
4. **Only exceptions reach the controller.** The same finding twice, no reviewer free, a
   change marked high risk, a failure. Each arrives with its reason. (O1, O2)
5. **Open work is capped.** Each repository has a limit on open pull requests, set by the
   owner. At the limit new work waits and seats may sit idle: the aim is landed changes,
   not busy seats. Fixes to what is already open still go ahead. Tasks open at the same
   time do not touch the same code, or are stacked: one built on top of the other.
   (O1, O2)
6. **Agents do not go looking.** The coordinator keeps the shared picture of pull requests,
   commits, checks, review threads and backlog up to date. Agents read that picture and
   do not each ask the forge. (O1, O2)
7. **A stall is noticed.** A pull request that waits too long, an idle seat beside ready
   work, an unread controller inbox, a disk that is filling: each alerts the controller and
   then the owner. (O2, O5)
8. **Each decision gives its reason.** A routing decision records why, in one line the owner
   can read and override. The rules are few, give the same answer each time and are
   versioned. A new rule first runs without acting, so its decisions can be checked, and
   is then switched on. (O5, O8)

## Never

- A routine handoff that waits on a model.
- A rule so involved that its decision cannot be explained.

## Example

Pull request 42 goes Ready. A GPT seat wrote it. The coordinator picks r2 and records:

```text
demo #42 → r2: another family (Gemini), lightest load (1 open)
```
