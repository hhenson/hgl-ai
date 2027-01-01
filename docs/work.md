# Work on the HGL repositories

Status: proposed; the bridge, notes and gates it relies on are implemented. Replaces
hhenson/hgl-compiler#334 (the file-queue protocol).
Roles and gates are in `docs/roles.md`; notes and worktrees in `docs/protocol.md`.

## 1. Issues and labels

The names below are defaults. See the effective names with `hgl-ai gh labels show REPO`.
Override individual names in the installation configuration, for example:

```toml
[github.work_labels.demo]
ready = "up next"
pr-ready = "ready for review"
```

For one release, readers also recognize `codex`, `codex-priority`, `codex-claimed`,
`codex-blocked` and `codex-ready`. Write only the configured names. Preview the in-place
renames with `hgl-ai gh labels migrate REPO --dry-run`, then run with `--apply` to
preserve label history. If both names exist, resolve the collision before applying.

- **WORK-1 — Readiness** (one per open issue, set by triage):
  - `ready`: claimable now.
  - `needs-owner`: waits on a decision only the owner makes; the comment names it.
  - `blocked`: waits on another issue, repository or condition; the comment names it.
  - `claimed`: a seat holds it. `pr-ready`: its pull request is Ready at a head, awaiting the controller.
  - `priority`: taken before other `ready` issues.
  - `bundled` (beside the readiness label): a member of a bundle, not assigned alone (ROLE-28).
- **WORK-2 — Kind** (one per open issue): `wrong-acceptance`, `wrong-rejection`,
  `wrong-behaviour`, `target-gap`, `diagnostic`, `performance`, `enhancement`,
  `documentation`, `tooling`, `meta`; at most one root cause `arch-F1`..`arch-F5`.
- **WORK-3 — Order.** Triage assigns with an `assign` note: `priority` first, then
  bundles before single P2 and P3 issues (ROLE-28), then the repositories of
  `[github] queue_priority` in its order, then oldest first. `After #N` waits until #N is closed; `Start when …` waits for that.
- **WORK-4 — Who wrote it.** Agent comments start with their runtime tag (`[codex]`,
  `[claude]`, `[agy]`) and, for a seat, its name (`[codex] (w2)`). An untagged comment
  is the owner's, and the owner's word decides. An agent quoting the owner writes the
  handle and date, then the words: `This Dude, 2026-11-27: "..."` (OWN-10).

## 2. A task

1. The bridge makes the worktree (`docs/protocol.md` §5). Comment `[…] Claimed (w2).`
   and add `claimed`. Read every comment of the issue first.
2. Read the `AGENTS.md` of every repository the task touches; they bind. The
   specification and Core are the authority: language behaviour is never decided in code
   or in a case.
3. Branch `codex/q<issue>-<short-name>` from `origin/main` (the bridge names it). No
   force-push and no rebase of a pushed branch: bring `main` in with `git merge`.
4. Do what the issue lists and nothing else. A defect outside it goes in a new,
   unlabelled issue (ROLE-13).
