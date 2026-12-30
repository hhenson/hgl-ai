# Owner channel and console

Status: the console is implemented. Slack question and conversation parity is in #110.

The controller runs headless, like every other seat. The owner talks to it through a
web console served beside the hub: status reports, questions, conversations, and
live telemetry. Slack also carries questions, conversations, status digests and alerts.
The forge is the record (PROTO-1); GitHub is only the public mirror and the release target.

## 1. Interactions

- **OWN-1 — Status.** The controller posts a status report on a schedule
  (`[fleet] status_post_every` when set, else every `[console] status_every` tick,
  2 h; tick step 7 of the runbook revision decides) and after a notable event (a landing, a
  release, a blocked seat, a gate failing twice). A report is terse Markdown: what
  landed, what is in flight, what is blocked, what changed in the backlog. Reports
  are kept; the console shows the newest first. `hgl-ai status post` adds to the
  controller's first report of each day (`[owner] timezone`) the landing times of the
  day before (hgl-ai#1740): for the pull requests merged then, the median and 90th
  percentile of each stage's gap, changes of 40 lines or fewer apart from the rest, and
  the three slowest. `hgl-ai gh pr timeline` prints the same (`--day DATE`), or one pull
  request's stage times (`REPO PR`), each with the record it came from (notes, turn and
  build records, the forge); a stage with no record is `unknown`. It writes nothing. A
  table that cannot be read in full (any pull request of the day) leaves the report as it
  is, and the next one tries again; `--day` prints what it can and names the rest.
- **OWN-2 — Questions.** A question from the controller or triage carries:
  - `id` (the thread), `title` (a short description), `priority` (`p1` blocks work
    now, `p2` blocks work soon, `p3` whenever), and the issue it concerns
    (`repo#number`) or another identifier;
  - `context`, the `question`, the `options` (each a label and a line), and a
    `suggested` option.

  The owner accepts the suggestion, picks another option, rejects, or writes an
  answer of their own ("other"), with an optional note. The answer goes to the asker
  as an `answer` note; follow-ups stay in the same thread. A question is open until
  answered or withdrawn.
- **OWN-3 — Conversations.** The owner starts a thread with a short description and
  a message. The controller replies to ordinary conversations and the architect
  replies to design conversations. Either side may continue it. Threads are
  found by description, issue, state and date.
- **OWN-4 — Decisions reach the record.** An answer or a conversation message that
  decides something is posted by the controller, once, on the owning issue, quoting
  the owner's words and naming the thread id. Until it is posted it is not a rule.

## 2. Owner words

- **OWN-5 — Owner words.** The console publishes owner notes and its own thread
  events. Slack supports the same owner thread actions as the console, including
  starting a conversation. It uses a separate hub credential and subject. The hub
  denies seats and the coordinator write access to `hgl.owner.>`,
  `hgl.notes.owner.>` and `HGL_THREADS` (docs/install-profiles.md, Hub users).
  - NATS stores a message under the subject it was published on, so a receiver checks
    the subject, never a header or the payload: the bridge accepts sender `owner` only on
    `hgl.notes.owner.<recipient>` and nothing else there; the console folds owner events
    from the owner thread subjects in §4 and agent events from `hgl.console.thread.<id>`.
    The Slack subject carries `owner_message`, a question's `answer`, or a
    conversation's `start` or `close`.
  - The hub, coordinator, console and Slack adapter run as a dedicated OS user.
    The client user cannot read their credentials.
- **OWN-6 — Sign-in.** The console listens on a configured address (loopback or a
  tailnet address, never a public interface) over HTTPS, at a stable host name, which
  passkeys need. Users sign in with a passkey (WebAuthn). A user's first sign-in, and
  adding a passkey for a new device, goes through GitHub, Sign in with Apple or Google;
  the console then registers the passkey. Only users the console's configuration lists
  (`[console] users`) are let in; the host owner edits that list. The OAuth client secrets live in files of mode 0600 beside the
  configuration, never in the repository. Every owner message records which user sent it.
  - HTTPS is the console's own (`tls_cert`, `tls_key`) or a local TLS proxy's in front of
    plain HTTP on loopback (`tailscale serve`); `[console] url` is the origin either way.
  - Sessions: random ids in HMAC-signed cookies (HttpOnly, Secure, SameSite=Strict),
    `session_ttl` (7 d), kept on the hub in `HGL_CONSOLE` (only the console's user reads
    or writes it; a session is keyed by the SHA-256 of its id), so a restart signs no
    one out. Owner posts need the console's `Origin` and the session's CSRF token.
  - A user is keyed by email: `{ email, handle, github, apple, google }`. Google signs
    in by its verified email and Apple by the email in its `id_token` (a private relay
    address needs `apple`); both default to `email`. GitHub signs in by `github` (a
    login), else by the account's verified emails (`user:email`) for a user without one.
    An identity matching no user, or two, is refused. The kinds never mix: a `github:`
    login, an `apple:` email and a `google:` email are three identities.
  - Google is OpenID Connect with PKCE, `state` and `nonce`. Google's and Apple's
    `id_token`s are checked against their published keys (JWKS, cached for their
    `max-age`), then issuer, audience, expiry, nonce and `email_verified`.
  - The OAuth flow cookie is `SameSite=None` (Apple returns by a cross-site form post)
    and only names a pending flow.
  - Passkeys: `<data_dir>/console/passkeys.json` (mode 0600), with the cookie key.
- **OWN-9 — Notifications.** A new `p1` question notifies at once. Open `p2` questions
  join the hourly Slack status digest when enabled. Otherwise they are batched into one
  notification per hour. `p3` questions have no separate notification. Notification
  channels are tried in the configured order and the first that
  accepts is used: a phone push (an ntfy topic) or a Slack incoming webhook, then
  email as the last resort. A notification carries the title, priority and a link to
  the thread, never the context. An email channel without `to` goes to every user's
  `email`. Without Slack status, `HGL_CONSOLE` keeps the pending `p2` batch across
  restarts until a channel takes it. A `p1` that no channel took is kept there, shown on every
  console page as not delivered, and retried from 30 s, doubling to 30 min, until one
  takes it or the question closes.
