# Sources in v2

## Sources

Source at `d58c72843033e429dcbab7c916090f981c475408` includes #2592 and #2630.

- `crates/gh/src/land/queue.rs` supplies the fold, order and age of pending asks.
  The private dispatch document holds REQ order, the task binding, any
  active drop and the saved attempt under one kit lease (#2480). Only
  fenced writes advance that state. Each accepted ID is kept across
  settlement, with a digest of its fixed envelope and body. A retry after acknowledgment can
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
- The masking rule, the escape and the cut of one line are the kit's `redact` module, imported in `lib.rs`.
- `crates/forge/src/forge/{git,forgejo/land}.rs` supply the isolated Git workspace,
  merge and mirror staging. The mark takes the epoch pattern from
  `crates/release/src/release_back/git.rs`. Recovery fences before reading primary.
- `crates/gh/src/gate/policy/neon.rs` supplies per-original receipt facts.
  Read task labels as in `units/coordinator/src/class.rs`. Git must prove
  writer roots and review delta bases are on the staged main's history.
  Each completed write-capable turn contributes its seat and any model
  family even when the head stays put (#2658). A deputy's turn is no evidence,
  and a chain that names the deputy as a writer is refused (#3957). Match starts with unique
  ends and verify named predecessors separately from the Git chain.
  A turn that ended where it started, at a commit of main, wrote nothing and
  breaks no chain, but its seat and family still count (#7309).
  An applied coordinator override for this task, PR and head can set aside
  one detached writer line by its exact tip. Its seats and families still
  count. A carried root on that line cannot prove the reviewed line's root.
  On upgrade the lander scans retained EVT once through its saved cursor
  for decisions that older versions acknowledged without saving. It keeps
  their original places and leaves recorded gaps unchanged. If EVT is
  unavailable, earlier pushes can still settle. A fresh landing retries
  the scan before judging the change.
  Carried authors count even after their base reaches main. Exclude writers' own
  signoffs before reading delta bases. The lander has no family rule of its
  own: a stage of the review policy refuses a writer-family review unless it
  sets `writer_family_counts` (#3470). Such a review
  causes a Git read only where a stage of the matched rule could use it, or,
  at an open finding, lacks only the current `main` (#3512). Only a review that can count answers a finding: never
  one of a seat that wrote the change, and any other only if a stage of the
  matched rule takes it by every condition that names no other stage (#3526).
  One of a writer's family must also have the stage's role (#3508), as in
  `units/coordinator/src/proof.rs`. Where only its `main` is too old, the ask
  waits for a new review and is not refused, and the status shows the receipt
  as missing. The coordinator does not request that review yet: it tells the
  controller, who has to get one (#3551). A review missing at a stage that refuses
  such a receipt carries the writer list for `evt.lander.status.v1` in
  `review.wrote`.
  A checkout answer keeps its first EVT place across new event IDs.
  For sign-offs and unverified findings with no trusted checkout, an exact
  copy of the fixed envelope (apart from its ID) and body keeps the first
  place too. Revocation excludes that original before Git checks. A missing
  stage or sign-off reports the excluded sender and place.
  Before dispatching train work, publish `under_way` for every member of the
  pinned gate in `doc.lander.queue.v1`. Waiting entries outside the gate stay
  free to follow main. Admission and release advance each affected entry's
  revision so an earlier drop cannot match. The private queue still records
  one push owner.
  An idle merge of main has a projected Ready and no author turn (#6816).
  For each such gap, check both parents, reachability of the second on
  published main and equality with Git's clean merge tree. Keep the original
  writers. A review can follow successive pushes only where the stage accepts
  `merge`. Check every step for disjoint changes and compare the complete PR
  diff by path, mode and object ID. Match the receiver's saved visits to
  the observed heads, including labels and thread counts, and apply both
  visit cutoffs to clean receipts. Keep at most 32 consecutive visits per
  pull request, shortening those histories to fit the shared document.
  A missing source visit rules out carry. A delayed finding on any earlier
  head still requires a later eligible answer, even when an intermediate
  head supplies the clean review. A proven carried review or an exact
  review on the current head can answer that earlier finding. A finding
  on the current head requires an exact review there.
  Each stage applies its own `after_findings`
  rule. Apply the designer's read cutoff before deciding whether exact
  reviews suffice. Prove each reviewed main against that head.
  A changed or unproved diff needs a new review. No
  signoff, delta review or gate pass follows the receipt to the new head.
  For a review of this head against an earlier main, prove disjointness
  separately for every distinct reviewed main. As in v2, the repository's
  `global_paths` extend `.github/`, `Cargo.toml` and `Cargo.lock`.
  The landing file has no separate fleet override. The staged tree still
  needs a gate pass that counts on current main ([above](gates-ahead.md#gates-ahead)).
  Conflicting answers block dispatch. Findings on the target from an
  unrevoked bridge still set the cutoff when a review cannot earn credit.
  An open finding stops the landing under every policy, also where a stage
  without `after_findings` takes an earlier clean receipt (#3388). Only a later
  clean receipt that the matched rule takes answers it.
  The hub authenticates the bridge. Match the envelope role and seat parts,
  never an inferred worker name or a key from a message. No v2 key can
  establish `Proof::Key`. The bridge owns the checkout stamp.
- `crates/gh/src/tier.rs` supplies label precedence and prefix matching. Pair
  the task-bound comparison with a non-draft read for the same visit to the
  head. A later opening with no comparison replaces none (#3377).
  An edit that states `base_changed` as false keeps it, and needs a new read (#3738).
  A return requires a newer push (#2791). Only original reviews,
  signoffs, builds and verdicts after that push count. A new gate can
  restate verified work with its own build and run IDs. Check the union of paths
  from merge base to head and from current main to the verified staged tree.
  Both names of a rename count for scope, tier and signoff. The scope is the unit
  that the gate was chosen for: no assignment names paths, and Forge checks at each
  Ready what the task's labels allow. Matching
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
  A replacement or freeze written before the last EVT read, or while it
  runs, stops the push even without its event. The receiver refuses what is
  written later. The freeze time, the landing file and then the lease
  deadline are checked, with no further await, before submission.
  Recovery first requires the saved primary identity. A new attempt does so only
  while the last one is not over (#4297).
  Recovery publishes the original review and task (#2607) with v2's
  merge event ID before settling the queue. A conflicting event blocks
  settlement.
- The matrix of the kit's gate is `ci/v3-gate.sh`'s: the kit, then each unit. The path
  rules follow `units/checks/src/change.rs`, and the targets
  `units/builder/src/lane/reviewed.rs`.
- `crates/gh/src/builds.rs` supplies the gate target and dispatch pass.
  Pair each statement with its original using the work and artifact checks
  from `units/deploy/src/proof.rs`. Read both build event versions.
- For v2's `blocking_threads` check in `crates/gh/src/gate.rs`, Forge
  publishes the count on reviews and thread snapshots. Dispatch requires
  the latest original at this PR and head to report zero. A PR read's
  unresolved total cannot establish that the blocking count is zero.
- The architect bar requires an eligible signoff at this head in addition
  to the clean review. A later `evt.roles.blocked` of an architect that names this head
  withdraws every earlier one, whichever seat of the role sent either (#6080). Line 3 then
  `fails` and names the objection, and the ask waits for a new signoff. It counts from a
  revoked bridge too. The withdrawn signer's family stays excluded where a stage excludes
  `signers`. The attempt binds that kind under this bar. As in
  `crates/gh/src/gate/owner_questions.rs`, check current labels and read
  `doc.owner.thread.*` on each dispatch check. The label default is `needs-owner`.
  An empty replacement leaves the thread check in force.
