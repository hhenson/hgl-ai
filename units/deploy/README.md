# Deploy

Moved from v2 at `96f595fd1f04a002f9e6fa3b825232375ef8ba10`.
The host journal, order signing, deployment rounds, command deadlines,
A/B selection, binary watcher and privileged helper come from that tree.
The unit links the kit and has its own Cargo workspace.

## Operation

Run `hgl-ai-deploy serve` once and `hgl-ai-deploy agent` per host.
The kit host file's `[deploy]` section supplies `host`, `repo`, `hub`,
`credential` and `keys.install` (public NKeys). Only the service needs
a separate signing credential at `signer`. At SIGTERM the service finishes the
message in hand and exits 0. One that is not done within `[kit] stop_for` goes back
to the hub at once (kit README, "Stopped by SIGTERM"). A stop for a replaced binary
has no limit until SIGTERM comes, and from then on has this one.
The contracts are those that the program was built with. A `contracts` setting
has no effect.

Both service and agents read a unit's `unit.toml` for installation permissions
and the release's `release.toml` to check package inputs against
the versions at that landing. A unit's version is the commit that last
changed it, which can be earlier than the landing. The first build of a
landing names the version. From then on the set, a roll and an override go by
that version, and `heads` in the set maps it to its landing. A build that names
a second version for a landing, or the version of another one, is ignored.

Both files come from `files` in the record of an artifact build of that landing
(`doc.builder.build.v2`), so nobody stages them. The first read keeps a copy at
`<landing>/<unit>/` in `taken`, which then stands in for the record. Without that
setting it is `manifests-taken` beside `manifests`, or beside the host file where there
is no `manifests`. A file that cannot be kept is not used. `manifests` is the
archive that install stages, with the same layout. Neither directory may be in the
other, also not through a link: every roll then waits. So does each roll that needs a
landing, unit or file in `taken` that is a link, also a hard one, or that the archive
shares. Deploy
never writes to the archive, and judges by it a version whose record has no `files`.
Where the archive also has a file that the record or the copy has, both must be equal,
else the roll waits with that reason.

The service stores the current set, proof references, pending requests and
one signed order in `doc.deploy.set`. Each round also writes each unit's
rollout conclusion to `doc.deploy.unit.<unit>` (`doc.deploy.unit.v1`), while
per-unit internal plan storage (`unit_plan.rs`) uses `doc.deploy.plan.<unit>`.
Each scheduler tick admits ordinary
rolls independently. A unit needs a complete artifact and full release-test
pass for every platform in its landing. A package also needs a full
release pass for each exact artifact it packs on that platform, including
older versions. Deploy status keeps the last admission failure per unit
in `stalled` while other units roll, and `ways` has the command that gets a unit past
what holds it, where there is one. For a signed order that is the way to its version, also
where the fleet wants another one. A unit whose order ended before the
install, such as one whose builder is offline, is there too. It gets its next
order after every other unit that can roll. A new build of it does not wait.

An event can come again, and `unskip` gives it at its first place, after
later ones. The set keeps the place behind each version, build and run, and
an event changes only what an earlier one left. The latest landing, what is
wanted and what a release packs always follow from the places of the landings
and of each unit's last roll by request. A late landing thus corrects the
inputs of the releases that landed after it. It does not undo a later landing
or roll. A copy of an event from a later place does not make its build, run or
landing newer. In a set from an older service, no older event changes what is
wanted: roll that version by request.

A package must hold the versions of its release tree: of each unit the last one
that landed before the release. The set can lack one that landed before it
began, or all of them for a release from before an upgrade. Deploy then takes
the version that the builder read from the tree and named in the package. The
record of that exact artifact must name its own landing, and no landing that is
known may disagree, also where it is only on another platform. A landing known
from such a record alone counts for what a release packs. It is wanted only
once its own event comes. Each proof checks this again, also the agent's. The
packages of one release that roll together, or that an override names, hold one
version of each unit. Otherwise the release stays in `stalled` with the reason.
The input still needs a release verdict in the set. Where that event is gone,
the tester's `fresh` override of the run gives a new one.

The agent rechecks the reserved unit's entire gate before and after staging.
The reservation records a digest of the builds, runs and reuse chains in that
proof. Unrelated landings do not invalidate it.
A pass counts only with the full recipe behind it, in each record of a reuse
chain, and each of those names the same steps with the same outcomes. At least one step ran, and each ran whole. Only a build can skip a step,
by its trigger, the landed recipe or the signed `without`. An artifact runs the
steps for `main`, so it cannot use work that skipped one. Release tests with a
skipped step prove nothing, nor does a build whose files the builder removed.
An incoming signed order needs that proof for the specified
build on the target host's platform, which must be in the landing.
The gate may cover more platforms than the unit can run on. Installation
also requires the target platform in that version's archived `unit.toml`.
The service checks installation permission and the underlying work, including
reuse and replacement, before signing. The agent verifies the order, confirms
delivery through `req.deploy.roll` and rechecks the target manifest.
The host report journals each transition
and the event still owed. The agent also saves it between any two waits: a
helper's call, at most `helper_seconds`, an inspection or an ask. So a host at work
never looks gone. The service waits for completion before signing
the next order. Rollback pins the prior build.

Deploy reads both versions of the builder's event and of the tester's record,
also in one reuse chain. A Ready run must answer the ask and the seat of its
own build. Gate and artifact work names no seat.

Deploy retries a replaced packed input or the build behind a reused test
before it can use dependent evidence. A new input cannot repair an old
package or verdict. When the parent is still in force, deploy waits for a
new package or release verdict. In deploy status, `waiting` maps the held
build or run to the retry that caused the wait. An ID mapped to itself
records a refusal because the work is still in force, whatever command the producer
adds to it. Other units can roll meanwhile, and a request for one goes before an
ordinary request whose version has no proof yet.

After the dependency passes, the operator can run
`hgl-ai deploy recover ID --reason TEXT` with the held package or run ID.
Use an operator host file with the same `manifests` and `taken`. The command writes
no copy. The copies are private to the service's login: under another one the command
goes by the live build record, and still compares it with the archive. This requests the
builder's or tester's audited `fresh` override for that ID. It invalidates
the producer's prior result, including other uses of that work. Deploy
cannot invoke this override under its service identity. Deploy asks for a
retry under one request ID until it has an answer. An ask after a refusal
has a new ID. An accepted retry
never changes a signed order's build. A replacement needs its own proof.

