# Lander

The landing service of #2410. `hgl-ai-lander` runs it, `pending [REPO]` lists
the open asks and `override` sends an operator's request. No live forge is
enabled: see the limits below.

## Service

One loop for each repository of the landing settings, beside the kit's service:

1. **Ask.** `req.lander.land` names repository, PR, head and task. It is saved
   under the repository's lease before the reply. A repeat changes nothing.
   An ask that names another task than Forge does is refused, or ended if
   Forge names the task later.
2. **Stage.** Read `main` and the PR head from the forge and commit the merge
   on the second host. A moved head, a conflict, a closed PR or a head already
   on `main` ends the ask.
3. **Judge.** One judge gives the nine lines of `evt.lander.status`, published
   when they change, and the decision to land. An ask that waits for
   evidence holds up no other.
4. **Gate.** The first ask that lacks only its gate, and whose gate can be
   planned, gets a `req.builder.run` for each platform of its unit. The
   request ID follows from the ask, head, visit to that head, `main`, unit,
   platform and any replaced build, so a restart repeats the request instead
   of adding one. Work is replaced when its own record or that of the work it
   reuses says so. The entry and the lease are checked again before a request. A standing pass at the same head and `main`
   is used again. A failed or refused gate ends the ask.
5. **Land.** Have the forge read the risk again (below), check the evidence,
   save the attempt, check again, push `main`
   and the mark together, mirror, publish `evt.lander.landed`, clear the entry.
6. **Restart.** Settle the saved attempt from Git before anything else. A push
   is never repeated and its outcome is stated under one event ID.

`evt.lander.refused` ends an ask, once for each request. The refusal is saved
before it is stated. After an interruption that same refusal is stated, even
if its reason has gone, and the ask cannot land. What can still change
(a missing review, a freeze, an open question) is a status and the ask waits.

