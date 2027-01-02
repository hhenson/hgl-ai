# The designer's read, waived reviews, steps left out, risk

### The designer's read

A change of `contracts` needs it, and so does one that touches a path of `read_paths` in the
repository's row of the landing settings (#5145):

```toml
[github.gate.REPO]
read_paths = ["context/core.md", "context/roles/architect.md"]
```

- An entry is a prefix, compared as those of `signoff_paths` are, with each path that the staged
  merge changes. A rename counts by both names. An empty entry makes the file invalid.
- It holds in every repository that this lander lands, also where `repository` is the only row.
  It adds to `contracts` and takes nothing from it. In a [followed](followed.md#a-followed-repository)
  repository it has no effect.
- It is worked out at each check, from the settings read then. So a line that the owner adds
  while a gate runs holds for that landing too.
- **The order for the owner:** first install the coordinator, the roles and the lander that serve
  the key, then write the line, then restart the coordinator. Under an older coordinator nobody
  asks for the read, and the change waits. An older lander does not require it.

The rules are the coordinator's of #2693 (`src/contract_read.rs`). The
coordinator asks for it at this visit of the head: its newest `forward` decision with the
rule `contract-read` for the PR and head names the designer and the note. Until the read
holds, line 1 is `missing` and no gate is asked for. Each check asks all of this again:

- The designer's request, turn and answer, the final review request and turn, and the
  receipt use the [receiver move time and EVT bounds](attempt.md#attempt). A late
  observation does not disqualify a Ready or opening stored after the move. A new
  push to the same commit starts another visit. The designer's request can record
  an older note, so a fact stored after the move must also prove its trigger was
  in this visit. The push itself can be that trigger.
- With an older receiver that gives no time, the designer's request can predate
  the first observation. On a later visit its trigger must follow the observation.
- To renew a read, the coordinator must issue a fresh `contract-read` request
  for the PR and head, triggered in this visit. The designer must answer that
  note. Ask for the final review after the designer's clean turn ends.
  A repeated Ready does not renew the read. The operator command is tracked in #7703.
- The designer is the only one that `doc.rules` names now.
- That designer's topic of the task sent `evt.roles.done` with the PR, the head, the
  decision's ID as `about.step` and the note's ID as `about.ask`. A helper's completion
  (`for`, `ask`) is none.
- It came between the start and the clean end of one turn, on one bridge, that took the
  note in and could not write (`can_write` false).
- That bridge is not revoked, or only through a place before the `trigger`.

After `figures.not_ready_seconds`, `landing` names each PR still blocked by
the same rejected read, stale review, stale sign-off or missing or low PR tier,
even when needed only to join a train. Raise the PR tier to at least the
minimum shown. A designer who wrote the change or whose turn ended without
a passing read needs attention. Waiting for a turn to finish or a replacement
build to pass starts no timer. Following another lander clears
the local warnings and timers.

A later `evt.roles.blocked` or a turn of the designer that could write undoes it.

A review takes the last stage only if it was asked for after that end. The turn that took
the receipt's request in names the note, and the coordinator's `review` decision for that
note has to be later than the end: it goes out before its note. Of a request made again
the note is first, so the request that it repeats has to be later. The operator's (`override`)
names that one. The controller's (`asked`) names the escalation that it answers, so there it is
the last request before it to the same reviewer. If no decision
shows the order, the review does not count. The copy of the events has `review` decisions
only from this version on. Where the settings waive the review, the read is needed all the
same. An attempt binds these event kinds too then.

**Do not add the rows `kit` and `contracts` yet.** The lander is ready for both. With a
row, an ask would end or wait for good until the rest is done:

- `kit`: the builder and the tester pack it (#2689, #2694). Until then the builder answers
  it as not run.
- `contracts`: the builder packs it (#2689), a role can complete the designer's read (#2692,
  with the bridge's part #2691), and the coordinator's note asks for the `about.ask` that
  the read needs here (#4544).

### A review that the settings waive

`review_receipt` of the landing settings says whether a tier needs a review (#3267). It is
read for the tier after every raise, and the architect bar always needs one. The
coordinator asks for reviews by the same value.

- Where it is false, no receipt is needed. Line 2 `holds` and its record names the tier.
  `evt.lander.landed` has no `review`.
- Still needed: no open finding, no contradictory receipts, an unbroken chain of turns, no
  freeze and the sign-off of a bar. The attempt still binds `doc.rules`, and rules that
  cannot be read stop the landing.
- An open finding needs a later clean review that the matched rule takes. Where no rule
  is matched, it is one of a family that did not write the change, of the current `main`
  or of one that is proved disjoint. If only the `main` it saw is too old, line 2 is
  `missing` until there is one of the current `main`.
- Where the tier is unknown, the review is required.
- The saved attempt names the waiver. A lander from before #3267 does not start on it.

### A review whose findings are small

After findings whose worst (`worst` of the receipt, `P1` where it says none) is not in
`review.repeat_after` of the rules (`["P1"]` where absent), the author's next head needs no
second review (#9094). The reviews of the last reviewed head then count as clean here, and
line 2 says `reviewed at HEAD, small points mended since`. Builds and tests are needed as ever.

- All that came since are commits in turns of the task's author, at least one that is no
  merge, and merges of main that Git makes again and that leave the change as it was. With
  such a merge the stage has to take the carry `merge`. The receiver saw each of these
  heads, without a return.
- Each finding came before the author's push. One at the new head needs its own answer.
- The last stage still has to be asked for after the designer's read, where that is needed.
- Read again all the same: a change below `contracts/`, and a task labelled `risk:sensitive`
  or with no known risk.

### A step left out

For the unit `repository` alone (#3548, #3594). The gate is asked with `full: false`,
and the builder can leave out a step of either recipe file by its `paths`
(`selection: "unrelated"`) or its `on` (`trigger_skip`). Its record names what the
tests run, `test_plan`. The lander checks that the records agree. It does not plan again.

- The run has the rows of the plan, one for one, with the same words, and its `full` is
  false if a path left out a step. A name twice in a plan fails. Without a plan every
  test step passed. A build or run in which nothing ran counts only by a plan.
- A build step that ran can say why it was chosen (`matched`, `required`). One that ran on
  chosen paths only (`changed_paths`) never counts.
- If a path left out a step, `compared` is the staged main, in the statement and in the
  work behind it, and the change touches neither `recipe.toml` nor `tests.toml`.
- **A release cut** is a change to a path of `[release]` in the merge's `tests.toml`, by
  the lander's own comparison of the staged main with the merge. It needs a plan, and each
  step of `[release]` that the plan has, at least one, passed.
- If that table or comparison cannot be read, no pass counts and no gate is asked. Line 5
  has the reason.

### Risk

The labels, the task and the closing issues come from `doc.forge.risk` alone
(#2930). Events only add: a `risk-high` that one ever showed counts until the
document shows its removal by the owner of the pull request's repository.

- `risk:sensitive` sets tier 3 where the task, the pull request or a closing issue has
  it or ever had it (#7707). No removal takes that back, not even the owner's. An unknown
  history, or a memory that is not whole, sets tier 3 too.
- Where the pull request's tier label is missing or too low, line 1 says so and the status
  has `minimum_tier`, for the coordinator. It is always of the `main` that the status names:
  a later train member, also one that joined, is judged again on that one for it. It is
  left out where the staged merge, the settings or the risk document are no longer those
  judged, where EVT has news of the change, and where one of these cannot be read.
- A moved issue counts under every name that the document gives it: for a
  `risk-high` once seen, for owner questions and for its events.
- Before each attempt the lander sends `req.forge.refresh-risk` under
  its lease, with a new ID. It takes other requests and events while it waits, and a `drop`
  then ends the attempt before it begins. Both checks of the attempt need the document of that
  final answer, at that revision, for this head and this stay at it. Its revision is
  the last thing read from the hub before the push. A retry or a restart
  before the push asks again. Recovery after a push does not.
- An event about the change that is delivered after the last read of the EVT
  tail stops the push too, though the document does not show it yet.
- No status says `ready` before both checks of the attempt hold. Until then
  line 1 is `missing`, with the reason if the forge gave none or refused.
- No document, one being refreshed, an old one, an unknown closing set or
  unknown labels leave line 1 `missing`, and the ask waits. So does an event
  after the document's `through` that makes the forge read again. A comment or
  a review on the pull request is one: its text can name a closing issue.
- A PR tier below the minimum, or none where the minimum is 3, leaves line 1 `missing`.
  The line first names the label that is enough. Then it names each fact that raised the
  minimum and what ends it (#7264): a path of `tier3_paths`, `tier-3` on the
  task, and `risk:sensitive` now or earlier, `risk-high` or an unknown or uncleared label
  history on the task, the pull request or a closing issue. Facts that do not fit the line are counted.
  A path is masked first, then escaped into ASCII, and a long one keeps both ends.
- An unknown history keeps the floor at tier 3. For a train member with
  incomplete history the lander asks again. Each request has its own
  `risk_seconds` window within the lease. Two reads with the same gap
  keep the member and its dependants queued while the rest get a new gate.
  Line 9 names the PR and remembered labels, including those of unknown order.
  Where the forge's reason means the first label of its subject in `seen.labels`,
  line 9 names only that label, and another first label is a changed gap.
  The lander revisits held roots in rotation, even without an event.
  It waits `retry_seconds` after each attempt before trying the next root.
  If a retry cannot determine the visit, the next request still names the
  stay saved with the hold. A complete read clears the risk hold. Dispatch
  still asks for fresh evidence.
- A label in the document's own memory (`seen`) is not cleared, also not by
  the owner's removal, which can be older than the sighting. Where the memory
  is not whole, any label may have been seen: only a removal by the owner with
  at least the id `seen.from` clears one, and none does without that id.
- When `no-hold` is due, a matching PR label in `hold_labels` blocks landing regardless of case.
  line 7 `fails` and names the label. The ask waits, asks for no gate, and goes on
  once the label is off. Both checks of an attempt read the labels from this
  document and confirm its revision before the push. V5 checks the rules revision last. Each check also
  reads `hold_labels` as it is then, and a list that changed after the second
  check stops the push (#3389). `owner_question_labels`
  does not change this. Unknown labels leave line 7 `missing`. As in v2, the labels
  of the task do not count here.
- The task counts for `risk-high` and for owner questions, also where it moved to
  another repository. So would every other closing issue, but that one is refused
  (below). The task alone gives the `risk:` label and a named tier, and
  the class and risk for the review rules. The pull request is never its own
  task.
- Without a usable document the review is not judged: labels that were not
  read are not `unknown`, which a rule can accept. A finding is then shown and
  ends nothing.
- Between attempts the status shows the document as it stands. The lander
  asks for no refresh then: a document left old waits for the adaptor's next
  read.

`override drop` or `set-aside` needs a sender that `landing.overriders` names. Its answer waits
until the journal shows what was saved. Until then the kit asks again every 30 s, and
the lander takes other messages. The drop is kept for its pull request, task
and head (#3384). A request that the coordinator sent before it knew of the drop
can come days later, so its asks for that head are refused. An ask from the
owner or the operator admits the head again, and only for that ask. A push
that leaves the head and a later one that returns to it end this, as they start
another visit for the coordinator. A landing of the pull request ends it too. A drop of
another head does not (#3468). An ask whose refusal cannot be stated is dropped in the
same way, and that refusal is not tried again (#4306).

### Closing

The task is the only issue that a landing may close (#1380, #3446). Any other ends
the ask `blocked` with `retry` false, at line 1, before a gate is asked for.

- **Commits.** Each commit of `main..head` of the staged merge is read. A keyword that
  the forge acts on is refused if it is negated, reopens an issue or names another
  issue than the task. The line has the short SHA, the issue and the phrase.
  Reword the commit.
- **Title, description, comments.** The lander reads none of them. It refuses each
  issue in the risk document's `closing.references` that is not the task, compared
  by `to`. Edit or delete the text, then ask again once the forge was read again: the
  forge drops its record then (seen on Forgejo 15.0.12: an edit of the description or
  of a comment, and a delete of a comment or a review).
- The forge also acts on the URL of one of its issues and on `#099` in a commit, which
  v2 let through. The lander does not know the forge's public address, so a URL of
  any host counts.
