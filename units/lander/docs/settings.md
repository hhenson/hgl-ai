### Settings

#### Who can change a setting

Live means an operator can change the value through `rules set`. The installer
writes the service file. Reloading it without a restart still needs an administrator.

| Setting | Access | Reason |
| --- | --- | --- |
| `figures.batch` | live | `lander.batch.REPO` overrides the file when forming a new train |
| `hub.url`, `hub.credential` | needs an administrator | select the trusted hub and service identity at startup |
| `landing`, `full_name` | needs an administrator | select the trusted destination file and forge identity for risk evidence |
| `forge.url`, `forge.credential`, `mirror.url`, `mirror.credential` | needs an administrator | control where authenticated Git operations go and which secret they use |
| `checks` | needs an administrator | selects an executable run with service rights |
| `compile_ahead.REPO.*`, `write_scoped` | needs an administrator | file only, tracked in #7597 |
| `write_v5`, `train_repositories`, `hold_labels` | needs an administrator | file only, coordinate changes with the receiver and policy readers (#7598) |
| `gate.stop_on_failure`, `wide.*`, `recipe_wait.REPO.*`, all other `figures.*` below | needs an administrator | file only, no security reason (#7598) |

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
| `hold_labels` | `["hold", "freeze"]` | labels that block a pull request when `no-hold` is required. Only with `write_v5` may the list be empty. An empty list cannot prove `no-hold` anywhere. Blank entries are invalid |
| `gate.stop_on_failure` | true | end sibling builds and tests when a gate build or test fails. Set to false for all results |
| `wide.at_once` | 1 | how many `kit/` and `contracts/` landings may have a gate or land [at once](gates-ahead.md#wide-landings). With 0 new ones wait |
| `wide.hours` | `"00:00-24:00"` | UTC hours `HH:MM-HH:MM` (may wrap midnight) when new `kit/` and `contracts/` gates [may begin](gates-ahead.md#wide-landings) |
| `figures.lease_seconds` | 120 | repository lease. A change takes a new lease at the next look |
| `figures.lease_refreshes` | 3 | looks within one lease, at least 2 |
| `figures.lease_retries` | 1 | new leases tried for one ask after a lost one |
| `figures.recheck_seconds` | 60 | longest wait before another look, within the share above |
| `figures.refusal_retry_seconds` | 3 | wait after a refused push, once fenced and settled |
| `figures.retry_seconds` | 30 | wait after other errors |
| `figures.ask_seconds` | 30 | wait for a gate request or cancellation reply |
| `figures.gates_ahead` | 6 | how many asks have a gate under way [at once](gates-ahead.md#gates-ahead), at least 1. With 1 only the first in line, and those that no builder took before. The builder's own limits say what runs |
| `train_repositories` | [] | opt-in for repository trains with the sole `repository` target and for unit trains with named gate targets, including a single named unit. Unit trains require the coordinated Forge receiver switch described under [shared trains](trains.md#shared-trains-6010) |
| `compile_ahead.REPO.at_once` | 1 | concurrent positions when the [table](trains-compile.md) exists. No table disables compiling ahead. Zero holds new compiles |
| `compile_ahead.REPO.length` | 16 | maximum positions, capped by batch |
| `compile_ahead.REPO.keep_seconds` | 21600 | pack retention, 1 to 86400 |
| `compile_ahead.REPO.timeout_seconds` | 3600 | deadline for a missing builder or incomplete compile, at least 1 |
| `compile_ahead.REPO.checks` | false | include built-in checks |
| `recipe_wait.REPO.min_others` | `figures.recipe_min_others` | repository minimum for passing a recipe edit |
| `recipe_wait.REPO.max_trains` | `figures.recipe_max_trains` | repository limit on trains passing a recipe edit |
| `figures.batch` | 16 | maximum members in a new train. 0 pauses new shared trains of either kind and drains issued work and prior pushes. Individual gates under way can finish |
| `figures.trains` | 4 | concurrent shared gates across selected repositories. 0 holds fresh trains |
| `figures.recipe_min_others` | 4 | minimum other ready changes that can pass a root recipe edit. Set `recipe_wait.<repo>.min_others` for one repository |
| `figures.recipe_max_trains` | 2 | maximum trains that can land ahead of a root recipe edit. Set `recipe_wait.<repo>.max_trains` for one repository. 0 gives the edit its turn immediately |
| `figures.red_builds` | 24 | extra builds that [a red train](trains-red.md#a-red-train) may cost on one `main`. What does not fit is not sent, and the train waits for a person. 0 sends no change back |
| `figures.train_recheck_seconds` | 180 | wait after a train lands for its remaining members to qualify on the new main. 0 forms the next gate immediately |
| `figures.stack_ahead` | 0 | on how many changes ahead of it a gate [may stand](gate.md#a-gate-on-top-of-those-ahead). With 0 on none |
| `figures.risk_seconds` | 60 | wait for the forge to read the risk again, never past the lease |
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
| `figures.review_search_limit` | 100000 | stage assignments the review judge tries on one path, 1 to 10000000. Past it the review is `missing` and the line names the limit. A change counts from the next look. Keep it the same as `review_search_limit` in `[coordinator.tuning]`: a path that one judge proves within its limit can be missing in the other |
| `figures.review_value_bytes` | 128 | bytes of a seat, model or other value, or a list of them, in the judge's text, 16 to 16384 |
| `figures.review_reason_bytes` | 256 | bytes of one reason in the judge's text, 16 to 16384 |
| `figures.policy_id_bytes` | 80 | bytes of an id quoted from review rows that are refused, 16 to 16384 |
| `figures.policy_error_bytes` | 512 | bytes of the decoder's error for review rows it cannot read, 16 to 16384 |
| `figures.page_bytes` | 131072 | size of an evidence page (live or rebuilt) and of a `queue-renew` plan page, up to the hub's limit for a document |
| `figures.decision_recovery_tries` | 3 | attempts per writer decision upgrade, including the first, at least 1 |
| `figures.evidence_head_pages` | 16 | pages named inline in `doc.lander.evidence` before they move into the index, at least 1 |
| `figures.evidence_page_cache` | 32 | read evidence pages kept in memory |
| `figures.evidence_index_rows` | 256 | rows or child references per `doc.lander.evidence.index.<id>` document, 2 to 2048 |
| `figures.evidence_index_cache` | 64 | read evidence index documents kept in memory |
| `figures.evidence_missing_ranges` | 4096 | missing ranges kept when rebuilding `doc.lander.evidence` before merging the oldest, at least 1. With `evidence_head_pages` they fit in half a hub document |
| `figures.dispatch_compact_batch` | 32 | spent requests, fences and drops, of each, moved out of `doc.lander.dispatch.<repo>` on each save, at least 1 |
| `figures.renew_listed_bytes` | 262144 | bytes of dropped-part lines kept in a private `queue-renew` plan, at least 1 |
| `figures.renew_listed_line_chars` | 1024 | characters kept of one line in a private `queue-renew` plan before cutting, at least 256 |
| `figures.receiver_error_chars` | 100 | characters kept of a forge receiver error in a `queue-renew` diagnostic, at least 1 |

The service reloads the file and keeps the last good settings on error. The
health check `settings` shows the figures, wide settings and hold labels in force and the length of each held
lease. `hub` needs a restart. The commands `pending` and `override` read `figures` at each
run. They have no last good value: with a bad one they go by the defaults and say so.

The two `figures.review_*_bytes` and the two `figures.policy_*_bytes` bound only the text
shown. For refused review rows a `policy_*_bytes` figure cuts before `review_reason_bytes`.
A status line has at most 512 characters, whatever these allow.
