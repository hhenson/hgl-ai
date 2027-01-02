# Target of a change, rules of main, reviewed plans, pins

## The target of a change

A gate or Ready build of the repository configured in `[builder].judge_repository`
is of the unit that the change is one of
(#2688). The builder asks `checks change`, of the program that judges the build (The
rules of main), for the areas before it reads a recipe or reuses work of the tree. It sends the changed paths itself,
from immutable Git objects: a gate's merged tree against its base, Ready's tree
against the merge base of its head and the fetched main.

| Areas | Ready | Gate |
| --- | --- | --- |
| one `units/<unit>` | that unit | that unit |
| `kit`, also with locks of units | `kit` | `kit`, or any unit on main |
| `contracts` | `contracts` | `contracts` |
| `other`, also with `contracts` | `repository` | `repository` |

For a gate at a train tip (#6506), apply the table to each member. The builder
walks the first parents back to the requested base. Each `Batch: merge #PR at HEAD`
must name its second parent and a distinct PR. The final PR routes the request.
Replay each merge with its first parent's attributes and check that the branch
and the merge select the same target. Any target of this union can build at
the tip, even if a later member undoes the change. The work key includes both
base and tip because the checks judge the chain. Ready still checks one change.

The targets follow from the base, the tip, the final PR and the program of
`checks` alone. The first gate of a tip on a host works them out, and the others
take them (#8061). Those that come meanwhile wait for it, with their limit
paused. They stay in memory, for the last 64 tips. A failure is not kept: the
next gate tries for itself. One guarded process answers each question for all
members, so their number does not grow with the group. It reads the members from
its standard input, which has no limit on a remote host as a command line has.
Each build still proves its own checkout.

Everything else ends as not run with the cause `invalid-request`: another
unit, a change that `checks change` refuses (unless that program is outdated, see below), one without a file, and an answer
that names no areas. `iterate`, `custom`, `artifact` and `release` builds and
other repositories have no such rule. Ready keys from before it (`ready.v2`)
answer no gate.

## The rules of main

The built-in checks of a build of `[builder].judge_repository` are those of its own main (#4453): of the base of
a gate, of the fetched main for a role's build, and of the landed commit itself. The
installed `checks` knows the rules of its last update only.

- **Which program:** the newest passed artifact of `units/checks` on this host whose version
  that main holds. If there is none, the installed one (`checks`, `remote.checks`).
  The installed one also judges where the commit in the `version` of its `health` is a newer version of main than that artifact.
  That `version` counts also where a check of its health fails, on this host and over SSH.
- **A copy for each build** (#8601): the builder copies the installed program first and reads its digest and health from that copy, which the steps also run, so an update or rollback meanwhile reaches the next build only. When the installed program is absent, a usable landed artifact still judges.
- **Why not built from the tree:** the artifact was built from main and is there already, and
  its change passed its tests. A build of it would add a compile of the kit to the first
  build after each landing, and could fail for a reason of the host.
- **Until the artifact of a new rule is built** the one before it judges. What that finds
  wrongly in main fails no build, by the next rule.
- **An outdated program** (#8350) is one that is not known to be of the newest version of `units/checks` that main holds.
  The installed one counts as outdated while its `version` names no commit.
  A landing of the kit that only refreshed the lock of `units/checks` is no version: it builds no artifact.
  What it finds in a change is no verdict: the step and the build end as not run, and the reason names the program and main's version.
  This holds for a built-in check and for a step of the recipe whose whole command is `"$HGL_AI_CHECKS" CHECK ...` with plain arguments.
  A retry that reaches its limit without an exit leaves the finding of the first attempt, which is no verdict then either (#8488).
  The same goes for a refusal of `checks change` before the steps, which then is no `invalid-request`.
  A pass stays a pass.
  Past it: build the artifact of `checks` on that host, or install a program that names its commit.
- **The log** of each built-in check ends with the program that judged: an artifact by its version and build, the installed one by the version that it says and its SHA-256.
- With several builders on one platform, only the one that built the artifact has it. The
  others use an older one of theirs, or the installed one.

**Past a landed program that cannot judge** (it fails on every tree, so its repair and its
revert fail too): name its version in `checks_skip` of `[builder]`, a list of commits with
12 to 40 digits each, and restart the builder. The program before it judges then, or the
installed one. An artifact before it does not count as outdated. A refusal of `checks change` names the program and its version, and `build
list` has the artifacts of `checks`. Do so on each host that has the artifact. Remove the
entry after the repair has landed: it only names that version. The builder never goes past
a program by itself, since it cannot tell a fault of the program from one of the change.

A step runs the program as `$HGL_AI_CHECKS`, which no recipe can set, and cannot write it.
Each build of `[builder].judge_repository` has it, also a compile-only gate without a built-in check (#8424).

**A fault of main:** when `checks-contracts`, `checks-units` or `checks-literals` finds
something, the builder runs the same program on the commit that the change starts from. If
each finding is there too, and none is in a file that the change touches, the step passes.
Its `reason` says that it is a fault of main or of the rules, names the files and the
program, and its `exit` stays 3. The log of the comparison is `<step>@main`, which
`req.builder.log` serves by that name. The builder
passes such a step and does not end the build as not run: main has the fault with or without
the change, and the repair of a wrong rule must pass too. A build of main itself has no file
of a change, so its findings never fail an artifact or a release: a release packs what has
landed, and a new rule that an older file breaks must not hold it up. The alert below tells
it. Any other finding fails the step as before, and so does a program that could not judge.
If the first run judged nothing or its comparison did not finish, the findings of the retry
are compared in the same way. The retry and each comparison share the time of one attempt.
The same holds for a step of the recipe whose whole command is `"$HGL_AI_CHECKS" CHECK ...`
with plain arguments (#8424). Not compared are the check `change`, a step that does more, and
one with a `--request` or with a `--root` other than the top of the repository. A head that has no commit in common
with main has no main to compare with, so there each finding fails its step.

**One alert:** the builder sends `evt.builder.fault` for such a fault, once.

- A fault is known by its repository, its step and the finding's rule, file and message, and
  not by its line, the commit, the build or the program. `doc.builder.fault.<repo>.<step>`
  holds what was told, so that holds for every build, builder and start.
- A finding that several steps of a build met is told for one of them: for the built-in check
  if that met it, and else for the first step of the recipe by name.
- The message is redacted and cut at 16 KiB before its key is made. So two findings with the
  same rule and file whose messages differ only after that count as one.
- An event names only the findings that were not told before. A fault that no build met for
  `waits.fault_known` is forgotten.
- `main` in the event is the commit that the change starts from, and the text names it. It
  can be older than the newest main, so a fault that main has repaired since can be told
  once.
- A build leaves all that it met in `faults/<build>` of the builder's `root`, before its
  result, and does nothing on the hub for it. So an alert holds up no build, no result and
  no start.
- Beside its builds, and at its start, the builder compares that with what was told. The new
  findings are counted in an event and known in one write of the document, and the file goes
  after it. While the hub is away it tries again after `waits.result_retry`. An event sent
  again keeps its id. So neither the hub nor a restart loses a fault that a build with a
  result met, while the disk of the builder stays. A build that was cut short tells
  nothing, and the next one that meets the fault does.
- An event shows at most 256 KiB of findings, and `total` counts all of them.
- A document holds the keys of 20,889 findings, those met last. One left out is new to the
  next build that meets it. So where one step finds more than that in main, each later build
  that meets them sends one more alert, until main or the rule is mended.

**Reuse:** the program is an input of the work, by its version and build, or the installed
one by its content and the version that it says. A Ready pass answers a gate only while the same programs are there.

## Reviewed plans

A target without a recipe of its own on main is built by a plan that landed
before the change: `plans/<repo>/<target>/` of this unit, with `recipe.toml` and
`tests.toml` as a unit has them. The builder reads it by Git object at the pinned
main, a gate's base. The candidate's own copy counts for nothing. A change of a
plan is a change of this unit, and is in force once it has landed.

- `kit` and `contracts` always have one, and both run in `kit/`: the whole suite
  of the kit, and its test program `contracts`. A `recipe.toml` in either
  directory counts for nothing.
- A first unit, one that main does not have, needs a plan of its name. It also
  holds `unit.toml`, each file of the unit that a step names, such as `pack.sh`, and
  the unit's `scripts/`, `rehearsal/` and `rehearsal.toml` if there are any. The
  candidate must have each of these files with the same mode and content, and no
  other of the packed ones. This platform must be in its `platforms`. Once the unit
  is on main its own recipe applies, and the plan can go. A unit on main whose recipe
  is missing or broken is no first unit.

A plan leaves out nothing: `left_out`, `[release]`, `on` and `paths` are refused,
as are links, a file without a step for this platform, and a name of another unit
or repository. `recipe activate` installs a plan on every builder host without the
checks for this platform, so another host can pass a request on; a build still
requires this platform. A step may not name a tracked file of the candidate that is
not in the plan. A gate or Ready build by a plan takes no `steps`, and there is no
artifact by one.

The work key has the recipe, as ever, and the tree id of the plan's directory: a
change to `tests.toml` or a script alone is other work. The key of a Ready pass
has the main that it was built against.

Registered plans for first units (each unit's author copies the four files unchanged):

- `scheduler` (hgl-ai#5242): `tests.toml` names the library's (`hgl_ai_scheduler`)
  and `contracts`.
- `slack` (hgl-ai#5317): `tests.toml` names the library's (`hgl_ai_slack`)
  and `contracts`.
- `seat-kimi` (hgl-ai#5346): `tests.toml` names the library's (`hgl_ai_seat_kimi`).
- `watcher` (hgl-ai#5243, for #2399): `tests.toml` names the library's
  (`hgl_ai_watcher`), `unit` and `contracts`. `unit.toml` lists the
  documents that a stall comes from, with `doc.scheduler.heartbeat` for
  `scheduler_stale`.

Each unit names its integration programs in its separate `integration.toml`.

The rules come from v2 at `9fb8f993` (`crates/build-client/src/recipe.rs`, and the
prepare steps in `crates/build/src/driver.rs`), where a recipe is read from main
and never from the candidate. Their tests run here as the recipe, driver and
`stamp` cases. Left out: recipe revisions in the service's store, since a plan is a
file of main.

## The pins of a build

A gate or Ready build uses main's `recipe.toml`, with one exception (#4140): the
`rev` of a `[[git]]` entry is that of the commit that is built. So a change can
raise a pin together with the cases that need it.

- **Which entry:** one with the same `name` and `repo` on main and in the commit. Any
  other difference waits for the landing: a new or removed entry, another `repo`,
  `cargo`, `[[source]]`, `env` and the steps.
- **Which commit:** for a gate or merged Ready the head merged onto main, for head-only Ready the head. A gate of a
  branch from before a raise has main's new pin.
- **It has landed:** where the `rev` is not main's, the commit must be in the history of
  `main` of the pinned repository, else the build ends as not run and names both. An
  older commit is allowed, for a revert. `iterate` and `custom` builds do not check it.
- **Log:** `@pins.txt` among the build's logs names each pin that is not main's, with both
  commits. No step's log can have that name.
- **SDK:** the installer pins stay those of the activated recipe (Grants).
- A reviewed plan takes no pin from the commit. Ready keys from before this rule
  (`ready.v3`) answer no gate.
