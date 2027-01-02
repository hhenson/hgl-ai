# Shares of the processors, and gates first

## Shares of the processors

While more work wants the processors than there are, `build_cpu_weight` and
`gate_cpu_weight` say who gets how much of them (#6634). They are weights of systemd: they
count only against what runs beside, and idle processors go to whoever asks. Nothing is
counted, reserved or queued, and admission does not look at them.

On Linux the running steps of one build share a slice, `<start>-build_<n>.slice`, inside
the slice of the builder start. It has the weight of a gate if the build is one or if a
gate has joined it, and else that of a build. A gate that joins a running build, or leaves
it, changes the weight of that slice, and no step starts again. The slice of the start has
the sum of the weights of the builds in it, as it alone competes with what is outside. So
each build has its own weight there, however many run: by default 100, and a gate 400,
against the 25 that all author runs together have from cap (`author_cpu_weight`, #6632).
systemd takes at most 10000, so with a higher sum the builds share that. A new build takes
the number of one without running steps. The next start that runs alone drops the slices
and their weights, also those of a start that ended before its first step.

A changed setting counts at once, for running steps too:

    hgl-ai rules set builder.gate_cpu_weight.HOST 800 --reason TEXT

That command needs the setting in `doc.rules.v2` (#6637). Without it the host file sets both.

The figures are not compared with each other, so a gate can be given less than a build.
Outside these slices, with systemd's 100 each inside the slice of the start, are the
commands that the pool does not admit: Git, fetches and the preparation of a checkout. A
lane without a step pool, a step on an SSH remote and a Linux host without systemd scopes
have no weights. Nor has a host whose user manager was not given the `cpu` controller:
systemd takes the setting there, and it does nothing. A weight that systemd refuses is
logged, and tried again at the next change; the step runs all the same.

On macOS both settings are read, checked and shown, and do nothing. There are no such
groups there. A process can only be made to yield, and an ordinary user cannot take that
back, so a running build could not get the weight of a gate that joins it.

## Gates go first

The operator can ask for one pushed change with
`build run --purpose iterate --repo REPO --issue N --head SHA --unit UNIT --steps A,B`.
This runs the named recipe steps with the manual trigger. No gate or automatic
release tests follow. A bridge request may instead name `test.steps` for the
tester. An empty selection is refused.
An implementor's bridge request may leave out both `steps` and `test`.
The unit's default build steps then run, such as format, lint, compile and pack, without a handoff to the tester.
For `kit` and `contracts` they come from the builder's reviewed plan.

A bridge request with the trigger `manual` names its `steps` as an author does, and one with `test.steps` names tests (#7846).
Such a build also runs the steps that its tests need, whatever their `on`, if that has `main` or is absent:

- the step that a named test reads `artifacts/STEP/FILE` from, by that step's `artifacts`. The test's `cwd`, its `run` in order with each `cd` and `tar -xf`, and the `env` of the file and the step tell what it reads;
- the step that makes a program of the pack, such as `tests/unit`, also where a test is named by the bare name of its program. That is the one with `--test unit`, or else the only Cargo step that can make it. A Cargo command without `--message-format=json`, or with other targets alone, puts no such program in the pack. On Windows `tests/unit.exe` of the `pack` step counts as well;
- for a program below a directory that `tar -xf` has filled, in this test or one that it `needs`, the step of that archive, and a step with `--test unit` too. The tester runs the named tests alone, so name the one that unpacks as well;
- each step that one of these, or a named build step, `needs`, also where the step itself runs anyway.

It is refused before a step runs, and the reason names the test, the file and the step, where:

- a step that `manual` names, or that has to be added, does not run on main. One that the change runs anyway can serve a test, unless `steps` leaves it out;
- no step is known to make a file or a program, or its `artifacts` do not surely name it. That a command before it could write it is not known, nor that Cargo makes a second program of one name, such as `variants/1/tests/unit.test`;
- several steps could make a program and not all of them run. Name one in `steps` with `manual`: a list without that is no choice;
- the step is left out by a decision, or a named one is for another platform.

A `needs` entry of another platform is none here, as in any build.
A variable that names no build step's directory is not checked, and neither is a word without a `/`.
A file that the test's own `artifacts` name, and the directory of one, is its output and needs no step, also where a build step has that name.
Placement asks for the SDKs and tools of the added steps where `placement_sources` has the commit.
Otherwise it prefers a builder with the SDKs of all steps of main, and the checkout finds the steps.
`steps` without `manual` keep to their `on`. The operator's `manual` runs exactly the steps it names.
The build is no Ready and answers none: its purpose and the added steps are part of its key.

It waits for a TEST slot as the others do. List, status and log show `TEST`.
Where a worker relay denies the build document, log still returns the bytes
without a label.

`rules set builder.test_slots.HOST.REPO N --reason TEXT` limits these builds
within the host's slots. When another eligible host has a place, placement
avoids a host whose key is missing or zero. Otherwise a build on a host with a
missing or zero key is refused at once as a settings fault (an implementor's
build ends `not-run` with `note.build.v2` so its seat hears it immediately, and
queued builds end the same way if the key drops to zero or is removed). Lowering
the number lets running builds finish.

Two rules by host and repository limit an implementor's builds with `manual`, and no others (#8509).
`builder.author_steps` lists the steps that it may name: another one is refused by its name as the build is accepted, and an empty list allows none.
What a named step or test needs runs without being listed.
`builder.author_step_slots` is how many such builds run at a time within `test_slots`: zero holds them in the queue, and without it `test_slots` alone counts.

A task has at most one `iterate` build of its implementor. Taking one at another head
ends the older one of the same task and life, queued or running, on whichever host. It ends
as `not-run`, and its reason and `superseded_by` name the newer build. If its host is away for
`waits.absent_for`, any peer that takes work ends it. The hub's order of the first requests
tells which is newer (`asked_order`), not a clock or an ID, so a late delivery or a retry of
the older ask ends too, and `again` of it is refused with the same reason. A record
from before `asked_order` goes by the kit's record of its request. Where that is missing too,
neither build ends the other. A build with `measurement` and the
operator's `fresh` stay, as do a gate, a Ready and the builds of other roles.

### No place for an author's build

By default `gate`, `ready` and `artifact` builds go before `iterate` (a host's `queue_order` can rank `iterate` ahead while a TEST slot is free), and `builder.test_slots` caps them too, so an author's own build can wait for hours.
With `waits.author_wait` set, one that is queued for that long ends as `not-run` with the reason `no place on HOST after Ns: hand in, or go on without it`.
What it waits for does not matter: a place, a TEST slot, its checkout, an input of a release or the end of a drain.
The time counts from `started_at`, also over a restart and until a host is chosen ([Placement](placement.md#an-authors-own-build)).
One that has no host by then names `any host` as HOST, and ends at the next look (`waits.look_retry`).
One that is overdue ends so even if a place is free by then or comes free in that moment.

Such an end is an answer.
The record has `note_owed`, the author gets `note.build.v2`, and `again` by the coordinator is refused with the reason.
A builder that ends a pending build of another one puts its own host in the record, and the former one stays in `away` and `moved`.
An end that another builder already wrote and left untold is told by any builder once that one no longer answers, without changing the record's `host`.
The hub keeps the first note of a build (`build-<id>`), and every copy of the event and note carries the record's `host` so the note's body and the record agree even across crashes of both builders (readers accept `note.build.v2` from any builder whose `body.host` matches the record, #8666 and #8667).
Of several attempts at one ask the last one's note counts.
`admitted` tells which that is: how far the hub's events were, and where no event came between two, the place of the request (`req`).
The author or the operator can ask anew.
No note is owed where a newer ask or another build of the same ask answers the author.
With the setting on, the coordinator's retry that has no host yet therefore waits for another build of the same ask, and ends silently once that one has a result.
With the setting on, the operator's `override end` of an author's build is an answer too, with the operator's reason.
`override end --authors HOST` ends each queued build of an author on that host, and `--authors REPO#N` that of one task.
One that has no host yet is ended by the second form only.
One that starts between the listing and its `end` is ended as well.
A builder that does not answer is not asked again for the rest of its builds, and the command goes on with those of other hosts.
Any builder ends those of a retired one, so each of these is asked for.

Set it only once the bridge, roles and state read `note.build.v2` (`contracts/README.md`).
Before that the author would get neither a build nor an answer, so the default is 0.

`health` shows the age of the oldest that waits on the host in `author builds` and warns after `waits.author_late`.
`build resources --json` has the time since when it waits in `oldest_author_at`.

The debugger's `roles run-build` keeps its usual host slot with or without
`--tests`. It needs no TEST slot. No iterate build can supply a gate.

A build gets its checkout and its place on the host together, so a waiting build holds
neither. [Order](../../../design/v3/hosts.md#order) says which build that can start goes
first, and [Until it is built](../../../design/v3/hosts.md#until-it-is-built) has the
defaults and settings of today.
A gate whose checkout is in use changes the order of no other build.
The steps of the pool go in the same order as the builds, by the `rank` in the build's
record: a class, the task's priority and the time asked, by the hub's clock.
So where `queue_order` has Ready first, its steps go before those of a gate, and the steps
of a build past `queue_wait_minutes` go before all others.
A gate also holds back the steps that go after it while it does not fit itself. Any other
step is passed by those that fit until its backfill window expires. A small step passes
only what cannot run now.
During a handover each builder orders its own steps. Ordinary steps of the new one
wait for the queue of the old one.

Artifact and release builds take turns by repository, unit, platform and
architecture across hosts. Each host records its intent before checking for
running builds and earlier intents in hub revision order. A waiting peer
returns its slot and names the build it waits for.
Different units can run together. Each borrows the first free detached task
checkout from 9300000000000000000 upwards, above the signed forge issue
range. These numbers appear in `tree list`. Tree owns the claim as for Ready,
and the builder verifies the exact head and its ancestry on main. The real
landing keeps its own task number for cleanup.

When a landing queues an artifact, older queued ones of that unit, platform and
architecture end at once, on whichever host. So does a running one, unless another
build follows it for the same work or a release still to choose its packages may
need it. A queued artifact is checked again before it starts. A queued submission in
the ownership record counts even before its build record exists. The older build ends
as `not-run` and names the newer build. If its host is away for `waits.absent_for`, any
peer that takes work ends it. One that had passed before its stop keeps the pass.
Explicit retries stay, as those that deploy asks for.
Recipe activation uses the dedicated main checkout. Builds arriving during
the refresh wait without a slot until the recipe has been checked.

Local builds of one gate can use up to `resources.concurrency` places. Once
the first unit verifies the merge and starts execution, units with the same
repository, task, life, head and base can read that checkout together. Each
verifies the source and has its own scratch, logs and output. Additional
readers use cold build directories. Tree keeps the first build as its user
until the last reader finishes cleanup. Remote builders and explicit role
trees keep exclusive access. A queued build waiting for a known holder says
`waits for the checkout of BUILD` with its build ID.

Each reader checks for unresolved writers before using the checkout. A
failed check withdraws the offer and sends pending readers back to the queue.
On restart the builder uses the checkout key in `gate-readers/<build>` to
reclaim that reader's scratch once the writers have settled.
