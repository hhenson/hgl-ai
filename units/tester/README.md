# Tester

Runs the packed programs of a passing unit build. A release run reads
the whole platform recipe in `artifacts/pack/tests.toml`. Nightly ticks
select the suites whose `on` names `nightly` on the newest artifact of
each unit. An artifact built with an omission is passed over, and a unit
whose packed `tests.toml` has no such suite gets no run. A recipe that
cannot be read in time, or that names another repository or unit, does not
cancel the night: the run ends with that reason.
The tick saves its builds and run IDs in a private hub document, and is
then done. The worker reads the recipes beside the service, saves which
runs remain, and queues them. So a builder that is slow or away delays the
night alone. Redelivery and a restart go on from that document even if
newer artifacts have arrived.
Named runs can repeat a test. Only release runs and runs of a
[fixed main](docs/main.md) produce verdicts.

A gate or Ready build of the unit `repository` can have a `test_plan`
(hgl-ai#3548). Its release run then follows that plan in place of each
step's `on`. The tester reads the plan from the build's record, also on a
restart and for `again`. A plan on any other build that a release run tests,
or one that leaves out a step by path where the build names no `compared`
commit, ends the run as not run, with that reason. The plan needs one row for each step of the packed
`tests.toml` for this platform and processor. A name twice, a missing row or
an unknown step ends the run as not run, with that reason. A step left out is
a row `skipped` with the plan's word, and a run that leaves out every step
passes. A step that runs but needs one left out is not run. The run's `full`
is false if a path left out a step (`selection`). A step that only its `on`
left out (`trigger_skip`) keeps it true.

Copied from v2 at `5d60fb4daba39ed7ed9fe02f3c1be9c20906ca61`.
Routing by host and the owner of an automatic test are new in v3 (#2678).
The shared run path uses the landed #2406 port of v2
`d7c9aae8c2aa433fae99d4eed35cde1fc1e745fd`. See #2405 for the split.
Older step recipes with `min_jobs` remain readable.

| v2 source | Tester |
| --- | --- |
| build driver, schedule, admission, step and scripted tests | driver and driver/ |
| build exec, records and orphan handling | exec, cap, container and procs |
| build parse, summary, log, store, live and lock | same modules and parser fixtures |
| build service, jobs and admit | service, lane, plan, admit and integration |
| build-client recipe, summary, flakes, request and store | recipe, client, flakes, plan and service |
| build command | cli and render |

The kit owns delivery. The hub run document holds the frozen ask and
result. During `unskip`, the handler queues the run through the kit's
fenced hub. After a create conflict or lost acknowledgement, event intake
retries transient reads on the hub clock and checks the saved ask.
A compile-only event starts no run. The tester watches build records,
including existing records at startup and after a gap. A kept build's
`gate` names the only run that may test it. The tester checks the compiled
event, claims that ID in the ordinary queue and verifies the packed recipe
against the admission. For `repository` it freezes the admitted plan in the
run and checks it again on recovery. The builder can release the pin when
that run durably ends, including when it ends without a verdict. Neither
`again` nor `fresh` can repeat it. Another run needs a new kept build.

An ordinary handoff starts one run. `doc.tester.built.*` keeps the run's ID under the
event's ID and the build, so the event finds its run also when the builder
publishes it again after the hub's duplicate window (hgl-ai#6295). A run saved
by an older tester has no such document. Its ID has the time of the first
publication, which the tester reads from the first event that the hub keeps under
that ID. That event can be gone, so the tester first looks among the saved runs.
It holds a copy of them with `Hub::doc_hold`, read in batches at its start. Each
lookup misses no run saved before it. It reads what was written since, also when
the last revision read is no longer kept. Only where the kit cannot go on
(kit/README.md), as after a new connection, does it read all runs again. No clock
is compared.
`again` and `fresh` make a run of their own.
The worker claims the run by ID on its own connection. Restart
or redelivery picks up a queued run if the handoff was interrupted.
The admission document points at the run that did the work.

A run for a role answers one seat and one ask, both frozen in `asked`.
`asker` reads them there and refuses a record whose own target, ask or
scope (build, purpose, kind and the rest) says otherwise. A build's record
must hold that role's request with the bridge's stamp. A control seat is known by its name (`notify`),
a worker or topic by its parts (`notify_parts`), never by a rendered name.
Gate, release, artifact and night runs have no asker. A build event is
read by the version it carries and must restate its build's request: the
seat, the ask, the task, the named tests, how often they run and the build
under test (`for`). The request must also be for the unit and the commit
that were built. Only a custom build's commit can differ from its task's
head, as a probe on top of it. An event that does not, that names a test
twice or none, whose build record is missing or invalid, or that leaves no
space for a result in a hub message, is refused: it starts no run and holds
up no later event.
A Ready merged onto main comes as `evt.builder.built.v4`. The run and
`evt.tester.verdict.v2` keep its `head`, `base_sha` and `tree`. The verdict
of any other release run, also of a Ready of the head alone, is v1.
A passing build of a fixed main comes as `evt.builder.built.v5` and reserves its one run ([Fixed main](docs/main.md)).
If that run ends with a verdict, it is v3.
Keep the builder's `waits.ready_mode` at `head` until the readers that
contracts/README.md names under "Ready on current main" are deployed: this
tester, state (hgl-ai#7392), release and deploy (hgl-ai#7506).
While the build record cannot be reached, the kit gives the event again
and takes requests. The start event names the asker. A completed run
sends `note.test` once, as `test-RUN` with the original ask in
`about.ask`, also after reuse,
`again`, `fresh` or a restart. A run that did not run sends no note.

A run whose named tests cannot run ends as not run with the cause
`invalid-request`, and asking again with the same names cannot succeed
(hgl-ai#7431). That is so if a name is no step and no packed program, if its
step is for another platform or processor, or if the run's trigger leaves out
every named step. The reason names each step that gets no run and why, and
lists the steps of this platform and processor. Where the run's record has no
room for all of it, the reason is cut and the run's log has the whole, one name
on each line. The reason then ends with the length of the whole and the first
command to read it. One command shows at most 65,536 bytes, so ask for each
further part by its range, up to that length:
`hgl-ai test log RUN --bytes 0-65536`, then `--bytes 65536-131072` and so on.
If the log could not be saved, the reason ends by saying so, and the rest is
lost. The tester reads the recipe first, so a run with a wrong name fetches no
other file.

Failed test notes carry redacted excerpts from available failed step logs.
Set `HGL_AI_FAILURE_LOG_BYTES` in the tester service environment to change
the total excerpt budget. The default is 24 KiB, and 0 omits excerpts. The
message size limit can reduce the available budget. An excerpt starts with
the reasons of the step's failed tests, in at most the lines that one test
has for them, and ends with the end of its log. A test of an XML report has
its reasons from there, as text without the tags. If the reports give none, the step's log is searched.

On a coordinator retry of a partly completed run, the tester saves the
remaining names in `retry_steps` when it binds `req.tester.again`. The
request identifies the original run. Its frozen selectors stay unchanged.
The tester checks the source record, build, head, platform, packed recipe
revision and plan before counting earlier passes. It follows direct retry
links through fetch and scratch failures before scheduling. A blocked dependent
waits again. A dependency excluded by the plan keeps its consumers blocked
without making their other inputs run again.
The tester reruns prerequisites that changed files or whose
file changes are unknown. It rechecks all consumers of regenerated inputs,
including read-only checks.
A failure survives compaction of oversized results and ends
automatic retries.

A carried row names its original execution in `carried_from` and retains
its flakiness and reported case counts. Older passes with only a combined
count carry together. If one must run again or unfinished output cannot
be separated from that count, the group runs again. Only executed steps contribute
timing and flake samples. Retry durations are compared within the same
remaining step list.

The verdict covers the whole plan in recipe order. Follow `retry_of` for
the original passes and logs, including across successive retries. Landing
and release still require their usual complete proof from that verdict.
A kept gate still permits only one run. Manual `again` repeats the plan.

The result event of an `again` names the run that it retries in `retry_of`. If
that run came from `fresh`, or retries one that did, `replaces` names the
verdict that `fresh` put out of force. `note.test` has no `retry_of`, and has
`replaces` only for `fresh` itself.

The `fresh` override commits when the leader records both the replacement
ID and its frozen submission. If the write acknowledgement is lost, the
tester reserves the ID and retries reading the leader on the hub clock
before answering. If the revision is unchanged, it writes the original
value conditionally at that revision. A refusal then rules out a late
commit of the replacement. Failed successor creation keeps the reservation and
retries the saved submission during service and on restart.

Before `end` or `fresh` acts, the tester saves the original run under
the override request ID. If the kit exits before recording the answer,
the tester drains active work, releases its lock and returns the error.
Redelivery reuses the saved value and retries transient hub failures
before answering. If the command reports an unknown outcome, repeat
the same command with `--id ID` using the printed request ID. Keep the
same `--thread THREAD` if supplied. For a request file, retry with
`test override --request FILE --id ID` using the unchanged file.
Run `test override` alone to list the available ways offline. What gets past which state
is under [Past a stall](#past-a-stall).

For `run`, `again` and `log`, the request deadline stops both in-flight
reads and retries. A `run` or `again` whose submission was saved in time
keeps its answer when it is delivered again after the deadline: the same
run, and no second one. Without a saved submission it is refused as late, and
an expiry marker then shuts out a write that is still on its way.
Before queuing work, `run` and `again` save the submission with the request
ID in a private hub document. After a lost acknowledgement, an empty
read can race a delayed write. At expiry the tester tries to write an
expiry marker under the same condition. If the submission won, the
tester finishes it. If the marker won, it blocks the delayed write and
a renewed request can replace the marker by revision.

Before a binding write the tester indexes the key, host and expected
revision in a private document. The index alone cannot start work.
Startup discovery and retries share a limit of 16 concurrent reads
across bindings and their indexes. An intent can outlive its writer even if no binding was sent.
Unresolved keys share one watch per binding prefix as discovery proceeds.
A held queue write leaves other submissions free to start. The worker logs
their count and oldest age. Reopening the watch recovers missed writes.
While disconnected it also retries direct reads on the hub clock, backing
off from one second to one minute and rotating past stalled reads.
A newer binding revision retires the
intent. The binding itself remains for replay.

While a run create awaits acknowledgement, the tester reads the row to
answer renewals and reject collisions. For an absent row, point reads
continue on the hub clock while a watch opens and waits. The tester
also rechecks the row when setup finishes, even on denial. A visible
row or the writer releasing its permit ends the wait.

Work known to be replaced gives no verdict and no note, pass or fail (hgl-ai#2694). That
goes for the build of the run, the one whose work that build reuses, the build under test
(`for`) with the one that it reuses, and for all of these of the run whose result a run
reuses. A run looks at its own builds before it fetches anything, and at each of them
again before its result is saved. It then ends as not run, with a reason that names the
build. A saved outcome never changes, as its end can be told already. So if the work is
replaced after that, the end is told, a verdict or a note still owed is withheld, also
after a restart, and the record's `reason` starts with `withheld`. The same goes for a run
that `fresh` replaces before all of it is told: the run that replaces it gives the
verdict. The last look comes directly before each send. The hub cannot order a write of a
record against a send, so work that is replaced between the two can still give that one
message.

A result is reused only if its own builds are still in force and the build has the same
`test_plan`. A result of one version answers for no other version. An artifact's or a
release's run that an older tester saved without its version neither gives nor takes a
result. The build whose work is reused must be a pass of the same repository, unit,
platform and processor, and of the same version where both name one. The version that an
artifact's or a release's event names must be the one in the build's record.

The run's record tells where it is (hgl-ai#3878). A run is `queued` until it
has a place on this host, or another run's result. `reason` says
in words which of these it waits for. `queue_position` counts from 1 among the
runs of this host that wait for a place, and a run that waits for a
result has none. The run is then `running`, and `evt.tester.run` says that it
started. A run that ends before that has no such event. A restart takes up the
queued ones again. Independent runs of one task can use separate places
at once. A lock protects changes to the shared parent directory. Updates to
a run record must match its revision.

In the synthetic replay for hgl-ai#6248, 13 different units of one task
arrive together. Each occupies one place for one tick. The old task lock
admits one run at a time. The new queue fills the free places. The test
`queue_times_with_and_without_the_task_lock` sums the time each run waits
to start. Live performance is measured after deployment.

| Free places | Immediate starts before | Immediate starts after | Total wait before (ticks) | Total wait after (ticks) |
| ---: | ---: | ---: | ---: | ---: |
| 1 | 1 | 1 | 78 | 78 |
| 2 | 1 | 2 | 78 | 36 |
| 13 | 1 | 13 | 78 | 0 |

A gate's run that is still `queued` when a newer gate build passes for the same pull
request, unit, platform and processor ends as not run (hgl-ai#4606). Its reason starts
with `replaced` and names that build. Newer is the one that the same sender asked for
later, also if the older one finishes last or the tester restarts in between: the newest
build of each gate is kept in `doc.tester.gate.*`. A run that has begun goes on, and so
does one asked for by hand (`again`, `fresh`). This queue rule leaves Ready runs alone.

The lander can also stop queued and running tests of a failed gate or an older PR head,
including Ready tests of that head. A saved `doc.lander.cancel.<build>` stops a late
handoff and a coordinator retry. A manual retry can still run.

While it runs, `steps` has a row for each step that runs or has ended, and from
the first row on each one that the plan leaves out, `skipped` with its word.
`total_steps` counts those too. The rows are written beside the program. If the
hub is slow the newest rows replace those not yet written, so a short step can
show only its end. A run that ends without a result keeps its last rows, and a
step that ran is then `stopped`.

`usual_ms` says how long such a run usually takes. It is the median `wall_ms`
of the passes in the hub's records that ran the same tests on this host, by the
same `tests.toml`, as often and with the same steps left out. A role's own tests
are compared within one build only. Without such a pass the field is absent. It
is worked out beside the program, so a run that ends at once can lack it.

Progress is sent beside the run, in order and under fixed IDs. While the
program runs, an event the hub did not take is retried on the hub clock.
The first update, suite changes and final counts bypass the rate limit.
Between those events, the newest ordinary update replaces earlier pending updates.
A suite that ends without a start is counted out of `suites_left` too.
Final counts that the last update already stated are not sent again.
At the program's end each one left gets one attempt, all of them within
`progress_wait_seconds`, and is then dropped. None of this can change the
outcome or stop the program.

Each run saves its outcome before releasing its workspace. Failed sends retry on
the hub clock. A stop waits for a send under way before the tester lets
the run go, and leaves later retries to the next start or to the tester that took over. Restart restores
a saved final summary, finishes pending sends and ends interrupted work as not run. A recorded task closure
also ends pending runs during recovery or publication retry. Recovery waits for cap's
private result when the test may have started. Before authorizing the
test, the launcher atomically replaces the setup record. A surviving
setup record proves the test was never authorized, so recovery can
release the claim once cap exits. Ambiguous records still block startup, and the error
names them. A record also names the start of the host in which its command ran, so
`hgl-ai restart HOST` (or a reboot by hand) clears each one from before it.

On Linux and macOS a step's `run` in `tests.toml` is no shell script. It has these forms,
joined by `&&`, and the last one is a program:

- `cd DIR`
- `tar -xf artifacts/PATH`, which unpacks the whole archive. Names of members after the
  path are not accepted: put what a step needs alone into an archive of its own.
  A link in the workspace that leads out of it, or would if its target were there, is
  refused before and after. The reason names the path and the cause, and the prerequisite
  where one left it: a link of the pack or of the archive has none. Any other link stops no
  step, also one that leads nowhere (hgl-ai#7509).
- a program with a slash in its name, such as `tests/check` or `./check`, with its
  arguments. Quotes work as in a shell, but the word `&&` always joins two parts, also in
  quotes: no argument can be `&&`. Variables, patterns and pipes do not work.

Each path is relative and has no `..`. Before the first step starts, the tester checks the
command of every step that is due (hgl-ai#7140). If one cannot start, its step
fails. A run of a [fixed main](docs/main.md) then goes on with the steps that do not need that
one, and fails at its end. Any other run fails at once and no step runs. The reason of the step names the part that is not accepted, by its text
or its number, and these forms. It is the number where the part can have an absolute path.
That is a result as any other, and the run is not asked for again. In a request for
[named programs](#named-programs-for-stack-diagnosis) such a program is `not_run` instead.
On Windows `run` is [PowerShell](#windows-x64), and this check does not apply.

A step whose `run` names a file or directory that the pack does not have fails at
once, and the reason names it (hgl-ai#4213). The cause is in the change, so the
worker that asked gets this result as any other, and no retry is made. A step that
cannot start for another reason (the host, a need) is not run. A file that a step leaves and the tester does not keep is
in the tester's log with its size and the limit, and in the step's reason where
it was a report that the verdict needs.

The first SIGTERM or SIGINT stops the tester gently (hgl-ai#4091). It takes no
more messages and starts no more tests. A stop takes precedence over a
simultaneous offer. A run still fetching its pack or the build under test
interrupts the read and waits for any local copy to stop. It removes partial
files, clears fetch progress and returns to the queue with its original ID.
The next tester keeps the admission claim and sends no duplicate start event.
This also applies while the service is still announcing its start. If the hub
loses the reply to the queue write, the tester reconciles the run record
before deciding whether work remains.
A run past preparation finishes and sends its result. The tester then exits
with code 0. A run waiting for a place or another run's result stays
`queued`, and the next start takes it up,
as it does a night's plan. The log names the runs that the exit waits for. No
limit of the tester ends that wait: each step has its own time limit. A second
signal ends the running tests as not run (`ended`). So does a failure of the
service itself, also for the runs that wait.
A service manager must send the signal to the tester alone and give it that
time. With systemd that is `KillMode=mixed` and a long `TimeoutStopSec`. By
default systemd also signals each cap, which ends its step, and kills after 90
seconds.

One tester takes work in a `root` at a time, by the lock on `tester.work` (on Windows
`tester.lock`). One that starts while another has the lock is a standby: it sends its `up` and answers `health`, whose
`standby` check says so, and takes no event and no other request. It gives such a
request back, for the other tester or for itself later. Once the lock is free the
standby takes it, ends the commands that a dead tester left, and only then takes
work, first the runs that are still `queued`. A signal ends a standby at once. A tester that is
ending the commands that were left finishes that first, and keeps the lock until then
(hgl-ai#4642). A standby that cannot take
over, as where a launch record proves nothing, ends with the error.

**In a roll the new tester starts tests while the old one finishes its own**
(hgl-ai#7288). The old one gives `tester.work` up once all that it still has are runs
past their preparation. It keeps the file of each such run, `live/<run>` below
`root`, until the result is sent and the scratch is removed. The new tester:

- counts those runs against the places of the host and shows them in `test resources`.
  With one place the next run waits. With two, another one starts. Which kind of place
  such a run has is not known, so it gets an ordinary one as soon as one is free. A run
  whose steps have ended keeps no place while its result is still to be sent. The old
  tester notes that end in `live/.done-<run>`, and the new one looks there each second: the
  hub can be away, and a result on it can be of another host that took the run over.
  Without a memory pool no run starts beside one of these, whatever the places. The new
  tester also writes that row from then on;
- looks before each start of a run and of a step, under the step pool gate before
  discounting any dead ledger, and each second while earlier runs are held or a local cap
  loss is pending, whether any tester lost one of its commands: a cap that ended without a
  valid result or with a status mismatch. Where the saved cap result proves exit, recovery
  clears the record while live runs keep `live/<run>`, and both testers resume without a
  restart. Where nothing proves exit, all live testers block launches, retain claims and
  report the required restart in `health`;
- leaves each of them alone and serves its log. When the old tester lets one go, also by
  its death, the new one ends the commands that were left, frees the place, and ends the
  run or finishes its sends as after a restart. It also starts the retry of a gate that the
  old one queued for a withheld result, or ends it if the gate's run is closed. While it
  cannot read what was left, no test starts, no step that waits for its permit gets it, `health` says so, and it looks again
  each second. Where a command that was left may still run, the same holds until the host is
  restarted. The other runs stay queued, but a release without a step to run settles;
- has the old tester end them (hgl-ai#7289), as below. The output of a run whose task is over
  is removed once that run is let go, by the next start where this tester has ended;
- removes no scratch but that of the runs that it takes over, and mounts none. The next
  start that finds no such run does both.

A `cancel` of the lander, `override end` and the end of a task reach such a run through
`doc.tester.end.RUN`. The new tester writes it, and the old one watches for it from when it
gives the work up. It then stops the steps, saves the run as not run and removes the document.
`ending` in the run's own record is written first. It makes a result that is still being written
fail. It also holds where the document is not written or the host goes away, and keeps a placed
Ready from being built again. A start removes the documents of runs that are over.

- `cancel` is answered once the end is on the hub. `override end` is answered once the run has ended: until then
  the kit gives the request again, and other requests go on. A version from before hgl-ai#7289
  does not watch, so there the answer comes when the steps have ended.
- A result that was saved before stands, and `override end` is then refused.
- If the old tester dies first, the new one ends the run, also where a pass was left on the
  disk. A run that went back to the queue does not start.
- All testers of a host share one lock for each task, `live/.task-<digest>`, or for the
  run where it has no task. A close decision, a new assignment, an end and the save of a result
  take it. A close decision marks the runs as closed before the task. So
  after any of these no step of the run starts and no pass is saved, also once the task is open
  again. A step that waits for the memory of the host is in the way of no end.
- An end holds the lock `live/.launch-RUN` while it leaves the file `.end-RUN` and writes
  to the hub. Until the hub has answered, no step of the run starts. Where the hub refuses the
  write, the file goes and the run goes on. Where no answer comes, or the new tester dies, the
  file stays. The next step then reads the run and, if that goes on, writes it anew, so that a
  late write of the end is refused. Then it removes the file and starts.
- A step that finds such an end when its cap has started gives the cap back. It asks for a new
  one once the matter is settled, so none of this counts as time of the step.
- `override end` is refused only where nothing of it is on the hub or can still get there. Until
  that is known the kit gives the request again. `cancel` is neither
  accepted nor refused until then, and comes again in the same way. Other requests go on. The
  reason that the lander has saved keeps each further step from starting meanwhile.
- Where the file cannot be written, the end of this run is not written to the hub, and the
  caller is told. A close decision can have ended other runs of its task by then. It is given
  again.
- Where the document cannot be written, `cancel` is accepted all the same, and the new tester
  or the next one tries again until the old one hears of it.
- After it gave the work up, the old tester asks the hub before each step whether the run goes
  on, and before the time of the step counts. While the hub is away, such a step waits. Steps
  that run go on.

The old tester keeps the lock to its end, as before, where one of these is so:

- there is no memory pool (`resources.concurrency` is 0) and more than one run at a time
  is allowed, `short_slots` included. The pool counts the steps of both testers;
- no standby waits that says that it can do this. An older version does not, also one from
  before hgl-ai#8186, which does not say in turn that it lost a command. Nor does one
  with another `scratch` directory, or with a pool where this one has none. Another
  `scratch_memory_gib` keeps nothing: the new tester takes its own off the pool at once, or
  the size of the disk in memory that is mounted there if that is larger, and a Mac makes a
  disk that is not there yet at the next start that finds no such run;
- a request for [named programs](#named-programs-for-stack-diagnosis) still runs;
- on Windows.

Whoever takes work next looks for itself. A tester reads in `live/.beside-<run>` whether it can
work beside each run that goes on (and waits for any pre-kit run still held in `logs.live/`), and stays a standby until those that it cannot have ended.
A version from before hgl-ai#7288 does not look. It needs `tester.lock` alone, and each newer
tester holds that, shared, to its own end. So the older one starts nothing until no newer
tester is left, also after a kill and in a roll back.

When a fetch stops before its first step, the tester removes partial files
and marks the run for return in the host index. It allows up to five seconds
for the queue update. If the hub stays unavailable, the next lock holder
uses the marker to return the run without publishing a verdict. It starts
other queued work without waiting for that update. While steps drain, the
outgoing slot rechecks uncertain writes and counts each confirmed return
once. A new attempt or a final outcome clears the marker.

During hand-over, `test resources` and `test status RUN` show the outgoing
process ID and the run IDs it still holds. When an older tester reports only
counts, the standby reads the live locks and checks which runs have started.
The standby keeps its marker separate from the counts and refreshes it
every 10 seconds. After 30 seconds without a refresh, the commands show
the run's own queue reason again.

The host row records when a queue first has a free place and resets that
time on a step start. Its `queue_stall_seconds` field carries the effective
alert threshold. The tester uses `tester.queue_stall_seconds.HOST` from rules
when set, then `[tester]` on the host, then the default of 180 seconds.
Zero disables the alert.

Each step starts by the tester's own program, inside cap. The tester keeps a copy of itself
for that, in `program` of its `root`, from its start to its end. So a roll that replaces the
installed program changes nothing for the steps of the old tester (hgl-ai#6190). A start
removes the copies that no tester holds, and nothing else there. It also tries its own copy
once, before it takes work. If it cannot make, lock or run one, as where `root` is mounted
`noexec`, it ends with the error, and in a roll the old tester stays.

A step that fails is tried once more. If a stop cuts off that retry, the step
keeps the exit, errors, tests and log of its first attempt, and its reason ends
in `the retry was stopped`. It counts as failed if another step's failure
stopped it, and as `stopped` if the whole run was stopped (hgl-ai#3856).

The result of a failed step names its failed tests in `tests.failures`, also where the
recipe names no `parser` or the wrong one: the log is then read as `cargo test`, `ctest`,
`pytest` and `hgl test` output (hgl-ai#4205). A `message` is the reason, and below it what
the test printed that says why, masked as a log reply is (hgl-ai#7234, `src/reason.rs`):
- first the blocks that begin with a panic, a `FAILED` case, an error of a compiler or a
  build tool, a failed check or a Python error, in the order of the log. Each has at most 8
  lines, and gives 2 before any gives more;
- then `[the last lines]`, without blank lines, passed cases, warnings and progress;
- then one line with the number of blocks, what was left out, and the command that shows
  this test's own output, with its byte range. One reply has at most 64 KiB, so for a
  longer output the line names the range that is left.

A `left:` and `right:` that are too long show the part around their first difference. Where
no block is found, the last lines are shown without warnings, and the closing line says so.
If no failed test can be read, the step itself is the one failure, under its own name and
with its own output.
In a run of a [fixed main](docs/main.md#the-result) that failure is only named in
`tests.failures`: `tests.failed` counts the cases that the steps reported, and can be 0.
In any other run it counts as one, so `tests.failed` is never 0 in a run that failed by a
step; for such a step it is the least that failed. A result names up to 20 tests of each
step. `start` and `end` say where the whole output is, for `hgl-ai test log`. A result too
large for a hub message gives up these lines first: the reasons after the others, then the
closing line, and the names last.

For readers of saved messages (hgl-ai#7237), the final line begins, for example,
`[reasons 5, shown 2; parser 1; block lines 3,1; left out:`. Skip the first line if
`parser 1` (a separate parser message), none if `parser 0`. The next three lines form
the first block and the next one the second. The counts describe the masked lines
still present after each reduction, including a partial last block. `shown 0` gives
`block lines -`. Any remaining lines before the footer are the last output with its
marker. A `[no reason found; lines before these N; parser P; left out:` footer has
the same parser flag and only last output, without a marker. A message reduced to
its first line alone carries no block information.

The first permit starts cap. Its inner launcher reports readiness and
waits for a second permit before starting a test. Cancellation before
readiness closes the permit pipe. Later cancellation signals cap.
The tester records program exits separately from launch errors.

A suite shares 64 MiB of log space across attempts. Lost output makes
an otherwise passing attempt inconclusive. If the joined output of a repeated
step cannot be saved, its row names no log and its ranges into it are 0-0. The same applies to JUnit
and Catch2 when a matching XML report is missing during collection,
unreadable or truncated. A flaky pass requires complete evidence from
both attempts and a fresh pass for each failed XML case. A report that
an attempt finds in its workspace, from the pack or a prerequisite, and
does not write again judges no attempt. One that could not be read before
the attempt makes its evidence incomplete, unless the attempt replaces it. A step gets the changes of its
prerequisites in this run: one that `--steps` leaves out hands nothing on,
not even from the steps that it needs. Matching uses
suite, class and case names with XML attribute whitespace normalized
before character references are decoded. Anonymous `<testsuites>`
wrappers leave the suite identity unchanged. Each failed case needs a
nonblank name and must occur exactly once per attempt across inline
and saved XML. A report can be copied into the failed report's
path, so a matching path cannot resolve duplicate identities. An otherwise
passing retry with ambiguous evidence is inconclusive. Separate XML
elements retain their own results and byte ranges.

A saved XML report must have one suite root. Inline reports may appear
between log messages. A suite inside a diagnostic element makes the
evidence incomplete and contributes no cases. Standalone XML comments,
processing instructions and CDATA can span lines. After ordinary log text, those spans and
diagnostic quotes must close on the same line. A processing instruction
or CDATA span in such a message cannot safely hide markup. Ambiguous
framing makes the evidence incomplete. The tester resumes after a known
terminator to report independent failures, even on the same line. Earlier
errors leave later standalone spans opaque. The tester stops reading a
source at a DTD or other unsupported declaration and never expands
declared entities.

A raw `<` in an attribute always makes the evidence incomplete. The
reader preserves the first close of the damaged element or an ancestor
when a following report tag owns a pair of attribute quotes. The outer
diagnostic can still be open, so any examples inside it stay hidden.
For an escaped quote the reader treats the damaged prefix as text and
checks the disputed span and the diagnostic's end on the same line.
Each element opened in that span must close there. A nonempty diagnostic
needs its own matching close.

The host keeps the full report inventory and streams individual entries
from a separate index when status exceeds 4 MiB. Shared diagnostics use
a short reference for report paths that would be clipped or redacted.
No shared text names the tester's root, and a reason names no path of the host.
Pass the published source unchanged to `hgl-ai test log --step`.

## Commands

`hgl-ai test list [UNIT] [--repo REPO] [--status STATUS] [--platform PLATFORM] [--host HOST] [--purpose PURPOSE] [--limit N]`
lists test runs from `doc.tester.run.*` in ascending run-ID order, one line each: ID, status,
repository, unit, platform, host, purpose and start time, with `-` for what a run does not
have. `--json` gives the array of whole run documents, `[]` when none matches. `--status`
accepts `queued`, `paused`, `running`, `pass`, `fail`, `not-run` or `stopped`; `--platform`
accepts an operating system (`linux`, `macos`, `windows`) or `<os>-<arch>` (`linux-x86_64`,
`macos-arm64`, `macos-aarch64`); `--host` takes the host that the run is on; `--purpose`
accepts `iterate`, `ready`, `gate`, `custom`, `release`, `artifact` or `nightly`; `--limit`
takes a positive integer and keeps the last `N` matching runs. The tester reads
records from the newest ID back until it has enough matches.

`hgl-ai test status RUN` shows one run: ID, repository, unit, commit, host, platform, state
and duration, then each step, the first errors and failing tests, where their log is, and the
command that [gets past the state](#past-a-stall). `--json` gives the whole run document with
that command as `way_out`.

`hgl-ai test speed [UNIT] [--platform PLATFORM]` summarizes measured durations (`count`,
`median_ms`, `p90_ms`, `max_ms`, `hosts`, and per-step `steps` timings) of passed runs that
were neither reused nor replaced, grouped by `<repo>/<unit>/<platform>-<arch>`. Only executed
passing steps with a recorded `wall_ms` count toward per-step timings; partial retries are
omitted from whole-run timings, and runs or steps without `wall_ms` are omitted rather than
counted as zero.

`hgl-ai test flakes [UNIT] [--repo REPO] [--unit UNIT] [--platform PLATFORM] [--step STEP] [--limit N]`
shows how often each step passed only on a later attempt in the last seven days: repository,
unit, platform, step, flakes and runs, and the rate. The highest rate comes first, then by
name. `UNIT` and `--unit` are the same, so only one of them can be given. `--platform` is as
for `list`; with a processor only its runs count. `--limit` keeps the first `N` rates of all
units together. `move to integration` marks a rate above the recipe's `flakes` policy. With
`--json` the rates are grouped by `<repo>/<unit>`, in the same order in each group.

`hgl-ai test resources [HOST]` has a line for each host with the memory for steps and the
main [figures in force](#the-memory-that-a-step-reserves), then what was refused of the
rules. `--json` gives the whole rows.

These commands support `--json` and reject malformed or unknown options with exit status 2.

## In a seat's turn

Each command but `serve`, `recipe` and `health` takes its hub from the kit
(hgl-ai#3675): in a turn that is the turn's relay, and no host file is read. Roles decides
what a turn may send. An `again` without an answer says that its outcome is unknown and
names the request.

A worker reads the logs of its own task alone (hgl-ai#4334): the run that it names must be
of its task. A reused result is read under the ID of the task's own run. An artifact,
release, nightly or rehearsal run is of no task. A control seat, a topic and the operator
read any log. A `log` for a step that has none is refused with the names of the steps that
have one. Once a task is closed, a log that is removed already is answered as gone with
its task, also while other files of the run are left. `hgl-ai test --help` prints the commands and reads no settings.

## A tester on each host

Each host can have a tester with a hub identity of its own, `tester.<host>`
(#2680 makes the switch, and nothing here does). `[tester] host` must be that
host, or the start is refused. Each host file names every other tester:

```toml
[tester.peers.HOST]
platform = "macos"   # or linux
arch = "aarch64"     # or x86_64
```

`peers` is a setting like the figures below: read again before each use, the
last good value kept, and shown in `health`. With the one identity `tester` it
is not used, so it can be written before the switch. A tester that a host file
does not name is unknown there: that host would end its artifacts as not run.

- Only a tester of the artifact's OS and processor takes a new run. An SDK
  or a tool does not count.
- A Ready with `ready_placement` on the build runs its automatic release
  test on the same host. Any tester can save that claim. Only its owner
  can execute it. Reuse stays on that host and a failed local file offer
  never falls back to pack bytes over the hub. Local file offers require
  Unix. Keep Windows out of placement until it supports local transfer.
  The claim watch starts work saved by a peer even before the built event
  reaches the owner. A fence covers every retry of that ask and build.
  `doc.tester.ready.*` names the one live run of each ask and build. Only
  that run can start, state a result or be fenced. Another retry takes its
  place once it has ended with no fence and no result in force.
- Every tester receives each build event and tick. For other automatic
  runs, among compatible testers,
  placement prefers a live host with a free slot, then lower one-minute load,
  then fewer slots in use. A missing usage count falls back to unfinished runs.
  The preferred tester can claim the run or platform plan immediately. Each
  other recipient allows one second per tester ahead of it in that order.
  A saved claim ends the wait.
  The saved owner keeps it through replays and short stops. If no known tester can
  run the artifact, one of them ends the run as not run.
  Testers also watch published passing gate builds with tests. After an
  event expires, a missing run uses the original request and the same
  claim and cancellation records as live delivery. The build finish time
  (or start time) supplies only the run ID prefix if publication time is lost.
- A tick has one plan for each platform, `doc.tester.nightly.<tick>.<os>-<arch>`.
  The owner saves its claim before scanning the build history. Only that
  tester selects the builds, resuming an interrupted selection on restart.
  It refreshes a held copy of the builds for each new selection, checking
  again for omissions and replacements.
  A tick that was planned under the one identity is not planned again.
- A new `run` request without a host uses the same placement order. The kit
  routes `log` to the host with the log and `again` to the run's owner. If the
  owner is gone or cannot run the artifact, `again` uses placement too.
  A request that names a host that cannot run the artifact is refused.
- `test override end` and `fresh` address the run's own tester. The kit does
  not pass an override on. One sent without a host can reach another tester,
  which refuses it and changes nothing of the run, unless that one is gone
  ([Past a stall](#past-a-stall)).
- Each read of an artifact names the host that did the build's work, also for a
  build that reuses another's (hgl-ai#4855). So no builder passes it on, and the
  hub keeps no `request-host` document for it.
  On Linux and macOS a tester on the builder's host opens the file read-only,
  clones it where possible and hashes its private copy. If it cannot verify
  the file it asks for bytes.
  The installer pairs the tester's `test` root with `build` under the same
  service base. For other layouts set `builder_root` in `[tester]` to the
  local builder's absolute service root. Without either binding, or with
  a symlink in the path, the tester uses pieces.
  Windows testers and testers on other hosts always request pieces. Each
  piece carries up to 512 KiB, or 64 KiB with Windows or older builders.
  During transfer `test status` shows the file number and count, then bytes
  copied and size for that file.

A compatible tester watches queued and running tests and unfinished nightly plans
of configured peers. After as many missed beats as the peer states in `silent_after`
of its sign of life (three if absent) it waits another `peer_grace_seconds`
(1 to 86400, default 300, in `[tester]`). The hub dates both the sign of life and
the latest claim write. Grace starts at the later of sign expiry and that write,
or at the write alone if there is no sign. Checks repeat at most 30 seconds apart
while the hub answers. The first tester to update that revision takes over.

For a placed Ready the same grace applies. A peer on any platform can
end the pending run at its current revision with `ready_rebuild`. A later
result or `again` cannot revive it. Builder follows that record to rebuild
elsewhere under the original ask. A closed, cancelled or replaced run
does not call for a rebuild. A build that was replaced by such a fence still
serves the Ready of another ask that reuses it. A closure marks the claims of all testers
before its tombstone, so a fence or a start that is being written loses.
Each claim keeps in `opening` the stream place of the decision that had last
given its task out. A claim from before the last closure ends without a start
or a rebuild, marked or not, also once the task is given out again. A claim
made since then is left alone, and does not wait for an older one to settle.

On ordinary takeover the run keeps its ID, original ask, retry links and start notification. Its
`claims` list records previous owners, revisions, states and transfer times.
The new owner runs interrupted tests from the beginning. A former owner's late
result cannot replace the current attempt. Each attempt has its own progress IDs
and logs. A former owner that missed task closure drains its old job and removes
that run's output on reconnect or restart, even if the task has reopened. Its
output of a gate retry whose gate run is closed goes on restart, or once an earlier
tester lets the retry go, marked itself or not.
Cleanup retries separately for each run so other claims can still transfer.

A nightly plan keeps its saved selection. Older claims and selections too large
to fit beside a transfer are linked from the plan to immutable
`doc.tester.night-data` documents. The hub revision of a child's creation
determines which host owned the plan at that point. Assignment follows the
saved revisions back across transfers if needed. Already assigned children keep
their own claims. A request already passed to a stopped host still waits for it.

## Past a stall

`test status RUN` names in `way_out` the command that gets past the run's state, and a
refusal names it too. For a run that waits for another one that is the other's.

- `override end RUN` ends a run that waits or runs, and `again` then runs it anew.
- `override fresh RUN` replaces a verdict that came from the host or from chance.
- Another tester acts for one that will not come back (hgl-ai#4311). Take that one out of
  `[tester.peers]` on the other's host, and send `override end RUN --host HOST`, where HOST
  is that other one. With one identity for the unit there is nothing to take out. The kit's
  sign of life, `doc.tester.alive.<host>`, must have stopped, for as many of its beats as it
  states in `silent_after` (three if absent) by the hub's clock. `again` then places
  the run at a tester that can run it. `fresh` does the same for a verdict. `end` also ends
  a run that such a tester's `fresh` promised and never queued. Each attempt to
  write looks for that tester again. A change that was made stays made: the same
  request asked again (`--id`) goes where it went first and says so, also once that
  tester is back.
- After a cap that ended without its result no test starts, and the check `cap recovery`
  of `health` says so. `hgl-ai restart HOST` clears that.
- A task that is over has its runs ended. Once the coordinator gives it out again, after
  its issue was opened again, they count again: an applied `assign`, `sendback`, `review`,
  `debug` or `write-tests` that comes after the closure lifts it. A closure from before the
  latest of these changes nothing, also when `unskip` gives it late (hgl-ai#4642).
- `override skip MESSAGE` sets aside a message that the tester cannot get past.

## Reading a build resource

On Linux and macOS a test step can ask for a directory from the build under test.

```toml
needs = ["resource:support_lib/plain"]
env = { SUPPORT_DIR = "${HGL_AI_RESOURCE_SUPPORT_LIB}" }
```

Omit `/plain` when the build lists only one mode for that name. The tester
checks the tar's SHA-256 and gives the step read access to the extracted
directory. Archives may contain directories and regular files. Runs can
share a directory while their input key and archive digest agree.

If the tester cannot supply the directory, the step still runs. Both variables
above stay unset. The step log gives the reason. The step's `resources` in the
run record lists each resource with its key when taken or its reason when missing.

## Reusing test output on one host

On Linux and macOS, opt in by setting an environment value in `tests.toml`
(top-level `[env]` or a step's `env`) to `$HGL_AI_REUSE_DIR` or
`${HGL_AI_REUSE_DIR}`. Where reuse is unavailable, the variable is omitted.

```toml
[[step]]
name = "suite"
run = "tests/check"
env = { CACHE = "${HGL_AI_REUSE_DIR}" }
```

Both variables give the absolute path of a private, writable directory in
this attempt's scratch. The step gets a fresh copy of the repository's
eligible entries. Other steps get no access by default. This adds no cap
grant and is independent of the read-only build resources above.

Choose a key of 64 lowercase hexadecimal characters covering all inputs,
including the toolchain and target. On a miss, populate a directory such as
`.making-one` in the same directory and rename it to the key when complete.
Use ordinary directories and regular files without links, at most 64
directory levels including the key. Files keep owner execute permission.
If two names coincide on the destination filesystem, Tester discards
the whole copy of that key.
Treat any miss as a cold start.

Every opted-in packed run can read. Tester saves new keys from the final
attempt of a passing step in a release run of a main artifact or release
build, including a nightly run of that artifact. The build must have its
own work, no omission, and equal head and base. Runs testing a different
build, named runs, Ready and gates cannot publish. Edits to existing keys
stay private. Tester copies new entries to staging and renames them under
a lock. The first complete publication wins.

The host keeps entries under `test-reuse` in the tester root, outside
task and run cleanup. The maximum age defaults to seven days (604800 seconds).
Set `tester.reuse_seconds.HOST` in rules for new runs. Zero disables
reuse and saving. Each opted-in step sweeps abandoned staging directories
and expired entries across repositories. Expired entries miss for new
readers. Each step lists the repository and keys it holds through retries.
Cleanup can remove an expired entry on the first sweep after its last
reader finishes, even while other keys are in use. All steps in one
process share one lock per store. After a crash the next sweep discards
the abandoned lists.

## Named programs for stack diagnosis

The lander sends `req.tester.programs.v2` with the build, tree, stack
generation and unique program names. The tester checks the compiled proof
and reservation again when a place opens. A released or expired reservation
or missing pack gives `build_not_kept`. Version 1 still accepts a build
and program names without the stack fields.

Set `program_slots` in `[tester]` to limit concurrent requests on this host
(default 2, range 1 to 16, applied at startup). Each uses an ordinary place
behind waiting gates. Use `tester.program_names.HOST` in rules to limit names per request
(default 32, range 1 to 256).

A request runs each selected program once with its prerequisites. Kept
packs share a local copy until expiry. Every run gets a private workspace.
A single runner opting into program selection can also take individual
identifiers such as `crate:lists`. The answer lists each name as `passed`,
`failed` or `not_run`. The tester publishes named start and end events.
The request journal keeps findings through redelivery. After a restart or
`test override end RUN`, unfinished names get `not_run`. These requests
write no gate run or verdict.

## Retrying failed programs in a packed step

A packed runner can set `env = { HGL_AI_RETRY_PROGRAMS = "1" }` on its
step in `tests.toml`. The step must use a parser other than `junit` or
`catch2`.

Before starting any program, write the first line
`hgl-test-programs-plan ["crate:lists","crate:length"]` with the full
selection calculated from the pack and the step's arguments. Use unique,
stable identifiers with up to 128 ASCII letters, digits, underscores,
colons, dots or hyphens. Write one result per completed program, such as
`hgl-test-program ["crate:lists",false]`. The Boolean reports whether the
program passed. After every selected program has finished, end with
`hgl-test-programs-complete N`, where `N` counts the selected programs.
Exit nonzero if any program failed.

The runner owns these three record prefixes. Capture both stdout and
stderr from each child program. When forwarding a child line that begins
with a reserved prefix, prepend `> ` to it. Write the records and forwarded
child output through the same stream so records have their own lines and
the plan and completion lines stay in order.

On an automatic retry the same step receives `HGL_AI_RETRY_PROGRAM_IDS`,
a JSON array of failed identifiers. The encoded array can contain up to
8192 bytes, including JSON punctuation. Run only that selection and exit
nonzero as soon as a program fails again. A passing retry must report
every selected program passing and end with their count. An incomplete
first report, interrupted retry, or incomplete retry pass leaves the
first failure in place.

## Jobs for a test step

Each host starts with `concurrency` slots (at least one). Set
`tester.slots.HOST` live to let more runs start immediately or let
existing work finish before filling a smaller limit. A free slot takes work
regardless of processor use. Among eligible hosts with free slots, prefer
the lowest one-minute load. Missing readings do not block work.

A release that selects nothing settles without a slot after the tester verifies
the packed recipe with the usual artifact retries. A Ready without an explicit
plan checks for train-only steps after reuse lookup, while its queue entry leaves
places available to other runs. Runnable work carries the verified recipe into
pack preparation while the builder record still matches.

[Hosts, places and order](../../design/v3/hosts.md#order) has the order in which waiting
runs take places, and [what holds until it is built](../../design/v3/hosts.md#until-it-is-built).

`short_slots` (default 1) adds places beside `slots` for runs that usually
take at most `short_minutes` (default 6). The ordinary place count is independent
of the short lane. The former single extra place could serve only one run at
a time, and a recipe edit removed its earlier duration evidence.

- Admission uses the median time of matching passes on this host. If there is
  no pass for the current recipe revision, the tester checks available earlier
  packs concurrently for the same selected steps and recipe-wide execution
  settings. A silent pack does not discard times already verified.
- A run without matching history or a readable recipe counts as long.
- A higher-priority estimate can hold an extra place until the lookup ends
  or reaches `artifact_wait_seconds` (default 300).
- When a landing-group run has waited `short_wait_seconds` and all places
  are full, its status records the runs occupying the extra places once.
  The wait origin and warning survive tester restart and handover.
  Set this in `[tester.resources]`. It reloads live and defaults to 180 seconds.
  Set it to 0 to disable the status update. The maximum is 86400 seconds.
- Places count runs. Steps use the same memory admission in either lane.
  Processors are not counted.
- Set `short_slots` to 0 to disable the extra places. Admitted runs keep their
  places until they finish.

`hgl-ai test resources HOST` shows ordinary capacity in `SLOTS` and its
occupancy in `USED`. `SHORT SLOTS` shows occupied and configured extra places.
`SHORT MIN` shows the duration threshold. In JSON, `running_short` lists the
runs in extra places and `running` lists all admitted runs.
Set the figures in `[tester.resources]` or update the short lane in live rules:

    hgl-ai rules set tester.short_slots.HOST 2 --reason TEXT
    hgl-ai rules set tester.short_minutes.HOST 10 --reason TEXT

`jobs_by_step` overrides the recipe's `jobs` (or legacy `min_jobs`).
Otherwise `step_jobs` defaults to 8, limited by the step's memory budget.
Each is a ceiling clamped to the execution host when its size is known.
The operating system shares processors, by [one weight for all steps](#the-processor-share-of-the-steps).
To replace a host's overrides while it runs, use

    hgl-ai rules set tester.jobs_by_step.HOST '{"test":12,"lint":1}' --reason TEXT

Host settings accept 1 to 1024. With `memory_per_job_mib`, the count times
that estimate must fit `job_budget_mib` or, if absent, the step's memory cap.
The console and `hgl-ai test resources`
show slots, slots in use, waiting, CPUs per step and load. JSON includes
overrides. Waiting steps pick up the change. Running steps keep their count through completion. Without
a pool, the tester resolves counts when it prepares the recipe.
Within each pool, steps of gate runs that are ready to start go before
ordinary steps. During handover ordinary steps in a new pool wait while an
earlier live pool has a queued step. Gates can start as soon as
memory is free. Both pools count running reservations under the pool lock. A custom selection from a gate build remains ordinary.
If a write of a pool's record fails, its tester tries again each second to the end
of its last run. While the count of reserved bytes cannot be read, no other pool on
the host starts a step, gates included.
`test status` shows the first waiting step, the memory requested and
available, or the earlier request holding it up.

## The processor share of the steps

`cpu_weight` in `[tester]` of the host file (1 to 10000, default 100) is the weight of the
steps where processors are contended (hgl-ai#6635). It is a share and no limit: tests still
slow a build that wants the same processors, and get those that nobody else wants. Nothing is
counted, reserved or queued by it.

- On Linux all steps are below one slice, `app-hgl_ai_tester_<records>.slice`, or inside the
  slice that the tester itself is in (`HGL_AI_SLICE`). The slice has that CPU weight, so ten
  steps weigh as much as one. A weight counts only against what is beside it in the same
  parent: against the builder's slice, with systemd's default of 100, where both are
  directly in `app.slice`. If the tester is in a slice of its own, that one's weight
  decides there, and `cpu_weight` only against what else is inside.
  Each step keeps its own scope in there, with its memory limit and its cleanup.
- If the name of the slice that the tester is in is too long for one below it, the steps stay
  in that slice, the setting has no effect, and `health` warns.
- The running service gives the slice a changed weight, which holds at once for the steps that
  run. It reads the file at least each `rules_retry_seconds`. The weight is a runtime
  property (`systemctl --user set-property --runtime`): the slice keeps it through a restart
  of the tester.
- macOS has no groups with a weight, nor has a Linux host where cap makes no scopes. There
  each step gets a nice value from the setting when it starts: 0 for 100 or more, 3 for 50,
  10 for 10, 19 for 1. A tester that has a higher one itself passes that on, as only root may
  go below. It counts for each process, so many steps still weigh more than one, and a
  change holds for the steps that start after it.
- On Windows the setting has no effect.

The check `steps' CPU weight` of `health` shows what is in force. Where the weight cannot be
set it warns, the steps run all the same, and the tester tries again.

## The memory that a step reserves

With `[tester.resources] concurrency` set, a step reserves memory in the host's pool
before it starts (hgl-ai#4398). That is what the step was measured to use: the highest
`peak_bytes` of its last runs plus a margin, scaled by `step_count_percent`
and rounded up to bytes, at most its limit or the pool. The
runs that count are those of the same repository, unit, step and purpose on this
platform and processor, passed or failed. A step that was stopped does not count.

On Linux and macOS, eligible `parallel_safe` steps in different Cargo groups
can run together when their reservations fit. Dependencies and steps that require
serial execution still govern when a step can start.

- Before its first measured run a step reserves its recipe's `memcap_gb`, or
  `step_unmeasured_gib` capped at the pool size if the recipe omits the limit.
  If the recipe has `memory_per_job_mib`, that times the jobs is reserved instead (Linux).
- A peak counts with the jobs that its run had. With `memory_per_job_mib` each job more
  than those adds that much (hgl-ai#4461), and the step waits for that reservation.
- An explicit `memcap_gb` above the pool size is refused immediately. The
  refusal names the step, both sizes and the setting in `tests.toml`.
  An omitted `memcap_gb` gives the step the smaller of 32 GiB and the pool size.
  A step can use memory up to its limit, and its new peak counts from the next run.
- Before the first step starts, the tester checks each step that is due against the pool
  (hgl-ai#8447). If one can never fit, no step runs and the run ends as `not-run`. Its
  reason names the step with the largest `memcap_gb` above the pool, or else the one with
  the largest estimate. Each step of the plan keeps its row: what was due is `not-run`,
  and what the plan leaves out is `skipped` as ever. A fixed main and a request for named
  programs still run the steps that fit.
- The peaks come from the hub's records of the runs, read at the start, and then from
  each step that ends. So a restart or a closed task loses none.

The run's record has both for each step, `reserved_bytes` and `peak_bytes`, and `test
status` shows them as `reserved` and `peak`, the latter with the limit.

| Figure | Default | Range | |
| --- | --- | --- | --- |
| `step_pool_gib` | 0 | 0 to 65536 | The pool's size, at most what the reserve leaves. 0: only the reserve bounds it. |
| `step_reserve_gib` | 24 on Linux (at most a quarter of memory), an eighth of memory on macOS | 0 to 65536 | Memory that the host keeps outside the pool. |
| `step_backfill_seconds` | 120 | 0 to 4294967295 | Backfill window for legacy requests. |
| `slots` | `concurrency` (at least 1) | 1 to 4294967295 | Runs at a time. |
| `short_slots` | 1 | 0 to 1024 | Extra places for short runs when all ordinary places are taken. |
| `short_minutes` | 6 | 0 to 1440 | Longest usual time, in minutes, of a run that may take an extra place. |
| `step_jobs` | 8 | 1 to 1024 | Default CPUs per step. |
| `step_count_percent` | 100 | 1 to 100 | Percentage of the measured reservation. Estimates for extra jobs stay whole. |
| `step_small_mib` | 1024 | 0 to 1048576 | A measured peak at or below this many MiB before margin and scaling skips the memory wait. The grant still counts. Zero disables this. |
| `step_peak_runs` | 10 | 0 to 1000 | How many of the last measured runs count. A very high peak drops out after that many. 0: each step reserves as before its first run. |
| `step_peak_margin_percent` | 10 | 0 to 1000 | The margin, in percent of the peak. |
| `step_peak_margin_mib` | 256 | 0 to 1048576 | The least margin. |
| `step_unmeasured_gib` | 32 | 1 to 32 | See above. |
| `after_failure` | `finish-running` | `finish-running`, `go-on`, `stop` | What a run does after a step fails for good (hgl-ai#5711). Host file: `[tester]`. `finish-running`: running steps finish, and waiting steps start only if their usual passing time on this host is at most `after_failure_minutes`. `go-on`: every step runs. `stop`: running steps stop too. Left-out steps are `not-run` (`not run: STEP failed before it`) and the run fails. A night's run, a release's run, and `test override fresh` always go on. |
| `after_failure_minutes` | 5 | 0 to 1440 | Longest usual step duration, in minutes, that may start under `after_failure = "finish-running"`. 0: no waiting step starts. Host file: `[tester]`. |
| `step_memory_wait_minutes` | 5 | 0 to 1440 | The alarm below. Host file only. 0: none. |
| `step_poll_ms` | 1000 | 100 to 60000 | How often a waiting run looks again for what another process released. |

The ranges are those of the rules document. A host file may give `step_pool_gib` and
`step_reserve_gib` up to 4294967295.

The `step_*` figures have the builder's names, defaults and meaning of 0 (hgl-ai#3191) and
are set in `[tester.resources]` of the host file; `after_failure` and
`after_failure_minutes` are set directly in `[tester]`. The running service reads both
sections again as it does the settings under Running. A misspelt name in `[tester.resources]`
is refused, and so is a file whose figures are not good without those of the rules. A change
that is read wakes the waiting steps too. The owner's channels and the operator change one
with a command, and that goes over the host file's figure:

    hgl-ai rules set tester.slots.HOST 4 --reason TEXT
    hgl-ai rules set tester.step_jobs.HOST 8 --reason TEXT

The same `tester.<figure>.<host>` form applies to these operating figures.
Absent overrides use the host file or the defaults in
[the setting inventory](settings.tsv). The tester publishes effective values
in the host resource document's `in_force.figures`.

| Use | Figures |
| --- | --- |
| Scratch and queue | `scratch_memory_gib`, `scratch_free_gib`, `queue_stall_seconds`, `reuse_seconds` |
| Diagnostics and failure reports | `program_names`, `failed_tests`, `failed_lines`, `failed_line_bytes` |
| Artifact reads and sizes | `artifact_wait_seconds`, `artifact_tries`, `build_artifacts_gib`, `step_artifacts_mib` |
| Progress and service timing | `progress_per_minute`, `progress_wait_seconds`, `rules_retry_seconds`, `peer_grace_seconds` |
| CPU sharing | `cpu_weight` |

Rules may set these bounded numbers. Filesystem paths, step environment access,
trusted peers, SDKs and hub grants are configured separately by the administrator.
Diagnostic concurrency (`program_slots`) sizes the semaphore at startup.

`null` in place of the value brings the host file's figure back. The tester follows
`doc.rules.rules` and applies a change to waiting steps at once, with no restart. A running
step keeps its grant. All of a host's figures are checked together: with a bad one, or with
`tester` or a known figure in another shape, the last good set stays in force, also after a
restart. At its start the tester takes no work until
it has read the rules, and tries again each `rules_retry_seconds`.

A step that asks for more than the pool ends as not run only if the pool was never that
large since the tester began to take work. Where a figure made the pool smaller, the step waits for a
larger one and holds no other step back.

`hgl-ai test resources [HOST] --json` shows `doc.tester.resources.<host>`: the figures in force,
since when and from which revision of the rules, what those `set`, the pool's bytes, what
was refused of the rules and why, and the names there that this version does not know. A row
that the hub does not take is written again after `rules_retry_seconds`, and the figures
change all the same. `health` shows the figures too, and whether the host file is refused.

`doc.tester.offer.<host>` (`offer.v1`) is what the host offers for tests: its machine, the SDKs of
`[tester.sdk]` that are there, its places and the running gates of each repository, and the runs
that wait for a place alone. The tester writes it with each change of its line and every 30
seconds. It takes no work in a drain, while it waits for an earlier tester's runs, and while a
lost command may still run. Nothing reads it yet.

### Steps that wait for memory that is only reserved

Each minute the tester looks at the pool (hgl-ai#8091). `hgl-ai test resources [HOST]` shows:

| Column | `memory` in the JSON | |
| --- | --- | --- |
| `RESERVED` | `reserved_bytes` | What the running steps of all testers on the host reserve. |
| `IN USE` | `in_use_bytes` | What their processes have in memory. |
| `GROWTH` | `growth_bytes` | What is still kept free for them: for each step what it reserves above its use. |
| `OLDEST WAIT` | `oldest_wait` | How long the step that waits longest has waited. The JSON names it. |

The waits are those of all testers on the host, so a run that goes on in the outgoing tester after a
handover still counts. Each writes its longest waits beside its ledger as they change.
Where another tester's waits cannot be read, the look fails.

`holders` has the ten largest reservations. A step whose processes could not be read, such as one
that has just started or one of a tester whose details are torn, has no use and no growth there, and
`IN USE` and `GROWTH` are then `-`. Admission counts its whole reservation. macOS gives no use for any
step.

An alarm is raised when memory alone has held a step up for longer than
`step_memory_wait_minutes` while steps hold memory and the host is not under memory pressure. Time
behind another step, such as a gate, does not count: `oldest_wait` has it, `oldest_memory_wait` does
not. Under pressure means, on Linux, that `some avg10` in `/proc/pressure/memory` is 1 or more, and
on macOS a pressure level above normal.

The alarm names the steps that hold the reservations and the settings that can help:

- First what makes the request of the waiting step less: `step_count_percent` for a measured step,
  its jobs where it reserves `memory_per_job_mib` for each, or `step_unmeasured_gib` where its recipe
  says nothing. With `memcap_gb` alone an unmeasured step reserves its hard limit. That is not for
  tuning, and the alarm never names it.
- Then what bounds its start: `step_pool_gib` where that holds the pool at its size, and
  `step_reserve_gib` where the reserve does or the host has too little free. Where both hold the
  pool, both have to change.
- `step_count_percent` for measured steps that hold the memory. Running steps keep their grants, so
  the alarm says that it is for steps that start later.
- Where none of these helps, fewer `slots`. With one slot the alarm says that the step can start once
  running steps end and enough memory is free.

It stands in `STATUS`, as `memory.alarm` and `memory.fix` in the JSON, as the warning `step memory`
of `health`, and once in the log. No notification is sent for it yet. If a look fails, the last
figures and their alarm stay, with `memory.unavailable`.

While steps run, the log line `step memory` has these sums each minute. A run's record has only
each step's own peak, which does not say what the steps use at the same time. `unscaled` is
what the same steps had reserved with `step_count_percent` at 100, by their grants, and `fixed` the
part of it from steps that the percentage does not change.

### A step alone in the pool

On Linux less than the pool may be free also when no step runs. A step that is alone in
the pool therefore waits for no more than comes free (hgl-ai#4604):

- What comes free is the whole pool, until a waiting step has seen the pool without steps
  for 30 minutes. Then it is the most that was free in that time, where that is at least
  half of the pool. More that is free later counts at once. A change of the pool's size or
  of the reserve begins this anew.
- The step waits for its measured peak if that comes free, and else for seven eighths of
  what does, but at least half of the pool. If it asked for more than is free, it gets
  what is free only if it can cover the requested jobs. It keeps its full count.
  No other step starts beside it, also when the
  pool is made larger meanwhile.
- If less than half of the pool was free in those 30 minutes, and never enough for the
  step, it does not run, and its reason says so. The steps behind it go on.

## The place of the scratch

By default a run's scratch lies in its directory below `root`. `scratch` in `[tester]` names
another directory for it, as on a disk in memory (hgl-ai#5453). There go the unpacked pack,
the workspaces of the steps and their `TMPDIR` and `HOME`. The logs, the kept reports and all
that a restart needs stay below `root`.

| Setting | Default | |
| --- | --- | --- |
| `scratch` | none | An absolute path. Provide the directory unless the Mac mounts it as below. |
| `scratch_free_gib` | 2 | What must be free there when a run starts. 0: no limit. |
| `scratch_memory_gib` | 0 | How much of the host's memory the directory can take. 0: it is on no disk in memory. |

The scratch path and host-file memory reservation are read at startup. Rules
can change the reservation used for step admission and the free-space threshold
used when a run starts. Without a configured scratch path, both figures have
no effect.

- **On a Mac**, with `scratch_memory_gib` above zero, the tester tries to mount an APFS
  disk of that size in memory at `/Volumes/<name>` with mode 0700. It does this after
  it has the lock on the work, also when a standby takes over, unless an earlier
  tester still finishes runs. It leaves an existing mount alone.
  Other unmounted paths or a failed setup give a warning and the usual checks still apply.
  Rules only change admission accounting. On macOS the reservation stays at
  least as large as the startup setting while that disk can still occupy memory.
  With a step pool it is also at least the size of the disk image that is mounted at the
  path, or that holds it, when the tester takes the work, also an earlier tester's or one in
  a file. To make
  it smaller, unmount the disk while no tester runs. The tester does not start if that size
  cannot be read or leaves no memory for steps.
- **Together with `step_pool_gib`.** `scratch_memory_gib` is taken off the pool, after
  `step_pool_gib` and `step_reserve_gib` have set its size. Set it to the size of the disk,
  and `step_pool_gib` to what steps and scratch may take together: with 96 and 32 the steps
  get 64 GiB. `hgl-ai test resources` shows the pool's bytes that are left. It is taken off
  also while the directory is missing. The tester refuses a configuration or
  override that leaves no memory for steps.
- **Checked** at the start, before each run and in `health` (`scratch`): the directory is
  there, can be written to and has room. If it is missing or cannot be written to, runs use
  the default. `health` has one line that says so and the log one warning, until the
  directory is there again.
- **No room.** A run that finds less than `scratch_free_gib` free is not run, and its reason
  says so. A step that fails is not run instead of failed if the directory is gone, if less
  than 64 MiB is left there, or if its output has `No space left on device`. Only with
  `scratch` set.
- **Removed** when the run ends, also one that failed, and after a kill at the next start.
  After a cap that ended without its result it stays until then, as a command may still use
  it. Each `root` has a directory of its own in `scratch` and removes nothing else there.

## Windows x64

Use `hgl-ai-tester test serve` in a console or register
`hgl-ai-tester.exe test serve --service --host-file FILE` as an
own-process [Windows service](../../kit/README.md#windows-services).
Use absolute paths. Both slots use the same tester account, host settings,
hub identity and private root, with a separate versioned program per slot.

Running includes healthy standby. Check the instance ID in `up` and health.
Stop or preshutdown starts one drain, like the first console Ctrl+Break.
Set `[kit] scm_stop_hint` to cover the longest run and publication gap.
The old tester keeps `tester.lock` through cleanup. The replacement takes
work after recovery and drops the `standby` check.

Use trusted packs. Each step runs in its own copy, with prerequisite
outputs and no checkout. Use `run.windows` for Windows PowerShell and
`& ./tests/example.exe` for a packed program. A step gets plain paths
(`C:\...`), so `$HGL_AI_BUILD_DIR/report.xml` works. A path over 260
characters needs `LongPathsEnabled` on the host and a program that takes
it. The tester rejects reparse
points in the pack. It assigns the worker to the kit job with the step
memory limit before launching PowerShell. The job controls resource use
and process lifetime. Steps run with the tester account's permissions.

If a job loses its supervisor or drain fails, a marker remains under
`records/jobs`. A replacement refuses takeover before scratch or claim
cleanup. Verify the old job and all descendants have exited before
removing its marker and restarting the service.

## Running

`hgl-ai-tester test serve` uses the kit hub settings and a `[tester]`
section with `host` and `root`. It checks with the contracts that the
program was built with (hgl-ai#4083) and reads no contract directory. A
`contracts` setting, as the installer still writes it, is not read.
`resources`, `sdk` and [`scratch`](#the-place-of-the-scratch) are optional. `artifact_wait_seconds` (1 to 3600,
default 300) is how long the builder may take to answer one read of an
artifact or a recipe, and `artifact_tries` (1 to 100, default 3) how often
one read is asked for, each time with a new ID, before the run ends without a
result. No answer in that time and a refusal of any kind count alike, and the
run tells the last reason. While the hub
is full or away a read waits for it. `progress_wait_seconds` (0 to 600, default 5) is
how long an ended run waits for its last progress events.
`progress_per_minute` (positive, default 4) is the live per-run rate for ordinary
progress events, set in `[tester]` on each host. The service checks for edits
once a second and recalculates when a pending update can be sent.
`step_artifacts_mib` (0 to 1048576, default 256, 0 for no limit) is what the
files that one test step leaves may take together. `build_artifacts_gib` (1 to
1024, default 16) is what a run takes of one build. Standby request return delay
is configured via `[kit] return_after_s` (and `kit.return_after_s` in rules, default 2 s);
`standby_return_seconds` (1 to 300, default 2) is kept for host-file compatibility. `rules_retry_seconds` (1 to 3600, default 30) is how long before the rules document
is watched again after its watch ended. `failed_tests` (1 to 20, default 10) is how many failed tests of a step show
their output, `failed_lines` (1 to 1000, default 40) how many lines each, a quarter of them the last ones, and
`failed_line_bytes` (40 to 4096, default 300) how much of a line. One test shows at most
64 KiB. The builder has its own
`step_artifacts_mib` for what a build step leaves, so a build can be larger
than a tester takes. The refusal then names the file, its size and this limit.
`step_env` (default `["RUSTUP_HOME"]`) names the variables that a step takes over from the
tester's own environment, and `rustup_home` (an absolute path, default none) is the
`RUSTUP_HOME` of a step where the tester has none set, or one without `toolchains`.
The running service reads these settings, [`cpu_weight`](#the-processor-share-of-the-steps), `peer_grace_seconds` and `peers`, again before each use, so a
change needs no restart. A run keeps the `step_artifacts_mib` and the `failed_`
figures that it started with. A value out of range, or a file that does not load, keeps the last
good ones; a tester that starts has none, so a bad value, a `step_env` that names
`CARGO_HOME` among them, stops its start.
The service's own `health` shows the values in force, and the log has each
change. `HGL_AI_CAP` selects the cap program.
Each attempt of a step gets a new, empty `HOME` of its own, below the run's directory and
removed when the step ends (hgl-ai#4342). It is never the home of the tester's account,
and a recipe cannot set it. Of the tester's environment a step gets `PATH` and what
`step_env` names, no more. `HOME`, `TMPDIR` and the four `XDG_*_HOME` variables are
refused there, and so is what can hold a sign-in: `CARGO_HOME`, and each name whose value
would be masked in a log, as `CARGO_REGISTRY_TOKEN` or one that ends in `_PASSWORD`,
`_SECRET` or `_API_KEY`. If `RUSTUP_HOME`
has a `toolchains` directory, a step may read it, and not write it. Without that variable
rustup's `cargo` looks in the new `HOME` and finds no toolchain, so a host whose tester
does not have it set needs `rustup_home`. The service that `hgl-ai install pair` writes
does not set it. The check `steps' rustup home` of `health` warns if a step gets none, or
one without toolchains, and the log says the same at the start.
On macOS a step's `PATH` has the real compiler of Xcode or the
Command Line Tools, whichever `xcode-select -p` names, right before `/usr/bin`, and it gets
`SDKROOT`; a recipe's own value of either wins. The step may read that developer directory.
Apple's `/usr/bin/cc` looks for the compiler again at each start in a step, for more than
a second, and so does a recipe that names it by its path (hgl-ai#6124). The tester looks
once at its start, and again if the compiler is gone: restart it after another choice, and
after the first installation. Without a compiler the check `steps' compiler` of `health`
warns. A step that needs `cc`, `c++`, `clang`, `clang++`, `gcc` or `g++` is then not run
and says why, unless its `PATH` has another one, and the others run. A step needs what its
`needs` has as `tool:NAME`, and what its own `env` has as `CC` or `CXX`. What is
relative counts once the pack is unpacked, from the directory where a program of `run`
starts. Of several programs one that finds the compiler is enough, as nothing says which of
them needs it. If none does, the step ends before the first of them, or, where `run` unpacks
more between them, before the last that could have had it.
No step has the host's Cargo home either, so a packed test brings its own crates and
index. The builder's `a_real_cargo_fetch_repairs_corrupt_locked_archive` still reads the
host's. It is to change in hgl-ai#4317, as a change here may not touch that unit (`one-area`).
A step has no named Unix socket on Linux. One with `sockets = true` in
`tests.toml` gets them below its own `TMPDIR` and nowhere else: the tester
passes that directory to cap as `--sockets` (hgl-ai#3463). It is for Linux;
cap refuses the flag elsewhere, so such a step names its `platforms`.

A step cannot open a pseudo-terminal on Linux. One with `terminal = true` in
`tests.toml` can, as a debugger needs: the tester passes `--terminal` to cap
(hgl-ai#3633). **Such a step reaches every terminal of the tester's account**, and can
read what is typed there and write to it, so nobody should log in as that account while
it runs. On macOS the flag changes nothing, so the step may name any platform. A
`terminal` that is not a boolean is refused.

A step cannot use rootless Podman or map users: `newuidmap` gains no privilege
in cap's profile. Such a test stays out of `tests.toml` and belongs in the
integration tier, `sh ci/v3-gate.sh --integration` from a checkout (hgl-ai#3921).
A step that needs `sdk:NAME` may read that SDK's directory from `[tester.sdk]` and
not write it: the tester passes the directory to cap as `--readable`. A path there that is
not absolute, or whose directory holds the tester's `root`, is refused: the step is not run,
with that reason. `HGL_SDK_<NAME>`
is set for every configured SDK. A step is not given one that it does not need, and can
read it only where cap lets every step read, as below `/usr`.
Packed runs use a directory per run under the tester root, and one in `scratch` if that is
set. Task runs
share a parent keyed by repository and issue, separate from the rolling
log store and from review and gate checkouts. Only the local log index
records paths. Startup indexes local runs by task in the same pass over
history used for recovery. The tester registers a pending run before it asks
the hub to create the record. Closure can then find a committed run even
while the writer waits for its reply. A late reply cannot start that run
after reassignment. An applied close or landing drains the task's runs and removes
their directories and index entries, and the task directory once it is empty.
A run that began after the task was given out again keeps its output
(hgl-ai#4642). The hub keeps the results.
Of the runs outside a task the last 100 that passed keep their logs. A former
owner counts its output of such a run too, once the new owner's pass is published
and its own job has drained (hgl-ai#6353). Shared runs that end without
a verdict release their work and scratch after publication and drain.
The last 100 of these retain diagnostics separately. Takeover repairs
missing publication markers before those directories can age out.
In a roll it does that for a run of the earlier tester once that one lets the run go.
A directory that ages out
is renamed to `RUN.pruned` first, so that the next prune can finish a removal that a
stop cut short. A start removes the lock files that no process holds.

Cleanup uses the directory-handle traversal from tree at `89e6beef4`.
It restores owner permissions on read-only directories and unlinks
symlinks without following them.

Run `cargo test --locked` for unit and contract tests. The separate
`integration.toml` runs the installed command and
packed programs with the kit hub, a simulated builder and a cap double.
On Linux `integration/cap.rs` builds `units/cap` with Cargo and asks it for the
profile and the grants of a step. It needs a checkout, so `tests.toml` does not run it.
Set `HGL_AI_TEST_CAP` to an absolute path to the v3 cap command or its `hgl-ai`
binary to exercise the real cap boundary, including takeover. Only `integration/hub.rs` uses live JetStream: it starts the
program, stops it with a signal, rolls it with a test running, kills it, and runs
two of it as two hosts, on a `nats-server` from `PATH` (hgl-ai#3740).