5. Run every check `AGENTS.md` names, under `hgl-ai cap`. A change reaching the C++
   target also runs that target's checks, plain and sanitized (under
   `hgl-ai cap --no-address-limit`), against the pinned hgraph SDK. The list of
   unsupported cases does not grow. Run local builds in the foreground, never background
   them in the shell; wait for and report their summaries before ending the turn.
   Use scripted or virtual time in unit tests. Put real-time and real-process tests
   in hgl-ai's periodic integration tier (hgl-ai#1942, hgl-ai#5807). Other repositories
   keep their path-gated tier (hgl-ai#305) until their switch. Fix flakes by moving the test or
   fixing its race without widening the timeout (HPH, 2026-11-29, "I dislike realtime
   tests in unit testing ... split these kinds of tests into an integration test
   that we can run when we explicitly touch that code", hgl-ai#342).
6. Push the branch and open the pull request on the forge. Include what changed,
   the rule ids, the checks with counts, and
   `Closes #N` for this repository's issues, one keyword per issue. Forgejo acts only on
   the first `#N` or `owner/repo#N` after a keyword (`Fixes #1, #2` closes `#1` alone);
   `repo#N` and full URLs close nothing. In another repository write
   `Part of hhenson/hgl-compiler#N`. Where Core and
   the compiler both change, Core's pull request comes first and the compiler pins it.
7. Answer each open P0 and P1 review finding at the current head: fix it in the change
   or link a follow-up issue. There is no review bot (design.md §12.10 F).
8. Take it out of draft, comment `[…] Ready:` with the links, the exact head and the
   check counts, add `pr-ready`, and send a `ready` note with the head. Do not merge.
   A `sendback` makes the task yours again; answer it with new commits.

A task with no pull request (a review, an investigation) ends with `[…] Done:`, its
findings, and a `done` note.

## 3. Several tasks

- **WORK-5 — Unrelated** means the changes do not meet: not the same rule, not the
  same functions of the parser, analyser or emitter. Unrelated tasks run in parallel,
  each with its own worktree, branch and pull request.
- **WORK-6 — Landing order.** Ready pull requests land one at a time in Ready order,
  each after its gates on the `main` it merges onto (ROLE-10); ones that merge cleanly
  together may land as one batch. On the forge the operator lands each one on the
  controller's Land ask (ROLE-2). When `main` moves, merge it into each open branch it
  now conflicts with and rerun the checks; a pull request that conflicts is not Ready.
  Ready order is the time of the `Ready` comment declaring the pull request's head
  (`at <hex>`, 8 to 40 characters), unless a later `Sent back`, `Blocked`, `Landed`, or an
  `Approved` naming another head cleared it; failing such a comment, of the latest `ready`
  note at that exact head after any clearing comment. Where
  `[github.gate.<repo>] coordinator_lands` opts in (explicit configuration only), the
  coordinator takes them as landing candidates in this order. Repositories in
  `github.spec_repos` require `owner_bar = true` to opt into coordinator landing or the train.
  An owner-bar PR needs architect sign-off or the owner's approval at its head.
  The PR and its associated issues must have no open owner questions (PROTO-19).
  The gate checks configured labels and open questions in `HGL_THREADS` under the landing lock.
  The owner bar applies to the specification and Core. The standard library uses
  the independent review receipt.
  On hgl-ai a clean reviewer receipt carries through merges of `main` that change no
  file the pull request changed and have no conflict outside documentation files once
  the checks pass at the new head
  (ROLE-10, ROLE-11). In every repository, [ROLE-11 trial E](roles.md#2-gates)
  also lets a review carry over shared files when Git merges automatically,
  the patch stays identical and the exact landing tree passes the gate.
  Other overlaps and resolutions outside `docs/**` and `*.md` get a focused
  review if a clean receipt covers the work before the merge.
  Otherwise the whole change needs review. A change in files a repository's recipe
  declares as generated carries too, when the step that checks them passed in a gate
  build of the tree that lands (ROLE-11, hgl-ai#1750).
  On hgl-ai approved pull requests land as a train (HPH 2026-11-29). The first one is
  gated on `main` as usual (ROLE-10). In Ready order, each later car merges the exact
  Ready head of the car ahead. Keep the PR base on `main`, since a landing merges
  into the base branch. Write `Stacked on #N; lands after it` in the PR body and
  review only the delta over the car ahead (HPH, 2026-11-30, "Since you intend to
  merge 329 next you may as well start the stack onto 327", hgl-ai#342).
  In every repository the gate blocks a PR that would land commits from another
  open PR. The train skips the dependent until its predecessor is ahead. A stack
  delta receipt counts once its exact `review_base` is reachable from `main`.
  The author seat pushes every merge into its PR branch (hgl-ai#323).
  A code conflict goes to the author. For a new front-car conflict with a busy
  author, the coordinator can hand off the merge to an idle implementor and
  tell the author to stand down. The controller may prepare the resolution if
  its family differs from the original reviewer's (ROLE-11).
  They land in that order, so `main` only gains a pull request that
  contains every one ahead of it. A car's merge of the car ahead with no conflict carries
  its receipt once the car ahead's head is reachable from `main` (ROLE-11, HPH 2026-11-29).
  A stored `not-run` blocks the same head, proposed base and recipe on later train passes.
  After fixing the builder, run `hgl-ai build gate REPO PR --wait`. It targets current
  `main`. If the proposed base is still the head of a car ahead, let the cars ahead land
  and retry against current `main`. Verify exit 0 and each platform's `pass` for the
  required commits and recipe revision (BUILD-15). A car removed because its build
  did not run or a failed hosted check can re-enter with its standing Ready when
  the gate clears. A failed build or review block requires a newer Ready.
  The train also accepts a Ready at the author's head through verified train merges.
  The train considers open Ready
  PRs in Ready order, with `train.order.<repo>` overriding priority. Edits to `gh train order`
  also sort admitted cars behind the last active build, build verdict (including a reusable
  pass), merge request or landing. A failed verdict stays at its base for the train to process.
  Unlisted cars keep their relative order. A changed base goes through the gate again,
  with existing train merges subject to the usual reset checks. If a car left with a built or
  uncertain merge, its head must not contain an unlanded predecessor;
  `gh train status` shows the recorded barriers and who to contact if blocked.
  A pull request that fails leaves the train, and the ones behind it are rebuilt: only the
  train tool may reset a car's branch to the head it entered with, and only when the
  branch holds no commit but the train's own merges (HPH 2026-11-29); every other
  force-push stays forbidden. The gate reports a conflicting pull request that is otherwise
  approved as `CONFLICT`, and every outcome says whether the gate got past the bot, the
  threads and the receipt (`approved`). With `[github.gate.<repo>] train = true`,
  `hgl-ai gh train REPO --dry-run` previews a pass. A live pass can land one built
  front through `gh land`. Run the train again after WAIT or PARTIAL to resume it.
  A stalled merge-only request can yield the front after the configured wait.
  A fresh Ready and the readmission checks restore its place. `gh train status`
  shows the assignee and elapsed wait.
  In `hosted = "advisory"` mode, a train can request local builds while hosted
  checks are failing. The front still needs every configured verdict for its head
  on current `main` before it can land (ROLE-20).
  If a provider reports an asynchronous merge failure (GitHub; a Forgejo merge answers
  at once), read `last_failure.why` with
  `hgl-ai state get landing.<repo>.<pr>` before the next landing attempt.
  The next car advances once the exact front landing is confirmed and complete.
- **WORK-7 — One conflict once.** Two tasks that turn out to touch the same code: finish
  one, then merge it into the other.

## 4. When you cannot go on

A question the pinned specification, Core or the issue does not settle; a check failing
for a reason outside the task; a refused action. Stop that task: comment `[…] Blocked:`
with the question or the output (quote the rule's text), add `blocked` (`needs-owner`
instead where only the owner can decide the question, ROLE-29), send a `blocked` note,
take the next task. Never work around a refusal. Never settle a language question
yourself.

## 5. Keep out of everything you write

Machine names, home or workspace paths, credentials, email addresses, private projects.
Keep comments short.

## 6. Reviews of hgl-ai itself

- **WORK-8 — Independent review.** A change to hgl-ai needs a clean reviewer
  receipt from another model family (ROLE-11). Carbon reviews its design, code
  and logic (HPH, 2026-11-27). Blockers and majors are fixed or filed before it
  lands.

## 7. The factory working on itself

- **WORK-9 — Self-hosting.** hgl-ai's own issues go through the factory like any other
  repository's. A task builds and tests in its worktree against hub instances of its own
  (the test suites start their own `nats-server`); it never touches the running hub or services.
- **WORK-10 — Deploying.** On the hub host, once enabled, `hgl-ai host deploy`
  builds landed Forge main, checks it through the root helper and verifies daemon
  handovers. A new doctor failure blocks installation. Failed readiness triggers
  rollback. The hub stays up. Other hosts keep their existing rollout procedures.