A roll waits until another unit installed in the fleet provides each contract
that the new version consumes. Alternative providers are fine, but every
installed one that offers the contract on some host must offer it on each.
This holds also where another version of the provider is wanted. A contract
that no wanted, installed or kept version of another unit provides does not
hold a roll, as a reader can land before its provider. Deploy status names it
in `unprovided`, with the unit and version that consume it, while that unit
rolls.

Where nobody has the `unit.toml` of a wanted version, it holds only the units that consume a contract which its unit is known to provide, by an installed or kept version.
`stalled` of those names the wanted version.

A unit that a host only observes (Observed units, below) counts there as installed, for
this and for the next rule. An older one holds the roll until another hand has brought it
up to date.

A version that stops providing a contract waits until no installed or kept
version of another unit consumes it. Another installed provider does not count
here, as two providers may each do a part: `roles` forms `evt.roles.ready` and
the bridge publishes it. To move a contract to another unit, use
`hgl-ai deploy override roll`.

Use `hgl-ai deploy health [--json]` (or `hgl-ai-deploy health [--json]`) for
offline host readiness checks without connecting to the hub. It verifies that
`[deploy]` loads (`settings`), the hub credential file is readable
(`credential`), any configured `signer` file parses as an NKey credential
(`signer`), and configured local staging or program paths are accessible
read-only (`paths`), emitting `health.v1` JSON under `--json` or concise check
lines in plain text.

Use `hgl-ai deploy status [--host HOST] [--unit UNIT] [--waiting] [--stalled]`,
`hgl-ai deploy rollback UNIT` and `hgl-ai restart HOST`. Without `--json`,
`hgl-ai deploy status` prints a tabular summary of active and waiting flights,
per-host unit versions (`installed`, `prior`, state and waiting reason), ways
past stalls, and pending restarts; `--json` preserves the structured document
output (filtered by any flags given). `KIT` and `KIT-AGE` are the last commit
that changed `kit/` in the installed build and how long ago it was made, from the
`kit` of that build's record. They say `unknown` where the host names no build, or
the record is gone, cannot be read, is of another version or names no kit, as one
from an older builder. JSON has them in `kits`, by host and unit: `commit`, `time`
and `age_seconds`, or the reason in `unknown`. They decide nothing.
`--host HOST` narrows to one host,
`--unit UNIT` narrows to one unit, `--waiting` limits output to active,
behind, stalled, or pending items, and `--stalled` narrows further to items
with an active stall, health fault (`missing-round`, unreadable host or set
document), or unresolved failure, rollback, or signed-order stall requiring
operator action (dropping settled and healthy in-progress rolls; combining
`--waiting` and `--stalled` behaves the same as `--stalled`, since every
stalled item is also waiting). `restarts` in deploy status has the `hgl-ai hold clear` for each
restart that is not done, also of a host without a report. If the rules read
fails, status shows unknown restart holds and the error. JSON has `restarts`
set to null and the reason in `restarts_error`. The `hgl-ai restart` that waits
for a hold which is cleared goes on waiting where the bridge of the host has answered, as the restart then
still comes. Else it ends with an error, and `restarts` of the host shows whether one came. Restart waits for the agent's decision, which
waits for a roll under way on that host but not for a broken unit. The operator
way is `hgl-ai deploy override roll UNIT@VERSION --reason TEXT`. To select a
marked artifact, give `--build BUILD` for each platform on which a host runs
the unit. Other platforms of the gate need no build. An override can
set aside release tests. Each target platform must still be in the landing
and the version's installation manifest. An override stays queued until each
host has the build. One that cannot go, such as one whose build was replaced, lets the
other overrides go first. It ends when a host joins on a platform that it has no
build for, when only hosts that get no order now are left, and when no host runs
the unit any longer. `closed` then has the reason.

A roll that failed pins its unit at the version before, and its build stays
failed on that host. That can also happen to a good version of `deploy` itself,
as when the hub was away while its new agent started. There are two ways on, and
to clear the pin is not enough to have the same version again:

1. `hgl-ai rules set pins.UNIT null --reason TEXT`. The next landing of the unit
   then rolls by itself. Until then every later one is held too.
2. For the same version at once, `hgl-ai deploy override roll UNIT@VERSION
   --reason TEXT`. It goes past the failed build and the pin, and leaves the pin.

Deploy has one order under way for all hosts. One that can no longer end by
itself is ended with `hgl-ai deploy override end FLIGHT --reason TEXT`, FLIGHT
the order's ID in `flight` of deploy status. There are two such cases:

- Its unit is `broken`. Repair it by hand first: the version of the order or the
  one before it must be installed, healthy and, for a service, started since the
  switch. The agent only looks. An unrepaired unit is refused with what is wrong.
  A build that failed stays failed, and its roll-back is still pinned.
- Its host is gone: it has no report, or health has `missing-round` for it. The
  others go on. A gone host gets no order. If it returns, its agent does not
  install the ended order, and takes it back if it was installed but not handed
  over. Until then, or while the unit is still broken, the flight is in `ended`
  and that host gets no other order.
  A broken unit whose version nobody can tell then holds another roll only by the
  contracts of the two versions of that order and of the prior one in the report.

An install that is still under way after twice `helper_seconds`, 20 minutes by default,
makes its unit `broken`, too. Once the helper is done or gone, the flight can be ended. Until then `end` is refused, whatever version is there.

An order that the agent cannot begin ends by itself, with nothing installed, and the
other units go first: its signer is not in the host's `keys.install`, its confirmation
through `req.deploy.roll` was refused, or the helper gave no status for `inspect_seconds`.
Where a refused confirmation finds a switch half done, the unit is `broken` instead.

Where rules refuse the pin of a roll-back, the flight stays open and the agent asks
again. After a lost reply it reuses the request ID while the rules revision is unchanged.
A newer manual pin of another image stays in place and leaves the order pending.
For either a refusal or a conflict, `blocked` names the cause and `ways` gives the
`hgl-ai rules set pins.UNIT` command. The command remains in `deploy status --stalled`
when a restore moves the order to `ended`. Check the manual decision before replacing it.
The agent goes on once the active pin names the restored version and build.

Before downgrading rules, check `hgl-ai deploy status --json` for each host's
units with a pending rollback. Compare `installed` and `build` with `version`
and `build` in `document.pins.UNIT` from `hgl-ai rules show --json`
(`doc.rules.rules`). Keep the refusal-aware rules service until any missing,
expired or conflicting pins are reconciled and the outboxes have drained.
Check the document again after repair. A successful reply alone cannot prove a pin.

