# rules

The Linux service owns `doc.rules.rules`. Start it with `serve` and its
`[rules.hub]` settings. Commands use the caller's identity.
In a control seat's turn a command goes by the turn's relay and reads no
settings. `serve` never uses the relay: it always reads `[rules.hub]`.

```text
hgl-ai rules show [ways|schedules|screen|mix|repos|limits|deputy|holds] [--revision N]
hgl-ai rules diff FROM [TO]
hgl-ai rules set KEY JSON --reason TEXT [--by NAME] [--thread ID] [--if-revision N]
hgl-ai rules set --request FILE
hgl-ai rules log [--limit N] [--key KEY] [--by ACTOR] [--from REV] [--to REV]
hgl-ai rules revert N --reason TEXT [--by NAME] [--thread ID] [--if-revision N]
hgl-ai rules health [--json]
hgl-ai hold set (--host HOST | --seat SEAT ... | --all | --covers JSON) --reason TEXT [--by NAME] [--until STAMP]
hgl-ai hold clear (ID ... | --host HOST | --seat SEAT ... | --all) [--by NAME] [--reason TEXT]
hgl-ai hold list [--host HOST] [--seat SEAT] [--role ROLE] [--active] [--count]
```

`rules show` without a section prints the whole document at the live revision
(or `--revision N`). Naming a section (`ways`, `schedules`, `screen`, `mix`,
`repos`, `limits`, `deputy`, `holds`) prints concise human-readable lines, or
`{"revision": N, "<section_key>": ...}` under `--json` (using `screen_rules`,
`stall_limits`, and `dispatch_hold` for `screen`, `limits`, and `holds`).

`rules diff FROM [TO]` compares archived revision `FROM` against `TO` (or the
live `doc.rules.rules` revision when `TO` is omitted). It lists added, removed,
and changed keys with sensitive keys and values redacted (preserving path
segments in JSON and escaping literal dots in text), emits
`{"from": ..., "to": ..., "added": [...], "removed": [...], "changed": [...]}`
under `--json`, and fails on unknown revision numbers.

`rules log` prints the changes that the archive holds, oldest first, one line
each: `rREV STAMP by NAME [KEYS]: REASON`, bounded and redacted, with at most
eight keys named. `--key` keeps the changes of that key or of one below it:
`ways` also matches `ways.short`, and `ways.short` does not match a change of
the whole `ways`. `--by` keeps only changes whose `by` field matches that actor
exactly (events without `by` do not match). `--from` and `--to` are inclusive
revision bounds. `--limit` keeps the newest N of what the other flags leave.
With no change left it prints `no rules changes` (`no matching rules changes`
when filtered). `--json` gives the same selection as an array of the whole
events, as they are stored. A limit of 0, an empty `--key` or `--by`, or a
`--from` after `--to`, is a usage error.

The operator or tapped owner can set a live operating figure such as
`rules.max_warnings` with `rules set`. Setting it to `null` restores the
default. Rules takes write and hold-command retry budgets from the document
(default 8), and checks activation against its shadow age (7 days) and the
existing owner ruling. An edit reply names up to 20 unguarded mix offers by
default, plus a count of any remaining offers. Log lines name up to 8 keys by
default. Redacted text previews default to 200 bytes and can be shortened.
The full JSON output is unchanged by preview settings. New ways can grow
the section to 60 rows by default. A section already above its limit can
shrink or stay the same size. Fixed-interval schedules must meet
`scheduler.min_period`, which defaults to 10 seconds.

Rules checks new operating field names, values and combinations visible in
the document before it publishes a revision. Older revisions remain readable,
and an unchanged operating conflict does not block unrelated edits. Services
check overrides against their local settings and installed limits. Rules edits
grant no hub or receiver permissions.

`rules health [--json]` (and bare `health [--json]`) runs offline without
connecting to the hub and reports `health.v1` JSON under `--json` or concise
check lines in plain text: `settings` (`[rules.hub]` loads from the host file
with a valid `url`), `credential` (`[rules.hub]` credential file exists as a
regular file and is readable), and `defaults` (embedded `defaults.json` parses
and passes `validate` and `doc.rules.v2` schema checks). Extra arguments and
`--request` are rejected before reading any request payload with usage exit 2.

