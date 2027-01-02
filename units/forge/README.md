# Forge adaptor

Webhook, Ready and review thread slices of #2392. Copied from v2 at
`96f595fd1f04a002f9e6fa3b825232375ef8ba10`:

- `crates/forge/src/forge/forgejo/adaptor`, `merge_event`, their tests
  and the repository reads in `forgejo.rs`
- `forgejo.rs` commit ranges, merge base and tree comparisons,
  `forgejo/reads.rs` branch lookup and `forgejo/write.rs` PR creation,
  with cases from `crates/gh/src/forge/tests/forgejo.rs`,
  `forgejo/two_b.rs` and `crates/forge/src/forge/write/conformance.rs`
- `forgejo.rs` code comments, line conversations and review threads,
  `crates/gh/src/gate.rs` unresolved counts and their cases from
  `crates/gh/src/forge/tests/forgejo.rs` and `gate.rs`
- `forgejo.rs` closing references, `tier_issue`, `issue_labels` and
  `label_history`, and the owner rule of `crates/gh/src/tier.rs`
- `forgejo.rs` `owner_reviews` and `latest_owner_review` of `forge.rs`
- `forgejo.rs` commit statuses and their summary, `crates/gh/src/bot.rs`
  and the owner's request of `bot_request.rs`, as `table.rs::pr_info`
  puts them together
- `crates/forge/src/forge/http`, its tests, `private_text.rs` and
  `origin_of` from `crates/forge/src/exec.rs`
- the comment, the labels and the new issue of `forgejo/write.rs`, the dependencies of
  `forgejo.rs`, and their cases from `crates/forge/src/forge/write/conformance.rs`
  (read at `69b82d40`)
- `crates/proto/src/events/forge.rs` and the merge fields in `events.rs`

Run `hgl-ai-forge` with the kit's host file. Set `[forge.hub]` to the
v3 URL and credential for identity `forge`. In `[forge]` set the webhook
`url` (HTTP loopback), `events` (subscriptions), `secret_file`, `api_base`,
`token_file`, `owner`, `repositories` (bare names), `main_branch` and
`review_bot`. Use a separate v3 hook, private signing key and private API
token. By default no Ready can write to the forge.

Only `serve`, or no words at all, starts the adaptor, and it takes no `--json`.
`--host-file FILE` and `--json` can stand before `forge`, `issues` or `help`. Any other flag
there, also the front's `--config`, is a usage error.

**On a Mac** the program is the client of a seat's turn alone.
`hgl-ai issues` goes by the turn's relay and needs no credential; outside a turn it is refused.
`serve`, `receive` and `hgl-ai forge` are refused there, and Git's hook is not compiled in.

## Live operating settings

The adaptor reads `doc.rules.rules` before startup and every 30 seconds, including
in standby. The `forge` section can override `events` and the figures in
`standby`, `comparison`, `refused`, `risk`, `read`, `tier`, `landed`,
`decided`, `write`, `receipt` and `find`. For example,
`forge.find.hits = 8` replaces the host file's hit count. Removing a field restores
the local value, or the built-in default if the file omits it. Removing
`forge.events` restores the startup subscriptions. Invalid updates leave the
last usable overrides in force. Health reports the reason under `forge-rules`
and shows the current event selection and figures in the respective checks.
The `issues` check includes the effective `hits`, `visibility_looks` and
`public_cache_s` (how long the cached public status can be used).

`hgl-ai forge override` reads `forge.overrides.answer_wait_s` at invocation and
falls back to its local wait if the override is absent or unreadable. The HTTP
timeout remains a startup setting because write settlement can outlast the request
and must stay above its transport timeout. Constants without fields in the
contract retain their compiled values.

Webhook signature verification, served repositories, writer identities and
scopes, and independent receiver settings are controlled by the installation.
The search directory and decision console URL are local settings. Rules can shorten
the lifetime of cached public visibility within the host file’s limit.
A lower valid local limit applies at the next search, including while an older
rules snapshot is retained.

## Ways out

```
hgl-ai forge override read REPO N --reason TEXT [--thread ID] [--id ID]
hgl-ai forge override skip|unskip MESSAGE --reason TEXT [--thread ID] [--id ID]
```

The operator's own `[hub]` sends it. `override` alone lists the ways. If the effective
`answer_wait_s` (default `300`) expires before an answer arrives, ask again with
the `--id` that the command prints. In the table a
command without its group is one of these.

```toml
[forge.http]
timeout_s = 30        # how long one HTTP request to the forge may take (read at start only)

[forge.override]
answer_wait_s = 300   # how long `hgl-ai forge override` waits for the answer
```