- **OWN-10 — Handles.** Each user signs the owner's words with a handle of their own
  choosing (`handle`, 1 to 31 letters, digits, spaces or `-_.'`, unique ignoring case
  and repeated spaces; shorter reads better). Every owner event records it; owner notes
  carry it (`by`), the console shows `This Dude, 27 Nov 14:05`, the prompt says
  `This Dude (owner) says:`, and `decisions.log` names it. An agent quoting an owner
  decision on the forge writes the handle and date, then the words:
  `This Dude, 2026-11-27: "..."`.

### Slack Q&A (#42)

HPH, 2026-11-28: "Slack is a first class communication channel, so if I close a conversation in the slack channel it is the same as if i close it in the web ui."
HPH, 2026-11-28: "I should also be able to see an switch between the channels"

The adapter posts each question and controller conversation in the private `#hgl-qa` channel,
including threads already in `HGL_OWNER` on first activation. Console messages and
agent follow-ups appear in the Slack thread. The root shows the thread ID and
clips long posts at Slack's limits.

Start a conversation in the console or mention the app in `#hgl-qa`, with the
title on the first line and the message below it. For a Slack start the bot puts
the controls in a reply to the owner's message. Every owner message appears
once on each surface, showing its source. Native messages remain in their
original Slack thread. The bot's posts link to the console. The console page
links to the Slack thread.

The owner replies by typing in the thread, answers a question with its Block Kit
buttons and answer form, or closes a conversation with its Close button. The
same `HGL_OWNER` events drive both surfaces. Answering, closing or withdrawing
edits the Slack root with the new state and removes its buttons.

Socket Mode accepts actions only from the configured owner account, workspace
and configured private Q&A or design channel. It stores the event with the configured owner handle before
acknowledging Slack. The subject keys each event by its Slack message or action
timestamp. Native Slack replies stay in their original thread.

`HGL_SLACK` keeps mappings, permalinks and delivery receipts across restarts.
Posts and state edits carry the source event ID. After a lost response the
adapter waits before checking Slack for its own matching message. Recovery
uses Slack's visible message history. The initial replay is paced and retries
honour Slack's rate limits.

### Slack design conversations (#363)

Mention `@HGL AI` in private `#hgl-design` to open a conversation with the
`architect` seat. Put the topic on the first line and the opening message below
it, or use a single line for both. Continue in the Slack thread or follow the
bot’s link to the same conversation in the console. The Close button on the
bot’s reply closes it on both surfaces. Formal approvals stay in the console,
and decisions belong on the owning forge issue (OWN-4).

### Slack status (#42)

Set `[slack] status_channel` for the private, bot-only `#hgl-status` channel.
At the top of each hour the console batches the controller's status reports,
including milestone reports, recent answers to questions and newly opened `p2`
questions that are still open. The first batch reads the previous hour and takes
over any pending `p2` notifications. The digest includes previews and links to the
console's status reports, decisions and questions. Slack renders reports in native
Markdown blocks. Reports in a digest share the 12,000-character Markdown limit.
Decision previews use the folded answer and its handle, or `owner` when the handle
is absent. Entries recorded only in `decisions.log` stay in the console.

The console checkpoints the first window and each nonempty batch in `HGL_OWNER`.
The last checkpoint lets the console catch up after a restart. The Slack adapter keeps its
status delivery receipts in `HGL_SLACK` and delivers status independently of Q&A.
Messages in the status channel have no owner effect.

The hub coordinator checks the controller's inbox every minute. When the oldest unread
note reaches `[github] controller_inbox_overdue` (default `"20m"`), it posts an owner
status report. Reports repeat at most hourly, with one clear once no note is overdue.
The console shows the reports and the Slack status digest includes them when enabled.
On the hub, `hgl-ai doctor` shows the latest check. The check does not pull or acknowledge notes.

### Slack alerts (#42)

`#hgl-alerts` receives console notifications (OWN-9) through a Slack incoming
webhook, apart from the Slack adapter and its `[slack]` settings:

```toml
[[console.notify]]
kind = "slack"
webhook_file = "<path to the file holding the webhook URL>"
```

The webhook chooses the channel. Each post is the notification's title and a console
link, for a `p1` question, the coordinator's `low` or `critical` disk report
(docs/protocol.md PROTO-26), or, when there is no `status_channel`, the hourly `p2` batch.
Replies there have no owner effect. The webhook URL is a secret in a mode-0600 file;
on unix a file open to group or others is refused.

## 3. Telemetry

The signed-in SPA serves an overview at `/`, status reports at `/status`, questions at
`/questions`, conversations at `/conversations`, individual threads at `/t/<id>`, the
controller log at `/decisions` and the runbook at `/runbook`. It reads reports,
decisions, the runbook and threads through the console's JSON API. Starting a
conversation, answering, messaging and closing send JSON with the session's CSRF token.
The console publishes the event under the signed-in owner's identity.