`hold clear` unsets each hold that it names under `dispatch_hold.ID`, so each
has its own event. `--all` unsets the section in one step and changes nothing
where there is no hold. `--by` is `HGL_AI_SEAT`, else `operator`, for a set
and a clear.

`hold list` prints matching holds as an aligned table (`ID`, `SCOPE`, `UNTIL`,
`BY`, `REASON`, bounded and redacted), or `{"holds": [...]}` under `--json`,
and `no dispatch hold` (`no matching dispatch hold` when filtered) when none
match. `--host` matches holds scoped to or covering that host (including
host-unrestricted legacy holds and fleet-wide holds), `--seat` matches holds
naming that control seat or written worker/topic seat name, `--role` matches
holds whose `covers` scope targets that role, and `--active` excludes holds
whose `until` timestamp is at or before the hub clock. `--count` prints only
the number of matching holds in plain text, or `{"count": N}` under `--json`.

A hold with `covers` holds all that this scope names, the controller too. One
without it goes by `host` and `seats`, and holds the controller only by name
or for a restart.

A value is JSON. Use null to remove it. A request file holds the body of
`req.rules.set.v1`. A stale conditional write exits 3.

Use `roles.author_cargo.HOST.REPO` with true or false and
`builder.test_slots.HOST.REPO` with a slot count. Each edit affects one
repository on one host. The command refuses a `HOST.REPO` longer than 100
characters, including the dot, before sending the request.

An edit or revert whose result equals the current document returns
`unchanged` at the current revision, with no event or history entry. A revert
compares after its holds are renumbered, and the order of holds is no change.
A changed account, or one that a set names, needs a live login for its whole
group (host, user, runtime). A revert that leaves an account group as it is
does not check its logins.

The mix may offer an account with a model that no usage guard covers. Such an edit or
revert is stored, and its answer names each such account and model under `warnings`,
which `rules set` and `rules revert` print. An edit of `mix`, of `accounts` or of
`usage_dispatch` or a key below it is told of all of them, one of `accounts.NAME` of
that account's, also where the answer is `unchanged`. A revert is told by the sections
that it changes. The answer names at most 20 and then counts the rest. A guard covers
its own `model` on the login that its `profile` names, where its `runtime` is that
account's. One with a limit of the scope `all` covers every model of that login. Where
nothing is missing the answer has no `warnings`.

Set `lander.group_conflict.REPO` to `"wait"` or `"turn"`: what happens to a head that
conflicts only with a landing group. `wait`, the default, parks it until another landing
judgement is due. `turn` sends it to its author at once. The coordinator reads it on each
look. Like `lander.batch.REPO`, the owner and the operator may set it, and null removes
that repository's override alone.

Set `lander.figures.FIELD` to an integer within the limits of `doc.rules.v2`, such as
`lander.figures.red_builds`, the key in the command that the lander prints for a held
train. It applies to the whole service. The owner and the operator may set it, and null
removes that figure alone. An unknown field is refused by name.

The key of a `builder` figure is a host name (`build-1`, not `build_1`). Where a
figure is by host then repository, such as `builder.cargo_incremental`, the second key
is a repository name.
Edits and reverts may not add or change another key. A stored one can be
removed and blocks no other edit. A write of the whole section removes an invalid
repository of `builder.test_slots`.

Set `roles.cargo_build_jobs.HOST` for Cargo jobs or
`roles.rust_test_threads.HOST` for Rust test threads in an implementor's turn.
Both take integers from 1 through 256 and use the same host names as builder
figures. Set an entry to `null` to remove only that host's override. A replacement
of the `roles` section follows the same host and value rules. A stored invalid
host key can be removed individually and does not block edits to other entries.

A pin's key is a unit name, a freeze's a repository name. Their reasons are
one line of 1 to 200 bytes. Their authors, and a schedule's, are one line of 1
to 64. A key of `context.layers` is the role of a turn: a role of a `seat` row, or
`deputy`. A worker's role (`impl`, `review-final`) is refused: its layer is under
`implementor` or `reviewer`. A schedule may hold no unknown field. Edits and
reverts may not add or change a row that breaks one of these. A stored one can
be corrected or removed and blocks no other edit, hold expiry or recovery.

