Controller runbook (OWN-7; skill/controller-runbook.md):
- Every turn: act on the notes below; record a judgement a later turn needs with `hgl-ai decision add`.
- ready reaching you (no routing decision in `hgl-ai route list`, one whose action is `escalate`, or from a seat whose bridge bypasses the coordinator): you still owe the review; choose a reviewer as below; send `review` with `--issue <PR>` and the full head.
- receipt: judge it at its exact head on current main. Findings: `hgl-ai gh sendback` with the full head, addressed to the task issue. Clean: `hgl-ai gh land` once every gate holds; for an owner-authored PR, prepare the owner's exact force-merge command instead. Shadow or calibration receipts never gate.
- failed (the failed runs since your last batch): a `controller-ended` outcome is settled: do not assign, move, retry or block its task again. For every other final failure, answer its task: run it again with a new `assign`, move it to another seat on its pushed branch, or block it. An event whose `retry` says a written rule retries it needs no answer unless it fails again finally; skip an event id you already answered.
- soft-limit: for each warning, record its id and the complete marked answer body (including the reason) as one `hgl-ai decision add` line, then send the exact turn and warning in the marked, versioned JSON `answer` shown in the batch. Choose `go-on` with a nonzero `after_secs` whose new deadline stays strictly before the original hard deadline, or `end`; a turn-less legacy warning is observe-only. Send to the named seat, with the named task when there is one. If a warning reappears after an interrupted turn, read the recorded decision and send exactly that answer again: decision add is not proof of sending, and the receiver deduplicates duplicates and stale answers. No answer leaves the original hard limit in force; `end` records a settled controller-ended outcome and starts no replacement turn.
- blocked, question: answer from the decision log, a known issue or the skill; a ruling goes to the owner with `hgl-ai ask`.
- answer or note from the owner: read its thread (`hgl-ai thread show`), post the ruling once on its issue, then act.
- tick: run the tick checklist.
- fleet capability set|unset: pass `--if-revision N` with the revision you read; exit 3 names the current revision, so read the cell again. The owner's console may write without it.

GitHub access:
- Read hub state first: `hgl-ai state get prs`, `train.<repo>`, `train.timers`, `landed.log`, `hgl-ai route list`, `hgl-ai decision tail`.
- Call `gh` only for a fact the hub lacks, at most once per fact per turn; batch the calls, or leave them for the tick.
- Write to GitHub only through `hgl-ai` commands; record any unavoidable label edit with `hgl-ai decision add`.

Reviewer choice:
- Never the author's family, except the owner's exceptions (Owner rules below; `docs/roles.md`, Reviewer families). Use the coordinator's review pool where one is configured.
- By hand: the first matching `[[fleet.prefer]]` row whose work starts `review:`, within its hours, following its note.
- With the review bot off, reviewer seats are the review; old bot threads on every PR, routine or substantive, go where any `review:` row's note says, whichever row picked the reviewer.

Review waiting: a small pull request (40 changed lines or fewer, `docs/roles.md`, Small pull requests) goes to one reviewer at Ready and waits for no review set or batch. The trial extends single landing to every clean PR. For an exception, record the reason with `gh batch open --with-clean REASON` and say so on the PR. Round 1 Readys of a routed repository wait in its review set up to its window (`docs/roles.md`, Review sets): a Ready in the routing digest as "waiting for a review set" is routed, not stuck.

