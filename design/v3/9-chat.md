# 9. The chat with the system

**Status: proposed, 2026-12-23.** The owner has answered five choices and set the goal
(hgl-ai#3857, comments 142553 and 142555). Two questions on search are open with the owner
(comment 142599); the text below has the suggested answers and names them. The architect
has not read this page yet. When it is agreed, pages 2 to 4 and 7 are changed to it
([below](#what-this-changes-on-the-other-pages)).

The owner, 2026-12-23: "ultimately a clean interface to chat with the system", and "If we
could get the interface to a high enough quality it would become the operator."

## In eight lines

1. **A role of its own answers,** the **deputy**: the operator's peer, with the operator's
   view of the whole. It reads much and can change nothing itself.
2. **What it wants done goes through one gate,** in unit **owner**. A table in the rules
   says for each act: at once, on the owner's tap, or never. Widening it is a change of a
   rule, not of code.
3. **A tap on the page counts only from a session that a passkey opened.**
4. **One thread for each subject,** the same kind for a question the system asks.
5. **The thread is the memory of a chat.** No model session is kept, so the owner can pick
   another model for any message, and a restart loses nothing.
6. **Search is one request to unit owner.** The page, the deputy and the command line use
   the same one, so they find the same.
7. **The terminal session and the deputy share the threads** until the deputy has taken the
   operator's work over, one act at a time.
8. **Nothing runs until something calls:** the owner's message, or later an event that a
   row of the rules names.

## What the owner decided

| | Choice | Answer |
| --- | --- | --- |
| 1 | Who answers | A role of its own: "Although technically this would be the operator. (or a peer of the operator)" |
| 2 | Without asking first | It files tasks. A rule, a hold, a priority, a landing or a deploy waits for the tap. |
| 3 | That it is the owner | A passkey for each device, then signed in for 30 days. |
| 4 | Threads | One for each subject. "But the searching is complicated, we need to think about that once carefully. The obvious one is time." |
| 5 | Model | The owner picks it on the page, for a thread or a message. The default is a setting. |

Taken as settled there, and not contradicted: every statement has a link to its record or
is "I don't know"; a question on how HGL should work goes to the architect or a designer
and is answered in the same thread; threads are kept for good.

## One message, from the owner to the change

```mermaid
sequenceDiagram
    participant Ow as Owner
    participant P as console
    participant O as owner
    participant B as bridge
    participant D as roles (the deputy)
    participant R as rules
    Ow->>P: "From now on, Mac builds for a release go first."
    P->>O: req.owner.answer (the words, the user, the model)
    O->>O: records the message on its thread
    O->>B: note.deputy said
    B->>D: runs roles turn (the thread whole, the ways of working, the facts)
    D->>D: reads documents through the bridge
    D-->>O: evt.roles.question (the answer, with its links)
    D-->>O: evt.roles.proposed (set this key to this value, and one plain sentence)
    O->>O: reads the powers: this act waits for a tap
    O->>P: doc.owner.thread (a card: the sentence, and the value now and then)
    Ow->>P: taps "Do it"
    P->>O: req.owner.answer (accept, the proposal)
    O->>R: req.rules.set (the revision that was read, the thread)
    R-->>O: changed at revision N
    O->>P: doc.owner.thread (done, with the link)
```

## The deputy

- **A control seat** with a section of its own in the rules. A row among `seat` would need
  a new major version of the rules, as the designer's did. It is on the hub's host, where
  every runtime of the fleet has an account today. v3 has seat adaptors for three of the
  four so far (claude, codex, agy).
- **It reads** every document that the console reads, the threads (`req.owner.find`), the
  logs of builds and tests, the text of the issues (`req.forge.find`, new), and the
  repositories at `main`, without write.
- **It writes** a message in a thread, a proposal, and a note to the architect or a
  designer. It holds no credential, and the bridge sends no request of change for it.
- **It reads text that others wrote,** and any of it can try to give it orders. So the
  worst that it can be talked into is what the table lets it do at once: today, a task too
  many. The table limits those by day.
- **A statement has its link.** The role refuses a message with a link to a record that the
  turn did not read. A message with no link must be marked as "I don't know", with who
  could find out, or as a question back.

**No session is kept.** Each message starts a turn from the base layers, as a `distil` note
does today (page 2, context in layers). The turn request carries the thread whole.

- Facts are read again for each answer, so an old "two builds are running" is not repeated.
- A model can change with each message, with no handover.
- The cost: what an earlier turn read is read again if it is needed again.

**One turn at a time for a thread,** and up to three threads side by side (a setting). If
the owner writes twice while a turn runs, the next turn answers all that is new. The note
of a message that is already answered ends with no model run.

**The model.** `deputy.models` in the rules is the menu: each row a model with its accounts
in order, and one row is the default. The page has the menu beside the send button, for
this message or for the thread from now on. Each answer shows which model gave it. The
bridge takes the first account of the row that is signed in, not held and not spent. If
there is none, the message waits, and the page says until when and offers the models that
are free. Which default is right is tried first: ten real questions of the owner to
Sonnet 5.6 and to Opus 5.6, shown side by side.

## What it may do: one gate

The deputy's command `hgl-ai act ...` checks the act in its turn and publishes
`evt.roles.proposed`: the act, the request it would be, and one plain sentence. Unit
**owner** takes it from there, by the table. The first version of the table:

| Act | Request | The owner asked | On its own |
| --- | --- | --- | --- |
| File a task, or add words to one | `req.forge.write` | at once, 20 a day | tap |
| Pass a question to the architect or a designer | a note | at once | at once |
| Record a decision of the owner in one line | none: the thread | at once, shown for correction | never |
| Set a priority | `req.forge.write` | tap | tap |
| Change a rule or a hold, keep a way of working | `req.rules.set` | tap | tap |
| Build or test again, end a run | `req.builder.again`, `req.tester.again`, `req.bridge.run` | tap | tap |
| Land | `req.lander.land` | tap | tap |
| Deploy | `req.deploy.roll` | tap | tap |
| Release, override, work that needs sudo | none | never | never |

The figures are settings. Which of the two columns holds is read from the note that started
the turn, the owner's words or a wake, and never from the model.

**Fixed in code, and in no table:**
- An act with no row is never done.
- A change of the table itself always waits for a tap, with a new touch of the passkey.
- The root-owned landing settings stay out of reach, as for every unit.

**How a proposal is carried out**
1. It is recorded on its thread, under an id of its own, and is never changed. A better one
   is a new proposal that replaces it.
2. The card shows the deputy's sentence, and under it what unit **owner** read itself: for
   a rule the key, its value now and its value then; for a landing the change and its head;
   for a task its text. So a sentence that says something else is seen.
3. After the tap, or at once where the table says so, unit **owner** sends the request
   under an id made from the proposal's. A stop in between is resumed as an answer is
   today, and the request is made once.
4. A rule is set at the revision that was read. If it has changed since, nothing is written,
   and the card says so.
5. The reply goes on the thread as a change: what, where, when, and by tap or by table.

**Why unit owner and not the page.** The page could send the request itself after the tap.
Then an act that needs no tap would need a second way, a page that closes between two
requests would leave half a step, and the table would be read in two places. Unit **owner**
runs no model, and it already finishes what it began.

## That it is the owner

As the architect set out (hgl-ai#3857, comment 142513):
- A new device is let in by GitHub or Apple sign-in, or by a passkey that is known. Never by
  the network's header, which names a machine and not a person.
- v2's passkeys may work as they are if the new page keeps v2's host name. To be tried.
- The page, its passkeys and its cookie key belong to a user under which no agent runs.
- The page's right to send `req.owner.answer` comes in the same change as the sign-in.

Slack shows threads and takes words, but has no passkey. So a card is tapped on the page, or
by the operator, relayed.

## What a thread records

All new fields are optional. They are written from the first day, also before a page shows
them, since most cannot be found out later.

| Field | From | Serves |
| --- | --- | --- |
| `projects` | The thread's issue, each change, each link. Today one issue is all there is, and 47 of v2's 300 threads name more than one project. | By project |
| `proposals`, `changes` | The gate, from the replies. Never from a model's sentence. | By what it changed. The measure below. |
| `decisions` | An answered question; an accepted card; or a line by the deputy that the owner can correct. Each has its time, its message, and the decision that it replaces. | Decisions only. "Changed later". |
| `model` | The owner's choice for the thread. | The menu |
| `via`, on a message | The page, Slack or the terminal. | Both peers. How much still goes to the terminal. |
| `links`, `unknown`, `model`, on a message | The deputy's turn. | Links; which model said it |

- **A decision is also written on its issue** by unit **owner** (left over in hgl-ai#2397).
  One without an issue goes to the one issue that a row of the rules names. So no decision
  is only on the hub.
- **`doc.owner.day.<date>`** keeps one line for each release, landing, deploy and changed
  rule. Those events are gone after 14 days, and a task's timeline goes too. A landing's
  line is its `headline` (hgl-ai#3881).

## Search

The owner's own way in is time. People also remember what else happened then, a word, a
project, or only the question. One box takes them all, and the list under it goes by day,
the newest first.

| The owner remembers | What happens |
| --- | --- |
| A time: "yesterday", "last week", "22 Dec" | The page turns it into dates, in the owner's time zone, and shows them as a filter that can be removed. |
| "About when we did X" | The lines of `doc.owner.day` stand in the list, between the threads, and are searched too. A tap on one shows the list around that time. Landings are one line for each day, which opens. |
| A word | Every word must be in the thread, in any order, also inside a longer word: `zone` finds `zoned_datetime`. Words in quotes are one phrase. Each hit is shown in its sentence, and a tap opens the thread there. |
| A project, or what changed | Filters, from `projects` and `changes`. They combine. |
| That it was decided | "Decisions only" lists the decisions, each in its line. One that was replaced says so and links to the newer. |
| Only the question | "Ask the chat" stands first when the text is a question or nothing was found. The deputy searches with several words, reads the issues too, and answers with links. |

**One request, `req.owner.find`,** and the command `hgl-ai thread find`. It takes words,
from, to, around, projects, changes, decided and via. It gives threads with the places of
their hits, and lines of the day.

**No search engine.** Unit **owner** holds the texts in memory, reads them at its start and
follows its own writes. v2 has 300 threads since 28 November, under 1 MB. A plain scan of
96 MiB took 0.35 s in a script on the hub's host. The health check gives the time of a
search and warns from half a second on (a setting).

**Why the threads alone are not enough.** v2 searches titles only. "time zones" finds no
title, though three questions are about them. And between 16 and 23 December about 40
comments on the forge quote the owner, by a text pattern, and 3 of them name a thread. Most
of the rest is marked as relayed by the operator, so it was said in the terminal. Hence the
two questions to the owner, with these suggestions:

1. **The terminal's words go into the threads by themselves** ([below](#two-peers-one-record)).
2. **The old decisions come in once:** v2's threads as they are, under their ids, and one
   pass of a model over the comments that quote the owner, each decision with its link.

**The issues** are searched by `req.forge.find`. The forge's own search does not serve: for
"passkey" it gave a full page of 50 issues, and the first of them does not have the word.
So the forge adaptor keeps a copy of the issues' text on its disk, which can be deleted and
filled again.

## Two peers, one record

The operator's session stays on its terminal until the deputy has taken over. Both use the
same threads and neither keeps a list of its own.

- **The owner's words in the terminal** are recorded by a hook of that session, in one thread
  for each day, with `via: terminal` and marked as relayed. The operator's answers go in as
  messages of the operator. Secrets are taken out before anything is sent, by the redaction
  that **roles** has. The hook has not been tried.
- **What the other did:** each turn of the deputy starts with the threads, decisions and
  changes since its last one. The terminal session is given the same list by its hook, and
  nothing when there is nothing.
- **The one that the owner writes to answers.** The other reads along, and can go on with a
  thread when the owner turns to it.
- **Neither undoes the other unseen.** A rule is changed only at the revision that was read.
  An open card on a key shows in both lists. A change that the operator makes by command
  names its thread: `req.rules.set` has the field.

## What wakes it, later

In the first version only the owner's message does. The operator also acts on events, so the
deputy must be able to.

- **`wakes` in the rules** names the events, shaped as `urgent` is: a stall, a roll-back, an
  account near its end, a passed-on escalation. **notifier** reads such events already, and
  sends the deputy a `wake` note. There is no timer.
- **Three stages for each row,** each a setting: `count` only counts the events and starts
  nothing; `beside` wakes the deputy, and the owner still gets the event as today; `instead`
  gives the deputy some minutes to look, and then its message goes out in place of the
  event. If none has come by then, the event goes out as today. A `p1` never waits.
- **It says what matters, no more:** what happened, what it did or proposes, and what the
  owner must do. If nothing, it writes the thread and sends nothing.
- **What it costs** is one turn for each wake. Events of one subject within five minutes are
  one wake, and a limit for each day stands in the rules; past it, events go out as today.
  How many wakes a day that means is not known. The stage `count` measures it before any
  model runs. **usage** counts the deputy's turns apart, and the page shows them.

## What it remembers

| What | Where | How the owner corrects it |
| --- | --- | --- |
| A ruling | A decision on its thread, and on its issue | "Not so" strikes it. A new one replaces it. |
| A way of working, such as "short, the decision first" | A row of `ways` in the rules: one line, the roles that it is for, the thread where the owner said it | On one page, "How you work". Each correction is a change of a rule and can be taken back. |
| What the role has learnt | Its layer in git, by distillation (page 2) | As every layer |

- `ways` go whole into each turn of the deputy, and to every other role that writes to the
  owner. They have a cap, as a layer has.
- Page 2 puts the owner's preferences into the core layer. There a correction waits for a
  review and a landing. So they move to `ways`, and the core layer points to them.
- The operator's private notes are read once into `ways` and decisions, and are put to the
  owner as one list. After that no note about the owner is private.

## How it becomes the operator

| The operator does today | v3 has | Missing | It takes over when |
| --- | --- | --- | --- |
| Give the status, answer questions | `doc.state.*`, `doc.usage.*`, the builder's, tester's, lander's and deploy's documents | The fields of hgl-ai#3888; `req.forge.find` | The first version, side by side |
| Turn directions into tasks and rules | `req.forge.write`, `req.rules.set` with its thread and `revert` | The gate and its table | The first version; rules on a tap |
| Bring questions in a short form | The card's fields (hgl-ai#3859) | The limit on length (hgl-ai#2397, package B23) | The limit is in force: then no one has to shorten |
| Decide the controller's escalations | `note.escalate` to the controller | A controller's turn (hgl-ai#3642) and its way on to the deputy | Side by side shows it |
| Settle small design and naming points | Notes, threads | A mark "decided for you", and a list of them | The owner widens that act |
| Watch builds, hosts and accounts, act on faults | `doc.usage.account`, the `again` requests, `req.bridge.run` | Unit **watcher**, whose `evt.watcher.stall` is a contract only so far. The load of a machine and whether a service runs (hgl-ai#3888); `wakes`; a stall for an account near its end | Stage `instead`, row by row |
| Accounts and pace | The accounts and the mix in the rules | Nothing. A login still needs a person to sign in | The owner widens that act |
| Update the fleet's own programs | **deploy** rolls by rule; `req.deploy.roll` | Nothing | The owner widens that act |
| Releases | The card of unit **release**, at the owner's tag | The unit itself. A request, and a tap with the passkey that stands for the tag | A decision of its own |
| Overrides | `req.<unit>.override`, the operator's alone | On purpose: no right for a role | A decision of its own, the last one |
| Work on the host itself | **install**'s scripts | On purpose: needs sudo | It stays with a person |

**"High enough", measured for each act and not for the whole:**

- **An act with a card measures itself.** When the last 20 cards of an act were all taken
  unchanged, and none was undone within a week, the page offers beside that row: "Let it do
  this by itself?" The owner taps, or not. One bad act, and a tap takes it back.
- **What has no card,** answers and escalations, runs side by side for two weeks. The deputy
  gets the words and events that the terminal gets, and writes what it would have said or
  done, marked as a trial. The owner sees only where the two differ, once a week, and taps
  the better one. Enough is: no wrong fact, and the operator's preferred in at most 1 of 20.
- **The last sign** is what the owner still types into the terminal. When for two weeks that
  was only work on a host, the deputy is the operator.

All these figures are settings, and are proposals until there are real ones.

## When something fails

| What | Then |
| --- | --- |
| The page or its connection goes while the owner types | The browser keeps the text until unit **owner** has said that it is recorded. |
| Unit **owner** stops | What it had recorded and not finished goes on at its start, as today. |
| The deputy's turn dies | It runs once more if it had published nothing. Otherwise the thread says so, with "ask again". |
| The account is spent | The message waits. The page says until when, and which models are free. |
| No bridge takes the note | The thread shows since when it waits. |
| The hub is lost | Rules and decisions are on the forge. The threads come from the hub's backup. |

## New in the contracts

| File | Change |
| --- | --- |
| `owner/doc.owner.thread.v1` | The fields above, each optional |
| `owner/doc.owner.day.v1` | New |
| `owner/req.owner.find.v1` | New. Asked by console, slack, the operator's command line and a bridge for its roles |
| `owner/req.owner.answer.v1` | `model`, `via`; accept or decline a proposal; correct or strike a decision |
| `roles/evt.roles.proposed.v1` | New: the act, its request, its sentence |
| `roles/evt.roles.question.v1` | On a message: `links`, `unknown`; a message may name a `c-` thread (hgl-ai#3867) |
| `roles/note.said.v1`, `roles/note.wake.v1` | `model`; new |
| `rules/doc.rules.v2` | New sections, each optional: `deputy` (its name, its models, its limits), `powers`, `ways`, `wakes` |
| `forge/req.forge.find.v1` | New. A bridge for its roles |
| `hub.toml` of rules, forge, lander, deploy, builder, tester, bridge | Unit **owner** may send the requests of the table |

## Order of the work

Each line is one or more changes of one unit, and `main` works after each. The sign-in and
the question cards are under way (hgl-ai#3825, point 8) and come first.

1. **contracts, owner:** the new fields of a thread, the lines of a day, `find`. Before the
   list of threads is built.
2. **console:** the list of threads with its search.
3. **contracts, bridge, roles:** the deputy's turn for a thread, with the model of the
   message (with hgl-ai#3867).
4. **console:** the chat, with the menu of models. It answers, and changes nothing yet.
5. **contracts, rules, owner, roles:** the table and the gate.
6. **console:** the card with its tap. **This is the first version.**
7. The terminal's hook; the old decisions; `req.forge.find`. By the owner's answers.
8. `ways` and their page. Then `wakes`, stage by stage. Then the acts, one at a time.

## What this changes on the other pages

- **Page 2:** the deputy among the control seats; its turns keep no session; the owner's
  preferences move from the core layer to `ways`.
- **Page 3:** the cards **owner** (the gate, `find`, the days), **console and slack**,
  **roles**, **bridge** (picks the account of a deputy's turn from its row), **notifier**
  (`wake`), **forge adaptor** (`find`), and "Who may ask what".
- **Page 4:** the workflow drawn above.
- **Page 7:** "Only the owner channel carries the owner's words" stays. A tap is a word of
  the owner, and an act by table is marked as the deputy's, never as his.

## For the architect

1. **The gate in unit owner.** It gives a unit with no model the right to seven requests of
   other units. The other way is a unit of its own: cleaner by "one job", but then the tap
   and the act are two records in two units.
2. **No session for a chat.** It departs from "a topic continues its session" (page 2).
3. **The preferences move out of the core layer.**
4. **The name.** `deputy`, since `operator` is the terminal's identity on the hub and stays
   so while both exist. On the page it is "System".
