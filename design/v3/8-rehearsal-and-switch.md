# 8. The rehearsal, v3's hub and the switch

Status: a proposal by the designer, 2026-12-18 (hgl-ai#2413). Not agreed. It rests on three
decisions of the owner of the same day: v3 is built as a stack beside v2, it is built as
fast as the fleet can, and its code is moved from v2 and not written again (hgl-ai#2379).
Four choices on this page are the owner's. They are [at the end](#the-owners-choices), each
with one recommendation.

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
| The story | An ordered list of the messages that must be seen, each by its contract. | `units/deploy/rehearsal.toml` |
| The runner | Starts the parts, plays what is not built, and checks each line of the story. | The kit, beside its player. Deploy's test program calls it. |
| The fake seat | A seat adaptor that runs no model and does what a script says. | `units/seat-fake/` |
| The demo repository | A small repository with one unit that builds and tests in seconds. | `units/deploy/rehearsal/demo/`, pushed to the forge at the start of a run |
| The hub of a run | A server started for the run and thrown away after it, with v3's layout applied. | The kit's hub for tests |
| The forge of a run | The fleet's own forge, in an organisation that only the rehearsal writes. | Made once at install |

Every unit in the run is the real program, as the builder packed it, under its own hub
identity. The forge is the real product and git is real git. The only things that are not
real are the model and the work it would do.

### The story

A line of the story names one message.

```toml
[[line]]
id    = "ready"
is    = "evt.roles.ready.v1"      # the contract
from  = "roles"                   # the unit that owns it
after = ["release-tests-passed"]  # the lines that must be seen first
with  = { repo = "demo", issue = "$issue", head = "$head" }
```

- **A name that starts with `$` is a value that the run makes,** such as a head, a pull
  request number or a build id. It is bound by the first message that carries it, and every
  later line must carry the same value.
- **A line of a real unit is expected.** The runner waits for a message of that contract,
  from that unit's identity, that is valid under its schema and carries the values of
  `with`. A line that is not seen within its time fails the run, and the run names it.
- **A line of a unit that is not in the run is played.** The runner sends it under that
  unit's identity, once the lines in `after` are seen. What it sends is the contract's
  example `ok/story.json`, with the values of `with` put over it.
- **Nothing else is checked.** A real unit may publish more than the story names. The
  story is the least that must happen, so a unit can gain a message without a change here.

The story file has a contract, `file.deploy.rehearsal.v1`, as every file that two units
read does.

The first story, "a change lands and is rolled", in the order of
[page 4](4-workflows.md): an issue is opened on the demo repository; the coordinator
assigns it; the bridge starts a turn; the fake implementor commits a change and asks for a
build; the builder builds and the tester passes the release tests; the role says Ready; the
forge adaptor opens the pull request; the coordinator asks for a review; the fake reviewer
approves; the lander asks for the gate, lands the change and publishes it; the builder
makes the artifact; deploy rolls the demo unit on the run's own host.

Three more stories follow, each a file beside the first: a review that sends the change
back once; a question to the owner that is answered through the owner unit; a stall that
the watcher reports and an override ends. `rehearsal.toml` lists the stories that a pass
needs.

Inside a story the rehearsal that deploy asks for before a roll is played. So a rehearsal
never starts another.

### The fake seat

`units/seat-fake/` is one more seat adaptor. It offers the same two commands as every
vendor's, `run` and `usage`, under the same contract, so the bridge and the roles cannot
tell it from a real one.

It runs no model. It reads the role from the turn's environment, where v2 puts it today
(`HGL_AI_ROLE`), and the note's kind from the prompt, and does what its script says for
that pair:

| Role and note | What the fake seat does |
| --- | --- |
| implementor, `assign` | Writes one file in the task's tree, commits, runs `hgl-ai build run`, then `hgl-ai note send --kind ready`. |
| reviewer, `review` | Sends a receipt that approves. In the second story its first receipt has one finding. |
| implementor, `sendback` | Commits a fix and says Ready again. |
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
   from played to expected.
3. **A failure names one line:** the contract, the unit that owed it and the line before
   it. The fix is in one unit, or it is a missing example in `contracts/`
   ([page 5](5-build-and-change.md)).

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

v3 never uses v2's streams, buckets or identities (hgl-ai#2379, section 3). Two places can
give it a hub of its own.

| | A second server | An account on v2's server |
| --- | --- | --- |
| What it is | One more `nats-server` on the hub host: its own port, data directory, service and credentials. | A new account in the configuration of the server that v2 uses. |
| What it changes in v2 | Nothing. | v2's install writes that configuration whole (`render_conf`, `render_accounts`), so v2's code must learn of v3's account. |
| A fault or a restart in one stack | Does not reach the other. | A restart for v3 stops v2's fleet. A full disk stops both. |
| The way back | Stop the service. | Remove the account, by another change to v2. |
| Cost | One more process and one more port on the hub host. | None on the host. |

**Recommended: a second server.** v2 is frozen but for stalls, and the second column needs
a change to it. The server's configuration is made from the contracts' `hub.toml` files by
the kit's layout code, the same code that makes the hub of a rehearsal. The install unit
writes it and starts the service. That is one root step on the hub host, in the install
unit's one reviewed script.

### v3 beside v2 on a host

- **Its own prefix and its own root.** v3's programs, settings, state and trees are under a
  directory of their own. Nothing of v3 is written under v2's.
- **The command.** Both stacks have a command named `hgl-ai`. Until the switch v3's is
  installed as `hgl-ai3`, and v2 keeps the name. Inside a v3 turn the role puts v3's
  directory first, so an agent types `hgl-ai` and the skills need no second name. At the
  switch the name goes to v3 and v2's becomes `hgl-ai2`.
- **Services.** v3's services are installed and stopped. A host runs the services of one
  stack for a seat, never both.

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

In its place v3 serves real work, small:

- **One repository and two seats,** an implementor and a reviewer on one host. v2 lets go
  of them by its settings: the repository leaves its list and a hold covers the two seats.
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

At a time that the owner names:

1. **Hold.** v2 holds every seat. Turns that run end. Every task's work is pushed: a tree
   with commits that are not on the forge is pushed or named. v2's landing queue empties.
2. **Stop.** v2's services stop on every host. v2's hub and its trees stay as they are.
3. **Start.** The rules document takes v2's last values, with a hold on every seat. v3's
   services start. The forge adaptor reads every open issue and pull request again, and
   the state unit builds its picture from that.
4. **Release.** The operator clears v3's hold one repository at a time, the smallest
   first.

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

This is not rehearsed: it can only be run by making the switch. It rests on v2 starting
again after a stop, which it does at every upgrade. A stop of days has not been tried.

### When v2 goes

v2 stays installed and stopped. After seven days in which the fleet did not return to it,
its services, its hub and its trees are removed by one task, and `crates/` is deleted by
the deletion pass that hgl-ai#2356 planned.

### Not part of the switch

The work on Macs that run without a login (hgl-ai#2036) is parked. v3's install unit moves
v2's install code as it stands, so a Mac needs under v3 what it needs today. What is still
missing is built in the install unit after the switch.

## The owner's choices

1. **v3's hub.** (a) A second server on the hub host. (b) An account on v2's server.
   Recommended: **a**. It changes nothing in v2, and a fault in one stack does not reach
   the other.
2. **The proof before the switch.** (a) A pilot: one real repository and two seats, until
   five tasks land with no step by hand. (b) The same on a new, empty repository with tasks
   made for it. (c) No pilot: the rehearsal, then the switch. Recommended: **a**. Only real
   work with real models shows what the rehearsal cannot, and one small repository limits
   what a fault can cost. The owner names the repository.
3. **The switch itself.** (a) Every repository at one hold. (b) Repository by repository
   over several days, with the seats divided between the stacks. Recommended: **a**. Seats
   serve many repositories, so **b** means running two stacks with half a fleet each, and
   every day of it is a day of two systems to watch.
4. **How long v2 stays.** (a) Seven days with no return, then it is removed. (b) Until the
   owner says. Recommended: **a**.

## The tasks that follow

Each is filed against hgl-ai#2379 and waits for this page to be agreed. The first five
build the rehearsal and can start before any unit is done.

| Task | Where | Waits for |
| --- | --- | --- |
| The story's contract, and a `story` example for each contract the first story names | `contracts/` | The four contract tasks |
| The runner: a story is played and expected on a hub | `kit/` | The kit's two tasks |
| The fake seat | `units/seat-fake/` | The work hosts' contracts, the kit |
| The first story and the demo repository | `units/deploy/` | The three above |
| The nightly step `v3-rehearsal` | `recipes/`, `ci/` | The first story |
| The other three stories | `units/deploy/`, `units/seat-fake/` | The first story |
| The converter of a v2 recipe, and the two files in each served repository | The builder unit, then each repository | The builder unit |
| The rules document filled from v2 | The rules unit | The rules unit |
| v3's hub and v3 beside v2 on a host | The install unit | The install unit; choice 1 |
| The pilot | No code | Every unit; choice 2 |
| The switch, as one reviewed script | The install unit | The pilot; choices 3 and 4 |