`repos` and `triage.repos` have no name twice. Each name of `triage.repos` is in
`repos`, and so is each of `queue_priority` where `repos` is set. So a name that
one of them still has cannot be taken out of `repos`. Edits and reverts check a
list when it changes, and a pair when either of its lists does. A stored document
that breaks one of these blocks no other edit, hold expiry or recovery.

`hosts.order` has no class twice. Edits and reverts check it when it changes, and a
stored one that breaks this blocks no other edit, hold expiry or recovery.

`stall_limits.hub_store_critical_percent` is above `stall_limits.hub_store_percent`. A
row that is absent counts with its default, 90 and 70. Edits and reverts check the pair
when either row changes. A stored pair in another order blocks no other edit, hold
expiry or recovery.

`SETTERS` in `src/edit.rs` is the one table of who may set which key. A key
without a row is open to the owner, the operator and the controller. The rows
for the owner and the operator alone are `runbook`, `seat`, `context`,
`screen_rules`, `review`, `lander`, `deputy`, `powers`, `ways`, `wakes`, `builder`,
`tester` and `roles` (their figures), `turn_programs`, `hosts`, an account's host, user or
runtime, `fleet.bridge_hosts` and `fleet.owner_only`. To widen one, add the asker to its row. The controller
may not name those keys. Its field edits, replacements and reverts must
leave their effective values unchanged. Review rows compare in full because
even an empty selector can name a group. An absent `hosts` is not an
empty one: two of its keys then have other defaults. Elsewhere absent, null and empty
maps are equal at any depth, screen rules compare with their defaults,
bridge seats are sets, and an absent `owner_only` is the default list.
A controller's change, and each hold it adds or restores, is recorded under
its seat's name, whatever `by` the request gives. Holds in force keep theirs.
A controller may not add or bring back a hold with `restart`, by an edit or a
revert: deploy clears only its own.

Unit owner asks for the owner. With `tapped: true` it has the owner's rights,
without it the controller's. A change that then needs the tap, by its key or by
what it alters in the document, is refused with `value` `{"needs": "tap"}`.
From any other sender `tapped` is refused, also `false`. The change's event and
history entry carry `tapped: true` beside `by` and `thread`. Unit owner's `by`
is taken as given. Console and slack may not change rules.

Deploy can set a roll-back pin and manage its own restart holds. A bridge
stamps the controller role. Holds expire on scheduler ticks.

The document's revision is the bucket sequence. A journal reserves each
change by compare-and-set. On restart or retry the writer finishes the
pending document, immutable archive, event and request receipt before
taking another edit. A request whose hub call fails as unreachable, or that
loses every race, is tried again under its id after 1 s, then at growing
pauses of up to a minute, also past its `until`: the write may have landed.
A refusal is final. `doc.rules.archive.rN` retains the document and event
beyond the bucket history. Login reports are ordered by event position.

The journal reserves the next event position. The hub checks the position
when storing the event, even if a retry outlives the duplicate window.
If another event took that position, the writer checks it before reserving
another. Older journals without a reservation, expired duplicate windows
and future-dated archives require an event lookup before retrying.
If competing writes exhaust the attempts during startup, the writer resumes
the journal with the same backoff as a request.

While no service reads task waivers, PR events leave no waiver history.
Before enabling the first proof, define when to remove push receipts,
heads and bindings.

On rollback keep a refusal-aware rules reader. New refusals use
`refusal_fingerprint` even in a pending journal outcome. The reader at
`f3a08bb2` rejects those IDs as already used. Earlier receipts containing
both `fingerprint` and `refusal` remain readable here but that reader can
return `Done(null)` for them. Do not downgrade across such outstanding edits.
Before switching, compare each pending rollback's `installed` and `build`
in `hgl-ai deploy status --json` with the active `version` and `build` in
`document.pins.UNIT` from `hgl-ai rules show --json` (`doc.rules.rules`).
Resolve discrepancies and verify the pending orders clear. Corrected edits need fresh IDs.

## A wider landing policy