| What stalls | The way past it |
| --- | --- |
| A webhook was lost, or an unknown count of threads | `read REPO N` |
| A Ready that waits for the forge, its history, a row or a file of another version | Mend what the health check `ready-*` names, or `skip` its ID. The task's next Ready goes on |
| A Ready whose reason names a commit with no recorded push | None confirms the head yet (#4545). If the forge shows the push within `unproved_s`, the Ready goes on by itself. Else it is refused, and the task's next Ready meets the same hole |
| A Ready whose head the histories do not prove | The next webhook or read can prove it. Else its worker and the operator are told after `unproved_s` what helps, mostly a distinct commit |
| A refused Ready | A new Ready, once what the refusal names is right |
| The creation of a pull request whose answer was lost | None is needed: it is looked for, and sent again after `settle_s` of `[forge.write]` |
| The task's pull request is closed | Open it again on the forge, then a new Ready |
| The task's pull request was deleted | A new issue for the work |
| A head that returned while the histories had a gap | Push a new commit |
| A landing that cannot be closed | `skip` the landing's ID, which the health check `landed` shows. One that was saved before #4307 has none: let the token write |
| A decision or an answer that cannot be written | `skip` its ID, which the health check `decided` shows |
| A tier label that cannot be set | Set it by hand on the forge |
| A review receipt that cannot be written | Nothing waits for it |
| A `req.forge.write` without an answer of the forge | It ends with its request. The same key goes on from there |
| Risk evidence or an owner's review that cannot be read | `read REPO N` once the forge is mended. Nothing gets a head past it before that: the lander refuses `override merge` until #2962 |
| An event that the kit cannot get past | `skip` its ID |
| The adaptor does not start: a setting, a credential, a document that it cannot read | The owner's step, or the version that saved the document (`hgl-ai deploy override roll`) |
| The receiver refuses each push | [Receiver](#receiver): `state N`, then `renew N` on the forge's host. There is no command by the hub yet. If an attempt of the lander then holds up the others, `hgl-ai land override drop` sets it aside |
| The receiver cannot read the forge's tables, its settings or the hub | The owner's step in `[receiver]`, or mend the hub: the lander then asks again. Nothing lands before that, since the lander refuses `override merge` until #2962 |

## A repository that v3 only follows

Set `landing_settings` in `[forge]` to the absolute path of the root-owned landing settings
(`file.lander.landing.v1`). The adaptor reads one line of it: `followed = true` under
`[github.gate.<repo>]`. Absent or false is served.

In a followed repository another lander lands, so no event's record is written there, also
if it has a `[[forge.ready]]` row: no pull request, tier label, landing, review receipt,
decision or answer. A Ready is refused. What was saved before the line and not written yet
is settled without a write; a queued Ready waits for the line to go, or for a skip. Its
webhooks are published as any other's. One write stays: a `req.forge.write` that opens an
issue.

The file is read again at each use, so a change of the line needs no restart. If it cannot
be read, the adaptor does not start; later the last good lines stay in force. The health
check `followed` names the repositories and says what is wrong, also that
`landing_settings` is not set: then every repository counts as served.

## Ready

One `[[forge.ready]]` row in the host file for each repository whose Readies
are taken. No task is named there. The example values are illustrative.

```toml
[[forge.ready]]
repo = "demo"
writer_id = 7

[[forge.ready.scope]]
label = "unit:{unit}"
paths = ["units/{unit}/"]

[[forge.ready.scope]]
label = "unit:kit"
paths = ["kit/"]

[forge.refused]
shown = 5     # so many tasks with a refused Ready are kept for the health check
quoted = 300  # so many characters of a quoted name or list stand in a refusal
unproved_s = 300  # a Ready whose head the forge does not prove for so long is refused

[forge.comparison]
max_boundary = 64        # most merge base candidates in base..head
max_pages = 1000         # most pages per listing or commit replies on the first-parent walk
max_page_bytes = 8388608 # most bytes read in one HTTP reply of a comparison
max_bytes = 67108864     # most bytes across a listing or the first-parent walk
```

`[forge.comparison]` is read again before each Ready comparison, so raising a limit needs
no restart or build. A value that is not valid leaves the last good ones in force, and the
health check `comparison` shows them.

`writer_id` is the numeric ID of the dedicated forge writer. Its token needs to
read its own identity, repository data and Git objects, create pull
requests, edit their descriptions and set labels. The adaptor makes no Git pushes.

**Scopes.** A changed path must be allowed by a scope whose label the issue has.
With several labels, the paths of each are allowed; the lander still refuses a
change that crosses units. `{unit}` stands for one name, `[a-z][a-z0-9-]*`, in the
label and its paths. A scope with the exact label comes before one with `{unit}`.
A scope with no `label` holds for every task. A path ending in `/` allows a
directory tree, `"/"` the whole repository, and any other path one file. So the
row of a repository without `units/` has one scope, `paths = ["/"]`.

The rows and the figures are read again at each attempt: a change needs no restart.
A file that is not valid leaves the last good ones in force, and the health check
`ready` says why. The adaptor reads `repositories` and `main_branch` at startup.

**The worker.** A Ready names its task's worker in `seat_parts`: `impl` from the
role `implementor`, `pin` from the role `pin-updater`. All else is the same for both.
The adaptor reads `doc.bridge.seat.<worker>` at each attempt. The Ready is taken if
the worker is not cleared and a binding of the task's present life that is not void
names the host whose bridge sent it. The record keeps the bindings of the lives before
the task was opened again: they count no more, and a Ready from before that is refused
on any host (#5275). An earlier binding counts once a finished turn has proven it: a Ready can
wait while its task moves to another host, and the check of the live head decides
whether it is current. The bridge voids an unproven one at a move, and its Ready is
refused. A repeat of a published Ready is done and never refused, whatever has changed
since: the settings, or its worker was cleared.

**The branch** is the Ready's, which roles checked on the forge. A Ready without one
takes the branch of the task's saved claim. The main branch and a branch that
another task has claimed are refused.
Whenever a task's claim becomes active, gains a pull request, advances to a later life or is restored to unsent, the adaptor updates `doc.forge.branch.<repo>.<issue>` (`doc.forge.branch.v1`) after writing `doc.forge.binding.*`.
At start, before serving any Ready, it reconciles every saved binding into `doc.forge.branch.*`.

**Closing lines.** In a Ready, use `Closes #N` or `Also settles #N, #M`
to name other issues settled in the same repository. The adaptor writes them
on one `Also settles` line below the generated task line. Use `Part of #TASK`
or `Refs #TASK` to replace the task's closing line with `Part of #TASK`.
A Ready without directives leaves the closing lines alone. The worker receives a
refusal for unknown issues and references to another repository.
A new pull request is created with these lines. On an existing one the adaptor edits
the description. Forgejo has no conditional edit, so a change that somebody makes
between the read just before that write and the write itself is lost.

**The author's words** stand in the description too, above the adaptor's marker, between `<!-- forge-ready NUMBER DIGEST -->` and `<!-- /forge-ready -->`. The number grows with each change, and the digest is of the number, the words and this task's marker.
They are the Ready's headline and the body that its author sent.
What roles adds is left out: the first line, the paragraph on the model and the test result with all below it. So are the closing lines.
Formatter diagnostics and merge remarks of roles that stand in the author's text or right below it are shown with it: the event does not tell them from a section of the author's.
A later Ready replaces that part alone, also at the same head. The adaptor then reports no push.
All else in the description stays. A Ready without such words changes nothing there, and neither does a pin updater's.
The adaptor keeps the last number and a digest of all that stood around its part. A part is replaced only while it has that number, its words have the digest in its first line, it stands outside fenced code, and the rest of the description is as it was when the part was written. So an example that a person wrote is never replaced.
The adaptor's own closing lines and the kind of line end do not count for the rest. Any other edit of the description, also one far from the part, makes the next Ready with new words add them once and leave the old part: nothing tells it from a copy. An example that was there before changes nothing.
If somebody changed the words or took out one of the two lines or both, what stands there is theirs. A part from before there was a digest is not known, nor one that an edit without an answer was to replace. The new words are then added above the marker, and the log says so.
Without the marker the description is left alone. A marker in fenced code, also in a code block that was left open above it, counts as none: the words are left out, and the log says so. A Ready that changes the closing lines is then refused.
Credentials and home paths are masked.
A space of no width parts each word from the reference after it, whatever closing words the forge is set to, and the `@` from a login. So the words close no issue and notify nobody, and the references stay links.
They are put in only as far as the whole description, what others wrote included, then has at most 60000 characters. They are cut at a paragraph for that, and a line says so.
Where there is no room for that line, the words are not put in, and those of an earlier Ready stay.
This limit is for the words alone: a change of the closing lines is written also where the description is full.

**A refusal** says its cause and what to do, in the log and in the health check
`ready`, which shows the newest ones, one for each task. A task's refusal goes once a
Ready of it is taken, and at a restart. A Ready for a repository with no row is
refused too. If the hub or the record cannot be read, nothing is refused: the Ready
waits. A record without its `repo`, `issue` or `bindings`, or of another task, counts
as one that cannot be read.

Each refused Ready is published as `evt.forge.refused.v1` before it is settled, from the direct path and from the queue.
`to` is `worker` for the causes `outside` and `moved`, for an empty `comparison` and for closing-line refusals, and `operator` for the rest but the next.
A Ready on another branch than the task's active claim also goes to `worker`, with the claimed branch in `expected_branch`: the worker's bridge mends it without a model turn, and nobody gets a hand-back (hgl-ai#8977).
That is so only for an implementor's Ready with nothing else wrong: not if it has v2's `ready_authors`, which the bridge does not mend, its branch is another task's, it names another pull request, the task's pull request is closed or is still open from an ended life, or the claim is of other settings.
A refusal has one event, but for a head that stays unproved it has two: first `operator`, then `worker`.
Each goes out for each such Ready. The coordinator gives the `worker` one to the controller too if no worker is bound or the worker has had that cause at that head, so the controller can then have two notes (hgl-ai#7358).
The refusal is saved first, in `doc.forge.refused.<id>`: the Ready stays refused after a stop, also if what was wrong is right by then, and no event is published twice.
So the way on is a new Ready.
If the hub does not take each event, the Ready is tried again, and only what is missing is published.
These are in the log and in health only:

- a Ready with no readable task or head: there is nothing to publish under;
- a message that is no valid `evt.roles.ready.v1`, or whose id is another Ready's:
  the contract has no cause for it;
- a refused unskip: the operator has the answer. Once the hub has an event of the
  first refusal, each unskip gets the same answer, and only a new Ready helps. An
  unskip asks the hub for it if the adaptor has not saved that it is there. Until
  then an unskip is checked afresh.
  Where the hub has only the first of two events, the unskip publishes the other, also if the settings have changed since.

**A task that was opened again** starts its claim anew at the first create of the later
life, on a new branch or the same one, with a new marker. The claim goes by the `life` of
the bindings and, where the bind that began the life named none, by that binding's number.
A turn of the life before can still run after the opening. So a Ready is of this life only
if it came after the coordinator's decision for the worker's first binding of it that is not
void (`step`). It waits while the hub does not have that decision, also if the hub has dropped
it: `skip` such a Ready, and have the coordinator start the task again. The claim keeps the
place in `since` from the first look on. Where no bind names the life, the claim keeps its
workers in `begun`: the one that began it, and each other once a Ready of it is published. A
new binding of one of them begins the next life. Another worker is of the claim's life if both
were bound since the issue was last said to be open or closed, or if it was bound later and a
worker of that life still has it. Else its Ready waits: its bridge clears it if its own life has
ended, and a worker that the claim has begins the next life with its new binding.
It keeps the pull requests before in `past`, once the forge showed that they were the
task's. They stay the task's, and a closed one of them does not count for the branch. A
create without a known pull request can still arrive for `settle_s`, so the later life
waits for that. A number that the create's answer gave is also read by itself, since the
list can lack it. When the marker proves a number during reopening, the claim keeps it
in `recovered` until binding or replacement. If a later read loses the marker or disagrees
about closure, the Ready waits and checks that number again, even after a restart.
If the last one is still open, the later life goes on with it from the
first Ready that is published, and a Ready on another branch is refused until it is closed.

A task is in hand from its saved claim (`doc.forge.binding.*`) on, also after its
row has left the settings: scans, webhooks and the start follow its branch and its
pull request.

The Ready must name the exact live head. The
adaptor checks the open issue, its labels, branch, main and complete
changed paths from the unique merge base. A comparison with inconsistent
tree pages, incompatible Git modes or an oversized encoded snapshot is
refused before creation. An HTTP 200 that is not the answer asked for,
such as a proxy's error page, a truncated body or a missing count, proves
nothing and is retried. A PR of the branch in any state counts, because
even a closed one spends the branch. The comparison cases cover range
parents and recursive trees. Merge commit verification, statuses
and root-only reads are outside this slice.

Only the holder of the `doc.forge.binding.*` claim can POST. After taking
the claim by revision, it checks the issue, base and branch again. A
failed check, a pre-send failure or a definite rejection restores the
unsent state at that claim revision. Connection failures and HTTP 421,
425 or 429 defer the Ready for retry. A permanent rejection such as 403
or 422 records the refused Ready ID in the same reset. A replay after
a failed acknowledgement or queue advance cannot retry it. A corrected
Ready with a new ID can still create the PR.

Uncertain outcomes keep the claim spent, including malformed success
replies and server or gateway failures that may follow creation. If the
forge then shows no pull request of the branch for `settle_s` of
`[forge.write]`, counted from the last try, the next attempt sends the
creation again (#4307), with the same marker and the number of the try. If the first
one arrives after all, the forge refuses the second with HTTP 409, and the next attempt
finds the first. Any other permanent rejection refuses the Ready, unless the forge shows
the first one by then. The rejection is saved before that look, and nothing is sent until
the look succeeds. The claim stays spent, and a new Ready sends the creation again.
A try that made nothing for sure, as with HTTP 429, starts no new wait.
The claim keeps the branch tips of all tries. The number in the marker says which of them
the pull request can have been at (#5275).
The adaptor saves any returned number before the next read. After a lost
reply or restart, it reconciles by branch, writer, marker, any saved
number and current PR fields. The start finds one that closed meanwhile the
same way, and publishes its closure. No answer can rule out an in-flight
write, so only time does. The same holds after a crash before sending or
before recording a rejection. Keep the marker until
the binding is confirmed. Never reuse a branch within one life of the task. A push updates
the PR on the forge. Each subsequent Ready rechecks the association
and comparison. A stamped PR must agree.

Exhausting the page limit on a fixed commit range refuses the comparison.
On a transient failure the adaptor saves the whole event and its place in
`doc.forge.deferred.*` and appends its routing fields, with the repository,
issue and branch, to a per-task FIFO in `doc.forge.retry.*` before
acknowledgement. Each queue that holds a Ready has one worker, found from
the outstanding slots at the start, which ends when the queue is empty.
The worker removes a slot after its cursor advances. Skip and unskip retain
the original separately. Health reports
the ID at the front of each such queue and what its last attempt waited for: the
read of the forge that failed, the hub, or a state that is not there yet. This
includes a wait that ends before the attempt, as while the hub has not yet settled
the delivery. The log has each new reason. Other tasks continue independently.

A queued Ready keeps its branch, writer, main branch and forge: if one of them
changes in the settings, it is refused. Its worker's record and the scopes are read
again. If its repository's row has left the settings it writes nothing. Health says
so, and it waits until the row is back or it is skipped. One that is published already
is done also then. A slot that cannot
be read, such as one from before the slot named its task and host, holds the later
Readies of its own task only. Health names its queue and, if the slot has an ID, the
`skip` that ends it. Replace the program
only while no `ready-*` check fails.

Once the hub confirms settlement, the worker rechecks the assignment
and live refs. A lagging PR can catch up while its branch still matches.
A newer branch head supersedes the old Ready. Persistent failures use
the kit's `doc.forge.stuck.*` states. The record stays `stuck` while a
retry reads the forge, so `skip` is done at once even if the forge hangs,
and the retry stops there. It is `trying` only from the create claim to
the outcome of the POST, and for the publication, also that of a refusal. A retry and `skip`
compete for the same revision, so a skipped Ready starts no write.
Retries wait 1 second, then twice as long each time up to 32 seconds.
After the kit sets the record aside and marks it termed,
the next item can proceed. An `unskip` retries the original inline under
the kit lease and must finish publication before reporting success.
On lease loss, startup leaves that batch for the redelivered override.
Under the lease, `unskip` first checks for a committed batch or receipt
from either the original delivery or a previous `unskip`. It finishes
that work even if deferral failed or the assignment changed or was
retired. To start new work, `unskip` requires a matching saved assignment,
message and stream position. If the kit skipped the delivery before
either a commit or deferral, send a fresh Ready.
The adaptor retries transient lookup failures and reports unreadable
documents to the kit. Publication retries release the PR
lock during backoff so other deliveries for that PR can receive HTTP 423.
The adaptor reads the item of such a delivery again once the unskip has
finished, once for any number of them. The read supplies the item's
state and its existing comments, not a push ID that the delivery carried.
During startup, an unfinished unskip or a provider read failure for an
individual open item defers that item while the workers start. The
adaptor waits for any required completion receipt and rereads current
state before publishing changes. An unavailable activity feed still
blocks Ready for the affected PR.

A fresh PR snapshot carries the issue, PR and head together, with
`files` and `whole`. A prior webhook stays in the stream. Ready publishes
an opening for a new PR or a supplement at the same head. A head move
requires a synchronized event with the latest verified timeline push ID.
Ready and signed webhooks share the push receipt. A return to an older
head needs a new push ID. If the timeline lags the live PR, Ready retries.
Before any Ready publication, including a same-head supplement, the
adaptor matches the timeline to the branch updates in the repository
activity feed since PR creation. An opening may have no push row.
While a PR is closed, branch updates appear only in the activity feed.
An ordered close and reopen can account for those updates before the
next push row. They count as visits and cannot supply a push ID.
The adaptor matches the close and reopen timeline comment IDs to
the PR's status actions in the activity feed. The reopen action orders
branch visits even when the delivery arrives after further pushes.
A failed history read leaves the closure available for retry.
Without matching actions, Ready keeps the earliest possible placement
of a published push and defers if the feed runs ahead of the timeline.
Push rows within each open period must match consecutive ref updates.
The last period ends at the live tip. A force push checks both endpoints,
and an empty range still takes one update. A verified push keeps its
activity position across retries and restarts.
Missing or inconsistent history defers publication. If the feed lacks a push
between two others, the Ready's reason names the commit and the pushes on both
sides of it (#4545). It does not if a later row is a push to that commit, since
the rows can be out of order. The pending batch
saves both the timeline position and the branch update count.

Each verified position saves the creation second and activity ID, in
that order. The adaptor rebuilds older ID-only positions. A later read
stops at the saved pair and requires the timeline to confirm any unpublished
push. The rows of the newest page are read again, since a row can appear
late. If the read limit comes before the saved place, the timeline must
show no closure since then and no push that the feed rows do not explain.
Scans and deliveries queue a background read for each open local PR.
Periodic reads refresh it. Ready waits for a queued first read even
when the head moves. The worker saves a position before any pending
moves so Ready can still prove them. It keeps the matching close and
reopen evidence until the saved push passes the reopen. It spends no
push receipt.
The first walk catches up with a second pass and saves its place only
if the PR cursor is unchanged. Ready reports a failed proof once, even
if a periodic read has already queued its retry.
When a page moves, the reader finds the last row it took and continues
after it. A changed row at that ID contradicts the read. The warning
names the failure and the number of pages requested.
A read with no saved place ends
at the PR's creation if the PR's own row is missing, and at the creation of its
task if the branch has no earlier row. A task's branch must not be older.

Ready asks the forge for the PR by base and branch, which also finds a closed
one. If that finds none, it reads the PR by its saved number. The forge names only
one, so Ready also reads the list, newest first, for a second PR or one to another
base. It ends at the saved number or, without one, at the task's own number. So it
reads one page for each 50 PRs made since then, whatever the repository's age. A
PR made during the read does not end it (#4211).

Both histories can lag the live branch. Tracking starts on the claimed
branch even if a scan or hook published the opening before the first
binding. Until the PR is verified, Ready saves exact task branch tips
on the create claim before looking for the PR, even if the create reply supplied
a number. A create response with identical head and base establishes
an empty opening. Forgejo can record the corresponding branch action
after creation without an opening timeline row. The adaptor checks
that the first action connects the preceding tip to that exact head
before excluding it from the post-opening updates.

Forgejo queues branch activity, so all of it can follow the PR's own
row. The empty row for the new branch, or the end of the feed, shows that
no earlier push exists. The first push is then the opening. Its head
must be the one in the create reply or, if the reply was lost, in the
opening timeline row. That row has the PR's author and creation time.
Any other first push defers.

Forgejo leaves out of the feed, without an error, the rows of an account whose
activity the adaptor's user may not see: one that is `private` or hides its
activity (#3657). If the feed has no push of the branch, back to the start of its task,
the Ready waits and its reason says this. Set the account to `limited`, or let it
show its activity. The Ready then goes on by itself, unless it was refused after `unproved_s`. `install landing` names such
accounts beforehand.

For a lost reply or another changed head, the adaptor uses branch
activity immediately before creation to identify the opening. A
different reported tip still counts as an observation. Once the
repository, branch, writer and marker match, Ready, scans and hooks
can replay those tips under the PR lock. Each cursor
update saves the replay position too. Before the first publication the
cursor holds observations only. A scan that publishes the first opening
keeps any unverified moves pending.
Ready checks the branch again before comparison and on the final
check, including a tip that supersedes the request.

For claimed branches, scans and webhooks also check the exact ref.
A PR snapshot that disagrees with the ref waits for retry. A known head
can explain a lagging index, but a newer PR revision at that same head
can indicate a return. The adaptor saves the latest disagreeing revision
across restarts. A revision at the prior head before the first verified
push can reflect an edit. One that is not older than that push can be
a return that both histories still lack, or only a late index.
A push to another head in a later second shows the histories past that time, so it settles this at once.
Otherwise a distinct commit does.

For an older cursor, the adaptor recovers the published head
from its opening event or a matching snapshot digest and stores it
with the first observation. An expired event with a different digest
still requires a verified push. The adaptor checks the digest before
comparison can fail. The original opening in the activity feed cannot
identify the head of a later expired cursor.

A published head change raises the minimum update count by at least one
and records any moves missing from the timeline. Only updates through
the observed head count toward its position. A later update in the feed
belongs to a subsequent head. If consecutive live changes outrun both
histories, Ready waits for a signed synchronization.
Its timeline ID must be the latest across all authors, and both histories must cover
the observed visits in order before Ready supplies the comparison.

**A lost webhook** (hgl-ai#7278).
A webhook of a push that is answered 502 or 503 is kept in memory and tried again for `unproved_s`.
Each is kept until it is taken itself or its time is over, since webhooks do not come in the order of their pushes.
Forgejo does not send it again by itself, and its delivery page shows the first answer.
A common cause of the 502 is a PR that is not at its branch's tip yet; the log says so.
Where no webhook comes, the Ready goes on only if the histories prove the head by themselves.
Time alone proves nothing: both histories can be behind a return to an earlier head.

A Ready whose head stays unproved for `unproved_s` is refused once, with the cause `comparison`.
The time counts from the first attempt that found it so, also across restarts and other reasons: `doc.forge.unproved.*` has it, one for each task.
Time in which no attempt comes as far as the proof does not count, so a forge that is away as a whole refuses no Ready.
Another Ready of the same head that was sent before the refusal was told has waited as long, and is refused at once too.
One that is sent after it begins anew.
The worker and the operator are both told, with the reason and what helps: mostly a distinct commit and a new Ready.
Where the feed lacks a push or shows none of the branch, another commit does not help, and the line says so.
A PR that the forge still shows at another head than its branch counts as unproved too, and the line names both heads.
The same holds where only the reads of the histories fail.
A row that is not readable and timeline rows out of order are such failures: each later read has them too.

**A push with no timeline row** (hgl-ai#7278).
Forgejo can record a push in the activity feed and never write its row in the timeline.
The feed names each update with both of its heads, so it alone gives the order.
The Ready goes on without the row if the last activity and the last row are both of the live head, and the branch was at that head only once.
The other rows must fit the updates in order.
The push without a row has no event of its own: the event of the next push covers it, and the update count includes it.
Where that push is the live head itself, the next one settles it.
The first push after a reopen must also fit an update after that reopen in the feed.

The adaptor saves the first live move before checking the histories
or normalizing a signed hook. If the read fails, a retry can still
verify the same head. A subsequent change must account for that first
move and its preceding head, even after restart. Forgejo exposes the
live SHA without a push ID. A delayed hook and both histories can agree
on an earlier visit to that SHA. During a gap, a return to the preceding
head or any repeated head stays deferred even if the feeds catch up.
To resume, push a distinct commit. Both histories must cover the pending
moves in order and show exactly one update to that head since the saved
timeline position. When `needs_sync` is set, the adaptor also needs
that commit's signed `pull_request` synchronization webhook.
Send or retry Ready to supply the comparison. The verified sync survives restart
and later pushes can revisit earlier SHAs normally.
The snapshot uses the same ordered batch and recovery as an explicit read.
Only this verified snapshot supplies the association.

## Read of the pull request

`pull-request-read` is the only event that says a pull request is no draft
(#3378). The adaptor publishes it for each open PR at the head that it published
last, with the issue once the binding is verified:
- after every opening, push and edit, also if no field changed: a reader drops
  its read at each of these. So a new or returning head has its own.
- after any other delivery about the PR, a Ready, the scan at the start and
  every `every_s`, if a field changed. Forgejo sends no webhook for a commit
  status, so a change of the hosted checks shows only after that time.
- once for each explicit `read`, also if several wait at the same time.

One worker makes the reads, so the read comes shortly after the event that led to
it. The reviews, threads, comments and commit statuses are read first. Then,
under the PR's lock, the PR is read again: if its state, draft flag, head, base
branch or commit, or revision moved, nothing is published and the read is made
again. Nothing is guessed. While a part is missing, or the live head has no event
yet, there is no read. The health check `read` names the PR and the reason, and
the read is made again after `retry_s`. It is published like the other events, so
a stop at any point publishes it once.

`unresolved` counts every conversation, also one that does not block. `bot` is by
the configured login, as in v2. The read begins no attempt at the risk evidence
or at the owner's review.

```toml
[forge.read]
retry_s = 30   # the wait after a read that found no answer
every_s = 300  # an open PR is read again after this
```

Both work like those of `[forge.risk]` below. The health check `read` shows them.

## Tier label

The lander needs a `tier-N` label on the pull request. The coordinator computes
the tier and names it as `tier` in its applied `candidate` decision
(`evt.coordinator.decision`, #3382). The adaptor saves the newest decision of each
PR in `doc.forge.tier.*`, and one worker adds `tier-N` to the PR on the forge if
no tier label as high is there. It removes none: the highest governs. A decision
that comes again writes nothing.

At the start it reads the decisions that EVT got since the last one that it saved or
the last start, whichever is later (`doc.forge.tiers` has the place): the consumer does
not give one that it passed before it had this filter (#3469). The first start reads
all of EVT, one call for each event. If EVT no longer holds some of those events, the
log and the health check `tier` name the places until the next start, as for a landing
below: set by hand a tier label that the lander waits for.

Nothing is written where the repository has no `[[forge.ready]]` row or the task's verified
binding is with another PR, so nothing in a repository that v3 only follows, or
where the PR is closed or its live head is no longer the decision's.

`tier-1`, `tier-2` and `tier-3` must be defined in the repository, and the token
must be able to set labels. Forgejo skips an undefined name without an error, so
the answer is checked. While a label could not be written, the health check `tier`
names the PR and the reason, and it is tried again. Other events do not wait.

```toml
[forge.tier]
retry_s = 30   # the wait after a label that could not be written
```

It works like `[forge.risk]` below. The health check `tier` shows it.

## After a landing

On `evt.lander.landed` the adaptor writes one comment on the pull request, with the
landed commit and the head, and closes it. It closes the task's issue only if the
pull request says that it closes it: the last thing that the forge recorded on the
issue about this pull request is a closing reference. The pull request that the
adaptor makes says `Closes #N` by default.
The adaptor also closes the open issues validated by an accepted Ready for the
landed head. It comments on each with the pull request and merge, and records
each result so retries can resume. The issue timeline confirms a close when its
reply was lost. Already closed issues are left alone.

An edit of the title or the text needs no new Ready: `pull-request-edited` then
states `base_changed` as false, and the comparison stands. After a change of the base
the task waits for a new Ready.

- The pull request ends as closed, not as merged: the adaptor's user may not merge.
  One that the forge already shows as merged gets no comment, unless it landed by an
  override.
- For a landing by an override (`mark: override`) the comment says so, with who asked, each
  prerequisite that did not hold and the reason (#4329). These texts stand in a code block,
  masked and cut as those of a [review receipt](#review-receipt). The reason is last, so a
  cut takes none of the rest.
- The landing is saved in `doc.forge.landed.*` first, and one worker does the rest.
  A repeat finds the comment by its marker and the author, and closes only what is
  open. Once all is done nothing is closed again, so what a person opens later stays
  open.
- A comment whose answer was lost can still arrive for `settle_s` of `[forge.write]` after
  it was sent, and the marker does not stop a second one. So each send is saved first, in
  `doc.forge.comment.*`, also for the [decisions](#the-owners-decisions-and-answers) and the
  [receipts](#review-receipt). Until a read that began after that time lacks the comment, it
  is not sent again, also after a restart or by an `unskip`. If the time of the send was not
  saved, it counts from the next try. An answer that proves that nothing was written holds
  back no try. A comment that the forge took or showed once is never sent again, also if
  somebody then removes it or its marker. Where the hub does not save that, the adaptor
  keeps it in mind and the next try saves it first. Only a stop before that loses it: then
  a comment whose marker is gone can be sent a second time, after the usual wait (#8339).
- The forge's record of a close names the writer alone. So each operation that closes an
  issue, a landing or a `close_issue`, first claims it in `doc.forge.closes.*`, with its
  place in the issue's timeline. After a stop that shows whose close it was: a landing
  does not close again what it closed and a person opened since. They take turns at an
  issue. A close with no answer can still arrive for `settle_s` of `[forge.write]` after
  its request ended, unless the answer proves that nothing was written. Until then no
  operation closes the issue, nor sends its own close again, and it goes by a look at the
  issue that began later. If the end was not saved, the time counts from the next turn.
- At the start, before the scan of the open items, it reads the landings that EVT got
  since the last one that it saved or the last start, whichever is later
  (`doc.forge.landings` has the place), and closes them. Else the
  scan would report a landed task's issue as opened, and the coordinator would take
  it as a new task. What cannot be closed yet is left out of the scan, and is read
  once it is settled. The first start reads all of EVT, one call for each event.
- An issue that the landing leaves open is not stated as opened by a later start or
  repeated read, whatever else changes on it: the coordinator would queue the landed task
  again. It is stated once the issue's timeline has a reopening since the landing, also
  one from while the adaptor was away. Until the landing is settled such a read states no
  opening at all, and the issue is read again after that. The times are the lander's and
  the forge's, so their clocks must agree. A document from before #3716 has no time of the
  landing: the time of its last write counts. The override `read` states the issue in any
  case.
- An issue that is gone from the forge ends the landing as a closed one does, and is not
  read again. A pull request that is named as the task's issue is not closed.
- The log names an issue that the landing did not close, and the health check `landed`
  shows it until the forge shows it closed. That alone is no warning: the pull request
  may have asked for it. After a restart the check can also show one that was closed
  and opened again since.
- If EVT no longer holds some of the events that the start has to read, a landing among
  them may never be closed. The log names the places, and the health check `landed` does
  until the next start: close by hand what landed then and is still open. The place moves
  only with a landing or a start. So after a run without a landing for longer than EVT
  keeps events, the start names some although the adaptor missed nothing.
- If the document of a landing is deleted before it is settled, nothing more is closed
  for it, and its pull request and issue are read again. If the issue is still open, the
  read can report it as opened, and the coordinator would queue the landed task again. So
  close the issue by hand before you delete the document.
- Nothing is written where the repository has no `[[forge.ready]]` row.

While something could not be done, the health check `landed` names the pull request,
the reason and the landing's ID, and it is tried again. Other events do not wait.
`hgl-ai forge override skip` for that ID ends it, once a try has failed and the hub has
settled the delivery: what is open stays open, and the issue is read again. `unskip`
closes it then and there, with the task's issue also where only the binding names it.

```toml
[forge.landed]
retry_s = 30   # the wait after a comment or closure that could not be made
shown = 5      # so many open issues the health check `landed` names
```

It works like `[forge.risk]` below. The health check `landed` shows it.

## The owner's decisions and answers

Each `evt.owner.decided` and `evt.owner.answer` becomes one comment on the issue that it
states (#3968): a decision's `issue`, an answer's `about`. One that states none goes to
`deputy.decisions_issue` of `doc.rules.rules`. The adaptor chooses none itself.

- The comment has the thread's title and link, for an answer the question and the option,
  and the owner's own words. The line of a decision stands apart, with who wrote it. If
  that is not `owner`, it is marked as not yet confirmed by the owner.
- A correction and a strike are a new comment with the decision's id. It goes also to the
  issue in `was_issue`, and to the one that has the decision's last comment
  (`doc.forge.decided.*`), if that is another: the event does not say that a decision had
  no issue before.
- An answer makes a decision too, and its comment has that id. The event does not state
  it, so it is read from `decisions` in the thread's record when the event comes. If it is
  not there, the comment has no id, and a later correction does not find the comment.
- Every text of somebody is in a code block that nothing in it can end. So a `@name`
  notifies nobody, and `closes #n` closes and refers to nothing. Known secrets and home
  paths are masked first (the kit's `redact`), then a long text is cut at
  `quoted` characters, with a link to the whole.
- The event is saved in `doc.forge.recorded.*` first, and one worker does the rest. A
  repeat finds the comment by the author and its marker, which is the last line: the same
  account also posts the texts of others, and they can quote one. The issues are fixed right
  before the first comment, so a change of the rules in between makes no second one.
  Until the issue of the rules can be written, nothing of the event is.
- For each issue the comments are in the hub's order. An event that has several issues is
  written on each that can be, and stays owed for the others. It holds only the later ones
  of those issues and of its decision. So the correction of a decision whose own issue can
  never be written waits until that decision is skipped. While the hub does not say where
  the last comment of its decision is, an event holds every later one, until it is skipped.
  An `unskip` and a try of the same event or decision wait for each other.
- At the start it reads the events that EVT got since the last one that it saved or the
  last start (`doc.forge.decisions`, `doc.forge.answers`), as for a landing. The first
  start reads all of EVT, so it also writes the answers of the last days that a seat has
  posted by hand.
- Nothing is written where the repository has no `[[forge.ready]]` row.

What is not written yet is owed: without an issue and the rule, without a row, or while
the forge or the hub is away. The health check `decided` names the first with the event's
ID and the reason, and it is tried again. `hgl-ai forge override skip` for that ID ends it, once a
try has failed and the hub has settled the delivery. `unskip` writes it then and there,
after a try of the same decision that runs just then.
If a later event of the same decision is written already, the comment says that that one
holds, and where it is. The answer to a comment can be lost, so `doc.forge.decided.*` names
each one before it is sent, with its issue, and a skip does not take it out. Only a send that
surely wrote nothing does: the connection was never made, or the forge answered with a status
that proves it (most of 4xx, but not 408 or 418, and of 5xx only 501 and 505). Before an older
event is written, the forge is asked for those, and before the issues of a correction are fixed,
for the earlier ones on other issues: where one is found, the correction goes too. While the
forge does not answer, or for `settle_s` of `[forge.write]` after one was sent that it does not
show, the event is not written and `unskip` is refused: ask again later. So it is while a
later event is on another of its issues and still to be written on its own: that one is written
or skipped first.

```toml
[forge.decided]
retry_s = 30        # the wait after a comment that could not be written
quoted = 4000       # the most characters of one text; at most most_quoted
most_quoted = 20000 # upper ceiling on quoted
short = 400         # the most characters of a title, an option line or a sanitized name
console_url = "https://console.example"  # no default; the link is <console_url>/#thread/<thread>
```

It works like `[forge.risk]` below. Without `console_url` a comment names the thread and
has no link, and the health check warns.

## Writes on request

`req.forge.write` (v1 to v3) makes one write that records no event: a new issue, a
comment, a label added, taken off or renamed, in v2 a dependency set or removed, and in v3
an issue closed with its reason. The answer is `done` with `forge-write-result.v1` (for v3
with v2 of it) once the write was read back, or `refused`. There is no `accepted` before it.

**Who.** The sender is the one that the hub proved, checked before the key is looked up.

- A bridge, release and the operator may ask for all but the dependencies, which are the
  operator's alone, and the close.
- The operator closes an issue, and a bridge where the role that it stamped is `triage`.
- Owner has three: a new issue without `ready` and `priority`, a comment, and `priority`
  set or taken off.
- Integration has one: a new issue with no labels.
- What lowers a risk names the owner's `thread`: to add `risk:low`, or to take off
  `risk:sensitive`, `risk-high` or a `tier-N`. A new issue and a renaming have no field for
  a thread, so there it is refused. The adaptor checks that a thread is named, and not by
  blanks alone. It does not read it.

**Where.** The repository needs a `[[forge.ready]]` row, whose `writer_id` must be the
account of the token. Without a row, or in a repository that v3 only follows, only a new
issue is written.

**The key** is bound by its first request to the sender, the op and the whole body, in
`doc.forge.write.*`. It stays bound: that document is never removed. The same again is the
same write, under any request id. Anything else under the key is refused.

**Once.** A new issue and a comment end with the line `<!-- hgl-ai-key:KEY -->`. For a
key that looks like a secret, or that begins with `sha256:`, it is
`<!-- hgl-ai-key-sha256:DIGEST -->`, so no two keys have one line (#4633). The old
line `<!-- hgl-ai-key:sha256:... -->` still counts. Where it can be of two keys, a
masked one and `sha256:` with that one's digest, the write is refused and not made again:
look at what the answer names, and take a new key if it is another write. Only a comment
that the forge named in its answer to the other key is passed over. Both are
found again by that last line and the account, a new issue among those updated since its
`first_attempt`. A change of a label or a dependency is found by the state of the issue
and, if somebody changed it back since, by the account's own row in the timeline. So a
repeat does not undo what came later. Only the rows from `skew_s` before the write on are
read, in one answer (`page=0&since=`), so an old and long timeline holds no write back.
Where that answer is too large, as long after a lost write, the time is read in parts
(`before=`). A dependency's answer always has the state of now.

If the forge gave no answer, or one that can follow a write (a 5xx), the adaptor looks
again every `retry_s`. Only after `settle_s` without a trace does it make the write
again. A write that the forge said it made is never made again. A request ends with its
`until`. It is then refused with the reason, and the same key asked again goes on from
there. A key lookup retries only within the request window. The adaptor checks
the deadline again after saving the attempt, immediately before each HTTP write.

**A close** is two writes under one key: the reason as a comment, and once that was read back
the close. An issue that was closed before the first attempt is `done` with `closed: false`
and gets no comment. So is one that somebody closes before the comment is there. The
number of a pull request is refused. If somebody opens the issue
again it is not closed again: a new close takes a new key. If the forge refuses the close
after the comment, as with HTTP 412 for an issue that waits on an open one, the answer says
so, and the same key goes on from there.

**Order.** The writes on one issue go one after another, in the order of the requests.
While one waits for the forge, those behind it wait too, and no others: each new issue
stands alone, and so do the renamings in one repository. The health check `write` names
one that waits.

**Text.** Titles, bodies and reasons are masked by the shared rule (the kit's `redact`) before they
are sent. A key that looks like a secret stands in the marker as its digest.

A comment that the account may not make (HTTP 401, 403, 404 or 423) is `done` with
`declined`, as in v2. A new issue that the forge made without its labels is refused, with
its number, also where the answer was lost: it leaves them out without an error if the token
may not set them.

A dependency is refused if the other issue is known to wait on this one already. Where the
forge has no list of the other issue's waits, as with dependencies turned off in its
repository, the write is sent and the forge judges it. To take a label off is
refused if the repository has another label whose name is that label's ID: the forge would
take that one.

```toml
[forge.write]
retry_s = 5     # the wait before the forge is looked at again
settle_s = 120  # so long a write with no answer can still arrive; more than [forge.http] timeout_s
limit_s = 300   # the time of a request that names no `until`
skew_s = 600    # clock-skew lookback subtracted from `?since=` when reading back a write
```

It works like `[forge.risk]` below. The health check `write` shows it.

```
hgl-ai issues new --repo R --title T --body-file F [--label L] [--key K] [--json]
hgl-ai issues comment REPO#N --body-file F [--key K] [--json]
hgl-ai issues label REPO#N add|remove NAME [--thread ID] [--key K] [--json]
hgl-ai issues close REPO#N --reason-file F [--key K] [--json]
```

They ask in v3, and in a seat's turn in the version that the bridge gives. `-` is standard
input. Each run makes a new key and prints it on standard error before the write is sent, so
that it is known also where the run is stopped: the same command with `--key` asks for the
same write. The command waits `limit_s` of its own host.

## Review receipt

The text of each review's receipt (`evt.roles.receipt`) stands in one comment on its pull
request (#3767): the verdict, the head and main, the reviewer with its model, the evidence,
the limitations, the rules of the findings and the disputes. Credentials and home paths are
masked (the kit's `redact`). What the reviewer wrote is in a code block,
so it mentions nobody and refers to no issue, and the risk evidence below does not look for
closing issues there. After 60000 characters it is cut, and the comment says so.

A designer's passed or blocked contract read also gets one comment with its text. The
first line names the head that was read and its event place as `EVT N`. The same masking,
display limit and retry apply. The first start reads designer results still held in EVT.
Each kind of designer result has its own recovery cursor.

- The comment is saved in `doc.forge.receipt.*` first, by the event's ID, and one worker
  writes it. A repeat finds it by its marker and the author. Once it is settled it is not
  written again, also if a person deletes it.
- It is written on a closed pull request too, and after the head has moved: it names the head
  of the review.
- The first start with this leaves out the receipts from before it, also those that the
  consumer still gives: a new one gives all that EVT holds, and an old one what came while the
  program was changed. Each later start reads on from the last receipt that was saved or the
  last start, whichever is later. `doc.forge.receipts` has both places.
- Nothing is written where the repository has no `[[forge.ready]]` row. The receipt of a
  batch, which only v2 made, and an architect's sign-off get no comment.
- As any comment does, it makes the lander ask for the risk evidence again.

While a comment could not be written, the health check `receipt` names the pull request and
the reason, and it is tried again. Other events do not wait.

```toml
[forge.receipt]
retry_s = 30   # the wait after a comment that could not be written
```

It works like `[forge.risk]` below. The health check `receipt` shows it.

## Risk evidence

The adaptor keeps `doc.forge.risk.<repo>.<pr>` for each open PR
(`contracts/forge/doc.forge.risk.v2`). It writes `refreshing`, reads the
forge, and commits `read` at that revision. These begin an attempt: an
event of the PR, its comments or its reviews; a changed inline comment;
an event of an issue that the document names; a new binding; a request;
an explicit `read`; and the start. Before the first request is served, the
start marks every open PR and every retained document `refreshing`. The
binding of a PR that is not open and has no document begins nothing.

Before such an event is published, each document it concerns gets a new
`refreshing`. If the hub does not take that write, the event is not
published and the delivery fails. No result is committed until the event
and its cursor are saved, also on recovery. A binding is held in the same
way from before it is saved. If that save fails or its answer is lost, the
next attempt asks the hub whether the binding is there, and the next Ready
holds the document again.

`through` is the tail of EVT, asked of the hub before the first read of
the forge in each attempt.

The PR is read again at the end. If its head, latest push, base branch or
commit, revision, labels or state moved, nothing is committed and the
attempt begins again. So it does if the last look at the PR's timeline has a label
record that the first had not. The visit is `unknown` if the published cursor and
the forge's own records do not agree on it. A fork PR's visit is unknown
too. Only the forge's `closed` closes a PR. One that is not found, or that
names another base repository, is not readable.

A subject is one issue by its full repository name in lower case. The
issue of the verified binding is the task. Closing issues are those whose
timeline records this PR as closing them. A candidate that the forge
answers with 404 is a mention. A `PENDING` draft review names none. A
comment with no `body` field makes the set unknown. `owner` is true only for the login and the verified account
ID of the configured repository's owner, on every subject.

The label history is `unknown`, never empty, if a page or a record of it
is missing, if the labels changed during the read, or if it does not
account for a label seen before. `seen` keeps each such label across
partial reads, discarded attempts and restarts:

- Every read that shows a label counts, also of the issue or PR itself.
  An event that shows a label is published only after the documents that
  name the issue have its row.
- Label records count too from the timelines that are read for the closing set,
  and from the PR's own at the start and the end of the attempt. Where a closing
  issue then cannot be read, they are kept under the name that the PR gives it.
- An issue out of the set that still shows a label is a new sighting, with an
  order from its timeline.
- A label that an event shows during an attempt on an issue that the attempt
  finds only later counts too. This one is in memory alone until an attempt finds
  the issue: no document names it before, so a stop until then loses the sighting.
- A signed webhook of any kind counts with the labels it came with. They are
  written before the forge is read again for it, also if that read shows
  none, fails, or nothing is published. If the label went in the meantime,
  it must be added and removed again, as below.
- If a label disappears between the two reads of names and the intervening
  whole history shows a removal newer than any record previously read there,
  its ID gives `from`. Records of doubtful and partial reads count as read. A
  `null` row in that history rules this out. IDs that a reference showed count
  as read too, also if its timeline has no record in common with this one. The
  changed read stays unknown. The next stable read can account for the sighting
  with that removal. An attempt that is discarded since the PR changed does this
  only for a row that it found in `seen`, and only if nothing else wrote the
  document since.
- Otherwise a sighting gets one more than the greatest ID read on that
  timeline. An older removal clears nothing. If the history still cannot
  account for a label, the receiver names the PR, subject and label in
  the landing refusal when that label's row fits. The owner can add the label
  and remove it again on the forge.
- `timelines` has the greatest ID ever read of a timeline that neither
  `read` nor `kept` states. A later `from` is more than that, so a removal
  that one read loses and a later one shows again clears nothing newer. If
  such an entry does not fit, `whole` is false.
- `names` are the references that led to the subject. If one leads
  elsewhere later, the row follows it, also after the reference was out of
  the set.
- Labels are compared ignoring ASCII case only.

Forgejo leaves a `null` row in a timeline where a comment that named the
issue was deleted (#3455). It does so too for a record that it fails to load,
also one of a label or a closing reference. A `null` row is passed over only if
a second read has it in the same place, and `last` is then the greatest ID of
the other rows, or a greater one read before. If the second read differs or
fails, the history is unknown and gives no `last`. In a timeline that is read
for the closing set, that set is unknown. One lost label record clears nothing
wrongly.
Either the labels and the history disagree, and the transitions are unknown,
or the label itself or its latest record still shows the truth. The risk that
remains: a label can count as cleared by the owner when it is not, only where
an addition and the later removal by somebody else are both lost, each in
both reads.

An incomplete result keeps the last complete one in `kept`. It is not
repeated by itself: the next event, request or start reads again. If the
PR or the hub cannot be read, the document stays `refreshing` and the
attempt is made again after `retry_s`. A result that leaves less than
16 KiB below the kit's document limit is not committed. The document stays
`refreshing` with the previous result, and those who asked are refused. A
row of `seen` that does not fit is left out. `whole` is then false, and
`seen.from` is the greatest `from` left out. A subject with an earlier removal by
the owner is `unknown` in that same result.

`req.forge.refresh-risk` asks for a fresh attempt. It publishes no event.
The service goes on while the forge is read, and one attempt can answer
several requests. One whose `until` has passed is dropped and gives the PR no
priority any more. Each answer is kept in `doc.forge.refreshed.<id>` until
the request's `until`, and then removed. One that has no `until` is removed
at the next start. The risk document is deleted once
the PR is closed and the task's issue is closed or no task is bound.

```toml
[forge.risk]
references = 64  # the most issues a PR's texts may name
retry_s = 30     # the wait after a read that failed
hub_retry_s = 1  # the wait before a hub call within a refresh or an answer is made again
kept_retry_s = 30  # the wait after a kept answer that could not be removed
asks = 64        # the most requests that one refresh answers; at most 64
result_bytes = 1097728  # the most bytes of a document with a result; at most this
```

A document that is larger than a new `result_bytes` can still be marked
`refreshing`. All are read from the host file again at each attempt, and
`kept_retry_s` at each failed removal. A bad value
changes nothing: the last good ones stay in force. The health check `risk`
shows them, with what is wrong and the first PR without evidence.

## Owner's review

The adaptor keeps `doc.forge.owner-review.<repo>.<pr>` for each open PR
(`contracts/forge/doc.forge.owner-review.v1`), and `req.forge.refresh-owner-review`
asks for a fresh read. It works as the risk document does: the same attempt, fences,
start, kept answers and deletion, and the figures of `[forge.risk]`. It has its own
queue and worker, so neither waits for the other. The health check `owner-review`
names the first PR whose read failed.

These begin an attempt: an event of the PR other than `pull-request-read`; a review
event, but not `review-threads`; a webhook of a changed inline comment, or of a review
that was dismissed, edited or deleted, which publishes nothing; a new binding; a
request; an explicit `read`; and the start. An event of an issue begins none, but for
the task of a closed PR, whose document goes when the task is over.

The decision is the owner's review with the greatest ID across the whole PR, also if it
is dismissed or of another commit. Only a reader compares its commit with the head. The
PR is read before and after the list. If its head, latest push or base moved, nothing is
committed and the attempt begins again.

The decision is `unknown`, never `none`, if the list could not be read, a row is
malformed, an ID repeats, or the owner's login and account ID do not agree. As for the
risk, such a result is not read again by itself.

`withdrawn` says what became of the decision before. It stays while the decision does,
with the attempt that found it. An `unknown` result has no room for the decision before
it. That is then in memory alone, so a stop at that point loses it.

## Receiver

`hgl-ai-forge receive` is the forge's side of a landing (#2962). Git runs it as
a hook of each protected repository. It has no API token. It reads the hub, and
writes nothing there but its own reports.
The lander's push stays an ordinary `git push --atomic` of `main` and
`refs/lander/mark`, so branch protection and writer rights are unchanged.

Legacy single landings and mark-only fences use `landing-attempt.v1`. The mark states
the receiver's identity and, for a landing, the PR, base, head and visit. A landing
by the rules adds Forge facts, hub places and the settings digest. An override has
none. Rules without evidence, an override with it and a version that the receiver
does not know are refused. A field that it does not know is ignored.

For a train, `landing-attempt.v2` names at least two distinct PRs in order.
Only a rules push from the stated base straight to the gated tip can pass.
For each merge the receiver verifies the subject `Batch: merge #PR at HEAD`,
the previous tip and PR head as its two parents in that order, and the clean
tree from `git --attr-source=<previous> merge-tree --write-tree`. The final
tree must equal the gated tree. The lander judges each member's receipts.
The receiver requires the receipt subject, checks every bound including earlier
reads of the same subject, and refuses receiver reports and unknown streams.
Keep v2 writes off until the receiver and every recovery reader have rolled.

### Flow landing attempts

A rules push needs `landing-attempt.v5` whenever a flow row with a
`land` step can apply to the destination repository. Fences and overrides
keep their existing checks. A v5 train can have just one member.

Under the landing locks the receiver reads the stated rules revision and
checks each selected row, omission and waiver. The lander selects the row
and judges review sufficiency. The receiver checks the evidence for each
remaining need. Only `tested` requires a gate. Waiving that gate requires a
live waiver for every member, including any whose row omits it. The exact
tasks, heads, visits, Forge facts and clean merge chain always have to match.

For blocking reviews the receiver indexes event positions, IDs and content
digests in `forge-history-v2.sqlite` in its private state directory. It
checks stream identity and coverage before committing each interval and
rereads retained originals for each affected PR under lock. A cold index
can require several attempts on a large stream. After retention removes
the start of the stream, the receiver requires a retained opening or push
matching the bound risk visit before the snapshot. It also checks the adaptor's
create-only `doc.forge.seen` receipts for original delivery positions.
A copy cannot replace an expired original, even on a cold index. Missing
or inconsistent receipts refuse the landing.

The final hub read checks the current rules revision. A failed read, a
changed revision or an expired waiver refuses the push. The adaptor copies
the landed event's row and exceptions into the PR comment, including any
recorded setter, reason and deadline.

### Scoped attempts

Version 6 adds a repository and task to a rules single. Version 7 adds
them to repository and unit trains. Version 9 is for a repository train of
exactly one PR, which version 7 refuses. Each PR has its own task. Versions
5 to 9 can pass a [later event of other work](#later-events). Other versions keep the strict
subject check even with extra fields. The protected landing settings
must be available locally. The destination, gate mode, settings digest,
review dependencies and each member's source and merge must still agree.

Under the database and source locks, read each PR's exact risk revision.
Match its head, full repository and named task. Only an explicitly unbound
task permits the PR number as fallback. A repository gate needs a single
repository row covering every branch and merge. For every required platform
check the exact test run and build, including reused producers and the build
tested by the original run. Missing or conflicting revisions refuse the push.
Only gate statements count toward platform coverage. A producer may be
Ready work from another head if its request, tree, steps and tested
artifact agree. Test results must account for every planned step and
its skip reason. Every train build and every build behind a path omission
must compare against published main. Recipe edits forbid path omissions.
Read release paths and required steps from the merged `tests.toml`.
On ordinary changes with release paths, a trigger mismatch requires
that build to have compared against published main. On a release cut
every applicable release step must appear in the plan and pass, including
in reused work. A single may test an independent merge commit with the
same tree. Its gate still names the PR head and base.

A version 9 attempt has the checks of a version 7 repository train. Its gate
must name the staged merge: work on the head of the PR fails, also with the
same tree, and so does a kept compile or a second release run for a platform.
`[receiver].repository_train_repositories` must list the repository. At the last read of the hub the rules revision must be
the bound one, and a `lander.train_repositories` or `lander.group_proof` entry for
the repository must be `true` or `full`. Without an entry the list and the full
gate stand. Two entries that differ only in case refuse.

Check for later document changes and confirm stream identity before
reporting a blocking place. Take one
EVT tail and read each sequence after the earliest event bound through
that tail. Apply each subject's own bound. Only an event of other work
can pass a later match. Recheck stream identity and coverage even for an empty
interval. A later arrival follows this decision. Refusal leaves both
refs unchanged. For a readable scoped nonce look for `hgl-refused-v2 `
and the first blocking event. A gap or unreadable place has no hub row.

#### Later events

A later event of a bound subject refuses the push unless the receiver can
prove that it is of other work (#7131). So traffic on other issues does not
hold a landing.

- A bridge turn passes if it is a valid v2 or v3 turn whose names agree and
  miss every member's task and PR.
- An event of the forge, a role, the coordinator, the builder or the tester
  passes if its own unit sent it, in a version that the receiver has. It names
  one repository throughout and at least one issue or PR there. None of them is
  a member's PR or task, an issue that the Forge facts cover or one that a
  member's bound risk record names, in any repository and under both names of
  a moved issue. That includes an issue that only the record's memory of seen
  labels names. The receiver and the adaptor share this list.
- No field of the event that states a commit or a piece of work has a head, a
  merge or the tree of the train, or a build or run that the attempt binds. The
  text of a comment, a title or a label is no such field.
- A build or a test run without an issue or a PR passes only if its body states
  another repository than the train's, its own ID, a head or a build, and the
  purpose `release`, `artifact` or `nightly`. The rule on commits and work above
  applies to it too.
- If a risk record does not know what a PR closes, only turns can pass. A seen
  label that did not fit in it holds no other event: it only matters for the
  labels of the issues and PRs that the record covers, and they still refuse.
- Documents get no exception: rules and freezes, risk, owner questions, builds
  and test runs. Nor do the locked PR, its labels, reviews and visit.

Any other event without an issue or a PR still refuses, such as that of a
release build of the train's own repository. Attempts of versions 1, 2 and 4
refuse every later event.

Deploy lander and log readers for both refusal prefixes (#6917) before
this receiver emits v2. Deploy this receiver (#6845), the install access
window reader (#6909) and all recovery readers before enabling scoped
writes (#6850). Before a lander writes version 9 (#7777), deploy this receiver
and the access window reader for it (#7811), and fill
`repository_train_repositories`. Disable writes first on rollback
and keep readers while reachable marks or saved attempts use them.
Leave waiver writes off. The receiver lacks access to waiver documents
and refuses that mode until it can verify the decision and residual proof.

### Unit trains

`landing-attempt.v4` names one or more PRs and the build and verdict places
for each unit and platform. The reader checks distinct targets, ordered and
distinct places and coverage by both event subjects on the same stream.
The hook requires the local landing settings at the stated digest. It
replays each merge as for v2 and derives the target of both the branch
and the merge, counting both names of a move. The targets must agree.
The union of the owner's platform rows must match the mark exactly,
even when a later member undoes a change. Check manifests on both sides.
A kit change also requires every unit in both trees and the same inventory
in the settings. Kit and contracts each require Linux x86_64 and macOS arm64.
For each pair the hook reads the original build and verdict at their EVT
sequences and the exact build and run revisions in the mark. Match the
service, last PR, base, tip, tree, request and release trigger. A restatement
also needs its direct producer and proof of the artifact tested. Refuse
a missing, replaced or conflicting record.

For a unit train request full path coverage, including for `repository`.
Compare every build step, test plan and test result with the platform's
recipes. Require packing to pass. A selected `pack` command also needs
its scheduled step index on the producer. Synthetic packing must have no
index, even when no recipe command applies. Read build steps from published
main and test steps from the final tip. Bind one build revision per unit
across platforms. Check the test recipe revision against its exact bytes.
For kit and contracts both files come from the reviewed plan on main.
A new unit in the judged repository must match the reviewed manifest,
platforms and plan files there, including the files its commands name.
No path skip counts. Check the release trigger of each branch
and merge even if a later member reverses it. Split before dispatch when
members need different triggers or a root recipe changes in a stack.
Target and package omissions still need a separate proof.

`[receiver].unit_train_repositories` lists the repositories that require
v4 or v7 unit evidence on a legacy rules landing and the same unit gate
for a v5 proof of `tested`. Match names without regard to
ASCII case. Elsewhere refuse unit mode. Keep fences and individual overrides available. Leave the list
empty until all readers and the writer are deployed. Drain before changing
it together with the lander's `train_repositories`. Set `landing_settings`
and `[receiver.hub]` for the proof. With a nonempty list, set
`[receiver].judge_repository` to the exact repository name for which
Builder runs its judge, even if that repository is outside the list.
Only its builds require the four generated checks and reserve `checks-` names.

A v8 compile train uses the same unit mode list. Mirror the lander's
protected defaults in `[receiver].train_repositories` and
`[receiver.group_proof]`. An absent entry defaults to no train and
`full` respectively. The bound live rules override each default.
The receiver selects the steps of each compilation again with the kit's
`compile_command`, from the recipe on published main, and checks a pinned
script at the train's tip. Recipes, rules and evidence have the repository's
name as the protected settings spell it. The mark may use another case. The
receiver indexes the compilations in `forge-history-v2.sqlite` too, so a large
stream can take several attempts once. A mark cites the first publication of a
compilation. The same event published again changes nothing, another one under
its event or job ID refuses. Without continuous, deletion-free EVT coverage from
sequence 1, the receiver cannot prove first publication and refuses the mark. A job planned with another command list is refused
with `compile command list differs`. So install the receiver, the builder and
the lander with the same list before v8 is written.

In Git's `prepared` phase `main` and the mark are locked. The hook then takes
the write lock of Forgejo's SQLite database through `sqlite3`, resolves each PR's
real source repository and branch from it, and prepares one verify-only Git
transaction per source repository. With every lock held it checks each member's
head, visit and facts, then the receiver identity, settings and shared hub bounds. A
second process keeps them until Git has committed or aborted. So a source push,
deletion, rename or rebinding, a dismissed review or a changed label either
comes first and refuses both refs, or follows both.

- **Visit:** a digest of the newest move in the source branch's reflog, which Git
  writes with the ref. A return to the same commit is another visit, and so is a
  branch that was deleted and made again. `git gc` keeps the entry and so the
  visit, until the entry expires: then the attempt is refused.
- **Facts:** a digest of the state and labels of the PR and the named issues, the
  PR's title and text, each review with its author, verdict, text, commit and
  dismissal, and each code thread comment with its author, text, place, commits
  and resolution. An author counts with name and kind of account. For the risk
  evidence it also has the text of each ordinary comment of the PR, the closing
  references that the forge recorded from any of its texts, and the history of
  the labels with who added and removed each. An issue that the PR closes counts
  like a named one, in whichever repository of the forge it is. The question need
  not name it. Of each of these the length of the timeline and its last record
  count too. So anything new on one of them, of whatever kind, refuses an attempt
  from before it, and the lander asks again. The order in which the question names
  the issues does not count, nor does a repeat.
- **Hub places:** stream, its creation time, subject and sequence for each
  document, set of documents and event subject that the lander read. The receiver
  reads the hub last, under the locks. A later match refuses the push except
  for the scoped turn check above. Recreation or lost coverage also refuses
  the push (events are kept 14 days). A
  write that the hub stores after this read follows the landing. A hub that is
  absent or late refuses.
- **Settings:** SHA-256 of the landing settings file, compared only where
  `landing_settings` names it on this host.
- **Identity:** from a seed in the state directory, the machine, the file system
  and the repository's inode. A copy has another one, and refuses every mark that
  names the original.
- **Record:** the state directory keeps where `main` and the mark last went. If
  they are elsewhere, a backup was put back in place or someone moved them
  outside the forge. Every question and every push to them is then refused until
  the operator has checked the repository and run `renew N`. That gives it
  another identity, so older attempts stay refused. While a push has not
  recorded how it ended, a ref that has not moved is refused too: the push may
  have landed and a backup come back.
- **Two pushes at once:** Git may run the hooks of a push even for a ref that it
  refused to that push, because another push moved or locked it. So `prepared`
  takes a move only if the ref is at the push's old value and Git's lock file has
  its new one. Otherwise, and while another push that passed its check still runs,
  the push is refused with "Try again" and the record stays as it was (#4292).
- **A push with no recorded end:** Git's `committed` or `aborted` hook records the
  end. If the push was killed first, the process that keeps a landing's locks
  looks at both refs. It records a landing if both are where the push would put
  them. If not, or if it was killed too, or the host stopped, nothing can tell a
  push that never landed from a landing that a backup undid. A fence or the
  owner's own merge has no such process. The record then stays open, and every
  question, fence and landing says so. The way out, for the operator, as the
  forge's user on its host:
  1. `hgl-ai-forge receive --config FILE --state STATE --push 1 state N` shows
     where each ref is, was and would have gone, and says which case it is and
     what to do. It changes nothing. It cannot know if a backup was put back.
  2. Do what it says.
  3. `hgl-ai-forge receive --config FILE --state STATE --push 1 renew N --reason TEXT`.
     It takes the refs as they are now, and every older attempt is void.
     `STATE/receiver.log` keeps the reason and the record as it was.
  4. The lander then asks for the new identity. If its last attempt is over,
     nothing more is needed. If that attempt is not over (saved as `dispatched`, or as
     `landed` with the landing not yet stated), it holds up every other until the operator
     [sets it aside](../lander/README.md#an-attempt-that-holds-up-the-others).
     First see that the forge's address leads to this repository and not to a copy.
     Line 1 of each waiting ask has the command with its values:

     ```
     hgl-ai land override drop REPO#PR HEAD --at REVISION --ask-id LAND_ID \
       --attempt NONCE --was OLD_ID --receiver NEW_ID --reason TEXT
     ```

     The answer is a refusal that says whether `main` holds the landing. Then run it
     again with `--outcome landed` or `--outcome missed` added.
- **A record that cannot be read** refuses everything too. `renew N` keeps it as
  `STATE/N.refs.unread` and starts a new one. If a landing may still be under way,
  it refuses and names the process. It cannot see a fence or an owner's merge that
  was accepted and has not ended: see that no push runs before you renew.
  The file stays in place until the new identity is stored. If `renew` is
  interrupted, run it again.
- **Renewal:** `renew N` and the check of an attempt take turns. An attempt that
  the hook has not accepted yet is then refused, because it names the old
  identity. One that it has accepted can still commit, and Git cannot be told
  otherwise. So `renew` waits until that push has ended, and says which process
  it waits for. If that process hangs, end it. After `renew` no older attempt moves
  a ref, except one that an unreadable record hid (above). Run it where the
  forge's own process numbers are visible, not from outside its container.
- **Mark:** only the lander can move it, always forward from the last one. Nobody
  else can push any ref at or below `refs/lander`: one could keep Git from making the
  first mark. A ref left there from before the set-up goes with
  `git -c core.hooksPath=/dev/null update-ref -d REF` in the repository.
- **Packing:** `git gc` and `git pack-refs` pass, because they move no ref. If the
  mark or `main` moves, or a ref is deleted, at the same moment, the hook can refuse
  the pack. The next `gc` does it.
- **Question** (`receiver-question.v1`): the lander pushes any object to
  `refs/lander/probe/<new id>` with the options `hgl-pr=N` and `hgl-issues=N,N`.
  The push is always refused. Its `hgl-receiver` line (`receiver-answer.v1`) gives
  the identity, head, visit and facts. Git's history counts in seconds, so the
  answer waits until the second of the branch's newest move is over. If the branch
  still moves after `check_limit`, or its newest move is later than the clock, there
  is no answer and the reason says so.
- A refusal of a scoped attempt with a readable nonce uses `hgl-refused-v2`
  (`receiver-refusal.v2`). Other refusals of a mark use `hgl-refused`
  (`receiver-refusal.v1`). Both report the reason and any blocking place. Without readable settings, or if someone
  other than the lander pushes, the attempt is not read and the line has no nonce.

Set-up for repository ID `N`, as the forge's user. `STATE` is a private (0700)
directory outside the repositories.

```toml
[receiver]
lander = 2                          # the lander's user ID
repositories = "/srv/forge/repos"
database = "/srv/forge/forge.db"
main = "main"                       # the rest are the defaults
schema = [305]                      # table versions this program can read
database_wait = "2s"
source_wait = "2s"
hub_wait = "2s"
gate_parallelism = 8                # positive, unit/platform pairs read together
check_limit = "10s"                 # for the whole `prepared` hook, from its start,
                                    # and for a question about a branch that moves
answer_wait = "2s"                  # once per source repository, once for
                                    # the database and once for the holder
landing_settings = "/etc/example/landing.toml" # no default
unit_train_repositories = []       # require v4 here for rules landings
repository_train_repositories = [] # accept v9 here, a repository train of one
max_gate_file_bytes = 1048576       # each manifest, recipe or release list
max_gate_diff_bytes = 1048576       # each branch or merge diff (raw, both modes)
max_gate_tree_bytes = 4194304       # each inventory or file listing

[receiver.hub]                      # the receiver's own identity
url = "nats://hub.example"
credential = "/srv/forge/receiver.key"
```

```sh
hgl-ai-forge receive --config FILE --state STATE --push 1 init N
```

Two hooks in the repository, both executable. The tests run them as they are here.

`hooks/reference-transaction`:

```sh
#!/bin/sh
exec hgl-ai-forge receive --config FILE --state STATE --push $PPID "$1"
```

`hooks/pre-receive.d/receiver`:

```sh
#!/bin/sh
exec hgl-ai-forge receive --config FILE --state STATE --push $PPID pre-receive
```

**Reports.** On a push that succeeds, Git and Forgejo drop what these hooks print.
So the receiver appends each report to `STATE/receiver.log`, with the time, and
`show` prints that file on its error stream. Nothing shortens it. It has a line
for:
- a landing whose locks were lost or gave no answer, with the PR and head;
- a killed landing whose end is not known, and an end that could not be recorded;
- settings that were refused, once until another line comes;
- a guarded ref that was moved outside the forge.

The first two are also sent as the event `evt.receiver.report`, which the notifier
passes on to a person. Each waits in `STATE/<time>-<id>.report` until the hub has
taken it. If the hub does not answer in `hub_wait`, the log says so. The lander's next
push of the mark, or its next question, sends it again when that push ends, with the
same ID and the time of the first report. Other pushes do not. All that wait share one
`hub_wait`, and the first failure ends the round.

The file is read once for each hook that Git runs. A bad one keeps the last good
settings, and `show` prints those in force. With neither, only pushes to `refs/lander`
and to the branch in `STATE/receiver.main` are refused. `init` and each new good
file write that name. If it is gone too, every push to a branch is refused.
The reason for a refusal reaches the lander from `pre-receive`. If a change comes
after that check, it is certain only in the forge's log.

Limits:
- The identity holds over a restart only if the file system's number (`f_fsid`) does.
  On ext4 it comes from the UUID. On XFS it is the device number, which can change
  at a restart: every older attempt then "names another receiver", and the lander
  has to ask again.
- `contracts/receiver/hub.toml` defines the `receiver` identity and its rights. Each
  hub must also have its key deployed (`units/install/README.md`). Live landing stays
  closed until then.
- Event subjects name no repository. An event of any other task on a bound
  subject refuses the attempt, and the lander tries again.
- If a process that holds the locks is killed (SIGKILL) between the check and
  Git's commit, the push can commit without them. A report then names the PR and
  head, as it does if a lock gives no answer in `answer_wait`. If it was
  the source's `git`, its `<branch>.lock` file stays until someone removes it.
  SIGTERM, as from a restart of the forge, does not end these processes: they go
  on until the push has ended.
- While the locks are held, every write to the forge waits. After the check they
  have no time limit: Git moves `main` and the mark one after the other, and
  ending the push then could move only one.
- If the state directory is restored with the repository, as with a whole host,
  the record shows nothing. Run `renew N` after every such restore.
- A question or a fence is also refused while another push to `main` or the mark
  has passed its check and not ended. The lander asks again.
- If the clock goes back between a question and its landing, a branch that is
  deleted and made again in the same second as before, by the same pusher and at
  the same commit, looks unmoved.
- It reads Forgejo's own tables. After an upgrade that changes their version it
  refuses landings until `schema` allows the new one.
- A repository without the hook stores a question's ref and gives no answer. The
  lander must then refuse it.

## Search in the issues

`req.forge.find` finds issues and pull requests by their titles, texts and comments
(hgl-ai#3982; `src/adaptor/find.rs`). The adaptor reads them from the forge into a copy of its
own and answers from that. The words are compared as unit **owner** compares them
(`src/text.rs`): each must be there, in any order, also inside a longer word; quotes make a
phrase; case, accents and line breaks do not count. The newest change stands first.

```
hgl-ai issues find WORDS... [--repo R] [--open|--closed] [--label L] [--without L] [--from D] [--to D] [--limit N] [--after NEXT] [--count] [--json]
hgl-ai issues list --repo R [--open|--closed] [--label L] [--without L] [--from D] [--to D] [--limit N] [--after NEXT] [--count] [--sort number|updated] [--reverse] [--json]
hgl-ai issues show REPO#N [--after NEXT] [--tail N] [--comments-only] [--json]
```

Version 2 of the request (hgl-ai#4550) has two more forms, and gives the labels:

- **A list** (`list`) by repository, state and labels, without words. It has no pull request
  and is in the order of the repositories asked for and then of the numbers, so an issue that
  changes between two answers is not passed over. The command lists the open issues unless
  `--closed` is given.
- **One issue whole** (`show`; `src/adaptor/find/whole.rs`), or one pull request: its text and
  its comments, oldest first. What one answer does not hold comes in parts by `next`. If a
  text that was already given, or begun, has changed since, `after` is refused and the reader
  starts again. `--tail N` keeps only the newest `N` comments (following `next` across pages
  when needed, and cannot be combined with `--after`), and `--comments-only` omits the issue
  body (combinable with `--tail N` and `--after NEXT`). Both apply to `--json` output as well.

On `find` and `list`, `--count` prints the count of returned issues (`N`, or `N+` when another
page follows; with `--json`, `{"count": N, "more": bool, "after": ...}` along with `as_of`,
and `filling` or `withheld` when present). On `list`, `--sort number|updated` sorts the
returned page deterministically before rendering (lowest number first, or newest `updated_at`
first with number and repository tie-breakers) and `--reverse` reverses the order. `--count`
cannot be combined with `--sort` or `--reverse`.

The command sets each line of others' text in and prints nothing of it that steers a terminal.
It connects with `[hub]` of the host file, and in a seat's turn by the turn's relay.
The bridge must let the role send `req.forge.find` for that, and gives the version. Where that
is 1, which does not filter by labels, `find` with `--label` or `--without` is an error as soon
as the answer has a row. An answer with none stands: with the filter there is none either.
Outside a turn an unknown key of `[forge]` in the host file, or a wrong `[forge.find]` or
`[forge.write]`, is an error too.

- **The copy** is one file for each item, private to the adaptor's user. The folded text is
  also held in memory; a hit's sentence is read from the file. Delete the directory, and it is
  filled again: at the next event, search hit or full read, or at a start.
- **Filling:** a full read lists every item and reads those that differ from the copy, so one
  that was cut short goes on where it was. It runs at each start and every `every_s`.
- **Between full reads** each signed webhook that names an item has it read again, before the
  full read goes on, also one that gives no event.
  So has each item that the adaptor wrote on, once the forge shows the write, and the one that
  `hgl-ai forge override read` names: neither waits for a webhook.
  What nothing told, also an edited or deleted comment, is found by the next full read.
- **It gives way:** one request at a time, `pace_ms` apart, and only while no other request of
  the adaptor is under way.
- **`as_of`** is now, or the time when the first item that is still to be read was heard of. After a
  start it is the last full read, until the first one of this start has ended. It cannot know of
  a webhook that the forge never sent.
- **A copy from before version 2** has no labels, so the first start with it fills the copy
  anew.
- **While the copy is filled the first time** the answer has `filling: true`, and `as_of` is
  1970, since the copy is complete to no time yet.
- **Private repositories:** no rule says yet which role may read which repository. So the text
  of one that is private, internal or not known to be public goes to `operator` only. So does
  that of one whose owner, an organisation or an account, is not `public`: the forge calls such
  a repository neither private nor internal, and hides it all the same. A bridge's
  search leaves it out and names it in `withheld`, or is refused where it asks for it or where
  nothing else is left. The forge is asked for this at a start, before any full read, and every
  `visibility_s`. A failed answer counts as not known, and a good one holds for
  `visibility_looks` of these at most; after that the health check warns. A webhook that says
  so counts at once.
- **Bounds:** a hit has at most `hit_chars` characters, and one encoded answer holds at most
  `answer_bytes` bytes (leaving at least 16 KiB of a hub message); a page that cannot fit its
  minimum content is refused.
- **Not searched:** the text of reviews and their inline comments.

`filling` and `withheld` are in `forge-find-result.v2`. Version 1 gets them too, and its
readers ignore them.

```toml
[forge.find]
# dir = "/an/absolute/path"  # else hgl-ai/forge/issues in $XDG_STATE_HOME, or in .local/state at home
pace_ms = 1000         # between two requests of the copy
every_s = 21600        # from one full read to the next
visibility_s = 60      # from one question whether a repository is public to the next
visibility_looks = 3   # how many of visibility_s a public check holds
retry_s = 60           # the wait after a failure
skew_s = 3600          # clock-skew lookback when listing edited comments
comment_tries = 3      # total attempts for a comment list that changes while read
rows = 20              # the issues of one answer, at most
hits = 5               # the places shown of one issue
hit_chars = 1000       # the longest hit in characters
side_chars = 200       # of the sentence, on each side of a hit
answer_bytes = 262144  # the most encoded bytes of one answer page
slow_ms = 500          # the health check warns of a slower search
answer_wait_s = 30     # how long the command waits, on its own host
```

It is read again each time, but `dir` only at a start. The health check `issues` shows how far
the copy is and what could not be read.

## Read for a release

`req.forge.read` gives the statuses of a commit (`commit_statuses`) or the open issues with
a label (`open_issues`), asked of the forge each time and not of a copy (hgl-ai#4345;
`src/adaptor/live.rs`). `release` and `operator` may ask. It writes nothing.

- **Whole or refused.** Every page is read. The answer is refused with the reason if the
  forge does not answer by the request's `until`, gives a part or an unreadable row, or if
  the answer does not fit in one message. It is not kept: a new request reads again.
- **One read's fields.** `label` with `commit_statuses`, or `commit` with `open_issues`, is
  refused before the forge is asked.
- **Statuses:** the newest of each context. A state that the contract does not name is
  `error`. One without a known setter has the whole answer refused, since a reader checks it.
- **Issues:** no pull requests, the lowest number first. Every open issue is
  read and the label's name compared exactly here: the forge's own filter misses an issue
  where two labels have one name. A list that changes while it is read is read once more.
- **Empty** is given only once the forge showed that it has the commit, or the label as one
  of the repository's own.

Other requests are answered while it waits for the forge.

## A roll

An adaptor that starts while another one has the webhook address is a standby
(`src/adaptor/standby.rs`, #7291). It is up and answers health. It takes no webhook, event
or other request and writes nothing on the forge. The kit gives a request that the hub gives
it back, to come again after `[kit] return_after_s`.

1. It first reads the kinds of event for which no place is saved, such as those that are new
   in its version. That is all of EVT and can take many minutes, in which the first adaptor
   works on. Until it is done the health check `standby-read` fails and says `reads EVT for KIND,
   at N of M`, so under `Type=notify` the service manager is not told that it is ready.
   `TimeoutStartSec` has to allow for that: a read that is cut begins again.
   If the first one still reads such a kind itself, the place that is saved first counts for
   both.
2. Then `standby-read` is ok, and the first one can be stopped. At SIGTERM that one finishes its
   message or request within `[kit] stop_for`, and takes webhooks meanwhile. Then it answers
   each new one with 503 at once, and has `drain_s` for those that have begun. It has the
   address until it ends. Its workers are cut where they are: what they do is in documents,
   and the next one goes on from there. Keep `stop_for` and `drain_s` together under
   `TimeoutStopSec`.
3. The standby binds the address, reads what came since, publishes `up` again with a new ID
   and takes the queue.

A webhook that comes in that drain gets 503. One between the end of the first one and the
bind finds no listener. One that comes before the read is done waits. The scan of the open
items then states what such a webhook told, but for an inline review comment and a comment on a
closed item.

SIGTERM ends a standby at once. If the address cannot be bound for another reason than that
it is in use, the adaptor ends with the error. If another program has it, the adaptor waits
as a standby: it cannot tell the two apart. If the address is free at the start there is no
standby, and health answers only once all of EVT that is due is read.

```toml
[forge.standby]
look_again_ms = 200   # the address is tried again after this (1 to 60000)
drain_s = 10          # at a stop, webhooks that have begun have so long to end (1 to 60)
```

The table is read again at each use. A value that is not valid leaves the last good ones in
force, and the standby's health check `standby-settings` shows them.

## Webhooks

The listener serves during recovery and the open issue and PR scan.
The scan uses numbered pages at the configured API base and restarts
from page one if the listing changes. `doc.forge.open.*` names each issue
and PR that was last published open. The scan also reads those absent from
the open list, so a close or merge during downtime is published once. It
does the same for a PR that only a create claim names. For an open PR whose
base is not `main_branch` it also states `pull-request-edited` with
`base_changed` true, unless that edit is already published (#3744). An item that the
forge no longer has is dropped with a warning. Webhooks read current fields even
on closed items. Open and reopen deliveries include current labels in the
same batch when the corresponding label subscription is enabled.
An open item that is read, at the start or later, also states the plain comments
that it has already, oldest first and before its labels (#4079): each creation
that is not published yet, and the last edit if that is not. An edit in the second of
the creation shows in no time of the forge, so the text is compared with the last one
published, by the digest in the creation's receipt (#4633). For a receipt from before
that, which has no digest, EVT must still hold the creation. An explicit `read`
repeats none. A reopening webhook does the same when the
corresponding comment subscription is enabled. If it cannot read them, the
item is read again. A comment that was deleted while the adaptor was down gets no
event.
If a signed deletion fails, the adaptor keeps the repository, item, comment ID
and whether the item is a PR in `doc.forge.deletion.*`. It retries until the
recorder has the receipt. If the hub cannot keep the identifiers, the adaptor
logs them and retries from memory while it runs. The hook still gets the error.

A webhook of a creation that comes after an edit is dropped, and a delete receipt
prevents resurrection. A same-repository sync records proved pushes at
the signed revision followed by the current PR if it differs. If a later
push, close or merge is already on the stream, the late push goes only in
its durable `doc.forge.seen.*` receipt, with the timeline ID and original
head. The same applies to a hook for a different head when a bound cursor
matches the live head or has an unconfirmed live move. Publishing that
push could restore an obsolete head and count a move twice. For an
unmerged PR, the close timeline ID distinguishes closures that share a
`closed_at` timestamp. The adaptor reads `refs/pull/N/head` on first
observation of a closed PR and reuses the recorded head for that closure.
Closing preserves both pending observations and the closing head.
If the PR closed before its first open read, a late sync can recover
the empty opening from the saved create response after checking the PR
number, repository, branches, writer and task marker.
Missing or conflicting ref or timeline evidence fails the read for retry.
A fork sync uses only the base repository's current PR. A merge outside
`main_branch` records an ordinary closure.

Startup indexes pending batches, Ready slots, receipts, tier changes and owner
decisions in reusable pages under `doc.forge.owed.v2.*`. Each queue gets one
migration scan, tracked by `doc.forge.indexed.v2.*`. Migration removes Ready
slots below the saved cursor and batches remaining entries by page.
Startup reads the pages directly so deleted slots and markers add no listing
traffic. Pages reserve room for the revision header and link to overflow
pages by key digest when the next entry would exceed the hub document limit.
New work gets a fresh token before commit. Each scan groups unsettled work
by index page and renews each distinct key once before advancing its position.
Startup reads the index
after catch-up so it also sees work a standby saved while starting.
Recovery checks the original and clears only the token it read.
Transient startup reads and deferred snapshots retry with exponential backoff
capped by `[forge.read].retry_s`. Health shows the failing snapshot, reason
and next retry. Ready and risk share the initial binding scan. Landings look
up a PR by full repository name and number and verify its task document.

Run one instance. It stages a batch in `doc.forge.part.*` and commits its
first record and revision links in `doc.forge.pending.*`. Each publication
advances that cursor after its receipt in `doc.forge.seen.*`. The latest
mutable field and event ID in `doc.forge.last.*` distinguish a replay
from a return to an earlier state. An explicit `read` finishes its saved
snapshot once per request ID and records completion in `doc.forge.read.*`
before answering the kit, including after a transient publish failure.

Truncated bodies keep the longest UTF-8 prefix within the decoded and
encoded limits and `cut` records the original byte length. For bodies of
262144 bytes or less that overflow only after escaping, the event has
`wire_cut` in place of `body` and `cut`: the longest `prefix` that fits, and
the body's length as `original_bytes`. Oversized required data gets HTTP 413.
Invalid old pending records are kept in `doc.forge.rejected.*` for inspection.

## Blocking review threads

Subscribe to `pull_request_review`, `pull_request_comment`,
`pull_request` and `pull_request_sync`. The adaptor reads all submitted
reviews and each nonempty review's inline comments. It leaves out `PENDING`
drafts, which some tokens can see. It asks for page zero, whose rows are
complete even if `X-Total-Count` includes a hidden draft. Replies share a path and
signed line across reviews. The lowest comment ID opens the conversation.
A matching login alone cannot exempt a human finding. With provider proof
of bot identity, the configured bot's first-line P0 and P1 badges block
at the opening comment's `original_commit_id`. If that field is empty or
absent, the adaptor uses the enclosing review's `commit_id`. It uses the
comment's `commit_id` (the line's blame commit) only if the review omits
that field. If the selected commit is missing or malformed, the adaptor
reports an unknown blocking count (`null`).
Disabling the bot exempts only proven bots. Other conversations block at
every head.

Forgejo delivers an inline comment's edit as a comment on the PR and
answers HTTP 204 for it at the issue comment endpoint. The adaptor then
takes the current row from the PR's reviews. A comment that no review has
gets HTTP 502 for retry.

Every `evt.forge.review` states `blocking` for its exact head. Incomplete
reads, including unconfirmed comment edits and disagreements between
the review and its listing, yield `null`. The adaptor checks all rows from the
page-zero or detail read, including other reviewers and omitted bot
reviews. Without a review ID, the signed comment count
must match a row for the same reviewer, verdict and supplied commit.
A review carries its own count.
Review and thread hooks require a live PR lookup. An unavailable or
mismatched record gets HTTP 502 for retry. Startup reads the PR and its
threads under the same lock as a webhook.

The adaptor publishes `review-threads` before exposing a new or returning
head, including each visible push before a closure. Thread changes, Ready,
startup and explicit PR reads refresh the count. A replay can update it
without repeating a verdict. Use `read` to refresh an unknown count.

Forgejo's resolver and v2 dispositions cannot close a v3 conversation.
All threads remain open pending v3 resolution records (#2752).
Discussion URLs and replies are outside the count contract. Operator
actions, outbound recording, review submission, statuses and closure
remain on #2392.

`cargo test --locked` runs the unit and contract tests. With
`--features integration` the integration binary also tests the HTTP transport
on loopback and runs the program against JetStream and a loopback API
fixture, including restart and redelivery, and a worker's issue search and new issue
as its bridge asks for them, and a triage seat's list, `show` and `close`, and
two programs on one webhook address. The receiver tests start a real Forgejo
with a protected `main` and play the lander. The release test binaries embed
the contract fixtures and hub layout for use outside a checkout.
