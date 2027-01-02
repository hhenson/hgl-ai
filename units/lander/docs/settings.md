### Settings

#### Who can change a setting

Live means an operator can change the value through `rules set`. The installer
writes the service file. Reloading it without a restart still needs an administrator.

| Setting | Access | Reason |
| --- | --- | --- |
| `figures.batch` | live | `lander.batch.REPO`, when a new train forms |
| `figures.review_search_limit` | live | `coordinator.review_search_limit` |
| `figures.recipe_min_others`, `figures.recipe_max_trains`, `recipe_wait.REPO.*` | live | `lander.recipe_wait.REPO` |
| `figures.not_ready_seconds`, `figures.repository_rounds`, `figures.train_reads`, `wait_labels` | needs an administrator | no security reason, so a fault (#8823) |
| all other `figures.*` | live | `lander.figures` |
| `gate.stop_on_failure`, `wide.*`, `hold_labels` | live | `lander.gate.REPO`, `lander.wide.REPO`, `lander.hold_labels.REPO` |
| `write_v5` | live | `lander.write_version_five.REPO` |
| `write_scoped` | live | `lander.write_scoped` |
| `compile_ahead.REPO.*`, `train_repositories` | live here, needs an administrator until #8188 | `lander.compile_ahead.REPO` and `lander.train_repositories.REPO` are read, but Rules publishes no change of them before it asks this service |
| `group_proof.REPO` | needs an administrator | read only by the [check of landing rules](check-rules.md) before #8822 |
| `write_v9_repositories`, `judge_repository` | needs an administrator | have to match the protected settings of the receiver and the builder |
| `hub.url`, `hub.credential` | needs an administrator | select the trusted hub and service identity at startup |
| `landing`, `full_name` | needs an administrator | select the trusted destination file and forge identity for risk evidence |
| `forge.url`, `forge.credential`, `mirror.url`, `mirror.credential` | needs an administrator | control where authenticated Git operations go and which secret they use |
| `checks` | needs an administrator | selects an executable run with service rights |

#### Service defaults

The following keys belong to `[lander]` in the host's settings file.

| Key | Default | |
| --- | --- | --- |
| `hub` | | URL and credential |
| `landing` | | path of the landing file, read again at each use |
| `full_name` | | `OWNER/{repo}`: the full name on the forge, which the risk evidence must match |
| `forge`, `mirror` | | URL with `{repo}`, refused with a password or an HTTP user in it; `credential`: a 0600 file with the Authorization value |
| `checks` | | absolute path of the installed `hgl-ai-checks`. Without it `kit` and `contracts` have no gate |
| `write_v5` | false | enable [flow landing marks](flow-landings.md#recovering-flow-landings) for destinations with a land step |
| `write_scoped` | false | write [scoped landing marks](flow-landings.md#scoped-landing-marks) for the other destinations |
| `write_v9_repositories` | [] | repositories where `write_scoped` also covers a [repository group of one](flow-landings.md#scoped-landing-marks). Only once the receiver lists them too |
| `hold_labels` | `["hold", "freeze"]` | labels that block a pull request when `no-hold` is required. Only with `write_v5` may the list be empty. An empty list cannot prove `no-hold` anywhere. Blank entries are invalid |
| `wait_labels` | [] | labels that only keep a new gate from starting, where `no-hold` is required. A gate that [has begun](trains.md#a-member-that-changes-7897) goes on, and its work lands. Take such a label out of `hold_labels`, also out of `lander.hold_labels.<repo>` in the rules, as a label in both is a hold. Blank entries are invalid |
| `gate.stop_on_failure` | true | end sibling builds and tests when a gate build or test fails. Set to false for all results |
| `wide.at_once` | 1 | how many `kit/` and `contracts/` landings may have a gate or land [at once](gates-ahead.md#wide-landings). With 0 new ones wait |
| `wide.hours` | `"00:00-24:00"` | UTC hours `HH:MM-HH:MM` (may wrap midnight) when new `kit/` and `contracts/` gates [may begin](gates-ahead.md#wide-landings) |
| `figures.lease_seconds` | 120 | repository lease. A change takes a new lease at the next look |
| `figures.lease_refreshes` | 3 | looks within one lease, at least 2 |
| `figures.lease_retries` | 1 | new leases tried for one ask after a lost one |
| `figures.not_ready_seconds` | 900 | seconds of unchanged stale evidence or a missing or low PR tier before the landing health check warns. Must be positive. The wait starts again after a restart or a change of reason. |
| `figures.recheck_seconds` | 60 | longest wait before another look, within the share above |
| `figures.refusal_retry_seconds` | 3 | wait after a refused push, once fenced and settled |
| `figures.retry_seconds` | 30 | wait after other errors |
| `figures.ask_seconds` | 30 | wait for a gate request reply. A cancellation that has no reply by then is sent again at the host's next sign of life, and holds up nothing |
| `figures.repository_rounds` | 4 | maximum concurrent repository rounds, at least 1. Set in the host file only. Reducing it lets active rounds finish. Idle repositories and those waiting for a lease use no place. |
| `figures.gates_ahead` | 6 | how many asks have a gate under way [at once](gates-ahead.md#gates-ahead), at least 1. With 1 only the first in line, and those that no builder took before. The builder's own limits say what runs |
| `train_repositories` | [] | opt-in for repository trains with the sole `repository` target and for unit trains with named gate targets, including a single named unit. Unit trains require the coordinated Forge receiver switch described under [shared trains](trains.md#shared-trains-6010) |
| `compile_ahead.REPO.at_once` | 1 | concurrent positions when the [table](trains-compile.md) exists. Without a table or a rule nothing compiles ahead. Zero holds new compiles, and the train waits |
| `compile_ahead.REPO.length` | 16 | maximum positions, capped by batch |
| `compile_ahead.REPO.keep_seconds` | 21600 | pack retention, 1 to 86400 |
| `compile_ahead.REPO.timeout_seconds` | 3600 | deadline for a missing builder or incomplete compile, at least 1 |
| `compile_ahead.REPO.checks` | false | include built-in checks |
| `recipe_wait.REPO.min_others` | `figures.recipe_min_others` | repository minimum for passing a recipe edit |
| `recipe_wait.REPO.max_trains` | `figures.recipe_max_trains` | repository limit on trains passing a recipe edit |
| `group_proof.<repo>` | `full` | `full` or `compile`: the group proof that [the check of landing rules](check-rules.md) takes where no rule sets one. Until #8822 each group still has its full gate, whatever it says |
| `judge_repository` | none | exact repository name for which the builder generates the built-in `checks-*` steps itself and falls back to reviewed plans for missing units, aligned with the builder and `[receiver].judge_repository`. Elsewhere `compile_ahead.<repo>.checks` is refused |
| `figures.train_reads` | 4 | maximum simultaneous pull reads per repository during train formation. Use 1 for serial reads |
| `figures.batch` | 16 | maximum members in a new train. 0 pauses new shared trains of either kind and drains issued work and prior pushes. Individual gates under way can finish |
| `figures.trains` | 4 | concurrent shared gates across selected repositories. 0 holds fresh trains |
| `figures.recipe_min_others` | 4 | minimum other ready changes that can pass a root recipe edit. Set `recipe_wait.<repo>.min_others` for one repository |
| `figures.recipe_max_trains` | 2 | maximum trains that can land ahead of a root recipe edit. Set `recipe_wait.<repo>.max_trains` for one repository. 0 gives the edit its turn immediately |
| `figures.red_builds` | 24 | extra builds (probes, repeats, and one for each change that goes back without a probe) that [a red train](trains-red.md#a-red-train) may cost on one `main`. What does not fit is not sent, and the train waits for a person. 0 sends no change back |
| `figures.train_recheck_seconds` | 180 | wait after a train lands for its remaining members to qualify on the new main. 0 forms the next gate immediately |
| `figures.stack_ahead` | 0 | on how many changes ahead of it a gate [may stand](gate.md#a-gate-on-top-of-those-ahead). With 0 on none |
| `figures.risk_seconds` | 60 | wait for the forge to read the risk again, never past the lease; also how long a finished train gate stays for it |
| `figures.git_seconds` | 60 | limit of one Git command |
| `figures.override_wait_seconds` | 5 | how long an override that merges keeps the lander from other requests and events, below 300 |
| `figures.override_judge_seconds` | 60 | limit of one judgement of such an override. Each of its tries has its own |
| `figures.override_late_seconds` | 600 | how long its answer is kept in memory for the kit to ask again, at least 60. The time that the lander waits for other overrides does not count. An older one goes when another is kept |
| `figures.override_merge_tries` | 3 | judgement-and-push attempts one `override merge` makes, at least 1 |
| `figures.attempts_counted` | 20 | how many first attempts of a repository are counted. With their reasons they take at most half of the hub's limit for a document: this times (6 x `attempts_reason_chars` + 512) bytes |
| `figures.attempts_reason_chars` | 200 | characters kept of the forge's reason for refusing one of them |
| `figures.attempts_hub_percent` | 10 | more hub refusals than this share of them is a warning |
| `figures.overdue_seconds` | 1800 | age at which `pending` calls an ask overdue |
| `figures.override_request_seconds` | 300 | how long the command `override` waits for its answer |
| `figures.review_search_limit` | 100000 | stage assignments the review judge tries on one path, 1 to 10000000. Past it the review is `missing` and the line names the limit. Host fallback for the shared review search limit. Keep both host fallback values aligned |
| `figures.review_value_bytes` | 128 | bytes of a seat, model or other value, or a list of them, in the judge's text, 16 to 16384 |
| `figures.review_reason_bytes` | 256 | bytes of one reason in the judge's text, 16 to 16384 |
| `figures.policy_id_bytes` | 80 | bytes of an id quoted from review rows that are refused, 16 to 16384 |
| `figures.policy_error_bytes` | 512 | bytes of the decoder's error for review rows it cannot read, 16 to 16384 |
| `figures.page_bytes` | 131072 | size of an evidence page (live or rebuilt) and of a `queue-renew` plan page, up to the hub's limit for a document |
| `figures.decision_recovery_tries` | 3 | attempts per writer decision upgrade, including the first, at least 1 |
| `figures.evidence_head_pages` | 16 | pages named inline in `doc.lander.evidence` before they move into the index, at least 1 |
| `figures.evidence_batch` | 1 | maximum consecutive EVT places saved per delivery, at least 1. Larger values read ahead up to the next page boundary. Each delivery still gets its own acknowledgement after publication. |
| `figures.evidence_page_cache` | 32 | completed evidence pages kept in memory. Concurrent readers share a pending read even at zero. For unnumbered facts, each repository also keeps the newest 8 MiB of JSON text (about 70 MiB in memory). Each selection reads older facts again. |
| `figures.evidence_index_rows` | 256 | rows or child references per `doc.lander.evidence.index.<id>` document, 2 to 2048 |
| `figures.evidence_index_cache` | 64 | read evidence index documents kept in memory |
| `figures.evidence_missing_ranges` | 4096 | missing ranges kept when rebuilding `doc.lander.evidence` before merging the oldest, at least 1. With `evidence_head_pages` they fit in half a hub document |
| `figures.dispatch_compact_batch` | 32 | spent requests, fences and drops, of each, moved out of `doc.lander.dispatch.<repo>` on each save, at least 1 |
| `figures.renew_listed_bytes` | 262144 | bytes of dropped-part lines kept in a private `queue-renew` plan, at least 1 |
| `figures.renew_listed_line_chars` | 1024 | characters kept of one line in a private `queue-renew` plan before cutting, at least 256 |
| `figures.receiver_error_chars` | 100 | characters kept of a forge receiver error in a `queue-renew` diagnostic, at least 1 |

The service reloads the file and keeps the last good settings on error. The
health check `settings` shows the figures, wide settings, hold and wait labels in force and the length of each held
lease. `hub` needs a restart. The commands `pending` and `override` read `figures` at each
run. They have no last good value: with a bad one they go by the defaults and say so.

The two `figures.review_*_bytes` and the two `figures.policy_*_bytes` bound only the text
shown. For refused review rows a `policy_*_bytes` figure cuts before `review_reason_bytes`.
A status line has at most 512 characters, whatever these allow.

### Live rules

The service reads `doc.rules.v2` at the next look. The `settings` health check
shows effective service figures, `operating_rules` shows effective policy for
repositories with overrides, and `batch` shows the separate batch overrides.
The commands read the figures once per invocation where they use them.

- `lander.figures` overlays the host figures for the whole service. Missing
  fields inherit the host file and then the defaults above. The contract has
  no service-wide keys for `recipe_min_others` or `recipe_max_trains`.
  Use `lander.recipe_wait.<repo>` for recipe waits.
- `coordinator.review_search_limit` sets the search budget for both judges.
  If absent, the lander uses `[lander.figures].review_search_limit` from its
  host file, then 100000.
- `lander.wide.<repo>`, `lander.recipe_wait.<repo>` and `lander.gate.<repo>`
  overlay individual fields. `lander.hold_labels.<repo>` replaces the list.
  An empty list requires effective `lander.write_version_five.<repo>` and
  cannot prove `no-hold`. Removing a rule restores inheritance.
- `lander.compile_ahead.<repo>` is a whole entry, which replaces the table of
  the file, or `off`. `off` ends what is being [built ahead](trains-compile.md),
  and the group goes on with one build. An entry needs the train.
- `lander.write_scoped` replaces the file's switch for the whole service.
- `lander.write_version_five.<repo>` and `lander.train_repositories.<repo>`
  select how the lander proposes an attempt. The Forge receiver independently
  authorizes the destination, checks unit-train admission and verifies the
  proposed protocol and evidence. Coordinate changes with the receiver and
  the flow-mark rollout. The service also checks inherited settings, including
  train membership for a compile-ahead entry. The lander can read
  published overrides of train membership and compile ahead. Publishing a
  change or removal requires the validating rules writer, which asks this service by
  [`req.lander.check-rules.v1`](check-rules.md).
- `lander.batch.<repo>` still overrides the host's `figures.batch`. A rule of
  zero holds new work while preserving gate membership already saved.

Invalid operating rules keep the last good settings, with the reason in
health. A command uses its host figures if it cannot read valid rule figures.