An edit or revert of `flow` after which rows with a `land` step cover more repositories
is sent to the active lander first (`req.lander.check-rules.v1`), unless the document
sets `lander.group_proof.REPO` to `full` for each repository that is new. A new fault, a
check that could not be made or no answer within 60 seconds refuses the edit, and nothing
is published. Faults from before the edit are warnings in its answer. Ask again under a new
request ID. Deploy a lander that answers this request (hgl-ai#7674) before this version: without
one each such edit is refused. On a rollback take this version back first.

## The deputy

`deputy` is optional, and the first document has none: then there is no deputy.
Null removes it. Every edit and revert checks it against the whole document:

- `default` is a row of its `models`.
- The name of each row of `models` matches `^[A-Za-z0-9_-][A-Za-z0-9_.=-]{0,99}$`.
- Each model has a row in the top-level `models`, each account one in
  `accounts`, on the deputy's `host`.
- The accounts that the menu gives one model are all of one runtime. No row
  states a model's runtime, so one that is wrong for all of them is not seen.
- `name` (`deputy` if absent) is not reserved and no `seat` row has it.

So an account or a model that the menu names cannot be removed, nor such an
account moved to another host.

Earlier versions stored the section unchecked. Such a one can be corrected or
removed, and its faults block no other edit, hold expiry or recovery. A change
of the section must leave no fault, and no other change may add one.

## The places of a standing role

A row of `seat` may have `then`, the places after its own, and `standing` has the two
margins (`contracts/README.md`, "The places of a standing role"). `src/standing.rs` checks
each edit and revert:

- Each account of `then` has a row in `accounts` and each model one in `models`. An
  effort on a kimi account is one that kimi has.
- An account with a model stands once in the list, the row's own place included.
- `return_pct` is more than `leave_pct`. Where one is absent its default counts, 20 and 5.

Only a v3 control seat has a row here, so no other row can have a `then`. A row's `family`
is that of its own `model` and says nothing of the later places: a list may go on to
another provider, and the family of each place is its model's.

`standing` has no row in `SETTERS`, so the controller may set it too. It is a share of the
stops in `usage_dispatch`, which the controller sets already. The places are the owner's and
the operator's, with the rest of `seat`. `standing` is set as a whole.

A stored fault blocks no edit outside its section, no hold expiry and no recovery. Such an
edit can clear it, as where it adds the account or the model that a `then` names. It may
add none, so an account or a model that a `then` names cannot be removed. A change of the
section itself must leave no fault in it.

## Programs of landed main

`turn_programs` is set whole, or for one repository as `turn_programs.REPO`. Each edit and
revert checks in `src/turn_programs.rs` what the schema cannot say: the key is a
repository's name, and a repository has at most 8 rows, each `name` once and equal to the
last part of its `file`. A stored fault blocks no edit outside the section, and a change of
the section must leave none.

## Ways of working and wakes

`ways` and `wakes` are optional. `rules show ways` prints the ways as lines. To take one
back, set `ways.ID` to null. Every edit and revert checks each row that it adds or
changes, in `src/ways.rs`:

- There are at most 60 ways. Each is one line of 1 to 200 characters, for one or more
  roles that the contract lists, or `all`.
- A row of `wakes` names an event of the contracts that this build was made with, and
  under `when` only fields of that event's body.
- A row that can match a `p1` question cannot have the stage `instead`. Name the
  priorities `p2` and `p3`, or the type `message`.

A stored row that breaks one stays until it is corrected or removed, and blocks no
other change.

## Screen rules

A rule starts in shadow. `validate::document` holds each edit, replacement and
requested revert to these steps:

- To act, the row in force must be in shadow, not retired or expired, and have
  the same definition: every field but `mode`, `act_thread`, `shadow_reason` and
  `retired_at`. The request's `--thread` and the row's `act_thread` name one
  answered question. The answer must name the rule's id. An option that the
  thread's record has shortened is read from the answer's message there. Where that
  is gone or cut too, or the answer's note is shortened, only the whole words left count. The question must have
  been asked no earlier than the row got its definition, and the row must have
  had it for 7 days, by the stamps in the archive. A revert needs `--thread` too.
- An acting rule keeps its definition and thread. It can be retired, moved to
  shadow or removed. Change its definition in shadow, then ask the owner again.
- A retired row never acts. Set in shadow again, it needs a new question and
  its own 7 days. A revert may restore a retired row as it was.

Recovery at start restores the newest archive without these checks. The 7 days
are v2's. v2 also let 200 shadow decisions stand in for them, and asked for at least
one decision. No v3 document counts decisions, so neither is checked.

## Urgent events

The first document sends the owner v2's urgent events, and six that v3 adds: the
coordinator's escalations, a roll-back, a report of the forge's receiver (#2400,
#3329), a release run or GitHub sync that stopped until a person acts (#4748), the
critical level of the hub's store (#8416) and a bucket past its limit (#8131). A hub
that has a document keeps its own rows. `rules set urgent` replaces the whole list, so
send every row.

## Review history

Set `review` as JSON or edit `review.reviewers.NAME`. Every edit and
revert checks the whole resulting policy. Older documents may omit it.
A stage's `writer_family_counts` lets a reviewer of a family that wrote the
change count there (#3470). Its default is false.

For #2410 and #2658, compare `doc.rules.rules` at positive revision N
with `hgl-ai rules show --json` under the reader's identity. Require
success, the same `revision`, an identical `document` and present
`review` rows. The command validates the rows and checks the entire
snapshot against the immutable archive. It requires the writer's check,
attribution and a decision line matching the retained `evt.rules.changed.v1`
body and revision. The archive keeps the actual verb and request ID
separately. An automatic recovery has a null request ID. This works
after the live notification expires.
Missing, unreadable or inconsistent evidence leaves required review
unproved. Repeat before dispatch and judge again if N changed.

Only the rules writer records `review_checked` after authorization and
validation. Startup stops on a legacy pending plan that adds, carries or
removes review, even after the bucket write. Its author text cannot prove
owner authority. Older plans without review on either side can still finish.

With a settled legacy revision and matching archive, the service starts
but leaves review unproved. An owner can set the whole `review` section
again or remove it with null. Even identical rows get a fresh validated
revision. The old revision stays unproved. Other edits and due hold
expirations wait for repair. Ticks with nothing to expire let subsequent
account reports through.

### Switch the train review base

Deploy Rules, Coordinator and Lander with `train_main` support before any
set or revert containing it. Singles and the first member use required
`main`. Above a predecessor, a stage uses `train_main` (`stacked`, `disjoint`,
`current` or `any`) when present and `main` otherwise.

As operator, save revision N and its complete `document.review` from
`hgl-ai rules show --json`. Stop if the policy is absent or unproved.
Edit a copy of those rows. The [test fixture](../../contracts/rules/doc.rules.v2.examples/ok/review-train-by-risk.json)
pairs `when.risk` of `["ordinary"]` with stage `"train_main": "stacked"`
and `["sensitive"]` with `"train_main": "disjoint"`. Never grant ordinary
credit for missing or unknown risk. Preserve every other selector, rule
and path order, reviewer, proof, carry, exclusion, family and ordering
condition. Keep every `main`.

Write the edited review JSON with
`hgl-ai rules set review "$edited" --if-revision "$N" --reason "switch train review"`.
Verify the rows and revision with `rules show --json` and `rules log --key review`.
To restore just review, check for intervening edits at revision R and run
`hgl-ai rules set review "$saved" --if-revision "$R" --reason "restore prior review"`.
`rules revert N` restores the entire document.

Before rolling back any reader, use the newer Rules service to settle
pending writes and record a compatible policy without `train_main`.
Verify the write has settled. Keep immutable history and avoid reverting
to incompatible revisions until all three readers support them again.

## Source

Copied from v2 `96f595fd1f04a002f9e6fa3b825232375ef8ba10` (#2390).
The hold types and command, fleet checks, seat and duration checks, screen
rules, runbook, usage policy, schedule and timer checks come from proto,
config and the CLI. The bus revision check, runbook archive and capability
decision line now cover the entire document. The initial limits and urgent
events come from the v2 values in the fleet contract example. The embedded
schema reader follows the state unit. No v2 package is linked.

The mix replaces pools and capability cells (#2445). Control seats use
account and model rows. The bridge supplies login observations. The
scheduler owns firing and the notifier owns delivery.

Review rows (#2900) come from v2 `0cb43f9d704156dfccfe040feea0f391d7b18663`,
`crates/proto/src/review_policy.rs` and `review_facts.rs`. Carried strict
types, closed values, `Policy::validate`, both dated fixtures and their
tests, malformed rows, and revision agreement cases. The JSON schema
replaces TOML shape checks. Rules already owns versioning and attribution,
so the separate PolicyDoc envelope, TOML parser limits and storage key
tests stay in v2. Receipt facts, glob matching and judging belong to
the consumers.
