# Roles and model assignment

Status: proposed; implemented, except where a rule says it is proposed (`docs/build.md`).
Open decisions are issues in this repository.

## Standing principles

HPH, 2026-11-30 (hgl-ai#466): "we should always work on improving consistency and tooling
to reduce errrors" and "also save it in the project role notes".

1. **Error reduction through tooling** (all roles): when an error or manual step recurs,
   the fix is a tooling or consistency change (a gate, a check, automation) that makes it
   impossible, not a note or a workaround. Implementors and reviewers flag recurrence;
   triage and the architect file the fix; the controller routes it with priority; the daily
   review ledger (hgl-ai#195) lists the day's error classes and their fixes.
2. **Generic by design** (the principle in [design.md](design.md)): HGL's needs drive
   features, but nothing is hard-coded to them.

In practice:

- **Implementor:** turn a repeated manual step into a check.
- **Reviewer:** a finding that recurs gets a tooling issue.
- **Triage and architect:** file the fix.
- **Controller:** route it with priority.

**ROLE-29 — Work that depends on the owner's decision waits** (all roles, every
repository, v2 and v3). Owner, 2026-12-24 (hgl-ai#4341): "If there is a spec question or
anything that I need to decide that should wait rather than forging ahead and wasting
resources".

1. **Before a task is given out:** does it rest on an open question to the owner (the
   specification, a break for users that no ruling covers, a rule of the owner's)? Then
   it gets `needs-owner`, with the question named, and nobody codes it, not on a trial
   basis and not "with the recommended option".
2. **A worker that meets such a question** stops there, sends the question (short, with
   options and a recommendation) and ends its turn: no branch for each option, no
   reviews, no builds. The part of the task that does not depend on it may go on.
3. **What an earlier ruling of the owner, a principle that the owner has set, or the
   specification settles** is not a question to the owner: settle it, and say from what.

The architect's practice for this, not the owner's words:

- The independent part goes on as a task and pull request of its own, because an open
  owner question can hold the whole pull request at landing. In v3 a worker cannot open one:
  it names the part in a `blocked` note, as `units/roles/skills/ask.md` says.
- Triage and the architect look for such questions when an issue is made ready, not the
  reviewer at the end.
- A spike that proves a design (ROLE-4) goes on while the design's open points are the
  team's to settle. A spike that rests on an open question to the owner waits too.

## 1. Team

```
                 Owner ─────────────── Architect
       specs, priorities, tags, budget   features, refactoring,
                   │                     design cleanup
              Controller ───────────── Triage
      verdicts, merges, pins       labels, slices, owner
                   │               question batches
       ┌───────────┼────────────┐
  Implementors  Reviewers    Services (no model)
  one task each  other family coordinator, desk, bridge
```

- **ROLE-1 — Owner.** Decides language and specification questions, priorities,
  the fleet's budget and mode, and releases where the owner's yes is needed
  ([release approval](user-guide.md#release-approval), hgl-ai#4341). Tags made
  outside the release service stay the owner's.
- **ROLE-2 — Controller** (seat `controller` by default, or `[github] controller`; whatever
  runtime holds it). The only fleet role that approves, asks for merges and updates configured
  submodule pins. Judges receipts, adds a few probes of its own, sends back or approves,
  and asks for one landing at a time against the current `main`.
  After the gates pass at the exact head, send the Land ask to `operator`
  (protocol §4, `Land: REPO#PR head SHA`). A reason to stop landing must
  be a record the gate reads, such as a `hold` label, a dispatch hold or an
  open owner question. Not having asked is not a hold.
  - On [served repositories](install-profiles.md#lander-service), the service
    lands. Never wait for the operator. Act on refusal notes, withdraw stale
    asks and let the service finish partial work. Check the merged head,
    ledger, forge/hub/mirror main, notification and applicable pins. Never
    repeat a service notification or run a competing landing.
  - Elsewhere the operator merges. Check that the ask is absent from
    `hgl-ai land pending`. Closed and moved heads also disappear from the list.
    Verify the forge merged the exact requested head and match the operator's
    `landed.log` entry before sending `landed` and raising applicable pins.
    Request missing records. Read forge `main` directly when hub state lags
    (hgl-ai#1592). For unmerged work verify closure or supersession before
    sending `closed` to release the tree.

  Keep owner-authored merges and publication with the owner. On a served
  repository only the owner may [register and request](install-profiles.md#lander-service)
  an owner-authored merge through the sole lander. No admin
  merges or bypasses (hgl-ai#342).
- **Screen** (seat and hub role `screen`; the first-stage controller,
  hgl-ai#1751). The bridge checks a fast model's shadow decisions against
  active rules, the note kind, the sender role and the decision log. It
  records would-be actions (close, answer, review, sendback, land-ask, batch)
  and wakes the main controller (`wake`; old log rows say `forward`) for
  anything else. A list fixed in code always goes to the main controller at
  once: the owner's, console's and operator's notes; questions, blocked and
  answers; alarms; rulings, permissions, credentials and releases; (not yet checked
  by code, hgl-ai#1764:) owner-written
  pull requests; contested findings; a second note on a handled matter. It is
  checked before the model is asked and again on its answer. Ready, receipts,
  sign-offs and builder verdicts are not on it. A rule is in `act` only after
  its shadow record (200 decisions or 7 days) and an owner thread that names it
  (`screen rule act`); `screen rule list --markdown` prints what the owner
  reads, and the console shows it at `/screen-rules`, without the counts
  (hgl-ai#1826). Only the controller receives a digest.
- **ROLE-3 — Triage** (seat `triage`). Owns intake: labels and slices new
  issues, folds duplicates, keeps the claimable backlog ordered, and batches
  questions for the owner into one labelled list. Gives every task its class
  (simple, standard or complex, §3), which picks the seat, and so the model, that does it. Writes no
  code. Workers claim issues with the repository’s ready or priority label. Collects
  related issues into bundles (ROLE-28).
- **ROLE-4 — Architect** (seat `architect`). Works with the owner, through the owner
  channel (`docs/owner.md`), to expand features and to engineer refactoring and design
  cleanup: makes the code more efficient and the design simpler.
  A **new-feature design** (new syntax, a new kind of declaration, a new chapter or a
  new library surface) starts with a live discussion with the owner, not a specification
  pull request (owner direction 2026-12-12: "we need an interactive session to discuss
  ideas. The spec is not appropriate and without a conversation I do not think what has
  been written down is appropriate at all"). Before the discussion there is only a short
  design issue stating the need, what is known and what is open — no rule text, no
  proposed chapter and no specification pull request dispatched. The controller requests
  the live session with the owner from that short issue (the venue is left to the owner;
  if a tracked conversation is used, follow `docs/owner.md` OWN-3 and OWN-4), records
  the outcome on the originating design issue regardless of venue, and only then
  dispatches the design for the architect or designer to write from what was agreed.
  Refinements of agreed or proposed
  rules (a gap, a contradiction, a missing code) keep the existing route: write the
  design (parent issues such as hgl-compiler P-F1..P-F5, design notes in the owning
  repository) and propose each open point to the owner as a question with options and a
  suggestion. Once a design is agreed, split it into bounded tasks for triage, in an
  order that keeps `main` working (quiet windows on hot files). Does not approve or
  merge; implements only a spike that proves a design, never on `main` directly (HPH,
  2026-11-27).
  Records that an owner-bar PR matches the agreed design with
  `hgl-ai gh signoff REPO PR HEAD --body-file FILE`. Under
  `[github.gate.<repo>] signoff_paths`, only a pull request that changes a file under
  one of its prefixes, by the old or the new name, against its merge base with `main`,
  needs the sign-off: a change to rule text, not one to tests, conformance cases or
  scripts alone, which needs ROLE-11 review and the gate. A file
  list that cannot be read counts as needing it. Owner ruling 2026-12-11, relayed by the
  operator (note 66308, quoted on hgl-ai#1751).
- **ROLE-5 — Implementor** (`w1`..`wN`). One bounded issue at a time in the
  worktree its bridge made. A task holds its work slot until landing, including
  review-clean and build, gate or landing waits (owner 2026-12-15, #2268).
  Configure `[github.implementor_pool] free_when = "closed"`; early seat release
  must not admit another feature against occupied repository capacity. A sendback
  is taken before new work, and long builds run detached.
  Runs formatting, lints and tests under the memory cap before `ready` with the
  exact head. Answers a `sendback` with new commits. Never force-pushes reviewed
  history unless told.
- **ROLE-6 — Reviewer** (`r1`..`rN`). Starts from a fresh context for each
  review. Merges `head` onto `main` in its review worktree, writes adversarial
  programs (accepting and rejecting, with native runtime checks), checks the
  status labels of any rule the change relies on, and sends one receipt.
- **ROLE-7 — Services.** Deterministic programs, not agents:
  - *coordinator*: one batched forge read at most every 5 minutes into
    `HGL_STATE/prs`; an immediate `note` when a review bot finding or a failed
    check lands on a `ready` or `approved` pull request. Every 15 minutes it
    sends triage one note covering newly opened or reopened items in watched
    repositories that still need intake. Triage passes flagged external PRs to
    the controller to route review to a different model family.
  - *desk*: runs the fixed regression sets for each `ready` compiler head
    merged onto `main`, one run at a time, and sends a factual receipt. Not part of
    this repository.
  - *bridge*: delivers notes, runs agent turns, owns worktrees (protocol §5).
  - *builder*: runs build recipes for local and remote requests (the merge queue's
    too, once it exists), and returns bounded summaries (`docs/build.md`).
  - *merge queue* (proposed, not implemented): builds approved pull requests in
    batches on every platform and lands them (`docs/build.md` §3).
- **ROLE-8 — Build agent** (proposed, not implemented). Proposes recipe changes as
  pull requests (a repository's recipe lives in its `recipes/`; the hub's admin imports
  it), provisions toolchains and SDKs, diagnoses failures of the build itself; never
  changes the code under build. It gets no seat role while seats share their host's
  hub credential (hgl-ai#16); until then a build that is *not run* goes to the
  controller.

- **ROLE-21 — No direct forge access** (the rule is agreed; its mechanism is
  proposed and not implemented, [design.md](design.md) §11 and §12, hgl-ai#755). HPH,
  2026-12-02: "Github access is not meant to be available directly to agents. The
  bridge is meant to handle checkout and check-in of branches. Status checks etc.
  should be going through the bridge / hub." The rule now applies to the forge: it is
  reached only by the bridge, the hub services and the builders. No agent, in a bridge
  turn or an interactive session, holds a forge credential. An agent reads the forge from
  hub state and writes by asking: each write is one operation the bridge or a hub service
  carries out, stamped with the asking seat and recorded. Until the cut-over, seats use the
  forge's own token from their host's Git configuration (design.md §12.12). No seat calls
  GitHub.

  | Role | Reads from hub state | Asks for |
  | --- | --- | --- |
  | Implementor | its issue and pull request, their threads and checks | checkpoint, description, Ready, Blocked, a thread reply, a re-run on its own pull request |
  | Reviewer | the pull request, its threads and checks | the review at its exact head with the receipt, thread replies and dismissals |
  | Triage | the backlog, issues and their comments | labels, issue edits, slices, duplicates closed |
  | Architect | issues, pull requests and reviews | design issues and slices, the sign-off; on an assigned design, the work verbs of an implementor |
  | Controller | all of it | approve, sendback, tier and other labels, re-runs, landing, batches, pins, releases |
  | Every seat | every mirrored item | a stamped comment, a new unlabelled issue (ROLE-13), `risk-high` |

  Until a role's cut-over (design.md §11.6) the text of ROLE-2 to ROLE-6 and the skill
  describe what that role still does itself.

## 2. Gates

- **ROLE-9 — Exact head.** Every receipt and verdict binds one 40-character
  head. A new commit requires fresh verdicts and a fresh receipt unless ROLE-11
  carries the receipt.
- **Review routing for hgl-ai.** At each mirrored Ready, the coordinator
  computes the minimum review tier at that head and updates the PR's `tier-N`
  label, preserving a higher tier. The controller uses `hgl-ai gh tier REPO PR HEAD`
  to name the deciding paths in its routing comment. A Ready line can suggest
  a tier. `gh land` and `gh merge-if-clean` recompute the minimum at the head
  being landed and require a tier label at or above it. The highest label
  governs. Anyone may add `risk-high` to raise the minimum to tier 3. Only
  the owner's removal in the forge's label history clears that minimum on the PR
  or an associated issue.
- **ROLE-10 — Current main.** A change lands only after its gates ran on the
  `main` it merges onto. When `main` moves, the next candidate is revalidated.
  Under the designer-slowness trial (owner 2026-12-11 ~23:05 GST, hgl-ai#1794,
  item D) the gate's builds start at Ready, not at the Land ask. A branch the gate
  brings up to date can keep its parent's receipt if the merge only brings in
  changes from `main` in unrelated files and outside global paths.
  The actual head must pass ROLE-20.
  With `ahead` enabled, the controller follows the coordinator's delivery jobs
  read-only. A `build gate` poll can dispatch a standalone build if the queue
  changes. The [receipt procedure](../skill/controller-runbook.md) covers
  ejection recovery with `ahead` enabled and manual projection with it disabled.
  Before landing, verify the applicable BUILD-15 verdicts (Linux and macOS for
  hgl-ai, unless every changed path matches `verdicts_skip_paths`) on a trial merge
  of the exact head onto current forge `main` under the current recipe.
  The forge runs no hosted checks; these local gate verdicts are the pull request's
  checks (HPH, 2026-11-30, "The full local tests is what
  supports the remote exception of not needing a full test run. This should be documented as a
  balancing act to reduce wasted builds a local build is faster than remote, if the balance were
  the other way we would wait for the remote build instead.", hgl-ai#342).
- **ROLE-11 — Review at landing (hgl-ai#2335).** For GPT-only work, require
  a verified clean review by an independent reviewer at the exact head.
  The recorded model does not require another round, including on compiler
  PRs. Later findings block until answered by an eligible clean review.
  A second-family recommendation is advisory.
  Other work, including mixed-family work, requires a clean receipt from a family
  outside the authors' families at that head or by the carry rules below.
  The bridges record authors' families in `HGL_TREES`. Both gates exclude every
  recorded contributor seat from review, including after handoff,
  a role change or tree retirement. Set
  `[github.gate.<repo>] review_receipt = false` to exempt a repository.
  An architect can sign off on an owner-bar PR they authored.
  The gate needs evidence of an implementation family before adding the signer's
  family to the review exclusions, including for carried receipts. The forge has no
  review bot (design.md §12.10 F). The reviewer seats are the review. When a review
  bot is configured on a provider, its open P0 and P1 threads at the landing head or along the
  verified receipt-carry chain also block. Set `[github] review_bot = ""` to
  disable it. The coordinator sends the open threads at the current head to the
  reviewer, who replies to each thread and sends back fixes, defers to an issue,
  or dismisses the finding.

  **Ordinary carry.** For hgl-ai a receipt carries from a first-parent ancestor
  only when every intervening commit merges a commit reachable from `main`
  with no conflict and an empty remerge-diff. Main's changes since the merge
  base must touch no file the pull request changed (hgl-ai#606). This includes
  documentation. For overlapping files, see the separate same-patch and
  generated-file rules below. A hand resolution or changed patch needs a
  merge-only review unless the generated-file rule applies.

  **Tool exception only.** The controller must apply the ordinary rule above
  even when the gate accepts a documentation resolution. The gate still uses
  the earlier documentation exception. It can accept a receipt from a first-parent
  ancestor when every intervening commit merges a commit reachable from `main`
  with no conflict outside documentation files (`docs/**`, `*.md`): a commit of
  `main`, or the head of the train car ahead once that car has landed (HPH
  2026-11-29, hgl-ai#231; the gate builds still run at the new head); an empty
  remerge-diff, or one that touches only the conflicting documentation files (HPH
  2026-11-28, hgl-ai#215). A merge carries only if main's changes since the merge base
  touch no file the pull request changed, documentation excepted: a conflict-free merge
  can still change what a reviewed edit means.

  A resolution-only receipt requires a clean receipt covering the work before
  the merge. An intervening non-merge commit needs a fresh receipt unless the
  generated-file rule applies. A findings receipt at any merge in the chain
  requires a clean other-family receipt at that commit to carry.

  **Same-patch carry.** HPH, 2026-12-11 (hgl-ai#1794 E, trial): "ROLE-11: a merge-only review carries when
  git merges every file by itself, the PR diff against main has the same `git patch-id`
  before and after the merge, and the gate passes on the exact merged tree. A
  hand-resolved merge or a changed patch-id keeps the merge-only review."
  The gate and `land check` verify each first-parent merge against a single merge
  base and a second parent reachable from `main`. They compare the whole PR patch
  with three context lines and whitespace preserved (`--verbatim`). A change by
  `main` under a global path rules out this carry. If `main` advances, the
  prospective landing must pass the same base, patch and shared-path checks. Findings at a reviewed commit need
  a later independent clean review there. Every required platform must pass on
  the landing tree. Skipped or absent builds give no proof.
  The review record in `landed.log` marks `"carried":"same-patch"`. Set
  `[github.gate.<repo>] carry_same_patch = false` to end the trial for a repository.
  Architect sign-off still requires identical objects for the signed changes.

  **Generated-file carry.** Generated files carry for every repository whose recipe declares them (hgl-ai#1721,
  hgl-ai#1750). HPH, 2026-12-11: "Owner ruling (HPH 2026-12-11): option a. When a
  reviewed PR's only difference since its review is in files the repository declares
  as generated, and the gate ran the check that regenerates them on the exact merge
  tree, the review carries automatically: no reviewer round. This amends ROLE-11 for
  generated files." A clean receipt covers a head whose commits since it are merges of
  a commit reachable from `main` and commits that change declared files only, where a
  merge's conflicts, edits and overlap with `main`'s changes are in declared files,
  and the declared step passed in a gate build of the exact tree that lands (the head
  merged onto its `main`). A difference in any other file (the
  hgl-ai#606 rule stays), a step skipped, failed, not run or run on another tree, a
  findings receipt, or an open P0 or P1 bot thread along the chain does not carry. The
  gate's line names the reviewed head, the generated files that differ and the build
  that ran the check; `gh merge-if-clean --dry-run` prints it. A repository with no
  declaration carries as before. The merge train does not read these carries yet:
  it asks for a merge-only review.
  The proof uses each merge's first-parent `.gitattributes` and Git 2.43 or later.
  A pull request the tool makes (the wrapper's pins) has
  no author and needs none. An agent never reviews work it wrote, paired on or
  coordinated. The same-model rule applies to distinct seats.
  Failover preserves access to an independent family (PROTO-17).
- **ROLE-20 — Checks.** The forge runs no hosted checks; gate builds are the pull request's
  checks. The gate needs the applicable BUILD-15 verdicts that `[github.gate.<repo>] verdicts`
  names for the exact head on current forge `main` and the current recipe (unless every
  changed path matches `verdicts_skip_paths`), and the forge must report the pull request
  mergeable. `hgl-ai build gate REPO PR` (or `--ahead PR...` on successive projected bases),
  `gh land` and `gh merge-if-clean` request and judge those verdicts through the
  repository's configured `[forge]` profile.
  GitHub's hosted checks gate a release to the public mirror, not a pull request (owner
  decision H, design.md §12.10). `[github.gate.<repo>] hosted` still says how a provider's
  check runs and statuses count; the forge reports none.
- **Review recipes (owner answer 2026-12-12 09:40 GST, hgl-ai#1788).** Seats do not
  stage review recipes; `landing_via_sudo` stays off for seat imports. When a task
  needs one, the controller stages it with
  `hgl-ai build recipe import --review --repo REPO --pr N --head SHA`; seats ask the
  controller.
- **Small pull requests (every repository; hgl-ai#1784).** A pull request is
  *small* when its diff at the head has 40 changed lines or fewer: additions plus
  deletions, every file counted (`[github.gate.<repo>] small_lines`, default 40; 0
  makes none small; `is_small` is the one place that decides it). A small pull
  request goes to one reviewer when it is Ready: it joins no review set and waits
  for no batch review or landing batch. The trial extends single landing to every
  clean pull request. Diff size does not change the ROLE-11 review requirement.
  The gate on the exact merged tree and a
  sign-off where the paths need one are still required. The controller and the
  operator may put a small pull request in a batch that is going out anyway, and
  say so on the pull request. HPH, 2026-12-11 (q-a05e2c7e, hgl-ai#1721): "accept
  a: Both."
- **Review sets (every routed repository; hgl-ai#1769).** The coordinator holds
  each repository's round 1 Readys (no review of the pull request yet) in one set,
  from the set's first Ready for
  `[github.review_pools.<repo>] review_window_minutes` (default 10; 0 sends each
  Ready at once) or until it holds `review_set_max` (default 5, at most 16). It
  then sends the set to one reviewer eligible under ROLE-11 for
  every member, one `review` note for each member; when no one reviewer
  is allowed for all, the set splits by author family, and a part with none goes to
  the controller as a single Ready would. A full reviewer hands the set to the
  controller, as today. A member whose head moves leaves the set; its new Ready
  joins as a new member. A small Ready, and a round 2 Ready (to the reviewer who
  gave the findings), go at once and alone. The set and its window are hub state
  in the routing checkpoint, so each member is asked once across a restart and two
  coordinators. Each note carries the set in its stamp, and the bridge runs the
  set's notes as one turn: a review tree for each member, merged onto main, the
  turn in the first one's. The reviewer posts one review and sends one receipt
  (today's PROTO-19 form) for each member; a finding that needs two members is
  charged to the one whose diff holds it. Owner, 2026-12-11, relayed on
  hgl-ai#1751 (note 66310): several pull requests that need review in one
  repository go to one reviewer in one request, with one receipt for each.
- **Batch landing (every repository).** Owner trial, 2026-12-11 (hgl-ai#1794,
  comment 58008, D) "Do not batch PRs that are already clean". With
  `[github.gate.<repo>] batch_landing = false` (default), ask singly. Ready stack
  order governs stacked PRs. If an earlier item is waiting and an independent clean
  item can proceed, record the reason for moving it ahead and restack affected
  successors. Check reviews and gates on the resulting trees. Clean receipt order
  applies to independent PRs outside a stack. The controller or operator can make an exception with
  `gh batch open REPO PR@HEAD ... --with-clean REASON`, which records the clean
  heads and reason in `decisions.log`. Unreviewed tier 2 batches are unchanged.
  With `batch_landing = true` the earlier owner rule of 2026-12-11 applies
  ("This was something I had been asking for and it is doing it!"). When two
  or more pull requests in one repository are ready, merge them into one
  batch pull request from current `main` and send one Land ask. For either
  kind of landing batch, the following rules apply.
  - A member enters at its reviewed head. A head that moved only by merging `main`
    keeps its review only as ROLE-10 and ROLE-11 allow: main's changes since the
    reviewed merge base touch no file the member changes, or the merge meets
    ROLE-11's same-patch or generated-file carry conditions. Any other moved head
    gets a merge-only review at its new head first.
  - A reviewer from another family than the members' authors reviews the batch
    head before the Land ask: how the members interact, even where Git merged them
    without a conflict, and every hand resolution, which it replays and records in
    its receipt.
  - One full gate runs on the batch head against current `main`, on every platform
    the repository requires, and must have built the exact merge tree.
  - `hgl-ai land check REPO PR [HEAD]` reads the Land prerequisites of one pull
    request and names the others in its repository that are ready too (hgl-ai#1761).
  - The Land ask lists every member, its reviewed head, and the issues each closes.
    After landing, the operator closes every member pull request and the issues
    they close; issues a member is only part of stay open.
  - A member with findings leaves the batch. The rest keep their verdicts only when
    every remaining member has a clean verdict, the removed member shares no changed
    file with any remaining member, none of them touches a global path, and the
    rebuilt batch passes its gate. Otherwise the reviewer re-reviews the rebuilt
    batch head, focusing on the overlap.
- **Stack on Ready (owner 2026-12-12; reaffirmed 2026-12-15, #2268).**
  "The other thing we were doing is stacking prs as they were marked as ready
  to ensure that the merge conflicts could be handled as soon as possible."
  On Ready, add the PR to the repository's linear delivery stack on current main
  and its predecessor. Record exact heads and maintain `train.order.<repo>` with
  `hgl-ai gh train order` on entry, withdrawal and reorder. Verify the coordinator
  consumed that revision before relying on its projection. Surface conflicts then
  and route focused resolution to the author. Refresh affected successors when a
  predecessor changes or lands. Each unlanded element retains its work slot.
  Record the reviewed head, main, approved predecessor and resulting tree.
  Refresh affected reviews on a changed projection unless ROLE-11 carry is proven.
  Gate each element at its final restacked tree; avoid independent full gates for
  colliding branches that still need restacking. Apply ROLE-11 to carry eligibility
  and exact-head review after restacking, including hand resolutions; otherwise
  obtain the required fresh reviews. Exact-tree gates remain required.
  If integration reveals a fundamental issue requiring rework, remove that item
  from the landing stack and return it to its author (owner 2026-12-15, #2268).
  Record the withdrawal, reason, exact head and dependent successors so later
  sweeps cannot reuse the old Ready. Withdraw any asks that include its work,
  including dependent or batch asks. Keep withdrawn items and blocked dependents
  out of landing and batch candidates. Retain the item's work slot. Restack
  successors without it, keep dependents blocked and invalidate affected evidence.
  On a new canonical Ready at the corrected head, verify the restack and resolve
  direct and transitive dependencies. Clear only resolved withdrawal holds for
  projection, preserving other holds. Land and batch selection require exact-head
  ROLE-11 reviews and exact-tree BUILD-15 protection. Independent items may
  proceed on their corrected stack trees.
- **Endorsed behaviour is recorded (owner 2026-12-11).** When the owner approves of
  something a role did, as well as when he corrects one, the seat that hears it
  records it for every role: a rule in this file (or the role's runbook) with the
  owner's words and date, through a pull request, and a line in the wrapper's
  `context/agent-working-rules.md` when it applies across projects. A private
  memory note or an inbox `AGENTS.md` line alone is not a record. Owner: "We need
  these good outcomes / behaviours tracked and captured for shared use."
- **The rule-books stay current (owner 2026-12-11).** This file, the role runbooks and
  the wrapper's working rules describe the best of what the fleet does now, and
  nothing it no longer does. A change to how a role works updates them in the same
  pull request. An owner rule written first into a seat's inbox `AGENTS.md` is folded
  in here within a day and then removed from the inbox. The documentation lead
  sweeps them weekly against current practice and removes what is obsolete. The
  fleet works on the forge; GitHub is only the public mirror and the release
  target, and the documents and code say so (hgl-ai#1725). Owner: "This should be
  kept up to date with the best of what we do constantly, we no longer work with
  github directly that is the past and the docs and code should reflect that."
- **Reports are readable without links (owner 2026-12-11).** Every status post, note
  to the owner or operator, landing report and release note says in plain words what
  each item is, what was done, and what it improves, affects or corrects. Issue,
  pull request and release numbers go with that text, never in its place. Each
  reference is a full forge URL (or `repo#N` that the renderer turns into one); a
  bare `#N` is never written, because viewers resolve it against the wrapper's
  GitHub repository. Owner: "as a human I need to know what is done, what the
  improvement/impact/correction is, I am not wanting to link to each id to find
  the information."
- **ROLE-12 — Pins follow merges.** A merge in `hgl_spec`, `hgl_core` or
  `hgl-compiler` is followed by the wrapper pin update and a new `main` state.
- **ROLE-13 — No scope creep.** A defect found on the way that the change does
  not need is filed or linked, not fixed in the same pull request. A small review
  finding goes into the open bundle of its area while that has no author (ROLE-28).
- **Review rounds (every repository).** The first review of a pull request by a
  reviewer is exhaustive: it reports every finding at once, each with file, line and
  P1, P2 or P3, and a finding it could have made then and makes later is a review
  fault. A later round by the same reviewer checks each finding of its earlier
  receipt against the diff since the head it reviewed, and that diff for
  regressions; it does not review the rest again. A new finding outside that diff
  is reported if it is P1; a P2 or P3 is filed as a follow-up issue (ROLE-13),
  named in the receipt, and does not hold the pull request. After round 2 a P2
  outside the fix's diff is a follow-up issue by rule. A fix that goes beyond the
  findings is said so in the receipt and what it added is reviewed in full. A
  reviewer new to the pull request is in round 1 whenever asked. The receipt
  binds the new exact head (ROLE-9). ROLE-10, ROLE-11 and ROLE-20 stay in force.
  Code carries it: every `review` request (the pool's or `hgl-ai note send --kind
  review`) is stamped at send with the round (1, or one more than the heads this
  reviewer has reviewed there; a merge-only review is not a round), the full earlier
  head (its latest receipt, round 2 on) and the findings receipts at that head with
  a link to the posted reviews. The sender neither writes nor changes them. The
  review tree records the stamp in `task.json`, fetches the earlier head, and the
  reviewer's prompt states the round's rule (same for every repository). Every
  review request states this convergence rule.
  Owner rulings: HPH 2026-11-28 "4. Yes to both" (hgl-ai#118, focused re-review); HPH
  2026-11-29 "Agree to the review changes" (exhaustive first round, findings outside
  the delta are filed); HPH 2026-12-11, trial C of hgl-ai#1794 "Reviews converge: the
  first round lists every finding; later rounds cover the fix diff only; the final
  reviewer (Astra on compiler) reads from round 1, alongside the first, not after
  it; after round 2 a P2 outside the fix diff becomes a follow-up issue".
  ROLE-11 supersedes the blanket compiler final (owner, 2026-12-16).
- **No sleeps or generic time-outs in tests (owner 2026-12-12, hgl-ai#1941; testing
  strategy direction 2026-12-13, hgl-ai#1942).** Tests wait on events (notifies,
  channels, watched files, hub messages) or run on virtual time (paused Tokio clock or
  an injected clock, hgl-ai#305); a fixed time-out is allowed only as a hang guard
  around an event wait, never as the tested condition. The `test-sleeps` recipe step
  ratchets the baseline down. A new sleep, polling loop or deadline assertion in a test
  is a P2 review finding. Flaky timing tests are converted to wait on events or virtual
  time, never given longer time-outs. For hgl-ai, the owner's 2026-12-13 direction
  supersedes the path-gated integration part of hgl-ai#305: real-time and real-process
  tests run outside the merge gate, nightly, for releases and on request. The owner
  settled the schedule and failure handling on 2026-12-13 (hgl-ai#1942,
  `docs/testing-plan.md`, decisions 1 and 2).
- **Reviewer families (owner 2026-12-11, updated 2026-12-14, hgl-ai#2167; operator notes 85882,
  85883, hgl-ai#1794).** Code reviews are by the gemini and gpt families only; Claude
  may review architecture and documents. Review rounds come before audits.
  - Code written by Gemini Neon or Hydrogen seats (including the C++ runtime, the
    compiler repository, Core and the plugin): reviewed by GPT.
  - GPT-written code goes to AGY Neon first, with Sol as fallback.
    Verify the retained original against authenticated intake or the configured
    reviewer key. On shared intake verify the bridge and the assigning
    controller or coordinator against the public hub registry and configured
    bridge membership (PROTO-19). Match the signed checkout and request
    stream generation and sequence to the typed assignment for that reviewer, repository, PR
    member, full head and delta predecessor if present.
    Check the current main or a landed delta base and the recorded Reviewer
    role, family, model and effort at dispatch. Use the original sequence
    for findings and clean verdicts.
    Under the interim rule in #2335, an assigned reviewer's signed PROTO-19
    statement may predate checkout, role or effort stamps. A conflicting stamp fails.
    The controller-to-operator handoff can confirm completion against the
    original typed assignment and signed verdict for that member, head and
    main. Check the projected tree, the assigner's signature and the
    confirming controller's signature. The original
    verdict sequence still orders findings. A Land ask grants no review credit.
  - Claude or Kimi code needs an independent family, including on compiler.
- **Wide review (hgl-ai#2167).** The coordinator counts Sol-only landings in
  `review.sol-only.<repo>`. The Land ask or merge dispatch records the selected
  Sol approval in `review.approved.<repo>.<pr>`. The merged head and first
  parent must match. Each five trigger one Astra review of
  `<first-merge>^1..<last-merge>`. Only the five listed first-parent changes
  are in scope. `review.wide.<repo>.<last-merge>` records them, the reviewer
  and the note sequence. Report findings to the controller and open follow-up
  issues immediately for P1s at top priority. Fix forward unless fundamentally wrong.
- **Review record.** Each landing records the highest PR tier label (or `null`),
  `batch` (or `null`), `rounds` (mirrored sendbacks), `reviewer_turns` (retained
  receipts), `bot_rounds` (visible completed reviews), `ready_to_landed` (seconds
  from the first mirrored Ready, or `null`), and `dropped` (left a batch).
  Label a defect issue or fix PR `escaped` and reference the landed PR in its
  title or body. Issues and fixes authored by the owner or a configured note
  author count, including reverts. The controller's `status post` includes each
  complete group of 25 recorded landings, by tier, and counts late escapes across
  retained landings. Batch drop rate uses landings that joined or left a batch.
- **Review tier adjustments (#195, O6).** A tier 1 escape moves its path to
  tier 2. A security, landing, state or credentials escape from tier 1 or 2 adds
  its path to `tier3_paths` immediately. Above one batch drop in three, reduce
  batch size by one. Below one in ten for two reports, it may rise to five. If
  tier 2 escapes per PR exceed tier 3's for two reports, pause batching and ask
  the owner. Only the owner can approve a lower tier for a path.

### Pre-check report

The architect owns the rule list and the harvest. The controller keeps the
review ledger. When the coordinator watches `hgl-ai`, it assigns the harvest to
`architect` on each fresh `precheck-harvest` tick. Configure the daily cadence
in the scheduler and use `hgl-ai schedule trigger precheck-harvest` for an
extra harvest.

Harvest sendbacks, posted review receipts, bot inline findings and ledger
escapes. Count occurrences and distinct PRs per failure. A new trial rule
needs two PRs or one P1. Propose a mechanical form first whenever the diff,
path, file shape, a parser or metadata can match the finding. Use judgement
only when the finding requires reading. Install mechanical rules once their
checks exist. Keep rule text on the hub and post counts on #203, including the
number and share of findings that were mechanised.
Owner ruling on hgl-ai#209.

`hgl-ai precheck report` reads the hub ledger for landed PRs. The date filter
uses the UTC landing date. Upkeep uses all recorded evidence. A reported
fix counts when the next checked Ready names its full head and the rule
clears. Receipt decisions are tied to the screened head and main.

The first 30 landed PRs with shadow runs form the trial cohort. Bot catches
match inline file and line on the checked head. Reviewer catches match tagged
rule IDs. An unconfirmed prediction has no matching bot or reviewer finding.
Tokens sum the runs' reported input and output fields. The architect can set
`enforced_by` on a rule to record the replacement lint, test or gate.

## 3. Model assignment

Families: `claude` (Claude Code, or Claude models through Antigravity),
`gpt` (Codex), `gemini` (Antigravity). Tiers name capability, not vendor.

| Tier | claude | gpt | gemini |
| --- | --- | --- | --- |
| frontier | `claude-opus-5-5` | `gpt-6.2-astra` | `gemini-4-neon` |
| balanced | `claude-sonnet-5-5` | `gpt-6.2-sol` | `gemini-4-hydrogen` |
| fast | `claude-haiku-5-5` | `gpt-6-luna` | `gemini-3.8-flash` |

`claude-fable-5-2` (Fable) develops the specification (HPH, 2026-11-27: "specs largely
developed by claude Fable and written by Fable or Opus or Astra"); it was not part of the
calibration. `gemini-4-carbon` (close to Fable) is used for control, architecture and
design review. Concrete slugs live in configuration (`[models]`), so a new release
changes one file.

Assignment agreed with the owner, 2026-11-27 (HPH: "lets use that for now"), from
`docs/calibration.md`:

| Work | First choice | Second | Not alone |
| --- | --- | --- | --- |
| Architect: features, refactoring, design cleanup | Fable | Astra 6.2 high or Carbon high | — |
| Controller | Carbon high | Astra 6.2 high | — |
| Triage | Astra 6.2 high | Carbon high | — |
| Specification design (refinements; new-feature designs only after the live owner discussion is recorded on the issue, ROLE-4) | Fable | Opus high | — |
| Specification text | Fable, Opus high or Astra 6.2 high | — | — |
| Simple tasks: document restructuring, renames, label sweeps, moving code without changing what it does | Terra high or Hydrogen high | Sonnet high | — |
| Implementation, runtime and semantics (hgraph, the C++ runtime) | Sol 6.2 xhigh, Astra 6.2 xhigh | Neon xhigh | Opus, Terra, Hydrogen high |
| Implementation, checker edge cases | Neon xhigh | Astra 6.2 xhigh | Terra |
| Implementation, cross-cutting refactors (analyser, IR) | Opus high | Astra 6.2 xhigh | Terra |
| Implementation, tooling (hgl-ai, scripts, CI) | Opus high | Sol 6.2 xhigh | — |
| Review (gate) | Neon xhigh or Carbon high | Astra 6.2 xhigh (fast) | Opus (lenient verdicts) |
| Review (specification and Core) | Astra 6.2 high | Carbon high | — |
| Review (design, code, logic) | Carbon high | Neon xhigh | — |
| Build agent, mechanical | Sol 6.2 high | Hydrogen high | — |
| Coordinator, bridge, builder, merge queue | no model | — | — |

Triage classes each task when it labels it ready, and the `assign` note carries the class
(HPH, 2026-11-27: simple refactoring goes to a light model, and triage allocates the level):

- **simple**: changes no behaviour and no rule; any outcome is checked by a diff read or the
  existing tests (a document reorganised, a rename, a label sweep, code moved unchanged).
  The simple-tasks row.
- **standard**: a bounded change of behaviour in one area. The row for its kind of work.
- **complex**: crosses areas or changes a design (an analyser or IR refactor, a P-F child).
  The row for its kind, at its first choice and xhigh where the row allows.

A task whose work turns out to change behaviour is reclassed by its seat with a `blocked`
note; triage reassigns it. ROLE-15 moves a class up after two sendbacks.

The class picks the seat, not the model (controller, 2026-11-27, hgl-ai#25): triage
assigns a task (`hgl-ai note send --kind assign --class C`) to a seat whose binding is the
row for its class. A seat runs its own binding, and its fallbacks, whatever the class; the
bridge records the class with the task and names it in the prompt (PROTO-21). A task moves
to a seat for a higher class in one step, `hgl-ai gh sendback REPO PR HEAD --class C --to
SEAT` (ROLE-15); no `assign` follows.

Triage and the controller use `hgl-ai gh labels show REPO` for the repository’s work
labels and `hgl-ai gh pick-worker REPO ISSUE` before an
implementation assignment. Configure `[github.implementor_pool]` with an allowlist,
exclusions and optional `prefer_balanced`. Excluded seats are neither recommended nor
idle-alerted by the coordinator. A free seat has one live implementor
heartbeat, no running turn and fewer than `max_active` active tasks (default 1).
Each assignment counts once through landing. Ready, clean review, sign-off,
build and landing waits retain repository capacity (ROLE-26). Configure
`free_when = "closed"` for task retention; legacy `ready` and `clean` seat
settings do not authorize early feature admission. Replace any legacy
`count_in_review` key when setting `free_when`. That alias maps `true` to
`closed` and `false` to `ready`. An unreadable PR counts.
The implementation and legacy-configuration audit are tracked in #2268. `--second-task REASON` records a seat
exception in `decisions.log`. `--json` lists every pool seat in order, with `excluded_by` naming its
first exclusion rule or `null` if eligible, and the live record's `family` and
`model` when it has one (for the controller's `[[fleet.prefer]]` rows). With tier preference enabled, routine
issues prefer a balanced model and `complexity:complex` or `risk:sensitive` issues prefer
frontier. With capability rows configured, a complete, unambiguous complexity/risk label
pair also restricts selection to seats with a matching capability; missing or conflicting pairs retain the legacy
`complex`, `tier-3` and `risk-high` preference without capability filtering. Pool order
decides ties and provides the fallback. Model
tiers are matched to `[models]` by family and active model slug, or to the pool's
explicit `balanced_models` and `frontier_models` slug lists. The command reads live seats and registered trees, refuses an issue with a live
implementor tree or active implementor turn (naming the holding seat; `hgl-ai note send
--kind assign` applies the same check), and reserves nothing: recheck availability before
sending the assignment. An empty pool chooses none.

For C1c, `hgl-ai --config CONTROLLER fleet capability migrate-pools --lander-config LANDER`
previews the controller and lander grids as JSON. The operator can add
`--apply --reason REASON` with a controller or console hub credential to publish
one staged revision. The owner can inspect it under **Telemetry → Capabilities**.
`fleet capability staged-pools` reads the revision for a subsequent
`migrate-pools --apply --if-revision N --reason REASON`.

Each source has one staged cell per configured seat and role. The same revision
preserves pool order, exclusions, reviewer tier overrides, manual routing and
preference order, including model-only preferences and their time zone. The lander's
copy keeps its own rules. Existing routing reads `cap.*` and the deployed policy
during C1c. The staged grid is stored at `migration.pools` until the C1d cutover.

The deterministic fixtures compare the legacy and staged worker and reviewer
choices using the existing pickers. They exercise both sources, worker ordering
and model ties, busy and ineligible seats, review load and ties, all three
review tiers, manual routing, and absent and explicitly empty tier lists. The
preference fixture compares the rendered controller policy for every example
preference and an ordered seat list with an overnight window. The recorded-week
replay lacks decision-time inputs. The owner's ruling on the replacement check
is pending in hgl-ai#1070. C1d pool removal also requires the owner's grid confirmation.

Follow ROLE-11 for both automatic and manual review.
The controller routes specification and Core reviews by hand, following the
owner's 2026-12-01 preference in hgl-ai#641 within ROLE-11's eligibility rules.

- **ROLE-14 — Spread by subscription.** Implementation and review spread across the
  gemini and gpt subscriptions as ROLE-22 and Reviewer families set. When a
  subscription runs out, its rows move to their second choice.
- **ROLE-22 — Implementation and review rotation (owner 2026-12-13, operator notes
  85882, 85883, hgl-ai#1794).**
  - The HH-GGL Claude Opus and Sonnet implementors take no new task; in-flight tasks
    finish on their holding seats, with sendbacks and review fixes. The earlier
    claude-H-HN exit (2026-12-11 ~23:30 GST) also remains in force: no new
    implementation task goes to w29, w30, w31, w33, w34, w46, w67, w68, w69, w70 or
    w71, by routing or by hand. Kimi implementors remain out of new task dispatch.
  - Gemini Neon and Hydrogen seats implement general work, including the C++ runtime,
    the compiler repository, Core and the plugin, reviewed by GPT.
  - `gpt-6.3-astra` seats are dispatched complex work (carrying `model:gpt-6.3-astra`).
    Follow ROLE-11 for review.
  - Active scope restrictions stay in force alongside this rotation: the C++ runtime
    open-PR cap stays at 2 (ROLE-26) with no `gpt-6.3-astra` work on the C++ runtime,
    and compiler repository dispatch stays held outside the #1441 body-tree chain.
  - The Implementation rows above name the preferred model for each kind of work only
    within these active assignments and restrictions.
- **ROLE-23 — Claude quota.** Claude seats run to 100% of each account's included
  weekly quota, then stop; never on paid credits. When one account stops, its busy
  seats move to the other account, keeping their tree and context.
- **ROLE-24 — No idle seat with work waiting.** An idle seat while suitable work waits
  gets an assignment only when ROLE-26 admission and downstream capacity permit.
- **ROLE-25 — Out of scope (owner 2026-12-11).**
  - `hgraph_std` is an experiment: no tasks, reviews, Land asks or new issues for it.
  - `hgraph_spec` is a reference, not an authority; the HGL specification repository is
    the source of runtime behaviour. No `hgraph_spec` work, pull requests or questions.
  - No new work on the web, kafka, analytics and persistence extensions or on the
    fabric until HGL real-time plugins are designed; extension issues stay parked. Removing the Fabric extension continues, because it saves effort. A flaky
    extension test gets only the cheapest fix that makes the gates deterministic, e.g.
    a path-gated integration tier.
- **ROLE-26 — Hold work slots until landing (owner 2026-12-15, #2268).**
  "The controller should manage the work to balance the implementation load to
  the landing load." "Until we have landed a feature the work slot is held."
  This supersedes the Dec 11 designer-slowness option A in #1794. Keep configured
  caps; count each assigned feature once through implementation, Ready, review,
  clean receipt, build/gate waits, sign-off, holds and landing waits. A review-clean
  PR does not free a slot. Count tasks without PRs and drafts; deduplicate the task
  and its PR. Explicit withdrawal/closure must reconcile the reservation.
  The controller admits new implementation against actual landings and available
  review, build and landing capacity. An idle seat alone is not available capacity.
  Missing or stale capacity stops new work. While over cap, finish the current set.
  Preserve the separate in-cap priority order: evidenced P1 faults seen in the last
  seven days (reserve 1-2 hgl-ai slots), then delivery speed-ups, then other work;
  see the controller runbook. Priority does not expand the cap.
  The only exceptions are narrowly scoped fixes to faults currently affecting
  landing generally or blocking landing of the specific item already in progress. Record the concrete
  blocker, fix and reason with `--over-cap REASON` in `decisions.log`. Priority,
  generic repair labels and unrelated features do not confer exemptions. Follow-ups
  and same-task retries retain their slot. Report held work and justified exceptions.
  Code, configuration and deployment enforcement are tracked in #2268; policy text
  alone does not establish that the live dispatcher enforces this rule.
- **ROLE-28 — Bundles (owner 2026-12-23, hgl-ai#4060).** "The triage agent should
  regularly review the issues and try and collect related issue into a bigger change
  request so we don't waste time on lots of small tasks". The figures here are starting
  values to tune.
  1. **When.** Triage reviews every repository's open issues once each morning, and in
     between when a repository has 10 new open issues.
  2. **What.** A bundle is one issue for one author and one pull request (or one stack,
     gated once). The same cause belongs together first, then the same function or file,
     then the same rules. The same label alone is not enough.
  3. **Size.** What one author does well in one task: start with 4 to 8 issues, fewer
     where one is complex. After a week triage reports which size landed fastest.
  4. **Check first.** Before an issue goes in, check on `main` that it still happens.
     Close what no longer does, and link duplicates.
  5. **Content.** For each member the bundle gives its number, the failing example in one
     line and the wanted result. Its pull request closes every member it corrects
     (`Closes #a. Closes #b.`). A member that proves harder is left out and stays open,
     without the `bundled` label; it does not hold the rest.
  6. **Labels.** A member gets the label `bundled` and is not assigned alone. The bundle
     takes the highest priority and risk of its members.
  7. **Kept apart.** P1s and wrong results a user meets today do not go into a bundle of
     small faults. A group of them with the same cause does make one bundle, at P1 or P2
     (operator note 172601). Not bundled at all: design questions and work of a stage
     that is running. Anything waiting for the owner is neither bundled nor given out
     alone: it waits (ROLE-29). In hgl-ai and the HGL standard library a bundle stays
     inside one unit.
  8. **Review findings.** A new small finding goes into the open bundle of its area while
     that has no author yet, not into an issue of its own.
  9. **Order.** First the bundle whose cause removes the most members. The controller
     gives out bundles before single P2 and P3 issues, and single small ones only for
     P1s, wrong results a user meets today, design questions and work of a running stage.
     A compiler place is one bundle.
- **ROLE-15 — Escalate once.** A task whose work is sent back twice for the same
  finding moves up a class (simple to standard, standard to complex). The controller
  judges "the same finding" and sends that second sendback with the next class and a
  seat for it: `hgl-ai gh sendback REPO PR HEAD --class C --to SEAT`. Only SEAT gets the
  note; its bridge makes its tree on the pull request's branch at class C (the note's
  class wins over the older record) and wakes no other seat. No `assign` follows. Later
  verdicts without `--to` reach only SEAT, the task's current seat.
- **ROLE-16 — Record the model.** `ready` notes and receipts name the family
  and model that did the work, so ROLE-11 can be checked.

## 4. Resources

- **ROLE-17 — Memory and time caps.** Every build, test, probe and generated
  program runs under `hgl-ai cap SIZE -- CMD` with a time limit: 32 GiB for one
  compiler run or program, 64 GiB for a C++ build or a whole-workspace build or test
  run (a C++ build at 16 parallel jobs needs 1–4 GiB a job), and 96 GiB for an agent
  turn's whole tree (HPH, 2026-11-27).
  Reaching a cap is a finding, never a reason to raise it. Inside a turn a cap's
  scope joins the turn's slice, so the seat's limit holds over every cap the
  agent runs. Without systemd the cap also sets a per-process address-space limit;
  sanitizer runs (ASan, TSan) use `hgl-ai cap --no-address-limit`, which keeps the
  resident-memory watchdog. A tree in `/dev/shm` counts as memory; whoever makes
  one removes it when the run ends (the cap does not).
  On Linux a cap starts only when the host can hold it (hgl-ai#3051): the sizes of all
  running caps, of every user, and its own, each counted at `count_percent` (40) of its
  size since few come near their limit, are at most `[cap] total_gib` (400), and
  `MemAvailable` is at least `reserve_gib` (20) plus `start_percent` (25) of its size.
  Else it waits and says for what and how long; `--time` starts with the command. The
  oldest waiting cap goes first: it keeps later ones from starting for `block_for` (300
  s, `0` is off) after it asked. A cap whose process is gone frees its share at once. A
  cap inside an admitted one, of any size, does not wait: the outer cap's slice holds
  them all to its size, so ask for the sum outside. Where no slice can be made, a cap
  inside needs a share of its own at once or is refused (125). Nor does a cap in a build
  step the builder's pool admitted. If the host cannot be read, or could never hold the
  cap, nothing runs and the status is 125. A waiting cap reads `[cap]` again at each
  check, shows the values it uses and keeps the last good ones.
  `packaging/memcap` is `hgl-ai cap` under its old name.
  `[limits] turn_cpus` limits the CPU time of a turn's slice, builds included, to that
  many cores. The bridge is outside every turn's slice, so its own work is not slowed.
  A host's own `app-.slice.d` drop-in with a `CPUQuota` can override it; remove that one.
- **ROLE-18 — Disk.** Free space is in decimal GB (10^9 bytes) everywhere. The
  desk stops below 170 GB free. Each bridge makes no new tree (`assign`, `review`,
  a moved task's tree), in `drain` mode too, when `work_root` has less than its configured
  `min_free_gb`, and says so to the controller. Below twice `min_free_gb` the controller
  and the owner are alerted (docs/protocol.md PROTO-26).
- **ROLE-19 — Hold and drain.** While `HGL_STATE/hold` exists, defer every
  forge call that can wait. In `drain` mode, finish in-flight work only and
  go idle.
- **ROLE-27 — Build economy (owner 2026-12-11).** Spread non-gating builds to macOS
  where the recipe has macOS steps. Never build unchanged `main` as a baseline. One
  build per head: wait for it, don't resubmit; iterate with `--steps`.

## 5. Hosts

| Host class | Seats | Needs |
| --- | --- | --- |
| Hub | NATS server, controller, coordinator | Always reachable; small |
| Linux build hosts | implementors, reviewers, desk | Many cores, 128–256 GiB, 200 GB+ free NVMe |
| Platform hosts (macOS, Windows) | release and platform gates | Native toolchains |

Hosts share only the forge and the hub. Moving a seat is stopping its bridge on
one host and starting it on another; queued notes follow, because the inbox
lives on the hub.
