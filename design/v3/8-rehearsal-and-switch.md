# 8. v3's hub and the switch

Status: the designer's design, 2026-12-18 (hgl-ai#2413), with the architect's read of it
(hgl-ai#2417, reviews 10819, 10843 and 10861) and the answers to the reviewer's (reviews
10827, 10847 and 10860). It rests on three decisions of the owner of the same day: v3 is
built as a stack beside v2, it is built as fast as the fleet can, and its code is moved
from v2 and not written again (hgl-ai#2379). Four choices on this page were the owner's.
The owner decided them on 2026-12-18 (hgl-ai#2413, comment 85220), and they are
[at the end](#the-owners-decisions).

Two later decisions of the owner changed this page's text, both on 2026-12-19. v3 has no
standing seats for the working roles: a worker is bound to its task
([page 2](2-architecture.md#seats-and-workers), hgl-ai#2445), and the page is written in
that model (hgl-ai#2446). And the pilot has another host (hgl-ai#2434, comment 87190), in
place of the one of hgl-ai#2413, comment 85424: one that leaves v2 completely. Neither
changes one of the four choices. v2 keeps its seats until it goes, so what this page says
of a seat of v2 is said of a standing seat.

A third, of 2026-12-20, took the rehearsal out of this page (hgl-ai#2636).
A roll has release tests and an automatic way back (V11, [page 2](2-architecture.md)).
The way back acts only when a new version fails its health check.
Two units that misunderstand each other while both look healthy show it in live work, and a person rolls back with one command.

The pages before this one leave two things open: where v3's hub runs while v2 serves the fleet, and how the fleet moves from
v2 to v3. This page settles them. "v2" is the system that runs today.

The switch below is a plan. Before a hold, check the proposed carry steps and forge writes
against [the unit cards](3-contracts.md). The current coordinator serves `step assign`,
`review`, `land` and `closed`, with neither `--carried` nor `unblock`. The forge adaptor
serves issue, comment, label and dependency writes, with no operator review-thread command.
For a marked task the chain must account for every writing family before release. Keep the
hold and the record of the mark until that is possible.

## v3's hub

v3 never uses v2's streams, buckets or identities (hgl-ai#2379, section 3). Two places
could give it a hub of its own.

| | A second server | An account on v2's server |
| --- | --- | --- |
| What it is | One more `nats-server` on the hub host: its own port, data directory, service and credentials. | A new account in the configuration of the server that v2 uses. |
| What it changes in v2 | Nothing. | v2's install writes that configuration whole (`render_conf`, `render_accounts`), so v2's code must learn of v3's account. |
| A fault or a restart in one stack | A crash or a restart does not reach the other. The two share the host's disk: v3's server has a storage limit of its own, and a disk that v2 fills still stops both. | A restart for v3 stops v2's fleet. A full disk stops both. |
| The way back | Stop the service. | Remove the account, by another change to v2. |
| Cost | One more process and one more port on the hub host. | None on the host. |

**Decided: a second server** (the owner, 2026-12-18). v2 is frozen but for stalls, and the
second column needs a change to it. The server's configuration is made from the contracts'
`hub.toml` files by the kit's layout code, the same code that makes the kit's
hub for tests. The install unit writes it and starts the service. That is one root step on the
hub host, in the install unit's one reviewed script.

### v3 beside v2 on a host

- **Its own prefix and its own root.** v3's programs, settings, state and trees are under a
  directory of their own. Nothing of v3 is written under v2's.
- **The command.** Both stacks have a command named `hgl-ai`. v3's is installed under
  that name in a directory of v3's own, which is on no user's path. Until the switch the
  shared path has it as `hgl-ai3`, a link to it, and v2 keeps the name there. Inside a v3
  turn the role puts v3's directory first, so an agent types `hgl-ai` and the skills need
  no second name. At the switch the shared name goes to v3 and v2's becomes `hgl-ai2`.
- **Services.** v3's services are installed and stopped. The seats of a host are served by
  one stack, never both. The services that serve no seat can run for both stacks on one
  host, as on the hub host in the pilot: each speaks only to its own hub.
- **The skills.** v2 installs its skill as `hgl-ai` in each vendor's directory of the seat
  user's home (`crates/install/src/skill.rs`). In v3 only the implementor may build and
  test its change with Cargo in its turn. All seats on a host read the same directory
  and change stack together. v3's skills are written there when v3's bridge starts
  on the host, and v2's are written back on a return. A v3 service that serves no seat
  writes none: on the hub host in the pilot v2's seats keep v2's skills. The pilot's host
  is no host of both stacks: it leaves v2 completely before v3 is installed on it, both in
  the pilot's step 3 (the owner, 2026-12-19, hgl-ai#2434), so no user of it is shared and
  only v3's skills are written there.
- **The version of a stopped host.** Deploy rolls only hosts that run. A stopped host is
  brought to a named release set by the install unit.

## The switch

Three facts shape it.

1. **v3 speaks only its own contracts, on its own hub.** So no v3 unit can serve beside a
   v2 service, and the fleet cannot move role by role.
2. **The forge is the record for both stacks:** issues, pull requests, comments, reviews,
   labels and branches. v3 builds its picture from it. What only v2's hub holds is short of
   life: notes not yet delivered, holds, build records, the landing queue, open threads.
3. **v2 can let go of part of the fleet by its settings.** A hold covers named seats or a
   host (`Hold` in `crates/proto/src/dispatch_hold.rs`), and v2 serves the repositories
   that its settings list (`repos`, as in `examples/hgl-github.toml`). So one repository
   can go first, with seats of v2 or, as the pilot has it, with a host on which v2 has
   none. Two things go with that. A hold that names no seat
   leaves the controller out (`Hold::covers`), and v2 lands nothing while a hold covers
   its controller (`crates/gh/src/land/check.rs`). And the forge binds a repository to a
   stack as well: its webhook, and the protection of its `main`, which names v2's lander
   and v2's `gate` status (`forge.repositories` in the same example).

### What must be true first

- Every unit's done test has passed on `main`.
- v3 is installed on every host but the pilot's, stopped, and its hub runs. The pilot's
  host builds for v2 until the pilot's step 3. It leaves v2 there, v3 is installed on it
  then, and that step checks that v3 is installed there and stopped.
- **Every repository that the fleet serves has v3's two recipe files.** v2 keeps one recipe
  for each repository, with build and test steps together. The one in force is the
  revision on v2's hub. `hgl-ai --json build recipe show REPO` gives its number and its
  text from one read (`crates/hgl-ai/src/cmd/build.rs`). `hgl-ai build recipe export`
  gives the text alone, and a number that is read apart can be a later revision's. A file
  under `recipes/` of hgl-ai can be a draft or be missing: v2's example lists ten
  repositories, and `recipes/` has six files. v3's builder reads `recipe.toml` and its
  tester `tests.toml`, from the repository itself. To v3 a repository with no `units/`
  directory is one unit, and the two files are at its root. A converter makes them from
  the text of that read. For a repository that has no recipe on v2's hub they are written
  by hand. The task lists every served repository with the number of the revision that
  its files came from. They are landed in each repository through v2, which ignores them.
- **The list is compared with v2's hub when a repository leaves v2.** v2 lands for days
  after the files are made, and its lander activates a recipe that a landing changed. A
  step that v2 gained since would be a test that v3 does not run. So at the pilot's step
  2 for the pilot repository, and before the switch's step 1 for every other, each
  revision in force is read again by the same command, and its number is compared with
  the list's. Where one has moved, the repository's files are converted again from the
  text of that same read and landed, and the move does not start before that. From the
  comparison on, a pull request that
  changes that repository's recipe in v2 gets the label `hold`, and it waits for v3. v2's
  land check refuses that label in every repository, whatever its settings
  (`BLOCK_LABELS`, `crates/gh/src/land/check.rs`). The label is made first in a
  repository that lacks it. The comparison is made once more when the last landing of v2
  is over. Where a revision has moved all the same, by a hand, the files are converted
  again and merged by the owner's hand before v2 stops.
- **A step that the tester cannot run from the artifacts is settled by hand first.** The
  converter sorts whole steps (hgl-ai#2427). In v3 the builder packs all that a test
  needs, and the tester runs it from the artifacts, without the source and on a host that
  need not be the builder's ([page 5](5-build-and-change.md)). The task of each
  repository places every step of its recipe, and for each step that reads the source or
  the build's directory it says what the builder packs. The pilot repository's recipe in
  force has five steps, the same today as `recipes/hgl_jetbrains_plugin.toml`. `compiler`
  builds. `parser-fixtures` makes the parser's test data again by a script of the source
  and asks git whether it changed. `verifier-integration` asks the checkout's Gradle
  wrapper about the build's own settings. It is written as a Python unit test of the
  build's scripts, and it runs no program of the unit. Both read the source and run
  nothing that the build made. [Page 5](5-build-and-change.md) makes build steps of the
  checks, which "read the source and run nothing", and the builder "runs no test"
  ([page 3](3-contracts.md), builder). This page reads both as nothing that was built. So
  both are build steps as they stand, run in the builder's tree, which is a checkout. The
  other two do not fit. `gradle` compiles, tests and packs in one command, and finds its
  compiler by a path in the build's directory. It becomes a build step, which packs the
  test programs and the compiler that they need, and a test step, which reads both from
  the artifacts. `documentation-fixture` runs that compiler and compares the result with
  files of the source. It becomes a test step, and the builder packs the compiler, the
  script and those files for it. For the pilot repository this is proven before the
  pilot: a `ready` build on v3's builder, and its release tests on a tester that does not
  have the build's directory.
- **Every account has its login for v3.** An account of v3 is one login, with a row of its
  own in the rules document ([page 2](2-architecture.md#an-account-is-a-login)). Each
  account that v3 will bind a worker or place a control seat on has its login set up on
  its host, under v3's own root, and signed in (`hgl-ai install login`, which ends when
  the login is signed in). It is a new login of the same account with the vendor: v2's
  login of that account stays v2's, under v2's root. So a login that is not signed in is
  found before the switch, and not in it. Two cases are apart.
  - **A runtime whose CLI keeps its login only in the default place.** Its adaptor
    declares that it cannot keep a login in a directory of its own (page 2, the same part,
    point 3). Under the user of v2's seat that default place is v2's login, so a login for
    v3 there would be one state for both stacks, whatever root v3 has. Such an account's
    login for v3 is set up under another user of the host, made for v3 (`--user`), as page
    2 has it for a further account of such a runtime (point 6). v2's user is not touched,
    and the account's row names the new user, at the switch and after it. That user's home
    is read by no seat of v2. v3's skills are written there when v3's bridge starts on the
    host, as in the home that the stacks share ("v3 beside v2 on a host").
  - **The pilot's host.** Its logins are set up and signed in at the pilot's step 3, when
    the host has left v2 and v3 is installed on it. A login that was made there before
    would be on a host of v2's and would not outlive the host's new set-up.
- **The rules document is filled from v2:** holds, the account order, the schedules, the
  controller's text and the caps. v2's seats give v3 no seat for work. They give three
  things. Each account with a vendor that a seat of v2 runs under on a host is an account
  of v3, by its login for v3 there, with its host, the user of that login, its runtime and
  its plan. The capabilities of v2's work seats are the model mix:
  for each role and class of task the models that take the work, and the accounts that
  offer each. And v2's controller, triage, architect and designer seats are the control
  seats, each with its account and its model. v2 has neither of v3's two counts, so the
  command makes them from what v2 has. An account's limit is the number of seats that v2
  has on that account on that host, a control seat among them, since a control seat
  counts in the limit of its account. Each model’s limit on that account counts the seats
  of that model there. N is the sum of v2’s caps of work for its repositories, each of
  which stays a row of its own beside it. So on its first day v3 has no more in hand than
    v2 had, and either is one row to change. A hold of v2 that names a work seat has no seat
  to cover in v3. It is not carried: the command prints it, and the operator sets what
  stands for it. One command of the rules unit reads all of this from v2 and writes one
  revision, which the owner can read in the rules log.

  A row that names an account is written only when the bridge of the account's host has
  reported its login (`evt.bridge.account`, hgl-ai#2433), and v3's bridge runs on no host
  that v2 serves. So the command is run before the pilot for the rows that name no
  account, and the operator then sets N to one, for the pilot (`hgl-ai rules set`). The
  rows of the pilot's accounts are written at the pilot's step 5, and those
  of every other account at the switch's step 7, each when the host's bridge has started
  under a hold. The coordinator binds nothing on an account that has no row, so until then
  a host that v2 serves needs no hold of v3's.

### Who writes on the forge

The pilot's start, the switch and the way back write on the forge's record: a label, a
comment, a list on the switch's issue, a wait, a pull request and a blocking thread.
[Page 3](3-contracts.md) leaves every write through the forge's API to the forge adaptor.
So for such a write the script calls no API of the forge and holds no credential. Each
is one run of a command of the forge adaptor's own group, `hgl-ai forge write`, and a
write of the operator's own is the same command. The command has two ways, and it picks
one itself: it asks the forge adaptor's service whether that service serves the
repository.

- **Where the service serves the repository, the service writes.** It serves one whose
  webhooks go to it to be served. That begins for the throwaway repository and for the
  pilot's when their webhooks move (the pilot's steps 1 and 4), and for every other in
  the switch's step 7, when v3's services have started. It ends for all of them when
  v3's services stop on the way back. The command sends `req.forge.write`. That request
  is for a write that records no event, and these record none. As agreed it takes a
  bridge and the release unit as senders, and it opens an issue, comments and labels. It
  gains the operator's command line as a sender, and four writes: a pull request opened
  from a pushed branch, a blocking thread opened on a pull request, that thread
  resolved or opened again, and a wait of one issue on another, put or taken off. The
  adaptor does the four for the operator's command line alone. The hub lets a bridge send
  the same request, so the adaptor reads the sender from the envelope, which the hub
  proves, and refuses the four from any other: a role could otherwise resolve the thread
  that keeps a marked task from landing. For the operator's command line it resolves only
  a thread that such a request opened, and the request names that thread by the key of
  its opening. It refuses the operator any other thread. Such a thread is the owner's to
  resolve, from a face that proved who the owner is (console, slack), and not by the
  operator's relay: the adaptor could not tell that from the operator alone. It is a
  request of the faces and none of these four, and page 3 gains it with the lines of
  hgl-ai#2420. A seat resolves none: in v3 a seat opens no thread, and its finding is in
  its receipt. Past a thread that the owner does not resolve the way is the lander's
  `merge`, which leaves an override's record. This is narrower than v2's rule, by which
  the controller resolves any thread (`may_resolve`, `crates/gh/src/thread_resolve.rs`).
  The architect decided it (hgl-ai#2417, review 10906). A resolving also names the head
  that it is for and the conversation that it covers, as the command read both from the
  adaptor's list of the threads (below). It holds for that head and that conversation
  alone, as v2's does: after a push, or after a comment that was added or changed, the
  thread counts again. For the operator the conversation is the opening comment alone.
  Where the thread has another comment, the adaptor refuses the operator's resolving:
  somebody asked a question there, and to resolve that thread is then the owner's, as for
  one that the operator did not open. An opening again only puts the block back, so the
  adaptor never refuses it to the operator on a thread that the operator's command line
  opened. The wait needs no such limit, since taking one off clears no `blocked`. v2's
  code has the pull request and the resolving
  (`open_pull_request` and `resolve_review_thread`, `crates/forge/src/forge/write.rs`),
  and they move with the adaptor's other writes. It opens no thread, the first time or
  again, and a wait it only reads (`intake_dependencies`,
  `crates/forge/src/forge/forgejo.rs`), so those are written. The adaptor makes each
  write once, by its key, with its own account, and its card holds for each: a label that
  lowers a risk tier is written only at the owner's word. So the operator gains no
  account on the forge, and its surface stays the one command.

  **The reply is the acknowledgement of a write.** Where a step waits for a write, the
  script waits for the reply to its own request, which names that request. The adaptor
  answers such a request with the result of the write, and only when the write is done
  and checked. It does not answer "accepted" first. A pull request and a thread are on
  the forge, and the adaptor answers when it has read them there. For a blocking thread
  it answers only when it has also published the fact that counts the thread
  (`evt.forge.review`). The fact is not the acknowledgement. It has one count, of the
  blocking threads of a pull request at a head, and another thread at that head gives the
  same count.

  **A resolving and an opening again change nothing on the forge.** The forge cannot be
  asked what is resolved. So v2's adaptor keeps that in a record of its own for each
  thread (`crates/forge/src/forge/forgejo/findings.rs`), and its resolving writes that
  record and nothing on the forge (`resolve_review_thread`,
  `crates/forge/src/forge/forgejo/write.rs`). The reply that v2's command posts first is
  a write of its own, and the operator's resolving posts none. That code moves with the
  adaptor. So for these two the adaptor has no write to read back there. It commits the
  record and reads it again as committed. Then it checks the record against the forge as
  the forge then is: the thread is there, the pull request stands at the head that the
  request named, and the conversation is the one that the request named. v2's resolving
  checks the head and the conversation on both sides of its write in the same way. Then
  the adaptor publishes the count that follows (`evt.forge.review`), and it replies only
  after that. Where the head or the conversation has moved, the thread counts as open, as
  it does after any push or new comment, and the reply says so and names what moved. An
  opening again names no head. For it the adaptor commits the record, checks that the
  thread is there, reads the head that the pull request stands at, and publishes the
  count at that head before it replies. A resolving that the owner asks from a face is
  checked and published in the same way before its reply. What it leaves on the thread is
  page 3's to say with that request.

  **The adaptor's record of a thread is a document of its own, with a contract** (the
  architect, review 10906), `doc.forge.thread.<id>`. It has the thread and its pull
  request, and the thread's comments as the adaptor last read them, each by its number
  and the time of its last change. It has what is resolved: the head, the last comment
  that the resolving covers, the version of the conversation up to that comment, and a
  disposition where the resolving left one on the thread. For a thread that the
  operator's command line opened it has the key of the opening, and the key of each
  resolving and opening again that the adaptor took from it, in their order, each with
  what was asked under it and what the adaptor answered. The adaptor writes the document
  when it first reads the thread, and again at each event of the forge that touches the
  thread or moves the head. So a thread that a push or a comment opened again shows as
  open there.
  A command of the adaptor's lists the documents (`hgl-ai forge threads`), as other
  commands read a unit's documents, and no script reads a bucket for them. Where the
  service does not serve the repository, the command reads the threads from the forge
  itself, with v2's account, as the second way below writes. It then shows no state for
  them: v2's is on v2's hub.

  v2 opens no thread, so an opening has no record there. The adaptor writes one under the
  request's key before it opens the thread, with a secret of its own, and binds it to the
  thread when the thread is there. The thread's first comment has a line that is made
  from that secret, as a reply of v2's has. So an opening that broke off half way is
  found again and not made twice, the adaptor knows the threads that the operator's
  command line may resolve, and nobody without the record can write a text that passes
  for one.

  **Each write has a key of its own.** A key names one write: the step, the operation,
  and what the write is made on. The switch's step 7 can ask two writes for one task, a
  pull request and the thread on it. They have two keys: one for the opening of the
  task's pull request, and one for the opening of the thread on it. A second run of a
  step asks under the same keys, and each request is answered with what was done under
  its own key. In every later request the key of a thread's opening is the thread's name.
  There it is a reference, and not that request's key. A request under the opening's own
  key is a second run of the opening, whatever came after it. It opens nothing again. It
  is answered with the thread that was opened under it, and with what that thread then
  is, resolved or not. For a resolved one no count comes before that answer. A resolving
  and an opening again are writes of their own. The command makes a new key for each act
  of the operator, also for a second resolving at one head. It prints the key before it
  asks, and a run that is given the key asks again under it. So a resolving that follows
  an opening again is done, and is not answered with the result of the first resolving.

  **The thread's document keeps every key that the adaptor took for such an act, in the
  order in which they came.** These are keys of `req.forge.write`. The owner's resolving
  from a face is another request and writes none here. Beside each key the document has
  what was asked under it, which is the act and for a resolving the head and the
  conversation, and what the adaptor answered. The key and what was asked go in by one
  write.

  **A resolving's key says what the resolving is for, and which key it follows.** These
  are the head and the conversation that the resolving names, and the last key of the
  thread's document, all three as the command read them in the adaptor's list of the
  threads when it made the key. The key carries the three itself. What the command prints
  for a resolving is enough to ask again: a run that is given it reads none of the three
  again, and asks with what the first run read. The adaptor can tell from the key whether
  a request names what the key was made for. It refuses one that does not, and writes no
  key for it. How a key carries the three within its form, and what the command prints
  with it, is the contract task's. So a resolving that is run again is for the head and
  the conversation that the operator's first run read, whether the first request arrived
  or not, and for no other. After a push, or after a change of the opening comment, the
  adaptor takes it as any resolving for that head and conversation and checks it against
  the forge as above: the thread counts as open, and the reply names what moved. The
  record then has the resolving for the old head and conversation, as after a first run
  that a push overtook, and it counts only where both stand again. After a new comment
  the thread counts as open too. Under a key that the document does not have, the adaptor
  refuses the resolving, as it refuses every resolving of the operator's on such a
  thread, and a second run of a resolving that was done is answered with the thread as
  open. The operator reads the thread as it then is. It resolves by a new act, with a new
  key, or it opens the thread again where the block is to stay whatever comes back.

  Under a key that the document does not have, the adaptor takes a resolving only where
  the key that it follows is still the document's last. Where another came after, the
  adaptor refuses the request and writes no key: an act came between that this resolving
  did not know of. The operator cannot tell a request that was lost from a reply that was
  lost, and the key covers the first with what it carries: the key that it follows, for
  an act that came between, and the head and the conversation, for a push or a change
  that left no key. A resolving that arrives late, or that never arrived and is run
  again, resolves nothing once the thread was opened again. An opening again needs no
  such check. It only puts the block back, and the adaptor takes a new one whatever came
  before it. So an opening again that arrives late can put the block back after a later
  resolving. That errs to the safe side. No run waits for its reply by then, so the
  operator sees it in the list of the threads, where the document has the key, and
  resolves again.

  The adaptor writes a key that it takes into the document, after the others, and then
  does what is asked. It writes the key also where the record already is what the request
  asks for, which is a resolving of what is resolved for the same head and conversation.
  It then changes nothing else of the record, and it checks, publishes and answers as
  above. An opening again always takes the resolving out of the record, also where the
  thread counts as open already, after a push or a comment. Left there, that resolving
  would count again when the comment is deleted or the head comes back. And the adaptor
  writes the key where it refuses the act itself, as it refuses the operator's resolving
  of a thread that has another comment. It then changes nothing else and publishes
  nothing.

  A request under the last key of the document is a second run of that act, and it alone
  writes no key. It is the act that stands beside the key. For a resolving the head and
  the conversation there are the ones that the key has, so a second run names what the
  first named, after a push or a change of the opening comment too. The adaptor does
  what the first run left undone. It checks and publishes again, since the first run can
  have broken off before the count, and answers with the state. Where the first run
  refused the act, it answers with the same refusal: the operator's next try is a new
  act, with a new key. A request under an earlier key of a resolving or an opening again
  is refused: that act is over, and another came after it. So a run that is given an old
  resolving's key after the thread was opened again resolves nothing. That holds as well
  where the old resolving found the thread resolved and changed nothing, and where it
  was refused.
- **Where the service does not serve it, the command writes itself, with v2's account.**
  That is every repository that is still v2's, and one that v3 only follows. Where no
  service answers, the command fails and writes nothing, unless the operator's option
  says that v3 is stopped: then it takes this way as well. It asks first with that option
  too: a service that answers decides, and the option counts only where none answers. v2
  has no unit that owns the API: its seats write on the forge with one account
  (`skill/SKILL.md`). The operator gives the command that account for the run. The
  command makes the write with the adaptor's own code for the forge and reads it back.
  That way asks no service, so it works while v2's services or v3's are stopped. It keeps
  nothing of the account, and v3 has no credential of v2's. This way of the command is
  what the forge adaptor knows of v2, as the rules unit has a command that reads v2's
  settings, and it goes when v2 does. What is written so reaches v3 when its forge
  adaptor reads every open issue and pull request (the switch's step 7).

**No step reads a comment to decide.** On the forge a comment that the adaptor writes for
the operator looks like one that a role asked for, and one that is written with v2's
account looks like any seat's. So where the operator gives a tree up by name, what counts
is the operator's own act, which is the request on the hub or the run of the script's
step, and the comment is its record.

**The forge's configuration is not among these writes.** A repository's webhooks, the
protection of its `main` and the labels that it defines are install's, applied with the
owner's rights ([page 3](3-contracts.md), install), on the way to v3 and on the way back.
v2's settings define a repository's labels in the same way (`forge.labels` and each
repository's `labels`, `examples/hgl-github.toml`). So where this page has a label made
first, install makes it. A push is git's.

Page 3 has none of this yet. Its lines are listed on hgl-ai#2420: the sender and the four
writes of `req.forge.write`, the one thread that it resolves for the operator, the
owner's request from a face for any other thread, its keys, its reply and what the
adaptor checks before one, the document of a thread with the command that lists it, and
the command with its second way.

### Step 1: the pilot

The earlier plan had a day in which v3 decides, sends nothing, and its decisions are
compared with v2's. It is given up. v3's coordinator decides from v3's events, and the
roles and the builders of v2 publish none of them. A comparison would need a translator
from v2's messages to v3's contracts: new code, written for one day.

In its place v3 serves real work, small (the owner, 2026-12-18):

- **One real small repository, and one task at a time.** The repository is
  `hgl_jetbrains_plugin` (the owner, hgl-ai#2413, comment 85311). It leaves v2's list when
  the pilot starts, and its work goes on under v2 until then. The owner's choice was "one
  real small repository and two seats" (comment 85220), which this page read as an
  implementor and a reviewer. Since 2026-12-19 v3 has no standing seat for either
  (hgl-ai#2445), so the pilot has their measure in its rules document:
  N is one, and the task's implementor and its reviewer are workers, which the
  coordinator binds on the accounts of the pilot's host. N counts tasks, and a limit
  counts workers (hgl-ai#2452). The owner named the pilot's host as well: first in comment
  85424, and on 2026-12-19 another in its place, which is the pilot's host (hgl-ai#2434,
  comment 87190).
- **The pilot's workers run on one host, which leaves v2 completely.** The host serves v2
  as a builder only, and v2 has no seat on it. v2's builder there is dropped and the host
  is set up again for v3 alone (the owner, 2026-12-19, hgl-ai#2434). It leaves when the
  pilot is ready to install, and builds for v2 until then. So v2 lets
  go of no seat, and no user of the host serves both stacks. The host first named stays
  whole in v2 until the switch.
- **The pilot's other roles are control seats of v3's own.** What no rule fits goes to the
  controller seat, triage labels a new issue, and some changes need the architect
  ([page 4](4-workflows.md), workflow 1). v2's controller and triage cannot serve the
  pilot's repository: a seat is served by one stack. So v3's rules document has its
  controller, its triage and its architect seat on accounts of the pilot's host. Those
  accounts are logins of the fleet's accounts with the vendors, set up on that host for
  v3, and each is a row with its limit. They offer models of two families at least, so
  that a task's reviewer is of a family that wrote none of the task. A limit leaves room
  for the workers of one task beside the control seats on its account. For the pilot's
  days v2 has one Mac builder less: from the day the host leaves, its macOS gates and
  release suites run on its other Mac builders.
- **It builds and tests on Linux.** Every step of the pilot repository's recipe is for
  Linux, and the host that the owner named is a Mac. So the pilot's builder and tester
  run on a Linux host, as services that serve no seat. A role's build goes to the builder
  of its own host unless the role names another platform
  ([page 5](5-build-and-change.md)). The role reads the OS and processor pairs in
  `unit.toml` and chooses the host’s pair if listed, otherwise the first one.
  It checks the recipe for the requested work.
  The builder there builds the pushed head in a tree of its own.
  The pilot is the first time that v3’s bridge, roles and seat adaptors run
  together on a Mac, and deploy's roll on the pilot's host is its first on one.
- **v3 serves the work end to end,** with real models: its own bridge, roles, builder, tester,
  lander and deploy.
- **The pilot is over when five tasks have landed with no override and no step by hand.**
  Among them: one that was sent back, one question to the owner answered in the console,
  and one stall that the watcher reported. In the same days deploy rolls one v3 unit on
  the pilot's host.
- **A fault found in the pilot is fixed in its unit,** by v2's fleet, as every v3 change
  is. So the fix lands in hgl-ai through v2's lander, which publishes nothing on v3's
  hub. For the pilot's days v3 follows hgl-ai and does not serve it. That is one line of
  the root-owned landing settings, which says that the repository is followed. The lander
  and the coordinator read it. The forge adaptor reads just `followed` from that file.
  It takes the repository’s webhooks as well. The coordinator starts no task there. The
  lander has no right on that `main`, and records each merge to it as
  `evt.lander.landed` with `followed` set, as it records
  a merge by the owner's own hand ([page 4](4-workflows.md), workflow 5). No contract of
  v3 names v2. In a followed repository the forge adaptor writes no event's record: no
  landing, no build result and no verdict. What it would write there is text that the other
  fleet reads, and that fleet has closed the issue and removed the branch. One write
  stays: a `req.forge.write` that opens an issue, which is how a fault that v3 finds in
  one of its own units reaches the fleet that serves the repository. From the lander's
  event workflow 6 runs with no hand: the builder builds the artifact of each unit that
  the merge touched, the tester runs its release tests, and deploy
  rolls. That build and those tests are the first proof in v3, as they are after an
  override. By their cards the lander owns `main` of every repository and the forge
  adaptor records each event. A followed repository is the one case apart for both, for
  the pilot's days, and the owner takes the line out at the switch.

**The pilot starts in this order.** Each step is checked before the next.

1. **The hand-over is proven on a throwaway repository.** It is put on v2's list and
   given one task. Then it is taken off the list and its routing is moved, as steps 3 and
   4 have it for a repository. No host moves yet. v2 must then do nothing for a new issue
   there, and v3's forge adaptor must publish it. That v2 lets go of a repository by its
   settings is read from its code and not yet run. This runs it before the plugin moves.
2. **Two scopes are drained:** the repository's work, on every host, and v2's builds on
   the pilot's host. So from this step v2 assigns no task of the pilot repository, on any
   host, and gives the pilot's host no build: its builder is taken out of v2's pool. The
   host is still set up for v2, and v3 is not on it before step 3. A task of the
   repository that is in flight lands in v2, or its work is pushed and v3 takes it up as
   an open task, as at the switch. v3 takes up one at most: the pilot has one task at a
   time, and a second would be bound beside the first or wait with no worker. Where more
   are in flight, the operator names the one. The pilot's accounts offer few families. So
   the task is taken up only where four things hold. Its head has a commit beyond `main`:
   a carried step is for work that v2 wrote, and a head at `main` gets none (the switch's
   step 7). Its writers are known whole, as the
   switch's step 3 reads them, and they are its seat's one family: the pilot opens no
   thread for a marked task. The accounts offer the family that had it in v2, to work it
   on, and for each stage of review that the rules ask of it one that wrote none of it,
   with room in its limit beside the control seats. And where its seat of v2 was a control
   seat, the pilot has the seat of that role. Every other task lands in v2, and this step
   is not over before it has. One kind is apart: a task whose head has no commit beyond
   `main`, as the check of the tips below reads it. v2 wrote nothing of it, though a turn
   of v2 can have left a family in its ledger with no commit. Where it is not marked, it
   waits for no landing in v2, is not the one that v3 takes up, and gets no step. When the
   checks below hold it is an open task of the repository, and v3's rule starts it as any
   other, with a chain that starts at `main`. Where it is marked, it lands in v2, or the
   operator takes the mark off first, as the switch's step 7 has it. The task that v3
   takes up is listed with its head, the
   family and the role of its seat, and its writers, as the switch's step 3 lists one.
   v2 has no seat on the pilot's host, so no task of another
   repository is finished or moved for it. The step is over when six things hold. Each is
   read whole, and no read changes anything.
   - No turn runs on the host, and no turn of a task of the repository runs on any host.
     No build of the two scopes is queued or runs: its end would send one more note.
   - No note of such a task waits at any seat. The read is whole and to a fixed end: for
     each seat, the notes stream from the seat's acknowledged place
     (`hgl-ai note inbox-info SEAT`) to the last note that the hub had when the check
     began. `hgl-ai note peek` reads the same way and spends no delivery
     (`docs/protocol.md`), but it is not this check. It refuses a seat that a bridge
     serves unless it is forced, it prints ten notes unless it is told a number, it
     counts a note that it cannot read and does not print it, and it gives up after a
     second (`crates/hgl-ai/src/cmd/note.rs`, `crates/bus/src/lib.rs`). The script reads
     as `note peek` does (`Bus::peek`, `crates/bus/src/notes.rs`), and it links no crate
     of v2's: it is the install unit's, and code is moved and never linked (hgl-ai#2379).
     It reads v2's hub by the hub's own protocol, with a credential of v2's, and it
     writes nothing. Its task lists what it knows of v2: the streams, and the fields of a
     note, of an owner event and of a review thread's record. That part goes when v2
     does. The script adds the fixed end, by the stream's sequence, and it names each
     note that it could not read.
   - Every tree of the two scopes has its tip on the forge (the check of the switch's
     step 3).
   - v2 has let go of the repository's landings, by v2's own hand-over of a landing
     (`docs/install-profiles.md`, the lander service). An empty `hgl-ai land pending`
     does not show it: it leaves out an ask whose head has moved or whose pull request is
     closed, and a landing that was cut short (`recovery_pending`,
     `crates/gh/src/land/service.rs`). So each ask for the repository is finished or
     withdrawn. Its landing is off in every copy of v2's settings (`lander_serves`,
     `train`, `coordinator_lands`). Every program of v2 that lands is stopped while the
     check runs: the lander's service, the train, the coordinator's landing, and the
     operator's landing script, which takes no lease. They are started again after it for
     the other repositories. Then `hgl-ai doctor --landing-released REPO` must pass: no
     lease, no ask kept and no landing to recover. It refuses a repository that v2 does
     not list, so it is run before step 3. A note that comes during its read fails it,
     and it is run again.
   - The revision of the repository's recipe on v2's hub is the one that its two files
     came from ("What must be true first").
   - Read last: no question to the owner is open on a task of the repository, with v2's
     console at the end of the owner stream (the switch's step 4). v3's lander reads the
     questions of its own hub, so one that is open is answered in v2 first.
3. **The repository and the host leave v2.** The repository leaves v2's list. v2's builder
   on the host is dropped and the host is set up again for v3 alone: nothing of v2 stays
   on it. Then v3 is installed there and left stopped, and the logins of the pilot's
   accounts are set up there and signed in (`hgl-ai install login`): not before, since the
   host was v2's until now. This step checks both, as "What
   must be true first" has it for every other host, before the routing is checked (step 4)
   and before v3's bridge starts (step 5). v2 has no seat and no bridge there, so there is
   no hold to set and no bridge to stop.

   **The proof of `hgl-ai note wait` is run by now.** The way back rests on it: that the
   command takes what waits at a held seat of v2 whose bridge is stopped. This step was to
   run it on the host first named, and the pilot's host has no seat of v2. So the proof
   has a place of its own (hgl-ai#2446): two seats of v2 that are made for it on a host of
   v2, in a host file of their own, with a bridge that serves those two alone. No seat of
   the fleet is held for it and no bridge of the fleet stops. Before that bridge stops,
   one note is left to wait at one of the two, which is held, and the inbox of the other
   is left empty. With the bridge stopped, `hgl-ai note wait` is run at both with a
   time-out, as [the way back](#the-way-back) has it. At the empty seat it must end at its
   time-out. At the other it must give the note, also where the stopping bridge gave the
   note back with a delay, and the read of step 2 must then find no note at either. Then
   the two seats, their host file and that bridge are removed. That v2 runs a second
   bridge from a host file of its own is read from its install document (`--config`,
   `docs/install-profiles.md`) and not yet run. Where it does not, the proof is made at
   one bridge of the fleet, which is stopped for it in a quiet hour.
4. **The routing is checked before v3 starts.** Nothing of v2 still acts for the
   repository: the checks of step 2 are made once more, all but the doctor's, which needs
   the repository on v2's list. A tree of v2's for a task that v3 takes up stays on disk,
   as at the switch. The forge sends the repository's webhooks to v3's forge adaptor and
   no longer to v2's. The protection of its `main` names v3's lander and no status of
   v2's, and the lander's mark is there ([page 3](3-contracts.md), lander).
   Then v3's forge adaptor reads every open issue and pull request of the repository, as
   in the switch's step 7. A thread from before the move has had no event, and without
   that read it would have no document and would not count. After the read the review
   threads on the repository's open pull requests are listed on the switch's issue, as
   the switch's step 3 lists them: to v3 each is open.
5. **v3's bridge starts on the host,** with v3's skills, under a hold of that host, which
   is set first. It reports the host's logins (`evt.bridge.account`), and the rows that
   name them are written: the accounts with their limits, the account order, the model mix
   and the pilot's control seats ("What must be true first"). The task that step 2 left
   for v3, where there is one, gets its step then, from that step's list, as the switch's
   step 8 gives one. Nothing is in hand, so N's one place is free, and the coordinator
   checks the limits and the reviews against the rows that were just written. The task's
   note waits under the hold. Where the coordinator refuses the step, a row is wrong. The
   operator sets it and gives the step again, and the hold is not cleared before the step
   is taken: left to the rule, the task would go to an account of any family, with no
   chain. The operator clears the host's hold at its go. From then on the coordinator
   starts the pilot's tasks by rule, one at a time, and the carried task has N's one place
   until it lands. A task of step 2 that v2 wrote nothing of waits for no step, here or
   later: the rule starts it when that place is free.

### Step 2: the switch

At a time that the owner names, for every repository at once (the owner, 2026-12-18). The
pilot is live on v3 by then, so each step covers both stacks.

Before step 1 the script runs `hgl-ai install login` again for each login that will serve.

1. **Intake stops.** v2 holds its implementor and triage seats, by name. v3 has no
   implementor seat to name: it holds its implementors by their role, which one hold
   covers, and its triage seat. By rule its coordinator binds no worker that a hold
   covers, so it starts no task. The reviewers, the architect seats, the controllers and
   the landers go on. A change that is Ready is reviewed and lands, or gets findings and
   waits for v3.
2. **Hold.** When no review runs and no land ask is open on either stack
   (`hgl-ai land pending`), v2 holds every other seat and v3 holds the fleet, by one hold.
   v3's two holds of step 1 are cleared then: the hold of the fleet covers what they
   covered, and it alone is what step 8 clears.
   An ask that cannot finish is given up first, and its change waits for v3.
   v2's controller is held last, and by name: a
   hold that names no seat leaves it out, and v2 lands nothing once it is held. A
   landing of these two steps still sets workflow 6 going. So the step is over when no
   turn runs on any host, no ask is open, and deploy waits for nothing: no artifact
   build, no test and no roll is under way or still to come for a version
   that landed.
   For v2, "no ask is open" is checked by v2's hand-over of a landing, as at the pilot's
   step 2, for each repository and while v2 still lists it: every ask is finished or
   withdrawn, its landing is off in every copy of the settings, every program of v2 that
   lands is stopped, and `hgl-ai doctor --landing-released REPO` passes. Those programs
   stay stopped. The forge's protection moves in step 7 only after that. Then the recipes
   are compared once more ("What must be true first").
3. **Every tip is on the forge.** For each tree of both stacks, the commit that it stands
   at is read back from a ref on the forge, and the tree has no change that is not
   committed. A tree that fails is pushed: to its branch, or where the branch cannot take
   it to a ref of its own, named by host and tree, with the changes that were not
   committed in a commit of their own. Then it is read back again. A ref of its own is
   named in a comment on the task's issue, where the agent that takes the task up finds
   it. A tree that still fails is an exception, listed on the switch's issue by host and
   path. The switch does not wait for it, since v2's trees stay on disk. v2's removal
   does.

   The step also makes the list that steps 7 and 8 work from: each open task that has no
   decision in v3 and has a tree of its own in v2, or has no tree left and an open pull
   request or a branch on the forge with a commit beyond `main`. It is listed with the
   head that was read back, the
   family and the role of the seat of its newest hand-off, and its writers. The seat of v2
   is kept only to name that family, that role and the login that the seat runs under: v3
   has no such seat. A task that the pilot took up has a decision in v3 and is not listed.
   A review tree is not a task's own. A task with two trees of its own is listed once, and
   where two seats tie the operator names one. A closed task is not listed. A task with no
   tree left has no seat: the operator names its family, from its writers, and its
   account, and it is marked where it has more than one writer.

   **A task's writers are the whole set that v2's own land check goes by.** That is more
   than its trees record. v2 keeps a ledger for each pull request and for each task, which
   still names a family whose tree is gone. Its check takes the families of the pull
   request's ledger, of its tasks' ledgers and of those tasks' trees together (`bound`,
   `crates/gh/src/authors.rs`). The script reads the same records from v2's hub, as it
   reads the notes (the pilot's step 2), and whole, as v2 does: one record that cannot be
   read fails the read. A task is marked where the set has more than one family, or a
   family other than its seat's. Its families go in a comment on its issue, and it is
   listed on the switch's issue as an exception.

   **A head beyond `main` whose writers are not known is carried by no step.** That is a
   task whose head has a commit beyond `main` and whose set is empty or was not read
   whole: a ledger that names no task, or a record that cannot be read. A step for it
   would start a chain at a head that somebody wrote, with no family to keep from its
   review. It is listed with its head and no writer, as an exception, and is kept from
   every worker as a task with no head is (below). The way on is the operator's, and one
   of two. It finds the writers in v2's records of the task's turns, where v2's hub still
   has them, since that stream has an age limit (`TurnRecord`,
   `crates/proto/src/turns.rs`). It names them on the task's issue, and the task is then a
   marked one, whose thread says that its families were found by hand. Or it clears the
   task's `blocked` state with no step, and the rule gives the task out. The chain then
   has no start, the review is missing at every head, and the change lands only by the
   lander's `merge`, which leaves an override's record.

   **The step lists the review threads too.** Each review thread on an open pull request
   goes on the switch's issue with what v2's record has of it: no resolving, or one, and
   then its head and the last comment that it covers. Whether v2 would still count the
   thread as resolved is not worked out, since v2 judges that against the live
   conversation. The threads are read by the forge adaptor's command that lists them
   (`hgl-ai forge threads`, [Who writes on the forge](#who-writes-on-the-forge)), and
   v2's records from v2's hub, as the script reads the notes (the pilot's step 2). What
   v2 resolved is not carried into v3, and no request brings it over (the architect,
   hgl-ai#2417, review 10906). To v3 each listed thread is open, and the table below says
   who resolves one. The count is made at the pilot's end as well, for every repository,
   and more than a few go back to the architect before the switch.

   **A task with a tree of its own that is an exception has no head that was read back.**
   It is listed with none, and it goes to no worker: no pass of step 8 gives it a step.
   v3 would
   give it out by rule all the same, since to its coordinator a task that v2 claimed is a
   ready one (the table below). A label is no lock there, since a role can write one. So
   the script makes the task's issue wait on the switch's issue, in the form in which a
   change waits on the one before it ([page 5](5-build-and-change.md)), with a comment
   that names the tree, and reads the issue back. Each write is made as
   [Who writes on the forge](#who-writes-on-the-forge) has it: with v2's account for
   every repository but the pilot's, and by the forge adaptor's service there. From the
   read of step 7 on, v3's coordinator has the task as `blocked`, whatever its labels, on
   an issue that no landing closes. The switch's issue is hgl-ai's and the tasks are in
   every repository, so the form of the wait carries an issue of another repository.
   The plan needs a way to hold such a task until an explicit step. The landed coordinator
   reads a worker’s declared waits as [blocked tasks](../../contracts/README.md#what-a-blocked-task-waits-for).
   A closed issue alone cannot satisfy a wait for landing. The switch must keep the hold
   while the task waits on it. A marked task whose branch has
   no commit beyond `main` is kept the same way, since no pull request can be opened for
   its thread (step 7).

   The task stays so until the tree's work is pushed and read back, or the operator gives
   the tree up by name on the task's issue, as [When v2 goes](#when-v2-goes) has it. Then
   the operator gives the task's step, with the head that the forge has, and for a marked
   task only after its pull request and its thread (step 7). The step goes first, though
   the order stands against it. Release the hold only after the step is recorded.
   Clearing the hold first would let the rule give the task out before the step.
   The coordinator admits this step as it does every carried one (step 7).
   Where it refuses, the hold stays and the operator gives the step again when there is room.
   Where a tree is
   given up and the forge has no branch of the task, there is nothing to carry: the
   operator clears the hold, and the rule gives the task out.
4. **The owner's words are read now,** after the last turn has ended and not before the
   hold: a turn that still ran could ask a question. A question is on v2's list only when
   v2's console has folded its event into the thread's record: `hgl-ai ask` returns when
   the event is published, and the list reads the records (`crates/owner/src/lib.rs`). So
   a console that is stopped too soon leaves the last question on no list. v2's faces are
   stopped, so the owner answers nothing more there. Then the owner stream's end and the
   console's place on it are read from v2's hub, since v2 has no command for that. Where
   the console stopped short of the end, it is started, left until its place is the end,
   and stopped again, and both are read again. The lists are made only after a stop that
   left nothing to fold. One has each question that is open, with its change. The other
   has each answer that still waits for its seat. Such an answer must be on its task's
   issue, and it is written there where it is not: the worker that takes the task up in v3
   is given the issue with its thread, and is not the seat that asked.
5. **One set.** Deploy's set is the one that the pilot ended on, and each unit
   in it passed its release tests. Step 2 left deploy with nothing to do, and nothing lands under the hold,
   so the set does not move. The install unit brings every stopped host to it. So every
   host starts one set.
6. **Stop.** v2's services stop on every host, subject to the exception in [When v2 goes](#when-v2-goes).
7. **Start.** In this order:
   - The rules document takes what changed in v2 since it was filled: the command of
     "What must be true first", run again. It writes the rows that v2 changed. A row that
     the pilot changed in v3 as well is not written: the command prints both values, and
     the operator sets the row. What only v3 has stays: the pilot repository, which v2's
     list no longer has, and deploy's pins. What only the move made is not taken: v2's
     holds of steps 1 and 2. v3's own hold of the fleet, of step 2, stands through every
     revision of this step. N is a row that the pilot set, at one, so the command prints
     both values. The operator leaves it at one until step 8. The rows that name an
     account of a host that is new to v3 are not written yet ("What must be true first").
   - The forge sends every repository's webhooks to v3's forge adaptor, and the
     protection of each `main` names v3's lander, with its mark, as for the pilot. The
     owner takes the line that follows hgl-ai out of the landing settings.
   - The shared command name goes to v3. v3's services start, and v3's skills are written
     on each host where a bridge starts. Each bridge reports the logins of its host, and
          the command of the first point is run once more, for the rows that name them: the
     accounts with their limits, the account order, the model mix and the control seats. A
     login that is not reported, or not signed in, has no row, and the command names it.
     The control seats are rows that the pilot set, on accounts of the pilot's host. So
     the command prints both values for each, and the operator sets it: on the account
     that its role has in v2, or on the pilot's. A control seat keeps its name either way,
     and the designer's seat is added. So no note is moved: a note that waits is for the
     seat's name, and each topic of the seat is handed over when its next note comes
     ([page 2](2-architecture.md#the-handover)).
   - The forge adaptor reads every open issue and pull request again, and the state unit
     builds its picture from that.
   - The owner unit opens each open question of step 4 as a thread on its change, marked
     as carried from v2. Its card has no request for that: a thread comes from a role's
     question. The card gains one, which only the operator's command line may send, and
     which carries the question as v2 held it: its text, its options and its change. No
     worker has the task yet in v3, so the thread names the controller seat as its asker.
     Its answer goes there, and the controller seat passes it to the seat that then works
     the task: its implementor, under its name, `impl-<repo>#N`, or a control seat. Where
     none is bound yet, the answer waits for nobody: it is on the issue, as every answer
     is, and the issue is given to the worker that takes the task up. The
     fleet's hold is not cleared before the threads are there.
   - **Every carried task is put under a hold of its own.** A hold of v3 can cover one
     task, and by rule the coordinator binds no worker and gives out no task that a hold
     covers. So a task of step 3's list gets no step here. It has no decision and no
     worker, and takes no place of N or of a limit, until step 8 admits it. Each such hold
     names the switch as its reason, and the script sets and clears no other: a hold that
     the operator puts on a task later, as for a marked one below, is the operator's to
     clear. The script reads each hold back from the rules document. Without its hold the
     rule would give the task out when the fleet's hold is cleared, to an account of any
     family and with no chain. A task that step 3 keeps from every worker needs none: it
     is `blocked`, and its step is the operator's own. A task whose head has no commit
     beyond `main` gets none either, where step 3 does not keep it: it gets no step
     (below), so no pass of step 8 would do more for it than clear the hold, and the first
     pass comes only after a landing. Held, it could not be the task that the rule starts
     first, where it is the only one that is ready.

     **A carried task's step is an admission.** Step 8 gives it:
     `step TASK assign --account ACCOUNT --model MODEL --carried HEAD --wrote FAMILY`,
     with one `--wrote` for each family of the task's writers, and one at least. The task
     goes to an account of the family that had it in v2. So the family that wrote a change
     under v2 works on it in v3, and another reviews it. The account is the one that the
     task's seat of v2 ran under, and the model is one of that seat's family which the
     account offers. It is named because an account can offer models of more than one
     family, and the mix could give another. Where the rules document does not have that
     account, or the account offers no model of the family, the operator names an account
     of the same family. The script checks the head, the families and the model's family
     against step 3's list before it gives the step. A task whose head has no commit
     beyond `main` gets no step: v2 wrote nothing of it, though a turn of v2 can have left
     a family in its ledger with no commit. It is under no hold of the script's (above).
     Once the fleet's hold is cleared, the rule gives it out as any ready task, when N has
     room, with a chain that starts at `main`.

     The step sets aside what every step does but a limit: the count, the mix, the order,
     and the repository's cap, in which the task's pull request counted under v2 already.
     The coordinator makes for it the rest of the check that it makes before it starts any
     task ([page 2](2-architecture.md#seats-and-workers), point 3): the limit of the
     account and of the model has room, and every review that the tasks with a place of N
     will ask for, and this task's own, can still be bound outside its writers. Where one
     fails, the coordinator refuses the step and names what stands in the way, and the
     task stays under its hold with no worker. Two things here are new, and the card gains
     both (hgl-ai#2420). A step as the card has it is taken though a limit stands against
     it too. Taken so for every carried task, it would bind an implementor on each account
     and leave no room for the reviews that those tasks wait for. And the contracts let
     `--wrote` name no family. A hold does not stand against this step, as against no
     step. It binds the implementor, whose `assign` waits at the bridge of the account's
     host until the hold is cleared ([page 3](3-contracts.md#coordinator), "Way out"). It
     is the task's first decision in v3, so it replaces none, and no drop comes first.

     v3 holds no turn for a commit of v2. So v3's lander starts the task's chain of turns
     at the head that the step names, and counts the named families as writers
     ([page 3](3-contracts.md#lander)). The coordinator binds the task's review outside
     them, as it does outside the families of v3's own turns.

     **A task that a control seat of v2 had goes to that control seat.** A design in a
     tree of its own is a control seat's own work in v3 too, and such a task has no
     implementor ([page 4](4-workflows.md), workflow 3). So its step binds no worker. In
     place of an account and a model it names the control seat of the role that step 3
     listed (`--seat SEAT`), at its current place. The coordinator admits
     it as above, less the limit: the seat is in its account's limit already. The task
     becomes a topic of that seat, and the role makes the topic's tree from the pushed
     branch. The head and the families are in the published decision. No binding carries
     them for a topic, so the bridge stamps the topic's first turn from the decision that
     its note names, and the lander's chain starts there as for a worker's. Where the
     seat's model in v3 is of another family than the task had, as it can be on an account
     of the pilot's host, the seat's first turn adds that family, and the review is bound
     outside both. The contracts have the carried step for a worker alone, so this form is
     a contract task ("The tasks that follow").
   - **A marked task gets its step only under a block.** v3 has no turn of v2's. What it
     knows of a marked task's writers is what the task's step names, one `--wrote` for
     each family of the mark, and until the step is given it knows none. With the step the
     coordinator binds the review outside those families and the lander counts no receipt
     of one. The block that this page had before v3's lander kept a chain stands beside
     that (hgl-ai#2447, the answer to review 10974): the mark is where v2's record of who
     wrote is least sure.
     So the task's pull request has a blocking thread that names the families, and
     the lander lands nothing under a blocking thread ([page 3](3-contracts.md), lander).
     The script opens the thread here, and step 8 gives a marked task's step only where
     its pull request has the thread. So no marked task
     has its step while its pull request is without the thread. A marked task with no
     pull request gets one first, opened from the branch that step 3 read back. Where
     that branch has no commit beyond `main`, none can be opened, and step 3 has kept the
     task from every worker. The operator settles it by hand, as it does a marked task that
     had no head. It
     gives the step when the task's work is on its branch and the pull request and its
     thread are there. Or it takes the mark off, where every tree of the task passed step
     3's check and no commit of the task is on the forge: then no family wrote a change
     under v2, and the task is released as step 3 has it.

     v3 serves every repository by now. So the forge adaptor opens the pull request and
     the thread, asked by `req.forge.write` from the operator's command line
     ([Who writes on the forge](#who-writes-on-the-forge)), and the thread counts as there
     only at the adaptor's reply to the opening. That reply comes when the adaptor has
     read the thread on the pull request and has published the fact that counts it. A
     count in `evt.forge.review` is not that reply: another thread at the same head gives
     the same count. Where no reply comes, or the adaptor refuses, the task gets no step.
     It stays under its hold, which keeps the rule from giving it out, and it does not
     hold the release.
     The operator mends what stands in the way and runs the step again, which asks
     under the same keys. The pull request's and the thread's are two, so each is
     answered with its own result. An answer that has the thread as resolved gives the
     task no step: the operator opens the thread again first. One task without its
     thread waits so. A forge adaptor that answers no request at all is another matter:
     such a v3 is not one to release, and the way back is open. The operator
     resolves the thread, and opens it again, by a request of its own each time, with a
     key of its own. Each names the thread by the key of the opening, and a resolving
     names the head and the conversation as well. So a task has one thread, and never
     two. A resolving's key has that head and that conversation, as the operator's run
     read them. A run again under that key asks for those and reads neither again,
     whether the first request arrived or not. So after a push, or after a change of the
     opening comment, such a run resolves nothing that the first did not read: the
     thread still blocks, and the operator reads it again and resolves by a new act.

     No receipt resolves the thread. It stays through a receipt with findings, a sendback
     and each new head. The task has one reviewer, `review-<repo>#N`, which the
     coordinator binds on an account of a family outside all of the mark's, since the step
     named them. Where the rules leave no such account, the task waits for a family that
     can review and goes to the controller seat once, as any task does
     ([page 4](4-workflows.md#12-a-worker-is-bound-again)).

     The thread is taken off only for a head that cannot move, in this order. The operator
     holds the task, which one hold of v3 covers, and waits until no turn of the task
     runs: a branch moves only by a turn of its task, and a hold stops the start of one. A
     turn that a bind wrote over with `--over` can still push until its bridge answers
     ([page 3](3-contracts.md), coordinator), and while there is such a turn the thread
     stays. The operator reads the receipts at the head that the pull request stands at.
     Those of workers whose family is outside all of the mark's must be, alone, the review
     that the landing settings ask for the task's tier, each of them clean. Then the operator
     resolves the thread, and the lander lands that head by its rules: the coordinator's
     ask for it waits in the lander's queue for evidence (`hgl-ai land pending`). Where
     the queue has no ask for that head, the operator asks the landing, at the owner's
     word ([page 3](3-contracts.md), "Who may ask what"), and it goes through the same
     gate. Where the head has not landed, because the lander refused it or the operator
     will not wait, the operator opens the thread again. It clears the hold after that,
     and not before. So a head that no worker of an outside family has approved is never
     without the thread.

     Where the thread has a comment besides its opening, the adaptor refuses the
     operator's resolving ([Who writes on the forge](#who-writes-on-the-forge)). The
     operator then keeps the same order, and in place of its own resolving it asks the
     owner to resolve the thread for that head, from a face. Or the change goes by the
     lander's `merge`. To open the thread again stays the operator's, so the block goes
     back as above where the head has not landed. From then on this step needs the owner
     at each head of that task.

     This part is by hand. The architect accepts that for a few tasks: one task had two
     families on 2026-12-18. The count is made by this page's mark at the pilot's end,
     and more than a few go back to the architect before the switch (hgl-ai#2420, comment
     85606).
   - Deploy's picture must show every host at the one set.
8. **Release.** v3's hold is of the fleet, and v3 has no work seat to release by its name.
   So the release is by task: one task first, and the rest when it has landed.

   **The first task is picked from all the work in hand.** Where the pilot left a task in
   hand, that is the first. It has its workers and a place of N, and nothing is admitted
   for it. Otherwise the operator picks a carried one, and the script gives its step under
   the fleet's hold (step 7). The coordinator admits it, or refuses it and says why, and
   the operator then picks another. Where it refuses every one that can take a step, a row
   is wrong, as at the pilot's step 5, and the fleet stays held until the operator has set
   it. A marked task is picked only where its thread is there. Where no carried task can
   take a step, the first is the task that the rule then starts: nothing was carried, or
   each carried task is one that v2 wrote nothing of, one that step 3 keeps from every
   worker, or a marked one without its thread. One that v2 wrote nothing of is under no
   hold (step 7), so the rule can start it, also where no other task is ready.

   **The rule starts nothing until the carried tasks are in.** Where the first task is the
   pilot's or a carried one, the script sets N to zero before it clears the hold of the
   fleet. A task in hand keeps its place, the rule finds no room for another, and a
   carried step is taken all the same, since a step does not go by the count. So a landing
   frees room for the carried tasks alone, and no task of the rule's can take it first.
   Where the first task is the rule's own, N stays at one for it.

   The script reads that every other carried task that step 7 held has its hold. Only
   then does it clear
   the hold of the fleet, and the first task's own where it has one. So the control seats
   run, and of the work the first task alone. A carried task that waits is bound to no
   account.

   **The rest are admitted when one task has landed so, in a pass.** Each carried task
   that is still under the script's hold gets its step: those with a pull request first,
   and the oldest first. Where the coordinator admits one, the script clears that task's
   hold. Where it refuses, the task stays held, with no worker and no place, and the
   refusal names what it waits for: a limit, or a stage of review and its family. A
   carried task that has closed gets no step: the pass clears its hold. A pass that broke
   off is run again, and a task that has its
   decision then gets no second step: its hold is cleared. That is so for every step that
   the script gives outside a pass as well: the first task's, one past a stall and a
   replacement's (below). Run again, the script finds the decision, gives no second step
   and clears what the first run left: the task's hold, and before the release the
   fleet's. A task that stayed held is
   admitted by a later pass, which the operator runs when room is freed: by a landing, or
   by a task that closed with no landing. So at
   no stage does a carried implementor hold an account that a review of a started task
   needs: the coordinator checks every stage of every started task at each admission, as
   it does for a task of its own.

   **N goes to the fleet's own value when a pass leaves no carried task that waits for
   room.** One that waits for something else does not keep it back: its thread, or a row
   that the operator has still to set. The operator can set N sooner, and a carried task
   that is still held then shares the room with the rule's tasks. Where the first task was
   the rule's own, N goes to the fleet's value when it has landed, before the first pass.

   **No limit is raised for the release.** A carried task that the limits leave no room
   for waits, as a new task does. A limit that is wrong for the fleet is a row, and the
   operator sets it as any row, to stay ([page 4](4-workflows.md), workflow 8). So nothing
   here is set for a time, and no limit is to be set back. N is the one row that the
   release moves. The two paragraphs above say when, and the two below for a first task
   that stalls or closes.

   **A first task that stalls does not hold the release.** It can be blocked for a reason
   of its own, such as findings that it cannot settle or a question to the owner, and it
   keeps its place while it is. That is so for a first task that is the only one in hand
   too. The operator then has the script give the next carried task its step, which needs
   no room in N. Where the coordinator admits it, the script clears that task's hold, as a
   pass does: until then its `assign` waits at the bridge (step 7). Where it refuses, the
   task stays held and the operator has the next one tried.
   Where none is left that can take a step, or the coordinator refuses each one that can,
   the operator sets N to one more
   than the tasks in hand, and the rule starts one. The first landing of any of them
   counts as the first. Each change of N is one row, and the switch's issue records it.

   **A first task that closes with no landing is replaced.** A closed task leaves its
   place, and nothing has landed, so no pass is due. Where another task is in hand, let in
   past a stall, the release waits for that one's landing. Where none is in hand and N is
   at zero, the rule starts nothing and no carried task has a step to come. So the
   operator has the script pick the first task again, as it was picked above, now with the
   fleet running. The operator picks a carried task, the script gives its step, and where
   the coordinator admits it the script clears that task's hold. Where it refuses every
   one that can take a step, a row is wrong, and the operator sets it and has the step
   given again. Where no carried task can take a step, the script sets N to one, and the
   first is the task that the rule then starts. A first task of the rule's own needs none
   of this: N is at one, and the rule starts the next. The same is done for every task
   that closes before the first landing and leaves none in hand.

   The hold of the fleet is not cleared while a task of step 3's list has neither its hold
   nor its wait, but one that v2 wrote nothing of and that step 3 does not keep: its head
   on that list has no commit beyond `main`, and it needs neither (step 7).
   The script reads each hold back from the rules document. A task that step
   3 keeps from every worker, marked or not, with a pull request or without one, does not
   hold the release: its wait was read back from the forge in step 3, and before the hold
   of the fleet is cleared the script reads from the coordinator that each such task is
   `blocked` on the switch's issue (`hgl-ai coordinator why TASK`). Where a read does not
   show the hold or the wait for one of them, the hold of the fleet stays.

What v3 does not have after step 7, and what is done about each:

| Only v2's hub held it | After the switch |
| --- | --- |
| A note that was not delivered | The coordinator decides again from the forge. An answer of the owner among them is on its task's issue (step 4), which the worker that takes the task up is given. |
| A Ready, a receipt, a sign-off, a build result or a verdict | v3 reads none of them from the forge. A pull request is not a role's Ready, and a review there is not a receipt ([page 4](4-workflows.md), workflow 3). So each open task starts in v3 at its `assign`, whatever it had in v2: to the coordinator a task that v2 claimed and that v3 has no decision for is a ready one. A task that had a tree of its own in v2 is not left to that rule, but an unmarked one that v2 wrote nothing of (step 7). Step 7 holds each other one that step 3 does not keep, and step 8 gives it to an account of the family that had it, or to the control seat that had it. One that step 3 keeps from every worker, for a tip that is not on the forge, for writers that are not known or for a mark with no commit beyond `main`, goes to none until that is mended. The role makes the tree from the pushed branch. The agent finds the work as it stands, with v2's findings on the pull request, and says when it is done. Then come the `ready` build, Ready, a full review, the architect's sign-off where the owner's bar asks for it, and the gate. For a change in flight that is one more turn, build, round of review and gate. So step 1 lets the changes that are Ready land first. |
| An open question to the owner | Read after the last turn, with v2's faces stopped (step 4), and opened in v3 before the fleet's hold is cleared (step 7), so v3's lander finds it on its own hub. Before the release nothing can land: v3 has no evidence for any change. |
| What each account has left | The seat adaptors read the vendors again. |
| What v2 resolved on a review thread | Not carried, and no request brings it over (the architect, hgl-ai#2417, review 10906). v2 keeps the state of each review thread in a record on its own hub, since the forge cannot be asked for it (`crates/forge/src/forge/forgejo/findings.rs`). That code moves with the forge adaptor, whose own record of a thread is a document, and a thread with no resolving there is open. A carry would have the adaptor resolve a thread on the script's word about v2's hub, and it cannot check that word: v3 has no credential of v2's. So step 3 lists each review thread on an open pull request with what v2's record says of it, and to v3 each is open. The owner resolves any thread, from a face that proved who the owner is and not by the operator's relay. The operator's command line resolves one that it opened. A seat resolves none: in v3 a seat opens no thread, and its finding is in its receipt. Past a thread that the owner does not resolve the way is the lander's `merge`. This is narrower than v2's rule, by which the controller resolves any thread. On 2026-12-19 the forge had 18 open pull requests in six repositories, and none had a thread. The pilot's start makes the same list for its repository, and more than a few threads go back to the architect before the switch. |
| A task's tree | v3 makes its own from the pushed branch, which step 3 read back. Work that step 3 pushed to a ref of its own is named on the task's issue. v2's tree stays on disk until v2 is removed. |

### The way back

The same steps the other way. v3 stops intake and holds, as the switch's steps 1 and 2
have it for v3: its implementors by their role and its triage seat, and then the fleet.
Every tip is read back from the forge, and the owner's open questions are read after the
last turn with v3's faces stopped. What v3 hands back of a task is its head and its
families, and no worker, account or binding: v2 picks its own seat.
The owner unit makes a thread from a role's question, and the forge adaptor
writes an answer on its issue. Either can be behind, and either can have set a message
aside ([page 3](3-contracts.md)). So the questions are read only when two things hold,
checked in this order.

1. **Both have read to the end of what they consume.** Compare each reader’s place with
   the hub tail for each stream. The script must prove the position from the hub where
   health has no such field.
2. **No question and no answer is set aside.** `hgl-ai status` does not show that here.
   It lists what state has folded from the `skip` and `unskip` records, and state is a
   third unit, which can be behind as well: a last question that was set aside would be
   on no list. The two records are the fact ([page 3](3-contracts.md)). So the script
   reads the override records of both units (`evt.<unit>.override`) from the hub, to the
   last one that the hub has when both units are at their ends. A message is aside where
   a `skip` of it was done and no later `unskip` of it was. At the owner unit every such
   message is a role's question. At the forge adaptor only an answer counts here: another
   record that it has aside is still owed, is listed on the switch's issue, and does not
   hold the return. Between that read and the stop the operator asks neither unit for an
   override. Where a question or an answer is aside, it is given again (`unskip`) once
   what stopped it is mended, and both checks are made again from the first. Where that
   cannot be done in time, a question is read where the kit keeps it whole
   (`doc.<unit>.aside.<id>`) and goes on the list by hand. An answer is on its thread
   (`doc.owner.thread.<id>`), and the script writes it on its issue once v3's services
   have stopped, with v2's account
   ([Who writes on the forge](#who-writes-on-the-forge)). The comment names the thread.
   The adaptor's own record of the answer stays aside and is still owed. Where v3 is
   started again and the record is given again (`unskip`), the issue has the answer
   twice, under one thread's name, and that changes nothing.

Then the questions are read. An answer that v3 gave needs no list: it is on its issue.
Then v3's services stop.

v2's hub is then as it was at its stop, and that is not yet what must run. Its list lacks
the pilot repository. Its pool lacks the builder of the pilot's host, which stays with v3:
v2 runs on without it, as in the pilot's days. Its holds cover every seat. And it has kept
each delivery that waited under a hold (`crates/bridge/src/dispatch_hold.rs`). So before a
hold is cleared, in this order. From here on each write on the forge's record is made with
v2's account ([Who writes on the forge](#who-writes-on-the-forge)): the labels, the list
and its rows, a pull request that is opened for a label, and the wait that is taken off.
The webhooks and the protection are the forge's configuration, and install's.

- **The settings go back.** The pilot repository is put on v2's list again. Each
  repository's webhook and the protection of its `main` go back to v2's. Each
  repository's landing is set in v2's settings as it was before it left v2: before the
  pilot's step 2 for the pilot repository, and before the switch's step 2 for the others.
  v2's programs that land are started with its other services. The shared command name
  and the skills go back to v2.
  The wait that the switch's step 3 put on a task's issue is taken off: its tree is v2's,
  and the work is there.
- **The recipes are activated.** v2 builds by the revision on its hub, and v2's lander
  activates a changed recipe when it lands it (`docs/build.md`). Nothing did so while v2
  was stopped. So each merge since the stop that changed a recipe file of v2's is
  activated, in order, as v2's lander would have done
  (`hgl-ai build recipe activate`). A file that did not change is left alone: it can be a
  draft. Before a gate runs, `hgl-ai build recipe check` must show the hub and `main` the
  same for each recipe that was activated.
- **What v2 kept is taken off.** A delivery for a task that landed or closed under v3,
  or for a head that has moved since, must start no turn. v2 has no command that gives
  up one delivery. So all of them go, while v2's services are still stopped, so that
  nothing sends a note. `hgl-ai note wait SEAT --timeout T --max N` takes what waits at a
  seat and prints it. It does not show that a seat is empty. With no time-out it waits
  without end at an empty inbox. And a note that a stopping bridge gave back comes again
  only after a delay (`nak_delay`, `crates/bridge/src/lib.rs`), so a wait that found
  nothing can have been too short. The test is the read of the pilot's step 2: no note is
  left between the seat's acknowledged place and the end of the stream, whatever the
  delay. So for each seat the wait is run again until that read finds none. The lists are
  kept on the switch's issue. v2's controller then decides again from the forge, as v3's
  coordinator does after the switch. That `note wait` takes a delivery which a bridge
  kept under a hold is read from its help and not from a run. It is run before the
  pilot's first task, for an empty seat and for a note given back with a delay (the
  pilot's step 3).
- **The owner's questions are carried,** after that, so that an answer given now waits
  for its seat and is not taken off. Each question that is open in v3 is asked again in
  v2 before a hold is cleared, so the owner finds it in v2's console. It is asked from
  v2's controller seat, as the switch's step 7 has it the other way: the answer goes
  there. The controller posts it once on the task's issue, as its runbook has it for
  every answer of the owner (`skill/controller-runbook.md`), and then sends it to the
  seat that has the task. A task that v3 took up first has no seat in v2. For it the
  answer on the issue is the delivery: whoever assigns the task later, its seat reads
  every comment of the issue before it starts (`docs/work.md`, "A task"). One that v2
  still shows open and that v3 answered is answered in v2 with the same words. Asking
  does not hold the change. v2's land check reads the questions of v2's hub only for a
  repository whose settings set the owner's bar (`owner_bar`; `read_question`,
  `crates/gh/src/land/check.rs`), and v2's example sets it for two. What the check
  refuses in every repository, whatever its settings, is a pull request that has the
  label `hold` (`BLOCK_LABELS`, `holds_status`, the same file). `needs-owner` is refused
  only where the repository's settings name it. The coordinator's landing leaves such a
  pull request alone too, by default (`auto_land_block_labels`,
  `crates/config/src/github.rs`). So the pull request of each carried question's change
  gets `hold`, and the label is made first in a repository that lacks it. Where the
  change is pushed and has no pull request, one is opened from its branch for the label,
  by the account that v2's roles open theirs with: v2's land check refuses a pull request
  that the owner's account wrote.

  **One label can stand for more than one thing.** Two questions on one change share it.
  And a pull request can have `hold` for a reason of its own, from before the return or
  after it: v2's controller puts it on a change that it withdraws
  (`skill/controller-runbook.md`). So the script keeps a list on the switch's issue, with
  one row for each such pull request and every carried question on its change, and it
  writes the row in a comment on the pull request. The script takes no label off, and no
  label goes at the first answer: v2 would then land the change with the second question
  open. The questions of a row are settled when every one is answered and each answer is
  passed on: it is on the task's issue, and where a seat of v2 has the task it was sent
  to that seat. Where none has, the row waits for no seat. A row is closed when its
  questions are settled. One that names families is closed only when a head is also
  reviewed outside them (the last point below). So a task can be given out when its
  questions are settled, while its pull request is still held. Clearing a `hold` is v2's
  controller's, which clears one that it finds stale once a thread is answered (the same
  runbook). So its text for the return says two things. The `hold` of a listed pull
  request is not stale while its row is open. And the controller writes in that comment
  when the row's questions are settled, which is when it has passed the last answer on,
  and when the row is closed. A label with another reason then stays for that reason, as
  the runbook has it. Each label is read back from the forge before a hold of v2's is
  cleared.

  **Where nothing is pushed there is no pull request to hold,** and one that came later
  would be open with no label. So the task itself waits. Its question is asked again as
  the others are, and it has a row on the same list, with the label that its issue had.
  The issue gets v2's label for a task that waits (`blocked` by default) in place of that
  one, with the question and its options in a comment. Where it had that label already,
  nothing changes. v2's assigners go by that label. Its skill has triage assign only a
  claimable issue and pick the seat with `hgl-ai gh pick-worker`, the controller's
  runbook picks with the same command, and the command refuses an issue that is not
  claimable, which one with that label is not (`skill/SKILL.md`,
  `skill/controller-runbook.md`, `crates/gh/src/routing/worker.rs`, `queue_class` in
  `crates/config/src/work_labels.rs`). Nothing in v2's code binds an `assign` note to a
  label, so this holds as v2's own assignment holds, and no more. The controller's text
  for the return adds a second net, which is no lock: at each tick it looks for a pull
  request of a listed task and puts `hold` on one that it finds. The issue's label is
  read back as well. When the row's questions are settled, the controller sets the
  issue's label back to the one in the row. Where no seat of v2 has the task, they are
  settled when the last answer is on the issue, and the label that goes back is the one
  that the next point gives: under the row's own the task could wait for ever.
- **A task that only v3 had is given back to v2's rule.** v3 puts the label `claimed` on
  a task that it gives out ([page 4](4-workflows.md), workflow 1), and v2 picks no seat
  for an issue with that label (`queue_class`, `crates/config/src/work_labels.rs`;
  `crates/gh/src/routing/worker.rs`). A task that v3 took up first has no tree and no
  seat in v2. So under that label nothing of v2 would take it, with a question or with
  none, pushed or not. The script lists these tasks with the questions, before v3's
  services stop: each open task that has a decision of v3's coordinator
  (`evt.coordinator.decision`) and no tree of its own in v2, with what the tip check said
  of its tree in v3. A tree of v3 fails that check where a round end is owed
  ([page 4](4-workflows.md#2-a-turn)).
  After the stop it takes `claimed` off each and puts v2's label for a
  ready task on where the issue has none that v2 can claim, with a comment that names the
  task's branch and its pull request where it has them. v2 then picks a seat as for any
  ready task, and the seat goes on from the issue. A task with a tree of its own in v2
  keeps its label and its seat. Two kinds wait first, and a task of both kinds waits for
  both.
  - A task with an open question gets this from the controller when the questions of its
    row are settled, and not before: until then a seat would start on it without the
    answer. Meanwhile it has a label that v2 does not claim: `blocked` where nothing is
    pushed (the point above), and `claimed` where a change is. It does not wait for its
    row to close. A row that names families (the next point) closes only at a reviewed
    head, and the task must be given out and worked to reach one. Its pull request keeps
    `hold` through that.
  - A task whose tree in v3 failed the tip check keeps a label that v2 does not claim, as
    the kind above does, and is listed on the switch's issue. Its work has one copy, in a
    tree of v3's, which stays on disk. It gets this when the work is pushed and read
    back, or when the operator gives the tree up by name. Where it has a question too,
    its row names the tree. When its questions are settled, the controller then sets
    `claimed` and no label of a ready task, until the tree is off the switch's list. A
    task whose workers v3 bound on more than one host has a tree on each, and this holds
    for each.
- **A change that a family of v3's wrote is reviewed outside that family.** v2's review
  rule goes by the families that its own bridges recorded for a task's trees (ROLE-11,
  `docs/roles.md`; `author_families`, `crates/gh/src/state.rs`), and its land check adds
  a ledger for each pull request (`crates/gh/src/authors.rs`). Neither has a turn of
  v3's. So the script reads the families when v3's last turn has ended and before its
  services stop, for every open task that has a decision of v3's coordinator, whether it
  has a tree of its own in v2 or none. They are the families of the turns of v3 that could
  write the task's branch, which each turn's event says (`evt.bridge.turn`): the
  implementor's, under each of its bindings, and a control seat's on a task that it works
  itself. A reviewer's turn runs in the same tree and is not one. With them go the
  families that a carried task's step named. They are set against v2's writers of the
  task, the whole set of the switch's step 3. Such a turn whose event names no family
  counts as a family that is not known, and so does a task whose turns do not make a whole
  chain (the next paragraph). A pin updater's turn names none and adds no writer. A task
  that crossed both ways is among these. v3 binds a task's implementor again when an
  allowance is spent
  ([page 4](4-workflows.md#12-a-worker-is-bound-again)), which can be on an account of
  another family, and v2's tree still names the first family alone. Where v3's turns
  have a family that v2's writers lack, the task has a row on the list, which names every
  family of both, and its pull request gets `hold`. Where the task's branch has a commit
  beyond `main` and no pull request, one is opened for it, as for a question. Where a
  pull request comes later, from work that was pushed late or to a ref of its own, the
  net below puts `hold` on it. For a task that only v3 had and whose work is pushed late,
  the pull request is opened and gets `hold` before the task gets a label that v2 can
  claim. The `hold` is on the pull request and not on the task. A task with a tree in v2
  keeps its seat, which goes on with the work, and one without gets its label as the
  point above has it. The controller's text for the return says three things of a row
  that names families. The review goes to a seat outside them. The row is closed, and the
  label cleared, only at a head that has a clean receipt of such a seat, and when the
  row's questions are settled. And at each tick `hold` goes on a pull request of a listed
  task that has none, and back on a listed one whose head has moved since: a net and no
  lock, as above. A row can leave v2 no seat for the review: v2 has code reviewed by two
  families only (`docs/roles.md`, "Reviewer families"), so a row that names both leaves
  none, and so does one with a family that is not known. Such a row is as a change of two
  families is in v2 today. The controller stops at it, as its runbook has it where its
  rules do not fit, and asks the owner, whose rule it is which families review code
  (`hgl-ai ask`). The `hold` stays until the review that the owner then allows is clean
  at a head. This part is by hand, as the marked tasks of the switch's step 7 are. One
  thing more is the controller's. At a full cap `hgl-ai gh pick-worker` refuses before it
  reads a label, and the open pull request is among what fills the cap
  (`crates/gh/src/routing/cap.rs`). The controller then assigns by its own note with the
  reason recorded (`--over-cap`), as its runbook has it for an item in flight that cannot
  land otherwise.

  **The events that the hub has are not taken for all the turns.** A turn whose event was
  lost names nothing, an unknown family as little as a known one, and the task's other
  turns would then pass for the whole of its change: v2 could give the review to the
  family of the lost turn. So the script makes the lander's own test
  ([page 3](3-contracts.md#lander); [page 4](4-workflows.md), workflow 3) on the head that
  it hands back, which is the one that the forge has for the task's branch. First each
  bridge gives the task's turns again from its documents of the task's workers and topics,
  which keep every turn's end as it was published, and the statement that an owed round
  end was done (`hgl-ai bridge override turns TASK`). A turn's event that a unit set aside
  is given again (`unskip`). Then the ends that could write must make an unbroken chain to
  that head: from a commit of `main`, or for a carried task from the head that its step
  named. Where they do, the task's families are those of the chain's links and of the
  step. Where the chain still breaks, who wrote the head is not known, whatever families
  the task's other turns name: a bridge does not answer, a document is gone, or another
  hand pushed. The task then has a family that is not known. It gets its row and its
  `hold` so, the row names the head at which the chain breaks, and v2's rule leaves no
  seat for its review, as above. It counts as known again only when the missing end is
  found and the chain is read whole. Work that is pushed after this read, from a tree of
  v3's that failed the tip check, moves the head past the chain: the writers of that head
  are not known either, and its row says so.
- **A thread that v3 resolved is open again in v2.** v2 reads a thread that has no record
  on its own hub as open (`crates/forge/src/forge/forgejo/findings.rs`), and v3's records
  are v3's. So after the return a review thread that was opened or resolved under v3
  blocks its pull request in v2's land check, which errs to the safe side, until v2's
  controller resolves it by its own command, at the pull request's head
  (`hgl-ai thread resolve`, `docs/protocol.md`). One kind does not block: a thread that
  v2 resolved before the switch and that its own record still covers. Where such a
  thread is listed, the paragraph on the command's answer has it (below). Where it has
  no row, v2 reads it as it would have with no switch. v2 cannot
  tell a thread that v3 resolved from a finding that is still open. So before v3's
  services stop the script lists on the switch's issue what the forge adaptor's
  documents of the threads have. It runs the
  adaptor's command that lists them (`hgl-ai forge threads`,
  [Who writes on the forge](#who-writes-on-the-forge)) and reads no bucket. A row is a
  thread that is resolved, or one that the operator's command line opened. It names the
  head, the comments that it covers, each by its number and the time of its last change,
  the version of that conversation as the adaptor has it, and a disposition where the
  resolving left one. For a resolved thread these are what the resolving covers. For an
  operator's thread the row covers the opening comment alone, resolved or not: the
  operator's resolving covers no more, and any other comment on that thread is a question
  that nobody has judged. Each pull request with a listed thread gets `hold` before a
  hold of v2's is cleared, as the pull request of a carried question does, and its row on
  the list of the holds names the thread. That row is closed only when each thread that
  it names is done, as follows.

  **A row is evidence, and no instruction to resolve.** A reviewer can add a question to
  a listed thread after the list is made and before v2 resolves the thread, with the head
  unchanged. v2's command takes no version of a conversation from its caller
  (`docs/protocol.md`). It reads the thread when it runs and covers what the thread then
  holds, the new question with the rest (`crates/gh/src/thread_resolve.rs`). So the
  controller's text for the return has it take every listed thread as an open finding, an
  operator's thread as well. It reads the live thread first. v2's skill has no command
  that shows a thread's comments: `hgl-ai land check` reads the threads and gives one
  line for them. So the text names the read: the pull request's review comments on the
  forge, each with its number and the time of its last change, taken as one thread where
  v2 takes them as one, which is by file and line, with the replies (`Conversation`,
  `crates/forge/src/forge/forgejo.rs`). The controller resolves on the row's word only
  where the whole row still holds: the head has not moved, the thread has the comments
  that the row covers and no other, none of them was changed after the time that the row
  has for it, and a disposition that the row names is there. Any other thread it treats
  as a finding that is still open, as it does one that is not listed.

  A question can also arrive between the controller's read and its command's, and the
  command then covers it. v2 has no command that opens a thread again. So the `hold`
  stays through the command, and nothing of v2 lands the change meanwhile. After the
  command the controller reads the thread once more. Where it has the comments that the
  row covers, unchanged, and after them only the controller's own disposition, the thread
  is done in its row of the holds. Where another comment stands before that disposition,
  or a covered one was changed, the resolving covers a question that nobody judged. The
  row then names that comment and stays open. v2's record has the thread as resolved by
  then, so no command of v2's judges that question again. The controller judges it, as
  v2's rule lets it resolve any thread (`may_resolve`), or sends the change back for it.
  It writes what it decided in the row and closes the row only then, and the label goes
  when the row is closed, as for every row of the holds. A thread that the controller
  does not resolve on the row's word is done when it is resolved as any open finding of
  v2's is. One that v2 does not find under the row's name is finished as the paragraphs
  on `gone` have it (below). A comment or a push that comes after the command opens the
  thread again by v2's own rule.
  All of this is for a command that printed `resolved`. The command ends in the same way
  for `resolved` and for `already resolved` (`docs/protocol.md`), so the controller goes
  by the word. Any other answer is a refusal, or says that the command cannot tell what
  it did, and v2's record can have the thread as resolved after one of those. The row
  then stays open, with the `hold`. The controller checks the thread and the head before
  another run, as v2's protocol has it, and the thread is finished from the run that
  gives one of the two words. One answer never becomes one of them: that the thread is
  not found. v2 names a thread by its first comment. It takes the comments at one file
  and line as one thread, and it joins a reply of its own to the thread that its record
  has it under (`conversations`, `crates/forge/src/forge/forgejo.rs`). So the name that
  the row has can be none of v2's: the first comment was deleted, or v2 has the thread's
  comments under another comment. The controller's first read, before any run, can show
  the same. No run under the row's name finishes such a thread. It is finished by what is
  left of it and by v2's own count, as follows. The controller reads the pull request's
  review comments, and the read counts only where the forge gave the whole list. It looks
  for the comments that the row has for the thread, each by its number: those that the
  row covers, and a disposition.

  **Where none of them is left, the row gets `gone` for the thread,** with the time of
  the read. That is so where the thread's only comment was deleted. Nothing is left to
  judge on the row's word, and no run can give one of the two words.

  **Where some are left, the row says which, and it is no evidence for them.** v2 has
  them under another comment, in one thread or in more. What v3's resolving judged was
  the thread whole, so what is left is an open finding as any, whatever the row covered.
  The controller judges it and writes what it decided in the row. Or it sends the change
  back for it, and the row then stays open, with the `hold`, until a head that answers it
  has a clean review: v2's own record can have such a thread as resolved, at a later head
  too (the paragraph on `already resolved`, below).

  **In both cases v2's own count ends it.** A comment that the row never had can stand
  where the thread stood: a question on an operator's thread, or the controller's own
  disposition from a run that then lost the thread. v2 has every comment that is left in
  a thread under some comment's name. It reads that thread by its own record, and as open
  where it has none (`review_threads`). The controller resolves each as any open finding
  of v2's, by its command under v2's name. The row's thread is done when the row has
  `gone` or what the controller decided, and the findings line of `hgl-ai land check` for
  the pull request's head then says `no unresolved review thread` (`docs/protocol.md`).
  The line has those words only where it holds whole (`crates/gh/src/land/check.rs`). One
  that fails, or that says that the threads were not read, is no such word. That line is
  for every thread of the pull request, and it asks no more than a landing does: the
  `hold` only keeps v2 from landing, and v2 lands nothing while that line fails. So a
  thread that is gone, on a pull request where the line holds, is done at that read. The
  row is closed, and the label goes, when nothing else that it names is open: another
  thread, a question, or families that wait for a review, as for every row of the holds.
  A comment that comes after that is a thread without a row.

  **The command can find the thread resolved already.** It then answers
  `already resolved` and posts nothing (`resolve`, `crates/gh/src/thread_resolve.rs`), so
  no disposition of the controller's follows the comments, and neither case of a
  `resolved` fits. A
  second run of the controller's own command gives that answer. The read after it finds
  the disposition of the first run, and the thread is judged as above. The other source
  is a record that v2 wrote before the switch. v3 took no word of it (the table after the
  switch's step 8), so the thread was open there, and the owner can have resolved it at
  the same head and left nothing on the thread. The comments are then as v2's record has
  them, and v2 reads the thread as resolved. A record from before v2 bound a resolving to
  its head covers the thread at every head, and through a change of a covered comment
  (`coverage_at`, `crates/forge/src/forge/forgejo/findings.rs`; `docs/protocol.md`). So
  this answer does not say that v2 judged what the row has. After it the controller reads
  the pull request's head and the thread once more, as after any run. Where the whole row
  still holds, the thread is done in its row, with no new disposition: what v3's
  resolving judged is what stands there. Where anything differs, the row names what
  differs and stays open, and the `hold` stays with it. Where v2 reads the thread as open
  by then, as it does after a later comment, it is an open finding as any. Where v2 still
  has the thread as resolved, no command of v2's judges the difference, and such an old
  record has the thread as resolved at a later head too. So the controller judges the
  difference and writes what it decided in the row. Or it sends the change back for it,
  and the row then stays open, with the `hold`, until a head that answers the difference
  has a clean review. The row is closed only then. A listed thread whose row no longer
  held at the controller's first read can get this answer too, when the controller comes
  to resolve it as an open finding. It is finished in the same way.

  A marked task's thread is among the listed: v2 has that task's families from its own
  trees, and where v3 added one the point above holds the pull request.

Then v2's holds are cleared, and v2 catches up from the forge as it does after an outage
today. What landed under v3 is on `main`, so nothing is undone.

**The recipes for the seven days.** After the switch a recipe change lands in the
repository's two files, and v2 reads its own. For the seven days a task that changes a
repository's recipe changes v2's file too. The controller's text says so, and nothing
checks that the two say the same.

This is not tried beforehand: it can only be run by making the switch. It rests on v2 starting
again after a stop, which it does at every upgrade. A stop of days has not been tried.

### When v2 goes

v2 stays installed and stopped. After seven days in which the fleet did not return to it
`crates/` and `recipes/` are deleted by the deletion pass that hgl-ai#2356 planned.

Until hgl-ai#2596 is done, keep the v2 hub, the builder that drives Windows builds and
the Windows timer, with their installed command and recipe. That builder takes only
Windows builds of hgraph’s `main` after the switch. The seven-day removal applies to
the rest.

**A tree is removed only when its work is on the forge.** v3 takes a task up from its
pushed branch, so a commit that is only in a v2 tree has one copy. The task runs the
check of the switch's step 3 again, on every tree, whatever that step listed: the commit
that the tree stands at is read back from a ref on the forge, and no change is left that
is not committed. Where a tree fails, it stays and no tree of v2 is removed, until its
work is pushed and read back, or the operator gives it up by name on the task's issue.

### Not part of the switch

The work on Macs that run without a login (hgl-ai#2036) is parked. v3's install unit moves
v2's install code as it stands, so a Mac needs under v3 what it needs today. What is still
missing is built in the install unit after the switch.

## The owner's decisions

The owner decided the four choices of this page on 2026-12-18 (hgl-ai#2413, comment
85220). The pilot starts at the operator's go.

1. **v3's hub is a second server on the hub host.** Not taken: an account on v2's server.
2. **The proof before the switch is a pilot:** one real small repository and two seats,
   until five tasks land with no step by hand. The repository is `hgl_jetbrains_plugin`
   (comment 85311). The owner named its host on 2026-12-19 (hgl-ai#2434, comment 87190),
   in place of the one of comment 85424: a host that leaves v2 completely when the pilot
   is ready to install. Since the owner's decision of the same day that a worker is bound
   to its task (hgl-ai#2445), the two seats are one task at a time, with its implementor
   and its reviewer as workers on that host (hgl-ai#2452).
   Not taken: the same on a new, empty repository with tasks made for
   it. Not taken: no pilot.
3. **The switch covers every repository at one hold.** Not taken: repository by repository
   over several days.
4. **v2 is removed after seven days with no return.** Not taken: v2 stays until the owner
   says.

## The tasks that follow

Each is filed against hgl-ai#2379.

| Task | Where | Waits for |
| --- | --- | --- |
| hgl-ai#2426: v3's hub and v3 beside v2 on a host | The install unit | The install unit |
| hgl-ai#2427: the converter of a v2 recipe | The builder unit | The contracts of the two files, and how the builder packs a unit's test programs |
| The two files in each served repository, from the revision in force on v2's hub | Each repository, through v2 | The converter |
| The pilot repository's five steps placed, and the two that a tester cannot run from the artifacts (`gradle`, `documentation-fixture`) settled and proven | The pilot repository | The builder and the tester |
| The rules document filled from v2, and again at the switch: the accounts, the model mix, the control seats, N and the limits from v2's seats and caps | The rules unit | The rules unit |
| The owner's open questions and undelivered answers carried from v2 | The owner unit | The owner unit |
| The carried step: an admission, which sets aside the count, the mix, the order and the repository's cap, and keeps the limit and the check of the reviews; its form for a control seat's task (`--seat`), with the head and the families in the decision, from which the bridge stamps the topic's first turn; and `--wrote` with one family at least | `contracts/`, the coordinator, the bridge | The coordinator's and the bridge's contracts |
| A repository that v3 follows and does not serve | The forge adaptor, the coordinator and the lander, one task for each | Those units |
| The role chooses an OS and processor from `unit.toml` | roles | The unit’s declared platforms |
| `hgl-ai forge write`: `req.forge.write` from the operator's command line, with a pull request, a blocking thread, its resolving and a wait, each write under a key of its own; the document of a thread, and `hgl-ai forge threads`, which lists them; and the second way of both commands, with v2's account | The forge adaptor | The forge adaptor |
| The pilot's start, the switch and the way back, as one reviewed script: the holds, the proof of `hgl-ai note wait` on two seats of v2 made for it, the whole read of what waits at a seat, v2's landings let go, the recipes compared, the check of every tree's tip, the console's place on the owner stream, the records of what a unit set aside, the carried tasks with their writers, their holds and the passes that admit them, the questions with the list of their holds, the review threads listed both ways, the forge's webhooks and protection, and what v2 kept. A write on the forge's record is the forge adaptor's command, and the script calls no API for one. Of v2 it links no crate, and its task lists what it knows of v2 | The install unit | The install unit |
| The pilot | No code of its own | Every unit, and that script |