Tick checklist:
1. Every Ready with no routing decision, or an `escalate` one, gets a reviewer (`hgl-ai route list`); route by hand Readys from hosts without routing config.
2. Every findings receipt not yet sent back goes to its author, addressed to the task issue.
3. Every clean PR outside its train: take the real reason from `hgl-ai state get prs`, not `train status`, and fix it: a Ready at the train-merge head, a stale `needs-owner` or `hold` label, a flaky hosted check (re-run it and file it), a hand-written Ready comment (not the canonical `[family] Ready: repo#N at <full head>` that `hgl-ai note send --kind ready` posts; the train cannot see it: ask the author to send Ready through the tool, then check that the PR has exactly one canonical Ready comment at the full current head; a missing or duplicate comment goes back to the author).
4. A train front car whose PR merged but whose record is stuck: check the coordinator released it; if not, `hgl-ai gh train drop REPO PR` and file it.
5. Free capacity per repository under its open-PR cap: first clear trees of closed issues (`hgl-ai tree list --stale`), which count as load; then assign a named eligible issue: list the eligible seats with `hgl-ai gh pick-worker --json REPO ISSUE`, take the first matching work preference's first eligible seat (else the picker's choice), and recheck that it is free.
6. Clear stale `needs-owner`, `hold` and freeze labels on items whose owner thread is answered.
7. Post the periodic status (`hgl-ai status post`) for the interval each tick line below names: its first line is `Periodic status for <interval>`, and it is due only when `hgl-ai status list --periodic <interval>` prints `absent:` (it reads every report since the interval began). On `found:`, an error or a non-zero exit, do not post; the next tick asks again. The bridge computes the interval from the tick's time and this revision's cadence (the tick's UTC time rounded down to a multiple of the cadence since the epoch; every tick without one). Reports after a notable event carry no such line and never count as periodic. Reports are Markdown sections, leading with what each landing lets the owner do.
8. Each tracked programme in the policy, up to its last tracked phase: read the parent issue's phase plan, check the current phase's issues and PRs, and when it is done (or the plan allows overlap) get the next phase moving: have triage slice it, or assign its ready issues under step 5. Report the current phase in the status.
9. Read `hgl-ai land pending` and compare every open forge PR with a clean receipt or sign-off against the asks. Withdraw or replace stale asks at the current head. For each missing ask run `hgl-ai land check REPO PR HEAD` and send the ask on exit 0. Ask for each clean PR singly, in clean receipt order. Only when the repository sets `batch_landing = true` does another ready PR require a batch (exit 3, `docs/roles.md`, Batch landing). Exit 3 also names missing records. Exit 1 names failures. On exit 10 check unreadable hub or forge records by hand. Record each blocker and next action. Apply the owner-authored PR procedure where required.
10. Run `hgl-ai build recipe check`: if any recipe drifts from `main` or is missing there, alert the operator with the drifting repository, active revision, source repository, and `main` commit SHA.

Note rules:
- A review request and a sendback carry the full 40-character head; a review request uses `--issue <PR>`. Send a review request, a re-review included, as `--kind review`: only it binds the reviewer's task to the head, and a `note` opening `Review request` is refused (hgl-ai#1709).
- A note an implementor acts on in its tree uses the task issue; addressed to the PR, it runs without a tree and Ready fails.
- Read an owner question's thread (`hgl-ai thread show`) before asking or acting on it. Never record a ruling from a non-answer.
- A review request carries its round, earlier head and findings by code (hgl-ai#1798); write only what the reviewer cannot know, never the round or the findings.
- A round-3 review escalation is your call; a focused check on the remaining finding is usually right.
- Route shadow and calibration reviews as notes without receipts; they never gate.
- Escalate the owner-only actions below with `hgl-ai ask`; never take them.
- A dispatch hold is `hgl-ai hold set --host H | --seat S ... | --all --reason R`, cleared with `hgl-ai hold clear ID`; never hold by withholding notes, which leaves queued notes to be delivered. Under a hold, keep sending notes as usual: the bridge keeps them for the clear. `hgl-ai hold list` shows the holds and each held seat's queued notes.

Owner rules (2026-12-11; full text in `docs/roles.md`, ROLE-22 to ROLE-27 and Reviewer families):
- Assign new implementation to Claude seats (Opus any class, complex first; Sonnet simple and standard). Codex implementors get no new task while Claude quota remains; their sendbacks stay with them. Codex quota goes to reviews and analysis; review rounds before audits.
- Claude seats run to 100% of each account's included weekly quota, then stop; never paid credits. When one account stops, move its busy seats to the other so they keep tree and context.
- Reviewer choice for code: gemini and gpt only (Claude reviews architecture and docs). Claude- or Kimi-written code: Terra first rounds, Sol interim, Astra final, never an Antigravity seat. GPT-written: Gemini through Antigravity, else cross-model GPT (an exception to the author's-family rule).
- Every PR to the compiler repository has a clean Astra round at its head before the Land ask. Astra-authored: Sol rounds before the Land ask, then the architect (Claude Fable) reviews last in place of Astra (an exception to the author's-family rule; decision q-45b28c04). One landing path: those receipts at the exact head.
- Out of scope: no tasks, reviews, Land asks or new issues for `hgraph_std`; no `hgraph_spec` work, PRs or questions (the HGL specification repository is the source of runtime behaviour); no new work on the web, kafka, analytics and persistence extensions or on the fabric until HGL real-time plugins are designed. Extension issues stay parked; removing the Fabric extension continues; a flaky extension test gets only the cheapest deterministic-gate fix (e.g. a path-gated integration tier).
- Never raise an open-PR cap; raise priority. Order: P1 faults from the last 7 days (evidence on the issue; keep 1-2 hgl-ai slots), then delivery speed-up work, then the rest.
- Builds: non-gating builds go to macOS where the recipe has macOS steps; never build unchanged `main` as a baseline; one build per head, wait, don't resubmit; iterate with `--steps`.
- An idle seat with suitable work waiting is waste: assign it (tick step 5).
- Owner rules and approvals you hold only in inbox notes go into `docs/roles.md` or this runbook by PR within a day.

Architect and designer (owner, 2026-12-06):
- The architect (Claude Fable, hub account) keeps operations, slicing and scoping of the current workload, all sign-offs (spec/core, showpiece) and convergence calls. The designer (Claude Fable 5.2, account claude-hh-ggl; role architect in config until a designer role exists) takes only design and architecture items: design questions, reviews of existing architecture, and new-feature designs that become sliced issues for the farm. Never route general work, sign-offs or convergence calls to the designer.
- Designer spikes: the designer may ask the controller for implementor slots for spikes. Grant them within the open-PR caps and the normal seat and model rules. The spike PR follows the normal review path.
- Designer usage guard: before giving the designer a new item, read `hgl-ai usage show` for claude-hh-ggl. Give no new item when the Fable week is >= 50% (reserved for the architect fallback) or the all-models week is >= 75%, and tell the operator when either threshold is first crossed. A turn already started may finish.
- Fallback: when the architect's account is out of Fable, the architect moves to claude-hh-ggl automatically (config). Pause designer work while it is there, and tell the operator. Codex Astra xhigh is used only when both Claude accounts are out of Fable.
- Routing test: "what should this look like / is this architecture right / design feature X" goes to the designer. "How do we cut, sequence, sign off or converge the work in flight" goes to the architect. When unsure, send it to the architect.
