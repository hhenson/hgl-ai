# Deploy

Moved from v2 at `96f595fd1f04a002f9e6fa3b825232375ef8ba10`.
The host journal, order signing, deployment rounds, command deadlines,
A/B selection, binary watcher and privileged helper come from that tree.
The unit links the kit and has its own Cargo workspace.

## Operation

Run `hgl-ai-deploy serve` once and `hgl-ai-deploy agent` per host.
The kit host file's `[deploy]` section supplies `host`, `repo`, `contracts`,
`hub`, `credential` and `keys.install` (public NKeys). Only the service needs
a separate signing credential at `signer`. Both service and agents read
`manifests/<commit>/<unit>/unit.toml` for installation permissions and
`manifests/<commit>/release/release.toml` to check package inputs against
the versions at that landing.

The service stores the current set, proof references, pending requests and
one signed order in `doc.deploy.set`. Each scheduler tick admits ordinary
rolls independently. A unit needs a complete artifact and full release-test
pass for every platform in its landing. A package also needs a full
release pass for each exact artifact it packs on that platform, including
older versions. Deploy status keeps the last admission failure per unit
in `stalled` while other units roll.

An event can come again, and `unskip` gives it at its first place, after
later ones. The set keeps the place behind each version, build and run, and
an event changes only what an earlier one left. A late landing thus corrects
the inputs of the releases that landed after it. It does not undo a later
landing or roll. In a set from an older service, no older event changes what
is wanted: roll that version by request.

A package must hold the versions of its release tree. The set notes them at
the release's landing. It can lack one that landed before the set began, or
all of them for a release from before an upgrade. Deploy then takes the
version that the builder read from the tree and named in the package. The
artifact's record must name its own landing, and no landing that is known may
disagree. Otherwise the release stays in `stalled` with the reason. The input
still needs a release verdict in the set. Where that event is gone, the
tester's `fresh` override of the run gives a new one.

The agent rechecks the reserved unit's entire gate before and after staging.
The reservation records a digest of the builds, runs and reuse chains in that
proof. Unrelated landings do not invalidate it.
A pass counts only with the full recipe behind it, in each record of a reuse
chain. At least one step ran, and each ran whole. A step can be skipped only
by its trigger, the landed recipe or the signed `without`. A build whose
files the builder removed proves nothing.
An incoming signed order needs that proof for the specified
build on the target host's platform, which must be in the landing.
The gate may cover more platforms than the unit can run on. Installation
also requires the target platform in that version's archived `unit.toml`.
The service checks installation permission and the underlying work, including
reuse and replacement, before signing. The agent verifies the order, confirms
delivery through `req.deploy.roll` and rechecks the target manifest.
The host report journals each transition
and the event still owed. The service waits for completion before signing
the next order. Rollback pins the prior build.

Deploy retries a replaced packed input or the build behind a reused test
before it can use dependent evidence. A new input cannot repair an old
package or verdict. When the parent is still in force, deploy waits for a
new package or release verdict. In deploy status, `waiting` maps the held
build or run to the retry that caused the wait. An ID mapped to itself
records a permanent still-in-force refusal. Other units can roll meanwhile.

After the dependency passes, the operator can run
`hgl-ai deploy recover ID --reason TEXT` with the held package or run ID.
Use an operator host file with the archived manifests. This requests the
builder's or tester's audited `fresh` override for that ID. It invalidates
the producer's prior result, including other uses of that work. Deploy
cannot invoke this override under its service identity. An accepted retry
never changes a signed order's build. A replacement needs its own proof.

A roll waits until another unit installed in the fleet provides each contract
that the new version consumes. Alternative providers are fine, but every
installed one that offers the contract on some host must offer it on each.
This holds also where another version of the provider is wanted. A contract
that no wanted, installed or kept version of another unit provides does not
hold a roll, as a reader can land before its provider. Deploy status names it
in `unprovided`, with the unit and version that consume it, while that unit
rolls.

Use `hgl-ai deploy status`, `hgl-ai deploy rollback UNIT` and
`hgl-ai restart HOST`. Restart waits for the agent's decision. The operator
way is `hgl-ai deploy override roll UNIT@VERSION --reason TEXT`. To select a
marked artifact, give `--build BUILD` for each platform on which a host runs
the unit. Other platforms of the gate need no build. An override can
set aside release tests. Each target platform must still be in the landing
and the version's installation manifest. An override ends when a host joins
on a platform that it has no build for.

