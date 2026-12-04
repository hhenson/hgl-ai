# Review

**Purpose.** Catch defects before they reach `main`, at the least cost.

**Leans on.** The forge's pull-request reviews and threads.

**Ours.** The pre-checks, what a reviewer does, and the review request and receipt.

This page is the review itself. When one happens, how deep it goes and which seat does it
are set by the [coordinator's review rules](coordinator.md#review-rules).

## Flow

```mermaid
flowchart LR
    Ready([Ready change]) --> Mech(Mechanical pre-check<br/>tools, no tokens)
    Mech -- "finding" --> Author([Author])
    Mech -- "pass" --> Light[Light-model pre-check<br/>optional]
    Light -- "finding" --> Author
    Light -- "pass" --> Model[Model review]
    Model --> Receipt([Receipt])
```

Square boxes spend model tokens. Each stage stops the change before the dearer one runs.

## Required features

### Pre-checks

1. **Known mistakes are caught before review.** A finding that recurs becomes a pre-check
   rule, mechanical wherever it can be. The author gets the result at no reviewer cost.
   (O1, O2)
2. **A light model checks what tools cannot.** Where the rules call for it, a cheap model
   checks the change against a short list (the issue's acceptance, the named rules) before
   a strong reviewer is asked. (O1)

### Model review: what a reviewer does

3. **Full review.** The first review of a change reports everything it finds at once. (O1)
4. **Delta review.** A re-review checks the named findings and their fix, nothing more. A
   new minor finding becomes a follow-up issue and does not hold the change. (O1)
5. **Reviewers do not build.** The builder's summary is the evidence that the change builds
   and passes. Code a reviewer writes to challenge the change (a test, a program that
   should be accepted or rejected) runs as a [probe](builder.md) on a builder, on top of
   the exact commit under review. A finding from a probe names the probe commit. (O1, O3)
6. **Starts fresh, tries to break it.** A reviewer has no context from the author's
   session. It looks for what is wrong, not for what is right. (O3)
7. **Says what it did not check.** A platform, a path or a claim it could not verify is
   named, not passed over. (O3, O5)

### Protocol: the request and the receipt

**The request** gives the reviewer:

```text
change     demo #42   commit 4f2a9c1   on main 9b1c2d0
kind       full | delta (with the findings to check)
issue      what the change must do
build      the builder's summary for this commit
```

**The receipt** is structured, so tools act on it without a model reading it:

```text
demo #42, commit 4f2a9c1 on main 9b1c2d0: findings
P1  src/merge.rs:88     merges without checking the commit
P3  docs/guide.md:12    old command name (filed as a follow-up)
Not checked: Windows.
```

8. **The result is clean or findings.** Each finding has a place and a severity: P1 blocks,
   P3 is minor. (O3, O8)
9. **The receipt names its writer:** the seat and the model. (O3)
10. **Rounds are counted.** The reviewer role publishes each receipt, and the forge adaptor
    brings each `merged` event. From these the [usage service](usage.md) counts the rounds
    of review each landed change took. Triage publishes an `escaped` event when it files a
    defect traced to a landed change, and usage counts those too. (O1, O5)

## Never

- A receipt that does not name its exact commit.
- A finding that is not about the change.