`doc.lander.evidence` and its pages keep every fact the judge can use, saved
at its EVT place before the event is acknowledged. A place that was never
delivered stops every landing and fails the health check until `unskip`
delivers it. A page or fact lost after it was saved stops the lander's start.
The health check `evidence` is ok only when the next place is empty and an own
event of this run is within what was read; otherwise it says what is unproven.
The place of the lander's own status event stands for the EVT tail
until the kit reads it (#2649).

### Risk

The labels, the task and the closing issues come from `doc.forge.risk` alone
(#2930). Events only add: a `risk-high` that one ever showed counts until the
document shows its removal by the owner of the pull request's repository.

- A moved issue counts under every name that the document gives it: for a
  `risk-high` once seen, for owner questions and for its events.
- Before each attempt the lander sends one `req.forge.refresh-risk` under
  its lease, with a new ID. Both checks of the attempt need the document of that
  answer, at that revision, for this head and this stay at it. Its revision is
  the last thing read from the hub before the push. A retry or a restart
  before the push asks again. Recovery after a push does not.
- An event about the change that is delivered after the last read of the EVT
  tail stops the push too, though the document does not show it yet.
- No status says `ready` before the answer to that request is judged. Until
  then line 1 is `missing`, with the reason if the forge gave none or refused.
- No document, one being refreshed, an old one, an unknown closing set or
  unknown labels leave line 1 `missing`, and the ask waits. So does an event
  after the document's `through` that makes the forge read again. A comment or
  a review on the pull request is one: its text can name a closing issue.
- An unknown history keeps the floor at tier 3. It holds up nothing else.
- A label in the document's own memory (`seen`) is not cleared, also not by
  the owner's removal, which can be older than the sighting. Where the memory
  is not whole, any label may have been seen: only a removal by the owner with
  at least the id `seen.from` clears one, and none does without that id.
- Every closing issue counts for `risk-high` and for owner questions, in any
  repository. The task alone gives the `risk:` label and a named tier, and
  the class and risk for the review rules. The pull request is never its own
  task.
- Without a usable document the review is not judged: labels that were not
  read are not `unknown`, which a rule can accept. A finding is then shown and
  ends nothing.
- Between attempts the status shows the document as it stands. The lander
  asks for no refresh then: a document left old waits for the adaptor's next
  read.

`override drop` needs a sender that `landing.overriders` names. Its answer waits
until the journal shows what was saved. `override merge` is
refused until #2962.

### Settings

`[lander]` in the host's settings file:

| Key | Default | |
| --- | --- | --- |
| `hub` | | URL and credential |
| `landing` | | path of the landing file, read again at each use |
| `full_name` | | `OWNER/{repo}`: the full name on the forge, which the risk evidence must match |
| `forge`, `mirror` | | URL with `{repo}`; `credential`: a 0600 file with the Authorization value |
| `figures.lease_seconds` | 120 | repository lease. A change takes a new lease at the next look |
| `figures.lease_refreshes` | 3 | looks within one lease, at least 2 |
| `figures.lease_retries` | 1 | new leases tried for one ask after a lost one |
| `figures.recheck_seconds` | 60 | longest wait before another look, within the share above |
| `figures.retry_seconds` | 30 | wait after an error |
| `figures.ask_seconds` | 30 | wait for the builder's reply |
| `figures.risk_seconds` | 60 | wait for the forge to read the risk again, never past the lease |
| `figures.git_seconds` | 60 | limit of one Git command |
| `figures.page_bytes` | 131072 | size of an evidence page, up to the hub's limit for a document |

A change acts on the running service. A bad value keeps the last good one. The
health check `settings` shows the figures in force and the length of each held
lease. `hub` needs a restart.

## Operator commands

`override` alone lists the ways. Use `override merge REPO#PR HEAD` or
`override drop REPO#PR HEAD --at REVISION --ask-id LAND_ID` with the values
from `pending`. The kit also supports `skip ID` and `unskip ID`. Each request
takes `--reason TEXT` and optionally `--thread ID`. Alternatively supply the
whole body with `override --request FILE`. If the outcome is unknown, repeat
the same request with `--id ID` using the override ID in the diagnostic.
The service checks authority and applies the request.

## Sources

Source at `d58c72843033e429dcbab7c916090f981c475408` includes #2592 and #2630.

- `crates/gh/src/land/queue.rs` supplies the fold, order and age of pending asks.
  The private dispatch document holds REQ order, the task binding, any
  active drop and the saved attempt under one kit lease (#2480). Only
  fenced writes advance that state. Each accepted ID retains its fixed
  envelope and body across settlement. A retry after acknowledgment can
  have a new REQ place and still cannot renew or recreate the ask.
  Each save publishes the sorted queue without private state. A new
  holder replaces the public revision before serving, fencing delayed
  writes. Restart and request replay repair interrupted publication.
- `crates/hgl-ai/src/cmd/land.rs` supplies the pending command. It reads
  the public documents, uses one clock reading for age and sorts by intake
  time, repository and PR. The JetStream test plays a coordinator request,
  redelivers it across lease takeover, and runs the command as the operator
  before and after withdrawal. The test injects intake time pending #2915.
- `crates/proto/src/review_{facts,policy,judge}.rs` supply the judgement and dated
  fixtures. Check the rules document against its retained hub revision.
  Check repository freezes from that same revision on each gate pass.
  An optional end releases the freeze when the hub clock reaches it.
  A later freeze leaves recovery of an already pushed merge intact.
  The TOML policy reader runs in tests only.
- `build.rs` and `schema.rs` copy the rules unit's contract reader. The binary
  includes schemas from this tree and resolves their references without a checkout.
- `redact.rs` uses the subset of the proto diagnostics already copied by the rules unit.
- `crates/forge/src/forge/{git,forgejo/land}.rs` supply the isolated Git workspace,
  merge and mirror staging. The mark takes the epoch pattern from
  `crates/release/src/release_back/git.rs`. Recovery fences before reading primary.
- `crates/gh/src/gate/policy/neon.rs` supplies per-original receipt facts.
  Read task labels as in `units/coordinator/src/class.rs`. Git must prove
  writer roots and review delta bases are on the staged main's history.
  Each completed write-capable turn contributes its seat and any model
  family even when the head stays put (#2658). Match starts with unique
  ends and verify named predecessors separately from the Git chain.
  Carried authors count even after their base reaches main. Exclude writers' own
  signoffs and writer-family reviews before reading delta bases. This
  applies to every policy stage. A missing review due to a writer-family
  receipt carries the writer list for `evt.lander.status.v1` in `review.wrote`.
  A checkout answer keeps its first EVT place across new event IDs.
  For sign-offs and unverified findings with no trusted checkout, an exact
  copy of the fixed envelope (apart from its ID) and body keeps the first
  place too. Revocation excludes that original before Git checks. A missing
  stage or sign-off reports the excluded sender and place.
  For a review of this head against an earlier main, prove disjointness
  separately for every distinct reviewed main. As in v2, the repository's
  `global_paths` extend `.github/`, `Cargo.toml` and `Cargo.lock`.
  The landing file has no separate fleet override. The staged tree still
  needs a gate pass against current main.
  Conflicting answers block dispatch. Findings on the target from an
  unrevoked bridge still set the cutoff when a review cannot earn credit.
  The hub authenticates the bridge. Match the envelope role and seat parts,
  never an inferred worker name or a key from a message. No v2 key can
  establish `Proof::Key`. The bridge owns the checkout stamp.
- `crates/gh/src/tier.rs` supplies label precedence and prefix matching. Pair
  the task-bound comparison with a non-draft read for the same visit to the
  head. A return requires a newer push (#2791). Only original reviews,
  signoffs, builds and verdicts after that push count. A new gate can
  restate verified work with its own build and run IDs. Check the union of paths
  from merge base to head and from current main to the verified staged tree.
  Both names of a rename count for scope, tier and signoff. Scope matching
  follows `units/forge/src/adaptor/ready.rs`. Reopen the landing file on every
  check. The owner supplies
  `tier3_paths` explicitly, including an empty list. No small-fix discount.
  The Git mark fences delayed pushes across repository lease changes.
- `crates/gh/src/land/service/record.rs` and `crates/gh/src/landing.rs` supply
  record validation, revision checks and the outstanding push obligation.
  Dispatch checks the same evidence before and after the fenced save.
  After object transfer, recheck owner thread revisions and keys, retained
  rules, every work revision and the landing file. Then refresh the lease,
  read the EVT tail, and read every one of those revisions once more.
  The last EVT read is the fixture's evidence snapshot: a replacement
  or freeze written before it, or while it runs, rejects acceptance even
  without its event. The freeze time, the landing file and then the lease
  deadline are checked, with no further await, before submission.
  Recovery and retry first require the saved primary identity.
  Recovery publishes the original review and task (#2607) with v2's
  merge event ID before settling the queue. A conflicting event blocks
  settlement.
- `crates/gh/src/builds.rs` supplies the gate target and dispatch pass.
  Pair each statement with its original using the work and artifact checks
  from `units/deploy/src/proof.rs`. Read both build event versions.
- For v2's `blocking_threads` check in `crates/gh/src/gate.rs`, Forge
  publishes the count on reviews and thread snapshots. Dispatch requires
  the latest original at this PR and head to report zero. A PR read's
  unresolved total cannot establish that the blocking count is zero.
- The architect bar requires an eligible signoff at this head in addition
  to the clean review. As in `crates/gh/src/gate/owner_questions.rs`,
  check current labels and read `doc.owner.thread.*` on each dispatch
  check. The label default is `needs-owner`. An empty replacement leaves
  the thread check in force.

## Integration tests

`tests/integration/service.rs` runs the service against a played coordinator,
builder, tester, bridge and a bare Git forge: one landing on JetStream, the
rest on the memory hub. The lander is stopped at each write of a landing in
turn: the dispatch journal, the public queue, the status, the landed event
and the gate request. Each write of a refusal fails in turn. Interrupted
evidence writes are unit tests of `history.rs`.

The integration tier runs isolated NATS servers and bare Git repositories.
Played peers publish the request, gate events, work documents and rules.
After a push, the test moves the source branch, replaces the lease holder
and Git workspace twice, changes the policy and checks for one landed
event with the saved judgement.
A second case publishes a late risk change after the fenced save and checks
that neither Git ref moves. The fixture checkpoints ten events with their
original places under a private lander lease before deleting them from EVT.
After takeover, a gap or stale prefix blocks retry. Reloading the checkpoint
keeps the higher tier in force even though the surviving snapshot omits it.
Another case opens an owner question after the fenced save and checks
both refs before the next holder reconciles the missed push.

## Limits before live use

- Both rules-based and override landings stay closed in production pending
  protected Forgejo proof under #2962. Dispatch refuses an unsupported
  endpoint before saving an attempt. A normal Git push can omit an unchanged
  PR ref. The forge must verify the author's current head in the same
  transaction that moves main and the mark, or serialize all three.
  The bare Git fixture supplies one PR's source binding and the visit
  that earned its evidence. The receiver checks source, pull ref and
  visit together with both updates using `git update-ref --stdin`. A stale
  pull ref cannot conceal a source move or deletion. Returning to the
  original SHA still changes the visit. The fixture supplies these changes
  explicitly. Live tracking, cross-repository enforcement and any shared
  binding or visit contract with #2392 remain open. Hub reads and the Git
  transaction remain separate, so a write after the evidence snapshot can
  still precede the commit. Live use requires the receiver to serialize
  invalidations of work, original producers, rules and freezes, owner
  thread membership and revisions, protected settings and EVT coverage
  with the conditional main and mark commit (#2962). It must also supply a
  primary identity that survives reconnect and restart and that a copy
  cannot inherit. The fixture assigns one to each disposable repository.
- Accepted IDs accumulate in the repository document. Bound its size
  before live use without invalidating old request IDs.
- A forge v1 review with `owner = true` identifies the reviewer. It cannot
  show whether the approval was dismissed, superseded or deleted. Until
  #2960 and the forge publisher (#2392) supply the current decision on this
  PR and head, refuse `bar = "owner"` and the exception for a new omission
  even when the builder reports `no-builder`.
- Dispatch tests use one unit, explicit verdicts and a required review.
  All platform omissions are refused pending checks of protected settings,
  recipes on main and the staged merge, the release list and builder capability.
  The builder's own statement supplies the build recipe revision. The
  test recipe revision is the digest of the staged merge's `tests.toml`.
- A change must lie in one `units/<unit>/`. One that also touches `contracts/`,
  `kit/` or another path waits: its gate is not chosen yet.
- Revocations come from `landing.revoked`. A revoked signoff's effect on a
  landing already judged is #2972.
- Not done: `land check`, `evt.lander.landed` for a merge made by hand
  and repositories that follow another (#3111).
- Paths outside configured prefixes currently contribute tier 2 (#2924).
  Recorded origins, new sensitive files and `tier3_new_exceptions` still need
  the rest of v2's path checks (#2929). A tier 2 waiver can be wrong for those files.
- A question names its issue by a short or a qualified name. One with the same
  repository name and number blocks even if the owner differs.
- The refresh proves what the forge showed when the adaptor read it. A change
  after that read is missed where its webhook is late or never comes (#2962).
- The coordinator reads label events until #2409. For a task labelled before
  the hub existed, its view of the class and the lander's can differ.
- An issue's events carry no owner. A `risk-high` event of another owner's
  repository with the same name and number counts too, which can only raise
  the tier. The document's subjects stay apart by full name.
- EVT retains 14 days and the judge needs it from place 1. There is no
  starting place to set: nothing can show what an unread place held.
  1. Start the lander within 14 days of the hub's first event.
  2. Before the first landing, its `evidence` health check must be ok: read
     through the newest place, with none missing.
  3. If place 1 is gone by then, nothing lands. Ask the architect. Do not
     set a place by hand.

  A range lost later stops every landing (#3257). Evidence pages accumulate.
- Nothing writes the risk document yet (#3275). Until then every ask waits at
  line 1.
