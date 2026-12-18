# 8. The rehearsal, v3's hub and the switch

Status: the designer's design, 2026-12-18 (hgl-ai#2413), with the architect's read of it
(hgl-ai#2417, review 10819). It rests on three decisions of the owner of the same day: v3
is built as a stack beside v2, it is built as fast as the fleet can, and its code is moved
from v2 and not written again (hgl-ai#2379). Four choices on this page were the owner's.
The owner decided them on 2026-12-18 (hgl-ai#2413, comment 85220), and they are
[at the end](#the-owners-decisions).

The pages before this one leave three things open: how the rehearsal works and what its
fake seats are, where v3's hub runs while v2 serves the fleet, and how the fleet moves from
v2 to v3. This page settles them. "v2" is the system that runs today.

## The rehearsal

The units of v3 are built side by side and each is proven alone, against examples. The
rehearsal is the one place where they run together (V11). It has to exist early. A
mismatch between two units that shows only when all 26 are written costs weeks. One that
shows on the night the second unit lands costs a day.

### What it is

One story, run from start to end by real programs, with no model. In the first story a
task goes from an issue to a landed change and a rolled version.

| Part | What it is | Where it lives |
| --- | --- | --- |
| The story | An ordered list of what must be seen on the hub, each line by its contract. | `units/deploy/rehearsal.toml` |
| The runner | Plays what is not built, checks each line of the story, and checks every message on the run's hub. | The kit, beside its player. Deploy's test program calls it. |
| The fake seat | A seat adaptor that runs no model and does what a script says. | `units/seat-fake/` |
| The demo repository | A small repository with one unit that builds and tests in seconds. | `units/deploy/rehearsal/demo/`, pushed to the forge at the start of a run |
| The hub of a run | A server started for the run and thrown away after it, with v3's layout applied. | The kit's hub for tests |
| The forge of a run | The fleet's own forge, in an organisation that only the rehearsal writes. | Made once at install |

Every unit in the run is the real program, as the builder packed it. A service runs under
its own hub identity. A unit that is a command (roles, a seat adaptor, tree, cap) has
none, and is run by the unit that runs it in the fleet. The forge is the real product and
git is real git. The only things that are not real are the model and the work it would do.

### The story

A line of the story names one thing on the hub, by its contract.

```toml
[[line]]
id    = "build-asked"
is    = "req.builder.run.v1"      # the contract
by    = "bridge"                  # a request names its sender
after = ["turn-started"]          # the lines that must be seen first
with  = { repo = "demo", head = "$head", purpose = "ready" }
act   = "push"                    # done outside the hub when the line is played

[[line]]
id    = "ready"
is    = "evt.roles.ready.v1"
after = ["release-tests-passed"]
with  = { repo = "demo", issue = "$issue", head = "$head" }
```

- **The unit in the contract's name owes the line.** `evt.roles.ready` is owed by roles. A
  request is owed by its sender, which the line names (`by`).
- **A name that starts with `$` is a value that the run makes,** such as a head, a pull
  request number or a build id. It is bound by the first message or act that carries it,
  and every later line must carry the same value.
- **A line of a real unit is expected.** The runner waits for a message of that contract
  that is valid under its schema, carries the values of `with`, and comes from a sender
  that the layout allows for that contract. For an event of a service that is the unit's
  own identity. For `evt.roles.*` it is a bridge, since roles is a command
  ([page 3](3-contracts.md), "What holds for every contract").
- **A line of a unit that is not in the run is played.** The runner sends it under the
  identity that the layout allows, once the lines in `after` are seen. What it sends is
  the contract's example `ok/story.json`, with the values of `with` put over it.

Units also meet in four ways that are not "an event was seen". The story has a word for
each.

| Where units meet | In the story |
| --- | --- |
| Outside the hub: a pushed head, a pull request, a merge on `main`, an artifact | A played line can name one act (`act`). The runner does it before it sends the message. The acts are a fixed list of the runner: `push` (the demo change is pushed, and `$head` is bound), `pull-request` (it is opened on the run's forge), `merge` (`main` of the demo repository takes the head), `artifact` (the demo unit's ready-made artifact is put where the played event says it is). A real unit does the thing itself, so the act of an expected line is not done. So a real unit that follows a played one finds what the played one would have left. |
| A request and its reply | A request is a line whose `by` names the sender. Its reply is a line of its own that names the request's line (`to`). A played reply answers that one request, as it was seen. `by = "operator"` is a request that the runner sends as the operator does, such as an override. |
| A document | A line with the document's contract and its key. Played: the runner puts the document under its owner's identity. Expected: the runner reads it until it is valid and carries `with`. A document with no line in `after` is put before the first message, as the rules, the usage and the picture of a seat must be before a bridge starts a turn. |
| A command that a real unit runs (`roles turn`, a seat adaptor's `run`, `tree`, `cap`) | Where the command is not in the run, the runner puts a stand-in program in its place. It answers a call with the `ok/story.json` example of that command's contract, with the run's values put over it. |

**Every message on the run's hub is checked, not only the lines.** The hub is the run's
own, so the runner reads all of it. The run fails, and names the message and its sender,
on any of these:

- a message that is not valid under its contract;
- a message on a subject that no contract names;
- a message that a unit set aside (`doc.<unit>.aside.<id>`, [page 3](3-contracts.md)).

So a mismatch between two real units shows where it starts, and not as a later line that
never comes. A real unit may still publish more than the story names. The story is the
least that must happen, so a unit can gain a message without a change here.

**Time in a story is a tick.** No line has a time of its own (the owner, 2026-12-12,
hgl-ai#1941: a test waits on events or uses scripted time). Every timer of v3 is a
schedule of the scheduler, so a story that needs time to pass has a line for the tick.
With the scheduler played, the runner sends the tick. With the scheduler real, the runner
asks for it with `req.scheduler.trigger`, as the operator, and the tick is expected. The
stall story sets its stall limit in the run's rules document and then fires the watcher's
tick. One clock is left: the bound of the whole step. When it is hit, the run fails and
names the first line that was not seen.

The story file has a contract, `file.deploy.rehearsal.v1`, as every file that two units
read does. It lists the acts.

The first story, "a change lands and is rolled", in the order of
[page 4](4-workflows.md): an issue is opened on the demo repository, by the runner; the
coordinator assigns it; the bridge starts a turn; the fake implementor commits a change
and says that the work is done; the role pushes the head and asks for the `ready` build;
the builder builds and the tester passes the release tests; the role says Ready; the
forge adaptor opens the pull request; the coordinator asks for a review; the fake
reviewer approves; the lander asks for the gate, lands the change and publishes it; the
builder makes the artifact; deploy rolls the demo unit on the run's own host.

Three more stories follow, each a file beside the first: a review that sends the change
back once; a question to the owner that is answered through the owner unit; a stall that
the watcher reports and an override ends. A build that an agent asks for before it is done
(`iterate`) is an act of a later story. `rehearsal.toml` lists the stories that a pass
needs.

Inside a story the rehearsal that deploy asks for before a roll is played. So a rehearsal
never starts another.

### The fake seat

`units/seat-fake/` is one more seat adaptor. It offers the same two commands as every
vendor's, `run` and `usage`, under the same contract, so the bridge and the roles cannot
tell it from a real one.

It runs no model. It reads the role and the kind of the turn's note from the environment
of the run, and does what its script says for that pair. The `run` contract names that
environment: `HGL_AI_SEAT`, `HGL_AI_ROLE` and `HGL_AI_TASK_DIR`, which v2 sets today
(`crates/roles/src/turn.rs`), and one new value, `HGL_AI_NOTE_KIND`. It never reads the
prompt, which is the role's own text and may change.

| Role and note | What the fake seat does |
| --- | --- |
| implementor, `assign` | Writes one file in the task's tree, commits, and says that the work is done. The role then pushes and asks for the `ready` build, and no turn waits on it ([page 4](4-workflows.md), workflow 2). |
| reviewer, `review` | Sends a receipt that approves. In the second story its first receipt has one finding. |
| implementor, `sendback` | Commits a fix and says that the work is done. |
| architect, `signoff` | Signs off at the head. |
| triage, a new issue | Labels it ready. |

The script is data, `units/seat-fake/acts.toml`. An act can also be "the allowance is
spent", "the vendor refused" or "the program crashed", so the stories of failure need no
new code.

The fake seat reaches the hub only as a real agent does: through the commands that the role
gives it in the turn. So the role's checks, the bridge, the tree and the cap all run as
they do for a model.

### It runs from the first day

A run takes a release set, as every rehearsal does. A unit that is not in the set is
played. So the rehearsal does not wait for the units:

1. **With no unit built,** every line is played. That run proves the story against the
   contracts: each message is valid, and the hub lets each unit publish what the story says
   it publishes. It is a check of the contracts as a whole, before any unit exists.
2. **As each unit lands,** the nightly run takes it in as the real program. Its lines turn
   from played to expected. Where it follows a played unit, the played line's act has left
   what it needs: the head, the pull request, the merge or the artifact.
3. **A failure names one thing.** For a line that was not seen: its contract, the unit
   that owed it and the line before it. For a message: the message, its sender, and
   whether it was not valid, on no contract's subject, or set aside. The fix is in one
   unit, or it is a missing example in `contracts/` ([page 5](5-build-and-change.md)).

### Where it runs

Until v3's own builder, tester and deploy exist, the rehearsal is one more step of v2's
recipe, `v3-rehearsal`: nightly, on Linux, not part of any gate. It builds the units that
`main` holds and runs the stories. A failed night reaches the controller as any failed
nightly does today.

When the three units exist, the rehearsal runs as [page 4](4-workflows.md) has it: deploy
asks the tester, and the tester runs the recipe from deploy's artifact. The story, the
runner and the fake seat do not change.

### What it does not prove

- **What a model does.** The fake seat follows a script.
- **A vendor's program.** Each seat adaptor proves that alone, against a stand-in.
- **macOS and Windows.** The stories run on Linux. The units that run on a work host are
  each gated on their platforms, alone. A second run on a macOS builder is a later task.
- **Load.** One task at a time.

## v3's hub

v3 never uses v2's streams, buckets or identities (hgl-ai#2379, section 3). Two places
could give it a hub of its own.

| | A second server | An account on v2's server |
| --- | --- | --- |
| What it is | One more `nats-server` on the hub host: its own port, data directory, service and credentials. | A new account in the configuration of the server that v2 uses. |
| What it changes in v2 | Nothing. | v2's install writes that configuration whole (`render_conf`, `render_accounts`), so v2's code must learn of v3's account. |
| A fault or a restart in one stack | Does not reach the other. | A restart for v3 stops v2's fleet. A full disk stops both. |
| The way back | Stop the service. | Remove the account, by another change to v2. |
| Cost | One more process and one more port on the hub host. | None on the host. |

**Decided: a second server** (the owner, 2026-12-18). v2 is frozen but for stalls, and the
second column needs a change to it. The server's configuration is made from the contracts'
`hub.toml` files by the kit's layout code, the same code that makes the hub of a
rehearsal. The install unit writes it and starts the service. That is one root step on the
hub host, in the install unit's one reviewed script.

### v3 beside v2 on a host

- **Its own prefix and its own root.** v3's programs, settings, state and trees are under a
  directory of their own. Nothing of v3 is written under v2's.
- **The command.** Both stacks have a command named `hgl-ai`. Until the switch v3's is
  installed as `hgl-ai3`, and v2 keeps the name. Inside a v3 turn the role puts v3's
  directory first, so an agent types `hgl-ai` and the skills need no second name. At the
  switch the name goes to v3 and v2's becomes `hgl-ai2`.
- **Services.** v3's services are installed and stopped. The seats of a host are served by
  one stack, never both. The services that serve no seat can run for both stacks on one
  host, as on the hub host in the pilot: each speaks only to its own hub.
- **The skills.** v2 installs its skill as `hgl-ai` in each vendor's directory of the seat
  user's home (`crates/install/src/skill.rs`), and v3's skills say other things: no agent
  builds or tests in its turn. Every seat of a host reads that one directory. So a host
  changes stack whole. v3's skills are written there when v3's services start on the host,
  and v2's are written back on a return.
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
   and a few seats can go first.

### What must be true first

- Every unit's done test has passed on `main`, and the rehearsal has passed on three nights
  running with every unit real.
- v3 is installed on every host, stopped, and its hub runs.
- **Every repository that the fleet serves has v3's two recipe files.** v2 keeps one recipe
  for each repository, in `recipes/` of hgl-ai, with build and test steps together. v3's
  builder reads `recipe.toml` and its tester `tests.toml`, from the repository itself. To
  v3 a repository with no `units/` directory is one unit, and the two files are at its
  root. They are made from v2's recipe by a converter, and landed in each repository
  through v2, which ignores them.
- **The rules document is filled from v2:** holds, capabilities, the account order, the
  schedules, the controller's text, and the seats and caps of the host files. One command
  of the rules unit reads them from v2 and writes one revision, which the owner can read as
  one commit on the forge.

### Step 1: the pilot

The earlier plan had a day in which v3 decides, sends nothing, and its decisions are
compared with v2's. It is given up. v3's coordinator decides from v3's events, and the
roles and the builders of v2 publish none of them. A comparison would need a translator
from v2's messages to v3's contracts: new code, written for one day.

In its place v3 serves real work, small (the owner, 2026-12-18):

- **One real small repository and two seats.** The repository is `hgl_jetbrains_plugin`
  (the owner, hgl-ai#2413, comment 85311). It leaves v2's list when the pilot starts, and
  its work goes on under v2 until then.
- **The two seats are the work seats that v2 lets go:** an implementor and a reviewer on
  one host. That host leaves v2 whole, by a hold on the host, since its seats read one set
  of skills.
- **The pilot's other roles are seats of v3's own.** What no rule fits goes to the
  controller seat, triage labels a new issue, and some changes need the architect
  ([page 4](4-workflows.md), workflow 1). v2's controller and triage cannot serve the
  pilot's repository: a seat is served by one stack. So v3's rules document has rows for a
  controller, a triage and an architect seat on the pilot's host, on accounts that the
  fleet has. For the pilot's days v2 has one host less.
- **v3 serves them end to end,** with real models: its own bridge, roles, builder, tester,
  lander and deploy.
- **The pilot is over when five tasks have landed with no override and no step by hand.**
  Among them: one that was sent back, one question to the owner answered in the console,
  and one stall that the watcher reported. In the same days deploy rolls one v3 unit on
  the pilot's host.
- **A fault found in the pilot is fixed in its unit,** by v2's fleet, as every v3 change
  is.

That v2 lets go of a repository by a setting alone is read from its code and not yet run.
The pilot's first task proves it with a throwaway repository.

### Step 2: the switch

At a time that the owner names, for every repository at once (the owner, 2026-12-18).
Before it, the install unit brings every stopped host to the release set that the pilot's
host ended on and that the rehearsal last passed. So every host starts one set.

1. **Hold.** v2 holds every seat. Turns that run end. Every task's work is pushed: a tree
   with commits that are not on the forge is pushed or named. v2's landing queue empties.
2. **Stop.** v2's services stop on every host. v2's hub and its trees stay as they are.
3. **Start.** The rules document takes v2's last values, with a hold on every seat. v3's
   services start, and v3's skills are written on each host. The forge adaptor reads every
   open issue and pull request again, and the state unit builds its picture from that.
   Deploy's picture must show every host at the one set before the next step.
4. **Release.** The hold of step 3 is on seats, so the release is by seat. The operator
   clears it for one implementor and one reviewer first, and for the rest when their first
   task has landed.

What v3 does not have after step 3, and what is done about each:

| Only v2's hub held it | After the switch |
| --- | --- |
| A note that was not delivered | The coordinator decides again from the forge. |
| A receipt or a build result that is not on the forge | It is asked again: at most one more review and one more gate for a change in flight. So the switch is made when few are in flight. |
| An open question to the owner | Listed before the hold. Each is answered in v2 or asked again in v3. |
| What each account has left | The seat adaptors read the vendors again. |
| A task's tree | v3 makes its own from the pushed branch. v2's stays on disk until v2 is removed. |

### The way back

The same four steps the other way: v3 holds, v3's services stop, v2's start. v2's hub is as
it was at its stop, and v2 catches up from the forge as it does after an outage today.
What landed under v3 is on `main`, so nothing is undone.

**The recipes on a return.** After the switch a recipe change lands in the repository's two
files, and v2 reads its own copy in `recipes/`. For the seven days a task that changes a
repository's recipe changes v2's copy too. The controller's text says so, and nothing
checks it.

This is not rehearsed: it can only be run by making the switch. It rests on v2 starting
again after a stop, which it does at every upgrade. A stop of days has not been tried.

### When v2 goes

v2 stays installed and stopped. After seven days in which the fleet did not return to it
(the owner, 2026-12-18), its services, its hub and its trees are removed by one task, and
`crates/` and `recipes/` are deleted by the deletion pass that hgl-ai#2356 planned.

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
   (comment 85311). Not taken: the same on a new, empty repository with tasks made for it.
   Not taken: no pilot.
3. **The switch covers every repository at one hold.** Not taken: repository by repository
   over several days.
4. **v2 is removed after seven days with no return.** Not taken: v2 stays until the owner
   says.

## The tasks that follow

Each is filed against hgl-ai#2379. The first five build the rehearsal and can start before
any unit is done.

| Task | Where | Waits for |
| --- | --- | --- |
| hgl-ai#2421: the story's contract, and a `story` example for each contract the first story names | `contracts/` | The four contract tasks |
| hgl-ai#2422: the runner, a story played and expected on a hub | `kit/` | The kit's two tasks |
| hgl-ai#2423: the fake seat | `units/seat-fake/` | The work hosts' contracts, the kit |
| hgl-ai#2424: the first story and the demo repository | `units/deploy/` | The three above |
| hgl-ai#2425: the nightly step `v3-rehearsal` | `recipes/`, `ci/` | The first story |
| hgl-ai#2426: v3's hub and v3 beside v2 on a host | The install unit | The install unit |
| hgl-ai#2427: the converter of a v2 recipe | The builder unit | The contracts of the two files, and how the builder packs a unit's test programs |
| The two files in each served repository | Each repository, through v2 | The converter |
| The other three stories | `units/deploy/`, `units/seat-fake/` | The first story |
| The rules document filled from v2 | The rules unit | The rules unit |
| The pilot | No code | Every unit |
| The switch, as one reviewed script | The install unit | The pilot |