## Limits

The hub refuses a document above 1 MiB + 64 KiB. Each tick, and each start of
the service, drops from `doc.deploy.set` what no version in use needs. In use
are the wanted version and the latest landed one, each host's installed and
prior versions, the target of a waiting roll or the flight, and every version
that a package in use packs. Those keep their builds, runs, reuse and retry
links. Beside them the set keeps, per version and platform, the newest 8
attempts and the newest 8 that passed, and 8 displaced runs per build. A roll
to any other version, or of a unit with no landing in the set, is refused.

Dropped results leave a fence: a build or run that is unknown and no newer
than one dropped at its place is ignored. Deploy's own orders carry a
sequence number, and are valid only as the flight. The agent refuses a
sequence that it has passed. It keeps a short digest of each finished order
that has none. A signed order from elsewhere has no age, so its ID stays:
after 1024 of them use `hgl-ai deploy override roll`. Request IDs from before
this limit also stay, but do not count. A signed order's ID must not look like
one of deploy's, a SHA-256 in hex. 64 rolls can wait, and 64 overrides more.

A request ends with its roll or without it. One for a version that has not
landed is refused at once, also a rollback to the version that install put
there first. One that was taken ends without its roll when its build is
replaced, when it names a wrong prior, when the roll fails or when it has
waited too long for its proof or its host. The unit then goes back to the
version that was wanted before, unless a host already runs the requested one.
`closed` in deploy status lists the last of these with the reason. Ask again
to try again.

`[deploy.requests]` in the service's host file sets the two figures. The
service reads them again on each tick, so a change needs no restart:

| Setting | Default | Meaning |
| --- | --- | --- |
| `wait` | `"24h"` | How long a request can wait, above 0: a number with `s`, `m`, `h` or `d`. |
| `closed` | `32` | How many ended requests deploy status lists, at most 1024. |

`requests` in deploy status shows the values in force. If the file or a value
is bad, both last good values stay, also over a restart, and `settings_error`
says why. A setting that is left out has its default.

Nothing is dropped while a host report is unreadable, as its versions are
unknown. To retire a host, stop its agent, let its order finish and delete its
`doc.deploy.host.HOST`. Its versions and health conditions then go too.
Health warns with `set-size` or `HOST-size` at half the limit.

## Host boundary

`[deploy.agent]` supplies `platform`, a local instance `lock` and a fixed
`reboot` helper. Each `[deploy.agent.units.UNIT]` supplies an absolute
`helper`, private `stage`, installed `binary`, builder `artifact` path and
`service` boolean. Install provisions the initial image and journal, fixed
helpers and narrow sudo grants. The agent never takes a path from an order.

The exported root helper is Linux-specific. Each unit has its own protected
directory with `hgl-ai-deploy`, `common.sh`, `private` and a `profile` of
`deploy_user`, `binary`, `stage` and optionally `manager`, one key and value
per line. `systemd-pair` expects a protected `labels` file with the two
notify service names. The service manager must drain on stop. A macOS
installation needs a native helper implementing the same verbs and receipts.
The agent checks a fresh up event for the host and boot, then requests
health from that host. During a hand-over the old process can answer too, so
only an answer with the `id` of that up event counts. The agent asks again
until 300 seconds after the hand-over, then the roll has failed, also when
the agent was away meanwhile. A version put back whose start is recorded
still gets 30 seconds then. A version whose kit does not give the `id`
cannot be verified as a service: it is rolled back. It can still be the
version put back, as it then runs alone. Command checks receive the agent's
selected host file and only the lookup variables `HOME`, `XDG_CONFIG_HOME`
and `PATH`.

## Verification

Run `sh ci/v3-gate.sh deploy` at the repository root. Paused-time tests
exercise interruption, replacement, pins and reboot decisions. Integration
starts the real service on JetStream with played peers and an in-process
host helper. Linux also runs the privileged helper under mapped Podman
users. This helper test is independent of release selection.
Fleet health exposes durable conditions for the coordinator and notifier
(#2399, #2400).