After the set was restored, a host can have a unit in the middle of an order that the set
no longer has. The report has that order (`order`), and the service puts it in `ended`: the
agent takes it back, or waits for the repair of a broken unit, and the host then gets orders
again. The other hosts do meanwhile. A flight in that set which its host has finished before
is dropped, and its request ends for the other hosts, too. An agent that sees the set
before the service does so changes nothing until its own order is there. A report from
an older agent does not have the order.
That host gets none, and `stalled` names the host and unit.

An order in a host's report that is newer than each order of the set also shows that the set
was restored. Its overrides can have been carried out since, and rolled back, so they end
with that reason in `closed`. Ask again for one that was not. Its flight ends in the same
way, unless the host is in the middle of it. An agent begins no order that is older than
one that any host has had, and none while a host's report is unreadable.

Any other flight is refused. The request is in `ends` of deploy status until a
tick decides it, at the latest after `wait`. The command shows `pending` and the
request's ID after `ask_seconds`. Give the same `--id` again for the outcome.

A restart or a failed read before the install does not end an override or a
rollback, unless `interruptions` orders in a row end so. Nor does a restart in the
middle of the helper's install: the agent takes that back, and the version did not
fail. A refusal or any other roll-back does, also after an install that the helper
itself gave up.

What an override rolled is then wanted, until a landing that comes after the
override was taken, or a later roll. So is what a signed order rolled, once
each host with the unit has that version. A signed order is for one host: while
another one has a different version and that is wanted, it ends with a reason
in `closed`, unless the rules pin the unit at the order's version.

`hgl-ai deploy override` lists the override ways (`roll`, `end`, `skip`,
`unskip`) offline without connecting to the hub (as a JSON array under
`--json`). `hgl-ai deploy override skip MESSAGE --reason TEXT [--thread ID]
[--id ID]` sets a stuck event aside, and `hgl-ai deploy override unskip
MESSAGE --reason TEXT [--thread ID] [--id ID]` gives it again.

### The first start, and one after a long stop

Do this before deploy is switched on for the first time, and again after a long stop:

1. Set `held = true` in `[deploy]` of the service's host file.
2. Start the agent of each host. Each one reports what is installed there.
3. Start the service. It reads the events that are on the hub. Until it has read the newest one that was there at its start, no tick makes a round, so nothing is ordered. `deploy status` says `Reading` meanwhile.
4. Run `hgl-ai deploy status`. It says `Held`, and lists under `Without the hold` the order that each unit would get: `next` is the first one, and the others come `later`, one at a time. Before the first tick has looked it says `not known yet`: wait for the list. A unit that waits has its reason in the table of units, such as `installed is newer`. A unit in neither has nothing to do.
5. Pin each unit that must not roll at the version and build that it has. `hgl-ai deploy status --json` has them for each host as `installed` and `build` of the unit:

   ```sh
   hgl-ai rules set pins.UNIT '{"version":"COMMIT","build":"BUILD","reason":"first start","by":"operator","at":"YYYYMMDDTHHMMSSZ"}' --reason TEXT
   ```

   After the next tick look at `hgl-ai deploy status` again. Go on only when no pinned unit is under `Without the hold`, and the reason of each one with something to roll says `pinned`.
6. Set `held = false`. The next tick gives the order that was `next`, unless an event, a pin or a report has changed since.

`held` is false where it is left out.
The service reads it again at each event, so a change needs no restart.
A bad value or file leaves the last good one in force, and status and health say why. The service does not start with one.
While it is held:

- It reads events, saves the set and answers status and health. Health warns with `held`.
- It gives no order, asks builder and tester for no retry and gives no rights on the hub. So `next` can still wait for its rights once the hold has ended.
- An override goes on, with all that it needs. So does an order that was under way.
- An ordinary request, `hgl-ai deploy rollback` too, waits, and ends after `wait` as any other. To go back at once, use `hgl-ai deploy override roll`.

An older version of deploy does not know `held`, and orders.

