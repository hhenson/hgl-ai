# Owner

First slice of hgl-ai#2397: an agent's question becomes one thread, the owner's answer is
recorded on it once, and its seat gets the answer as a note. Conversations too.

- Provides `doc.owner.thread.v1` (its `proposals` too), `doc.owner.acts.v1`, `evt.owner.answer.v1`, `evt.owner.said.v1`,
  `evt.owner.decided.v1`, `req.owner.answer.v1` and `.v2`, `req.owner.find.v1` with its result
  `find-result.v1`, `req.owner.import.v1`, the notes `note.answer.v1` and `note.said.v1`, the kit's `health`, and `override.owner.v1` with the way `close`.
- Consumes `evt.roles.question.v1`, `evt.release.question.v1`, `evt.bridge.note.v1` (what became of its notes),
  `evt.rules.changed.v1` (one that names a thread, or takes back what a card did), `doc.rules.v2` (the control seats that a
  conversation can go to, and the deputy's menu of models), `doc.state.day.v1` (the lines of the day, for the search), `evt.roles.proposed.v1` and
  `doc.state.task.v1` (the gate), and its own first two events. For the acts of other units:
  `doc.state.pr.v1`, `doc.state.thread.v2` and `doc.deploy.host.v1` (the cards),
  `evt.lander.landed.v1`, `evt.lander.refused.v1`, `evt.deploy.rolled.v1` and
  `evt.deploy.rolled_back.v1` (what came of them).
- Sends `req.forge.write.v2`, `req.rules.set.v1`, `req.builder.again.v2`, `req.tester.again.v1`,
  `req.bridge.run.v1`, `req.lander.land.v1` and `req.deploy.roll.v1`.
- Looks up by its id the `note.wake.v1` that a message of the deputy answers. It needs the read
  of the stream `NOTE` for that, by a row of `contracts/owner/hub.toml`. On a hub without that
  right, a wake opens no conversation.
- Commands: the group `thread` (below).

## From an answer to its note

1. `req.owner.answer` is checked in full before anything is written: who asks, the thread's
   state, the option, that its note fits the hub's largest message, and that its words with the
   option's text fit the hub's largest document.
2. `doc.owner.pending.<request>` holds the request.
3. The thread's record is written by revision, so of two answers one is taken and the other
   refused. Each message has the id of its request, so the same request is recorded once.
4. `evt.owner.answer` (or `evt.owner.said`) is published under an id made from the request's,
   its place is the record's `seq`, and the pending document goes. A run that comes again first
   asks the hub for the event by that id, since the hub takes an id as known for 24 hours only. An event past the 14 days of the events is not found, and
   goes out again.
5. The unit reads its own event and sends the note under an id made from the event's. It tries
   again until the hub has it.
6. `evt.bridge.note` says what became of the note. Its seat and time go on the owner's
   message, and on the answer, as `taken_by` and `taken_at`; a drop as `dropped`. A move is
   no end: the note's next one counts. The first end that is recorded stays.

Where the hub is lost between 2 and 4, the reply is `accepted` and the unit goes on at its next
message, request, health check or start, or as it looks for what is left (below). The health check `inputs` names
what is not finished.

- A question's notes go to the seat that asked. A conversation's go to the seat that the owner
  names (the deputy, the controller, the architect or a designer), else to the deputy, else,
  where the rules have no section `deputy`, to the controller.
- `note.said` has its `thread` and `message`, and to the deputy the `model`: the one chosen for
  that message, or else the thread's: the one that the conversation was started with, or that of
  the newest message with `model_stays`. One that is not in `deputy.models` is refused, and so is
  `model_stays` with no `model`. In v1 `model_stays` means nothing. Where the thread's row has
  gone from the menu since, the note names none and the menu's default answers.
- In a thread of the deputy's no other seat is heard (`may_speak`, `src/store.rs`), but for one
  to which a question of it was passed (below). The deputy is known by
  its role, and its notes go to the name that the rules give it now. So a new name keeps the open
  threads; their record still shows the one that they were opened with.
- **The deputy's answer to a wake opens a conversation** where the thread that the wake names, a
  `c-` one, is not there (hgl-ai#5138). A closed conversation opens again with it, also another
  than the wake names, as the deputy may have found one on the subject. The title,
  the issue and the task of the owner's replies in a new one are those of the notifier's `note.wake`, which the
  unit reads by the `note` that the bridge writes on the message. The message must be the
  deputy's, from the bridge of its host, and its `title` and `issue` the wake's:
  an older bridge let the role write those two. Any other message is an ordinary one, and is
  refused where its thread is not there. So is that of a wake that the unit cannot read.
- `note.answer` has the thread in `about.ask`, which ends the asker's wait. `note.said` does
  not, since it answers nothing.
- The operator's request must say `relayed`, and a face's must not. The record, the event and
  the note say it too.

## Two instances at once

While one instance is exchanged for the next, both run (hgl-ai#7297). The hub gives each event and
request to one of them, and again to the other where the first ends in the middle. The next event
comes to either only once the one before is settled.

- **Each has one result,** whichever instance has it: one record, one event, one note, one act.
  Every step has an id made from the first message's, or is written by revision, so a step that both
  do is done once. The first reply to a request stays, also where the request is given again.
  It stays for as long as the hub keeps it, a day. The hub takes the same id again as a new request a
  day after the first, so one that waited long and was then refused as late can be asked again while
  that refusal is there. It is done, once, but its asker reads the refusal (hgl-ai#7387). So the
  first time that you ask again after a refusal as late, use a new id. Where the same id was already
  asked again, look first at what was recorded (`hgl-ai thread show`): another request under a new id
  can record the words a second time.
- **What is held in memory follows the hub** (`src/kept.rs`), not this instance's own writes: the
  texts that a search reads, and the cards that are counted. Of two counts the older one is not
  written over the newer: `doc.owner.acts` is written anew also where only the records under it are
  newer.
- **The inputs and the acts on their way** are followed by their names, in one copy each. Each of these
  documents is deleted in the end, and the hub keeps a marker of it, which a list would read again
  each time. Nothing takes these markers away yet: that is the administrator's to do (hgl-ai#7911).
- **What the hub no longer has to give** is an input that was answered `accepted`, an act on its way,
  or a count. Each instance looks for these, and goes on with them; it looks again `act_wait_seconds`
  after it is through. How long one takes to finish depends on the hub and on the units asked. Only the
  question whether a tapped rule needed its tap is not asked again; then the row is not offered.
- **For that time** a health check can name, in `inputs` or `proposals`, what the other instance is
  at. A search that goes on (`next`) and comes to the other instance is refused, as after a restart,
  and begins anew.
- `tests/support/pair.rs` holds one instance before each write of each kind of event and request
  (documents and their deletion, events, notes, requests and the reply), and before it acknowledges
  that or its own `evt.owner.answer` or `evt.owner.said`. There it ends, or the other does the same work
  and it then goes on. The outcome must be that of one instance: each message, and each value of the
  documents in order, those that a proposal gets from two tasks in any order. The question whether a
  tapped rule needed its tap is left out, and so is the count of the cards, which has its own tests.

## The question of a release

`evt.release.question` becomes a thread as a seat's question does (`src/release.rs`,
hgl-ai#4346). Its `seat` is `release`. Its `context` is made from the parts of the release,
with what is missing first, and a `context` of the question's own comes after them. Its
`context` is bounded by `record_kib` rather than `text_kib`, so a long release note or list
of what is missing stays in the record for the page; anything past `record_kib` is shortened
at its end, and `thread show` reads it whole.

- **A yes is taken from the console alone, with `session`,** the name of a session that a passkey
  opened (`req.owner.answer.v2`). From Slack, relayed, or from a page that gives no session it is
  refused and the question stays open. `not_now`, a reject and the owner's own words are taken
  from anywhere.
- **`evt.owner.answer` has the `session`** of any answer from the page that gives one. One that
  Slack or the operator sends is refused. In v1 the field means nothing.
- **No note goes out:** unit release reads the event. So a message of the owner in the thread is
  refused, and no seat speaks in it.
- **One thread is one version and one commit.** The same asked again changes nothing; another
  under the same id is refused, and so is any once the question is withdrawn or closed.
- **Refused, as the contract leaves it to the reader:** an ask with no `known_bugs` and no line
  of `missing` that begins "The known open P1 bugs could not be read", one with
  `missing` and no `override` or the reverse, and a withdraw with `options` or `release`.
- **The limit:** the hub and this unit run in the hub's login, and a yes is not signed. A program
  in that login could forge one.

## What a thread records for search

- **`projects`:** the repositories of the thread's issue, or of the release that it asks about,
  of each change and of each link of a message, where they are written `repo#n`. None goes
  again. After its start the unit gives them to each thread that lacks them.
- **`via`,** on the owner's messages, from the sender that the hub proved: console is `page`,
  slack is `slack`, the operator is `terminal`.
- **`decisions`:** an answer makes one by itself, `by: owner`: the question's title with the
  option taken. `decide` makes one, `correct` changes its line or its issue, `strike` says that
  it does not hold. Their line is `by: operator` where it is relayed. A decision with no issue
  of its own has the thread's. One that is replaced says so in its own thread, and is not
  replaced twice.
- **`links`, `unknown`, `asks_back`, `thread_only`,** on a seat's message, as the seat gave them,
  and `model` from the envelope.
- **`asked_model`,** on a message of the owner, is read and kept, and not set yet: the contract
  gets the field first (hgl-ai#5034).
- **`changes`:** each `evt.rules.changed` that names the thread, `by: command`; and what the gate did.
  The event of a rule that the gate set gives no second one: it has the gate's `request`.

`decide`, `correct` and `strike` go as an answer does, with `evt.owner.decided` in step 4 and no
note. What the event says is fixed in the pending document before the record is written. An answer has its own event and none of these.

## The gate

The deputy proposes an act (`evt.roles.proposed`), and `src/gate.rs` records it on its thread and
does it as the act's row in `powers` of the rules says. Design: page 9, "What it may do: one gate".

- **From whom:** the bridge of the deputy's host alone, for that role and seat.
- **The column** is the unit's own finding: `asked` where the proposal's `note` is one that this unit
  sent with the owner's words, else `alone`. No row: never. Past `deputy.limits` of a day, in UTC,
  an act waits for a tap. A tap is not counted, nor a rule that became a card.
- **The acts here:** `task` (a new issue or a comment), `priority`, `pass`, `decision`, `rule` and
  `way`, and those of other units (below). A write of another act than the proposal's is refused,
  since each act has its own row.
- **`pass` and `decision`** rest on a message of the owner in that thread; with any other they are
  refused in both columns. The note has that message whole, and the deputy's sentence apart.
  Nothing is passed on from the question of a release, in which no seat speaks.
- **A tap** (`accept`, `decline` of `req.owner.answer.v2`): `accept` from the page with a passkey
  session, or relayed by the operator. The row is read again: one that says never by then refuses.
- **The ends:** `done`, `declined`, `refused` with its reason, `replaced` (not by one that is
  refused), `closed` with its thread. A note that is dropped makes its `pass` refused.
- **A stop:** the act is written down as it goes out before the record says `doing`, under an id made
  from the thread's and the proposal's, with the last event's place before a decision's event. It goes
  out again as it was written down, and nothing is compared; a decision's event is looked for on the
  hub from that place before it goes out again. One that has its end goes out no more.
- **`rule` and `way`** change one key of the rules (`req.rules.set`); a hold is a rule, and `way` is for
  the keys of `ways` alone. `by`, `thread`, `tapped` and the revision are the unit's, not the model's.
  - The card has `key`, `now` and `then`, read here. At the tap that key is read again. With the same
    value the change goes out at the revision just read. With another, or where the tap's `shown` is not
    what the card has, nothing goes out: the proposal waits again with the new `now`, and that tap is
    spent.
  - An accept of the page without `shown` is refused. The operator's relayed one needs it (`--shown`)
    once the card was shown again.
  - An entry that says who made it (`by` of a hold, a schedule, a freeze, a pin) says the deputy, on
    the card and in the rules. Such a section is set one entry at a time.
  - A new hold has the next id. Where another took it, the proposal is refused with the id that is next.
  - Each try is in `doc.owner.doing` before it goes, with its revision and `tapped`. Where unit rules
    answers `stale`, the row and the key are looked at again: the next try, under an id of its own, or
    the card, also where the table wants a tap by then.
  - Where unit rules answers that the key needs a tap, an act of the table becomes a card. Which keys
    these are, it alone knows.
  - A change of `powers` needs `touched_at` of the page, at most `touch_seconds` old. The operator's
    relayed word stands for it.
  - Taking a change back is a proposal of the key's earlier value. `revert` is refused.
  - Where the key had the value already, the proposal is `done` and the thread gets no change.
- **The requests** are sent by a task of its own, side by side, so neither the owner's next words nor
  another act waits for one. A refusal that says only that the outcome is not known (`undecided`) is
  no end: the act stays `doing`, and the same write goes out again after `act_wait_seconds`, under
  the same key, so it is made once. That is a new request with an id of its own, since the hub drops
  an id that it has seen and gives its old reply again. With no reply at all the id stays. The
  health check `proposals` warns of it.
- **The key and `first_attempt`** of a write are the unit's, not the model's. A task's text begins
  with who wrote it and its thread, as a link where `[owner] console_url` is set.
- **The card of a priority** has `now`, whether the issue has it. It has no title: `doc.state.task`
  holds none.

### The acts of other units

`again`, `end_run`, `land` and `deploy` (`src/ask.rs`). Only what the act needs goes out.

- **`land`** goes through the lander's gate as any ask. It has the pull request, its head, its task,
  and the thread as the owner's word: builds that the proposal names are left out.
- **The head** is the card's. Where `doc.state.pr` has another by the time of the tap, nothing is
  asked, the tap is refused with the reason, and a new card with the new head replaces the old one.
  The same tap, when it comes again, is refused too. A pull request that is not known there is
  refused.
- **The title** on the card is that of the pull request's task: no document has its own.
- **`deploy`** shows the version now (a list, where the hosts differ) and then. `prior` goes along
  where all hosts have one version. An order to one host is refused.
- **`end_run`** ends a run or a wait. Another decision is refused.
- **The end:** `again` and `end_run` end with the reply. `land` ends with `evt.lander.landed` of that
  head, or with the `evt.lander.refused` of that ask that has no `retry`. `deploy` ends once
  `evt.deploy.rolled` came from each host that had another version, or with the first
  `evt.deploy.rolled_back`. Until then the act is `doing`, also over a restart.
- **No answer** within `act_wait_seconds`: the outcome is not known, and the card says so. `again` and
  `end_run` end with that, as refused. `land` and `deploy` stay `doing`, since their event can still
  come, and are asked again under the same id. A fault of the lander (`again` in its reply) is
  asked again under a new id. A request that the unit got too late did nothing there, and ends as
  refused.
- **Not heard of:** no event that is read here tells of an ask that the operator drops at the lander,
  of one that an ask for a newer head replaces there, or of a roll that unit deploy gives up after it
  accepted it. Such a card stays `doing`, and counts as open. The health check `proposals` lists each
  act that was accepted and has no end.
- **The owner's own end:** `decline` of a landing or a roll that is `doing` ends the wait: the card is
  `declined`. The request is not taken back, and what its event says later is not recorded on the
  card.

### A plain button

`act` of `req.owner.answer.v2` is a proposal that has had its tap, with a sentence of the unit's own.
It is taken as an `accept` is: from the page with a passkey session, or relayed. The act's row must
let it, in the column `asked`. One that cannot be done is refused before anything is written. Where
it names no thread it gets a conversation of its own, and no seat gets a note of it. An issue or a
comment that it files links that thread.

A button for a `rule` or a `way` goes out as a tapped card does, with `by` as `owner`, also in an
entry that says who made it.

- **What its page showed** is the key's value at the request's `if_revision`. Where `if_revision` is
  not a revision, the hub no longer has it, or the key has another value now, the button is refused.
  A change of another key since then spoils nothing. Without `if_revision` it is for the value of
  now; the console always names one.
- **Changed after that check:** nothing goes out, and the card waits for a tap with the value of now.
  The button is refused where it still waits for its answer.
- **A change of `powers`** needs `touched_at`, as a tap does.

## How each act does by its own cards

`doc.owner.acts` (`src/acts.rs`) has a row for each act with a card that has had its word, from the
last `acts_cards` of them. It is written at the start and after each write of a thread. It changes
nothing: the page may offer a row, and the owner taps.

- **A card** is a proposal that waited for a tap and got the owner's word. What the table did at
  once is none, also where the owner then ended the wait for its event; nor a plain button, a
  proposal refused before its tap, or one closed with its thread. Of one second, the revision of
  `doc.owner.ended` says which came last.
- **`unchanged`:** accepted, whatever came of the request then. **`replaced`:** by a better proposal
  of the deputy; the unit's own new card for a moved head does not count.
- **`undone`,** also counted as `unchanged`: taken back at most seven times 24 hours after the
  change. What the events say is written on the proposal, also while its act is on its way. The first
  event of a roll on a host counts only while the act waits for it. A deploy waits for these
  writes before it goes out and before its end, but an error of one is only logged and the act goes on:
  what is missing withholds the offer.

  | Act | Taken back by |
  | --- | --- |
  | `rule`, `way` | The first later revision in which the key has its earlier value, by whomever (`evt.rules.changed`). So a hold that is cleared early counts, and one that ends in its time does not |
  | `decision` | Its strike |
  | `priority` | A later proposal or button. A label changed on the forge is not seen |
  | `deploy` | One of its hosts has again the version that the roll replaced there (`evt.deploy.rolled`, `evt.deploy.rolled_back`), also where its health failed at once |
  | The others | Nothing: no record of this unit says it |

- **`offer`:** the last `acts_cards` were all taken and none was undone. Never for `way`, nor where
  one of those cards has something that is not known: a revision of the rules that the hub no longer
  has (a later one can still show that it was taken back), whether a rule needed its tap, or whether
  an accepted roll came to each host.
- **A change that always needs a tap** does not count for `rule`: `powers`, and each one of which
  unit rules says so, change by change. It says so only of a request without a tap. So with
  each tapped rule, unit rules is also asked for the same change without `tapped`, at a revision that
  is over (the id ends in `-untapped`). It looks at the rights first and then answers `stale`: no rule
  is changed, and it keeps only its receipt of the request. The rule itself waits for none of this. Its
  `doc.owner.doing` stays until that question is over, so after a stop the same request goes out again
  and gets the reply from before the change. One that had not gone out by then stays not known.
  A refusal names no revision, so it counts only where the rules are still at the one that was read, or
  where the hub took it before the change; at one and the same time it does not. A card shown again with another value is asked for anew. Where the
  key had the value already the answer is `unchanged`, and that needed none.
- The document does not say whether the row is at once already: that is in `powers`.

## Search

`req.owner.find` is answered from memory (`src/index.rs`, `src/find.rs`). The unit reads every
thread whole after its start, beside all else that it does, and goes on after
`days_again_seconds`, or at once for a search, where the hub gives no answer. Until then a search
waits, no longer than its asker does, an import is refused, and the health check `texts` says so. A
search writes nothing. The unit reads a thread again before the next search where its record was
written since, also by another instance. It follows the days that unit state writes. A plain scan, no
search engine.

- **Words:** each one is in the thread, in any order, also inside a longer word; a phrase in
  quotes. Case, accents and line breaks do not count. Searched are the title, the question with its
  options, the issue, the id, every message (also those that the record left out), the decisions and
  the answer. Hits show messages and decisions; words found elsewhere give a row with no hit. A row
  has no more hits than one answer holds, and fewer of its projects where they do not fit beside them.
- **Time:** a thread is found by each time at which something was said, decided or changed in it, and
  stands at the newest of them inside `from` and `to`. With `around` the rows nearest to that time
  are chosen, and go by time too.
- **`decided`:** one row for each decision that is not struck, so a thread can come more than once.
  The words are in its line, or in the title, the question or the answer of its thread.
- **Lines of the day** count as rows. `projects` takes those of its repositories. `decided`, `changes`
  and `via` give none.
- **`next`:** a thread that changes between two pages keeps its place in them, so none comes twice or
  is passed over. After a restart of the unit a search begins anew, and the refusal says so.
- **A place** gives the messages around it whole, the nearest first, as many as one answer holds. A
  message with no id in the record gets one made from its thread and its number.

## Ways out

Each state in which the unit refuses, waits or stops, against the card in
`design/v3/3-contracts.md` (hgl-ai#4779). `close` stands for `hgl-ai thread override close THREAD
--reason TEXT`, and `skip` for `hgl-ai thread override skip MESSAGE --reason TEXT`.

| What stalls | Where it shows | The way past it |
| --- | --- | --- |
| A question that nothing will answer: asked twice, overtaken, its asker gone | `hgl-ai thread list --open`, which names the command | `close` |
| An open thread of v2, once v2 is gone | the refusal | `close` |
| An act that is `doing` and has no end, also in a thread that has its own | the health check `proposals`, the refusal of a tap | `close`. For a landing or a roll the owner's `decline` too |
| An act whose document cannot be read, or whose card the thread's record lost | the health check `proposals` | `close` |
| A thread's record that cannot be read or that its contract refuses: nothing lands, and its messages are stuck | `hgl-ai thread list`, and the health checks `messages` and, from the unit's next start or write of it until it is mended, `texts` | `close`, which mends it |
| A record under a key that is of no thread: nothing lands | as above | **none yet**: `override.owner.v1` lets no way name such a key. It needs one that removes a record by its key and revision |
| A thread with as many open proposals as it can have | the reason of the refused one | decline one, or a new conversation |
| A proposal that waits for a tap, or whose head or value has moved | its card | the owner's tap, or `decline`; a new proposal |
| An act that the table of powers does not let through | its reason | `hgl-ai rules set powers.ACT`, by the owner or the operator |
| An input between its steps | the health check `inputs` | it goes on by itself. Where it cannot, say it again; `close` where its record is why |
| An input whose document cannot be read | the health check `inputs` | say it again. Nothing waits for the document, which stays |
| An event that the unit cannot get past | the health check `messages` | `skip`, then `unskip` |
| A note that no seat took | `hgl-ai thread show`: `not taken by any seat` | say it again. One that still waits is the bridge's: `hgl-ai bridge override` |
| No seat for a conversation | the health check `controller`, the refusal | `hgl-ai rules set seat`, by the owner or the operator |
| Words for the thread of a day, or for the question of a release | the refusal | a new conversation |
| Words of the terminal that are always refused | the health check `terminal` | nothing waits for them: move their file away |
| A yes to a release, a tap without its passkey | the refusal | none: they are the owner's alone |
| A tap on a change of `powers` without a new touch of the passkey | the refusal | the owner touches it and taps again. Without a tap: `hgl-ai rules set powers.ACT`, by the owner or the operator |
| A message, a decision, a change or an answer kept beside a thread's record that cannot be read, or is another one than its key says: a write that has to use it | the refusal, or the health check `messages` or `inputs` | `close`, which mends it, also in a thread that has its end |
| The count of the cards, `doc.owner.acts` | the health check `acts` | it goes on by itself. Nothing waits for it |
| A document of this unit that is not JSON at all | the log, or no start | **none yet**: the kit gives neither its bytes nor its revision |

- **`close` ends an open question's wait** by sending the seat that asked one `note.answer` with
  `closed` true, no `by` and no `evt.owner.answer`, so its bridge ends the wait and starts a turn
  (hgl-ai#4731). A question of unit release, an open thread of v2, a conversation, or a thread that
  already had its end sends no note. The same request again sends no second note.
- **`close` ends the open proposals of its thread,** those on their way too. Whether such an act was
  done is not known: its request is not taken back, and what its event says later is not recorded.
  The same tap or button again is told so. Where the record lost the card of an act, its end is
  written first, and `hgl-ai thread show` has it, unless the proposal itself is gone. Where the hub
  goes away meanwhile, the same close goes on by itself once it is back.
- **What `close` changes** is written down before it is done (`doc.owner.closing.<request>` and
  `doc.owner.closed-over.<request>`), so the override's record is exact also after a stop. Both go
  with a later `close`, once that record is there.
- **How a thread ended stays.** On one that is answered, withdrawn or closed `close` ends only what is
  still open in it, or mends its record. With neither it is refused.
- **To mend** (`src/mend.rs`) is to write the record anew from each part that can be read. The record
  of the override has the one before. A record that names another thread gives nothing: the question
  comes from `doc.owner.opened`, and no word of the owner is moved. Where two messages have one id,
  the owner's keeps it, as decisions go by it, but not one said after a decision that rests on that
  id: then a seat's keeps it, and the decision is told without its message. Of several it is the
  answer that its own decision names, then the one that is kept beside the record by it, then one
  from before the decisions that rest on it, then the first. What the record has dropped counts too,
  messages and decisions. The other gets an id that nothing else has.
- **A decision is never told again with words that the owner said after it,** by their time or their
  place in the thread, or where a place is in doubt, nor with others than its proposal or its
  first event had: its event then has no message.
- **To mend what is beside a record** is to keep a message or a decision that can be read whole, and
  to remove anything else: a part of it could say something else. One that is not of its key, or
  that is not what the record has or shortened, is removed too, and no other write takes words from
  it. The thread then has what its record still holds. The document as it was stays as
  `doc.owner.unread.<request>.<key>`, and as the close left it as
  `doc.owner.mended.<request>.<key>`. In the override's record `before` and `after` are then
  `{"record", "beside"}`, with these documents by name, or `{"kept": NAME}` for one that has no
  room there.

## The words of the terminal

`hgl-ai thread record`, for the operator's session, keeps what is said in the terminal: the
owner's words (`--of owner`) and the operator's (`--of operator`). They go into the conversation
of their day, which is made with the first of them, with `via: terminal`. It is a record only:
no event, no note, so no turn. The owner's message to it from the page or Slack is refused, as
nobody would be told of it: a new conversation is the way on. Decisions are made, corrected and
struck in it as in any thread.

- **The day** is that of the operator's machine, unless `--day` names it.
- **`--left-out`** says that pasted text is missing. The words have "pasted text, left out" in
  its place; where they have it nowhere, it is put at their end. With no words at all it stands
  alone.
- **Secrets** are masked by the kit's rule (`kit/src/redact.rs`), by the command before it
  writes or sends anything, and by the unit again.
- **Only the operator:** the unit refuses `record` from a face, and the command refuses a seat's
  turn.
- **A decision** in the terminal is entered by `thread decide`, with the thread and the message id
  that `record` prints.

Each message is a file of the caller's own (mode 0600) in `hgl-ai/owner/terminal` of
`$XDG_STATE_HOME`, else of `.local/state` at home, from before it is sent until the unit has it. So with
no hub the words wait, the command says so in one line and fails (10 where the hub is not
reached), and the next `record` sends them first, under their id and day. The time on a message is
when the hub got it, and after such a gap the order can differ. `thread health` says how many wait.

### The mod of the operator's session

`terminal/` is a mod for Claude Code, 2.1.333 or newer, that hands the words to `thread record`, and
gives the session what the chat did (below). It is loaded with the session and records nothing until
it is switched on, which holds for the next sessions too:

```
D=/path/to/hgl-ai/units/owner/terminal   # absolute, so that it holds in any directory
test -f "$D/hooks/register.js" && claude --plugin-dir "$D"
/terminal-words on       switches it on
/terminal-words off      switches it off
/terminal-words          says which, what it counted, and how the last message is recorded
```

The first two lines start each session of the operator. The `test` is there because Claude Code
(2.1.354) gives no warning where the directory has no mod: the session would start as usual and
record nothing. With it, no session starts.

**Before it is switched on for the first time,** the owner types a few words, pastes one and types
on, in the terminal that will be used, and `/terminal-words` shows what it would record. If the
paste shows as typed there, it stays off, and the operator enters decisions by command
(hgl-ai#3978).

| In the terminal | Handed over |
| --- | --- |
| The owner types a message | The words that one key each brought; the mark in place of all else |
| Nothing in it is known to be typed, or it comes from another app | One message with the mark alone |
| A choice in a form of the session | The question and the options chosen; the mark for any other text |
| The operator's last text, in a turn that the owner's words began | The text |
| Text between two steps, a turn that something else began, an interrupted turn, a slash command | Nothing |

- **Where it is not sure it leaves out,** and counts: a text from the history, one cut and put back,
  a completion, keys that come in one bundle.
- **The record holds up nothing.** A failure is one line. What the command could not even keep stays in the
  session's memory and goes with the next words; it is lost where the session ends before.
- **The chat's list** goes with each message of the owner, switched on or not, for the model to read
  and not on the screen: `thread since`, after the last list. Each session keeps what its last one gave,
  and a new session begins with the last that any had. **A message waits for it,** `list_wait_ms` at
  most. With no list in time, or no hub, the message goes without, one line says so, no message waits
  again for `list_again_seconds`, and the next list has it all.
- **Options** in the settings of Claude Code, `pluginConfigs` under `owner-terminal`: `command`
  (`hgl-ai`), `undo_steps` (5000), the texts of one message for which an undo keeps the words,
  `list_wait_ms` (5000), the longest that a message waits for the chat's list, and
  `list_again_seconds` (60), the pause after a failure of it.
- **Tests:** `tests/terminal.mjs` plays a session, with 22 cases of the box, in the integration tier
  (node). The program itself is not run there. Tried by hand in 2.1.354 with a stand-in for the
  model and for `hgl-ai`: typed words, a short and a long paste, a line break, the history, a
  message that waits for a running turn, a form.

## What the chat did since

`hgl-ai thread since` (`src/since.rs`) lists what is new in the threads from D on, in the last 24 hours, or
after an earlier list: one line, with its ids, for each decision that was made, corrected or struck, each change, and each
thread in which something was said. The newest come first. It prints nothing where there is nothing.

- **An open card on a rule** stands before them in every list until it has its end, however old it
  is, so that nobody changes the same key unseen.
- **The terminal's own words** are left out. A decision in the thread of a day is not.
- **`next`,** with `--json`, is for the next list, in the file of `--after-file` (`-` for standard
  input): the ids and the counts of what each thread had. So nothing comes twice, and what the unit writes
  down late is not passed over. A list from D goes by the times alone and has neither promise. A `next`
  that cannot be read gives the last 24 hours. Over 3 MiB, some 30000 threads, `next` is null: the mod
  goes on from the one before, so things come again and none is lost.
- **Past the bound** the last line says how much more there is, how much of it is open cards, and the
  command that shows it all.
- **A thread that cannot be read** is one line, once, and `unreadable` with `--json`. What is new in it
  comes once it can be read.
- It reads the threads' records, as `thread list` does: `req.owner.find` gives neither changes nor
  proposals. 4 are read at the same time, as the relay of a control seat's turn takes 8 at most.

## What is old comes in once

`hgl-ai thread import FILE`, the operator's, brings in v2's threads and the old decisions
(`src/import.rs`, `src/old.rs`). One request for each row, no note and no event, since each is on its
issue already. `--dry-run` runs the same import over a hub that keeps the writes to itself
(`src/dry.rs`), so it says of each row what the import would, and writes nothing. A thread whose id
is not of its kind (`q-` a question, `c-` a conversation) is refused: one such stops every landing.

```
hgl-ai thread list --json > FILE        in v2
hgl-ai thread import FILE --dry-run
hgl-ai thread import FILE
```

- **A row** is one JSON value: a thread as v2's `thread list --json` or `thread show --json` prints it,
  or a decision: `{"line", "at", "by", "link", "thread" or "day"}`, and where they are known `issue`,
  `replaces` (`{"thread", "id"}`) and `id`. With no `id` it gets one made from its thread or day, its
  link and its line. A row that is bad is named and holds up no other; the command then exits with 1.
- **A thread** keeps its id, times, senders and answer. Its messages get ids, the owner's a `via` (a
  user `slack:...` is Slack, any other the page), an answer its decision, and the thread its projects.
  A record that v2 has shortened is refused: `thread show ID --json` has it whole.
- **An open thread stays v2's.** A message in it says so, and v3 takes no words for it. Once v2 has the
  answer, a new file brings it in, as it does the later words of an answered thread. What was put into
  a thread here stays, its proposals too, and an older file takes no answer back. v2's new words go
  behind what is there, in steps where a record cannot keep them all, so a reader of a stopped import
  sees only words that are in a record. An open thread is v2's also once its record has dropped that
  message. After v2 is retired, `override close` ends one that is left. Where a part of the thread here
  is missing or cannot be read, the row is refused and nothing is written.
- **A decision** goes into its thread, or into the conversation of its day, with a message that has the
  link. The threads of a file go first, then the decisions by their time.
- **Once:** the same row again changes nothing, also where the owner has struck the decision since. An
  id that another thread or decision has is refused. After a stop, run the same again.

## Documents of its own

A record is bounded. What it shortens or drops is kept whole beside it, since the hub holds
events for 14 days only, and `thread show` puts it together again.

| Document | Holds |
| --- | --- |
| `doc.owner.opened.<thread>` | The seat by its parts, whether it is the deputy, the task, the version and commit of a release, and the question whole; of a thread of v2 the digest of what came in, and whether it has its end there |
| `doc.owner.whole.<thread>.<message id>` | A message that the record shortened or dropped; `n.<number>` for one with no id. One under its number alone, from before, is moved there once a message with that id is kept, to `n.<number>.<n>` where something else has that key |
| `doc.owner.answered.<thread>` | An answer that the record shortened |
| `doc.owner.decision.<thread>.<decision>` | A decision that the record dropped, and the revision that had it |
| `doc.owner.change.<thread>.<change>` | A change that the record dropped |
| `doc.owner.pending.<request>` | An input that is not finished, and for a decision what its event says |
| `doc.owner.note.<note>` | The thread and the message that a note carries, the model chosen, and the proposal that passed it on. An answer to unit release has one too, though no note |
| `doc.owner.proposed.<thread>.<proposal>` | A proposal whole, what the rules made of it, its tap, and the taps after which its card was shown again; what its cards are counted by; its last state once the record has dropped it |
| `doc.owner.doing.<thread>.<proposal>` | An act on its way, as it goes out, and what its events said so far. That of a tapped rule stays after its end until it is known whether it needed the tap, or that got no answer |
| `doc.owner.gone.<thread>.<proposal>` | The end that a `close` gave to an act whose proposal is gone or cannot be read, so that it is not asked for anew |
| `doc.owner.closing.<request>` | The record that a `close` writes, the revision that it writes over, and the seat waiting on an open question that it closes |
| `doc.owner.closed-over.<request>` | The thread's record before that `close`, as the hub had it |
| `doc.owner.unread.<request>.<key>` | `doc.owner.<key>` as it was before that `close` mended it, as it could not be read or was not of its key. It stays |
| `doc.owner.mended.<request>.<key>` | `doc.owner.<key>` as that `close` left it; none where it is gone then. It stays |
| `doc.owner.ended.<thread>.<proposal>` | Nothing: its revision is the place of that end among all others |
| `doc.owner.count.<act>` | What was done at once on the last day that had such an act |

A question's `consequence`, `reason` and `example`, and a message's `outcome`, are kept as the
seat gave them (hgl-ai#3859). None is required. An `outcome` from before the owner has spoken
in the thread is kept as a plain message. Only the seat that asked withdraws a question.

## Commands

```
hgl-ai thread list [--open] [--kind question|conversation] [--search TEXT]
                   [--repo REPO] [--issue REPO#N] [--seat SEAT] [--decided] [--limit N | --count]
hgl-ai thread show ID [--at MESSAGE [--before N] [--after N]]
hgl-ai thread show ID [--tail N | --decisions-only]
hgl-ai thread find [WORDS...] [--from D] [--to D] [--around D] [--project REPO] [--changed KIND]
                   [--decided] [--via page|slack|terminal] [--limit N] [--after NEXT]
hgl-ai thread since [D | --after-file FILE] [--limit N]
hgl-ai thread answer ID accept|reject|option LABEL|other [--body TEXT | --body-file FILE] [--note TEXT]
hgl-ai thread say ID --body TEXT
hgl-ai thread start --title TEXT --body TEXT [--seat SEAT] [--issue REPO#N]
hgl-ai thread close ID
hgl-ai thread accept ID PROPOSAL [--shown JSON]
hgl-ai thread decline ID PROPOSAL
hgl-ai thread decide ID --line TEXT [--issue REPO#N] [--replaces THREAD/DECISION] [--message MESSAGE]
hgl-ai thread correct ID DECISION [--line TEXT] [--issue REPO#N]
hgl-ai thread strike ID DECISION
hgl-ai thread record --of owner|operator --body-file FILE [--day YYYY-MM-DD] [--left-out]
hgl-ai thread import FILE [--dry-run]
hgl-ai thread override close THREAD --reason REASON
hgl-ai thread override skip|unskip MESSAGE --reason REASON
hgl-ai thread serve | health
```

`answer`, `say`, `start`, `close`, `accept`, `decline`, `decide`, `correct` and `strike` are the owner's words as the
operator relays them, with `--user` (default `owner`), `--handle` and `--id`. They and `override` connect with `[hub]` of
the host file, and `serve` with `[owner.hub]`. With no answer in time the outcome is not known:
ask again with the `--id` that the command prints.

`list` gives the threads that match all of its flags, the most urgent first. `--repo` and `--issue`
go by the issue that the thread is linked to, in upper or lower case; `find --project` also finds a
repository that only a message or a change names. `--seat` keeps threads whose asking or owning seat
matches `SEAT` (a control seat name or a written worker or topic seat). `--decided` keeps a thread
whose record has a decision that is neither struck nor replaced. `--limit`, 1 or more, keeps the
first N of what is left. `--count` prints only how many match (with `--json`, `count` and
`unreadable`) and does not go with `--limit`. `unreadable` names every record that cannot be read,
whatever the flags.

`show --tail N`, 1 or more, leaves out all messages but the newest N and says how many it left out;
the rest of the thread stays. With `--json`, `older` counts them too, so `import` refuses such a
thread as not whole. `show --decisions-only` gives the decisions in the thread's record, those
struck or replaced too and marked so, or says that there are none; with `--json` it is `thread` (the
ID), `decisions`, and `partial`, true where older decisions can be missing. Neither goes with the
other, nor with `--at`, `--before` or `--after`.

`find` and `show --at` ask the unit. D is a day of the machine's own zone, `YYYY-MM-DD`, or a time,
`YYYYMMDDTHHMMSSZ`; `--to` a day has that day too, and `--around` a day is its noon. `--project` and
`--changed` can be given more than once. An argument of several words is a phrase.

In a control seat's turn a command goes by the turn's relay. The bridge may read
`doc.owner.thread` alone, so there `show` has a long thread as its record does, and says so. `find`
and `show --at` need the bridge to let the role send `req.owner.find` (hgl-ai#3960).

`since` is described in "What the chat did since".

`override close` closes any open thread, a question too, and states no word of the owner ("Ways out").
`thread health` shows local settings offline. `req.owner.health` shows the service's effective settings.

## Settings

The `owner` section of `doc.rules.v2` overrides the table below at the next operation.
An omitted field falls back to `[owner.tuning]` in the host file, then to the listed default.
An invalid or unreadable rules record keeps the last usable tuning, or local tuning on first
read. The service's `settings` check reports the problem and values in force.

`waiting_kib` stays local because the terminal saves words before connecting. Hub credentials
and trusted link destinations stay local. Live tuning grants no hub rights and preserves
independent message, record and receiver limits. The passkey age setting still requires a
passkey session for a change of powers on the page.

| Key | Default | Range | |
| --- | --- | --- | --- |
| `messages_kept` | 50 | 1 to 500 | The newest messages in a record |
| `decisions_kept` | 50 | 1 to 500 | The decisions in a record, those written last |
| `changes_kept` | 50 | 1 to 500 | The changes in a record, those recorded last |
| `proposals_kept` | 50 | 1 to 500 | The proposals in a record, the oldest that have ended dropped first; with as many open, one more is refused |
| `text_kib` | 16 | 1 to 64 | One text in a record, and the links of one message (a release question's `context` uses `record_kib` instead) |
| `record_kib` | 256 | 64 to 384 | A whole record |
| `quote_kib` | 256 | 1 to 384 | The question, and the option, as a note quotes them |
| `answer_wait_seconds` | 300 | 5 to 3600 | A command's wait for the unit |
| `waiting_kib` | 4096 | 1024 to 65536 | All words of the terminal that wait on a machine; more are refused |
| `find_rows` | 50 | 1 to 1000 | The rows of one answer to a search, where it names no `limit`, and at most |
| `find_hits` | 10 | 1 to 100 | The hits of one thread: those in the time asked for, then those with the most words, then the newest |
| `find_side_chars` | 200 | 1 to 2000 | A hit's sentence on each side of it |
| `find_messages` | 20 | 1 to 1000 | The messages on each side of a place, where it names no number, and at most |
| `find_slow_ms` | 500 | 1 to 60000 | The health check `search` warns from here; it gives the slowest search since the last check |
| `since_lines` | 20 | 1 to 500 | The lines of `thread since`, where it names no `--limit`; it says how many more there are |
| `days_again_seconds` | 30 | 1 to 3600 | Until the lines of the day are followed again, where the hub ended that, and until the first read of the threads goes on, where the hub gave no answer |
| `act_wait_seconds` | 60 | 5 to 3600 | The wait for the reply to an act's request, and until it is asked again; the wait between two looks for what another instance left |
| `touch_seconds` | 60 | 5 to 600 | The age that a touch of the passkey can have, for a change of `powers` |
| `acts_cards` | 20 | 1 to 500 | The last cards of an act that `doc.owner.acts` counts, and that are enough for an offer; a change shows the next time cards are counted |

`[owner] console_url`, with no default, is the console's address, for the link to a thread.

`[owner] forge_url`, with no default, is the forge's address with the owner of its repositories
(`https://forge.example/team`), for the links to issues. It is read again as the others are.

## Links to issues

With `forge_url`, `repo#n` becomes `[repo#n](<forge_url>/repo/issues/n)` (`src/links.rs`) in the text
of `thread show`, also with `--at`, and of `thread since`, and in the notes with the owner's words.
Without it nothing is rewritten.

- **It stays as it is** in code, in an address and in a link of Markdown, as a part of a path, where
  a cut has left it in doubt, and where it is a seat (`impl-demo#12`). So a repository whose name
  begins with `impl-`, `review-`, `debug-`, `test-` or `pin-` gets no links.
- **What is recorded has no links added:** documents, events and the value of `--json`, but for the
  `lines` of `since`. Nor have `thread list`, whose columns are for programs too, and the rows of
  `find`.
- A note that would be too long with its links goes out without them.
- **A bare `#n` is refused,** with `forge_url` or without: in a seat's question (its title, issue,
  context, question, options, reason and example), and in `--title`, `--line` and `--issue` of
  `hgl-ai thread`. Code, addresses, links and headings may have one. The owner's own words are never refused for it, nor is
  a release's question, which quotes the titles of what landed.
- The seat hears nothing of a refused question: it is in the unit's log only. `hgl-ai ask` refuses it
  first once it has the same check (hgl-ai#5351).

## Source in v2

Copied at `96f595fd1f04a002f9e6fa3b825232375ef8ba10`.

| From | To | Changed |
| --- | --- | --- |
| `crates/owner/src/model.rs` | `src/model.rs` | Bounds are settings; a message has its id and `relayed`; what is left out is given back |
| `crates/owner/src/event.rs` | `src/event.rs` | The sender is the envelope's, not a subject's; no decision line; the way `close` |
| `apply`, `owner_event`, `start_conversation`, `list`, `show_full`, `by_urgency` of `crates/owner/src/lib.rs` | `src/store.rs` | Record, then event, then note (v2 sent the note first) |
| `fold_batch` of `crates/console/src/service.rs` | `src/service.rs` | The kit's service loop |
| `thread list` and `show` of `crates/hgl-ai/src/cmd/owner.rs` | `src/command.rs` | Times are UTC |

From units: `schema.rs`, `build.rs` and the shape of
`settings.rs` from the notifier, `way.rs` from usage.

## Left of hgl-ai#2397

- The rules for a question's text (package B23): one example, 2 to 4 options and a
  recommendation, the word limit.
- The asking seat's own commands, `hgl-ai ask`, `ask reply` and `ask withdraw`, are the roles
  unit's (hgl-ai#3860).

Run `sh ci/v3-gate.sh --hub owner` on Linux, and with `--integration` for the real program on a
live hub.
