# 9. The chat with the system

**Status: agreed by the owner, 2026-12-23** (hgl-ai#3857): "all as suggested". Before that
the owner had answered five choices, set the goal and settled the two questions on search
(comments 142553, 142555 and 142653 there). The architect has agreed the page and what it
changes on the others (hgl-ai#3900, comments 142861 and 143061). What changes on pages 2, 3,
4 and 7 is written there ([below](#on-the-other-pages)). It is built in the order
[below](#order-of-the-work).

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
    B->>D: runs roles turn (the thread's record, the ways of working, the facts)
    D->>D: reads documents through the bridge
    D-->>O: evt.roles.question (the answer, with its links)
    D-->>O: evt.roles.proposed (set this key to this value, and one plain sentence)
    O->>O: reads the powers: this act waits for a tap
    O->>P: doc.owner.thread (a card: the sentence, and the value now and then)
    Ow->>P: taps "Do it"
    P->>O: req.owner.answer (accept, the proposal)
    O->>R: req.rules.set (the revision that was read, the thread, tapped)
    R-->>O: changed at revision N
    O->>P: doc.owner.thread (done, with the link)
```

## The deputy

- **A control seat** with a section of its own in the rules. A row among `seat` would need
  a new major version of the rules, as the designer's did. It is on the hub's host, where
  every runtime of the fleet has an account today. v3 has seat adaptors for three of the
  four so far (claude, codex, agy). A hold on all seats leaves it out unless it is named, as
  with the controller.
- **Its name** is `deputy`, since `operator` is the terminal's identity on the hub and stays
  so while both exist. On the page it is "System".
- **It reads** every document that the console reads, the threads with their older messages
  (`req.owner.find`), the logs of builds and tests, the text of the issues
  (`req.forge.find`, new), and the repositories at `main`, without write. A bridge gives a
  role fewer documents than the console reads, so its list grows for the deputy
  ([page 3](3-contracts.md#bridge)).
- **It writes** a message in a thread and a proposal, and sends no note. A question for the
  architect or a designer is a proposal too. It holds no credential. The bridge lets every
  role write to the forge and ask for a build or a test (`note_send.rs`): for the deputy it
  refuses all three, and the run gets no checkout that can be written.
- **It reads text that others wrote,** and any of it can try to give it orders. So the
  worst that it can be talked into is what the table lets it do at once: today, a task too
  many. The table limits those by day.
- **A statement has its link.** The role refuses a message with a link to a record that the
  turn did not read. For a link into a repository it checks only that the target exists,
  since a file read in a checkout does not pass through the bridge. A message with no link
  must be marked as "I don't know", with who could find out, or as a question back.

**No session is kept.** Each message starts a turn from the base layers, as a `distil` note
does today (page 2, context in layers). The turn request carries the thread's record: its
newest messages (at most 50, and 256 KiB in all), what is left out, and all its decisions.
The deputy fetches older messages with `req.owner.find` when it needs them.

- Facts are read again for each answer, so an old "two builds are running" is not repeated.
- A model can change with each message, with no handover.
- The cost: what an earlier turn read is read again if it is needed again.

**One turn at a time,** over all threads. If the owner writes twice while a turn runs, the
next turn answers all that is new. The note of a message that is already answered ends with
no model run. Threads side by side need a new form of a topic's key, which is a repository
and an issue today. The wait is measured first.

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
| Pass a question to the architect or a designer | `note.said`, sent by unit **owner** | at once | at once |
| Record a decision of the owner in one line | none: the thread, then its issue | at once, shown for correction | never |
| Set a priority | `req.forge.write` | tap | tap |
| Change a rule or a hold | `req.rules.set` | tap | tap |
| Keep a way of working, or change one | `req.rules.set` | tap, always | tap, always |
| Build or test again, end a run | `req.builder.again`, `req.tester.again`, `req.bridge.run` | tap | tap |
| Land | `req.lander.land` | tap | tap |
| Deploy | `req.deploy.roll` | tap | tap |
| Release, override, work that needs sudo | none | never | never |

The figures are settings.

**A filed task does not start by itself.** It carries neither `ready` nor `priority`, and no
label that lowers its risk. Its text says that the deputy wrote it, and links the thread. The
forge adaptor checks what unit **owner** asks for. It takes a new issue without such a label,
a comment, and `priority` set on an issue or taken off. It refuses everything else, `ready`
and each label that lowers a risk among them.

**A question passed on is the owner's own message.** The proposal names the seat and one of
the owner's messages in that thread. Unit **owner** takes the text from its own record. The
deputy's sentence stands apart, marked as the deputy's. With no such message the act is
refused, in both columns: otherwise the deputy's words would go out as the owner's. The seat
then answers in the same thread. What became of the note is shown on the proposal.

**Which column holds is never the model's word.** Unit **owner** takes a proposal only from
the bridge of the deputy's host, sent for that role. The bridge writes into the proposal the
id of the note that started the turn, and refuses a proposal in which the role wrote one
itself. Unit **owner** looks the note up in its own record. If the note carries the owner's
words, "the owner asked" holds; in every other case, "on its own".

**Fixed in code, and in no table:**
- An act with no row is never done.
- A change of the table itself always waits for a tap, with a new touch of the passkey.
- Some keys always wait for a tap, also when the owner lets the deputy change rules at once:
  `powers`, `deputy`, `ways`, `wakes`, and every key that the rules keep from the controller
  today, such as `review` or the host of an account. Without this the deputy could raise its
  own limit for a day, or write a line that every later turn loads.
- **Which keys these are, unit rules decides,** and **owner** keeps no copy of the list. A
  change of a whole account can change its host too, and only **rules** sees that. So
  `req.rules.set` gets a field, `tapped`, which **rules** takes from **owner** only. With it
  **owner** has the owner's rights. Without it **owner** has the controller's, and such a key
  is refused with a reason of its own. Then **owner** shows a card.
- `powers`, `deputy`, `ways` and `wakes` are set by unit **owner** after a tap, and by the
  operator. Each gets its row in the rules' list of who may set what, in the change that adds
  it. Without one, the controller could set it.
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
4. For a rule, the value of **that key** now is compared with the one on the card. If it is
   the same, the rule is set at the revision just read, so a change elsewhere in the rules
   spoils no card. If not, nothing is written and the card is shown again. If the rules
   change just between the reading and the request, **rules** writes nothing and says so. The
   next try then has an id of its own, since **rules** answers an id once.
5. The reply goes on the thread as a change: what, where, when, and by tap or by table.
6. Taking a rule back is a change like any other: that one key gets its earlier value.
   `revert` is not used for it. It puts the whole document back, with the changes of others,
   and has no key to compare with the card.
7. Closing a thread ends its open proposals.

**The same door for a plain button.** What the owner does on a page without the chat, such
as a hold, goes to unit **owner** too, and from there as above. It counts as the tap. So
`console` and `slack` lose the right to `req.rules.set`, `req.lander.land` and
`req.deploy.roll`. No code of theirs sends them yet.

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
- The request says which passkey session the tap came from, and whether there was a new touch.
  Only the page may set these two fields.

Slack shows threads and takes words, but has no passkey. So unit **owner** refuses from there
both a proposal's acceptance and a plain act, such as a hold: these are tapped on the page, or
come from the operator, relayed.

## What a thread records

All new fields are optional. They are written from the first day, also before a page shows
them, since most cannot be found out later.

| Field | From | Serves |
| --- | --- | --- |
| `projects` | The thread's issue, each change, each link. Today one issue is all there is, and 47 of v2's 300 threads name more than one project. | By project |
| `proposals`, `changes` | The gate, from the replies. Never from a model's sentence. | By what it changed. The measure below. |
| `decisions` | An answered question; an accepted card; or a line by the deputy that the owner can correct. Each has its id, its time, its message, its issue, and the decision that it replaces. | Decisions only. "Changed later". |
| `model` | The owner's choice for the thread. | The menu |
| `via`, on a message | Unit **owner**, from who sent the request: the page, Slack or the terminal. | Both peers. How much still goes to the terminal. |
| `links`, `unknown`, `model`, on a message | The deputy's turn. | Links; which model said it |

- **A decision is also written on its issue,** by the forge adaptor from unit **owner**'s
  event (`evt.owner.decided`, new). No answer is written there yet either (hgl-ai#2397).
  The event states the issue, since a thread can have several and the adaptor is not to choose.
  One that states none goes to the one issue that a row of the rules names. So no decision is
  only on the hub.
- **The comment shows whose words it holds.** It quotes the owner's own message with its link.
  The line that the deputy made of it stands apart, marked as the deputy's, since agents act
  on what an issue says and the owner may not have read the line yet. When he corrects or
  strikes it, that is written there too, and names the decision by its id. If he corrects the
  issue, both issues get the line.
- **`doc.state.day.<date>`** keeps one line for each release, landing, deploy and changed
  rule. Unit **state** writes it, since it reads those events already. They are gone after 14
  days, and a task's timeline goes too. So `rebuild` leaves an older day as it is. A
  landing's line is its `headline` (hgl-ai#3881).

## Search

The owner's own way in is time. People also remember what else happened then, a word, a
project, or only the question. One box takes them all, and the list under it goes by day,
the newest first.

| The owner remembers | What happens |
| --- | --- |
| A time: "yesterday", "last week", "22 Dec" | The page turns it into dates, in the owner's time zone, and shows them as a filter that can be removed. |
| "About when we did X" | The lines of `doc.state.day` stand in the list, between the threads, and are searched too. A tap on one shows the list around that time. Landings are one line for each day, which opens. |
| A word | Every word must be in the thread, in any order, also inside a longer word: `zone` finds `zoned_datetime`. Words in quotes are one phrase. Each hit is shown in its sentence, and a tap opens the thread there. |
| A project, or what changed | Filters, from `projects` and `changes`. They combine. |
| That it was decided | "Decisions only" lists the decisions, each in its line. One that was replaced says so and links to the newer. |
| Only the question | "Ask the chat" stands first when the text is a question or nothing was found. The deputy searches with several words, reads the issues too, and answers with links. |

**One request, `req.owner.find`,** and the command `hgl-ai thread find`. It takes words,
from, to, around, projects, changes, decided and via. It gives threads with the places of
their hits, and lines of the day, which unit **owner** reads from **state**'s documents. A
second form takes a thread and a place in it, and gives the messages around that place, whole
and also the older ones, which the thread's record leaves out. The page opens a hit with it,
and the deputy reads back with it.

**No search engine.** Unit **owner** holds the texts in memory, reads them at its start and
follows its own writes. v2 has 300 threads since 28 November, under 1 MB. A plain scan of
96 MiB took 0.35 s in a script on the hub's host. The health check gives the time of a
search and warns from half a second on (a setting).

**Why the threads alone are not enough.** v2 searches titles only. "time zones" finds no
title, though three questions are about them. And between 16 and 23 December about 40
comments on the forge quote the owner, by a text pattern, and 3 of them name a thread. Most
of the rest is marked as relayed by the operator, so it was said in the terminal. So the
owner decided (comment 142653):

1. **The terminal's words go into the threads by themselves,** without what he pastes and
   without the operator's progress updates ([below](#the-owners-words-in-the-terminal)).
2. **The old decisions come in once:** v2's threads as they are, under their ids, and one
   pass of a model over the comments that quote the owner, each decision with its link. He
   can strike out a wrong one. They stay in the threads: each is on its issue already, and is
   not written there again.

**The issues** are searched by `req.forge.find`. The forge's own search does not serve: for
"passkey" it gave a full page of 50 issues, and the first of them does not have the word.
So the forge adaptor keeps a copy of the issues' text on its disk, which can be deleted and
filled again.

## Two peers, one record

The operator's session stays on its terminal until the deputy has taken over. Both use the
same threads and neither keeps a list of its own.

- **What the other did:** each turn of the deputy starts with the threads, decisions and
  changes since its last one. The terminal session is given the same list with the owner's
  next message, and nothing when there is nothing.
- **The one that the owner writes to answers.** The other reads along, and can go on with a
  thread when the owner turns to it.
- **Neither undoes the other unseen.** A rule is changed only at the revision that was read.
  An open card on a key shows in both lists. A change that the operator makes by command
  names its thread: `req.rules.set` has the field.

### The owner's words in the terminal

One thread for each day, with `via: terminal` and marked as relayed. It is a record only: a
message in it sends no note, so it starts no turn.

| In the terminal | In the thread of the day |
| --- | --- |
| The owner types a message | His words |
| He types around a paste, short or long | The typed words, with "pasted text, left out" in its place |
| A message in which nothing is known to be typed | One line: a message was left out, and when |
| He answers a question that the session asks in a form | The question and his choice |
| The operator's last text, in a turn that his words began | The text |
| Its text between two steps, and a turn that something else began, such as a finished build | Nothing: these are the progress updates |
| An answer, a question or a decision in such a turn | The operator enters it by command |

**How pasted text is told from typed text.** Tried on 23 December with Claude Code 2.1.354,
in scratch sessions.
- **A hook cannot do it.** The program marks a paste only above 800 characters or three
  lines. A pasted sign-in code reaches the hook exactly as if it was typed.
- **A mod can,** an extension that runs inside the session. The event `prompt.edit` gives it
  each edit of the input box: the place, the text, and the key, if one key made the edit. A
  paste has none. So the mod knows of each character whether a key brought it, and only those
  go in.
- **14 cases, all as expected.** Kept: a message corrected in its middle, an undo, a line
  break, an accented letter. Cut out: a short and a long paste, one inside a word, one whose
  characters had been typed and deleted just before, and one from a terminal that does not
  mark a paste.
- **Where it errs, words are left out:** keys that arrive in one bundle, as over a slow line;
  a text taken again from the history, or cut and put back. Dictated words too, by the types
  of the program: not tried. The mod counts these, so that we see if it is too much.

**What limits it**
- What the mod knows of a message stays in memory until it is sent, and is written nowhere.
- What goes in passes the redaction that **roles** has. That is the second guard.
- It works in a terminal only. In another app every message is left out.
- A terminal that sends a paste slowly, as single keys, would defeat it. The owner's own does
  not: he tried it on 23 December with Claude Code 2.1.353. Typed words were kept, and a
  pasted word was left out. Not tried there: dictated words, and a message with both typed and
  pasted text. That message is tried before the mod records anything.

## What wakes it, later

In the first version only the owner's message does. The operator also acts on events, so the
deputy must be able to.

- **`wakes` in the rules** names the events, shaped as `urgent` is: a stall, a roll-back, an
  account near its end, a passed-on escalation. **notifier** reads such events already, and
  sends the deputy a `wake` note. There is no timer.
- **Three stages for each row,** each a setting: `count` only counts the events and starts
  nothing; `beside` wakes the deputy, and the owner still gets the event as today; `instead`
  gives the deputy some minutes to look, and then its message goes out with the event under
  it. A `p1` never waits.
- **It cannot hide an event.** It reads text that others wrote, and could be talked into
  calling a roll-back harmless. So **notifier** itself puts the event's own title and link
  under the message. It takes only a message that answers that wake: the bridge writes the
  note's id into it, as into a proposal. If none has come by then, or the deputy has nothing to
  say, the event goes out as today.
- **It says what matters, no more:** what happened, what it did or proposes, and what the
  owner must do. If that is nothing, it writes so in the thread only. In the stage `beside`
  nothing more is sent then.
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
  owner. They have a cap, as a layer has. They load after the three base layers and before
  the topic, at a named revision. A running session gets a change with its next turn.
- **The layers hold no preferences of the owner any more,** neither the core nor a role's.
  They point to `ways`. A correction in a layer waits for a review and a landing; here it holds
  at once. The owner decided this on 2026-12-23, in place of that part of his decision 13
  (hgl-ai#2445).
- The operator's private notes are read once into `ways` and decisions, and are put to the
  owner as one list. After that no note about the owner is private.

## How it becomes the operator

| The operator does today | v3 has | Missing | It takes over when |
| --- | --- | --- | --- |
| Give the status, answer questions | `doc.state.*`, `doc.usage.*`, the builder's, tester's, lander's and deploy's documents | The fields of hgl-ai#3888; `req.forge.find` | The first version, side by side |
| Turn directions into tasks and rules | `req.forge.write`, `req.rules.set` with its thread | The gate and its table | The first version; rules on a tap |
| Bring questions in a short form | The card's fields (hgl-ai#3859) | The limit on length (hgl-ai#2397, package B23) | The limit is in force: then no one has to shorten |
| Decide the controller's escalations | `note.escalate` to the controller | A controller's turn (hgl-ai#3642) and its way on to the deputy | Side by side shows it |
| Settle small design and naming points | Notes, threads | A mark "decided for you", and a list of them | The owner widens that act |
| Watch builds, hosts and accounts, act on faults | `doc.usage.account`, the `again` requests, `req.bridge.run` | Unit **watcher**, whose `evt.watcher.stall` is a contract only so far. The load of a machine and whether a service runs (hgl-ai#3888); `wakes`; a stall for an account near its end | Stage `instead`, row by row |
| Accounts and pace | The accounts and the mix in the rules | Nothing. A login still needs a person to sign in | The owner widens that act |
| Update the fleet's own programs | **deploy** rolls by rule; `req.deploy.roll` | Nothing | The owner widens that act |
| Releases | The card of unit **release**: a release with every proof there goes out by itself | The unit itself. Where a yes is needed, a tap with the passkey | A decision of its own |
| Overrides | `req.<unit>.override`, the operator's alone | On purpose: no right for a role | A decision of its own, the last one |
| Work on the host itself | **install**'s scripts | On purpose: needs sudo | It stays with a person |

**"High enough", measured for each act and not for the whole:**

- **An act with a card measures itself.** When the last 20 cards of an act were all taken
  unchanged, and none was undone within a week, the page offers beside that row: "Let it do
  this by itself?" The owner taps, or not. One bad act, and a tap takes it back. What always
  waits for a tap is never offered.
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
| The hub is away while the owner talks in the terminal | The session goes on, and the words are sent when the hub is back. |
| The hub is lost | Rules and decisions are on the forge. The threads come from the hub's backup. |

## New in the contracts

| File | Change |
| --- | --- |
| `owner/doc.owner.thread.v1` | The fields above, each optional |
| `state/doc.state.day.v1` | New |
| `owner/req.owner.find.v1` | New, in two forms: a search; and a thread with a place in it, for the messages around it. Asked by console, slack, the operator's command line and a bridge for its roles |
| `owner/evt.owner.decided.v1` | New: a decision, with its id, its issue or none, the owner's message, the line and who wrote it, and what it replaces; or its correction, by that id. **forge adaptor** records it. An answer to a question keeps `evt.owner.answer` |
| `owner/req.owner.answer.v1` | `model`; the passkey session and a new touch, from the page only; accept or decline a proposal; an act by a plain button; correct or strike a decision; a message for the record only, the owner's or the operator's, which sends no note |
| `roles/evt.roles.proposed.v1` | New: the act, its request, its sentence, and the note that started the turn, which only the bridge writes. A question passed on has the seat and the message in place of a request, a decision the line and the message |
| `roles/evt.roles.question.v1` | On a message: `links`, `unknown`; that it is for the thread only; the note that started the turn, which only the bridge writes. A message may name a `c-` thread (hgl-ai#3867) |
| `roles/note.said.v1`, `roles/note.wake.v1` | `model`; new |
| `rules/doc.rules.v2` | New sections, each optional: `deputy` (its name, its models, its limits), `powers`, `ways`, `wakes` |
| `rules/req.rules.set.v1` | `tapped`, optional: the owner tapped for this change. Taken from **owner** only |
| `forge/req.forge.find.v1` | New. A bridge for its roles |
| `hub.toml` of rules, forge, lander, deploy, builder, tester, bridge | Unit **owner** may send the requests of the table. `console` and `slack` lose the three above |
| `hub.toml` of notifier | It may send the deputy a note. Comes with `wakes` |
| `evt.bridge.turn.v2`, `evt.bridge.seat.v1`, `cmd.bridge.status.v1`, `doc.state.seat.v2`, `doc.state.host.v2`, `doc.usage.seat.v1`, `doc.usage.cost.v1` | `deputy` in each list of roles. Their readers are rolled before its first turn |

## Order of the work

Each line is one or more changes of one unit, and `main` works after each. The sign-in and
the question cards came first and are there (hgl-ai#3825, point 8;
[console](../../units/console/README.md#sign-in)).

1. **contracts, owner, state:** the new fields of a thread with its event for a decision, the
   lines of a day, `find`.
   Before the list of threads is built.
2. **console:** the list of threads with its search.
3. **contracts, bridge, roles:** the deputy in the lists of roles, the three requests that
   the bridge refuses it, and the further documents that the bridge reads for it. Then its
   turn for a thread, with the model of the message (with hgl-ai#3867).
4. **console:** the chat, with the menu of models. It answers, and changes nothing yet.
5. **contracts, rules, forge adaptor, owner, bridge, roles:** the table and the gate, with
   the note's id in a proposal, and **owner** as a sender that **rules** knows, with `tapped`.
   From here on the forge adaptor writes each decision on its issue. Until then the operator
   does, as today.
6. **console:** the card with its tap. **This is the first version.**
7. The terminal's words, after a message with both typed and pasted text is tried in the
   owner's terminal, and the old decisions. Both need step 1 only, so they can come earlier.
   Then `req.forge.find`.
8. `ways` and their page. Then `wakes`, stage by stage, with the right of
   **notifier** to send the deputy a note. Then the acts, one at a time.

## On the other pages

A card of page 3 has it in a row of its own, "With the chat", which holds once the chat is
built.

- **[Page 2](2-architecture.md#seats-and-workers):** the deputy among the control seats; the
  rule that its turns keep no session; where **owner**'s job grows; and the owner's
  preferences, which move from the layers to `ways`.
- **[Page 3](3-contracts.md#owner):** the cards **rules**, **state**, **forge adaptor**,
  **owner**, **notifier**, **console and slack**, **bridge** and **roles**, and "Who may ask
  what".
- **[Page 4](4-workflows.md#15-the-owner-asks-in-the-chat):** workflow 15, and the owner's way
  into workflow 8.
- **[Page 7](7-from-design.md#the-chat):** the two features of `design/` that the chat
  draws again, and the lines that hold.
