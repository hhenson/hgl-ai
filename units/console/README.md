# Console

One page on which the owner sees what v3 does. First slice of hgl-ai#2403 (hgl-ai#3825).
Everybody who reaches it reads it. For an owner who signed in with a passkey it sends the messages
of the chat, the answer to a question, the tap on a proposal, and a change of a way of working. For any reader it sends
a search of the threads, which changes nothing.

- Provides nothing of its own; the kit's `health` with the checks below, and `override` with `skip` and `unskip`.
- Consumes the documents in `unit.toml`. Of all but tasks and timelines the page is given
  only the fields that it shows (`SOURCES` in `src/feed.rs`).
- Commands: `hgl-ai console serve`, `health [--json]`, `passkeys [remove ID]`, `sessions [--all]`,
  `sessions revoke <ID | --user USER | --all>`, `override skip|unskip MESSAGE --reason ...`.

## The page

- **Now**, the first screen:
  - The status, from the documents alone: what moves and what landed on the last day with a
    landing, by part; what waits and for what; what is next; what a person can act on
    now, each with what to do: an open question, a sign-in that ran out
    (`doc.coordinator.accounts`), a task that stopped for a person. Where there is none, the
    first line says so, or that tasks are reported as blocked. Then which services are silent.
    That document states one cause for each account. So a sign-in that ran out is not shown
    for an account that also has a hold with no end or a limit of 0, or that no row of the
    mix offers, as one of control seats alone.
  - The active tasks, each with its title, its place on the way (write, build, test, review,
    land), the step in words, the round from the second on, since when, and the step's usual
    duration from `doc.state.usual.<repo>`, marking tasks running longer than usual as late.
    If the issue title names no single unit with a matching duration, the page uses the
    repository-wide duration for that step when available.
    While a worker's turn runs, the row has how long that turn has run and, apart from it, the
    limit set for its model's run (`turn_minutes`). Of several it has the one that has run longest.
    First those that wait for a person, then the nearest to landing. A hold or a question does
    not state the place, so none is marked.
  - Each build and test run that goes on: what it is for, its machine and step, its time
    against the usual one where that is stated. Then those that wait, with the reason.
  - The queue in its order, and what landed that day by project.
  - Each account in short: its longest window, with a mark at the use that lasts until the
    reset at an even pace, the other windows, whether the coordinator gives it work now and
    why not (`doc.coordinator.accounts`, with its end time and reason where stated), whether
    it is spent or is forecast to be, and how many workers count against its limit (or, without
    `doc.coordinator.accounts`, how many workers of open tasks are bound to it).
  - Each machine in short, from `doc.bridge.load`: CPU, memory and disk in use, with a bar for
    each volume that the bridge names (`now.volumes`), else one for the work root's. The hub's
    machine has the hub's store too (`hub_store`): used, limit, and the level as the bridge
    states it, which is `doctor`'s. The machine also shows load and the builder and tester
    queues, with slots in use, total slots, work waiting and CPUs per step from
    `doc.builder.resources` and `doc.tester.resources`. Its running builds and test runs and
    the last five finished of each come from `doc.builder.build` and `doc.tester.run`, also
    without a bridge or an AI worker. It says where no load reading or AI-worker usage report
    (`doc.usage.host`) exists.
- **Themes**, `#themes`: what is in work, in the queue, open and not started, and landed, by
  repository and theme. An issue's theme is its label `theme:<id>`, from `labels` of
  `doc.state.task`, and the page shows the id as words. Of two such labels the first by name counts.
  - At the top a line for each repository: how much is in work, and how many themes have nobody on
    them. The repositories are in the order of "Landed", then by name. One that
    `repos` of `doc.rules.rules` names is there also with nothing to show.
  - "Nobody on it" marks a theme with open issues of which none is in work or in the queue, and
    nothing of which landed in 7 days. These stand first, then those with the most in work.
  - A row opens: what is in work, what landed (by its `headline`, else its title), the queue, and what
    is not started, the oldest first, with "blocked" where labelled. At most 20 of each.
  - "No theme yet" is the last row, and never has the mark. A record without `labels` says nothing
    about its issue, so it counts there only if it is in work, in the queue or landed in the 7 days.
  - A closed issue that did not land counts nowhere. With `landed_hours` below 168 the page is
    not told of older landings: it then counts, and names, that shorter time, marks no theme with
    "Nobody on it", and says why. Below 24 it leaves out the count of the last 24 hours.
- **The chat**, on the first screen and at the end of each thread (below).
- **Questions**, from `doc.owner.thread`: a card for each, with the options, what follows
  from each, which is recommended and why. Those that hold up a task come first, then the
  oldest; the first one stands beside the status. An answered one says who took the answer
  and what came of it, and is found by its words. The login that gave it (`user`, `handle`)
  is not in the page's data, since reading needs no sign-in. A signed-in reader answers an
  open one on its card (below).
