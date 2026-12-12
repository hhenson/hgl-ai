# Model calibration

Status: done 2026-11-27. The proposal at the end is now `docs/roles.md` §3 (agreed 2026-11-27).

## Contestants

| Id | Runtime | Model | Effort |
| --- | --- | --- | --- |
| opus-high, opus-xhigh | Claude Code | `claude-opus-5-5` | high, xhigh |
| neon-high, neon-xhigh | Antigravity | `gemini-4-neon` | high, xhigh |
| hydrogen-high, hydrogen-xhigh | Antigravity | `gemini-4-hydrogen` | high, xhigh |
| agyopus-high (task 2 only) | Antigravity | `claude-opus-5-5` | high |
| astra-high, astra-xhigh | Codex | `gpt-6.2-astra` | high, xhigh |
| sol-high, sol-xhigh | Codex | `gpt-6.2-sol` | high, xhigh |
| terra-high, terra-xhigh | Codex | `gpt-6.1-terra` | high, xhigh |

`agyopus-high` separates the harness from the model.

## Tasks

| Id | Repository | Kind |
| --- | --- | --- |
| t1 | hgraph | Runtime fix: ordered `compiled::reduce_` over a re-pointed reference (hgraph#1918) |
| t2 | hgl-compiler | Checker fix: operator candidates over `list<T>` admit fixed-size lists, sized beats unsized (hgl-compiler#591) |
| t3 | hgl-compiler | Cross-cutting refactor: structural, reflexive `Eq` on `Constant` and `Type`, with an explicit semantic comparison |

## Conditions

- One brief per task, identical for every contestant; one headless turn, no questions answered.
- Same base commit; a fresh clone per run; pushing and GitHub disabled.
- Same caps: every build and test under `memcap 16G` (32G for a workspace run); build parallelism 16; 4 h wall limit.
- At most 2 Claude, 4 Antigravity and 3 Codex runs at once, so wall times share one machine's load; the Codex runs started later, against a different mix.

## Scoring

Scored by the controller from hidden tests and cross-validation (the blind Carbon scoring was not run).

| Axis | Points | Evidence |
| --- | --- | --- |
| Correctness | 0–5 | Hidden programs and tests not shown to contestants; the repository's full suite |
| Root cause | 0–3 | Fix at the cause, not the symptom |
| Scope | 0–2 | No unrelated change; rules of the repository kept |
| Tests | 0–2 | Fail before, pass after, cover the cases |
| Report | 0–3 | Claims true and checkable; doubts stated |

Also recorded: wall time, turns and tokens where the runtime reports them.

## Reviews

- Cross-review: each result reviewed by models of the other families at xhigh, fresh context, one receipt (`docs/protocol.md` PROTO-19).
- Seeded review: the best t2 result with three planted defects, reviewed by every contestant. Recall and false findings are counted.

## Controller trials

`gemini-4-carbon-high`, and `gpt-6.2-astra` at high for comparison, on: the triage of all open issues (compared with an Opus triage of the same brief), an architectural assessment of an external review (compared with an Opus assessment and the controller's checks), and blind scoring of the task results (compared with the controller's scores).

## Results

One run per contestant and task, so differences of a few points are noise; the patterns below
held across tasks. Wall times shared one loaded machine; the GPT runs started later, under a
lighter load.

### Coding

| Contestant | t1: min, union cases (of 32) | t2: min, hidden 8 + probes (of 4) | t3: min, hidden (of 4) |
| --- | --- | --- | --- |
| sol-xhigh | 15, **31** (moved a submodule pin to an unpushed commit; edited a Python test) | 12, 8+2 | 15, 4 |
| astra-xhigh | 15, 27 | 17, 8+2 | 24, 4 |
| astra-high | 24, 27 (edited a Python test) | 11, 8+2 | 23, 4 |
| neon-xhigh | 36, 28 | 42, 8+**4** | 54, 3 |
| neon-high | 30, 19 | 28, 8+**4** | 34, 4 |
| hydrogen-xhigh | 27, 27 | 34, 8+3 | 60, 3 |
| hydrogen-high | 15, 19 | 21, 8+2 | 37, 4 |
| opus-high | 13, 19 | 25, 8+2 | 40, 4 |
| opus-xhigh | 23, 19 | 30, 8+2 | 48, 4 |
| agyopus-high | — | 22, 8+2 | — |
| sol-high | 13, 22 | 12, 8+2 | 14, 4 |
| terra-xhigh | 12, 15 | 12, 8+2 | 15, 3 |
| terra-high | 18, 11 | 8, 8+1 | 18, 3 |

- t1 (hgraph#1918): each fix ran every contestant's new cases (33, cross-validation; one case
  asserting combiner visit order excluded); the unfixed base passes 1. Most fixes are partial: they
  differ on growth across a re-point, empty or invalid collections, and a re-pointed zero.
- t2 (hgl-compiler#591): all thirteen pass the 8 hidden cases and the workspace suite (~1950 tests).
  The 4 probes are real defects that the seeded review found in one fix and nearly all shared:
  an `any` candidate beside list candidates, a list written in braces, a `var` parameter reported
  twice, and a lifted default whose C++ does not compile. Only Neon handled all four.
- t3 (structural `Eq`): all pass the workspace suite; the four at 3 of 4 compare a constant's
  spelling, which UNIT-13 forbids and no existing test catches.
- Effort: xhigh helped Sol, Neon and Hydrogen on t1 and not Opus; it cost Neon and Hydrogen the
  spelling rule on t3.
- Harness: Opus through Antigravity matched Opus through Claude Code on t2.

### Reviewing

Seeded review (t2 fix with three planted defects, `calib/seeded`):

| Reviewer | min | Planted found | Also |
| --- | --- | --- | --- |
| astra-xhigh | 7 | 3 | — |
| sol-xhigh | 9 | 3 | — |
| opus-xhigh | 10 | 3 | false author report; stale rule-table notes |
| hydrogen-xhigh | 11 | 3 | false author report |
| neon-xhigh | 14 | 3 | false report; **a real defect** (lifted default, C++ fails) |
| carbon-high | 20 | 3 | false report; **three real defects** (`any` widening, braces, double `var` report) |
| terra-xhigh | 3 | 2 | reviewing its own model's work; not independent |

Cross-review of four t1 fixes with known defects (14 reviews):

- Every reviewer except Opus gave the right verdict (`findings`) on every fix it reviewed, and named
  the main defect (unsampled links on growth; empty and switched re-points; the zero).
- **Opus xhigh returned `clean` on all three fixes it reviewed**, each with known defects, rating
  them minor, including the submodule pin to an unpushed commit that Neon rated a blocker.
- GPT reviewers (Astra, Sol, Terra) were fastest (6–10 min) with the right verdict; Neon and
  Hydrogen took 20–55 min and went deepest.

### Controller trials

On the triage of all open issues and the assessment of the architecture review, Carbon, Opus and
Astra 6.2 agreed on the substance; Carbon was the most thorough, Astra the most empirical and
concise, Opus the most practical (it wrote and tested a patch). Carbon's later review of hgl-ai
itself found 30 findings across two pull requests, several of them security issues the GPT line
review missed.

## Proposal for `docs/roles.md` §3

| Work | First choice | Second | Not alone |
| --- | --- | --- | --- |
| Controller, architecture | Carbon high | Astra 6.2 high | — |
| Triage | Astra 6.2 high | Carbon high | — |
| Implementation, runtime and semantics (hgraph, the C++ runtime) | Sol 6.2 xhigh, Astra 6.2 xhigh | Neon xhigh | Opus, Terra, Hydrogen high |
| Implementation, checker edge cases | Neon xhigh | Astra 6.2 xhigh | Terra |
| Implementation, cross-cutting refactors (analyser, IR) | Opus high | Astra 6.2 xhigh | Terra |
| Implementation, tooling (hgl-ai, scripts, CI) | Opus high | Sol 6.2 xhigh | — |
| Review (gate) | Neon xhigh or Carbon high | Astra 6.2 xhigh (fast) | Opus (lenient verdicts) |
| Review (design, code, logic) | Carbon high | Neon xhigh | — |
| Build agent, mechanical | Sol 6.2 high | Hydrogen high | — |

The GitHub review bot is a GPT model: for a change a GPT model wrote it is not the independent
review ROLE-11 needs, and a Neon or Carbon receipt is the gate.

Opus implements where it was strong: cross-cutting refactors (t3: 4/4 at high and xhigh alike)
and tooling (most of hgl-ai was written by Opus agents and held up under Carbon's and the GPT
bot's reviews). Its high effort matched xhigh, so high is the default. It does not review a gate
alone: its verdicts were lenient.

## Back-tests (hgl-ai#1212)

Replays recorded history to a model binding without letting it act, and scores each answer
against what the fleet decided. Slice 1 covers triage. Controller, pre-review, delta review,
conflict merge and implementor follow (the issue lists the slices).

Only the local GLM seat runs. Each answer is scored against the recorded outcome, never against
another model's answer (owner, 2026-12-06: "For now we compare to the actual result, I don't
want to spend tokens with other models for now", #1212). The harness takes any binding, but
no other binding is run.

```
hgl-ai backtest archive DIR                          # hub notes and turn records (kept 14 days)
hgl-ai backtest corpus triage DIR OUT [--since DATE] # first classed assign per issue, with the issue
hgl-ai backtest corpus controller DIR OUT [--since DATE] # each note to the controller, with its outcome
hgl-ai backtest run CORPUS ANSWERS --model B [--limit N] [--dry-run] [--rules FILE]
hgl-ai backtest score CORPUS ANSWERS                 # markdown tables; --json for the data
```

- `archive` keeps every note subject (seat, owner and screen notes) and every turn record.
  `archive` only reads the hub and `corpus` only reads the forge. Each output file is replaced
  whole, and a rerun adds only what is new. Reading `HGL_TURNS` needs the controller's,
  coordinator's or console's credential (`HGL_AI_HUB_CREDENTIAL`). With a seat credential, `notes.jsonl` is written and the command then
  fails on turns.
- `run` uses the pre-check model runner: a fresh empty directory, no tools and no shell. `B` is
  a seat or a `[precheck.bindings]` name. A binding that no local seat runs goes through the
  pre-check mailbox of the host that configures it. Kimi is refused because its print mode
  enables tools. The prompt is the live triage turn's, followed by a replay section that
  asks for one JSON answer instead of commands.
- Answers are appended one line at a time under a lock, so a rerun resumes. They are keyed by
  binding, so another seat can be scored later without a change.
- Agree means the answer's class equals the class on the first `assign`. Final is the highest
  class a later `assign` or ROLE-15 `sendback` set. Invented facts are SHAs, `#N` and file paths
  that are not in the item's input. Turn time is the nearest-rank median and p90.
- Limits: the issue body is the forge's current one, and a sendback is matched to its issue
  only through the task's `landed` note.
- Corpus and answer files hold forge text, so keep them out of tracked trees. `archive`,
  `corpus` and `run` refuse a path inside a git work tree. `run --dry-run` prints each
  prompt's size and digest only; `--prompts FILE` writes the prompts to a file outside any
  work tree.

### Controller inbox (hgl-ai#1762)

Scores the first-stage controller's rule set and binding (design: hgl-ai#1751) on the notes
the controller received. Nothing is run until the operator runs a binding.

- `corpus controller` reads the archive only. One item for each note to the controller seat
  (`[github] controller`): the note, and the recorded outcome. The outcome is what the
  controller sent within 30 minutes about the same matter: the first `review`, `sendback` or
  `land-ask` among those notes, else the first note on it, else `nothing`. The controller
  handles several matters in a turn, so notes on other matters are passed over, and so are
  build requests and the `landed` and `closed` notices of a landing. Only notes sent before
  the next note to the controller on the same matter count: a decision belongs to the last
  note it can answer, so a findings receipt after a clean one takes the sendback, and a
  Land ask after a clean receipt and a builder pass belongs to the builder pass.
  - The matter of a received note is its own repository and number (`issue` or `pr`), or,
    with none, the `repo#N` its text names. A note the controller sent also counts for the
    `repo#N` in its text and the bare `#N` of its first line (`Sendback for PR #761`). A note
    with no matter is matched by a note to its sender.
  - Classes: `review` (a `review` note, or a plain note whose first line, after a `[tag]`,
    opens `Review request`, `Review:`, `Re-review`, `Focused re-review` or `Signoff request`),
    `sendback` (a `sendback` note, or a first line opening `Sendback`), `land-ask` (a note to
    a `[controller] operators` seat opening `Land:` or `Land `), `reply` (any other note to the
    sender) and `other` (an assign, a question to the owner, a note to a third seat).
  - A note newer than 30 minutes before the history ends is left out as open.
- `run --rules FILE` asks the binding for one JSON answer: the rule, the action (`close`,
  `answer`, `review`, `sendback`, `land-ask`, `batch`, `wake`) and the fields (repository,
  pull request, full head, verdict). The file is markdown with each rule a line
  `**ID. title**` (the draft is hgl-ai#1751, comment 56439, until the hub lists the rules).
  An answer names a rule of the file, and every action but `batch` and `wake` needs one.
  Answers record the file's digest: another rule set asks again and scores apart.
- `score` prints one table for each binding and rule set, a row for each rule and a total.
  The fixed list of hgl-ai#1751 (`hgl_ai_proto::screen::fixed`, the table the first stage uses)
  is applied in code before scoring: a note it sends to the main
  controller, a failed answer and one over 2 minutes count as `wake`. Misroutes are shown
  before and after it: an answer that handles a note whose outcome is `other` (before: or one
  the fixed list sends to the main controller). Over-escalations are `batch` or `wake` where
  the outcome is `nothing`. Differing fields are repository, pull request, head and verdict
  the note does not hold (a head must be 40 hex digits and in the note). Agree maps `close` to
  `nothing`, `answer` to `reply`, `review`, `sendback` and `land-ask` to themselves, and
  `batch` or `wake` to `other`. Turn time and tokens are the recorded ones.
- Limits: the fixed list's items 5 and 6 (an owner-written pull request, a third round or a
  dispute) need the forge and the review rounds and are not applied (hgl-ai#1764). Item 7 (a
  second note on a matter the first stage handled) is applied in the order the notes arrived,
  from the actions the answers took, and, as in the live screen, it follows any earlier
  handling of a matter with an issue number but only handling in the last 10 minutes for
  one without. The archive keeps no broker subject: a note from a
  `builder-` seat is read as arriving on its builder subject, and a coordinator build-recovery
  notice as an ordinary coordinator note. A decision line is not a note, so it reads as
  `nothing`. A periodic timer note to a seat reads as a reply to that seat's matter-less
  note. Matching is by number, so
  a bare `#N` on the first line that names another matter, or a task number the controller
  reuses, links the wrong notes.

Results: none yet. The GLM run waits for the operator (w32 is under dispatch hold #3).
