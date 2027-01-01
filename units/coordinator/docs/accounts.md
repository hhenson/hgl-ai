# The state of each account and live figures

## The state of each account

`doc.coordinator.accounts` says for each account of the rules, and each model
that the mix offers on it, whether it gets work now, and if not why and until
when (#3904). Its contract has the fields, the words and their order.
`Pool::standing` (`src/standing.rs`) gives all that stands against a model on an
account: a sign-out, the hold, the limits and the usage. The picker refuses
where it gives anything, and the document states what ends last of it.

A guard's limit of scope `all` counts for every model of its login, and one of a
narrower scope for the guard's `model` alone (#6621). So the lowest stop of
scope `all` holds the whole account. A model with a guard of its own keeps to
that one's `max_age_s`, and one without takes that of the guards whose `all`
limit it is under.

A watcher (`src/accounts.rs`, by the loop in `src/watcher.rs`) writes the document beside the decisions, and only
when it says something else. It looks when the rules, a reading, a seat's
bindings, the pool, the list of sign-outs and spent turns or that of open binds
(`doc.coordinator.binds`) change, and takes the seats and the readings from the sets that
the messages use. It also looks
when time alone does: a reset, the start or end of a reservation, a hold's end,
or a reading that passes a guard's `max_age_s`. A look that fails is logged and
tried again after `accounts_look_seconds`, and neither stops the unit nor holds
up a decision.

- A limit that the vendor names with no window (`limit_reached`) is the spent
  window that the reading shows. If it shows none, no end is known.
- A model without a family is `off`: the picker takes it for nothing.
- A limit that control seats hold whole is `off`. One that a task's own workers
  hold is `full` here, since another task can get the place.
- An account on a host whose bridge gave no answer to a bind is `hold`, with no
  `until`: the picker gives it no new task. The detail names the host, as the
  health check `open-binds` does. A task that is listed for that host can still
  ask it again.
- `signed-out` is a login whose newest `evt.bridge.account` says so (#3917). It
  has no `until`: a person must sign in.

`hgl-ai coordinator accounts [--family FAMILY] [--available|--blocked] [--json]`
reads `doc.coordinator.accounts` (and `doc.rules.rules` for each offered model's
family) and prints a table of each account's family, host, state (`available` or
`blocked`), seats (`used/limit` or `used`), and reason, or structured JSON under
`--json` (#5495). It connects through the turn's relay where set, else `[coordinator.hub]`
or `[hub]` of the host file. Duplicate flags (including `--json` and `--host-file`)
and `--request` are rejected as usage errors before reading files, standard input, or
the hub. When `doc.coordinator.accounts` has not been published yet, it reports that
clearly and returns `{"at": null, "accounts": []}` under `--json`. `--family` reports
an error when `doc.rules.rules` cannot be read. Untrusted text and decode errors are
redacted and escaped with `redact::line`.

### Where each standing role serves

A standing role (controller, architect, designer, triage or any later one) has an ordered
list of places in its row of the rules: the row's own `account`, `model` and `effort`, and
then its `then` (#7216). The coordinator chooses the one that serves, by one rule for every
role with a v3 row, and by the figures and stops that hold a worker. The rule is in
`contracts/README.md`, "The places of a standing role", and in `src/place.rs`.

A watcher (`watch_places` in `src/place/serve.rs`, by the loop in `src/watcher.rs`) writes
`doc.coordinator.place.<seat>`. It looks when what `doc.coordinator.accounts` goes by
changes, when time alone changes it, and when a place is written. It needs the account of
no role, so it moves the controller while that cannot run.

| When | The role |
| --- | --- |
| A window has `standing.leave_pct` (5) or less of its stop left | goes to the first place with room and more than that left, else serves on |
| The place is spent, at its stop, signed out, held, reserved or over its limit | goes to the first such place, else to the first with room |
| No place has room | waits. The document and the event name the place that has room first and the time |
| An earlier place has room and `standing.return_pct` (20) left in each window | goes back, unless the controller asked for the place where it is |

- Both margins are settings of the rules. Between them nothing moves.
- The document names the place of the next turn. The coordinator stops no turn and sends no
  waiting note again: a note is addressed to the role, and the bridge of the new place
  takes it. That the bridge reads the document is its own part.
- A reading that is missing or too old is no room to go to, and no reason to leave. A role
  that is pinned waits for one.
- A pin or the controller's ask is one write, also where the rule had a move to make: no
  bridge sees a place in between. A pin to a place with no room, or with no reading, waits,
  also where the role is already. Where the account of that place has another host by then, the
  write follows it too, with the cause `rules`.
- A document that newer rules decided is not judged by older ones. They are read again.
- Each role counts in the limits of `accounts` where it serves, also for the workers. Its
  own place is not counted against it.
- Of the holds, one on the account or its host takes the room. Any other holds the role at
  each of its places, so it moves nothing.
- Each move, each wait and each end of a wait is one `evt.coordinator.place` and, but for
  the controller's own, one `note.place` to the controller. `untold` in the document names
  those that may not be out yet. After a restart they are looked up by their IDs, also of a role whose row is gone. Without one controller in
  the rules its note stays owed, and the role does not move until it is out.
- A list with a fault (an account or a model with no row, a place that stands twice) holds
  up its own role alone, where it is. The log names it.

`hgl-ai coordinator why --seat SEAT [--json]` shows where a role serves and why, its wait
and its pin, with the document's revision. No contract has its JSON yet: it is
`{"revision", "place"}`, where `place` is the document.

The operator pins a role to one of its places, with room or without, and releases it
(`override.coordinator.v3`, `src/place/asks.rs`):

    hgl-ai coordinator override pin-seat SEAT --account ACCOUNT --model MODEL --reason TEXT
    hgl-ai coordinator override release-seat SEAT --at REVISION --reason TEXT

`REVISION` is the one that `why --seat` shows. A release for another is refused, so a late
one cannot end a newer pin. While the outcome of either is not known the kit asks again, and
no refusal is given for it. The controller asks for a place by `req.coordinator.move`. Its
answer is kept in `doc.coordinator.move.<id>`, so the same request moves the role once. It too gets no answer while its outcome is not known.

## Live figures

`[coordinator.tuning]` of the host file. Every key is optional.

| Key | Default | Range | What it bounds |
| --- | --- | --- | --- |
| `history_reads` | 64 | 1 to 1024 | EVT places asked for at once while history is read |
| `review_search_limit` | 100000 | 1 to 10000000 | Stage assignments the judge tries on one path. Past it the review is escalated, and the reason names the limit |
| `round_evidence_bytes` | 1200 | 64 to 1200 | Evidence of one finding kept for a later round's note. `note.review.v2` allows no more |
| `escalation_bytes` | 1024 | 64 to 16384 | Reason in an escalation's decision and note, or in the wait of a pin update's send-back |
| `review_value_bytes` | 128 | 16 to 16384 | A seat, model or other value, or a list of them, in the judge's text |
| `review_reason_bytes` | 256 | 16 to 16384 | One reason in the judge's text, such as a refused proof or a path's miss |
| `policy_id_bytes` | 80 | 16 to 16384 | An id quoted from review rows that are refused |
| `policy_error_bytes` | 512 | 16 to 16384 | The decoder's error for review rows it cannot read |
| `sendback_evidence_bytes` | 16384 | 64 to 65536 | One review's evidence, or its limitations, in a send-back's note, the author's text in a review's, and one receipt's findings in the review of a landed head |
| `contract_rounds` | 4 | 0 to 1024 | Author correction rounds per pull request for each of the designer’s read and the architect’s sign-off |
| `sendback_note_bytes` | 262144 | 4096 to 1000000 | The send-back evidence budget in encoded bytes. Designer or architect feedback can extend it within the note limit. What is cut stays named by its EVT place |
| `lander_text_bytes` | 1024 | 64 to 16384 | The text kept from a lander's answer, such as a failed gate's line, a line or a path of the forge's refusal of a Ready, and each text of a worker's report to the controller |
| `land_ask_seconds` | 30 | 1 to 3600 | Seconds to wait for the lander's reply to one land request |
| `land_valid_seconds` | 1209600 | 86401 to 31536000 | Seconds for which the lander can take one land request, from each time it is sent. Longer than the day for which the hub takes a repeat for sent already, so that a later try is a new message |
| `land_retry_seconds` | 300 | 1 to 86400 | Seconds until a land request that waits for the lander is tried again. No other land request goes out while one has had no answer for less than this. A new value counts from the next wait |
| `not_run_tries` | 3 | 0 to 20 | How often work that was not run is asked for again before the controller is told, where the rules have no `stall_limits.not_run_tries`. The wait is the rules' or `not_run_wait_seconds` (see ["Work that was not run"](not-run.md#work-that-was-not-run)) |
| `failed_turn_tries` | 3 | 0 to 20 | How often in a row a worker's failed turn is run again before the controller is told (see ["A turn that failed"](not-run.md#a-turn-that-failed)) |
| `accounts_look_seconds` | 5 | 1 to 3600 | Seconds from one look at the accounts' state to the next, at least (see "The state of each account"), and the same for the free places and the places of the standing roles |
| `account_wait_seconds` | 1800 | 60 to 604800 | Seconds that an implementor's note may still wait for its spent account. Where the stated end is further off, the worker goes to an account with room |
| `refill_files` | 200 | 0 to 10000 | Paths of one task in hand that a request for more work names, at most (see ["Asking triage for more work"](expected.md#asking-triage-for-more-work)) |
| `forge_conflicts` | 0 | 0 to 1 | 1: the forge's word that a head does not merge sends it back by itself. Only with an adaptor that says so after the forge's check alone (see ["Send-backs"](sendbacks.md#send-backs)) |
| `seat_repeat_s` | 300 | 0 to 86400 | Seconds for which a reviewer's stated state stands for each repeat of it, by the events' own times. The next repeat routes the task again; 0 lets each one (see ["A seat's state that comes again"](contract-read.md#a-seats-state-that-comes-again)) |
| `document_reads` | 64 | 1 to 1024 | Documents asked for at once |
| `not_run_wait_seconds` | 60 | 1 to 86400 | Seconds before work that was not run is first asked for again, where the rules have no `stall_limits.not_run_wait` (see ["Work that was not run"](not-run.md#work-that-was-not-run)) |
| `worker_stop_reminder_seconds` | 86400 | 1 to 86400 | Seconds before the one reminder for an unanswered worker stop |
| `override_request_seconds` | 300 | 1 to 86400 | Seconds that `hgl-ai coordinator override` waits for the answer, without `--wait` |
| `again_request_seconds` | 70 | 1 to 3600 | Seconds that `hgl-ai coordinator again` waits for the answer. In a turn the bridge's deadline counts as well (see below) |
| `ready_linux_weight` | 1 | 1 to 1000 | Relative Linux share for cross-platform Ready placement |
| `ready_macos_weight` | 1 | 1 to 1000 | Relative macOS share for cross-platform Ready placement |
| `step_tries` | 3 | 1 to 100 | Tries of one step of the operator or the controller while its outcome is not known. Each can wait `bind_seconds` |
| `step_retry_seconds` | 300 | 1 to 86400 | Seconds until such a step that is still open, or a bind that got no answer, is tried again |
| `step_reason_bytes` | 4096 | 64 to 65536 | The operator's reason in the worker's note and the decision |

The tuning health check reports both Ready weights. The coordinator's
placement handler takes the builder's eligible hosts and each host's build
and release test slot counts, including occupied slots and queued work.
It prefers hosts with room in both queues, then ranks by the higher of the
two projected loads relative to capacity and OS weight. It still chooses
an eligible host when all are busy. A named OS limits the choice.

Only a builder may ask `req.coordinator.ready-placement`. Its `env.about`
must name the repository, issue and head. At equal pressure
prefer fewer waiting jobs, then the author's host, then host name. The
reply gives the host and reason. It reserves no places. The builder checks
eligibility again before applying a choice.

An escalation can quote the judge's text, so its detail is cut by the two
`review_*_bytes` keys before `escalation_bytes`. For refused review rows, a
`policy_*_bytes` key cuts before `review_reason_bytes`. Raise each of them to
see more.

A command reads the host file of the place where it runs. If there is no
file, as can be in a turn, or no such table, the defaults apply. It names a bad
value, or a file that it cannot read, on standard error and uses the default.

In a turn, `again` goes by the relay, and two deadlines count. The bridge gives
the request 60 seconds on the hub, whatever `again_request_seconds` is, so a
longer wait gains nothing. The setting ends only the command's own wait. With
less than 60 the command can end with the outcome unknown and no request ID,
while the coordinator can still take the request. Keep it above 60 there.

The running coordinator reads the `coordinator` section of
`doc.rules.rules` before dispatch and on background refreshes. Rules override
individual tuning fields, `bind_seconds`, and each repository's
`follow.enabled` and `follow.interval_seconds`. Removing a field restores
the host value or the existing default. The host must supply a positive
`bind_seconds` at startup. Follow defaults to disabled with a 600-second
interval for repositories without local settings. The commands `override` and
`again` take their waits from the same section, over the host file of the place
where they run. Where they cannot read the rules, they say so and use that
file's values. Not-run retries still use `stall_limits`
and their local fallback.

The service health checks `tuning` and `operating-rules` show effective
values. An invalid rules section or failed read keeps the last usable
override and warns in `operating-rules`. An invalid host tuning value keeps
the last good host value for that key. A waiting review uses the new search
limit at its next event. A rules change routes waiting reviews. While a
rules read is in flight, concurrent work can use the last usable overlay.
Seat repeats use the overlay already in memory. Handling a rules-change
event refreshes that overlay before subsequent repeat filtering, so an
identical statement can be skipped between publication and event handling.
After a start each seat statement reads the rules until usable ones were read,
and until then no repeat is skipped.

Review stages and independence requirements come from review policy. Search
exhaustion leaves the review unproved. Reply and evidence limits bound the
text. Live settings grant no hub or repository access. The bridge still
checks follow offers against installed permissions and the current revision.

Text already kept or published stays as it was cut. A new bound neither
turns an exact copy into a conflict nor repeats an order. The lander has
its own judge. Keep `review_search_limit` the same there once it has the
setting: a path that one judge proves within its limit can be missing in
the other.
