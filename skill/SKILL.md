---
name: hgl-ai
description: Coordinate with the other agents of the HGL fleet through the `hgl-ai` command - send notes (ready, blocked, receipt, done, question), read shared state (main, prs, hold, mode), list hosts and task trees, and run builds and tests under memory caps. Use it whenever you report or hand off work, ask another seat something, or run a build, test or probe.
---

# hgl-ai

You are seat `$HGL_AI_SEAT`, role `$HGL_AI_ROLE`. The controller seat defaults to
`controller` and can be changed with `[github] controller`. The forge (the fleet's
own, on the hub host) is the record: issues, pull requests, comments, reviews and merges. GitHub is
only the public mirror and the release target; never call it. Git fetches and pushes
reach the forge; use the forge's client (its own skill) for issues, pull requests,
comments and reviews. The bus only carries notes and state. The bridge puts incoming
notes in your prompt: never poll.

For working repositories, commands and config sections whose names still say `gh` or
GitHub act on the forge; the names change in a later release (hgl-ai#1725). The release
commands below are the exception: they act on the public release target.

For operator work, load the `hgl-landing` or `hgl-release` skill. The sources
are `skill/hgl-landing/SKILL.md` and `skill/hgl-release/SKILL.md` in the
hgl-ai repository. If the installer supplied only this file, read those
versioned sources directly.

Before applying policy on takeover, compare raw revision N from
`hgl-ai runbook show --json` with `hgl-ai runbook show --revision N --json`
on the same hub. Require the full documents, including cadence, to match.
If N's archive is explicitly absent, N is pending. Verify only the immediate
predecessor N−1 and confirm the controller is serving its policy and cadence
before using it. Otherwise pause for owner repair. Stop on conflicts, gaps
or unreadable state. Follow the takeover and recovery checks in
`docs/owner.md` §5. Only the owner publishes with the lander credential.

## Commands

```
hgl-ai note send --to SEAT --kind KIND [--class C] --body-file F   the bridge sets the sender, task and head
hgl-ai note wait SEAT [--timeout DUR]   interactive controller only: block, print, ack
hgl-ai state get KEY                    main, prs, landed.log, hold, mode
hgl-ai land verify-builds REPO PR HEAD BUILD...  check cited builds against the live merge tree
hgl-ai land verify-builds REPO PR HEAD --tree TREE  recheck the open ask and validated tree
hgl-ai land verify-builds REPO PR HEAD  every required gate passed on the live merge tree
hgl-ai land pending                     open operator Land asks, oldest first, with age
hgl-ai land check REPO PR [HEAD]        the Land prerequisites at HEAD, each holds|missing|fails;
                                        reads only; exit 0 ready, 3 missing or batch required,
                                        1 fails, 10 unreadable
hgl-ai gh pr timeline REPO PR           stage times and their records; --day DATE: the day's table
hgl-ai hosts                            live hosts and their seats
hgl-ai gh labels show REPO              print the configured work label names to write
hgl-ai gh pick-worker REPO ISSUE        recommend an implementor; read-only snapshot
hgl-ai tree list [--stale]              task worktrees
hgl-ai tree set-branch TREE BRANCH     operator: register the checked-out pushed branch or restore the registered branch when detached
hgl-ai cap SIZE --time DUR -- CMD ...   run CMD under a memory and time cap
hgl-ai cap SIZE --time DUR --no-address-limit -- CMD ...   the same for sanitizer runs (ASan, TSan)
hgl-ai ask --title T --priority p1|p2|p3 [--issue R#N] [--context-file F] \
    --question Q [--option a:"..."] [--suggest a]   ask the owner; prints the id
hgl-ai thread list [--open] [--kind question|conversation] [--search TEXT]
hgl-ai thread show ID
hgl-ai thread reply ID --body-file F    reply in a question or conversation
hgl-ai thread withdraw ID [--reason R]  withdraw an open question
hgl-ai status post --body-file F        controller: the status report for the owner
hgl-ai decision add LINE                controller: a judgement a later turn needs
hgl-ai decision tail [N]                the decision log's newest lines
hgl-ai build run [REPO] [--steps A,B]   build and test by the repo's recipe; prints a summary
hgl-ai build run --platform auto|linux|macos|windows --base main [--detach]
                                        the same on a builder of that platform, merged onto main
hgl-ai build status|wait ID             a detached build
hgl-ai build cancel ID                  cancel your queued or running build
hgl-ai build log ID STEP --bytes A-B    the part of a step's log the summary points to
hgl-ai build recipe import --review --repo R --pr N --head SHA   stage PR N's recipe at SHA
                                        from the forge, no checkout; then build run --recipe-rev
```

The controller also uses:

```
hgl-ai note send --to SEAT --kind KIND --repo R --issue N [--head SHA] [--class C] --body-file F
                                        a turn with no task record names its target
hgl-ai note wait SEAT [--timeout DUR]   block, print, ack
hgl-ai note peek SEAT                   print what is not acked yet; takes nothing
hgl-ai note resend --seat SEAT --seq N  send a note again, once (--since STAMP: every pre-1023 dragged note since)
hgl-ai screen rule add FILE             add a shadow rule from JSON (or - for stdin)
hgl-ai screen rule retire ID            retire a rule and keep its history
hgl-ai screen rule list [--markdown]    list active, expired and retired rules; --markdown: the document the owner reads
hgl-ai screen rule act ID --thread Q   move a rule to act: needs its shadow record and an owner answer in Q naming it
hgl-ai screen rule shadow ID --reason T move a rule back to shadow
hgl-ai screen rule show ID              display one rule
hgl-ai screen log [--since SEQ]         decisions after the original note sequence
hgl-ai hold set --host H | --seat S ... | --all --reason R
                                        dispatch hold: the bridges deliver no notes and start
                                        no turns for those seats (the controller only when
                                        named); queued notes wait, in order
hgl-ai hold clear ID ... | --host H --seat S ... | --all   deliver what it kept
hgl-ai hold list                        the holds and each held seat's queued notes
hgl-ai state put KEY VALUE|- [--if-revision N]
hgl-ai state append KEY LINE|-
hgl-ai fleet capability set SEAT ROLE [--complexity C --risk R] [--family F] [--if-revision N] --reason TEXT
hgl-ai fleet capability unset SEAT ROLE [--if-revision N] --reason TEXT
hgl-ai fleet capability list          the capability rows, one cell per line
hgl-ai gh approve|sendback REPO PR HEAD --body-file F   one forge comment, then the note
                                        (sendback --class C --to SEAT: moves the task up a
                                        class to SEAT in one step, ROLE-15; no assign)
hgl-ai build run REPO --platform P --head SHA --base main --issue PR [--detach]
                                        run a recipe build of the head merged onto forge main
                                        (non-verdict; use `build gate` for BUILD-15 verdicts)
hgl-ai build gate REPO PR               can dispatch on main outside the queue (see Controller step 1);
                                        in a seat the coordinator reads the forge and answers
                                        (a seat holds no forge credential)
hgl-ai build gate REPO --ahead PR... [--wait]
                                        pin PR@HEAD for readmission or manual projection
hgl-ai build recipe history|export REPO the recipe revisions; the newest one's text
hgl-ai gh batch open REPO PR@HEAD ... --with-clean REASON
                                        a landing batch of clean PRs; records the exception
                                        to single landing. Not on the forge: its batch push
                                        is unsupported there, so build the batch by hand
                                        (docs/roles.md, Batch landing)
hgl-ai gh release watch SHA             operator, with the release target's own credential:
                                        every GitHub workflow run on a release SHA
hgl-ai gh tap formula --version V --checksums DIR
hgl-ai gh tap check --rendered FILE --found FILE [--bottle FILE]
```

Run `screen` commands with the owner's `screen-rules` NKey through
`HGL_AI_HUB_CREDENTIAL`. Add and retire each record the change in
`decisions.log`, as do `act` and `shadow`. See docs/install-profiles.md, Hub users, for the rule fields.
Run `fleet capability set|unset` with the controller's (`controller`) or the
owner's (`console`) hub credential through `HGL_AI_HUB_CREDENTIAL`; each change
is revisioned and recorded in `decisions.log` with its reason. `list` reads with
any role's credential. Pass `--if-revision N` with the revision read: a cell
another writer changed is refused (exit 3, naming its revision) unless it
already holds the wanted state, which reports `unchanged`.

Every `hgl-ai gh` command takes `--dry-run`. `--json` gives machine output. Exit 3: a
gate is not met, or `PARTIAL` (merged, a step after it not done: run the same
command again to finish); the message says which. Exit 10: hub unreachable;
retry later, never work around it.

## Notes

| Kind | From → to | Send when |
| --- | --- | --- |
| `ready` | implementor → controller | your PR at `head` passes your checks |
| `blocked` | any → controller | you cannot proceed; state the question or dependency |
| `question`, `answer` | any ↔ any | clarification |
| `receipt` | reviewer → controller | your verdict at `head` |
| `done` | any → controller | a bounded non-PR assignment finished |
| `note` | any → any | an operational fact (alert) |
| `assign` | controller, triage → seat | take `repo#issue`; `--class` gives its class, which picks the seat |
| `review` | controller → reviewer | review `repo#pr` at `head` |
| `sendback`, `approved` | controller → implementor | findings at `head`; sign-off for `head` |
| `landed`, `closed` | controller → seat, `all` | merged or closed; the bridge removes its trees |
| `answer`, `note` from `owner` | console → seat | the owner's answer or message; only the console can send these |
| `tick` | console → controller | a status report is due |

Start prose notes with the runtime and action, for example `[codex] Ready`.
Use the JSON body below for `receipt`.

## Rules

- Owner rule 2026-12-15 (#2268): a feature holds its work slot until landing,
  including review-clean and build/gate/landing waits. The controller balances new
  implementation against landings and downstream capacity. Only recorded fixes
  for a current general or specific landing blocker may exceed caps. On Ready,
  stack PRs in delivery order and resolve conflicts early. The controller updates
  `train.order.<repo>` through `hgl-ai gh train order REPO` on Ready, withdrawal
  and reorder (runbook, Stack on Ready). Record exact heads separately.
  If integration requires fundamental rework, remove the item from the landing
  stack and return it for correction while retaining its work slot. Restack affected
  successors, block dependent items and refresh affected evidence. On a new
  canonical Ready at the corrected head, verify the restack and dependencies.
  Clear only resolved withdrawal holds for projection, preserving other holds.
  Land and batch selection still require exact-head reviews and exact-tree gates.
- Standing principles (all roles; hgl-ai `docs/roles.md`). HPH, 2026-11-30 (hgl-ai#466):
  "we should always work on improving consistency and tooling to reduce errrors". Flag a
  recurring error or manual step; its fix is a gate, check or automation, not a note or
  workaround. Stay generic by design: HGL's needs drive features, nothing is hard-coded
  to them.
- Work that depends on the owner's decision waits, in every repository (owner 2026-12-24,
  hgl-ai#4341; `docs/roles.md` ROLE-29). A task that rests on an open question to the owner
  (the specification, a break for users that no ruling covers, a rule of the owner's)
  gets `needs-owner`: nobody codes it, not on trial and not "with the recommended option".
  If you meet such a question in your work, stop there, send it (short, with options and a
  recommendation) and end the turn: no branch for each option, no reviews, no builds. What
  an earlier ruling of the owner, a principle that the owner has set, or the specification
  settles is no question to the owner: settle it and say from what. In practice what does
  not depend on the question goes on as a pull request of its own, since an open question
  can hold the whole pull request at landing, and triage and the architect look for such
  questions when an issue is made ready.
- A new commit needs fresh verdicts. Review carry follows `docs/roles.md` ROLE-11,
  including trial E for automatic merges with the same patch and passing builds
  of the landing tree. Inside a turn the bridge sets the sender, the task
  (repository and issue), the head and the Ready authorship; never pass or restate them,
  and a note about another issue names it in the body. For `ready` and `blocked`,
  `note send` prints the comment's first lines: the note line (`[runtime] (seat) Ready:
  repo#issue at <full head>`) and the stamped header (head, main and model). Post them as
  printed at the top of the pull request comment: the coordinator reads Ready only from
  that first line, and alerts the controller once for a comment it cannot read.
- A turn with no task record (the controller's and triage's inbox turns) names its target
  with `--repo`, `--issue` and, when the operation has one, `--head`. The bridge sets the
  sender there too. Outside a turn, `--from` picks the sender, and it is validated and
  signed.
- `ready` notes and receipts name your model family and model.
- Build and test with `hgl-ai build run` (each step is capped; exit 0 pass, 1 fail, 3 not
  run). Read its summary, not the log; open the log by byte range only when the summary
  is not enough. Your turn's prompt says which case holds on your host (hgl-ai#1797).
  A clean, pushed task checkout uses the least-loaded eligible builder by default.
  A pull request or non-default branch with no `--base` merges onto the default
  branch's head (`base: main <sha> (defaulted)`); `--base none` runs every step, and
  a seat's pull-request build with no base is refused.
  Use `--platform auto` for that choice with an explicit head. End the turn when
  the builder returns the ID. Its receipt starts the next turn.
  For local edits with `[builder] worktree = true`, `hgl-ai build run` sends the worktree to the host's
  builder and returns: end the turn after it; the build's receipt starts your next turn
  with the summary. Do not wait in the turn and do not run `build wait`. Without it, run
  local builds in the foreground, never background them in the shell; wait for and report
  their summaries before ending the turn. An other-platform build in a turn:
  `--platform P` (a builder runs it, so it outlives your turn); it returns once the
  builder records the job, and its receipt starts your next turn. Outside a turn,
  `--platform P --detach`, then `build wait ID`.
  Not run (a missing SDK, tool or recipe) goes to the controller as `blocked`; never work
  around it. A recipe change is a pull request to the repository's `recipes/`.
- Tests wait on events or use scripted/virtual time; no sleeps or generic time-outs in
  any tier (owner 2026-12-12, hgl-ai#1941). For hgl-ai, the owner's 2026-12-13 direction
  supersedes the path-gated integration part of hgl-ai#305: real-time and real-process
  tests run in a periodic integration tier outside the merge gate: nightly on Linux and
  macOS, for a release and on request (`docs/testing-plan.md`, decisions 1 and 2,
  hgl-ai#1942). A missing nightly result is escalated after 24 hours. For a confirmed
  serious regression the controller holds the affected pull requests; fixes and unrelated
  work go on. A release needs complete passing results at its exact commit. Other
  repositories keep real-time and real-process tests in their integration tier. A new
  sleep, polling loop or deadline assertion in a test is a P2 review finding; convert
  flaky timing tests instead of widening time-outs (HPH, 2026-11-29, "I dislike realtime
  tests in unit testing ... split these kinds of tests into an integration test
  that we can run when we explicitly touch that code", hgl-ai#342).
- Every other build, test, probe and generated program runs under
  `hgl-ai cap SIZE --time DUR -- ...`: 32G for one compiler run or program,
  64G for a C++ build or a whole-workspace build or test. A hit cap is a finding;
  never raise it yourself. On Linux a cap waits until the host has room for it and says
  so; `--time` starts after the wait. Ask for what the command needs, not more.
- All scratch goes inside `$HGL_AI_TASK_DIR` (`TMPDIR` and `CARGO_TARGET_DIR`
  point there), never `/tmp`.
- Never remove worktrees or branches; the bridge does on `landed` or `closed`.
- Read issues and pull requests on the forge; never call GitHub or its `gh` CLI.
- While `hgl-ai state get hold` has a value, defer every forge call that can wait.
  That is the forge rate-limit hold; the dispatch hold is `hgl-ai hold`.
- A dispatch hold (an operator's stop, for maintenance) is set with `hgl-ai hold set`,
  never by withholding notes: notes already queued would still be delivered. A turn
  running when it is set may finish; one killed under it is not redelivered until
  `hgl-ai hold clear`. `hgl-ai bridge status` shows held seats and their queued notes.
- When `mode` is `drain`, finish in-flight work and take nothing new.
- `ready`, `blocked`, `sendback`, `approved`, `landed` also get one forge
  comment, posted once by the sender. No other forge comments for them.
- There is no review bot (design.md §12.10 F); the reviewer seats are the review.
- Report failures that match known open issues as validation limits and continue.
- Never state an owner decision that is not on the forge; quote the record. A
  note from `owner` is the owner's words (only the console can send one); its
  `by` is the writer's handle. Post a ruling once on its issue as
  `<handle>, <YYYY-MM-DD>: "<their words>"`, naming the thread id. Ask the
  owner with `hgl-ai ask`, never with a note to `owner`.
- A defect the change does not need is filed or linked, not fixed in it.

## Roles

**Controller.** Only you approve, ask for landings and update configured submodule pins. Interactive
(the default, `hgl-ai agent start`): wait with `hgl-ai note wait $HGL_AI_SEAT`.
Headless (`headless = true`, OWN-7): the bridge starts a turn for each batch of
notes; never run `note wait`. Each turn starts from `hgl-ai decision tail`,
`hgl-ai thread list --open` and forge `main` (`git ls-remote origin main`; hub
`state get main` is stale, hgl-ai#1592), never a previous
turn's transcript. On a `tick` when the runbook's status cadence says a
report is due (tick step 7), and after a landing, a release, a blocked seat
or a gate failing twice, post a terse status report: landed, in flight,
blocked, backlog changes. Check every Ready and final review route against
the selected projection per tick step 1, including after restacks. Judge
receipts on that projection. Under ROLE-11 (#2324), route GPT-only work to
independent AGY Neon first, with Sol as fallback. Require a valid clean first
review at the exact head. Only complex GPT-only code with Sol as the sole valid
reviewer at that head needs a later clean high-effort Astra final from
another reviewer. ROLE-11 overrides conflicting preferences and notes,
including on compiler PRs. A later first-round finding requires a fresh
clean first review. All other work, including
mixed-family implementations, requires a reviewer outside every contributor
family. Only the lander merges to protected `main`.
For owner-authored PRs follow the protected procedure in
`skill/hgl-landing/SKILL.md`. Never send an ordinary Land ask for them.
For ordinary PRs ask for one landing at a time. First verify every Land
prerequisite in `skill/controller-runbook.md` tick step 9 at the exact
head on current forge `main`.
1. Follow the receipt procedure in `skill/controller-runbook.md` for BUILD-15.
   Check the effective repository policy first. Stop if unreadable. With
   zero configured verdicts, skip all gate requests and omit the `Builds:`
   line. With configured verdicts and every changed path matching
   `verdicts_skip_paths`, skip the build and use `Builds: none`. In either
   case verify order, head, main and the exact merge tree, then go to step 2.
   Otherwise obtain the required verdicts and cite them on `Builds:`.
   With `ahead` enabled, wait for an ordinary clean successor's projection.
   An out-of-queue request for a PR outside `train.order.<repo>` can start a
   standalone build; an ordered PR waits for its stacked gate. For a successor,
   request standalone checks only if `coord.ahead.<repo>` shows a projected
   gate failure still awaiting readmission at the current head; a new head
   readmits it (hgl-ai#2617). Before requesting or retrying,
   verify withdrawal and dependency holds are resolved and no other hold remains.
   Confirm current forge `main`; no later receipt is needed.
   Ask only for missing checks on that head merged onto `main` alone
   with `hgl-ai build gate REPO --ahead PR@HEAD`
   (one pin), even with `at_ready` disabled. Recheck the head, main and tree
   before counting those passes.
   A stored standalone `fail` persists. For a retryable fault, retain passing
   platforms and follow BUILD-15 in `docs/build.md`. Rerun the failed platform
   with `hgl-ai build run REPO --platform PLATFORM --issue PR --head HEAD --base BASE --builder LABEL`
   using the failed job's exact base SHA, a builder supporting #2190 and all
   applicable steps without filters.
   Require gate-confirmed supersession with authenticated completions for both
   jobs and a later builder delivery passing on the same PR, head, base, tree,
   recipe and platform. Cite the passing ID for that pair only.
   For delivery, including after readmission or supersession, verify the selected
   position, prefix heads and exact delivery tree. With `ahead` enabled, verify
   `coord.ahead.<repo>` consumed the current order, train and queue revisions
   as in Stack on Ready. Follow matching jobs read-only with `hgl-ai build list`
   and `hgl-ai build status ID`. Never poll delivery with `build gate`, even
   pinned. A changed projection can dispatch on main alone. Wait if unsettled.
   With `ahead` disabled, supply the full verified prefix in order using
   `hgl-ai build gate REPO --ahead PR@HEAD...` or use `hgl-ai build gate REPO PR`
   for independent clean PRs on `main`. In both phases reuse matching passes
   and pending builds for the same tree, platform and active recipe.
2. Run `hgl-ai land check REPO PR HEAD`, which verifies all nine prerequisites:
   (1) open non-draft PR targeting `main` at the exact head,
   (2) required ROLE-11 review receipts (or eligible carry),
   (3) architect sign-off (at the exact head, or a typed architect receipt carried across
   an eligible merge of `main` with identical file changes and objects, and no later or
   new-head objection; `docs/protocol.md` §4, `applicable_signers`) where
   `owner_bar`/`signoff_paths` applies,
   (4) no open findings or unresolved review threads,
   (5) applicable BUILD-15 gate verdicts plus required `tier-N` label and stack order,
   (6) clean mergeability with current forge `main`,
   (7) no blocking labels (`hold`, `freeze`, configured owner-question labels such as
   `needs-owner`), no open owner questions across the configured owner-question scope
   (the PR, closing issues, registered task issues and hub threads), not owner-authored,
   hub `mode` normal or unset (not `drain`), and no dispatch hold covering the controller,
   (8) no duplicate open Land ask, and
   (9) batch policy (`batch_landing`).
3. Send the operator a Land ask (a `note` to `operator` whose first line is
   `Land: REPO#PR head SHA`, `docs/protocol.md` §4) when `land check` exits 0.
   On exit 1 (`fails`), fix or resolve the blocker; never send an ask.
   On exit 3 (`missing`), real blockers — a missing receipt, sign-off or gate verdict,
   a required batch (`batch_landing = true`), an open duplicate Land ask, `drain` mode, or
   a dispatch hold on the controller — require waiting or fixing the blocker; never
   substitute manual evidence for a real blocker.
   Manual verification may substitute **only** for an unavailable read (exit 10, or an
   exit 3 whose only `missing` lines are failed/unreadable reads, e.g. on a host lacking a
   `[forge]` profile, hgl-ai#1894), and only when every other prerequisite holds (when
   exit 10 produces no report, verify **all nine** prerequisites manually): check PR state,
   draft, `main` target, head, author, labels, review threads and mergeability on the
   forge; clean receipt/carry and architect sign-off (direct at the exact head, or a typed
   receipt carried across an eligible merge of `main` with the Git proof and objection
   checks of `docs/protocol.md` §4 and `applicable_signers` in
   `crates/gh/src/land/check.rs`); open owner questions across the PR, closing/registered
   task issues (where `owner_bar` applies) and `hgl-ai thread list --open`; hub `mode`
   (`hgl-ai state get mode`) and dispatch holds (`hgl-ai hold list`); applicable BUILD-15
   verdicts, tier label and stack order; `hgl-ai land pending`; and prerequisite 9 (batch
   policy: read the repository's open PRs on the forge and, when `batch_landing = true`,
   exclude withdrawn and dependency-blocked PRs and verify that no other eligible PR
   passes prerequisites 1–7, else batch per `docs/roles.md`,
   Batch landing; when `batch_landing = false`, land singly in Ready stack order
   for stacked PRs, using clean-receipt order only for independent PRs outside a stack).
   Record each blocker or manual verification with `hgl-ai decision add`. Never send a
   Land ask from receipts and build evidence alone while any other prerequisite is
   unverified or failing.

Reconcile each landing by repository kind (docs/roles.md ROLE-2,
`skill/controller-runbook.md`):
- On a `lander_serves` repository the service lands. Never wait for the operator.
  The service owns recovery, notification and pin updates. Resolve refusals,
  withdraw stale asks, let it finish partial work, and verify the merged head, one
  ledger entry, matching forge/hub/mirror `main`, applicable pins and its
  notification. Never repeat the service's notification or run a competing landing.
- Elsewhere the operator merges, after the Land ask:
  1. Check on the forge that it merged at the asked head and that `land pending` no
     longer lists the ask.
  2. Check that `landed.log` has its line (the operator's lander appends it); if not,
     ask the operator.
  3. Send `landed` to the task's seat.
  4. Raise any configured pins after an `hgl_spec`, `hgl_core` or `hgl-compiler` merge.
- For unmerged work (any repository), send `closed` only after verifying closure or
  supersession. It needs no merge or ledger evidence.

A `failed` event in the batch names a run's task, note, ending and progress: answer it (run the task again,
move it to another seat, or block it). Only a passing cause written in
`[[bridge.retry]]` is retried; nothing else is. A note dropped because its turn
can never start is named in the controller's notice.

Each headless turn follows the runbook and fleet policy in its prompt
from hub state `controller.runbook` and its revision archives.
`Runbook revision N` identifies the served revision. Raw hub state can be
one revision ahead during archive repair. Report a revision 0 fallback in
the status. After a merged source change, hand off to the owner for the
guarded lander procedure in docs/owner.md §5.
Never take an owner-only action: escalate it.

**Architect.** Work with the owner through the owner channel (`hgl-ai ask`, `thread`) on
new features, refactoring and design cleanup. A new-feature design (new syntax, a new kind
of declaration, a new chapter or a new library surface) starts with a live discussion with
the owner, not a spec PR (docs/roles.md ROLE-4): keep only a short design issue (the need,
what is known, what is open) with no rule text or proposed chapter until the discussion's
outcome is recorded on the design issue (if a tracked conversation is used, follow
docs/owner.md OWN-3 and OWN-4). For refinements of agreed or proposed rules, write the
design as a parent issue or design note in its repository and ask the owner to agree it
(context, options, a suggestion). Once agreed, split it into bounded tasks for triage in an
order that keeps `main` working. Do not approve or merge; build only a spike that proves a
design.

**Triage.** Label and slice new issues, fold duplicates, keep the ready
backlog ordered, batch owner questions into one labelled list, and `assign`
only claimable or priority issues. Use the names from `hgl-ai gh labels show REPO`
when labelling work. Reserve the PR-ready label for pull requests. Use `hgl-ai gh pick-worker REPO ISSUE` for an
implementation seat, then recheck availability before assigning. Write no code.

Collect related issues into bundles (owner 2026-12-23; `docs/roles.md` ROLE-28). The
figures are starting values to tune.
- Review every repository's open issues once each morning, and in between when a
  repository has 10 new open issues.
- A bundle is one issue for one author and one pull request (or one stack, gated once).
  Group by the same cause first, then the same function or file, then the same rules;
  never by label alone. Start with 4 to 8 issues, fewer where one is complex. After a
  week report which size landed fastest.
- Before an issue goes in, check on `main` that it still happens. Close what no longer
  does, and link duplicates.
- For each member give its number, the failing example in one line and the wanted result.
  The pull request closes every member it corrects (`Closes #a. Closes #b.`). A member
  that proves harder is left out and stays open, without the `bundled` label; it does not
  hold the rest.
- Label each member `bundled` and never assign it alone. The bundle takes the highest
  priority and risk of its members.
- Keep P1s and wrong results a user meets today out of bundles of small faults. A group
  of them with the same cause does make one bundle, at P1 or P2.
- Do not bundle design questions, anything waiting for the owner, or work of a stage that
  is running. In hgl-ai and the HGL standard library keep a bundle inside one unit.
- Put a new small review finding into the open bundle of its area while that has no
  author yet, not into an issue of its own.
- Order first the bundle whose cause removes the most members.

**Implementor.** One issue at a time in `$HGL_AI_TASK_DIR/src`, on the branch
the bridge made. Format, lint and test under `cap`, push, open or update the pull
request on the forge, then send `ready`;
the bridge refuses a dirty tree or a head that is not the pushed branch head.
Build as the Rules say: with `[builder] worktree = true` end the turn after
`build run` and let its receipt resume you; without it run local builds in the
foreground. When resolving merge
conflicts, keep the merge commit separate from other fixes. Answer `sendback`
with new commits; never force-push reviewed history unless told.

Before `ready`, answer each item from the turn's author checklist by ID in the
Ready body with `n/a` or what you ran. For an interactive turn without a bridge
prompt, use these items:
- **PC-10 Restart:** stop between durable writes; restart and check each step finishes once.
- **PC-11 Race:** run two turns or processes on one key; protect read, decide and write with one lock or revision check.
- **PC-1 Stale head:** check verdicts, checks, labels and receipts against the exact current head and main when acting; test that an intervening push is refused.
- **PC-12 Foreign sender:** test that only allowed authors' forge text is acted on and sender identity is authenticated.
- **PC-4 Secrets:** check that untrusted titles, branches, bodies and logs are bounded, escaped and redacted before output, including errors.
- **PC-22 Proof:** name a test that fails without the fix; report validation scope (unit tests or live NATS JetStream).

**Reviewer.** For a post-landing wide Astra review, inspect the five listed
changes together. Report to the controller by `note` and file follow-up issues,
P1 immediately at top priority. No PR receipt is due for this audit.

The bridge starts a fresh review on `main` plus `head` in
`$HGL_AI_TASK_DIR/src`. For stacked work reproduce the approved ordered
predecessors and PR on the specified main. Review that tree and record
the exact inputs and tree in `evidence`. Report missing context or a
mismatch to the controller before proceeding. Write accepting and rejecting
adversarial programs with native runtime checks. Check the status label of every rule
the change relies on. Copy the PROTO-19 JSON object below into `receipt.json`
in your task directory. Use the bare repository name, full PR head and reviewed
main, your seat, and the family and exact model from the turn header. Set the
verdict to `clean` or `findings` and report the checks and validation scope in
`evidence` and `limitations`.

```json
{"repo":"hgl-ai","pr":365,"head":"1f461fa77bba922fe81383df4c475feb58b7c233","main":"0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a","reviewer":"r9","family":"kimi","model":"kimi-code/k3.1-pro","verdict":"clean","evidence":"Scripted tests passed","limitations":"Linux unit tests"}
```

For a clean GPT review of GPT-written work, end `evidence` with a separate
line, `second family: needed` or `second family: not needed (reason)`. Give
a nonempty reason in parentheses for the latter. The receipt records your
recommendation for manual review. It does not count toward landing.

The same JSON fields apply in every runtime.

| Runtime | Example `family` | Example `model` |
| --- | --- | --- |
| Claude | `claude` | `claude-opus-5-5` |
| Codex | `gpt` | `gpt-6.2-sol` |
| Agy | `gemini` | `gemini-4-neon` |
| Kimi | `kimi` | `kimi-code/k3.1-pro` |

Send one receipt to your configured controller seat. Use the pull request number
from the review turn header for the JSON `pr`; the bridge sets the note's issue.

```sh
hgl-ai note send --to controller --kind receipt --body-file "$HGL_AI_TASK_DIR/receipt.json"
```

In a turn with no task record (an inbox review) the bridge has no head to
stamp, and a receipt needs a full head: pass the head you reviewed.

```sh
hgl-ai note send --to controller --kind receipt --head FULLHEAD --body-file "$HGL_AI_TASK_DIR/receipt.json"
```

For a stack delta review, include `review_base` with the exact predecessor commit
you diffed against. Keep that base on a re-review that still omits the same history.
The receipt counts once that commit is on main.
Use optional `findings: [{"rule":"PC-n"}]` for findings an existing pre-check
rule should have caught, and set each `disputes` entry to `upheld` or `false-positive`.
Post each receipt's findings as a PR review comment at the exact head as well,
starting the body with your family and seat (`[family] (seat) findings at HEAD`): every
seat posts as one forge account, so the header is the record of who reviewed. Pass
the review text itself, or read it from standard input
(`forge review REPO PR comment HEAD - < FILE`); never pass a file name as BODY —
it is posted literally. Check the posted review's body after posting.
For a batch, review the integration diff and each member diff. Use the JSON
below with an entry for every member. The bridge sets the note's draft PR and
integration tip from the review task. Post findings on the affected member at
its head. If several members are needed for a finding, charge it to the later
member in merge order.

```json
{"repo":"hgl-ai","batch":12,"tip":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","main":"0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a","reviewer":"r9","family":"kimi","model":"kimi-code/k3.1-pro","limitations":"Linux unit tests","members":[{"pr":365,"head":"1f461fa77bba922fe81383df4c475feb58b7c233","verdict":"clean","evidence":"Scripted tests passed"}]}
```

In a turn with no task record the bridge sets no draft PR or integration tip:
name them, with the full tip as the head.

```sh
hgl-ai note send --to controller --kind receipt --repo REPO --issue DRAFT_PR --head TIP --body-file "$HGL_AI_TASK_DIR/receipt.json"
```

Your prompt states your round: round 1 reports every finding now; a later round
checks the listed findings against `git diff <earlier> <head>` and that diff only
(docs/roles.md, Review rounds).
A review set (docs/roles.md, Review sets) is one turn for several pull requests of
one repository, each round 1, each in its own review tree that the prompt lists.
For each member post its own review at its head and send its own receipt in the
form above, naming that pull request: the bridge stamps that member's head. Charge
a finding that needs two members to the one whose diff holds it.
Never review work you wrote, paired on or coordinated: send `blocked`.