There is no command yet that sets the hold with a reason: it needs a new version of the override contract first (hgl-ai#7344).

### Never an older version by itself

An ordinary round never orders a version that landed before the installed one.
`stalled` then says `installed is newer`, no way is named, and the host does not count as `behind`.
Only a request takes a unit back: a rollback, a signed order or an override.
What such a request rolled is still wanted on the unit's other hosts, until each one that reports has had it at the same time.
While requests for that version wait, a host with a later version goes back if one of them that has had its turn names the host's version as the prior one, or names none.
Once all of them have ended, only the last one counts in this way.
One that ended without moving a host does not count: the one before it is then the last.
Once every host has had it, a host with a later version keeps it, also one that reports again or is new, and going back takes another request.

Which one landed first is told by the landings themselves: each names `main` before it and after it.
The set keeps these steps for the versions in use, the latest landings and the end of `main`.
A time, a place in the event stream or an ID proves nothing here, as a copy of a landing or a stream that was made again changes them.
Where no steps connect the two versions nobody can tell, and the unit waits: `stalled` says `cannot tell` with the reason, and no way is named.
A request goes all the same, and one for each such unit is enough until the next gap.
There is a gap:

- after a merge by the owner's own hand, or by another lander, whose landing does not name `main` before it, and after a push that no landing tells of;
- where a landing was set aside;
- where the hub had dropped the installed version's landing before this set read it: it keeps events for 14 days, so at a first start each unit that landed earlier than that waits once;
- in a set that an older version of deploy left, unless one of the two landings directly follows the other and the hub still has it.

### Rights on the hub

A new version can need rights on the hub that the one before did not have. Last of all
before each order the service runs `install rights` (units/install) on the hub's host. It
names the unit's versions in use: wanted, installed and kept on any host, and the one to
order. It gives the files from their build records. A right goes with the last version in
use that has it.

`installer` in `[deploy]` of the service's host file is the path of `hgl-ai-install` of the
same login, read at the start. Left out, it is where install stages that command,
`.local/bin/v3/units/install/bin/hgl-ai-install` in the login's home. Health warns with
`rights` where no file is there.

- The unit waits while there is no installer or it fails, and while the hub lacks a right
  of the unit's own that this version needs. `stalled` in deploy status has the reason.
  Each tick asks again, so after `install apply` the roll goes on by itself. Other units go
  on, unless the unit has the version on one host already.
- It also waits if no build record has the version's files, as nobody knows its rights
  then. That holds for a version that the host has or kept, too: while the unit was not in
  the agent's settings, a right that only this version has can have gone.
- A left-out right of the operator's or of the hub's settings holds nothing.
- An override asks too, and rolls whatever the answer. `stalled` then has what is missing.
  It is the way on, also for a rollback, while the installer cannot run.
- A unit that a host's agent no longer has does not count for that host. A version that
  runs there by hand can lose a right that no other version in use has.

## Limits

The hub refuses a document above 1 MiB + 64 KiB. The figures down to
`restarts` keep both documents below that, and the others are waits and counts. Each
can be set in `deploy.limits` in `doc.rules.rules`. An omitted field uses
`[deploy.limits]` from the host file, then the default below:

| Setting | Default | Acts on |
| --- | --- | --- |
| `warn` | 0.5 | Health warns with `set-size` or `HOST-size` above this share of the hub's limit. |
| `pressure` | 0.75 | Above this share the set is pruned after any event, not only at a tick. |
| `retire`, `rest` | 0.375, 0.25 | Above `retire` a host report drops finished orders, down to `rest`. |
| `attempts` | 8 | Newest attempts and newest passing ones kept per version and platform, displaced runs per build, and builds per unit with no known landing. |
| `landings` | 2 | Last landings of each unit, and last ones before each release in use, that keep all their results. |
| `dropped` | 16 | Last dropped landings of each unit that are told apart. A landing that becomes known between older ones can be refused as not certain. |
| `asks`, `overrides` | 64, 64 | Rolls that can wait, and the places more that an override has. |
| `requests` | 512 | Unsigned request IDs remembered. An older request is refused. |
| `signed` | 1024 | Signed orders from elsewhere, for good. |
| `restarts` | 16 | Finished restarts kept per host. |
| `interruptions` | 10 | Orders in a row that end before the install or in it, with nothing refused, and then end their request. |
| `health_every_seconds` | 2 | Between two health questions of the agent after a hand-over. |
| `health_seconds` | 300 | From a hand-over to a healthy answer, and from the start of a roll-back to a restored service. |
| `health_restored_seconds` | 30 | The least time to ask a version already put back. |
| `takeover_seconds` | 10800 | How long a healthy process may stand by until the old one hands over, see [A new process that stands by](docs/takeover.md). Keep it above `handoff_seconds` of state. In the host file alone, until the contract of the rules has it (hgl-ai#8594). |
| `own_end_seconds` | 120 | The least time a roll of `deploy` waits for the old agent to see its new program and end. `health_seconds` if that is more. |
| `authorisation_seconds` | 30 | How long the agent's last look at the set authorises the start of the incoming slot of a hand-over, counted from before its save. The agent looks again at its next pass, with no build marked failed, if the start has not reached its worker by then. An end decided after that look counts as an end after the hand-over: the slot is then judged by its health. |
| `missing_round_seconds` | 900 | A host whose report did not change for so long after a round is gone: health has `missing-round`, it gets no order and its flight can be ended. The larger of the service's figure and the one in the host's report counts. |
| `fetch_save_seconds` | 60 | While it fetches an artifact, the agent saves its report each time that this has passed. |
| `fetch_tries` | 3 | How often the agent asks for one piece of an artifact, each time as a new request that waits `ask_seconds`. All go to the host that did the work of the verified build. A silence and a refusal both count. After the last one the order is cancelled, and its reason names the last failure. |
| `helper_seconds` | 600 | One call of the helper, an install too. Keep it above `manager_seconds` of a user pair. |
| `inspect_seconds` | 150 | For an inspection before or after an install or after a roll-back, with its retries. They share this one deadline: the agent then stops waiting and the command is cancelled, but its process can take a little longer to be gone. |
| `inspect_every_seconds`, `inspect_once_seconds` | 5, 15 | Between two of those retries, and the most for one inspection. |
| `ready_seconds` | 120 | A daemon that started and is not ready for so long has failed. `health_seconds` if that is less. |
| `ask_seconds` | 30 | One request to another unit, a health question too. A command takes the figure of the set. |
| `command_health_seconds` | 30 | The health command of a unit that is no service. It also ends with what is left of `health_seconds`. |
| `reboot_seconds` | 30 | The reboot helper. |
| `rights_seconds` | 120 | One `install rights` before an order. Keep it above `reload_seconds` of the hub's profile. |
| `behind_seconds` | 3600 | Health has `behind` for a host that lacks a wanted version for longer. |
| `binary_every_seconds` | 30 | Between two looks of the service and the agent for their own new program. They end at the second look that shows it. A change counts at once, from the last look. |
| `exit_poll_milliseconds` | 20 | Between two looks whether a helper has ended, once its output has. |

Two sizes are no settings: an order needs 16 KiB of room below 1 MiB in the host report, which
follows from the hub's limit, and an answer of a helper or a health command is below
128 KiB, as it is a few lines or one document.

The service refreshes its limits on the next event or request that loads the
set. The agent refreshes on a set or rules update. Removing a rule restores its
file value or default. A health check under way keeps its starting limits.
The rules writer can change waits and retention within the limits below.
Signing keys, installation authority, credentials and document size ceilings
are set independently of these rules. Effective values are checked together: `0 < rest < retire < warn < pressure <= 0.926`,
`0 < health_every_seconds <= health_restored_seconds <= health_seconds`,
`own_end_seconds`, `authorisation_seconds`, `inspect_seconds`, `ask_seconds`,
`command_health_seconds` and `reboot_seconds` at most `helper_seconds`,
`rights_seconds` at most `missing_round_seconds`,
`inspect_every_seconds` and `inspect_once_seconds` at most `inspect_seconds`,
`2 * binary_every_seconds <= max(own_end_seconds, health_seconds)`,
`max(helper_seconds, health_seconds) + 120 + fetch_save_seconds <= missing_round_seconds <= 86400`,
`ready_seconds`, `takeover_seconds` and `behind_seconds` at most 86400, `exit_poll_milliseconds` at most
1000, each wait is above 0, each count is at
least 1, and full request histories and queues must fit below
`warn`. If the effective limits are refused, the last good figures stay, also over a
restart. The set and each host report hold the figures in force under
`limits`, with the reason in `refused`. `deploy status` shows both, and health
has `set-limits` and `HOST-limits`.

Each tick, and each start of the service, drops from `doc.deploy.set` what no
version in use needs. In use are the wanted version and the last `landings` landed,
each host's installed and prior versions, the target of a waiting roll or the
flight, every version that a package in use packs, and the last `landings` landed
before a release in use. The one before the last can still turn out to be the last,
when `unskip` gives the first event of the other. All of those keep their
builds, runs, reuse and retry links, and `attempts` more. The landing of a
result can have been set aside, so `attempts` builds without one stay, too. A
roll to any other version, or of a unit with no landing in the set, is refused.

Dropped results leave a fence: a build or run that is unknown and no newer than
one dropped at its place is ignored, with a warning in the log that names both.
What was dropped also leaves its place in the event stream. A build, run or
landing that `unskip` puts before that place counts no longer, as the dropped
one came after it: `stalled` asks for a fresh build or run, or for a roll by
request. A landing published again after it was dropped is ignored, with a warning in the
log: its event has the time of the first one. A restart's late answer still counts while the rules ask for that
restart. A signed order for such a build is refused. If the target host has no
report, a fence of any platform refuses it. An order can name a build that is
still to come: that build is taken at the order's own place, even if a fence
passes it meanwhile. Deploy's own orders carry a sequence number, and are valid
only as the flight.

A host report keeps the outcome of each finished order, which refuses a copy
of it. When it retires outcomes, the oldest sequence goes first. Orders without
a sequence go before all of those, by unit and ID and whatever their age. They
come from an older service or from elsewhere, and can include one that has just
finished. The agent then refuses each sequence that it has passed, and
keeps a short digest of a dropped order that has none.

A signed order from elsewhere has no age, so its ID stays: after `signed` of
them use `hgl-ai deploy override roll`. Request IDs from before this limit also
stay, but do not count. A signed order's ID must not look like one of
deploy's, a SHA-256 in hex.

An older deploy does not know these fences, and its first save removes them.
After a rollback its agent still refuses every order whose outcome is in the
report, but no longer those whose outcome was dropped. Its service can queue
a late copy of a finished order as a new one, or take a dropped build or run
again.

The hub lets the owner's unit and the operator ask for a roll, and deploy itself.
The console and Slack are refused: what the owner taps goes through the owner's
unit, whose thread has the request. One of theirs that was taken before is
carried out.

A request ends with its roll or without it. One for a version that has not
landed is refused at once, also a rollback to the version that install put
there first. One that was taken ends without its roll when its build is
replaced, when it names a wrong prior, when the roll fails or when it has
waited too long for its proof or its host. The wait starts when deploy takes
the request, and again after each host that moved to its version. A signed
order or an override names its builds, so only a host that took one of those
counts. The unit then goes back to the version that was wanted before, or to
one that landed since, unless a host has moved for this request or another one
for that version. A request also ends when a later landing or roll of its unit
replaces its version before every host has it. A later landing also ends one that
still waits behind another order. If that landing proves to be an earlier one, by `unskip`,
a request that had set its target is carried out and leaves the list. `closed`
in deploy status lists the last of these with the reason. Ask again to try again.

`[deploy.requests]` in the service's host file has two more figures. The
service reads them again on each tick:

| Setting | Default | Meaning |
| --- | --- | --- |
| `wait` | `"24h"` | How long a request, also one to end a flight, can wait, above 0: a number with `s`, `m`, `h` or `d`. |
| `closed` | `32` | How many ended requests deploy status lists. The oldest go sooner if the set comes to `pressure`. |

`requests` in deploy status shows the values in force. If the file or a value
is bad, or the file has no `host` in `[deploy]`, both last good values stay and `settings_error` says why. They stay
over a restart, too, if the rest of the host file still loads: the service
does not start with a missing or broken file. A setting that is left out has
its default.

Nothing is dropped while a host report is unreadable, as its versions are
unknown. To retire a host, stop its agent, let its order finish and delete its
`doc.deploy.host.HOST`. If its order cannot finish, delete the report and end
the flight. Its versions and health conditions then go too. Finish any restart
before retirement. A stopped bridge can still require one after its hold clears.
The set keeps service start evidence until outstanding orders and restarts
settle, including stopped bridge answers set aside by `skip`. Those answers
remain due if the report returns before `unskip`. Retirement records a sequence
boundary that includes the host's skipped starts, even those beyond the
saved cursor. Only later events can supply new evidence for that host.

## Host boundary

`[deploy.agent]` supplies `platform`, a local instance `lock` and a fixed
`reboot` helper. Each `[deploy.agent.units.UNIT]` supplies an absolute
`helper`, private `stage`, installed `binary`, builder `artifact` path and
`service` boolean. Install provisions the initial image and journal, fixed
helpers and narrow sudo grants. The agent never takes a path from an order.

Under `Type=notify` the agent sends `READY=1` once, after the first save of its
host report. One that cannot connect or read a helper is never ready.

The agent reads its units at its start. One that is no longer in
`[deploy.agent.units]` loses its installed and prior version in the report. Its
journal and its failed builds stay. Until it comes back, deploy treats it as a
unit that this host never had: it gives no order for it, does not count the
contracts that it provides, and rolls the unit back on the other hosts alone. When it comes back, the agent reads its version from
the helper, as at the first start, so any version can have been installed
meanwhile. While the unit stays in the settings, a helper that reports another
version than the record is an error.

Take a unit out only while no order for it is under way. Else the agent stops at
that order, at each start, and rolls nothing on its host:

- If the order has begun or the unit is `broken`, the record stays as it is, and
  `hgl-ai deploy override end` cannot end the order, as only an agent with the
  unit can look at a repair. Put the unit back in the settings. Repair a broken
  one, end its order, and then take it out.
- An order that the agent had not taken yet is ended with `override end`.

### Observed units

A unit that another hand installs on this host, such as a command that deploy does not
roll yet, is named by its program alone, with an absolute path:

```
[deploy.agent.observed.roles]
binary = "PATH"
```

The agent runs `PROGRAM --json health`, as the health command of a unit that it rolls and
within `command_health_seconds`, and takes `running_commit` of the answer (`health.v1`).
That is the commit that the builder stamps into the program. A failed check does not
matter, but the answer must be a valid one of this unit. The agent looks before the first
report of its start and at each of its passes, so at each tick. It runs the program again
only once another file has its place or the last try gave no such answer. The report has
the version in `observed`, with the program's name in `where`.

The look before the first report ends at the latest 150 seconds after the agent's start,
also where `command_health_seconds` is more, so that a program that hangs does not keep the
agent from getting ready. One without an answer by then is not in that report, and the next
pass, right after it, asks again. Keep `agent_start_seconds` of install (300) well above
that, or `command_health_seconds` well below it.

- It never gets an order on this host, also not by an override or a rollback, whatever is
  wanted. It is not `behind`.
- What its version provides and consumes counts as that of an installed unit. The set
  keeps the results of that version, and the hub its rights. Its `unit.toml` must be known
  as that of any version: else each roll that needs it waits.
- One that states no commit, or does not answer, is not in the report, and a warning in
  the agent's log names it. Then nobody knows that it is there: what it provides does
  not count, and a contract that it consumes can be withdrawn.
- A unit is either in `units` or in `observed`. In both, `units` counts and `deploy health`
  fails. After a move from `units`, the version observed counts once the agent has
  forgotten its own (Host boundary, above).

A command of the kit states the commit of a stamped build in its JSON `health`. One built
without a stamp, or before the kit did so, cannot be observed.

### Deploy itself

A roll of the unit `deploy` replaces the program of the agent that does it. Its
order stays open until the new agent runs:

1. The agent writes `LOCK.rolling`, its `lock` path with `.rolling` after it. It
   has one line, the target `COMMIT.BUILD`. Then it installs. If it cannot write
   the file, the order ends with nothing installed.
2. The new program must answer `health`. The old agent then ends once it sees the
   new file, and the service manager starts the new one.
3. The new agent ends the order. If the old one still runs after `health_seconds`,
   at least `own_end_seconds`, it rolls back. A new one that starts later than that
   still has `health_restored_seconds` for its health.

If the new agent fails, systemd runs the way back before it starts the agent
again: `ExecStopPost` of the agent's own service (hgl-ai#4069). It rolls the
helper back, and the old agent then records a failed roll with its pin. If the way
back is cut off or refused, the agent starts all the same, and its next failure
repeats it. It acts only while the helper has the version in the file, and only if
the run that failed began with the program that is there now. So a crash of the
old agent after the install puts nothing back: the new one starts. The file is
removed before the report says that the order is over, so a later crash puts
nothing back. If it cannot be removed, the order stays open and the agent tries
again in each round. A refused order is still refused then, as the report has the
refusal before the file is removed. A `broken` order is open too: what is installed
can be a version that does not start, so its way back stays until the order is
ended. An agent that finds no such order at its start removes it too. An older
version does not: roll back to one only with an operator watching.

For any unit, a crash before a refusal is saved can make it an interruption. The
request of an override or a rollback then orders again, up to `interruptions`. An
externally signed order ends at its first interruption.

systemd does not say why the new agent failed. If the hub is away as it starts, a
good version also counts as failed.
To clear its pin is not enough, as its build stays in `failed_builds`. That
version comes back only by `hgl-ai deploy override roll`, and a later landing
rolls once the pin is gone.

A Mac has a root helper of its own, see The helper of a Mac. On Linux each unit has its own protected
directory with `hgl-ai-deploy`, `common.sh`, `private` and a `profile` of
`deploy_user`, `binary`, `stage` and optionally `manager` and `hands_over`, one key and value
per line. A service names its pair program as `manager`, see Service pairs.
The service manager must drain on stop. A drain can be
cut off after it chose the new slot. A later roll-back then finishes that
switch and starts the new slot on the version put back. If the helper cannot
do so within `health_seconds`, the unit is broken, with the reason.
The agent checks a fresh up event for the host and boot, then requests health
from that host. Two records are of one boot if their `boot_id` is equal, also
after the clock was set. Only where a side has none is the time in `boot`
compared. This holds for a planned restart, too. During a hand-over the old process can answer too, so only an
answer with the `id` of that up event counts. The agent asks again every
`health_every_seconds` until `health_seconds` after the hand-over, then the roll
has failed, also when the agent was away meanwhile. A version put back whose
start is recorded still gets `health_restored_seconds` then. A version whose
kit does not give the `id` cannot be verified as a service: it is rolled back.
It can still be the version put back, as it then runs alone. That version can
also be from before the commit stamp, with no `running_commit` in its up
event. A version that is rolled out must name its commit. The answer of a health
command counts only within the same times. Command checks
receive the agent's selected host file and only the lookup variables `HOME`,
`XDG_CONFIG_HOME` and `PATH`.

### Service pairs

A pair is two services that start one `binary`, of which one runs. Its manager
is fixed at installation, and nothing looks a label up in another one:

| `manager` in `profile` | Services of | More files |
| --- | --- | --- |
| `systemd-pair` | the system manager | `labels` |
| `systemd-user-pair` | one login's user manager | `labels`, `service-user`, optionally `manager_seconds` |

What install supplies for each unit, all owned by root and with no write
permission for others. This holds for every parent directory, so a login's home
cannot hold them:

| Path | Mode | Holds |
| --- | --- | --- |
| `DIR/hgl-ai-deploy`, `DIR/systemd-pair` or `DIR/systemd-user-pair` | 0755 | copies from `helper/` |
| `DIR/common.sh`, `DIR/pair.sh` | 0644 | copies from `helper/` |
| `DIR/profile` | 0644 | the keys above, each path absolute |
| `DIR/labels` | 0644 | `A.service B.service`, slot `a` first |
| `DIR/service-user` | 0644 | `LOGIN UID` of the user pair. It is refused beside `systemd-pair`. |
| `DIR/manager_seconds` | 0644 | seconds that one step can take in the user manager, 1 to 99999, default 540 |
| `DIR/private` | 0700 | `a/new/BINARY` (0755) and `a/new/digests`, `a/journal` with `bootstrap COMMIT.BUILD over none`, `a/phase` with `complete`, `live` as a link to `a`, `slot` with `a` |
| `binary` | 0755 | the initial image, the same bytes as `private/a/new/BINARY` |

`a/new/digests` has the `sha256sum` line of `profile`, then `HASH  BINARY`.
`stage` is the one directory of the deploy login: mode 0700, its parents root's.
The agent reserves `program.next`, `commit.next`, `proved.next` and `again.next` there, and `again`, which the Linux helper removes.
The Linux helper reserves `BINARY.deploy-next` beside the executable.
Each writer removes its interrupted copy under its lock before writing again.
Linux and Mac helpers read the last transaction of older journals and publish
only the current transaction on install and rollback.

Both services must be `Type=notify`, start `binary` itself in `ExecStart`, and
be loaded in that manager. Slot `a` is enabled and runs, `b` is disabled and
idle. A user pair also needs a login that lingers. The program must report
`READY=1` once it serves, and drain when it is stopped. A service that does not
is not supported: each start and install refuses it and says why.

`--reserved install-idle` is `install` for a pair of which nothing runs: it wants
both services idle, disabled and without a job. So the login can bring the program
up to date before it moves a single service to the pair, without root
(hgl-ai#4069). It takes the same `check` first and keeps the selected slot. For a
moment there is no program at all, so that a service which somebody starts
meanwhile has the new one or none. One that had started just before is found, and
the version before comes back. The agent never uses it: a roll of a pair that is
down stays refused.

`sudo DIR/hgl-ai-deploy verify` checks all of this, changes no service, and ends
with `ready to roll` or the reason. It shows the manager, the limit in force and
which service runs. It takes the helper's lock, so not during a roll.

A user pair's `systemctl` and `busctl` run as the login itself, with no
capability, group, environment, terminal or open file of root's. Root reads only
their exit status. The system manager says whether the login's manager runs. The
login can still change or stop its own services, as before, but no other login's
and no system service. `manager_seconds` is read at each use. A bad value leaves
the last good one in force, and `verify` and each time-out show both.

The line `hands_over yes` in `profile` is for a unit whose old process works on
beside the new one, for hours if need be:

- `drain` tells the old slot to stop and does not wait for its end. The next
  install and start are refused until it has ended, also if it ended with an
  error.
- A roll is over after the drain, but for a unit that takes over from the old process, as state does, only once the new one says that it has: [A new process that stands by](docs/takeover.md).
- `abandon` of a start ends the new slot and leaves the old process alone. It
  starts the old slot only if that has ended by itself.
- `abandon` after the switch ends the new slot and starts it again from the
  version put back. The old process works on.
- An old process that crashed while the new file was in place came back as the
  new version. `abandon` ends it too and starts it from the version put back.

`abandon` ends a process with SIGKILL to its whole service, so the work of the
version that is taken back is lost. It knows that version by the SHA-256 of the
program that the service's main process runs, so an old process that started again
at any moment of an install or roll-back, with the right version, works on. It ends
only the invocation that it looked at, and fails if the process runs neither of the
two versions. A repeated `abandon` therefore does nothing. The program must be an ELF
file, not a script, as a script runs as its interpreter: `verify` and the install
refuse another, also as the version to go back to.

Both services need a `TimeoutStopSec` as long as their work can take, as
systemd's own default kills them after 90 seconds, and `KillMode=mixed`, else
the stop signal also goes to what they started. The helper checks neither. The program must take SIGTERM as "finish, then end", and
must start as a standby beside the old one.

A failed service is set back to idle after it is retired or abandoned, so that
the next roll can use its slot. Its log stays.

### The helper of a Mac

`hgl-ai-deploy-mac`, a program of this unit's build, is the root helper on macOS. It has the
same verbs, receipts, `private` journal and signed-order path as the Linux one: the agent
calls it with `sudo -n`, by the same three forms (`--supervised status|check`, `--reserved
install`, a lone verb). It has no `install-idle`: on a Mac root starts the first slot, so the
login never has a pair that is not in use. No argument is a path, label, account or command,
and it never runs what it installs: launchd starts that, as the role of the definition.

Install (#2412) supplies for each unit, all of root, with no write permission or ACL for
others, also on each parent directory:

| Path | Mode | Holds |
| --- | --- | --- |
| `DIR/hgl-ai-deploy` | 0755 | a reviewed copy of `hgl-ai-deploy-mac`. The agent never replaces it. |
| `DIR/profile` | 0644 | `deploy_user`, `stage`, `binary`. For a service also `manager launchd-pair`, and `hands_over yes` where the unit has it. |
| `DIR/private`, `binary`, `stage` | as for Linux | the same. `private/slot` only for a service. |
| `DIR/labels` | 0644 | `LABEL-A LABEL-B` |
| `DIR/service-user` | 0644 | `ROLE UID`: not root, and not in `admin` or `wheel` |
| `DIR/a.plist`, `DIR/b.plist` | 0644 | the definitions of the two slots |
| `DIR/manager_seconds` | 0644 | optional, as for a user pair |
| `LABEL-A.pair.plist` in `LaunchDaemons` of `/Library` | 0644 | at first a copy of `DIR/a.plist` |

Each definition has its
own `Label`, `UserName` the role, `ProgramArguments` that begin with `binary`, `RunAtLoad`
true, `KeepAlive` true or `{SuccessfulExit = false}`, and an `ExitTimeOut` above 0, as long
as the work of the unit can take: launchd's own is 20 seconds, and it then kills. `GroupName`
and `Disabled` are refused, and so is a `Program` other than `binary`. Then root loads the
pair file once with `launchctl bootstrap system`, and `sudo DIR/hgl-ai-deploy verify` has to
end with `ready to roll`.

The grant of the deploy login is for these exact command lines and no other, without
`SETENV`: `DIR/hgl-ai-deploy` with `--supervised status`, `--supervised check`, `--reserved
install` and `rollback`, and for a service also `selection`, `start-a`, `start-b`, `drain` and
`abandon`. It has no shell, `launchctl` or file tool. The `reboot` helper of
`[deploy.agent]` is another program with its own grant, see The reboot helper of a Mac.

After that the agent alone changes `binary`, `private` and the pair file, by a proved
order. A new helper, definition, label, role, profile or grant is a step of the owner.

**The pair.** An idle slot is not loaded in launchd. Only the pair file is in its boot
directory, and a switch replaces that by one rename. So a restart of the host at any moment
starts one slot, never both or none. A lost reply of launchd is settled by a look at the
service. A failed look is an error, never an idle slot, and a stop that launchd did not answer
in time is no stop: it is asked again, else the switch stays open for the next `drain`.

**Readiness.** The kit sends no `READY=1` on macOS. `start` thus asks that the
slot's process runs and stays for two seconds. A process that ends sooner fails the start. That
it serves is the agent's proof: `up` and health of that very process. The agent leaves its PID
as `proved` in the stage, and `drain` keeps the slot that has this process and retires the
other. That is the old slot if the host started again before the drain, as launchd then
started that one from the new program. `drain` starts nothing, and with no such process it
refuses. Each proof serves one drain.

**Hand-over.** With `hands_over yes` the rules of Service pairs hold. The helper knows the
version of a process by the file that it was started from (`lsof`), as `private/images`
notes each installed file with its SHA-256. The program must be Mach-O. Replacing `binary`
by hand makes the next install refuse, until the service has started from the new file.
SIGKILL goes to a label (`launchctl kill`), and only once launchd was told to unload it, as
it then starts no other process there. So only a process that was seen to run the version
taken back can get it.

For these pairs, `install` keeps a hard link to the incumbent beside `binary` as
`client-a` or `client-b` before replacing the launch path. Each slot's `.pid` file
(for example `client-a.pid`) holds the boot session UUID and launchd PID separated
by a space. The helper publishes `client-slot` last, one letter (`a` or `b`).
`drain` publishes the proved process before retiring the other slot. On rollback
`abandon` publishes the process running the restored version. The CLI must match
both the current boot and the slot's live PID before using the link.

`abandon` prints `pending` if a process that was told to stop still works after 30 seconds: one
of the version put back that started just before, or any of a unit that does not hand over. It
notes the slots that have to end in `private/ending`, and handles each one whatever becomes of
the other: each has its own part of `manager_seconds`, and the start comes last. The agent stays in `rolling_back` and asks again at each
pass, however long the work takes, until the slot runs again. launchd ends the process at the
latest after its `ExitTimeOut`. Until then `install` refuses. A restart of the host settles it
too. If `abandon` fails for `health_seconds` the unit is broken, as on Linux: repeat it by hand
(`sudo DIR/hgl-ai-deploy abandon`), then end the order.

An old process that worked on through a roll-back publishes no second `up`. `abandon` prints
`alone` if at its end only the selected slot is loaded. The agent then takes a health answer
with the commit put back as the proof. Without that word, as on Linux, it wants a new `up`.

**Deploy itself.** The new agent runs as on Linux: the old one ends once it sees the new
file. launchd has no `ExecStopPost`, so the agent's service starts a guard, which starts the
agent: `DIR/hgl-ai-deploy guard LOCK.rolling`, with `DIR` that of deploy and `LOCK` the `lock`
of `[deploy.agent]`. It runs `binary agent`, passes SIGTERM on and ends with its status. It
puts the version before back, by `rollback` of the same grant, if all of this holds:

- the agent failed, or ended with any status before it was ready, or was not ready in 300
  seconds. Told to stop, or status 0 or 75 once ready, is no failure;
- `LOCK.rolling` names the version that the helper has now;
- that run began with the program that is installed now.

Then it ends with an error, and launchd starts it again. If the helper refuses, the next
failure repeats this. Install supplies the definition, of root in `LaunchDaemons` of
`/Library`: `UserName` the deploy login, never root (the guard refuses it),
`ProgramArguments` as above, `HGL_AI_HOST_FILE` and the agent's other variables, `RunAtLoad`
true, `KeepAlive` `{SuccessfulExit = false}` and an `ExitTimeOut` above 0. sudo needs no line
for `guard`.

From v2, as #2681 names it at `9fb8f993`: the pair journal, the lost reply, the statuses of a
service that is not loaded and the wait for a label's end of
`crates/install/src/client/macos-install.sh`, the doubles of `macos-test.sh` and the
selection of `service/daemon_pair.rs`. Not carried: accounts, homes, logs, login items, the
ready file, the drain by SIGHUP (launchd's own stop is SIGTERM, which v3 takes) and
the enabled state of a label, which a restart between two changes could leave on for both.

Before the first automatic roll, check with root on the Mac that sudo hands over the
socket and the locked file, the guard works under launchd, and a restart of the host
during a switch leaves the right slot running.

### The pair of Windows

`hgl-ai-deploy-windows`, a program of its own, rolls one unit's pair of services by hand, with a way back: [Windows](docs/windows.md).
The service and the agent of deploy do not run on Windows, so no order of the fleet reaches it.
The gate builds this program on Linux alone, where it only refuses.

### The reboot helper of a Mac

`hgl-ai-reboot-mac`, a program of this unit's build, restarts the host for a planned restart.
Root places a reviewed copy, which the agent never replaces:

| | |
| --- | --- |
| Path | `/opt/hgl-v3/units/deploy/hgl-ai-reboot` |
| Owner, mode | root (UID 0), 0755 |
| `[deploy.agent]` | `reboot = "/opt/hgl-v3/units/deploy/hgl-ai-reboot"` |

The sudo line, with `UID` the number of the deploy login:

```
#UID ALL=(root) NOPASSWD: NOSETENV: /opt/hgl-v3/units/deploy/hgl-ai-reboot reboot
```

The agent runs `/usr/bin/sudo -n -- PATH reboot` and waits `reboot_seconds`. The helper takes
that one word: anything else ends with status 2. As `hgl-ai-deploy-mac` does, it refuses
unless it runs as root and its file and each parent directory are no links, belong to root and
give others no write permission, also by an ACL. Then it runs `/sbin/shutdown -r now`, once,
with nothing of the caller's environment. A failure of `shutdown` is its own.

It does not wait for the restart: `shutdown` leaves a process behind that does it. Not yet
seen on a real Mac, so for the operator to check: that this process outlives sudo, and one
planned restart (`hgl-ai restart HOST`).

## Verification

Run `sh ci/v3-gate.sh deploy` at the repository root. Paused-time tests
exercise interruption, replacement, pins and reboot decisions. The Mac's helper runs on real files with a scripted
launchd and shutdown, on both platforms: whole rolls, and one cut off before each lasting change, with
and without a restart of the host. Integration
starts the real service on JetStream with played peers and an in-process
host helper. Linux also runs the privileged helper under mapped Podman
users, with real user managers that see only the test's own units, and with
scripted managers. On macOS the integration target `integration_launchd` needs a
non-root login with a working `user/UID` launchd domain, outside any sandbox. It uses private plists and fresh labels for a roll, a failed
start, a drain held open by the old worker, and an abandon that kills the rejected
worker. It checks the replaced executable with `lsof` and unloads both labels on
exit. Only the fixture names a user domain. The installed helper uses `system`.

The sandbox of a builder step denies process information, and launchd then refuses
`launchctl print` (hgl-ai#6425). In a single-user install it denies the start of
`launchctl` itself. In both cases the target prints `NOT RUN integration_launchd` and
ends with 0, so a green `v3-integration` on a Mac does not show that the rehearsal ran:
only the line `PASSED integration_launchd` does. Any other failure to read the domain
fails, also a denial outside a sandbox. For evidence, run it from a checkout in
`units/deploy`, as an ordinary login of a Mac. There `NOT RUN` is a failure:

```
cargo test --locked --features integration --test integration_launchd -- --required
```

`tests.toml` leaves out `tests/helper.rs` and `tests/deploy_deadline.rs`. They
need rootless Podman, which cannot start in the profile that the tester gives
each step (hgl-ai#3921). They run from a checkout on Linux, by `sh ci/v3-gate.sh
--integration deploy`, or for one head by `hgl-ai build run --platform linux
--steps v3-integration --head SHA`. A pull request that changes `helper/` gives
that command's result.

Fleet health exposes durable conditions for the coordinator and notifier
(#2399, #2400).
