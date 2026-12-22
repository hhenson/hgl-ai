# Protocol

Status: proposed; implemented (this is what `hgl-ai` does). Open decisions are issues in
this repository.

## 1. Records

- **PROTO-1 — The forge is the record.** Issues, pull requests, reviews, checks
  and merges live on the forge, the fleet's Forgejo (design.md §12). GitHub is only
  the public mirror and the release target. A `ready`, `blocked`, `sendback`,
  `approved` or `landed` note also gets one forge comment, posted once by its sender. Only
  comments by `[github] note_authors` and `owner` are read as these notes. A
  `blocked` note the bridge sends (a stale tree, hgl-ai#55) stays on the bus.
- **PROTO-2 — The bus is transport.** NATS JetStream carries notes and shared
  state between agents and hosts. History is bounded (14 days); nothing that
  decides something lives only on the bus.
- **PROTO-3 — No fabricated owner words.** A note is agent traffic. It never
  states an owner decision unless it quotes the forge record that holds it. The one
  exception is a note from `owner`, which only the console can send (OWN-5); quote it
  by its handle and date (OWN-10).

NKey clients attach an `Hgl-Note-Signature` header to notes. It contains the
Unix signing time in seconds, a dot, and a hex Ed25519 signature. The signed
bytes are `hgl-ai note v1`, NUL, the time (i64 big-endian), the byte length
of `Nats-Msg-Id` (u64 big-endian), that ID, and the exact JSON payload.
The signing time must be within half the stream deduplication window of the
stored publish time. Restricted single-user intake verifies the signature
against the key configured for the sender, checks the stored subject and
matches any repository against the fleet list. Unsigned fleet notes require a
publisher upgrade. The owner subject retains its console-only publish ACL.
Restricted clients require the imported JetStream API on a role-account hub.

For Ready and Receipt notes the original publisher also supplies its public
NKey in `Hgl-Note-Signer`. Before forwarding, the coordinator reads the input
stream sequence and verifies that key's signature over the stored note. It
puts the verified key in `Hgl-Original-Key`, or `unverified` if the input
has no valid signature. It signs the outgoing envelope using the same time,
ID and payload encoding. The prefix consists of `hgl-ai routed note v1`,
the original recipient seat, and the original key header, each followed by
NUL. Restricted controllers require both the configured coordinator signature
and the configured original sender key. A console tick uses the console key
and the configured controller recipient. Screen notes use the screen key.

## 2. Access

- **PROTO-4 — One command-line tool.** Every participant uses the `hgl-ai`
  binary. There is no MCP server: agents run `hgl-ai` through their shell
  tool and learn it from one installed skill (`skill/SKILL.md`). Output is
  terse text by default, `--json` on request.
- **PROTO-5 — Delivery by the bridge.** An idle agent costs nothing. The
  bridge holds the agent's inbox, starts one headless turn per batch of notes,
  and puts the notes in the turn's prompt. Agents never poll.
- **PROTO-6 — Interactive seats.** A seat run by a person-facing session (the
  controller, by default) waits with `hgl-ai note wait SEAT`, which blocks until a
  note arrives, prints it and acknowledges it. A controller seat with
  `headless = true` is served by the bridge instead, a turn per batch of notes
  (OWN-7); `bridge run` serves every other seat without being told. A seat is served by a bridge or
  interactively, never both: `note wait` and `note peek` refuse a seat that a
  live `HGL_HOSTS` record lists, unless given `--force`. On one host, whoever
  serves a seat holds the `flock` on `<data_dir>/seats/<seat>.lock`: the bridge,
  `note wait` and `note peek` alike.
  A bridge serves a seat only while it holds the lease `HGL_LOCKS/seat.<seat>`,
  refreshed every 30 s (or a sixth of the bucket's `max_age`, if shorter), every seat's
  at once, each attempt bounded by that period. One the
  hub has not confirmed for half of `max_age` (no answer: a partition) stops the seat
  as a lost one does (its turn stopped, its notes naked), so it has stopped before
  the lease can expire and another host take it; `note wait` and `note peek` give it
  up likewise. `note wait` and `note peek` refuse a held one
  and hold it themselves until they return; `--force` skips the lock and the
  lease, with a warning. A lease holder is `<host> pid <pid> (<what>) id <host-id>`,
  with a host id kept in `<data_dir>/host-id`. A bridge, `note wait` or `note
  peek` takes over at once a lease that a dead bridge, `note wait` or `note peek`
  of its own host held (same label and host id, the recorded process gone).
  Host labels are unique in a fleet; a machine that shares a label by mistake
  has another host id, so its leases are never taken.
  `note peek` reads the stream after the inbox's acknowledged floor and spends
  no delivery. `note inbox-info [SEAT]` only reads consumer information: it
  creates or updates nothing, takes no lock or lease, and spends no delivery.
  It prints the durable's filters, acknowledgement floor, delivery limit and
  shadow start, and whether both B2c protected subjects are present. Screen
  readiness uses the worker's ordinary, owner and protected filters, serial
  delivery limit and shadow cursor. A named seat checks one durable; with no
  seat it checks the host's configured seats and configured screen. A missing
  durable is reported with `missing=true` and null state. Any missing durable,
  B2c filter or screen readiness condition exits with status 3 after all
  configured targets have been reported.

```sh
hgl-ai note send --to controller --issue 980 --kind ready --body-file ready.md
hgl-ai note wait controller          # blocks; prints the next notes
hgl-ai state get prs
hgl-ai tree list --stale
```

## 3. Transport

All participants connect to one `nats-server -js` hub over an authenticated
link (tailnet, WireGuard or an SSH forward). Each client is its own hub user, an
NKey with its role's permissions (docs/install-profiles.md, Hub users); a hub installed
before hub users takes one shared token until it moves.

| Primitive | Name | Settings |
| --- | --- | --- |
| Stream | `HGL_NOTES`, subjects `hgl.notes.>` | file storage, `max_age` 14 d, dedup window 24 h |
| Inbox | durable consumer `inbox-<seat>` | filters `hgl.notes.<seat>`, `hgl.notes.all`, `hgl.notes.owner.<seat>` and `hgl.notes.screen.<seat>`; explicit ack; `ack_wait` 300 s; `max_deliver` unlimited (PROTO-8) |
| Owner | stream `HGL_OWNER`, KV `HGL_THREADS`, KV `HGL_METRICS`, KV `HGL_CONSOLE` | docs/owner.md §4 |
| State | KV `HGL_STATE` | file storage, history 5 |
| Build verdicts | KV `HGL_VERDICTS` | file storage, history 5 |
| Hosts | KV `HGL_HOSTS` | memory storage, TTL 120 s |
| Trees | KV `HGL_TREES` | file storage, history 1 |
| Pre-check | KV `HGL_PRECHECK` | file storage, history 5; `rules` and `counter.<id>` keys |
| Screen | KV `HGL_SCREEN` | file storage, history 5, `rule.>` and `log.>` keys |
| Locks | KV `HGL_LOCKS` | file storage, history 1, `max_age` 5 min |
| Ended | KV `HGL_ENDED` | file storage, history 1, `max_age` 15 d |
| Usage | KV `HGL_USAGE`; stream `HGL_USAGE_LOG`, subjects `hgl.usage.>` | KV file storage, history 1; stream file storage, `max_age` 35 d, dedup window 24 h (§10) |
| Turns | stream `HGL_TURNS`, subjects `hgl.turns.record.>` | file storage, `max_age` 14 d, `max_bytes` 256 MiB, discard old, dedup window 24 h: one immutable JSON record per completed controller, architect or triage turn (§11) |
| Events | stream `HGL_EVENTS`, one subject per kind, `hgl.events.<kind>` | file storage, `max_age` 14 d, dedup window 24 h: one JSON event per subject, no receiver; one provisioned durable per responder (§12) |
| Builds | KV `HGL_BUILD` | file storage, history 64: `recipe.<repo>` (TOML), `run.<id>` (summary JSON; newest 1000 kept), `completion.<delivery>` (builder completion evidence, `builder` writes), `completion.admit.<digest>[.<id>]` (admission records and leader results, BUILD-26; `builder` writes, the sweep removes them after 48 h) |
| Canary | KV `HGL_CANARY` | file storage, history 1, no age limit, no rollup, purge or delete. No role writes it; every role reads it. `doctor` (`hub boundary`) tries a write there outside its role's rights and reports one that arrives |

Screen records use `rule.<id>` for the rule and `rule._ids` for discovery.
Retirement sets `retired_at` on the rule and preserves its older revisions.
Each add, retirement, `act` or `shadow` records a line in `HGL_STATE/decisions.log`; a pending
write travels with the rule revision so the command can resume after interruption.
The first result for an original note sequence is kept at `log.<seq>`.
`screen log --since SEQ` returns results with a strictly greater note sequence,
in numeric order.

- **PROTO-7 — Seat names** match `^[a-z0-9][a-z0-9_-]{0,31}$`. `all` is the
  broadcast address. `owner` and `console` are sender names. `screen` is the
  screen's sender and intake address. Those names are reserved in seat
  configuration, and host labels also reserve `all` and `screen`.
  A seat is a logical address; the runtime and model bound
  to it can change (§6) without peers noticing.
  A seat receives broadcasts published from its durable inbox's creation onward,
  measured by the hub. Unicast published earlier remains eligible while retained.
- **PROTO-8 — Ack after the turn.** The bridge sends `in_progress` every 60 s
  while a turn runs or a note is held, and `ack` after a clean exit. JetStream
  never drops a note (`max_deliver` is unlimited); the bridge decides:
  - *Held* (no delivery spent; kept alive and tried again on a timer): a quota
    refusal with no binding left to move to (every 10 min), a tree that cannot
    be prepared yet (from 60 s, doubling to 16 min; the controller is told once),
    `HGL_ENDED` that cannot be read or written (every 15 s), the gates
    (ROLE-18, ROLE-19), a turn lock another process holds, the dispatch hold
    (`dispatch.hold`, §8; a turn that fails or is killed under it is held too).
  - *Failed run* (a crash, a stop at the memory or time limit, or a start that
    failed this time): the bridge publishes one `failed` event at once
    (hgl-ai#1023, `design/components/seats.md` 6): the seat, its task, the note,
    how it ended (`crashed` with the exit status, or the `limit` that stopped
    it) and the progress so far. The event is published *before* the run's notes
    are settled; while the hub does not confirm the publish they stay held
    unacknowledged, and the publish is retried with the same event id (a
    restart redelivers the notes, and the rerun's report carries the same final
    id, which the hub drops). Once confirmed, the notes are settled, not
    retried. The controller reads the event in its batch and answers for the
    task: run it again, move it to another seat, or block it. The batch carries
    the oldest events first; when it is full the rest follow in the next batch.
  - *Written retry*: a failed run is retried only for a passing cause the
    configuration writes in a `[[bridge.retry]]` row (`network`, `rate-limit` or
    `spawn`), at most the rule's `count` times after the first attempt and after
    its `wait`. The batch's greatest hub delivery count bounds the retries,
    across a restart too; any redelivery spends that budget, including a
    shutdown hand-back, a restart or a held preparation, not only a classified
    failure. Every attempt publishes its `failed` event; only the last one has
    no `retry` field. A crash, a limit or any cause no row names is never
    retried.
  - A turn that can never start (the CLI is missing, or the command line is over
    the system's limit) is not retried: the bridge sends `term` and tells the
    controller which notes it dropped.
  - At shutdown or a lost lease, held and running notes are naked (handed back).
- **PROTO-9 — Idempotent sends.** Notes normally carry a `Nats-Msg-Id` of
  `<sender>-<created_at>-<sha256(envelope)[0:12]>` over recipient, kind, repo,
  issue, head, base and body (and `by`, `class`, `branch`, `ready_authors` and non-normal
  `priority` when set),
  so a retried send is
  dropped and no other note is. Coordinator PR alerts use the comparison
  table revision, repository, PR, head and finding as their message ID.

## 4. Notes

```json
{
  "v": 1,
  "created_at": "20261127T041100Z",
  "sender": "w4",
  "recipient": "controller",
  "repo": "hgl-compiler",
  "issue": 980,
  "kind": "ready",
  "head": "8a5c3d264c2edbbdaa61530d810bff276c3eebba",
  "body": "[codex] Ready: hgl-compiler#980 at 8a5c3d26 ..."
}
```

- Pending turns may carry `priority` (`normal` or `high`; absent means `normal`).
  The controller can send `--priority high`; triage can do so on assignments.
  A sender cannot prioritize its own turn. Unauthorized priority is ignored by
  the bridge; high-priority eligible turns otherwise start first. At startup
  the bridge drains the inbox and waits for earlier unacknowledged deliveries
  until they are redelivered or one acknowledgment timeout plus a small margin
  has elapsed since opening the inbox. Ordering is best effort beyond that bound.
  Sendbacks and reviews of an existing review tree precede new work; ties retain
  stream order. Gate checks and task endings still apply.

- **PROTO-10 — Revisions are exact.** A note about a pull request revision
  carries its full 40-character `head`. Any verdict applies to that head only.
  A PR verdict also carries the head `branch` on origin. Routing prefers an
  implementor tree keyed to the PR, then a task registered for the exact branch.
  The bridge checks the pushed head before starting the turn. It can update a
  kept tree's push destination while preserving its own checkout and local work.
- **PROTO-11 — Body.** UTF-8 Markdown. First line names runtime and action,
  for example `[codex] Ready: ...` or `[claude] Approved: ...`.

| Kind | From → to | Meaning |
| --- | --- | --- |
| `assign` | controller or triage → seat | Take this issue. Carries `repo`, `issue`, optional `base` and `class` (`simple`, `standard` or `complex`; PROTO-21). The bridge creates the worktree first (§5). |
| `ready` | implementor → controller or coordinator | Pull request at `head` passes the author's checks. From an implementor tree, `ready_authors` stamps the tree's task and `task.json` families read at send time. |
| `blocked` | any → controller | Cannot proceed; states the question or dependency. |
| `question` / `answer` | any ↔ any | Clarification; no forge comment unless it settles something. |
| `review` | controller or coordinator → reviewer | Review `repo#issue` at `head`. The bridge creates a review worktree. A review request is only a `review`: a `note` whose first line opens with `Review request` (after an optional `[runtime]` tag) is refused at send, since it leaves the reviewer's task at its earlier head (hgl-ai#1709). |
| `receipt` | reviewer or desk → controller, reviewer → coordinator | Gate result at `head` (§7). |
| `sendback` | controller or coordinator → implementor | Findings at `head`; fix with new commits. The controller may set `class` to move the task up (ROLE-15). |
| `approved` | controller → implementor | Sign-off for `head` on a verified `main`. |
| `landed` | controller → seat, `all` | Merged; carries the merge commit, PR head and branch. The bridge removes matching worktrees (§5). |
| `closed` | controller → seat | Closed unmerged or superseded; same removal as `landed`. |
| `done` | any → controller | A bounded non-PR assignment finished, or a cleanup receipt. |
| `note` | any → any | Operational fact: an alert, a `hold`, a `drain`. |
| `build` | any → `builder-<label>` | Build `repo` at `head` (optionally merged onto `base`); the body is the job JSON (`docs/build.md`). The builder answers with a `receipt`. |
| `tick` | console → controller | A status report is due (`[console] status_every`). |

A controller's `note` to `operator` beginning `Land: REPO#PR head SHA` is a landing request;
its body carries the receipts and other evidence. Where the repository's gate names local
verdicts, the ask must include a line starting with `Builds:` listing each build (`Builds:
<platform> <id>, ...`, full build IDs or unique six-hex suffixes), or `Builds: none` only
when every changed path matches `verdicts_skip_paths`. Full build IDs anywhere in the body
and six-hex suffixes on a `Builds:` line are checked before publication by the bridge or CLI. Gate jobs require a matching recorded verdict. Non-gate jobs can use the
winning run's protected builder completion. The built tree must match the Git tree
of the head merged onto live main. The operator repeats
`hgl-ai land verify-builds REPO PR HEAD BUILD...` before a hand landing. It reports
each `base_sha` for diagnosis. With `--tree TREE` in place of build IDs it reads
the open ask at that head and requires the validated tree even for an ask with no builds.
`--tree`, or no IDs and no `--tree`, also runs the gate check (hgl-ai#2553). It holds one
live main, its merge tree and the hub's recipe throughout, reads the gate's own verdicts for
the head, and refuses unless each required verdict has a confirmed pass of that tree and a
second read of the gate decides the same. A refusal names the tree, each verdict's state
and the head's recorded builds. Run it before every hand landing, whichever repository. A projected base is valid when the trees match (BUILD-15).

For a confirmed serious regression the controller lists affected PRs on the
issue, labels them `hold` and withdraws open asks. Leave fixes and unrelated
work moving. Each ask, operator verification, gate and final merge check
reads live PR labels and refuses a hold. Clear the label only after recording
verified recovery on the issue.

`hgl-ai land pending` folds these retained
notes oldest first, without consuming the operator's inbox. Exact duplicates keep their first
ask time and a different head replaces the prior ask. To withdraw, the controller sends
`Land update: REPO#PR head SHA. Land ask is withdrawn.` on the first line. A bare
`Land update: REPO#PR withdrawn` applies to the current ask unless the envelope names a
head. All supplied heads must be valid and match the ask. In `Land ask SEQ is withdrawn.`,
`SEQ` must match the original ask sequence. Put explanations on later lines.
A `landed` note at the asked head also clears it;
the command reads each remaining pull request through its configured forge and drops one that
is merged, closed or no longer at that head. `--json` includes the ask sequence, exact head,
age, redacted body and 30-minute overdue flag. The controller's status report names every
overdue ask.

Each coordinator round records the operator's durable inbox progress, during a
hold or failed PR scan too. After a successful scan, an open ask above its
acknowledgement floor for more than 20 minutes raises one urgent owner
notification with reason `operator silent`. A peek or delivery alone does not
acknowledge an ask. An ask whose PR the scan omits stays open. For each page
the coordinator reads the exact PR, then refreshes the notes and ACK floor.
A failed PR read leaves that ask for retry and other asks proceed. A withdrawn
or landed ask, or a PR closed or moved off the head, does not page.

All Land readers fold only retained notes. Status replay matches a page by
notes stream creation ID and ask sequence. Once the first note expires,
the next retained ask at the same head has its own sequence, age and page.
A withdrawal naming the expired sequence no longer matches.

An architect's note whose first line is `Signoff: REPO#PR` is a sign-off at a full head: the
note's head field, or else the first full head after the reference on that line (both given
and different: neither counts). A first line `Findings:`, `Signoff withheld:` or `Sign-off
withheld:` with the same reference is an objection at that head; a later sign-off by the same
seat withdraws it. `hgl-ai land check REPO PR [HEAD]` reads these, besides typed receipts, and
only from a seat every live record of which has the architect role (hgl-ai#1761).
When the head merges current `main` into the reviewed parent, `land check` uses the
gate's Git proof and names the parent on each carried line (hgl-ai#1789). Changes
on `main` to global paths or shared files block carry. Only hgl-ai allows shared
documentation and documentation conflict resolutions for reviews. Other repositories
require Git's clean automatic merge. Only a typed architect receipt can carry a
sign-off, and the file changes and objects must be identical.
The build verdicts still apply to the exact merge tree.

#### Forgejo review threads

In the configured controller's inbox turn, run
`hgl-ai thread resolve REPO PR THREAD HEAD --body-file FILE`. Use the starter
comment number, full commit ID and a disposition (`-` reads standard input).
The bridge authenticates the turn and uses its configured forge profile and an
isolated hub credential bound to that controller's seat. The turn supplies no
identity or finding revision. The bridge needs the writer credential beside its configuration
and keeps its ordinary seat and inbox release credentials separate. The disposition
may contain up to 32,663 bytes, leaving room in the 32 KiB reply for attribution
and the retry marker. The proposal stays open until the resolver verifies the
head, conversation and hub revision. Land and retries count a new disposition
only at its verified head while the reply remains intact. A push, a new or
edited question, or a deleted or edited disposition reopens the finding.
Existing records from before this change retain their coverage.

Exit 0 means resolved or already resolved. Exit 3 reports a refusal or an
indeterminate result. With
`--json`, `stale_head` precedes the disposition, `head_moved_after_write` names
the write made and `finding_changed` requires a fresh review of the thread.
For `finding_changed` and `indeterminate`, `reply_acknowledged` records whether
the resolver can confirm the disposition. A lost answer can leave a posted
reply. Check the thread and head before retrying. The writes are non-atomic.
Check the findings line of `hgl-ai land check REPO PR HEAD`
independently of receipts and builds.

#### Ordered tasks

Use the controller or console hub credential to register a sequence on an open Forgejo
parent issue with a current implementor tree. Write the plan as JSON.

```json
{"seat":"writer","priority":{"level":"owner-priority","source":"owner request #7"},"items":[{"id":"first","instructions":"Revise the first rule."}]}
```

```sh
hgl-ai sequence register REPO PARENT --plan FILE --if-revision 0
hgl-ai sequence status REPO PARENT
hgl-ai sequence bind REPO PARENT ITEM PR FULL_HEAD --if-revision REV
```

Use the revision from status for later edits. The PR branch must identify the parent
through the configured task branch prefix or match its current implementor tree.
Bind the same PR again to refresh its head while open. Keep the parent open across
intermediate PRs. Status reports a successor due only when Forge's historical merge
into the configured target branch matches the bound PR and head and the full merge SHA
in `landed.log`. Bind the due item to adopt a manually started PR. This records the
predecessor's proof and binds the successor together. Status is read-only and supports
`--json`.

The dispatch decision is shown separately from landing progress. A due item keeps its
place while blocked. Status reports the serving host, assignment, record references,
and clearance conditions. Without a record timestamp, a reason uses the evaluation
time for a due item and the sequence revision time for an item awaiting landing.
Set an item's optional `related_issues` to the issue or PR numbers in the parent
repository whose owner questions and configured labels also apply.

The coordinator's responder (hgl-ai#1466) starts the due successor without a controller
turn. Switch it on per sequence after the current item reconciles:

```sh
hgl-ai sequence responder REPO PARENT on|off --if-revision REV
hgl-ai sequence start REPO PARENT
```

The coordinator reconciles every enabled sequence at startup and on each write to
`landed.log`, `prs` (every coordinator round), `dispatch.hold`, `mode`,
`usage.dispatch` or `sequence.>`. A pass holds the lease `sequence-start.<digest>`
in `HGL_LOCKS`. It revalidates the parent, bound PR and head, landing proof,
assignment and guards. It then claims only the immediate successor with one CAS on
the sequence record. That write adds the predecessor's proof to the completed items
and records the intent: item, generation, recipient, start kind and stable message
ID `sequence-start/<digest>/g<generation>/<item>/<seat>`. When the predecessor's
`landed` note ended the seat's tree (`HGL_ENDED` names that note), the start is an
`assign` with base set to the landed merge. A live tree on another branch gets a
task-addressed `note`. A tree still on the landed branch waits as
`predecessor_cleanup`.

Before sending, the holder checks retained notes for the claimed ID and publishes
a uniquely identified empty `hgl.notes._fence` marker outside every inbox.
A second CAS records `publishing` with the `HGL_NOTES` creation time and marker
sequence, invalidating older edits. JetStream accepts the start only immediately
after that marker (`Nats-Expected-Last-Sequence` and `Nats-Expected-Last-Msg-Id`).
Recreating the stream and reusing the sequence cannot reproduce the marker ID.
Recovery, transfers and manual binds close the position before reading it,
advancing an idle stream with another marker. A different message proves the send lost only on
the original stream. A matching recipient and ID, even on a legacy claim, become
`queued` with its broker sequence, then `admitted` when the bridge records the
start or the item's PR is bound. The responder binds the PR from the coordinator's
`# taskpr` row.

A seat change or a bind with an outstanding start takes the delivery lease.
Retry a busy edit with the current revision. A bind retires an unresolved
claim in the binding write and keeps a confirmed publication queued.
A retained start stays with its original recipient. An unpublished
start moves as a task note to the new seat's existing tree. An unadmitted
queued start lost to expiry becomes a `delivery_ambiguous` block. Claims use
hub time at claim and lookup completion. A missing legacy claim has no reliable
age and also blocks. The bridge records the latest admitted sequence start's
message ID, sequence and per-tree admission counter in `task.json` and
`HGL_TREES`. Reports merge by that counter across stream recreations.
Before advertising a turn the bridge registers the start in its tree.
Admission requires the exact message ID and sequence there or a validated
successor PR. Tree and turn watermarks lack a stream identity and can
outlive `HGL_NOTES`. Check the original seat before
switching the responder on again to retry. Both recovery and retry try to bind
an existing successor PR before declaring expiry or sending a fresh generation.

For rollout, drain older publishers and upgrade bridges and sequence readers
before enabling the new writers. Regenerate the
hub's `nats.conf` for its current users or accounts layout and reload NATS or
restart it with the regenerated config. Both layouts add console write access
to `$KV.HGL_LOCKS.sequence-start.*` for transfers and ambiguous retries.

`sequence start` is the controller's
manual takeover through the same lease and claim. A manual successor `bind` uses the
same CAS, so only one start is possible. The final item produces no work note.

Blocks of a due item, an unconfirmed landing or an unreadable parent are saved in
`sequence.<digest>.blocks` with item, seat, landing, reasons, since and clearance.
The controller receives one `[sequence]` note per new blocker, sent under a message
ID derived from the blocker set. A report that cannot be sent remains pending and
is retried. Repeats are suppressed across restarts. The record clears when the item
starts, and the same item resumes once the last blocker clears. Status shows the
responder, generation, intent and recorded blockers.

The controller or console writes the shared `HGL_STATE/usage.dispatch` document via
`hgl-ai state put usage.dispatch - --if-revision REV` on a hub with NKey roles. Use
`{"guards":{},"reservations":[]}` for a fleet without metered-seat guards. Each guard,
keyed by seat, specifies `runtime`, `profile`, `model`, the account fingerprint
`account`, `max_age_s`, and `limits` with `scope`, `window`, and an optional
`stop_at_pct`. An observation must be younger than the maximum age. A threshold
blocks starting at equality. A limit without a threshold still checks exhaustion.
The observation must come from the seat's serving host and expected profile.

A guard's optional `waivers` list names the exact `task` (`repo` and `issue`), the
guard's `account`, and the Forge `owner_comment` recording the ruling on that task.
A waiver applies to percentage thresholds. Usage collection and reporting continue,
and known exhaustion requires a fresh observation at or after the same account's
reset. Set `require_seat` in the waiver when the ruling requires the task to stay
with that seat and account. Each fallback reservation names `id`, `runtime`, `account`, `seat`, `since`,
and optional `until`. Reservations are active from `since` until `until` or removal.

The coordinator records routing decisions in `HGL_ROUTING`, on
`hgl.routing.event.<repo>.<number>`, before their effects. The repository token
is lowercased, with each dot encoded as `=2e`. Events are retained for 30 days,
longer than the source-note retention window. The record contains
`id`, `at`, `task`, source note sequence `trigger`, `rule`, `action`, `to`,
`reason`, `candidates`, `state`, and `by`. A changed decision for the same source
references the previous record in `supersedes`. The routing lease serializes the
read, decision and publish; retained records prevent replay after the JetStream
deduplication window. Only the coordinator role publishes; seats, builders and
the console can read. `hgl-ai route list [--exceptions] [--repo R]` shows up to
the most recent 10,000 records; `hgl-ai route show ID` searches retained records.
Both support `--json`. Source bodies, titles and branches are not copied into
events. The existing controller digest remains unchanged.

The coordinator routes Readys addressed to its seat or the controller for repositories
with an automatic `[github.review_pools.<repo>]` on the coordinator. When a sender
lacks the local pool, its Ready reaches the controller directly. The coordinator
reports that delivery once, naming the sender's host when known, and routes the Ready.
Senders with the pool redirect Readys and structured review receipts to the
coordinator. For a task turn the bridge checks the Ready destination once and
uses it for both sending and verifying the handoff. Invalid automatic routing
refuses a typed Ready. A forge `Ready:` text note still goes to the controller.
The coordinator validates against the current PR round and forwards exceptions with the original sender, kind and head. It sends the
controller a digest of routine routes and clean landing candidates after each round.
A Ready can return to the prior reviewer after a clean receipt and a matching
Ready comment from a configured note author when its first-parent chain reaches
the reviewed head through merge commits only. The tip merges current main or the
train's requested predecessor; every intermediate merged base is contained in
current main. No `(merge only)` marker is required. The coordinator requests
review of the merge chain and its resolutions, including any open bot threads at
that head. Coordinator- and controller-issued merge-review receipts do not count
as rework toward the repeat-review escalation.
A forwarded Ready opens with the reason the controller must arrange review, the
round number and prior reviewer when known. The original body follows, or its
stream sequence if the body will not fit. The digest records the same handoff.
A `ready` or receipt at a head the pull request has left is dropped with one digest
line, once the forge has the same pull request open into `main` (on the branch the `ready`
was matched through) at another head and the repository still routes automatically. A
findings receipt whose sendback check finds such a push is dropped the same way.
Neither drop applies on `hgl-ai` to a receipt whose review carries to the current head
(ROLE-11, counting the train car ahead as merged): a clean independent one is a landing
candidate, which the gate counts once the merged commits are on `main`; any other goes
to the controller, as does one whose proof cannot run (hgl-ai#606). Under an owner bar the
signing architect's family counts as an author, and a stack delta review counts once its
base is on `main`, as for the train. A `ready` at a new head while a review is out at the previously reviewed head retargets
that review, to the same reviewer when ROLE-11 and the pool allow. A request is out
until its reviewer sends a receipt at its head after it; a forwarded receipt counts at the
original's place, which its `Nats-Msg-Id` `coord-routing-<seq>` names even after the original
has expired. A pending drop or sendback for a repository that no longer routes
automatically forwards the note to the controller without reading the forge.
The controller handles findings following any earlier sendback so it can apply ROLE-15.
The controller also handles `hgl_spec`, `hgl_core`, and repositories in `github.spec_repos`.
A pool can set `tier1`, `tier2` and `tier3` reviewer lists. The coordinator computes
the tier at the Ready head against current main and honors a higher PR tier label.
An omitted tier uses `seats`. An empty or ineligible tier goes to the controller.
A new head can move an outstanding review to another pool. The prior reviewer has
preference within the eligible pool.
Automatic routing caps each reviewer at two distinct outstanding PRs. If the prior
reviewer already has two other PRs, the Ready goes to the controller. The controller
also gets Readys after two distinct heads received reviews and Readys for PRs labeled
`risk-high`.

For an automatic pool, a standing Ready from an allowed note author is checked
against retained review requests at the exact PR head. After 30 minutes the
coordinator alerts the controller when a Ready still stands without a review
request. An escalation leaves the watchdog active. The alert is sent once per
standing Ready while it is retained.

- **PROTO-20 — Owner and screen notes.** A note with sender `owner` travels on
  `hgl.notes.owner.<recipient>`, which only the console's hub user may publish. The
  receiver accepts sender `owner` on that subject only, and only sender `owner` there;
  anything else is terminated as malformed. An owner note is an `answer` (to the
  asker of a question) or a `note` (an owner message; conversations go to the
  controller), and its body names the thread and the signed-in user. `by` carries the
  writer's handle (OWN-10); only an owner note has one.

  Screen replies and digests travel on `hgl.notes.screen.<recipient>`, which
  the `screen` hub role may publish. The receiver requires sender `screen`
  on exactly that subject, kind `answer` or `note`, and one recipient. The
  bridge labels these messages “From the screen, not a ruling.” Hub provisioning
  creates `inbox-screen` so the screen can pull and acknowledge its intake.

  Set `[github] screen_intake = "screen"` on the hub and provision it to attach
  that inbox to the controller's ordinary and owner note subjects. Each inbox
  acknowledges independently. The original keeps its recipient and stream
  sequence, including when the screen is offline. Provisioning records the
  activation sequence in the durable inbox. Restarts keep that cursor.

  In shadow the screen records `log.<sequence>` and sends a digest to the
  controller after ten items or ten minutes. Each row carries the original
  sequence, kind, sender, and proposed action. A hub outbox recovers a digest
  interrupted during publication. A log row's action is `close`, `answer`,
  `review`, `sendback`, `land-ask`, `batch` or `wake` (`forward` in rows written
  before hgl-ai#1763 reads as `wake`). The fixed list of hgl-ai#1751 wakes the
  main controller whatever a rule or the model says: a note from the owner, the
  console or an operator; a `question`, `blocked` or `answer`; a failed run,
  soft-limit warning, coordinator escalation or builder refusal; a request for
  a ruling, permission, credential, deploy, release or force-merge, or
  anything marked security; a second note on a handled matter; and, not yet
  checked by code (hgl-ai#1764), a pull request the owner wrote and a contested
  finding. It is checked before the model
  is asked and again on its answer. A note over 8 KiB, with secret-shaped
  text, or ten minutes old also wakes it. Ready, receipts, sign-offs, builder
  verdicts and notes on the specification repositories are not on the list. For
  notes without an issue, the follow-up window is ten minutes for the same
  sender and repository.

  A rule is `act` only with `act_thread`, an owner question; the stored rule
  is invalid otherwise. `screen rule act ID --thread Q` needs the rule's shadow
  record (200 shadow decisions, or 7 days since the first) and an answer in Q
  by the owner that names the rule's ID in its text, note or chosen option.
  `screen rule shadow ID --reason TEXT` returns it. Each change writes a
  `decisions.log` line (`screen rule act|shadow ID (revision N)`).

  Builder execution receipts and refusal alerts travel on
  `hgl.notes.builder.<recipient>` (published only by the builder role), and
  coordinator build-recovery notices travel on
  `hgl.notes.build-recovery.<recipient>` (published only by the coordinator role);
  `HGL_NOTES` (`hgl.notes.>`) covers both subjects. Restricted clients use the
  role-account layout for JetStream isolation (`docs/install-profiles.md`, Hub users).
## 5. Worktrees

- **PROTO-12 — The bridge owns worktrees.** On `assign` or `review` the
  bridge creates `<work_root>/<seat>/<repo>-<issue>/` with the checkout in
  `src/`, a scratch `tmp/` and a `build/` directory, and starts the agent's
  turn there with `TMPDIR`, `CARGO_TARGET_DIR` and `HGL_AI_TASK_DIR` pointing
  inside it. Nothing of a task goes to `/tmp`, the caps' report files included.
- **PROTO-13 — Every tree is registered** in `HGL_TREES` under
  `<host>.<seat>.<repo>-<issue>` with its path, branch, creation time and
  last measured size. The daily report re-registers each tree by a revision
  compare-and-set merged with the record held, so a fresher record never goes
  back. `families` only grow. Compare each handoff and class update by its
  own stream generation and sequence. Of two trees made at that key the later
  made (by `created_stream`, then `seq`, then creation time) stays.
  It writes a tree only while that tree's `task.json` still names it, checked
  under a per-key lock that a removal holds across its deregistering, so a tree
  removed after the listing is not registered again.
- **PROTO-14 — Removal is the bridge's.** The startup drain is bounded as above;
  a later ending note still removes the task and drops its older queued notes.
  On `landed`, the bridge selects implementor trees at the PR branch and review trees
  at its head or keyed to the PR number. A branchless note leaves unidentified trees
  alone. On `closed`, it selects the issue's trees. For selected trees it stops the turn,
  salvages (below) its uncommitted changes and
  the commits origin lacks of its `HEAD` and of the branch it deletes, removes the worktree
  and its branch, deletes the task directory, deregisters it, and sends a
  `done` cleanup receipt to the controller. Agents do not remove trees. Before
  acknowledging the note it records the end in `HGL_ENDED` (§8) when no other tree
  of that issue remains at the seat; a note of that
  task to that seat with a lower stream sequence is then moot, on any host, and
  is acknowledged without a turn. An `assign` is idempotent per `repo#issue` and seat
  (hgl-ai#467): a duplicate for a task the seat already holds (running, queued, on disk,
  completed in `task.json`/`HGL_TREES`, or registered in `HGL_TREES`), or saw end, is
  acknowledged without a turn and reported once to its sender. A note of a task is held while `HGL_ENDED`
  cannot be read, an ending note while its end cannot be recorded (PROTO-8). An ending
  note whose end `HGL_ENDED` already holds (a redelivery) is acknowledged
  without action. An ending note acts only on a tree made for a note with a
  lower position than its own (`task.json` records it) and on that tree's turn.
  Immediate removal and the cleanup journal compare the notes stream creation
  time first, then the sequence of the latest handoff or tree creation.
  A tree made for a later note is a restart of the task and is left alone. Of
  the notes of a turn it stops, the later ones are naked, not acknowledged. A
  removal that fails (a salvage patch that cannot be written, a local branch git
  refuses to delete: the task directory then stays, its record set aside before the
  checkout goes, so no turn reuses it) does not undo the end: it is kept in `<data_dir>/bridge/cleanup/<seat>.json`, said in the cleanup
  receipt, tried again every 5 min until it works, and reported then. A retry
  asks for the inbox drain first, and retires without touching the tree once a
  delivered note newer than the end targets it, or the tree's record names a
  newer handoff or completed assign (hgl-ai#872): a later note of the task
  takes the tree over instead. For a cumulative review the bridge retains the
  exact generation registered before launch, so it can finish even if the
  task file becomes unreadable. After a clean turn it first marks that
  registration with the Review sequence
  in `assign_done_seq`. It journals that generation and records the sequence
  in `HGL_ENDED` for the synthetic task before local removal. If the journal
  write fails, only a verified registration permits the end write. On handover
  the new host can finish the end write and acknowledge without running the
  reviewer again. On restart the original host checks its local audit keys
  for marked registrations and recovers any missing journal entries.
  While a successor holds the seat lease, the original host can retire
  journaled audit generations under its local seat lock once it reads the
  corresponding end in `HGL_ENDED`. Only the lease holder acts on deliveries.
  If both task markers are missing while the checkout remains, cleanup waits
  for a verifiable generation. If partial removal already removed the checkout,
  the journal still identifies the generation to deregister. A retry checks
  the hub revision and leaves any replacement generation intact.
  A tree whose removal
  stopped part way (`task.removing.json` left) is no tree: the next create finishes the
  removal first, its local branch included unless a live tree has it now; refused, the
  note is held. Every create makes the tree at the task head fetched from origin in that
  create, else at the base when the branch is not on origin (TREE-START); nothing local
  chooses the commit. A new task keyed to an open PR uses its head branch. Before a turn,
  a clean tree on a different branch may adopt it only when the forge identifies an open
  task PR and origin confirms its exact head; or when the recorded branch's PR has
  merged with none open on it, and the branch is pushed and named `<prefix>q<issue>-*`
  (a task's next PR, hgl-ai#1094). At turn end the bridge also registers, without PR
  proof, a `<prefix>q<issue>-*` branch checked out clean at its pushed head
  (hgl-ai#1859). `hgl-ai tree set-branch TREE BRANCH` does the same for any branch by
  the operator's word for a clean checkout on the pushed BRANCH. For a detached checkout,
  turn preparation and `set-branch` with the registered branch restore the tree's local
  branch at the registered origin tip. The checkout must be clean and both HEAD and the
  displaced local tip must be reachable from current origin branches. An unsafe recovery
  holds the turn and reports the tree and reason to the controller immediately.
  At creation, a leftover local branch is
  salvaged of the
  commits origin lacks, then set to that head in the step that makes the checkout. Local
  branches are matched by full name (`refs/heads/<name>`). A fetch of the task branch
  that fails fails the create, and the note is held. Salvage is one step, taken before
  anything deletes or resets a ref: under `<work_root>/salvage/`, a patch (the commits as
  `format-patch` shows them, and the uncommitted changes) and, when there are commits, a
  git bundle of the same name holding every commit origin lacks, merges whole, so origin
  alone can read it (a review tree's own merge counts only as an ancestor of later
  commits). The patch records the full checkout commit for uncommitted changes.
  A ref is absent only on an exact lookup's word (`show-ref --exists` exit 2).
  A clean checkout with an absent symbolic `HEAD` target still salvages the recorded
  branch. Any Git error reading a ref fails the step. A salvage unchanged since the
  last try is kept. By hand, `hgl-ai tree remove` follows this same path for an existing
  directory. When this host's directory is already absent, it instead deregisters the exact
  matching record, since there is nothing to salvage. An administrator can deregister an exact
  record on a retired host with `hgl-ai tree forget --host H SEAT REPO ISSUE`; the command
  refuses the local host and any host with a live bridge, and touches no directory.
- **PROTO-15 — Leftovers are visible.** `hgl-ai tree list --stale` lists
  trees whose issue is closed or that are older than `stale_after` (default
  3 days). The bridge posts that list and the disk use of `work_root` to the
  controller daily.
- **PROTO-25 — A merged, clean tree is removed by its own bridge (hgl-ai#538).** Pull-based
  and local: no end note, no recorded pull request, no salvage, because nothing that needs
  salvage is removed. A report whose hold read fails removes nothing. In its daily report
  each bridge judges its served seats' trees under their [stable turn locks](design.md#5-worktree-layout).
  Removal holds the lock through completion. It requires all of the following in order.
  1. The locked directory is the tree's own path and its `task.json` the listed one (seat,
     task, `seq`, `created_at`). Beside `src`, only the bridge's own entries, each of its
     type: files `task.json`, optional legacy `turn.lock`, `work.json`, `work.lock` (PROTO-28); directories
     `tmp/`, `build/`, `log/`, `prompts/`, `build-logs/`.
  2. No merge, rebase, cherry-pick, revert or bisect in progress; `start` a full commit id.
     An implementor tree's `HEAD` differs from `task.json`'s `start` (the task made
     commits); a review tree's is `start` (the commit it was made at).
  3. The forge serving the repository, through the forge port: an implementor tree's
     `HEAD` is in a merged pull request of its repository (GitHub: those it associates with
     the commit; Forgejo: those whose final head is `HEAD`) whose final head is `HEAD`, or
     has `HEAD` as an ancestor (after fetching `refs/pull/N/head`); no branch name and no
     recorded pull request is consulted. A review tree's own pull request is merged or closed. No answer is no
     removal.
  4. The checkout, read with pinned flags and no git warning: no `skip-worktree` or
     `assume-unchanged` bit; `git status --porcelain=v2 --untracked-files=all
     --ignored=matching --ignore-submodules=none` shows nothing staged, unstaged or
     untracked, and ignored paths only build output at its real root, as git names it:
     `target/` beside `Cargo.toml`; `node_modules/` beside `package.json`; `dist/`, `build/`, `.venv/` beside
     their tool's manifest; a `*.pyc` file of its own module's source, the module name
     matched whole (beside it, or beside its `__pycache__/`); a `__pycache__/` holding only
     such files. Not a path under one, not one elsewhere, not one of
     another type. `HEAD` unchanged since step 2.
  5. The record leaves `task.json` for `task.cleaning.json` (the record and the verified
     `HEAD`; only the clean removal reads it): no tree to reuse from here. `git worktree
     remove` without `--force` is the last gate (refused: `task.json` goes back). Then the
     local branch, by one compare-and-delete at that `HEAD`, unless another live tree names
     it; the bridge's entries; the registry record, only while it is this tree's (`seq`,
     `created_at`); last, under the turn lock and only while it holds nothing but the record
     and any legacy `turn.lock`, the directory leaves the task's path by one rename to a hidden
     `.retired.` sibling, whose files then go. Every file it writes goes through a
     fresh temporary file of its own.

  A removal stopped at any point is resumed by the next report or create under the turn
  lock, through the same gates and never forced. With `task.json` still there, the tree is
  live and the record stale, but only with a readable record of this tree there; anything
  else keeps it. With the checkout still there, the tree is live again
  (`task.json` back), reused by a create or judged anew by the report. With it gone, the
  rest finishes. An entry not the bridge's keeps the directory. The record and
  every `task.json` a listing reads are read
  only as a regular file, nonblocking.

  Any replacement or removal of a tree (a new review's fresh tree, `landed`, `tree
  remove`) resumes a stopped clean removal first, and refuses a `task.json` that is not a
  readable record of that tree. A create removes a partial directory only while it holds
  nothing but what a create makes.

  Anything else (a tree with no commits, a pull request open or closed unmerged, no pull
  request, an unreadable checkout, no answer) keeps the tree, listed with its reason in the
  report. `landed` and `closed` remove trees as PROTO-14 has it; that removal keeps a
  checkout whose files salvage cannot read.

- **PROTO-26 — Low disk is told (hgl-ai#538).** Per host and level (ok; low, below twice
  `min_free_gb`; critical, below it):
  1. An alert on every change of level (worse, better, or `ok` on recovery), and again at
     most once per `[limits] disk_alert_every` (default 1 h) while a low or critical level
     holds. No reading of free space is no alert; the heartbeat says whether
     `work_root_free_gb` is one (`free_measured`) and carries `min_free_gb`.
  2. The bridge tells the controller, naming the largest directories under `work_root` and
     the task trees whose `build` directory exceeds `[limits] target_budget_gb`, largest
     first. The alert is recorded in `<data_dir>/bridge/disk-alert.json` before it is sent
     and marked delivered once the hub took it; a failed send is sent again, a failed write
     of the record is written again at every beat, and a restart sends a recorded alert as
     the same message. The alert goes out even when the record cannot be written.
  3. The coordinator checks the heartbeats every minute and posts the same levels as
     owner status reports marked `disk_alert` (`low`, `critical`, `clear`), naming the
     host's largest trees, each published once (`coord.disk`, anchored to the status
     subject's last sequence).
  4. The console sends `low` and `critical` reports to its notification channels
     (`#hgl-alerts`): it records the report as handled and unsent in `HGL_CONSOLE`
     (`disk.notices`), awaited, before it acknowledges the status (a failed write hands
     the status back), sends it with one attempt per status sequence at a time, and
     retries one no channel took with the `p1` notifications. The telemetry page's Hosts
     tab shows each host's free disk.
- **PROTO-27 — Reclaiming build output (hgl-ai#538).** The daily report runs a pass over
  the task directories (`[limits] reclaim`: `dry-run`, the default, or `off`; `on` is not
  accepted yet):
  1. Candidate: a task directory whose `task.json` reads and names that directory, idle
     by its turn lock (not held) and by its turns' traces (`log/`, `prompts/`,
     `build-logs/` and their entries, `task.json`: none for a day), never by its build
     output's times. Take the stable turn lock before measuring and leave its contents
     unchanged. The seat and task directories are real directories (no symlink) two levels
     below `work_root`, by canonical path too. Under the lock, `task.json` (a
     regular file) and every path check are read again; any change or doubt is no action.
  2. Deletable: only its `build` directory (the turn's `CARGO_TARGET_DIR` and
     `hgl-ai build run`'s outputs, `build/target` and `build/intermediates`), over
     `[limits] target_budget_gb` (default 50): a real directory, no symlink followed, its
     canonical path inside the task directory and outside its checkout. Never `src`, a
     path git tracks, or what salvage would save.
  3. Standalone targets outside task trees are not covered (hgl-ai#567).
  4. The dry run uses the same selection and lock and removes nothing. The report lists
     one `would remove <task> <path> <bytes> <reason>` per path, one `skip <path>
     <reason>` per refusal, then the totals; paths are relative to `work_root`.
- **PROTO-28 — The bridge commits and pushes the task branch (hgl-ai#497, #498).**
  `[bridge] work`: `agent` (the default: the agent commits and pushes, as before),
  `assist` or `bridge`. `[[bridge.retry]]` rows name the only failed-run causes the
  bridge retries (PROTO-8): `cause` is `network`, `rate-limit` or `spawn`, one row per
  cause; `count` is 1 to 10 retries after the first attempt; `wait` is above zero and at
  most `1h`. With no row, a failed run is published and settled at once.
  In `assist` and `bridge`, for an implementor tree:
  1. At turn start the bridge writes the turn's seat, family and model to `work.json`.
     A prompt opens with what the last step held, if anything.
  2. `hgl-ai work checkpoint --message-file F`, run in the turn, commits every change in
     `src/` (`git add --all`; ignore rules apply) with the agent's message and pushes.
     `hgl-ai work status` prints the branch, HEAD, origin's head, an operation in
     progress, the changed files, a push owed and what was held.
  3. When the agent exits, ended by itself, the time limit or the memory cap, with every
     process of the turn gone, the bridge commits what is left under the turn lock. The
     subject is `wip: <repo>#<issue> turn end (<seat>)`. A clean tree gets no commit. A
     turn stopped by an ending note or a shutdown gets no step.
  4. Every step takes `work.lock`, then reads the head. A commit carries the trailers
     `Hgl-Ai-Seat`, `Hgl-Ai-Model` and `Hgl-Ai-Task`; lines of the agent's message that
     look like them are dropped. It uses the host's git identity (the fleet bot) and runs
     no hook: every git command of a step, the fetch of origin's head included, sets
     `core.hooksPath=/dev/null` and `core.fsmonitor=false`.
  5. The checkout is the step's: it takes git's own `index.lock` and holds it through the
     checks, the staging, the branch move and the index installation, so no checkout,
     merge, abort or staging of anyone else's can start. `HEAD.lock` is taken after the
     staging: a checkout or abort already past its index write when the step began (about
     to move HEAD, or to drop `MERGE_HEAD`) finishes while the step stages, and the step
     then sees it. Each lock is published whole, already carrying the step's mark (written
     to a private file, hard-linked to the lock's path, which fails when the path exists).
     A lock held by anyone else refuses the step; the step never removes a lock without
     its mark (git owns it, even with its descriptor closed while it waits for an editor).
     A marked one was left by a dead step (steps are serialized by `work.lock`): every step
     removes them first, before any early return, and so does the turn start, under
     `work.lock`, before it refreshes the branch. In order:
     - The head is the task branch's own tip, pinned as it is read
       (`refs/hgl-ai/head/<local>` from `refs/heads/<local>`); it must hold the commits
       `work.json` records as on origin (`pushed`) and as owed (`pending`), else the step
       is blocked as rewritten history, naming the commit.
     - The merge state is read; changes are staged and checked in a private index (named
       afresh each step; leftovers removed) and made into a commit object on the head with
       that merge state's heads.
     - Under `HEAD.lock`, taken now: HEAD names the task branch (read from its file), the
       merge state is still the one read, and no git process runs in the checkout (its
       working directory inside it: `/proc` on Linux, `lsof` elsewhere; a listing that
       cannot be read counts as one). Else nothing is written: the locks go, so a writer
       still running (a checkout or abort past its index write) can finish, and the step
       is deferred to the next one. A recovery defers the same way, keeping the journal.
       On Linux every process of the checkout is visible only from the bridge's PID
       namespace or above (agents' processes run in it or below it); the bridge gives it
       to each turn as `HGL_AI_PIDNS`. A step in any other namespace (a command sandboxed
       in one of its own, as Codex runs each) or given none defers the same way: the
       bridge's step at turn end, which runs in that namespace, makes the decision.
     - The commit is pinned (`refs/hgl-ai/owed/<local>`, kept until origin holds it) and
       journaled in `work.json` (`committing`).
     - The branch moves by compare-and-set from the head read, only with no unmerged
       entries and the merge state exactly the journaled one. `HEAD.lock` alone is let go
       for that update (git locks HEAD to log it) and taken again; HEAD no longer on the
       task branch then, its lock busy, or the update failing with the branch still at the
       parent (its ref locked for a moment), fails the step with the journal kept.
     - Then, with the merge state still the commit's and the index still the one it was
       made from (by SHA-256), the private index is renamed onto the index; then the
       commit's own merge state goes (a `MERGE_AUTOSTASH` saved to the stash list first, as
       `git merge --quit` saves it).

     Refused before the branch moved, nothing changed and the journal goes. The journal is
     replaced by the debt only after every ancestry check, in one write. The next step
     finishes a journaled commit first, the same way and under the same locks (HEAD
     verified under `HEAD.lock` before anything is written): on the branch, or at its
     parent with every path it changed as it left them in the tree, it is applied and
     finished; otherwise the branch is left. It is owed in every case, and a
     HEAD lacking it is refused. Every ancestry lookup the record needs (against the owed
     and the pushed commit) runs before the journal goes; one that fails fails the step
     and keeps the journal and the debt. No reflog is read. The patch is read with
     `--submodule=short`, and a gitlink's directory has no size; its file sections pair
     with `--name-status -z` entries (a typechange is two sections of one path), and
     counts that differ fail the step. Refused, with the files or lines named (bounded,
     escaped): an empty message; unmerged paths; conflict markers, of each path's
     `conflict-marker-size`, in a merge's resolution; a file or added line `[github]
     hygiene_files`/`hygiene_lines` matches; a file over `[bridge] max_file_bytes`
     (default 5 MB). HEAD detached or on another branch, or a rebase, cherry-pick, revert
     or bisect in progress, is blocked. At turn end the tree stays as it is, and
     `work.json` `held` records why for the next prompt.
  6. A commit the agent made on the tree's branch is adopted and pushed. A push is
     `git push origin <head>:refs/heads/<branch>`, never forced, made only when origin's
     branch lacks HEAD. HEAD is written as owed (`pending`) after the commit and before
     origin is read, replacing only a debt it holds, and cleared once origin holds it. A
     step stopped between the two finds origin holding the commit and
     pushes nothing again; one stopped before the push pushes once. A branch pushed by the
     turn itself is not pushed again.
  7. Origin's branch with commits HEAD lacks refuses the push: the commit stays local and
     `held` names both commits; the commit stays owed. Each step's outcome replaces
     `held`. `pushed` and `pending` belong to one branch (`work.json` `branch`); a tree on
     another branch starts them anew.

## 6. Seats and failover

- **PROTO-16 — Binding.** A seat binds a role to a runtime (`claude`, `codex`,
  `agy` or `kimi`) and a model on one host, in that host's configuration. Its record
  in `HGL_HOSTS` advertises role, runtime, model family and memory budget.
- **PROTO-21 — Task class.** An `assign` carries the task's class (docs/roles.md §3);
  only `assign` and `sendback` carry one. The class picks the seat, not the model: a seat
  runs its own binding (and its fallbacks, PROTO-17) whatever the class. The bridge records
  the class, with the stream sequence of the note that set it, in the task's `task.json`
  and `HGL_TREES` record, and the turn's prompt names it. An `assign` sets it; a `sendback`
  with a class only moves it up, never down (ROLE-15); a note no newer than the one that set
  it (an older note delivered again) changes nothing. A tree made anew for a task begun
  elsewhere (another host or seat) takes the class of the task's record set last, unless
  the note that made it carries a class: that note moved the task (`gh sendback --class C
  --to SEAT`, ROLE-15) and its class is the task's there. A kept tree that a newer handoff
  reaches takes the class set last, if newer than its own (hgl-ai#55). When another tree
  took a handoff in between, the first newer one moved the task back, and its class, if
  any, is the task's. Two trees of a host never share a local branch: a tree made while
  a live tree (the branch checked out, or named in its `task.json`) has the task's branch
  takes `<branch>@<seat>`, which pushes to `<branch>` and goes with the tree. It starts at
  the pushed task head like any new tree (PROTO-14); the other tree's unpushed work stays
  there until that tree pushes or its removal salvages it. Before every turn of an
  implementor tree, new or kept, `HEAD` must be on the tree's own branch and the pushed
  task head an ancestor of it. A successful listing without the exact `refs/heads/<name>`
  means the branch is unpublished. A listing or fetch error holds the notes.
  A kept tree fast-forwards to the pushed branch, keeping its
  uncommitted changes; when `HEAD` is detached or on another branch, its branch has
  diverged, or such a change is in a file the pushed commits change, no turn runs: the
  notes are held and retried, and the bridge sends the controller one `blocked` note
  naming the tree and the files. Each `HGL_TREES` record carries the
  stream sequence of the note that made its tree (`seq`) and of the newest `assign` or
  `sendback` a turn in it ran (`handoff_seq`; a reused tree takes the later one, hgl-ai#44):
  the seat of the task's implementor tree with the newest handoff (else `seq`) is its current
  seat, and `gh approve` and `gh sendback` without `--to` go only there (`landed` and
  `closed` still reach every seat that has a tree, PROTO-14).
  For admission, `notes_stream` in the task file, tree and active turn records
  the creation time of the delivery's notes stream in Unix nanoseconds.
  Compare the stream first, then the handoff sequence. The turn's `through`
  cursor includes ordinary follow-ups. Only an `assign` or `sendback` advances
  `handoff_seq` and proves ownership. A later handoff leaves the creation
  pair (`created_stream`, `seq`) intact. Only a class-setting note advances
  (`class_stream`, `class_seq`). Bind a legacy class sequence to the
  checkout's existing `notes_stream` before advancing the handoff. Without
  either stamp, preserve sequence order on the first stamped delivery
  to a kept checkout. A fresh checkout inherits the unstamped predecessor's
  class without its cursor. Its creating Assign or Sendback can set a class.
  Keep `assign_done_stream` and
  `assign_done_seq` together through tree merges. A later Sendback cannot
  change the origin of a completed assignment. Preserve the origin on
  republication and remap host keys in `notes_streams` even when relabel
  resumes after source removal. If a copy survives stream replacement before
  source removal, verify the whole copy before retaining its inferred origin.
  A relabel preserves the checkout's displacement even while both copies exist.
- **PROTO-17 — Failover.** A seat may list fallback bindings. A quota refusal
  is known from the CLI's structured output (an error event or result and its
  status), never from text on stderr. On one, the bridge holds the notes and
  moves the seat to its next binding whose family keeps ROLE-11 for the refused
  turn's task: a review keeps its family; an implementor's task keeps a live
  reviewer family that is none of its authors' (the families its turns ran on).
  It tells the controller, and returns the seat to its primary after
  `limits.failover_cooldown` (default 1 h). With no such binding, the notes stay
  held (PROTO-8). The bridge also publishes the refusal to the login's usage history
  (§10). The merge gate checks ROLE-11 again (PROTO-19).

## 7. Receipts

- **PROTO-18 — Desk receipt.** Facts only: exit code and report location. (The desk
  is not part of this repository; the format is fixed here for its receipts.)

  `[desk] Sets: hgl-compiler#<PR> at <HEAD8> on main <MAIN8>, exit <CODE>: <report>`

  | Exit | Meaning |
  | --- | --- |
  | 0 | Sets ran; difference report written |
  | 3 | `head` does not merge onto `main` |
  | 4 | Build failed |
  | 5 | Another desk run holds the lock |
  | 6 | Not enough free disk; stopped |

- **PROTO-19 — Review receipt.** JSON in the body of a `receipt` note:

```json
{
  "repo": "hgl-compiler",
  "pr": 919,
  "head": "451063637974dbc2c0ce9847fac3c5d97f8a04be",
  "main": "6f7b07a09c5fd1fca77376285de7ebf3c9d97981",
  "reviewer": "r1",
  "family": "claude",
  "model": "claude-opus-5-5",
  "verdict": "clean",
  "evidence": "Merged onto main. 34 programs: 21 accept, 13 reject ...",
  "limitations": "Linux C++ target only.",
  "findings": [{"rule": "PC-12"}],
  "disputes": {"PC-10": "false-positive"}
}
```

  For a clean GPT review of GPT-written work, end `evidence` with a separate
  line, `second family: needed` or `second family: not needed (reason)`.
  Give a nonempty reason in parentheses for the latter. The receipt records
  this recommendation. If item 2 is missing, `land check` shows the latest
  GPT reviewer's waiver reason at that head for manual review. It does
  not count toward landing. An absent or malformed line leaves the receipt valid.

  For a stack delta, the assigner uses `note send --kind review --review-base SHA`.
  The receipt's `review_base` must match that full diff predecessor in the
  typed request. It must be reachable from current `main` before landing.
  Full reviews omit `review_base`. The separate `--base` selects a checkout
  branch or commit and defaults to `main`.

  `findings` and `disputes` are optional. In each finding, `rule` is an
  existing pre-check ID that should have caught it. Omit `rule` for an
  uncovered finding. Mark every disputed ID `upheld` or `false-positive`.
  On tier 1, the controller sends the same receipt to the controller inbox
  with the screened head and main and the dispute decisions.

  `verdict` is `clean` or `findings`. `family` is the model's vendor family
  (for example `claude`, `gpt`, `gemini`, `kimi`), which the controller checks
  against the author's. `hgl-ai note send --kind receipt` requires this JSON or
  the batch form below. In a review checkout, the CLI checks the PR number
  against the assigned review task. The coordinator alerts the sender and
  controller when it encounters an invalid review receipt in either inbox.
  The merge gate reads receipts from the controller's and coordinator's notes in `HGL_NOTES`
  (14 days): `receipt` notes whose body holds this JSON (alone, or inside text or
  a fenced block) for the pull request, whose `reviewer` is the seat that sent
  the note. The bridge stamps the sender's role, family and model in the
  envelope's `receipt_identity` field. The stamp must match the receipt.
  For a reviewer the bridge also stamps the resolved turn's effort, when
  configured, in `receipt_effort`. The note signature and deduplication ID
  cover this field. Its absence supplies no historical effort evidence.
  For GPT-written work, verify an independent review at the full current
  head and main or an eligible delta. Model and effort record who reviewed
  the change. Selection preferences never require a second round. A later
  finding blocks until an eligible clean answers it. Order verdicts by the
  retained original sequence, including after forwarding and confirmation.
  A bound finding survives reassignment.

  Authenticated intake and configured reviewer keys still verify direct
  originals. In the controller inbox these can supply repo and PR in the
  body alone. Shared intake also accepts a bridge original with a matching
  live Reviewer on exactly one authorized host, role, family, model and effort.
  Verify the publisher against
  the hub's public user registry and configured bridge membership. Verify the
  controller or coordinator's typed assignment independently. A signer hint
  or live advertisement alone grants no authority. Missing or ambiguous
  bindings fail closed. A reviewer pin covers only the reviewer. Automatic
  selection checks the routing connection's signing key against the
  configured coordinator binding. At final dispatch recheck the publisher
  bindings and retained Notes count.

  The bridge signs `receipt_checkout` with the selected member's Notes stream
  creation time in nanoseconds (`stream`), request sequence, checkout ref and
  resolved commit. For a clean in a Forgejo repository with the owner bar,
  the bridge also records the ID of the live exact-head owner approval it
  observes at issuance, when available, in `receipt_checkout.owner_approval`.
  The draft cannot supply this field. After JetStream acknowledges the original
  receipt, the bridge reads the decision again. If the same approval is live
  and its last update predates the stored receipt second, the bridge includes
  the original Notes sequence, sender and kind in the existing receipt event
  and signs it with the receipt key. A duplicate send cannot confirm it.
  Match the checkout to the current stream, assignment,
  reviewer, repo, PR, head and receipt `main`. Reassignment invalidates an
  old turn. Under #2335 a signed statement predating checkout stamps can
  establish completion for a unique full assignment. Check any identity and
  effort stamps it carries. A signed controller handoff to the operator
  can confirm that original verdict at the same revision and projected Git
  tree. Neither a Land request nor a forwarded copy supplies approval.
  The authors' families are those the bridges record in the task's
  implementor trees (`families` in `task.json` and `HGL_TREES`).

  Architect sign-off uses the same JSON with `"kind":"signoff"` and
  `"verdict":"clean"`. `gh signoff` posts one comment at the full head before
  sending the receipt to the controller. The gate checks the sender against the
  registered architect role and family, including when the architect authored
  the PR. Sign-off applies to the recorded head and can carry through
  verified, conflict-free ROLE-11 merges that leave the PR's own diff unchanged.
  An explicit forge approval from the owner at the current head also satisfies the gate.
  Independent review still applies when `review_receipt` is enabled.

  The owner-question gate covers the PR, the forge's closing references, explicit
  `--closes`, and, for same-repository PRs, registered and recorded task
  bindings and issue numbers from the branch. A configured label or an open
  `HGL_THREADS` question blocks landing. Failed reads block landing. If only
  the branch names an issue and its initial label read returns 404, the gate
  still checks hub questions for that issue. `hgl-ai ask` in a task tree uses
  that task's `repo#number` when `--issue` is omitted.

  A batch receipt has the same `repo`, `main`, `reviewer`, `family`, `model`
  and `limitations` fields. It has `batch` (the batch number), `tip` (the full
  draft head) and `members` (one `{"pr","head","verdict","evidence"}` object
  per member). The `receipt` note names the draft PR as its issue and the
  integration tip as its head. The gate binds the sender, reviewer family,
  batch number, main, tip and complete member set. Each member must have
  recorded author families, all different from the reviewer's.

- **PROTO-22 — Build receipt.** A builder answers a `build` job with a `receipt` from
  `builder-<label>` at the job's `head`, to the job's `reply_to` (`r-<id>`, an address no
  inbox serves; the sender reads the last note on `hgl.notes.r-<id>`) and to its `notify`
  seat. The body is the build summary as JSON (`docs/build.md` BUILD-4):

```json
{"v": 1, "id": "20261127-083000-3fa9c1", "repo": "hgl-compiler", "head": "8a5c...", "host": "lab1",
 "platform": "linux", "executor": "local", "status": "fail", "steps": [{"name": "test", "status": "fail",
 "exit": 101, "wall_ms": 81000, "cpu_ms": 302000, "peak_bytes": 3650000000, "cap_bytes": 34359738368}], "errors": [{"step": "test", "file": "src/lib.rs", "line": 10, "col": 5,
 "code": "E0308", "message": "mismatched types", "count": 1, "start": 1234, "end": 2345}],
 "errors_total": 1, "tests": {"passed": 120, "failed": 2, "skipped": 3, "failures": [...]},
 "warnings_total": 4, "warnings": {"unused_variables": 3, "dead_code": 1}, "log_dir": ""}
```

  `status` is `pass`, `fail`, `not-run` (a missing prerequisite), or `stopped`.

## 8. Shared state

`HGL_STATE` keys match `^[a-zA-Z0-9_./=-]{1,64}$`. An empty value deletes.

| Key | Writer | Content |
| --- | --- | --- |
| `main` | controller | `updated <UTC>`, then `<repo> main <sha>` lines and the wrapper's pins. Rewritten after each merge. |
| `prs` | coordinator service | `# read <UTC>`, `# cost <n> remaining <n> resetAt <ISO>`, then rows `REPO NUMBER HEAD draft\|open BOT UNRESOLVED CHECKS UPDATED`, each followed by `# pr REPO NUMBER PASSED TOTAL` (checks passed and in all; none without a rollup; a reader skips later fields). `# taskpr REPO ISSUE PR` associates a task with the same-repository open PR on its implementor tree's current branch. With a train, then `# pipeline <UTC>` and `# car <JSON>` lines (below). A complete scan may add `# train-idle<TAB>REPO` to defer empty train discovery for five minutes. Stale after 15 min. |
| `authors.<repo>.<number>` | coordinator under its routing lock | Append-only authorship for a pull request or issue number. Sorted `task ISSUE` and `family FAMILY SEAT MODEL` lines retain every known contributor. Use `-` for an unknown model, `family FAMILY` for a family without a known seat and `seat SEAT` for a contributor without a known family. CAS union only, with no head, narrowing or deletion. |
| `authors.through` | coordinator under its routing lock | The controller-inbox sequence through which stamped Readys are in the authorship ledgers, with its notes stream, inbox and a digest of the note intake settings. A change to any of these, or an unreadable value, replays the inbox. |
| `coord.gate.<repo>` | acting train passes | JSON array, at most 64: the gate's last result per pull request (head, base, word, retry, approved, building, one-line reason and line, redacted and bounded). Written under the landing lock; the `# car` lines are made from it. |
| `train.<repo>` | acting train passes | Console mirror (and legacy migration source) of `landing.<repo>.t`, written under the same landing fence so the `viewer` user's `train.*` watch stays current without letting a superseded holder overwrite it. `train.order.<repo>` is the separate preferred order beside it. |
| `coord.routing` | coordinator service | Note cursor, pending review route and controller digest. The coordinator saves progress under `lock.coord.routing`. |
| `coord.atready` | coordinator service | Note cursor, and per pull request (`<repo>#<pr>`) the head whose gate builds a Ready asked, its `main`, verdict names and the names settled. Optional `reused` maps each joined verdict name to its original `head` and `base` SHAs. A look finds obsolete builds from dispatch intents and the forge. It reads and drops an older release's `stopping` list. The coordinator claims by compare-and-set before the ask, retries an unfinished ask after 60 s and drops the claim when every verdict is settled or 48 h after the ask (BUILD-15). A claim with a recorded `main` and no requested verdicts stays unasked while the projection owns the head and can retry when released. |
| `landed.log` | controller | `<UTC> <repo> #<pr> <merge sha>` per merge, followed by a tab and the review record JSON. Readers also accept older four-field rows. |
| `hold` | coordinator, controller | The coordinator alerts the controller and holds until reset at 20% of the GraphQL limit or the configured point floor, whichever is higher. Defer every call that can wait. |
| `mode` | controller | `normal` (default) or `drain`: finish in-flight work, take nothing new. |
| `dispatch.hold` | `hgl-ai hold` (operator, controller) | JSON `{"next","holds":[{"id","host","seats","reason","by","at"}]}`, written by compare-and-set (hgl-ai#1154). A hold covers a seat when its `host` (if any) serves it and it names the seat or, naming none, any seat but the controller. A covered seat's bridge delivers no notes and starts no turns: queued notes stay unacked, kept alive and in order, and are looked at once it clears; a turn killed under it is held, not naked. A value that does not parse, or cannot be read, holds every seat but the controller. Each bridge reads it again every 15 s while held, and before each turn. |
| `backlog` | coordinator service | Open issues by label, the claimable queue, and `# unassigned REPO NUMBER` for open ready-labelled issues without a forge assignee (docs/owner.md §3). Every 15 min. |
| `dispatch.idle` | coordinator service | JSON observation time, idle start and delivery flags per seat, and the controller alert's seat set, generation and delivery flag. An in-flight controller note records its reserved stream position for recovery. |
| `tasks` | coordinator service | The last note about each task with a worktree: rows `REPO ISSUE KIND SENDER RECIPIENT AT`, tab-separated, sorted; then `# tree HOST SEAT REPO ISSUE implement\|review CREATED KIND SENDER RECIPIENT AT` per worktree (no path; the newest note about the task that the seat sent or got, or that went to `all`; `-` with none). Read from the notes stream every 10 s; written when it changes. |
| `sequence.<digest>` | controller, console, coordinator | Revisioned plan for one parent task, with its seat, ordered items, priority source, current PR/head binding, proofs for predecessors, generation, responder switch and the current item's start intent. |
| `sequence.<digest>.blocks` | coordinator | The responder's recorded blockers for the due item and its pending controller report (hgl-ai#1466). |
| `decisions.log` | controller, console | The controller's decision log (OWN-8): newest 2000 lines. |
| `forge.fixes.log` | forge doctor (the `forge-backup` role) | One JSON line per actual provisioning change: stable ID, UTC time, manual or scheduled trigger, the failed checks found and the change put back. Retrying the same line is idempotent; scheduled clean passes append nothing (FORGE-4, I1d). |
| `controller.runbook`, `controller.runbook.r<N>` | `hgl-ai runbook publish`, as the lander only | The controller's runbook and fleet policy, one versioned JSON document (docs/owner.md §5); `.r<N>` keeps each revision. |
| `landing.<repo>.<pr>` | `gh land`, `gh merge-if-clean` | JSON `{"head","merge","done","by","sent","uuid","last_failure","retired","branch","pins","notes_at","landed_body","config_revisions","hosted_advisory","task","updated_at"}`: what a landing has done. Written under the landing lock from right before the merge call, every write fenced (below), by the intent's state table only (crates/gh/src/intent.rs); deleted when every step is done. An optional `hosted_advisory` keeps the gate's report for the landed note. A failed request records its UUID and sanitized reason in `last_failure`. A confirmed failure retires the matching intent with `retired: true` at the same key, readable until the next attempt. |
| `landing.<repo>.closed-<pr>` | landing gate | Map of earlier closed heads to the merge SHA verified on both mains. The landing lock fences writes. |
| `landing.<repo>.batch-<n>` | `gh batch` | Review batch main, tip, member heads and tasks, draft PR, drop history and pending operation. The largest allocated number is the repository's counter. The landing lock fences writes. |
| `landing.<repo>.t` | acting train passes | JSON `{"cars","pending","left","view"}`: the durable train (cars in landing order, the pending merge/reset/sendback operation, departures with their reason) and `view.rows`, the console's rows as the last pass published them (the same JSON as a `# car` line). Written under the landing lock and fenced by the landing epoch (hgl-ai#765), then mirrored under the same fence to `train.<repo>`. Readers fall back to `train.<repo>` only while `landing.<repo>.t` has never been written. |
| `landing.<repo>.e` | the landing lock | The epoch: JSON `{"holder","at","generation","locks"}`, written when the lock is taken; its sequence is the holder's fence token. Never a record; scans skip it. |
| `landing.<repo>.p` | the landing lock | The fence check's probe. Never written on a hub that fences. |
| `botreq.<digest>` | owner bot worker | An explicit exact-head bot request intent. The owner worker uses it for recovery and removes it after recording the request. |
| `gate.ahead.<repo>` | gate requester | Coordinator ownership, ordered targets and optional head pins, trees by position, dispatch pairs and superseded running build IDs. Replaced under `lock.gate.ahead.<repo>` with a revision check (BUILD-15). |
| `landing.<repo>.q` | train writer and lease successors | Pending train or preference write under the landing fence. Replacing or clearing this intent fences a delayed train write. For a paired reorder, recovery saves the original intent revision before comparing it with `landing.<repo>.t`. A later train revision commits the edit, so recovery completes the preference CAS before admitting either successor. For a preference-only edit, recovery invalidates an outstanding CAS by advancing the unchanged value. |
| `coord.ahead.<repo>` | coordinator service | Ordered clean queue, `train.order.<repo>` and enabled train state revisions, H1 revision, main, recipe, platforms, skip paths, projections and active flag. Failed heads retain the notes generation and receipt cutoff, handled build IDs, pending notices and readmission status. Under the same lease, checkpoint failures before notification and the queue after dispatch. Recover unlisted places from H1 after interruption. With `ahead` enabled, manual gates wait for the current order revision and never replace the queue. |
| `gate.build.<digest>` | gate requester, builder for expiry | Shared dispatch intent for repo, head, main, active recipe revision and platform. Revision-checked creation selects the build ID and originating PR verdict key. A stable message ID makes dispatch recoverable. |
| `train.build.<repo>.<pr>.<name>` | older train clients, builder for cleanup | Legacy request slot. Gate clients can resume a matching dispatch. |
| `coord.disk` | coordinator service | JSON `{"hosts": {host: {level, last_alert}}, "pending": [...]}`: each low host's level and the disk reports (PROTO-26) not yet published, each anchored to the status subject's last sequence. |
| `coord.task-heads` | coordinator service | Only the coordinator writes this JSON map from build ID to `repo, pr, branch, head, sender, issue, seq`. Observations survive a missing builder heartbeat or a reoffer gap. The sequence bounds retention of never-claimed deliveries. Apply the hub permissions before enabling task stops. |
| `coord.operator` | coordinator service | JSON `{stream, checked_at, ack_floor, last_ack_at, open}`. UTC timestamps. The broker may omit the last ack time. Each open ask has `seq, repo, pr, head, asked_at, acknowledged, alerted`. `resolved` lists asks an exact PR read found closed or moved. Only the coordinator writes it. An invalid value is replaced. Recheck the live inbox and PR before acting on this snapshot. |
| `coord.fleet-health` | coordinator service | Shared JSON `{"next": N, "active": {incident key: {note_id, since, notified}}, "nightly_through": T}`. T is the last retired nightly slot in Unix seconds. Each active incident reserves one controller note ID. A pending alert resumes under the shared reservation even when the current threshold would hide it. Running overdue builds retain the incident until settlement or a host change, including after recipe evidence ages out. Outstanding queue claims can also retain a queue entry without a current finding (hgl-ai#1423). |
| `coord.fleet-health-overdue` | coordinator service | JSON `{"next": N, "active": {incident key: {fault, elapsed_secs, timeout_secs, delivery_id?}}}`. The recovery entry stores the original overdue observation and fault before projection to the shared ledger or publication. If handoff finds a different pending shared reservation, `delivery_id` preserves that broker ID for both publishers. A shared delivery flag or retained note is delivery evidence. Settlement removes the recovery entry. Deploy retention support with scheduled recipe thresholds disabled first. Once enabled, the rollback target must also have retention support (hgl-ai#2172). |
| `coord.alerts` | coordinator service | JSON array of pending alert notes and delivery metadata, saved before `prs` advances. Retries run during holds and forge read failures. The queue retains at most 100 entries within the state byte limit and reports oldest-entry drops. Five failed sends replace an alert with a dead-letter note for the controller. |
| `coord.intake` | coordinator service | JSON scan time, recent opening event IDs, and any pending triage note. The cursor and pending note are written together before delivery. |
| `verdict.<repo>.<pr>.<name>.<pair>` (also in `HGL_VERDICTS` during migration) | builder service (`builder` hub user only) | `<head> <main> pass\|fail\|not-run\|running <build id> <builder> r<recipe rev>[@<delivery>] [until=<UTC>\|tree=<40 hex>] [scope=full] [scope=release] [base-tree=<40 hex>] [reason]`: a gate build of `head` merged onto the `main` commit, on the platform `name` names, under recipe revision `rev`; `<pair>` is 24 hex digits of SHA-256 over `<head> <main> r<rev>` (docs/build.md BUILD-15). `pass` and `fail` are final in their key; `until` bounds `running`. On `pass` and `fail`, optional `tree` identifies the prepared checkout’s root tree, `base-tree` the root tree of `main` (hgl-ai#2932), and `scope=full` marks a full verdict: every step ran, none left out by path, in the key whose `<pair>` is over `<head> <main> r<rev> full` (hgl-ai#1073). A cold comparison verdict uses `<head> <main> r<rev> cold`, or `cold full` for a cold full build, so it sits beside and never displaces the warm verdict (hgl-ai#1066). The gate reads only the key of the pull request's head, the current `main` and the current recipe. Purged by a builder once the forge reports the pull request merged or closed; swept 15 days after the hub wrote it. |

The coordinator records every stamped Ready directly into its addressed number and stamped
task ledger before routing filters or cursor advancement, without a head or PR lookup. Each
round fills every live tree's task ledger, binds PRs only from PR-addressed stamps or trees
on their branches, and adds trusted Ready-comment families without binding tasks.
Each ledger retains every known seat from stamped senders, implementor trees and
signed Ready comments, including multiple seats in the same family. Manual
routing (the coordinator is the controller's seat or a reserved address) records the same
and routes nothing. From the inbox, an implementor can retry Ready for an open PR
without a task tree. This uses the existing authorship ledger and Ready comment.
A comment declares a family only in a whole field: `family gpt`, `GPT
family`, or a family beside its `<family>-` model; a model alone declares none, and an
invalid declared value supplies no family. The trusted signer remains excluded
from review even when the family is missing or invalid. The gate
requires the PR ledger's own task line, then reads PR and task ledger families and seats plus live
implementor trees of those tasks, `closes`, and the current PR branch. A missing task line,
empty author set or malformed ledger blocks; neither merge nor close deletes ledgers.

Builders write verdicts to both buckets until cutover. Gate readers prefer a final `HGL_VERDICTS` verdict, then a final legacy verdict; otherwise they use the newest matching non-final copy by the hub's write time. Only builder users may write either copy.

For a failed gate, `HGL_VERDICTS/verdict.<repo>.<pr>.rerun.<failed-id>` lists
up to eight space-separated candidate build IDs (BUILD-15). On every attempt
the publisher reads its run revision, reserves its ID by index CAS even if
already listed, then commits the run at the observed revision. At capacity
the builder keeps the verified winner and evicts the oldest other candidate.
If that candidate could become the winner, the builder first advances its
run revision by copying the exact row or marking an absent key deleted.
A racing publication either retries its reservation or invalidates the
eviction. The builder and readers require a protected
`completion.<seq>` matching the failed verdict and its exact key, even if the
verdict came through the legacy mirror. Without it the failure stands.
Readers verify the winning run against its own protected completion and
check inputs and coverage. Its delivery must exceed the failed gate's. Re-offers
use their new delivery. A path skip needs the same exclusion in the gate
completion.
Each passing run links back to the failures it retried. Retention keeps these
runs until PR cleanup removes the index. Land verifies an older citation against
its own protected completion even after its ID leaves the index. A verified replacement can
account for a cited failed ID even if the failed row was already trimmed.

`# car <JSON>` is one pull request scheduled to land, for the console's page; the same
rows are in `train.<repo>`'s `view` (hgl-ai#735): per
repository with a train, the cars in order, then open PRs in preferred and Ready order,
then open departures waiting for a Ready. Fields: `repo`, `pr`, `position`, `car`,
`preference` (optional rank in the admission preference list),
`head`, `base`, `tier`, `author`, `state`, `why`, `receipt`, `bot`, `builds`
(`platform`, `state`, `builder`, `job`), `since` (this state at this head),
`ready`, `gate`; absent ones are unknown. The coordinator writes the lines in
the same write as the table, before the round's train pass, from that round's read
and the hub state the previous pass left, with no further forge call. What a pass
does shows from the next round. A gate result and a verdict count only at the
current head and base, a receipt only at the current head. Lines that cannot be
made stay as they were. A reader of the rows skips them.

`# conflicts N checked M` records the Git merge-tree counts for the poll and
appears in the routing digest. The train requests a merge only for its next
conflicting car, against the proposed main from the cars already stacked.
The request names the conflicting paths and commits. After 30 minutes at
the same head and position, the coordinator alerts the controller once.
Train poll routing events use trigger zero and an ID derived from the PR head
and proposed main.

`BOT` is `clean`, `findings`, `running`, `requested`, `none` or `limit`. `requested` means an owner-authored bot request marker for this head was seen; `none` is pending a request. The coordinator samples early and late comments, so the request command also checks all comments before posting. `CHECKS` is
`pass`, `fail`, `pending` or `none`. A `#` line a reader does not know is skipped,
so the `# pr`, `# taskpr` and `# tree` lines are invisible to older readers.

Intake scans open issues and PRs across `[github].repos` every 15 minutes under
`hold`. The first scan looks back 15 minutes. Later scans resume from the saved
time with a 15-minute overlap to catch updates during pagination. Forge
readiness labels, assignees, review requests, assignment notes and registered
work suppress duplicate intake. A same-repository PR with a registered
implementor branch is attributed to the fleet. Other PRs are flagged for
controller routing. Empty rounds send no note. Pending notes are retried with
the same message ID.

`HGL_LOCKS` holds leases, `{"holder", "acquired_at", "token"}`, created only if
absent, rewritten every minute while held, deleted by their holder; one not
rewritten within `max_age` expires. `token` is random per acquisition (and
take-over), so a lease's value is its own even against the same holder in the same
second; a reader treats a record without one (an older writer) as token `""`. A
rewrite or delete is a compare-and-set at the holder's revision; one that finds the
key moved and the record, token included, still its own (a rewrite whose answer it
never saw) takes that revision once, so only another record, or none, is a lost
lease.
`builder.<label>` is held by the one process serving that builder (`docs/build.md`).
`lock.land.<repo>` requires the lowercase repository key. Other spellings are
refused before lease acquisition so they cannot replace the same build epoch.
`gh land`,
`gh merge-if-clean` and `gh release watch` hold it from before the gate until
the merge, `landed.log`, `main` and the `landed` notes are done.

For delegated landings the controller calls the fixed sudo helper with the
repository, PR, head and main SHA. The landing user runs the gate and owns
the lease through bookkeeping. After a branch update, it accepts the new head
only if its ordered parents are the requested head and pinned main and its
tree matches Git's clean merge. It runs the gate again on that head.
After the gate passes, it records the intent and reads the owner's latest
decisive review. An outstanding changes request blocks landing across pushes.
Otherwise it reuses the owner's approval at this exact head or
submits an `APPROVE` review with `commit_id` set to the gated head.

Before approval and again before merge it reads the PR head and base branch,
reads `git/ref/heads/main` independently, and confirms the lease. The merge
PUT pins the same head and obeys repository rules. An observed racing push
triggers dismissal of the gate's identified approval for the old commit.
Only the approval, merge, and dismissal of that stale approval use the
owner's token. Reads and bookkeeping use the bot.

Every landing lock first installs its epoch in `HGL_BUILD/landing.<repo>` (lowercase
repository), using the revision read before lease confirmation. Release imports and
the bump report with its status cursor check this epoch and their target revision
against one `HGL_BUILD` stream sequence. A publish asserts that sequence with
`Nats-Expected-Last-Sequence`. A conflict requires a fresh snapshot of both keys.
Thus a successor fences those writes before it can prepare a tag or move main.

The landing lock fences the landing record (hgl-ai#123, the fencing design). Taking it
writes the epoch `landing.<repo>.e`; that write's sequence is the holder's token. A lease
is bound to the identity of the `HGL_LOCKS` it was taken in, its stream's creation time
(`locks` in the epoch): a bucket made again, or a fresh store, restarts its revisions, so a
lease's refresh, its release and every record write first check the bucket is still that
one, and under another the lease and token are never ours (`LeaseLost`), an equal revision
included. The epoch also names the lease's generation (the `HGL_LOCKS` revision that
created it). Each attempt to install it reads it, then confirms the lease ours, then writes
by a compare-and-set at the revision read; a later generation in the same bucket stops the
landing. So a delayed former holder cannot install its epoch after a later holder's. Every
write and delete of a `landing.<repo>.<pr>`, `landing.<repo>.batch-<n>` or `landing.<repo>.t`
record publishes with
`Nats-Expected-Last-Subject-Sequence: <token>` and
`Nats-Expected-Last-Subject-Sequence-Subject: $KV.HGL_STATE.landing.<repo>.*`, and its
sequence is the next token. The `train.<repo>` console mirror publishes with the same fence
headers (without advancing `<token>`, as it sits outside `landing.<repo>.*`). The filter is one token, so a repository `alpha.docs` is not
under `alpha`'s. The store refuses the write (error 10071) once any other write under it
came first: a later holder's epoch, or a manual `state put` or `state del`. A refused write
stops the landing (`LeaseLost`) and is never retried. A write that gets no answer is the
hub unreachable (exit 10) and leaves the token unknown, so nothing more is written. The
header is nats-server 2.11.0's (nats-io/nats-server#5281), and 2.11.0 to 2.11.6 can skip
it by header order (fixed in 2.11.7). On each server a connection is on, before a fenced
write there, it checks the server is 2.11.7 or later and that a deliberately stale fenced
write to `landing.<repo>.p` is refused; taking the lock, or the write, fails when either
check does. It is a precondition of landings that the hub never goes below 2.11.7 while
one runs. Hold landings and wait for active landings to finish before recreating or
replacing hub stores. `hgl-ai doctor` fails a hub below the floor (`hub version`). The
epoch, probe and train keys fit wherever a record key does. `landed.log` and `main` are global
keys, not fenced. `landed.log` gains a line (from a confirmed merge) and
is trimmed in one compare-and-set, with nothing written when the line is there. `main` is
written at the revision read before the forge was read (a deleted key's included). The hold
and the lease are checked before each forge request for it. A conflict on either reads
again and recomputes, so a late writer leaves a true value.

One landing verdict decides what a landing may do (`landing::verdict`, the rules in
crates/gh/src/landing.rs). It is made from the pull request, the landing record and
`landed.log`, read at three points under the landing lock: on entry to each attempt (the
dry run reads the same, so it says what the run does; the gate decides on this pull
request read, with no read of its own); right before the intent is written (the record and
the log again); and after the merge request (the pull request, then the lease confirmed,
then the record and the log, then the write of the merge, nothing between). A lease lost by
then writes nothing: the record may be the next holder's. `I` is the head the
record's intent names, else the head asked for; the claims are the record's merge and
every `landed.log` line for the pull request. A failed read is `PARTIAL` only with a merge
evidenced, else the error. A record that cannot be read, or two different merges claimed,
is `BLOCKED` before anything the forge shows. Merged at another head or base is `BLOCKED`.
Merged as intended with no merge commit shown yet is `WAIT`, whatever the merge request
said. Merged as intended with every claim naming its merge commit is confirmed: its
record's steps are finished, or it landed earlier, or (no record, no line) it is adopted at
the head asked for only. Not merged with a merge claimed, or closed, is `BLOCKED`. Open with
nothing claimed: a merge may be asked for; after the request, refused is `BLOCKED` and its
intent goes, anything else `WAIT`. Every verdict but a confirmed merge and a refusal keeps
every record as it is, and no step after a merge runs without a confirmed one. A pin record
whose verdict is neither confirmed nor "may merge" stops `gh pins sync` (not landed), so
the source landing stays `PARTIAL`. The pins are reported current only after the pin
records are assessed again under the wrapper's landing lock, taken without waiting: a
held lock, or a pin merge recorded since the first scan, is `WAIT`, the source `PARTIAL`. A `landed.log` line written by hand between the second
read point and the merge request cannot be excluded; the third read point then blocks with
everything kept.

The service records the staged SHA and `before_push` under the landing lease.
Under that fence it writes `pending` to
`controller.runbook.lander.submission.<store>.<repo>` when that key fits
HGL_STATE. For longer keys, keep the same prefix and replace `<store>.<repo>`
with the first 20 bytes of the full key's SHA-256 digest encoded as unpadded
base64url. The resulting key is 64 characters. Each fenced state write
uses a fresh JetStream message ID so that overlapping account imports
deliver one revision and a later call checks the fence again.

The store is the creation time of the HGL_STATE stream in Unix nanoseconds,
read before and after the write. A change stops dispatch. Clearing `before_push` saves
both the store and revision with the staged SHA as `submission_id`.
Only then does it make the final hold, Notes and lease checks. If a check
stops dispatch or Git explicitly rejects the exact ref update, the worker
can replace that revision with `stopped <revision>` even after lease loss.
The compare-and-set targets the original store's key even if a replacement
stream reuses the revision. Recovery accepts a stop only in the issuing
store. Revision-only journals lack that proof. Each repository uses one
slot per store because a pending dispatch fences fresh submissions.

The original flag or a matching stop record rules out acceptance of that
attempt. A lost reply, absent status or missing checkpoint leaves the
outcome unknown. In that case seeing the original base again cannot exclude
a successful push. This also applies to older records without proof of a
stop. Recovery waits for the merge or a competing advance from the same
base that rules out the conditional push.

Before replication the service records primary confirmation on the exact
dispatch. The ask also saves the merge SHA with its partial result. Either
checkpoint keeps recovery active across withdrawal or a stale primary read.
Retiring unpushed work requires evidence that submission stopped or lost
the base, both readable main histories excluding the SHA and no forge
acknowledgement. A missing temporary ref alone decides nothing. Repair and
acknowledgement require the original base and head as ordered parents.

If both hosts hold the staged merge and the original head closes or changes
base without acknowledgement, the service keeps `closed_stage` in the PR's
landing record. This closed state preserves the ask and merge SHA after the
ask expires. Only an acknowledgement of that SHA at that head into `main`
allows the landing steps for that push to run. A retarget never authorizes
mirror repair. A reopened PR at a new head into `main` goes through the
normal gate. Once the old ask is inactive, the gate saves its head and SHA
under `closed-<pr>` before replacing the intent. The archive guards against
conflicting acknowledgements even if the new attempt fails or retires.

The other record states (crates/gh/src/intent.rs, the table on hgl-ai#123): none; an
intent, new (written by this attempt, no request of it may be in); an intent, sent (a
request got no answer or was accepted; never cleared), with `uuid` only when its first
request was accepted, recorded before it is polled; merged. `by` is its owner,
`controller` or `coordinator` (a record without it is the controller's); only the owner
sends the merge request, writes the merge and runs the steps after it. The controller
takes over the coordinator's intent at the head it lands (`by` only) on entry, before its
gate; a takeover not written stops it. Never the reverse. Another lander's merged landing
is `BLOCKED` before any forge call; a merge with no record and no `landed.log` line is
adopted by the controller's commands only. Only a 4xx answer read to the merge request is
a refusal, its status as the provider reports it; a success that says `failed` with an id is
accepted as that id and polled; only HTTP 409 naming this head adopts a
pending request, and only as pending (its poll gives its result). EOF, a timeout, 5xx or
an unclear status makes the intent sent; a queued request is not a failure. A refusal
deletes the intent only when it is this attempt's and not sent, or when the forge failed the
very request it records; an intent from an earlier attempt, or one whose earlier request
got no answer, is kept. Refused credentials and a rate limit (HTTP 429 included), on the
request or its poll, go to the caller with the intent kept. An intent at a pull request
merged otherwise or closed, with nothing claimed, or open at another head, is obsolete:
any lander deletes it, on entry or after the request. A pull request read without
`state`, `merged`, `base.ref` or `head.sha`, or merged and not closed, is a failed read,
never evidence; so is a comparison without its `files` list.

Every record write is fenced by the landing lock (above): a record changed by another
holder stops the attempt, the record as it is. A record the hub's claims disagree with, or
one that cannot be read, is never deleted or rewritten by a tool. Every forge call a
landing makes under its lock, reads included, comes after the lease is confirmed and the
hold read (crates/gh/src/guard.rs); a hold raised or a lease lost after that check does not
stop the one call that follows. A paginated read is one call per page, each checked; a next page that cannot be followed
(another origin, no cursor, a cursor already read) fails the read. The
pin sync's and a dry run's reads are hold-checked the same way. The hold is read again
right before the intent is written. A call the check stops is a failed read, so the result is
`PARTIAL` when a merge is evidenced and `HOLD` otherwise; an approved gate's HOLD stays
approved. A merge the forge reported or showed as intended stays evidence through a failed
read, a lost lease or a hold to the deadline: `PARTIAL`, naming a lost lock as such. A
record change that fails (fenced, refused, unanswered) is the error at once; the forge is not
asked again over it. Hub writes are not held, since they
record what the forge answered (`sent`, `uuid`, the merge, a step). An intent read from the
store is treated as sent. Row 2 (delete after a refusal) applies only to the intent this
invocation wrote, after its own first request got a 4xx. Row 6 applies only when a poll of
the recorded id said failed and the read after it shows the pull request open; a later
request's answer naming that id is not a poll. A pin source's intent owes the pins (`pins`,
from configuration, whatever the command). `PINS` is marked only on evidence read from
the forge: the wrapper's `main` pins the repository at the record's merge or a descendant.
A record is retired only when it says it may go: a valid Merged record (a head and a merge
of 40 hex digits), every step done, and `PINS` when it owes the pins. Configuration
requires lower-case repository names. Commands use the lower-case name for records,
locks and pins. With no pins configured, or none of their paths present as submodules on the
wrapper's `main`, `gh pins sync` reports success and opens no pull request.
`gh land --no-pins` and `gh merge-if-clean` on a pin source
keep the record and report "pins owed", which is not a failure. `gh pins sync`, once the pins are
current or landed, takes each such repository's lock in turn (each once), marks `PINS` on
the evidence and retires the record; `gh land` does the same through it. It marks or
retires only a valid Merged record with every step done whose merge `landed.log` does not
contradict, whatever its lander (a train landing records the coordinator's); one marked
before a crash is retired. The evidence is
read at one commit of the wrapper's `main`, and every commit must be a full id. A failure
stops the sync at once. The pin branch moves only by fast-forward; one that does not is
refused, not overwritten. A retry reuses the branch only if its tip has the exact `main` commit
as its sole parent and its root tree matches the tree built from `main` and the desired
gitlinks. The scan takes no
intent over and skips another lander's merged landing whose recorded `branch` is not a pin
branch.

Each step after the merge (`landed.log`, `main`, repository configuration, the `landed` notes, the comment;
then, for `gh land`, the pins) is recorded in `landing.<repo>.<pr>` as it is done.
The same command run again finds the pull request merged and does only the steps
not done: no second `landed.log` line, the notes with their first `created_at` and body
(recorded before the first is sent), no second comment. It reports success only when all are done. A step after the merge
that fails (pins that did not land, a forge error, a failed hub write, a lost landing
lock) gives `PARTIAL` (exit 3): the merge commit, the steps not done, the error, and
"run the same command again to finish"; the record is kept. Without `--json` the
lines of the steps done follow it. An unreachable hub is still exit 10. Before it
reads the pins, `gh pins sync` (and so `gh land`) finishes the landing of any pin pull
request (its branch the pin branch) that the forge shows merged as its record intended;
it is not left behind pins that read current. One another sync finished first
is done, and the sync goes on to the pins. Its dry run reads the hub for them too. A pull
request found merged at the head asked for with neither a record nor a `landed.log`
line has every step done then. `main` is written only whole: a failed read is tried three times, then the
landing fails; a repository with no `main` (HTTP 404) is left out with a warning.

`HGL_ENDED/<seat>.<repo>-<issue>` holds `{"seq", "ended_at", "stream"}`.
The stream creation time and sequence identify the delivery that ended the task.
A later end replaces an earlier one. A record outlives the notes stream by a day.

`HGL_ENDED/<seat>.<repo>-<issue>.buffer.<stream>.<seq>.<lease>` records
a bridge buffering an Assign or Sendback. The suffix is the SHA-256 hex
digest of the seat lease token. The bridge writes the marker before making
the delivery runnable and verifies the exact stream, seat, task and kind.
Capacity rechecks the marker against the current lease on every recovery.
Renewal preserves it. Expiry or takeover ends temporary retention, even if
an older checkpoint recorded buffering. Buffering alone cannot transfer
ownership. Admitted work keeps its slot until landing or closure.

Before planning, the bridge requires a live buffer marker and a reservation
for the exact delivery. For work outside the capacity checkpoint, it reserves
the retained delivery in `HGL_ENDED/_dispatch.starts` under the admission
write fence. A missing delivery without either reservation loses its marker
before the bridge discards it. Dispatch includes these starts in capacity
and checks their revision at publication. The coordinator clears only the
batch revision it reconciled, after publishing the durable checkpoint.

`HGL_ENDED/<seat>.<repo>-<issue>.assign` records the latest clean Assign or
Sendback handoff with the same format, retention and compare-and-set rule.
The bridge first records the exact completion at the same key with suffix
`.<stream>.<seq>.done`. A later Sendback can advance the latest handoff
while the Assign still needs tree repair. The exact record survives until
the bucket's retention limit. The bridge waits for both writes before
acknowledging successful work. On replay it finishes the shared cursor
write even when the exact receipt or checkout already proves completion.
A later cursor stands. The task stays open. A successor uses
the shared record to finish a pending tree registration after
handover. Upgrade all bridges that can serve a seat before relying on this
recovery during a registry outage. When recovering a queued assignment across
stream replacement, match both stream and sequence. Before acknowledging an
assignment, bind a legacy completion with the same sequence to the delivery's
stream only if the KV write falls after stream creation and that stream still
exists at verification. A timestamp alone cannot prove the generation once
the stream has been replaced.

## 9. Host record

Each bridge writes `HGL_HOSTS/bridge.<host>.<id>` every 30 s, and at once when it
takes or releases a seat, starts or ends a turn, or begins a handover. The hub
service supervises NATS with `hgl-ai server run`, which provisions the streams and
buckets as the admin on every start. After a hub restart restores the memory-backed
bucket with its standard TTL, the next bridge or builder heartbeat registers again;
clients have no stream-creation grant.

```json
{
  "host": "build-1",
  "bridge": {"id": "0123456789abcdef.fedcba9876543210", "pid": 1234, "upgrading": true},
  "seats": [{"seat": "w3", "role": "implementor", "runtime": "codex", "family": "gpt", "model": "gpt-6.1-sol",
             "turn": {"task": {"repo": "hgl-ai", "issue": 173}, "started_at": "20261127T082500Z"}}],
  "memcap_gb": 64,
  "work_root_free_gb": 812,
  "updated_at": "20261127T083000Z",
  "accounts_capable": true
}
```

`turn` is the seat's running turn, absent when it runs none: its task (absent for the
inbox), `"review": true` in a review tree, and when it started. `held` is the
dispatch hold on the seat (§8 `dispatch.hold`), absent when none: `{"id","reason","queued"}`,
`id` absent when the hold could not be read, `queued` the notes the bridge keeps for the
clear. `hgl-ai bridge status` and `hgl-ai hold list` print it.
`activity` is the seat's turn evidence (hgl-ai#1467), absent from older bridges:
`{"observed_since","last_turn_ended_at"}`. The host saw every turn of the seat end since
`observed_since`; `last_turn_ended_at` is absent when none has. The bridge keeps it in
`<data_dir>/bridge/activity/<seat>.json` across restarts. A gap of over two minutes in
serving the seat starts `observed_since` again and forgets the last turn.

`host` is a configured label, never a network name or address.
During an upgrade, the two bridges publish independently and transfer seats
through `HGL_LOCKS`. The heartbeat id combines the machine's lease holder id
and an instance id. Each bridge deletes its record when it exits and reaps
unchanged records of dead instances of its own machine before serving a seat.
Older bridges publish at `HGL_HOSTS/<host>` without `bridge` metadata.
`accounts_capable` says the bridge supports role accounts. It defaults to false
for older records.

Bridges remember their last confirmed heartbeat time per host in
`HGL_STATE/bridge-seen.<host>`. When both slots' live presence is gone,
`hgl-ai bridge status` shows this time as `down since` (`down_since` in JSON).
Routing and `hgl-ai hosts` continue to use live presence. A host relabel retires
the old label's sighting along with its heartbeat.

A builder writes `HGL_HOSTS/builder.<label>` with the same heartbeat and TTL
(`hgl-ai hosts` leaves these out; `hgl-ai builder list` shows them):

```json
{"label": "win1", "inbox": "builder-win1", "platform": "windows", "executor": "ssh",
 "proxy": "lab1", "reachable": true, "state": "active", "slots": 1, "busy": 0,
 "change_slots": [{"repo": "demo", "change": "pr/42"}],
 "free_gb": 410, "toolchains": {"git": "git version 2.53.0"}, "updated_at": "20261127T083000Z"}
```

`proxy` names the host that drives a remote over ssh; `state` is `active`, `draining` or
`retired`. `slots` counts the jobs it runs at once. `change_slots` lists the build slots
it holds (`docs/build.md`), most recently used first, at most 100: `change` is `pr/<n>`,
or `head/<sha>` for a job without a pull request. A sender picks the ready builder
that holds the job's change before a less busy one (hgl-ai#1065).

### Sleep and wake

A host running the hub or a controller is a main node. Set `[power] main_node =
true` in a separate client configuration on the hub machine and `portable =
true` for laptop hardware. Main nodes reject `can_sleep = true`. Their screen
and status entries identify the main node and warn about portable hardware.
Their durable `mainnode.<host>` monitor reports an unexpected sleep or a
heartbeat gap once per incident on the owner status feed, including a gap
observed only when the machine returns. Explicit sleep is tracked per reporter
until wake, exit or heartbeat expiry. Main nodes use ordinary leases.

Set `[power] can_sleep = true` on a host to reserve its current seat and builder
claims across sleep. `sleep_grace` is a duration and defaults to `45m`. Each
bridge and each builder lane writes its own incarnation in file-backed
`HGL_STATE/power.<id>`. The record includes the advertisement and the exact
acquisitions it owns. A renewal records its preceding worklist so even a late
write, timed by JetStream, leaves the original work available for recovery. The console reads the coordinator’s public `power`
projection. Legacy advertisements with no power field read as `awake`.
The projection and builder telemetry expose each member’s `power_observation`.
Compare revisions within one source (`hosts` for a direct heartbeat or `power`
for a reservation). At the same reservation revision, `effective_at` advances
from the hub write time to the heartbeat expiry in Unix seconds when the
service becomes presumed asleep. An unrelated member update leaves it unchanged.
When both buckets advertise one bridge, `bridge_power` includes the other
bucket’s latest observation as `alternate`. The page resolves revisions across
HTTP and watch within each bucket before comparing heartbeat stamps.

A sleep notification records `sleeping`. A heartbeat gap of two minutes on
a capable service yields `presumed-asleep` from the last hub write. Both carry
`since` and `grace_until` in Unix seconds. Assignment, review and build selection
require an awake service. A queued note stays in its inbox. A paused build
remains pending for `build wait`.

The coordinator maintains reserved leases through grace. A full wake confirms
the original lock bucket and acquisition tokens before clearing the mark.
Heartbeats during an announced sleep preserve its deadline. The platform hook
must quiesce child processes before reporting sleep and may resume them only
after an awake confirmation. An expired wake stops the old runtime. A missed
OS hook leaves scheduling of already-running processes on wake to the OS (#414).

At expiry the coordinator freezes the worklist by revision, releases only matching
acquisitions and notifies the controller for each displaced tree. The controller
reassigns through the existing task path, which starts at the pushed branch.
The seat’s end sequence fences the displaced turn’s admitted deliveries and
leaves later inbox notes queued. The
returning bridge salvages the displaced tree generation under its seat lock.
Each interrupted build is reissued with its original id, head and base to another
builder of its platform, or receives a final `not-run` summary. Durable build
handoffs fence old deliveries. The coordinator changes the run revision and
records its destination together before publishing the replacement request.
The builder commits the final run before sending receipts to the requester and
notification seat. A failed commit leaves the saved result available for retry.
After handoff, waiters check the builder and the build-note sequence in the
receipt’s JetStream message ID. Expiry without a replacement publishes a distinct
terminal receipt for the retired sequence. Only empty polls count toward the
missing-builder limit, and each handoff starts a fresh count. On a sleep-capable builder, status
reads the hub’s committed summary while local logs remain available.
A gate verdict carries the stream sequence of its build request. After handoff,
the gate and builder accept a verdict only from the destination with a sequence
above the last displaced delivery. An untagged verdict remains valid for a build
that has never moved. Gate observers follow the same build id through each handoff. Clean shutdown
clears the incarnation by revision.

## 10. Subscription usage

The bridge requests background collection after a turn for its runtime, coalescing pending
requests and waiting at least one minute after each collection. With no turn it collects
again 15 minutes after the last run, only for primary and fallback runtimes of the seats it serves. Quota events are published independently and drained
on shutdown. `hgl-ai usage collect` also runs it by hand. The collector reads each
selected runtime of the host's agent user without a model turn:

| Runtime | Limits | Account id |
| --- | --- | --- |
| `claude` | `claude -p "/usage"`: `Current week\|session (<scope>): N% used [· day <n> of <m>] · resets <time> (<zone>)` lines; the breakdown after them is ignored | `orgId/email` of `claude auth status` |
| `codex` | the newest `rate_limits` (by event time) over the recently written `sessions/**/rollout-*.jsonl` under the Codex home whose `session_meta` is of the account; a rollout is read from its tail | `tokens.account_id` in the same home’s `auth.json` |
| `agy` | The response of `agy -p "/usage" --output-format json` contains `<bucket>\t<window> Limit Remaining\t<pct>%\t<reset>`; a reset at the epoch is a window not started, and `disabled` without a reset means 100% used until that pool's weekly reset | the last `applyAuthResult: email=<address>` line of its newest logs holding a whole address; a line cut short by an interleaved one names no account |
| `kimi` | The Kimi Code `/usages` endpoint used by the CLI | The user ID from the Kimi Code `/me` endpoint |

- **PROTO-23 — One record per login.** `HGL_USAGE/<runtime>.<account>`, where
  `<account>` is the first 12 hex digits of the SHA-256 of the account id. No id, email
  or token is published.
  A record: `runtime`, `account`, `label`, `host` (the reporter), `plan`,
  `observed_at` (when the numbers were true: the probe, or Codex's last turn),
  `collected_at`, `source_age_s`, `replaced_by`, `buckets` `[{scope, window, used_pct, resets_at}]`
  (`scope` `all`, a model, `gemini`, `claude+gpt`, `code`; `window` `5h`, `week`, `month` or
  `<minutes>m`; remaining is 100 − used), `limit_reached`, and `unparsed`: source lines
  that did not parse, kept as they were (at most 20). A source that fails skips its
  runtime; one that does not parse keeps its lines; neither fails the collection.
  `HGL_USAGE/profile.<host>.<profile>` holds the runtime, account and observation time the host's profile most recently reported, independently of which observation wins the account key; a native login or another profile sharing an account never hides it, a login change replaces the previous account, and a reading older than that identity report does not count. `HGL_USAGE/label.<account>` holds the owner's human label (`hgl-ai usage label ACCOUNT "Claude, hub"`). Choose a label without an email or token; shared logins use the same label across hosts. Unlabelled accounts appear under their runtime name in the console, and agy's rows also name their model pool.
  `replaced_by` is the account fingerprint the record's host reported later as its
  current login of the runtime (a record with a `profile` is one of several the host holds
  and replaces nothing); `usage collect` and the bridge mark the host's other records
  when they write the current one, and a newer observation of a marked login clears it.
  A record is *replaced* so, or *not seen* when observed longer ago than its shortest
  window; `usage show` and the console's meters leave both out and the console's table
  greys them (`usage show --all` lists them with their state). `usage forget ACCOUNT`
  deletes the account's records (not its label or history); a host still signed in writes
  the record again.
- **PROTO-24 — Newest observation wins.** Every host holding a login may report it. A
  record replaces its key only if its `observed_at` is newer (compare-and-set), so the
  record stays fresh while any of those hosts is up. Each record that replaces its key
  is also published to `hgl.usage.<runtime>.<account>` (message id
  `<key>.<observed_at>`), the history for burn-down; the same observation again is sent
  to the history only when the history's last observation for the key is not it.
  PROTO-17 refusals are stream events on the same subject, with `kind: "quota_refusal"`,
  `runtime`, `account`, `host`, `seat`, `family`, `model` and `at` (UTC). If the
  signed-in account cannot be resolved, the bridge logs the failure. `usage show` gives
  each record the label in force. Seat and coordinator users may publish both, and every
  role reads the history. A host is to publish only the accounts its registration lists (#36).

### Pre-check rule store

`HGL_PRECHECK/rules` is a JSON object with `reason` and `rules`. The rules key's
JetStream revision is the list version. A rule has `id` (`PC-` followed by a
positive 32-bit integer), `status` (`trial`, `active`, `retired`), `kind`
(`mechanical`, `judgement`), `catches`, `check`, `applies` (array of patterns),
`ask`, `example`, `sources` (array) and optional `repos` (array). Text fields and
arrays must be nonempty, IDs unique, and the list has at most 30 rules.
`counter.<id>` holds JSON counters `fires`, `catches`, `false_positives`, and
`misses`; it is independent of the rule list.

On the isolated account layout, SEAT, COORD, BUILDER and SCREEN read rules;
PRECHECK_RULES reads and writes the list. COORD writes counters. The list write uses
compare-and-set, with revision 0 for creation or recreation after deletion; the
reason and list are committed together. PRECHECK_RULES holds no other write permission. A shared-token or
single-account hub does not provide this isolation.

At implementor turn start, the bridge reads the current revision and shows the
`ask` for each applicable `active` rule. Trial and retired rules do not appear.
The six original Ready items are the fallback when the rules are missing or
unreadable. Answer the checklist items in Ready by ID.

On a fresh `precheck-harvest` tick, the coordinator takes
`HGL_LOCKS/lock.precheck.harvest` and reserves the next window in
`HGL_STATE/precheck.harvest.cursor` before sending
its `assign` to `architect` for `hgl-ai#203`. A retry uses the same message ID
and checks retained notes before resending, regardless of coordinator time.
If the reservation is older than note retention, the next assignment expands
the window from the same start. A forge hold defers the tick within its
freshness window. The coordinator skips ticks in drain mode.

`HGL_STATE/precheck.judgement.<digest>` holds one shadow result per repository,
PR, base, head, Ready revision, rule revision, seat binding and validation version.
It stores checked rule IDs, grounded findings, status and token counts when the runtime supplies
them. A timeout, failure, invalid response or stale snapshot carries no verdict.
The hub lease serializes model requests for the same key. A create-only record
lets a retry reuse completed runs, including failures.

Named bindings use a mailbox on both NKey hub layouts. The coordinator creates
and reads `HGL_PRECHECK_REQUESTS/precheck.request.<digest>.<binding>` and reads
`HGL_PRECHECK_RUNS/precheck.reply.<digest>.<binding>`. The `precheck` role lists
and reads requests and creates `precheck.claim.<digest>.<binding>` and replies
in `HGL_PRECHECK_RUNS`. The hub rejects replacement writes. Other client roles have
no mailbox subject grants. Use the role-account layout for JetStream reply
isolation (hgl-ai#141). The bridge uses its ordinary host connection for the
seat lease and usage accounting.

A request carries the resolved binding and a redacted prompt (128 KiB maximum).
It expires for execution 150 seconds after the broker receives it. The bridge
claims the key before invoking the CLI, compares the requested binding with its
configuration, and writes its bounded reply (64 KiB of text), status and token
counts. A completed reply survives a restart. A worker interrupted before its
reply is durable leaves a claim and the coordinator times out to no verdict.
Request records expire after 30 minutes. Claims and replies remain durable.

For an automatically routed Ready, the coordinator parks the source note
sequence and PR number in `coord.routing`. Under the routing lease it checks
the current implementor, PR head, main and standing Ready. The hub record
`coord.precheck.<digest>` tracks the bot wait and at most two sendbacks per PR.
A sendback reserves its slot before posting a marked PR comment. A retry
recognizes the allowed author's marker and the retained note's message ID.
If replanning a current parked Ready produces neither a review nor a more
specific handoff, the coordinator escalates it with `no automatic review route`
instead of leaving it waiting without a disposition. A `ready` from a seat that
holds a review request on the PR, and is not its implementor, is review-done:
dropped with no escalation or re-route (hgl-ai#695). Reviewers still send
receipts.

A `review` request carries `review`, stamped at send from the pull request's
receipts (hgl-ai#1798): `round`, `earlier` (the reviewer's latest receipt head, round 2
on) and `findings` (receipt sequence, reviewer, link, bounded text). The sender cannot
set it, a merge-only request has none, and no other kind may carry it.
Only a verified earlier assignment and signed checkout establish
`earlier_scope`. Without a match on main and delta predecessor the reviewer
reads the whole assigned diff. A later verified clean resolves earlier
findings only when its reviewed main or omitted delta base is on actual
main. That resolution survives a main advance requiring review renewal.
An off-main reply cannot clear a finding or undo a prior resolution.
If the live reviewer binding changes, schedule a replacement without
reopening resolved findings. Landing still requires current proof.
Independent direct originals can cover the revision. The train names
the signing coordinator or controller as the handoff sender. On shared
intake the coordinator's signature on the old controller-labelled notice
without a base establishes only a scheduling handoff. A supported runtime
tag survives a controller profile change. Only an answer to
a subsequent assignment completes a pending train handoff. A checkout
stamp binds that answer to its request. Without one, an unambiguous full
answer can complete the turn at the signed handoff's `base` commit.
If the assignment follows moving `main`, a verified clean also completes
the turn when its reviewed revision descends from that commit and is on
actual main. With no handoff or no recorded base, an unstamped clean
must bind the unique full assignment and name a revision on actual main.
Pinning a registered bridge key preserves that binding for canonical
assigned originals. A direct statement without that binding cannot close
the turn. A later advance requires fresh full coverage for landing.
Reassignment ends live credit from the prior turn. Scheduling checks
resolution against the assignment in force when the original arrived.
A sleeping reviewer keeps completed coverage but cannot take new work.
Losing a host or changing roles leaves authenticated completion history
intact. Ready and train exclude required architect signers' families
from coverage. Apply the sign-offs in force at each clean's original
sequence when replaying objections. An excluded clean can complete the
turn without resolving the finding. A later sign-off does not reopen
a valid resolution. Check carry at the clean's recorded main. An exact
owner approval displaces a carried sign-off in replay only if the forge
records its publication before the original JetStream publication
second. On Forgejo, match a unique PR timeline review event to the
review ID and owner. Use its creation time because `submitted_at` can
date a pending draft. Missing or ambiguous publication evidence cannot
establish prior approval. Forgejo can silently dismiss earlier decisions
when the same owner approves or requests changes again. Deletion removes
the intervening review and its timeline entry. A surviving repeat cannot
date the first dismissal. Credit a now-dismissed approval only when the
authenticated assigned checkout records that exact approval ID and the
retained receipt event confirms it. Verify the event envelope, original
sequence, message ID and signature with the original note key. A pre-send
read alone cannot exclude a rejection before JetStream stored the clean.
Missing corroboration leaves turn completion intact. In that case the
approval must still be active and its last update must predate the clean.
An update timestamp cannot establish when a dismissal first took effect.
A dismissal can also include every
active review by that owner, even newer ones. The timeline omits the scope
and any restoration time. End historical credit at the first possible
recorded interruption, including that second. An undated dismissal event
leaves the order unproven. A fresh approval starts a new interval.
The observation affects only historical resolution. Turn completion
remains independent and the live gate still uses the latest decisive owner review.
The train checks renewal before merge prediction for
every admitted head. Expired coverage after a resolved objection keeps
the car waiting for review. A later unresolved finding still removes it.
Ready waits on a pending delta only while its base is a live ancestor
and, for an admitted car, its exact predecessor. A dropped or unrelated
open tip cannot hold renewal. Landing requires the base on actual main.

A pre-check sendback carries `sendback_class: "precheck"`. It goes to the current
author and carries no task difficulty. Review sendbacks omit this field and
have their own ROLE-15 accounting. Answer each reported rule in the next Ready
with `PC-n fixed in <full SHA>` or, for a judgement finding, `PC-n disputed:
<reason>`. Reply to bot findings on the review threads. Disputes and findings
remaining after the second sendback accompany the review request.

`precheck.shadow.<sequence>` queues a judgement snapshot for the coordinator's
shadow worker. The worker removes the matching revision after evaluation.

Profile seats advertise an optional profile name with their runtime, family,
and model. Login usage and refusal records carry the optional profile. Endpoint
turn usage events carry the provider, family, model, and
reported input and output token counts on the usage stream. Provider family
names follow `[a-z][a-z0-9-]{0,22}`; older hosts must be upgraded before a new
family appears in records.

## 11. Turn records

A bridge publishes one immutable record per completed turn of a controller, architect
or triage seat (and of any seat `[turns] seats` adds) to `hgl.turns.record.<turn-id>`;
the console's, controller's and coordinator's hub users read `HGL_TURNS`. The turn id is
`<UTC>-<host>-<seat>-<pid>-<n>`; it is also the `HGL_AI_TURN` marker of the turn's
processes. A record has `v` 1, `id`, `host`, `seat`, `role`, `runtime`, `family`,
`model`, optional `effort`, `target` (`{"kind":"inbox"}` or
`{"kind":"tree","repo","issue","review"}`), `started_at`, `ended_at`, `duration_ms`,
`outcome` (`clean`, `quota`, `failed`, `blocked`, `prep-failed`, `cannot-start`,
`stopped`, `shutdown`, `busy`), `trigger` (at most 32: `seq`, `delivery`, `kind`,
`from`, `to`, optional `repo`, `issue`, `at`, one-line `preview`), `actions` (at most
128: `note`, `github`, `command`, `decision` or `status`, each with `at`), optional
`summary` (8 KiB), `error` (512 B) and `thinking`, optional `runbook`
(`{"key":"controller.runbook","revision":N}`, revision 0 the built-in fallback, absent
before prompt construction), and `files_changed`. `thinking` is
`{"kind":"summary"|"full"|"none","runtime","text","truncated"}`: the thinking or
reasoning text the runtime exposed (at most 16 KiB), `summary` for runtime-provided
summary text (Claude's summarized thinking display, Codex reasoning summaries), `full`
only when the stream explicitly attests full text, and `none` when it exposed nothing
(the console renders that state). Capture stops at the bound and drops the incomplete
trailing token or unfinished quoted value, so a credential cut at the boundary cannot
reach the sanitizer as an unrecognizable fragment. Writers redact every free-text
field (credentials, home paths, the turn directory as `$TASK`, other absolute paths
as `[path]`; a quoted span, inline code included, is one value, so a path with spaces
is masked whole), bound the whole record to 64 KiB and publish it at the turn's end; a
publish failure never fails the turn. The console redacts again before serving. Codex
turns request
`model_reasoning_summary=concise` only when the seat's turns are captured; Claude
thinking blocks and agy thinking steps are read from the supervised stream, never from
a CLI session directory, and encrypted `redacted_thinking` is skipped.

## 12. Events

An event names no receiver (design/components/hub.md §2, §6): a part that decides or
notices something publishes one on `HGL_EVENTS` and knows nothing of who listens. Each
responder reads through its own provisioned durable, `ev-<responder>` — one each for
`coordinator`, `console`, `controller`, `notifier`, `pin-updater`, `recipe-refresher`,
`watcher`, `forge-adaptor`, `usage-service`, `state-projector` and, for schedule ticks
only, `forge-backup`, `forge-doctor`, `release-back`, `nightly-build` and `fleet-health` — so an event
published while a responder is away waits there and is delivered once when the
responder pulls; the role that will run a responder pulls from and acknowledges its
durables only. `hgl-ai event tail [--kind K]` reads the newest events.

E2 (hgl-ai#1007) publishes the event after its existing note or usage record is confirmed.
The note path stays authoritative: a failed event publish is counted and alerted, never
returned as the note's failure. Stable ids deduplicate retries. Merge and build event ids
name no recipient: all landed notes share one merge event, and reply/notify receipts share
one build event.

```json
{
  "v": 1,
  "id": "w5-20261205T041100Z-ready-365",
  "at": "20261205T041100Z",
  "by": "w5",
  "kind": "ready",
  "repo": "hgl-ai",
  "commit": "f53393f1a64070639cdb34a8ad9ef0a752ce3101",
  "pr": 365
}
```

- One subject per kind, `hgl.events.<kind>`: `ready`, `receipt`, `verdict`, `not-run`,
  `blocked`, `question`, `merged`, `escaped`, `failed`, `soft-limit`, `allowance-spent`,
  `run`, `usage`, `stall`, `tick`, `decision-routing`, `decision-controller`,
  `decision-owner`, `gate`, and the forge's own `issue`, `comment`, `review`, `push`.
- The `id` is the message id: a retry or a redelivery within the dedup window is
  dropped. The `at` stamp and the `by` publisher (a seat or a service, 1 to 63
  lowercase letters, digits or `._-`, starting with a letter or digit, as seat names
  and host labels may) are validated. An event
  about code names the repository and the exact 40-character `commit`; a commit never
  travels without its repository, and a code-scoped kind (`ready`, `receipt`,
  `verdict`, `not-run`, `merged`, `escaped`, `gate`, and the forge's `review` and
  `push`) requires both. `pr` names the pull request separately from `task` when they
  differ. A `usage` event carries its `UsageRecord`; an `allowance-spent` event carries
  its `QuotaRefusal`. No field names a receiver.
- A `merged` event keeps the landed PR head in `commit`. Its `merge` payload carries
  `merge_commit` and `resulting_main`, the tip at the merge. The ID depends on the
  configured repository key, PR number and merge commit. Stored events from before
  hgl-ai#1421 may omit the `merge` payload.
- A `failed` event says how the run ended and carries its role's task and progress
  (hgl-ai#1023, `design/components/roles.md` 8):
  `task` (`repo`, `issue`), `note` (`seq`, `kind`, `from`), `ending` (`crashed` with
  its `exit` or `why`, `limit` = `time`|`memory`, `start-failed` with its `why`, or
  `controller-ended` with its redacted `reason`), `progress`
  (redacted, at most 4 KiB) and, when a written rule retries it, `retry` (`cause`,
  `attempt`, `count`, `wait_secs`). A Claude turn that ends well but leaves no handoff
  is `crashed` with a `why` (hgl-ai#1864): the runtime stopped background tasks it left,
  or an implementor's `assign`, `sendback` or build receipt turn sent no handoff note,
  asked no owner question and left no build pending. A handoff note gives a seat work
  (`assign`, `review`, `sendback`, `approved`) or goes to the controller as `ready`,
  `blocked`, `done`, `receipt`, `question`, or a `note` that opens with `Ready:`,
  `Blocked:`, `Done:`, `Receipt:` or `Signoff:` (after any tags; a tagged line that is
  the word alone needs no colon). The bridge's Claude turns wait for
  background tasks up to the turn's time limit. An `allowance-spent` event carries
  `ending: {"kind":"allowance-spent"}` and the same task, note and progress fields.
  A `failed` or `allowance-spent` event without its ending is refused. A note's final
  report has the stable id `<seat>-<seq>-failed`, so republishing it after a lost
  reply is dropped; a retried attempt's report adds `-r<attempt>`.

  ```json
  {
    "v": 1, "id": "example-seat-41-failed-r1",
    "at": "20261206T120000Z", "by": "example-seat", "kind": "failed", "repo": "demo",
    "task": {"repo": "demo", "issue": 40},
    "note": {"seq": 41, "kind": "assign", "from": "example-controller"},
    "ending": {"kind": "crashed", "exit": 2},
    "progress": "summary: ...; branch demo-40 at 4f2a9c1; last stderr: ...",
    "retry": {"cause": "network", "attempt": 1, "count": 2, "wait_secs": 30}
  }
  ```
- A `soft-limit` event is published for a turn still running after
  `[limits] turn_soft_timeout` (hgl-ai#1572; no key, no event). It has no `ending`: the
  turn runs on, and `turn_timeout` stops it with or without this event. It carries
  `turn` (the exact turn id), `task`, `note` (the oldest of the turn's notes) and `progress`
  (redacted, at most 2 KiB: the limits, the tree's branch, the latest known actions and any
  summary). R3a events without `turn` remain readable but cannot be answered. The first
  warning keeps R3a's stable `id`, `soft-limit-<hash of the turn id>`; warning N after a
  go-on answer uses `soft-limit-<hash of the turn id, NUL, N>`. An unconfirmed publish, one
  with no acknowledgement within 30 s included, is repeated with the same id while that
  warning is current and dropped when the turn ends.

  The configured controller reads warnings through its cursor-based exception batch
  (`HGL_STATE/soft-limit.seen.<controller>`), alongside the failed-event batch. Before the
  first intake it persists `HGL_STATE/soft-limit.seen.bootstrap.<controller>` as the original
  lower bound; a restart before the first clean cursor commit reuses that bound even after a
  fresh one-hour bootstrap window would exclude the warning. Bootstrap starts only on a
  confirmed absent cursor; a cursor read error leaves that event kind pending without rewind.
  It records
  the warning id and complete marked answer body, including its reason, as one decision line,
  then sends an authenticated `answer` note to the event's seat.
  The note body starts with `soft-limit-answer:` on its own line, followed by this versioned
  JSON with the exact `turn` and `warning` event id. The marker is recognized before JSON
  decoding, so malformed or schema-invalid control bodies are consumed rather than dispatched
  as ordinary work:

  ```text
  soft-limit-answer:
  {
    "v": 1,
    "turn": "20261211T000000Z-host-w1-123-1",
    "warning": "soft-limit-0123456789abcdef01234567",
    "decision": {"action": "go-on", "after_secs": 1200},
    "reason": "the current build is still making progress"
  }
  ```

  `end` instead carries `decision: {"action":"end"}`. The reason is nonempty and at most
  512 bytes. A decision record is not proof that its answer was sent. If an interrupted
  controller turn replays the warning, the controller reads and sends exactly the recorded
  decision again; the receiver's exact-turn/warning deduplication makes that recovery safe.
  Go-on sets the next soft deadline `after_secs` after the live turn applies it;
  zero, overflow, an already passed deadline, or one reaching or exceeding the original
  hard deadline is rejected. That renewal changes neither the process nor the hard limit.
  The next warning has refreshed progress and a new logical id. End drives the normal
  TERM/KILL and process-reap cleanup and publishes one final `failed` event with
  `ending: {"kind":"controller-ended","reason":"..."}`. That failure is settled: a later
  controller batch records no reassignment, retry or block for it, and no replacement turn
  starts. A turn that finishes first keeps its own outcome, and the hard limit wins
  a race with an answer.

  The receiving bridge authenticates the configured controller from the note sender and
  applies the answer only to the matching live turn and current warning. Wrong-sender,
  wrong-turn, duplicate, stale and late answers have no effect and are acknowledged as
  control traffic rather than queued as another turn. With no answer or a hub outage, the
  original R2 time-limit outcome remains unchanged. For rollout, deploy compatible
  work-host bridge readers before enabling controller replies; older bridges would treat
  these answer bodies as ordinary work. Deploy the compatible controller reader before the
  runbook enables decisions, and leave turn-less R3a warnings observe-only.
- A `tick` event (`kind: "tick"`, `hgl.events.tick`, published only by hub role
  `scheduler`; hgl-ai#1018, `design/components/scheduler.md`) carries
  `tick: { schedule, seq, due, not_after, manual }`. Its deterministic `id`
  (`tick-<escaped-name>-<bucket-created>-g<gen>-<seq>`, at most 160 bytes) is sent as
  `Nats-Msg-Id` so crash-recovery retries of a persisted `pending_tick` deduplicate in
  JetStream while recreating a schedule under the same name gets a strictly higher
  per-registration generation `gen` and never collides. Dynamic schedule definitions live
  at `HGL_STATE/schedule.def.<name>` and manual trigger requests at
  `HGL_STATE/schedule.trigger.<name>` (writable only by the controller, console or admin;
  read by `scheduler` via `STREAM.INFO` + `DIRECT.GET` without consumers).
  `schedule.trigger.<name>` is a single coalescing slot per schedule (last-writer-wins:
  concurrent triggers before the scheduler's next step overwrite each other and emit one
  manual tick); requests older than 5 min (`TRIGGER_MAX_AGE`) or predating the schedule's
  current registration (`created_at`) are ignored as stale. Per-schedule state
  `HGL_TIMERS/st.<name>` (`name`, `source`, `spec`, `schedule_text`, `generation`,
  `created_at`, `last_ran`, `last_due`, `last_manual`, `next`, `seq`, `misses`,
  `last_trigger_id`, `pending_tick`) and the scheduler heartbeat `HGL_TIMERS/hb` (`instance`, `lease`, `at`,
  `created`, `schedules`, `armed`, `overdue`, every 30 s) are written solely by
  `scheduler` under the fenced `HGL_LOCKS/timer.generator` lease and read without
  consumers by `schedule list`, the console `/schedules` tab, `doctor` and the watcher.
- Who may publish each kind is a row per kind per hub role in the access table: a
  seat (or its run) publishes `ready`, `receipt`, `blocked`, `question`, `failed`,
  `soft-limit`, `allowance-spent`, `run`, `usage` and `escaped`; coordinators and
  builders also publish `question` and `usage`; a builder publishes `verdict` and
  `not-run`, and a coordinator may publish expiry `not-run`; the coordinator `stall`
  and `decision-routing`; the controller `decision-controller`; the lander `gate`
  and `merged`. The Forgejo adaptor role may publish `issue`, `comment`, `review`,
  `push` and `merged`. The scheduler publishes `tick`, and the console or operator
  publishes the owner's `decision-owner`. The per-role accounts enforce the boundary.
