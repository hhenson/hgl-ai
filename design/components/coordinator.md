# Coordinator

**Purpose.** Run the routine flow of work by rules, with no model.

**Leans on.** The hub: the forge's facts and events arrive there through the forge adaptor,
and everyone else is told there.

**Ours.** The routing rules and the review rules.

## Required features

1. **Ready work reaches a free seat.** New issues go to triage. A task that is ready goes to
   a free seat with the capability it needs. No ready task sits while such a seat is free,
   unless the cap of feature 5 holds it. (O1, O2)
2. **A Ready change goes into review at once,** by the [review rules](#review-rules).
   (O1, O3)
3. **Results are routed by rule.** Findings go straight back to the author. A clean receipt
   goes to landing. No model turn sits in between. (O1)
4. **Only exceptions reach the controller.** The same finding twice, no reviewer free, a
   change marked sensitive, a failure. Each arrives with its reason. (O1, O2)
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
8. **Each decision gives its reason.** A routing decision is published with its reason in
   one line, which the forge adaptor records on the issue or pull request it concerns. The
   owner can read and override it. The rules are few, give the same answer each time and
   are versioned. A new rule first runs without acting, so its decisions can be checked,
   and is then switched on. (O5, O8)

## Review rules

How the [review](review.md) is used: when, how deep, and by whom.

9. **Independent.** The reviewer is of a model family that did not write, pair on or
   coordinate the change. If no such reviewer is free, the change waits. (O3)
10. **Depth follows risk.** A change's risk tier is the risk triage set, raised where the
    paths it changes need more. The tier picks the stages:

    ```text
    tier        examples                               stages
    low         documents, tests, a very small fix     mechanical pre-check, builds
    ordinary    most changes                           + light pre-check, one review
    sensitive   landing, credentials, security, data   as ordinary, by a strong seat
    ```

    A few small ordinary changes can share one review. The coordinator, the controller or
    the operator can raise a tier. Only the owner lowers one. An escaped defect raises the
    tier of its path. (O1, O3)
11. **The reviewer is chosen by rule.** A seat with the reviewer capability for the change's
    [complexity; risk], of another family, the lightest load, and the same reviewer as last
    time where there was one. (O1, O3)
12. **First full, then delta.** A change's first review is a full review. After findings are
    fixed, the re-review is a delta review of those findings. (O1)
13. **One exact commit.** A receipt covers one commit. A new commit needs a new review, with
    one exception: a merge of `main`, or of the change ahead in the train, that touches
    none of the reviewed code. Then the receipt carries over. (O1, O3)
14. **The same finding twice moves the work up.** A change sent back twice for the same
    finding moves up one complexity, to a stronger seat. It does not go round again at the
    same level. The controller sees it in its summary and may step in as well. (O1, O8)

## Never

- A routine handoff that waits on a model.
- A rule so involved that its decision cannot be explained.
- A change landing on a receipt for a different commit.

## Example

Pull request 42 goes Ready. A GPT seat wrote it, and its paths make it ordinary. The
pre-checks pass. The coordinator picks r3 and records:

```text
demo #42 → r3 full review: ordinary, another family (Gemini), lightest load (1 open)
```