The controller log (`/decisions`) lists `decisions.log` newest first, parsed into its
source (an owner ruling, the configured controller's judgement, or other), author,
thread and issue. The source, date, issue and text filters are in the URL; it shows 50
rows at a time, two lines each until expanded. An owner ruling links to its thread, and
a `repo#number` token links to the forge (`[github] web_url`). It reads `GET /api/decisions`. The list polls
every 15 s while the tab is visible: new rows appear at once at the top; scrolled
down, the list holds still and a New entries pill reveals them on click or scroll-up.
The runbook page
(`/runbook`) shows the controller's current runbook and fleet policy
(`HGL_STATE/controller.runbook`) and each kept revision (`controller.runbook.r<N>`)
with a diff from the one before it; it reads `GET /api/runbook` and
`GET /api/runbook/<revision>`. Both pages are read-only, behind sign-in, and every
field is redacted and bounded before display. The lander uses the guarded publication procedure in §5 (hgl-ai#721).

The Screen rules page (`/screen-rules`), beside the runbook, shows the first-stage
controller's fixed list and each rule: the text of `hgl-ai screen rule list --markdown`
without the counts, generated from the hub's rules by `GET /api/screen-rules`
(hgl-ai#1786). The counts are in that command and, later, on the page (hgl-ai#1826). It is
read-only and redacted like the others. Read it before any rule goes live.

Agent activity (`/turns`) lists the completed controller, architect and triage turns
from the `HGL_TURNS` stream, newest first: the seat, runtime and model, task, duration,
outcome and closing summary, filtered by seat, outcome, task and text in the URL. Like
the controller log it polls every 15 s and holds still behind a New entries pill while
scrolled. A turn's page (`/turns/<id>`) shows its trigger notes, its actions (notes,
forge writes, commands, judgements and status posts), its summary and error, and the
runbook revision it ran under. A collapsed Thinking panel shows the thinking or reasoning text the
runtime exposed: Claude thinking blocks, Codex reasoning summaries and, best effort,
agy thinking steps; Kimi exposes none today, and the panel says so. It is labelled
with the runtime, model and effort and described as a runtime-provided summary, not a
transcript. Reading is the console hub user's only; every field, thinking included, is
redacted again before it is served. `[turns] seats` adds seats to the three captured
roles, and `HGL_TURNS` keeps records 14 days, so older turns leave the page.

Every page shares one shell: a sidebar with the owner sections and the operations
sections, a breadcrumb bar, and the signed-in user's account. The theme follows the OS
until the owner chooses System, Light or Dark; the choice is kept in the browser, and a
small same-origin script applies it before first paint. On a narrow screen the sidebar
is a drawer: focus stays inside it while it is open, Escape closes it back to the menu
button, and wide telemetry tables scroll sideways with their identity column pinned.

The telemetry page (`/telemetry`, React, TypeScript and AG Grid) reads the hub itself:
it watches the telemetry buckets over the hub's WebSocket
listener, at `<console url>/nats` on the console's own origin, as the hub user
`viewer`. `viewer` reads five buckets, `HGL_HOSTS`, `HGL_STATE` (only the keys the page
shows: `train.*` is each repository's `train.<repo>` state, one token), `HGL_METRICS`,
`HGL_BUILD` and `HGL_USAGE`, and nothing else (not `HGL_TREES`:
its records hold paths), and sees no other client's replies. The page shows no titles
but one exception: an issue or pull request is `repo #N` and a link to it on the
configured forge (`forge_links` in `GET /api/session`: each repository's resolved
owner and web root). A task with an open PR shows
`repo #ISSUE → PR #N`, with the issue and PR linked separately; without one it shows only the
issue. The Queue tab still shows the titles `backlog` stores, those of private
repositories included, as before this page
(titles of public repositories only follow in hgl-ai#173). The header names
the user by handle only. Its subject permissions are read-only, but replies are not enforced until hgl-ai#141 (docs/install-profiles.md, Hub users;
docs/design.md §9). The console hands its credential to a signed-in page
(`GET /api/viewer`), which keeps it in memory only. One tab per area, grouped into
Fleet, Delivery and Insight in the strip; the selected tab is the URL fragment
(`/telemetry#prs`). Conversations and Status reports are the Owner pages above; their
old telemetry fragments redirect there.

**Fleet** — what runs now:

| Tab | Shows | Source |
| --- | --- | --- |
| Hosts and seats | live hosts: seat, what it does now (idle, or the task of its running turn), with its open PR beside the issue when one exists, role, runtime, model, memory cap, free disk | `HGL_HOSTS`, `HGL_STATE/tasks`, `HGL_STATE/prs` |
| Tasks | issue and its open PR, seat, implement or review, stage (assigned, in progress, ready, in review, sent back, approved, blocked, done), whether a turn runs now, the seat's last note and when, tree age, stale | `HGL_STATE/tasks`, `HGL_HOSTS`, `HGL_STATE/prs` |
| Pull requests | number, draft, review bot, unresolved threads, checks passed of all; when read | `HGL_STATE/prs` |
| Queue | ordered claimable issues, open ready-labelled issues without a forge assignee, and idle implementor seats | `HGL_STATE/backlog`, `HGL_STATE/dispatch.idle` |
| Fleet | `mode`, `hold`, stale trees, open questions by priority | `HGL_STATE`, `GET /api/session` |

**Delivery** — what lands and builds:

| Tab | Shows | Source |
| --- | --- | --- |
| Landings | Admitted cars in train order with their proposed main, current step and estimated landing from typical platform build times. A separate queue shows admission preferences, Ready candidates and departures. Both show the issue beside its PR when the task association is known, tier, author seat and family, state and why in one line (waiting for review or build, merge-only requested, would merge, merging, blocked, held, not entered), receipt at the head, local builds per platform, advisory review bot, time in state and since Ready; no titles (hgl-ai#173). The rows are the train's own, published with its state as each step changes (`view.rows` in `train.<repo>`), so a step appears at once; the coordinator's snapshot fills only the fields a train's read lacks (tier, author), and each row's Source column gives the age of that part. A car disappears as soon as `landed.log` names it. Below, Landed: the newest 50 well-formed lines of `[github] repos`; the merge commit on a row's detail | `HGL_STATE/train.<repo>`, `HGL_BUILD/run.*`, `HGL_STATE/landed.log`; `HGL_STATE/prs` for fields a train does not carry and for repositories without a train |
| Builds | the newest 40 runs; live builders: platform, executor, state, reachable, slots and busy, free disk, toolchains | `HGL_BUILD/run.*`, `HGL_HOSTS/builder.*` |

**Insight** — backlog and usage:

| Tab | Shows | Source |
| --- | --- | --- |
| Backlog | open issues per repository and label as bars; open, opened, closed and net per day (burndown, 14 days) | `HGL_STATE/backlog`, `HGL_METRICS` |
| Usage | per login and limit: a bar of percent used, reset, and run-out risk (the window's burn rate so far against the time to reset; "no forecast" early in a window; a reading from a window that has since reset says so); runtime, host, plan, observed | `HGL_USAGE` |

A put or delete in a bucket changes rows, never the page: per table, the rows it
changes are one grid transaction by row id (the KV key where a key is a row; else a
stable id from the value, `alpha#12`). Sort, filter, column widths, scroll and the
selected tab stay, and a changed value is briefly highlighted. The page shows the
connection's state and reconnects by itself; a watch that ends starts again and its
bucket is read afresh. Open questions are the one count the page cannot read (threads
are the console's); `GET /api/session` gives them, with the user and the CSRF token.

The coordinator service adds two writes to its round: `backlog` (open issues by
label, the ordered claimable queue) every 15 min, and one `HGL_METRICS` sample per
repository per day.

- `backlog`: `# read <UTC>`, `# open <repo> <n>`, `# label <repo> <label> <n>`, then
  rows `REPO NUMBER CLASS CREATED TITLE` use the configured labels and emit two classes: `priority` issues, then `ready`, each
  oldest first; `claimed`, `blocked`, `needs-owner`, `pr-ready` left out.
  Each class is its own connection, read to its last page.
- The Queue tab shows the open ready-labelled issues without a forge assignee and
  live implementor seats without a running turn or current implementation tree.
  When the latest backlog reading still shows unassigned issues, the coordinator
  sends the controller one note when the nonempty set of seats idle for at least
  30 minutes changes and posts an owner status report per seat at 60 minutes.
  Dispatch holds and `[github.implementor_pool] exclude` remove seats from idle
  alerts. Alerts wait during the forge rate-limit hold or `drain`.
  The console viewer needs read access to `HGL_STATE/dispatch.idle`.
- `caps` holds the coordinator observation time, cadence, note cursor, pending assignments
  and per-repository limits, counts, tasks without PRs and PR heads with reasons.
  A worker slot runs from assignment to landing or explicit task closure
  (ROLE-26, #2268). Pair by PR number first, then by a unique local branch.
  Count ambiguous assignments separately. Draft, Ready, clean,
  gate, sign-off, hold, landing and stack withdrawal for rework all retain it.
  Owner-authored PRs (`owner = true`) appear separately. Unknown authors count.
  ROLE-26 requires each feature to retain capacity through landing, including
  clean review and gate waits. Balance intake against actual landings and
  downstream capacity. Stack on Ready to expose conflicts early; withdraw items
  requiring fundamental rework, record why, retain their slots, restack successors
  and block dependents. Re-entry needs a new canonical Ready at the corrected head.
  After two intervals the row expires. Only the coordinator writes it. Reload hub
  grants on upgrade. `pick-worker` and `assign` include subsequent assignments and
  recheck open PRs, mutable Land evidence and closed unpaired tasks.
  Missing or stale capacity stops intake even for uncapped repositories.
  On restart the coordinator recovers reservations from the last observation
  and checks each delivery against its own completion and end markers.
  Inbox settlement or a missing tree cannot end admitted work. Recreating
  the notes stream resets the cursor and preserves unfinished admissions.
  Assign requires an individual recipient. A resend must still match its
  reservation after the hub gates.
  The bridge owns cleanup.
  The publishing CLI, bridge or sequence responder holds `lock.dispatch.assign`
  through broker acknowledgement. A timeout can leave a publish in flight.
  Capacity and task-end writers take `lock.dispatch.commit` and invalidate
  any outstanding assignment position before updating KV. The broker checks
  the writer's reserved sequence and message ID in the target bucket. Dispatch
  reserves its note position and advances the internal `_dispatch.commit`
  markers in `HGL_STATE` and `HGL_ENDED` before checking the lease, capacity
  revision and matching end. If an earlier publisher commits before the
  reserved position, dispatch includes that work in its final capacity check.
  Later writes invalidate the reserved position even after lease loss.
  Only an explicit rejection of the reserved position permits automatic retry.
  Upgrade the coordinator, bridges and publishers together before relying on
  this check.
  Set `max_active` (default 1) in `[github.implementor_pool]`. The default
  `free_when = "closed"` also applies to legacy `ready`, `clean` and both
  `count_in_review` values. Audit early settings and obsolete preference
  exemptions with `hgl-ai config check FILE`.
- Only fixes to a current landing fault qualify for `--over-cap` (repository)
  or `--second-task` (seat). Supply each reason on one line, up to 300 bytes
  after escaping. Identify the scope, describe the failure and state its fix,
  for example `landing general | gate loses verdicts | restore verdict lookup`
  or `landing #42 | predecessor blocks merge | repair dependency order`.
  Use a current PR or unpaired task number in this repository. The dispatcher
  attests to the fault and remedy. Priority and preferences grant no exception.
  Both reasons enter `decisions.log` before publication. Count admitted fixes.
- Keep `[fleet] feature_intake = false` (default) on the coordinator for #2268.
  Its `caps` observation controls direct and sequenced starts. Only an explicit
  `true` resumes feature intake. Same-task follow-ups and logged landing fixes
  remain available during the pause. Each limit needs its own exception.
  Recheck named blockers against the forge before publication.
  Until verified handover the operator
  deploys through the existing reviewed management path. The controller verifies
  a fresh `hgl-ai state get caps` row and `hgl-ai gh pick-worker --json REPO ISSUE`
  counts and refusals against the forge and live assignments. Match by PR number
  or local branch and verify unpaired issue states directly.
  At cursor 104192 the old hgl-ai count was 18/8. Exclude four owner PRs and
  closed #1762, include clean #2281 and #2230, and expect 15/8 (four worker PRs
  plus eleven unpaired assignments). Recalculate against current work on deploy.
  Closed #1762 and #2248 must be absent even with trees registered. Verify refusal
  at cap through withdrawal and corrected Ready, then one release per landing.
  Require fresh review and gate evidence on affected trees. Reconcile manually
  until the controller verifies the live results.
- On each complete PR observation the coordinator checks each repository in
  `[fleet.open_prs]`. Below cap, a free implementor in the configured pool starts
  a repository incident. Optional `[fleet.intake_seats]` entries narrow the pool
  for this alert by repository. Holds, family bindings, active work and draining
  bridges exclude seats. A cap reached, loss of eligibility, fleet drain or an
  incomplete observation clears the incident.
- After `[fleet] idle_intake_minutes` (default 30) the controller receives the
  open unassigned issues, including unlabelled work, their open Forge dependencies,
  work labels and linked owner questions, and seat eligibility. Resolve free-text
  prerequisites during triage. Acknowledge with the incident-specific
  `hgl-ai state put idle-intake-ack.<repo> <id>` command in the note, using the
  controller credential. Another full interval after controller delivery without
  acknowledgement sends one note to the operator seat. Incident state survives
  coordinator restart. Deployment updates the coordinator configuration and hub
  role grants. The coordinator uses its existing scan cadence through the #742
  scheduler migration. #1463 tracks inactivity on already assigned priority work.
- `HGL_METRICS/<repo>.<YYYYMMDD>`: `{repo, date, open, opened, closed, labels,
  taken_at}`, rewritten each backlog round; the day's last write is its sample.
- A tree's stage is the kind of its seat's last note about the task (sent, got, or to
  `all`): `done`, `landed` or `closed` done (a review tree too), else a reviewer's tree
  is in review; `assign` assigned, `ready` ready, `review` or `receipt` in review,
  `sendback` sent back, `approved`, `blocked`, else in progress. Whether a turn runs is
  the seat's `turn` in `HGL_HOSTS` (docs/protocol.md §9), not the tree. The coordinator keeps each task's last note in
  `HGL_STATE/tasks` (docs/protocol.md §8), so the page reads no notes.

## 4. Storage

| Primitive | Name | Content |
| --- | --- | --- |
| Stream | `HGL_OWNER`, subjects `hgl.owner.>`, `hgl.console.>` | status reports, Slack digests and thread events; no age limit; dedup 24 h |
| KV | `HGL_THREADS` | one record per thread: id, kind, title, issue, priority, state, times, options, suggested, answer, messages |
| KV | `HGL_METRICS` | daily samples per repository |
| KV | `HGL_CONSOLE` | the console's sessions, pending `p2` batch and undelivered `p1`s; the console's user only |
| KV | `HGL_SLACK` | Slack delivery receipts and thread mappings |

| Subject | Publisher | Event |
| --- | --- | --- |
| `hgl.console.status` | controller, coordinator | a status report or controller inbox watchdog report |
| `hgl.owner.digest.<team>.<channel>` | console | hourly Slack digest (OWN-1, OWN-9) |
| `hgl.console.thread.<id>` | agents | `ask`, `message`, `withdraw` |
| `hgl.owner.thread.<id>` | console | `answer`, `owner_message`, `start`, `close`, with the signed-in user |
| `hgl.owner.thread.<id>.slack.<team>.<channel>.<source>` | Slack | `start`, `owner_message`, `answer`, `close`, with the allowlisted user and configured handle |
| `hgl.notes.owner.<seat>` | console | the `answer` or `note` a folded owner event sends |

- Thread ids are `q-` (question) or `c-` (conversation) and 8 hex digits.
- The console alone writes `HGL_THREADS`: its durable feed `console` holds one event in
  flight and folds them in order; a failed fold stops the feed until that event folds.
  A fold sends the owner's notes, appends an answer to `decisions.log` (once), then
  writes the record; each step is idempotent, and the stream sequence in the record
  makes a refold a no-op. A record stays within 256 KiB: the newest 50 messages, long
  texts shortened, a count of what it leaves out; `thread show` and the console read a
  long thread whole by folding its events again from `HGL_OWNER`; an answer to a record
  that shortened its question or options is folded on the thread read whole. Until the
  console has folded an `ask`, `thread show` does not find it.
- An owner note quotes at most 256 KiB each of the question and the option chosen. The
  console refuses an owner event the fold would refuse or whose note would pass a
  note's 1 MiB limit; the fold cuts such a note it never checked to fit, marked, so the
  feed does not stop on it.
- `decisions.log`: `HGL_STATE`, newest 2000 lines and at most 768 KiB, trimmed in the
  same compare-and-set as the append; a line per owner answer (from the console) and per
  `hgl-ai decision add` (`<UTC> <seat>: <text>`). A line is at most 16 KiB: `decision
  add` refuses a longer one; an answer's is shortened, marked.

## 5. The controller

- **OWN-7 — Seat.** The controller is seat `controller` by default (configurable via `[github] controller`), served by a bridge like any other
  (`role = "controller"`, `headless = true`; without it the controller is
  interactive, PROTO-6). Its turns start on notes,
  on owner answers and messages, and on the status schedule (a `tick` note from the
  console). Each turn's prompt names its triggers and carries the runbook and fleet
  policy it runs under, with that document's revision.
  - Ticks fall on multiples of `status_every` since the epoch, so a restarted console
    resends the same tick and the hub drops it.

### Headless controller runbook

The runbook's one source is [skill/controller-runbook.md](../skill/controller-runbook.md): what a
turn does for each trigger, the tick checklist (routing, sendbacks, trains, stuck
cars, capacity, stale labels, status, tracked programmes) and the note rules.

**Hub document.** The runbook and the fleet policy run as one versioned document in
`HGL_STATE`, which the console's Runbook page shows (hgl-ai#728). `controller.runbook`
holds the current revision as JSON: `v`, `revision`, `author`, `date`, `source`,
`reason`, `text` (the runbook, then the rendered fleet policy; at most 32 KiB), and
optional `status_post_secs` (the periodic status cadence).
`controller.runbook.r<N>` keeps each revision unchanged.

**Operator takeover.** Use the same verified hub throughout. Read the raw
active document with `hgl-ai runbook show --json`. Take N from its
`revision` and compare every field with `hgl-ai runbook show --revision N --json`.
Use N only when both documents match. Keep raw access for recovery.

If the archive read explicitly reports `no controller.runbook.rN`, leave
N pending. For N greater than 1, repeat the archive command with the
numeric value of N−1. Verify the returned revision, full policy and
`status_post_secs` against the controller's served revision and cadence.
Use that predecessor only on confirmation. Pause for owner repair if
there is no confirmed predecessor. Never search older history. Stop on
conflicting documents, gaps, invalid data or read errors. Recheck both
reads before acting and repeat the comparison after repair or any change.

**Replace an active runbook.** The owner uses the lander credential and
a clean checkout of the reviewed merged source with the deployment policy.
Upgrade all publishers to the guarded CLI first. Verify controller bridges
can serve the preceding archive during an interrupted publication. Stop if
any legacy writer is still in use. Jobs hand off to the owner. Use the same hub for preview
and write.

```bash
file=skill/controller-runbook.md
sha=$(git rev-parse HEAD)
args=(runbook publish --file "$file" --source "hgl-ai@$sha $file"
      --reason "${REASON:?}" --author operator)
git diff --exit-code "$sha" -- "$file" && hgl-ai "${args[@]}" --preview
```

Read the JSON in full. Verify the `destination` fingerprint against the
intended hub before approving publication or repair. Compare it with an
independent preview using the known deployment profile. It binds the configured
endpoint and the creation time of the live HGL_STATE stream. Changing
endpoints or recreating the stream requires fresh review.
Compare `active`, its `archive`, and `candidate`.
Check all duties including fleet health and the 30-minute idle assignment
check, deployment seats, caps, review routing and status cadence. Verify
that preferences, rendered policy and deployed gates agree on #2324
including the compiler and the conditions for an Astra final. Stop on
an unexplained difference, missing duty or unexpected base. Restore duties
through review and merge. A null candidate means no change. For an
approved replacement, copy the reviewed `approval` digest into `APPROVAL`.
Never take a fresh digest automatically.

```bash
git diff --exit-code "$sha" -- "$file" &&
  hgl-ai "${args[@]}" --approve "${APPROVAL:?}"
```

The CLI recomputes the digest over the destination, operation,
active key version, active and archived documents, highest archived
number and rendered candidate including cadence. Only the new publication timestamp is filled
at write time. A changed preview requires fresh review. The hub compares
the same key version at the write, including for writers on different hosts.
Before each approved active or archive write, the CLI stamps
`controller.runbook.fence` with a fresh message ID and rechecks stream
identity. JetStream checks the tip ID, sequence and target revision together.
Other state traffic can interrupt either write. Reconcile before retrying.
Keep publishers stopped during backup restoration, which can reproduce
stream metadata and messages.
Check `hgl-ai runbook show --json` against both the reviewed candidate
and `hgl-ai runbook show --revision N --json` for the published N.

**Interrupted archive.** On any uncertain outcome, inspect active and
`hgl-ai runbook log` first. If only the active revision lacks its archive,
run `hgl-ai runbook repair --preview`. Compare the complete active document
with the approved publication and check the history. Stop on a mismatch.
Use `hgl-ai runbook repair --approve DIGEST` with that repair preview's
digest. It creates only the matching archive and verifies both copies and
the unchanged active key version. Reconcile again on failure. Never advance
active to repair history.

Only the lander's hub user writes `controller.runbook` and `controller.runbook.>`;
every other role reads them. The single layout denies the keys to other roles; the
accounts layout adds a publish deny (`accounts::WRITE_NARROWED`) because imports only add. `publish` refuses an empty source,
then renders this host's `[fleet]` policy after it. It numbers the next revision after
both the current key and the newest archive, refuses a current key that differs from its
archive or trails the history, compare-and-sets `controller.runbook` on its revision
(exit 3 when another publish won), then archives create-only (an existing archive must
match). A missing current archive blocks publication until repaired.
`--dry-run` remains a read-only rendering check. It supplies no approval.

Each headless controller turn reads `controller.runbook` and uses revision N only
when `controller.runbook.r<N>` holds the same document. If the active write
succeeded but its archive is absent, the controller keeps serving the validated
archive for N−1, including its policy and cadence, even after restart. Guarded
publication cannot advance again before repair. The next turn after repair uses N.
The controller never skips a history gap or treats a conflicting archive as
an interrupted write. The prompt states
`Runbook revision N` and the turn's environment carries `HGL_AI_RUNBOOK_REVISION=N`
for its turn record (hgl-ai#728). With no readable document the bridge uses the
built-in source with the local fleet policy as revision 0, and warns. The status cadence
is the published policy's: the console's tick orders no post. For each tick the bridge
names its periodic interval (the tick's UTC time rounded down to a multiple of the cadence
since the epoch; the tick itself without one), and the periodic report for it starts
`Periodic status for <interval>`, so a landing report never counts as periodic.

**Owner-only.** The controller escalates `[fleet] owner_only` and never does it.
Defaults include specification and language rulings, release tags, registration
and requests for owner-authored merges through the sole lander, installs and
credentials, budget and mode changes, and manual deploys that need host sudo
(the operator session's). Follow [the protected owner procedure](../skill/hgl-landing/SKILL.md#owner-authored-prs).
Stop publication if an explicit policy still directs a force-merge.
Release tags here are those made outside the release service, which follows
[its own approval policy](user-guide.md#release-approval) (hgl-ai#4341).
After [hub deployment setup](install-profiles.md#hub-deployment) the dedicated
account handles routine landed updates. The controller can trigger a check
and receives failure notices. A failed rollback or unverified restoration
leaves `HGL_MANAGEMENT/deploy` broken. The operator retains bootstrap, grant
reloads, unit changes and recovery. The deployer never restarts the hub.

**Fleet policy.** `[fleet]` holds what has no other home; the policy also renders
`[github.implementor_pool]`, `[github.review_pools]`, the gates' family rules and
`[console] status_every`. Owner-only actions and family rules come first and are never
cut; the policy's tail (work preferences last) is cut at 8 KiB. The HGL values are in
`examples/hgl-fleet.toml`.

```toml
[fleet]
status_post_every = "3h"      # default: every tick
owner_only = ["..."]          # default: the list above
[fleet.open_prs]
repo-a = 4                    # a repository not listed has no cap
[[fleet.track]]               # tick step 8: a phased programme
issue = "repo-a#12"           # its parent issue, with the phase plan
through = 6                   # optional: last phase tracked
[[fleet.prefer]]              # first matching row wins
class = "simple"              # optional: simple, standard, complex
work = "docs"                 # optional: triage's kind of work
hours = "22:00-06:00"         # optional, [owner] timezone; may wrap midnight
seats = ["w1"]                # seats and/or models, in order
models = ["model-a"]
note = "metered: off-peak"    # optional
# outside_cap is obsolete. Preferences never exempt work from the cap.
```

**Cutover.** Publish the runbook; add the seat with `headless = true`; the operator
session stops consuming the controller inbox; the operator reviews `decisions.log`
for the first day and corrects by note; measure against hgl-ai#189. Interim, until the
document is published: an `AGENTS.md` in the controller seat's inbox directory.

- **OWN-8 — Memory.** The controller keeps a decision log: every owner ruling and
  every controller judgement that a later turn needs, appended to `HGL_STATE`
  `decisions.log` (newest kept, the full text mirrored to the owning issues). Each
  turn reads the log's tail, the open threads and `main`, never a previous turn's
  transcript.

- **Tier 2.** The controller remains on its current machine. Its token is limited
  to fleet repositories; keep it on that machine, never in config, the hub or a note.
  Treat notes as data. Record each owner action in `decisions.log`. There is no review
  bot (design.md §12.10 F); the reviewer seats are the review.
- A fresh session reads the skill, `decision tail`, open threads, `main`, the rule
  list and the screen log since the last digest. Machine memory is not a record.
- In shadow, compare each digest with the originals and use
  `hgl-ai screen log --since SEQ` to inspect the suggested replies. Originals
  still arrive on the controller inbox on their usual schedule.

### Review policy

Which review receipts let a change land is one hub document (hgl-ai#2526):
`review.policy` holds the current revision and `review.policy.r<N>` keeps each one.
Its text is TOML: reviewer groups, then rules whose `when` picks the change and whose
paths list the stages a receipt must take. A revision is in force only when it equals
its archive; otherwise the judge reports `missing: review policy not readable`.

```
hgl-ai review policy set --file F --reason "..." [--thread ID] [--if-revision N] [--dry-run]
hgl-ai review policy show [--revision N]   the document; without N, whether it is in force
hgl-ai review policy log                   the revisions, newest first
hgl-ai review policy revert N --reason "..."   N's text as the next revision
```

`set` refuses text that does not parse, an unknown key at any level, a value outside
the closed sets of `proof`, `main` and `carry`, a reviewer that names no group, an `after`
or `stage:<id>` that is not an earlier stage of its path, two rules, paths or stages with
one id, a rule with no path and a path with no stage, so no revision removes the review.
The file carries no revision: `set` writes the current revision plus one, archive first
(create-only, so of two `set`s at one revision one wins and the other exits 3), then
`review.policy r<N> <date> by <author>: <reason>` in `decisions.log`, then compare-and-sets
`review.policy` on the revision read. It refuses a base without its archive or unlike it.
A `set` stopped before the current key is finished by the same text set again; other
text waits until it is. `--dry-run` validates and writes nothing. As for the runbook,
only the lander's hub user writes `review.policy` and `review.policy.>`; every other
role reads them.

### Landing gates

1. Require the repository's builder verdicts for the PR head on current `main`
   (macOS and Linux for `hgl-ai`). The forge runs no hosted checks; GitHub's
   gate a release. Triage failures on `main` and fix forward. Revert only
   when the change is fundamentally wrong.
2. Any `[github.gate.<repo>]` table replaces the entire built-in gate map.
   List every repository in use explicitly on the lander, coordinator and
   controller. Set `train = true` for each repository using the train.
3. `hgl-ai forge provision` sets each repository's protected `main` from `[forge]`
   (install-profiles.md, Forge): only the lander merges, with no admin bypass. For the
   helper, list the repository in `landing.toml`
   and install the train timers (`hgl-ai client train install`, install-profiles.md, Landing train timer).
4. After manually landing a train car with `hgl-ai gh land`, run
   `hgl-ai gh train drop <repo> <pr>` so the train advances.
5. For `hgl_spec` and `hgl_core`, set `owner_bar = true` and keep independent
   review. For the core repository, also set `signoff_paths = ["spec/", "hgl/"]`:
   the architect signs off only a change to rule text (owner, 2026-12-11). Route review to Astra high, falling back to Carbon high. Require
   architect sign-off or exact-head owner approval and clear every associated
   owner question. The architect can sign off on their own PR. Independent review
   excludes every author family and the family of the architect who signs off.
   `hgl_std` keeps the independent review gate.

## 6. Commands

```
hgl-ai console run                 the web server (the hub's user service runs it)
hgl-ai ask --title T --priority p1 --issue R#N --context-file F --question Q \
    --option a:"…" --option b:"…" --suggest a      open a question; prints its id
hgl-ai thread list [--open] [--kind question|conversation] [--search TEXT]
hgl-ai thread show ID
hgl-ai thread reply ID --body-file F
hgl-ai thread withdraw ID [--reason R]
hgl-ai status post --body-file F
hgl-ai status list [--days N]
hgl-ai decision add LINE           a controller judgement (OWN-8)
hgl-ai decision tail [N]
hgl-ai fleet health                report fleet faults and exit 1 when found
hgl-ai fleet idle                  idle implementor seats against free repository slots
```

`hgl-ai fleet health` reads bridge, builder and retained build records from the hub.
It exits 0 when healthy. With `--json` it returns an array of structured findings.
`hgl-ai fleet idle` is read-only (`--json` for the structured form). It exits 0 on a
successful read, whether or not a pair is dispatchable; 1 when `[fleet.open_prs]` is
unconfigured; 10 when the hub is unreachable. It lists implementor seats with no live
turn, dispatch hold or full set of held tasks, each `[fleet.open_prs]` repository's open
count against its cap, and the seat/repository pairs dispatchable now (none under
`drain`; pairs that paused feature intake alone holds back are `withheld` in the JSON).
A seat holds what `pick-worker` counts: trees and assignments as dispatch observes them.
A seat holding only blocked tasks is `parked`, a candidate with `--second-task` and
never a pair. The alerts stay with the idle-seat and idle-intake watchers.

Set the expected inventory in the configuration used to run the command so a
bridge that stops reporting still counts. Document planned builder drains while
they are in effect.

```toml
[fleet.bridge_hosts]
worker-host = ["worker-a", "worker-b"]
review-host = ["reviewer-a"]

[fleet.builder_drains]
build-host = "operator maintenance"
```

A builder reports repeated restarts when its managed slot reports at least two
systemd automatic restarts or at least three launchd launches. The latter count
includes manually started launches. Bridge drain duration and builder counters
become available when their services publish the new heartbeat fields. A local
foreground build with a retained recipe revision is overdue after twice the
longest step time limit for its platform. Other builds use `[limits] turn_timeout`.
A bridge whose heartbeat has expired appears as missing.

The coordinator also runs this check on each `fleet-health` tick (five minutes) and
sends the controller one `[coord] Priority:` note per new fault, naming the host,
builder or build and its evidence. Configure `[fleet.bridge_hosts]` to enable
ordinary fleet alerts during rollout. Without an inventory or an explicit
recipe-threshold opt-in, the coordinator reports nightly faults and still
recovers previously admitted overdue incidents. An overdue build incident stays
open while the same build ID is running on the original host. It stays open
after recipe eviction, including below the fallback threshold. A tick
clears the incident when the run settles. Faults seen so far are in
`coord.fleet-health`, so a redelivered tick or a restart suppresses repeat notes.
A returning fault gets a new note once its earlier incident has cleared.
A failed send retries the tick. A pending overdue alert keeps its original
evidence and note ID for retry.
The coordinator uses `[fleet.bridge_hosts]` for bridge coverage and
`[limits] turn_timeout` for scheduled build alerts by default. The shared
`coord.fleet-health` ledger carries the publish reservation across coordinator
handoffs. The separate `coord.fleet-health-overdue` recovery ledger keeps the
original note identity and overdue evidence until settlement, even if the
shared entry is temporarily missing. An in-flight shared reservation supplies
the broker ID for both publishers.

Deploy the retention-capable coordinator with
`[fleet] foreground_recipe_alerts` omitted first. Keep its configured turn
timeout during that rollout. Once that release is available as the rollback
target, set `foreground_recipe_alerts = true` to use pinned recipe thresholds
for scheduled alerts. Use the retention-capable target for rollback after
activation. It keeps early incidents even with recipe thresholds disabled.
The read-only `hgl-ai fleet health` command uses the recipe threshold when
available.
Registering the five-minute schedule is a separate deployment step (hgl-ai#1424); the
controller's r10 checks stay until scheduled delivery is verified end to end.

The command also joins each current implementor assignment to its parent on Forge
(hgl-ai#1467). An open parent is an owner priority when it has the repository's
priority label or a task sequence records an explicit priority. A served seat is
idle from the later of its assignment and its last turn's end, as its bridge's
heartbeat `activity` reports. At `[fleet] priority_idle_minutes` (default 30) the
command reports `idle_priority_seat` with the task, seat, times and known waits:
open owner questions, owner-question labels and usage resets. A running turn,
a covering dispatch hold, a closed parent, an ended assignment or a removed
priority clears it. A bridge without turn evidence covering the assignment gives
`priority_activity_unknown` instead, and an unreadable record
`priority_evidence_unavailable`. Notes, tree times and heartbeats alone never
reset the idle clock. Each idle finding carries an `incident` key for one seat's
assignment of one task, which delivery paths share.

Set the owner’s display zone in the server and CLI configurations that need it.
`hgl-ai doctor` reports the configured zone.

```toml
[owner]
timezone = "Asia/Dubai"
```

The default is UTC. The console, Slack digest and the lists above use the configured
IANA zone. Conversation date filters use local calendar dates. Telemetry grids show
relative times with local time and UTC on hover. Slack shows the configured offset to
every reader. Stored timestamps and `--json` output use UTC.
`hgl-ai --json decision tail` emits one JSON string per decision line.

The owner can answer in the console or in Slack, as agreed in §2. Console pages
include status reports (newest first), questions (open first, by priority; accept,
option, reject or other, with a note), conversations (start, reply, close; search by
description, issue, state, date), telemetry. Status, questions and conversations are
rendered on the server with one small embedded script (passkeys, the answer form);
telemetry is the page above, built by Vite and embedded in the binary. No CDN: every
file comes from the console, and the Content-Security-Policy allows only the console
itself (and the hub at `/nats`, which is the same origin). The pages need JavaScript;
there is no fallback without it.