- **Proposals**, on the first screen beside the open questions, from the `proposals` of every
  `doc.owner.thread`: a card for each that waits for a tap, the oldest first, then those under way,
  then the newest that ended within a day; older ones of that day are folded. A card has the
  deputy's sentence and under it what unit owner read itself (`shows`), with the request's target.
  It says what became of it: done with a link to what was changed, refused and why, or still under
  way. What the table of powers let through at once has the same card, marked as the deputy's. The
  record does not say when an act began: "since" is there only for a tap in this tab, else the
  card has the time of the proposal. A signed-in reader decides on the card (below).
  The same card stands in its thread (hgl-ai#4580), after the messages up to its time, and stays there
  when it is older than a day. One from a time whose messages are not read yet comes with them. The
  card of a way of working shows the line as "How you work" does.
- **Threads**, `#threads`: every question and conversation, and what happened beside them (below).
- **Landed**: each day in the reader's zone, by project, with a link to the pull request and
  the task's cost or token total where recorded.
- **A task's story**, by its link, from `doc.state.timeline.<repo>.<n>`: the task's facts
  including its workers, total cost and tokens, and each worker's cost and tokens where
  recorded (`doc.state.task.<repo>.<n>`); the rounds, newest first, each step with how long it
  took, what it waited for before, how it ended and what the reviews found; and where the time
  went. The lengths are between the hub's own times.
  The facts have each worker's present turn, from `doc.state.seat`, the limit set for its
  model's run, which begins after the turn, and how many of the task's turns ended at the time
  limit (hgl-ai#7379). For that count (`/api/turns/<repo>.<n>`) the console reads each
  `evt.bridge.turn` that the timeline names, once, at its place, and counts a turn once by its ID.
  A turn in which no model ran does not count. The page names how many events cannot be read. It
  asks again when the timeline names other events of turns, or 5 seconds after a failure, and shows
  the timeline meanwhile.
  The raw events are one click further. The page reads the timeline again when the task
  changes and waits for its last event to match the task before showing the story.
  A saved link still shows a timeline ending in `DONE` after the task leaves the feed.
  Of the task's thread the page is given the title and, for this, the reviews of the pull
  request; no comment and no issue text.
- **Health**, `#health`. Each build and test run that has not ended: for how long, how long
  it usually takes, the step that runs and what was left out as not needed. Of the steps
  that it runs, how many are done (`total_steps`, of a test run less those left out). One that waits has its place in the line
  of its host and the reason. Below them, a line for each repository: how many first tests
  failed (below). Then each service on each host: whether it runs, by its own
  sign of life (`doc.<unit>.alive`), else as it was last stated. One whose sign is older
  than `silent_after` times its `every_s` (3 where it does not say) is silent.
  The units are those with an identity in the contracts that the console was built with. That a service runs does not say that its work
  goes on. Then
  each machine: all figures of its last sample, and CPU, memory and disk use over the time
  that its document holds: of each named volume what is in use and how busy it was, else how
  busy the work root's was. A gap in a line is a time without a row. A machine whose last
  sample is older than `silent_after` times its `every_s` (3 where it does not say) is silent:
  the page says since when, and
  shows none of its figures of then as those of now. Of the hub's machine the last state of
  the hub's store stays, with its time and marked as old: a hub that is full refuses the
  record that would say so. A machine that states no `hub_store` has none shown.
- **Rules**, `#rules`: read-only tables of the configured `schedules`, `screen_rules`
  (active, shadow, expired and retired), repository limits (`repos`, `queue_priority`,
  `fleet.open_prs`, `fleet.nightly_repos`, `triage.repos`, `start_labels`, `freezes`), and
  fleet/stall limits (`tasks_in_hand`, `fleet` intake/cadence/drains, `triage` settings,
  `stall_limits`) from `doc.rules.rules`, alongside triage's seat status
  (`doc.state.seat.control.<triage>`) and pass count and cost per day and per pass in UTC
  (`doc.usage.seat.control.<triage>`).
- **How you work**, `#ways`: the owner's ways of working (below).
- **The deputy**, `#deputy`: what it may do and what it costs (below).
- **Accounts**, `#accounts`: for each account (including one in `doc.coordinator.accounts`
  with no usage reading yet), whether the coordinator gives it work now, why not and until
  when, its workers against any limit, each window with how much is used, when it resets and
  when it is forecast to be spent, and each offered model's eligibility and rules stop limits.

**First tests that failed** (hgl-ai#6539) shows whether authors who test their own work hand in
better changes. `src/first.rs` finds the first tests, and the page counts them by the time at which
they ended: the last 24 hours, and the 7 days before.

- Counted is the first Ready test of each life of a task on each platform: failed, of those that ended.
- The run's record (`doc.tester.run`) has no life. The task and its life are in the request in the
  record of the build that it tested (`doc.builder.build`). A run without that record can be of any
  life of its task that has no older run. So on its platform no such life counts.
- Left out before the first is looked for: landing checks, artifact tests, a role's own runs, repeats
  (`again`, `fresh`), results of another run's work, and what ended as not run or stopped. So
  after a run that was not run and its repeat, the next Ready has the first test.
- The oldest of the rest is the first, and while it goes on nothing counts. It still is one when
  `fresh` replaced it since.
- The order is that of the seconds in which the runs were made. No record orders two of the same
  second, so where the oldest two of a life are such, that life does not count on that platform.
- One whose record states no end is in no span. The line of its repository says how many there are.
- A record that is not as its contract has it is not taken.

**Main tested in full** (hgl-ai#7985): up to which commit, and how many landings ago, is in
[docs/tested-main.md](docs/tested-main.md).

The page also derives the queue's order with its own copy of the `hgl-ai status` rule, judges a
service or machine silent from the age of its last sign of life, and distinguishes a reported
block from an open question. A row is put in a group by its own fields. A title is shown as a
sentence: without its priority, its unit and the
issues that it names. The unit stands behind it. A landed one whose title has a priority
(`[P2]`, `P2 —`) is a fault, and "Fixed" stands before it. `for: room` is in the queue and is
never shown as a question to a person. A dispatch pause (`state.paused`) keeps
its place there too. The status counts these waits separately. A timeline row
marked `paused` starts a dispatch pause even if it follows an ordinary hold.
The task page uses the current `queue` entry to distinguish “In the queue”
from “Not ready” when the state is `QUEUED` or absent. Eligibility can change
without a state change. History shows `QUEUED` as “Idle” and counts only
the recorded waits toward Waiting.
`for: owner` is one for a person, with a worker or
without, and `state.detail` stands beside it. With `state.origin` `report` it is
"Reported as blocked", with the report's text where state has it: nobody can tell here whether
other work or a person ends it, so it is not counted for a person. Any other origin is for a
person, whatever the text. Without an origin, the detail `blocked` alone marks a report.
With an open question about the task it waits for the answer. Open issues that are not labelled
ready are counted on the first screen, and listed only on "Themes". A state, a reason or an event that this version does not know is
shown as it is stated. A document that is not as its contract has it is named on the page and
not shown. Known secrets and home paths are masked.

Missing in the documents, asked for on hgl-ai#3825:

- `doc.state.task`: that a clash with newer code blocks a task. Wanted of unit state: after
  an `evt.lander.refused` of kind `CONFLICT`, `state.detail` with the event's `line`, which
  names the clash (hgl-ai#4447). Now it has only the `failure`, `blocked`.
  The page names the clash only where the coordinator's reason, in `state.detail`, does.
- `doc.state.task`: that a task is blocked by other work (the label `blocked`), as a `for` of
  its own, with the issues that it waits for; and the text of a reported block (hgl-ai#4414).
  Until then the page names no such issue and says "Blocked by other work" of no task. A
  timeline has no detail: in a story a reported block that is over is a wait for a person.
- `doc.state.task`: the issue's `unit:*` labels for matching usual step durations (hgl-ai#5383).
- What a landing changed, in a sentence. Until then its issue's title (hgl-ai#3881).
  A fault without a priority in its title is not marked as fixed: no document of a landed
  task has the issue's labels, and no contract has a pull request's title.

## The threads

`#threads` is the list of `req.owner.find` (hgl-ai#3952; `design/v3/9-chat.md`, "Search"), and
`#thread/<id>/<message>` one thread, at a message. Unit owner searches; the page shows its rows.

- **The list** goes by day in the reader's zone, the newest first. The lines of the day stand
  between the threads. The landings of a day are one row, which opens. The result comes in parts, and
  the next one is read when the reader is at the end. The list stays as it was read: the page says when
  a thread has changed since.
- **The box** is read with Enter or "Find". The first time in it (of two that begin together the longer) becomes a filter of dates in the
  reader's zone: today, yesterday, a weekday, "3 days ago", "last 7 days", this or last week (from
  Monday), month or year, "22 Dec", "22 Dec 2025", "2026-12-22", "Dec 2025" and "in December". Without a
  year it is the last one that has begun. All else are words, and so is a time in quotes.
- **Filters** by project, by what was changed, and decisions only. They combine, and each in force
  can be removed. A tap on a line of the day takes all of them off and shows the list around its time.
- **Only the last search counts:** a later answer to an older one is dropped. One that fails says why,
  and the list before it stays. Where unit owner has started again, the list begins anew.
- **A thread stands** where the search found it. The result does not state that time, only when the
  thread last changed. So the page looks the time up in the thread's document, by unit owner's rule.
  Where the document no longer has the message, the row stands with its neighbour in the list, and
  never outside the days that were asked for.
- **A thread** opens at the hit. Older messages are read as the reader goes back. One that
  could not be read can be tried again.
- `POST api/find` takes the body of the request and gives the result, without a sign-in, as all that is
  read. Who a login is (`user`, `handle`) is left out and secrets are masked.
- **A hit is given only as its whole message, masked, has it,** since a part of a secret has no shape
  to know it by. The message is taken from the thread's document, and an older one is asked of unit
  owner, within `answer_seconds` for all. One request serves the hits of a thread that are near each
  other, and a search sends at most 20. Where the sentence does not stand in its message, or that did
  not come or was not asked for, the page says that the text is not shown. Unit owner searches the text as it is: a search for a part
  of a secret still finds its thread.
- **The right to search** comes from the contracts. The key held by the console's own login
  can send `req.owner.find.v1`. The hub login's console key has no request permissions, so the
  page says that the console may not search. Links to threads still open with the messages
  in their documents.

## The chat

hgl-ai#3963; `design/v3/9-chat.md`, "The deputy" and "When something fails". The other side is called
"System": the deputy, whatever its name in the rules. It answers, and changes nothing by itself.

- **One box.** On the first screen it goes on with the last open conversation with System, and says
  which. Where the rules name no deputy it always starts a thread. After `quiet_hours` without a word there, or by "New" (`#new`), it starts a thread. In a thread
  the box writes to that thread, however old it is. A question takes a message too, which asks back.
- **No box** stands in a thread of the terminal's words (`day`) and in a question of unit release, since
  unit owner refuses a message there. "New chat about this" (`#new/<thread>`) starts a thread, with the
  link of the other one in its first message.
- **`POST api/chat`**, for a session that a passkey opened: `req.owner.answer.v2` to unit owner, `start`
  or `owner_message`. A new thread's title is the first line of the message. It has no `session`, which
  counts for a yes and an act alone, so that the same message is the same request after another sign-in.
- **A message is recorded once.** The page makes its id at the tap (`say-` and 32 hex digits), and that is
  the id of the request and of the message in the thread's record. A second tap finds the box empty.
- **Nothing typed is lost.** What is in a box is kept for its tab (`sessionStorage`): it is there after a
  reload and a sign-in, and gone with the tab. So two tabs do not write into each other's box. Each
  message that is sent and not recorded is in `localStorage`, for every tab, under the user's id. It
  leaves the box only once the browser has it: with no room there it is not sent, and the page says so.
  It is taken off once unit owner has said `done`, or its thread shows it. Until then the page shows it as not recorded, with the reason, and sends it again under the
  same id: when it is loaded, after a sign-in, when the hub or the console is back, and by "Send again".
  They go out one after another. One that was refused is not sent again.
  It goes back into the box of the page that sent it. Any other, also the same tab once it is loaded
  again or its duplicate, shows it with the reason, and has it in its box only by "Put it back in the box". It leaves the browser's storage once the tab has kept it. "Sign out" deletes all of
  it, and so does the page once another user is signed in.
- **Unit owner is stopped:** the hub keeps the request for `message_minutes`. The page is told after
  `answer_seconds` that no reply came, and sees the message in its thread once it is recorded.
- **The menu** stands in System's threads alone, since unit owner passes a model on to the deputy only. It
  has the rows of `deputy.models`, for this message or for the thread from now on, which holds from the
  tap on. Unit owner records a model for a thread only with its first message (hgl-ai#5034). So the
  choice for a thread is kept in this browser, and each message names its row. Another browser has the model that the thread was started with.
- **What a message waits for** is said under the last one: the turn that took it, since when; a turn that
  ended without an answer, with "Ask again", which has the whole message in the box; a
  hold; no free account, until when, with the rows that are free; other work of the deputy; or that no
  bridge took it. A reply counts as its answer only if the turn that gave it began once the message was
  there. The times are whole seconds: where two are the same, the message is shown as waiting. From `taken_by` on the message,
  `doc.state.seat` of the seat and `doc.coordinator.accounts`, read as the deputy's bridge reads it
  (`units/bridge/src/deputy.rs`). Which row a message asked for is no part of the record: it is known in
  the browser that sent it, and elsewhere the thread's row is taken.
- **An answer** has its model, its links, code as code, and "I don't know" or "Asks you back" as a mark.
- **"Ask the chat"** stands first in the search where the text is a question or nothing was found. A tap
  starts a thread with that text.
- **The right to send a message** comes from the contracts. The key held by the console's own
  login can send `req.owner.answer.v2`. The hub login's console key has no request permissions,
  so each message stays on the page as "not sent".

## Live

The service follows the documents with one watch for each source and holds them in memory.
Of builds and test runs it holds live work and the last five finished on each host, of each kind.
Of each Ready build and Ready test it keeps what the first tests need, and a page is given those
of the last eight days (`first_tests`).
`api/live/v2` is one stream (server-sent events) for each open page: all there is, then each
change. The service keeps the names of the last `feed_changes` changes, including removals.
A slow page gets the latest value of each changed name or a fresh snapshot if it fell behind.
A beat comes where nothing changes. An owner thread carries message metadata. The page reads
the masked words from `GET api/threads/<id>` when a view needs them. Tabs opened before the upgrade
reconnect to `api/live`, which still carries the masked words.

- **The hub is lost:** the service asks it at each `hub_check_seconds`. The page says since
  when, and keeps what it had.
- **A change moves the page smoothly** (`web/smooth.js`, hgl-ai#4072). A row is known by its
  `data-row` and keeps its element; only what differs is written. Changes that come within
  `draw_ms` are drawn as one, the first after a quiet time at once. What moved glides for
  `glide_ms`; with `prefers-reduced-motion` nothing does. A reader further down stays where he
  is. The list under the pointer, or with what he writes or has selected, keeps its rows and
  their places until he leaves it; the header says that something waits.
- **The console is lost:** no beat for three times `beat_seconds`, or the connection ended.
  The page replaces a silent stream even before its first message.

## Reach

Plain HTTP on loopback, behind the TLS proxy of the private network, as v2's console without
a certificate. **Who reaches the proxy reads the page, without a sign-in.** A request
must name the console in `Host`, by `url` or its loopback address, so a page of another site
cannot read it through a name of its own. All links in the page are relative, so the proxy
may give it a path. A sign-in needs the root of an origin. The `port` is below 1024, or
another login of the host could take it while the console is down and be the page.

**A sign-in also needs two things of the host that the console cannot check** (hgl-ai#4030):

- **The proxy's HTTPS port serves the console alone,** with no second path. All paths of a
  port share what the browser keeps for the page. So the console does not take over v2's port
  while that serves anything else. Other ports of the same name may serve what they like.
- **No login with agents may change the proxy:** it could point the console's own port
  elsewhere.

## Sign-in

A passkey for each device (hgl-ai#3857, question 3). It then stays signed in for
`session_days`.

- **A new device** is let in by GitHub, Sign in with Apple or Google, as in v2, each only if
  it is set up, or by a passkey that is known already: sign in with the phone's, then "Add a
  passkey for this device". That is offered for `pending_minutes` after such a sign-in, not
  for the whole session, and is to be done by then. **No header of the network lets anyone in.**
- **Only `users`** get in. One who is taken off the list is out at once. But a `users` with a
  mistake in it is not taken, and the list before stays: look at the health check `settings`.
- **A lost device:**
  1. "Passkeys" in the page's header lists the user's own, each with when it was added and
     last used. Remove the lost one, and any that was added since the loss.
     **A session knows its passkey, not its device.** If the lost device has the one that is in
     use here, since the platform syncs it or since the phone's signed that device in, remove
     that one too. It signs this device out as well.
  2. The passkey and every sign-in that began with it are over at once, without a restart. So
     they are when it is taken out of `passkeys.json` by hand. But such an edit takes no turn
     with the service, and a sign-in at the same moment can write the passkey back. So use the
     page or the command, or look into the file once more after the edit.
  3. Sign the device out at GitHub, Apple and Google, or it can enrol a new passkey by them, or
     be given a new one that is synced.
  4. Then sign in with another passkey, or by a provider and add a new one. While no provider
     is set up, the page does not remove the user's last passkey.

  Without a device that can sign in: `hgl-ai console passkeys`, then `passkeys remove ID`, as
  the console's login or root, with its host file in `HGL_AI_HOST_FILE`.
- **Sign-ins:** `hgl-ai console sessions` lists those that the hub has, each with its
  ID, user, `via`, passkey, begin, end and state, and `--all` those too whose time is over.
  The state is by the time alone. `sessions revoke ID` ends one, `sessions revoke --user USER`
  ends every sign-in of `USER`, and `sessions revoke --all` ends every sign-in: each is written
  to `dir` as a sign-out (and a revocation generation cutoff for `--user` or `--all`, covering
  in-memory sign-ins not yet on the hub while letting later sign-ins proceed even in the same
  second), so a console that runs refuses its cookie from the next request on, and its document is
  deleted. The passkey stays and can sign in again: for a lost device remove that. Run both as
  `passkeys` above; they reach the hub by `[console.hub]`. The ID is the document's hash, which
  opens nothing. Without a `dir` only the document is deleted, and the answer says so
  (`signed_out` is false). `--json` gives the same fields (`revoked`, `signed_out` and `sessions`
  for `--user` and `--all`, where `revoked` and `sessions` count the stored hub documents deleted,
  while `signed_out: true` means the cutoff in `dir` also rejects matching in-memory sessions not
  yet written to the hub).
- **While `passkeys.json` or `signed-out.json` in `dir` cannot be read,** nobody is let in and no
  session ends. The health check `sign-in` names the file.
- **v2's passkeys work as they are** under v2's host name, also on another port. Copy v2's
  `passkeys.json` into `dir`, mode 0600, before the first sign-in. Tried with a file that
  v2's own code wrote and a passkey in software; not with the owner's.
- **The cookie alone is no session** (hgl-ai#4030). A browser sends it to every port of the
  host name, so to v2's console and to whatever else is served there. A request also carries
  the **page key** in the header `X-HGL-Page-Key`. Only the answer to a passkey gives it, once.
  The page keeps it in `localStorage`, which a browser keeps for each port by itself, until the
  next sign-in puts its own there. After a sign-out it opens nothing. The page does not delete it,
  since another tab may have signed in just then. A browser that lost it signs in again; one that keeps no site
  data for the page cannot sign in, and is told so. Of several session cookies the one that
  belongs to the page key counts, since another port can set an old one again. The ticket that lets a new
  device register a passkey is in no cookie either: it is in the page after a provider, and
  after "Add a passkey for this device" in the tab's `sessionStorage`.
- **A new sign-in ends the browser's earlier one** (hgl-ai#4067): each session of the same user
  that its cookies name, and another user's if the page key came too. A session whose cookie
  the browser no longer has is not reached by that, nor by a sign-out: it lasts for its
  `session_days`, or until its passkey is removed.
- **A sign-out ends its own session, on the server,** and leaves the cookie, which opens nothing
  from then on (hgl-ai#5000). Clearing it could take a newer sign-in's, if the answer comes late.
- **A route that acts for the user** calls `signin::poster` first. It gives the user, or
  refuses: without the cookie and its page key, or another page's request. One that only reads
  for the user calls `signin::session`. The page sends with `send(path, said)` of `session.js`,
  which adds the key, and hears by `onSession(act)` when a sign-in is known or has ended.
- **What is sent is of the user that the page shows** (hgl-ai#4654). It has the page key that the
  header was read with, not the newest. After a sign-in in another tab the page reads who it is
  first, by the `id` in `api/session`, since two users can have one name: the same user goes on;
  for another one nothing is sent, and the page asks for a new decision. What the first one wrote
  goes, and a reply to them that comes later changes nothing (`web/drafts.js`).
- **What is kept:** the passkeys and the cookie key in `dir`; the sessions on the hub as
  `doc.console.session.<hash>`, without what the cookie holds and without the page key, which
  is computed from it with the cookie key. So a restart keeps them. A
  sign-out is written to `dir` first, so it holds after a restart that the hub does not hear
  of it before.
- **The login:** who can read or write `dir` as the service, or change the host file, can sign
  in as anyone. So the service belongs to a login **under which no agent runs**, which
  `hgl-ai install console` sets up (`units/install`). The console cannot check that. It
  refuses a `dir` or a file in it that group or others may open. While
  the host file, or a directory or link on the way to it, can be written by group or others, or
  belongs to a login other than root and the console's, it lets nobody in and reads no
  `[console.sign_in]` from it. A directory above may be as `/tmp` is, with the sticky bit.
  This login is one condition of several for the right to send: see "The owner's answer".
- **A host file that was open** still holds what others wrote, and the console takes it as soon
  as the file is closed. And who had it open for writing can go on writing after its mode is
  right. So:
  1. Stop the console.
  2. Let only root or the console's login write each directory on the way to the file.
  3. Copy the file. In the copy read all of `[console.sign_in]`: `users`, `dir` and each
     provider's addresses. Take out what is not yours. Give the copy its owner and mode, and
     move it into the place of the old file (`mv`). Do not write into the old one.
  4. `hgl-ai console passkeys`: remove each that is not yours. Somebody may have registered one
     while the file named him or a provider of his.
  5. Start the console.
- **A started sign-in** is kept by the browser that started it, signed or sealed by the console,
  so no number of others ends it (hgl-ai#4044). The console keeps only which ones were used. A
  restart ends those that are under way. Of several flow or login cookies the one that belongs
  to the sign-in counts, since another port can set an old one again (hgl-ai#4100).
- **Cookies of other services** (hgl-ai#3931). On v2's host name the browser sends v2's session
  here too: a cookie knows no port, and v2's has the path `/`. So the first thing done with a
  request is to take off every cookie but the console's three, by name
  (`signin::only_own_cookies`); nothing can log, keep, repeat or pass on another. A cookie with
  a path that the console does not have, such as the forge's `/forge`, does not come at all.
  The console's have names of their own, since v2's console gets them in turn.
- Without `users` there is no sign-in, and no file is made. The health check `sign-in` says
  what is missing.

## The owner's answer

`POST api/threads/<id>/answer`, for a session that a passkey opened (`signin::poster`):
`req.owner.answer.v2` to unit owner, which checks and records it. The card then shows the record.

- **What was tapped is what is sent:** the option by its label, also the recommended one;
  none of them; or the owner's own words. A note can go with the first two. An answer is
  final, so choosing and sending are two steps.
- **Under the handle, never the email,** since the record is read without a sign-in. A user
  without a handle cannot answer. Beside it, `user` is `console:<uuid>`: the random id of the
  user in `passkeys.json`. It stays when the host file gives the handle to somebody else.
- **With the passkey session,** by a name that opens nothing (`Session::name`). Unit owner takes
  a yes to a release only with one (hgl-ai#4666).
- **Once:** unit owner takes one answer to an open question. Each try is a request of its
  own, so one that got no reply within `answer_seconds` is safe to send again.
- **Recorded** is only what unit owner replied `done` to. After `accepted` it has the answer
  and can still refuse it, and the card says so.
- **A failure stays on the card** with its reason, and what was written stays in the tab, also
  over a sign-in of the same user. It is kept with the user's id: the button "Sign out" deletes
  it, and so does the page once another user is signed in, also after a reload. A browser that
  keeps no site data has it until the page is left. An answer that the hub's largest message
  (1 MiB) does not hold is not sent, and the card says that.
- **The right to send an answer** comes from the contracts. The key held by the console's own
  login can send the requests named for it there, including `req.owner.answer.v2`. The hub
  login's console key has no request permissions. A session speaks for the owner, so these
  seven security conditions apply (hgl-ai#3931):
  1. The console has a login of its own, under which no agent runs, and which alone holds its
     key and `dir`.
  2. A lost device can be taken off, and its sign-ins end, without a restart.
  3. A sign-out holds after a restart.
  4. Nobody is let in while others can write the host file.
  5. No other login can take the console's port while it is down.
  6. The session's cookie, which every port of the host name is sent, opens nothing alone
     (hgl-ai#4030).
  7. The host holds to the two points under "Reach": the console's HTTPS port serves it alone,
     and no login with agents may change the proxy.

  `hgl-ai install console` sets up 1 and 5, the console itself does 2 to 4 and 6 ("Sign-in"),
  and the operator sees to 7.

## How you work

`#ways` has every line of `ways` in `doc.rules`, each with the roles that it is for and the
thread in which the owner said it (hgl-ai#3987). A signed-in owner corrects a line, adds one or
takes one out, each with one tap.

- **`POST api/ways/<id>`** has the line as it stood on the page (`shown`) and the new one, or
  null to take it out. It goes to unit owner as `req.owner.answer.v2`, type `act`, act `way`,
  with the `req.rules.set` for `ways.<id>`. It holds from each role's next turn.
- **Nobody's change is lost:** a line that is no longer as it was shown is not sent, but shown
  again. The request has the revision that was looked at (`if_revision`), so unit owner refuses it
  if that line changed after that (or the hub no longer has that revision); a change of another
  key in the rules spoils nothing. Then the same tap can be tried again.
- **"Taken" is only unit owner's `done`.** Unit owner takes a plain `act` for `way` where
  `powers.way` lets it (`asked`), and where it refuses, the page says that the change was not
  taken. The same request permissions apply as for an answer.
- **Taking a change back** is a change like any other: an earlier version is put back as it
  was. `GET api/ways` has the versions, from `doc.rules.archive.r<N>`, each with the time from
  which it held. No contract describes the archive; units/rules/README.md does. What was read
  of it is shared. After the first read the service checks for additions every
  `hub_check_seconds` and tells open pages when history catches up.
- **A lost reply:** the next tap compares what is written with the line that stands. Where they
  are the same it was taken. Else nothing is sent, and what is written becomes a correction.
- **The caps,** 60 lines of 200 characters, are those of unit rules, and said before a tap.
- A corrected line keeps its thread, also one that is added again after somebody took it out. A
  new one has none, since unit owner makes the act's thread only when it takes it. A line with a
  masked part cannot be sent from here.

## The deputy

`#deputy` (hgl-ai#3993; `design/v3/9-chat.md`, "How it becomes the operator"). It is only read.

- **The table of powers** in words, from `powers` in `doc.rules` with the limits of a day: each act,
  whether it is done at once, on a tap or never, and how its last cards did (`doc.owner.acts`). A way
  of working always waits for a tap, so the page says that whatever the row has.
  Without `powers` each act is never done, and the counts of the cards stay.
- **"Enough to let it do this by itself"** stands on a row with unit owner's `offer`, where the act
  still waits for a tap when the deputy does it unasked (`alone`) and its limit of a day is not 0.
- **No button for it, nor to take it back.** Unit owner takes a plain `act` for a `rule` (reading
  what the page showed from `if_revision`, with `touched_at` for `powers`), but this page has no
  button yet. So the owner asks the deputy, whose card for a key of `powers` takes the new touch
  ("The owner's tap"). Where the rules have no deputy, or `powers.rule` is never done when asked,
  no card can come, and the page names the operator's command.
- **Its turns by day,** in UTC, from `days` of `doc.usage.seat.control.<name>`: for messages (`said`),
  for events (`wake`) and for all else, with what is known of the cost. The name is written as the
  kit writes a seat in a key: `aide_1` is `aide_5f1`. "At least" stands where a turn has no full
  figure or no price.
- **What wakes it:** each row of `wakes` in words, with the times as notifier caps them:
  at `most_minutes` of `doc.notifier.wakes`, 1440 where it does not say.
- **How often each row counted,** by day in UTC, from `days` of `doc.notifier.wakes`: the row, its
  stage, and the wakes, events and notes (units/notifier/README.md, "What wakes the deputy"). It is
  what was counted, so a row that the rules no longer have is there too, and one at another stage is
  another row. Rows counted together (`(rows)=others`) are shown as a sum, and a single row of that
  day, event and stage as "at least".

## The owner's tap

`POST api/threads/<id>/proposals/<proposal>/accept`, `decline` or `back`, as an answer goes, in
`req.owner.answer.v2` (`src/tap.rs`, `web/tap.js`).

- **What was seen is what is let through.** The tap says what the card had. The page compares it
  with its documents and the console with the hub's record. Where they differ, or the proposal no
  longer waits, nothing is sent, and the card says what differs.
- **For a rule** it has `shown`, the value that the key had on the card. It is read from the
  record, since the page's text is masked. Unit owner compares it with the rules.
- **`session`** is the last part of the name of the session's document, a hash: it opens nothing.
- **A change of `powers`** needs a new touch of a passkey of the same user first
  (`auth/passkey/touch/start`). Its proof goes with the tap, counts once and in that session
  alone, and gives `touched_at`. To leave such a card needs none.
- **"Take it back"** is on a rule that was set, the last change of its key, within that day. It
  sends `act` with the key's earlier value, never a `revert`. The console looks into the rules
  first: where the key no longer has what the card gave it, nothing is sent and the card says what
  it has. The request names the revision that was read (`if_revision`), so unit owner refuses a
  change of that key in between or a second tap (a change of another key spoils nothing).
- **A card with selected text** changes only as a whole, once the selection is over, so its
  buttons never say more than its text (`data-whole`).
- **Once:** the buttons are off from the tap until the record goes on or the card shows something
  else, and unit owner takes one
  tap on a proposal.

## Settings

`[console]` of the host file. It is read again at each check of the hub, so no change needs a
restart, but for `port`. A bad value keeps the last good one of its key. The health check
`settings` shows the values in force and what is wrong.

```toml
[console]
port = PORT                                                   # required; on loopback
url = "https://console.example"                               # the proxy's name for it
issue_url = "https://forge.example/owner/{repo}/issues/{n}"   # optional
pr_url = "https://forge.example/owner/{repo}/pulls/{n}"       # optional

[console.hub]
url = "nats://hub.example"
credential = "/path/to/console.nk"

[console.sign_in]                                             # optional
dir = "/path/to/private/directory"                            # made with 0700
users = [{ email = "owner@example.com", handle = "Owner", github = "login" }]

[console.sign_in.github]                                      # each provider is optional
client_id = "ID"
secret_file = "/path/to/github.secret"                        # 0600
authorize_url = "https://github.example/authorize"
token_url = "https://github.example/token"
api_url = "https://api.github.example"

[console.sign_in.apple]
client_id = "com.example.console"
team_id = "TEAM"
key_id = "KEY"
key_file = "/path/to/apple.p8"                                # 0600
issuer = "https://apple.example"
authorize_url = "https://apple.example/authorize"
token_url = "https://apple.example/token"
jwks_url = "https://apple.example/keys"
```

A user is found by `github`, else by an email that GitHub has verified, and by `apple` or
`google`, else by `email`. A provider sends the browser back to
`<url>/auth/<github, apple or google>/callback`, which must be entered there. Its addresses
are `https`, or on this host.
`[console.sign_in.google]` has
`client_id`, `secret_file` and Apple's last four. The providers' real addresses are the
defaults in v2's `crates/config/src/console.rs`; Apple's issuer is the origin of its
`token_url`, Google's that of its `authorize_url`.

The running console follows `doc.rules.rules`. Set the tuning keys defined by
`doc.rules.v2` under `console` and sign-in figures under `console.sign_in.figures`.
Set `feed_changes` and `question_reads` in the host file.
Rules take precedence over the host file. Removing a key restores the latest local
value, or the default below. An invalid revision keeps the last usable overrides
and the service's documents check reports the refusal. The service's settings check
shows effective values and defaults. Local `console health` reads only the host file.

The listen port, URLs, user grants, sign-in storage, provider configuration and
secrets come from the host file. Timing changes apply where the service next reads
a figure. Issued sessions keep their stored expiry.

| `[console.tuning]` | Default | Range | |
| --- | --- | --- | --- |
| `landed_hours` | 168 | 1 to 720 | How long a task that landed is shown |
| `hub_check_seconds` | 5 | 1 to 300 | Between two checks of the hub, and before a failed read is tried again |
| `hub_answer_seconds` | 5 | 1 to 60 | How long such a check waits for the hub's answer |
| `question_reads` | 4 | 1 to 32 | Concurrent thread reads when searching answered questions |
| `feed_changes` | 4096 | 1 to 1000000 | Document changes retained for slow pages |
| `beat_seconds` | 10 | 1 to 300 | Without a change until the page hears a beat |
| `answer_seconds` | 15 | 1 to 120 | For unit owner's reply to an answer, a message, a tap, a change or a search |
| `draw_ms` | 1000 | 0 to 60000 | How long the page gathers changes before it draws again; "Live" in its header names it |
| `glide_ms` | 300 | 0 to 2000 | How long a movement on the page takes; 0: nothing moves |
| `quiet_hours` | 4 | 1 to 168 | Without a word for so long, a message from the first screen starts a new thread |
| `message_minutes` | 60 | 1 to 600 | For how long unit owner may still take a message, as after a stop |
| `turn_minutes` | 120 | 1 to 1440 | The limit that the page names for the model's run of a turn. It ends none: unit roles has the limit (`HARD_SECS`), and no document states it |
| `weekday_days` | 6 | 0 to 6 | Within how many days from now a time on another day has its weekday, not its date; 0: always the date |

| `[console.sign_in]` | Default | Range | |
| --- | --- | --- | --- |
| `session_days` | 30 | 1 to 365 | How long a sign-in lasts; v2 has 7 |
| `pending_minutes` | 10 | 1 to 60 | How long a started sign-in stays valid, and how long after one another passkey can be added |
| `pending_most` | 1000 | 10 to 100000 | How many enrolments are kept, and how many used links of a provider; one more ends the oldest |
| `provider_seconds` | 15 | 1 to 120 | How long a provider's answer is waited for |
| `keys_hours` | 24 | 1 to 168 | How long a provider's signing keys are kept at most |
| `keys_unstated_minutes` | 60 | 1 to 1440 | The same where the provider states no time |
| `keys_again_seconds` | 60 | 1 to 3600 | Between two fetches for a signing key that is not among them |
| `clock_leeway_seconds` | 60 | 0 to 300 | By how much a provider's clock may differ |
| `apple_secret_seconds` | 300 | 60 to 3600 | How long a client secret made for Apple is valid |

| Rules-only limit under `console` | Default | What it controls |
| --- | --- | --- |
| `first_days` | 8 | Days of first-test results shown |
| `reads` | 16 | Concurrent event reads per turn-history request |
| `kept` | 20000 | Cached turn events, trimmed on the next turn-history request or cache write |

## Health of a host

`hgl-ai console health` checks what the console needs of its host. Run it as the
console's login: it judges what that login can read. It asks no hub, changes no file and shows
nothing of a secret. The service that runs answers `req.console.health` with its own state.
`--json` gives `health.v1`. It ends with 1 if a check fails, and with 0 if one only warns.

| Check | Warns | Fails |
| --- | --- | --- |
| `settings` | A value of `[console]` or below it is not taken, or `port`, which `serve` needs, is not set | The host file cannot be read |
| `host-file` | | Others can change the file or the way to it, or it cannot be looked at |
| `credential` | | `[console.hub]` is not complete, or its `credential` is no file that can be read |
| `sign-in` | `dir` does not exist yet, or there are `users` and no `dir`, or `host-file` fails | `dir` or a file in it is open to group or others, or cannot be read |

Without a host file that can be read, the last two are left out.

## Source in v2

Looked at `7e7fb5aa4897f95bbdd8ff064d8382f447ba4eeb`; the sign-in at
`d49ccf71e86ca2f504d45e37093c7f5c6cd6c22e`.

| From | To | Changed |
| --- | --- | --- |
| The headers and the embedded files of `crates/console/src/lib.rs` | `src/web.rs` | No route of an owner action |
| The rule for `listen` in `crates/config/src/console.rs` | `src/settings.rs` | `port`: loopback alone, with no certificate of its own |
| The tokens of `crates/console/web/src/index.css` | `web/app.css` | Dark by the browser's setting |
| `crates/console/src/auth.rs` | `src/signin/auth.rs`, `store.rs` | The hub's clock and the settings in force; the files are opened once there are users, and the passkeys read at each use; a session ends with its passkey; a known passkey may add another; a started sign-in is kept by its browser |
| `crates/console/src/jwt.rs` | `src/signin/jwt.rs` | Its times are settings |
| `pages.rs`, `html.rs`, and `poster` and `session_info` of `api.rs` there | `src/signin/pages.rs` | The page is read without a sign-in; a set-up error names no path; a page key in place of `csrf`, and no ticket in a cookie |
| `restore` and `persist_loop` of `service.rs` there | `src/signin/keep.rs` | Sessions alone, as documents. A stop does not wait for a write under way, since a sign-out is kept in `dir` |
| The users and providers of `crates/config/src/console.rs` | `src/signin/settings.rs` | No address and no file has a default |
| `web/public/passkey.js`, `signin.css` there | `web/` | The page key and the ticket (`key.js`); the list of passkeys is made by the script |
| `crates/console/tests/signin.rs`, `tests/common/mod.rs` | `tests/signin.rs`, `tests/support/signin.rs` | |

**Not taken of the sign-in:** the two earlier forms of an entry in `users`, without an email,
which only old files have, with their test; and the two tests of the forge links in
`/api/session`, which the page has from its settings.

**Not taken:** `hub.ts`, `store.ts` and `tables.ts`, by which v2's page reads the hub's
buckets itself with a viewer's key. v3 has no such key, and the documents already say what
those files join. What is left is two tables, so the page is plain files with no build step,
and the unit's gate needs no npm. The pages of hgl-ai#2403 that take input can bring v2's
React sources when they move.

From units: `schema.rs` from state; `build.rs`, `way.rs` and the shape of
`settings.rs` from the notifier.

Run `sh ci/v3-gate.sh --hub console` on Linux, and with `--integration` for the real program
on a live hub and the page's own tests, which need `node`. The program takes no users from a
host file below a directory that others can write, as a builder's work directory is (mode 775),
and a step can write nowhere else. So the sign-in tests run `src/program.rs` in a process of
the test program, which judges the test's own directory alone. The shipped program cannot be
told to: one test runs it below such a directory, and it refuses the file. On a host whose sign-in
is off for that reason, `hgl-ai console passkeys` names the directory in full, which the health
check masks below a home.

How the page moves, the chat, and the list of threads are tested in a real Chrome, also by hand:
`node --test tests/smooth.test.mjs tests/talk.test.mjs tests/threads.test.mjs`. With `HGL_AI_TEST_PICTURES=DIR` they
write pictures there, light, dark and on a phone, with invented text: the first of "How you
work" and "The deputy", the second of the chat and the cards in it, the third of the list and of a thread.
It takes the first Chrome on `PATH` that it may open, or `HGL_AI_TEST_BROWSER`. A host without
one leaves these tests out and says so. A step of the browser that does not end is stopped
after a minute and named. **v3's tester does not run them** (hgl-ai#4314): cap's
sandbox on Linux does not open `/opt`, where Chrome is.
