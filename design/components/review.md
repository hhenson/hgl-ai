# Review

**Purpose.** Catch defects before they reach `main`, at the least cost.

**Leans on.** The forge's pull-request reviews and threads.

**Ours.** The independence rule, the risk tiers and the pre-checks.

## Required features

1. **Independent.** A review comes from a model family that did not write, pair on or
   coordinate the change. If no such reviewer is free, the change waits. (O3)
2. **About one exact commit.** A receipt covers one commit. A new commit needs a new
   receipt, with one exception: a merge of `main`, or of the change ahead in the train,
   that touches none of the reviewed code. Then the receipt carries over. (O1, O3)
3. **Depth follows risk.** Each change has a risk tier, worked out from the paths it
   changes. Low (documents, tests, a very small fix): it lands on passing builds alone.
   Ordinary: one review, and a few small changes can share one. Sensitive (landing,
   credentials, security, the owner's data): a full review by a strong model. Anyone can
   raise a tier. Only the owner lowers one. (O1, O3)
4. **The first review is complete, later ones are narrow.** The first review reports
   everything at once. A re-review checks the named findings and their fix, nothing more.
   A new minor finding becomes a follow-up issue and does not hold the change. (O1)
5. **Review ends.** A change that has been reviewed twice and still has findings goes up
   for a decision: to a stronger seat, the controller or the architect. It does not go
   round again. (O1, O8)
6. **Reviewers read, they do not build.** The builder's summary is the evidence that the
   change builds and passes. (O1)
7. **Known mistakes are caught before review.** A finding that recurs becomes a pre-check
   rule, mechanical wherever it can be. Pre-checks run before a reviewer is asked, and the
   author gets the result at no reviewer cost. (O1, O2)
8. **A receipt is structured and counted.** Clean or findings, each finding with a place
   and a severity (P1 blocks, P3 is minor), and what was not checked. Tools act on it
   without a model reading it. Each landing records its rounds of review and any defect
   that escaped. An escape raises the tier of its path. (O1, O3, O5)

## Never

- A review of a commit other than the one that lands.
- A change held up by a finding that is not about it.

## Example

```text
demo #42, commit 4f2a9c1 on main 9b1c2d0: findings
P1  src/merge.rs:88     merges without checking the commit
P3  docs/guide.md:12    old command name (filed as a follow-up)
Not checked: Windows.
```
