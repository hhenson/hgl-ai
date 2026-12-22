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

The agent rechecks the reserved unit's entire gate before and after staging.
The reservation records a digest of the builds, runs and reuse chains in that
proof. Unrelated landings do not invalidate it.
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

Use `hgl-ai deploy status`, `hgl-ai deploy rollback UNIT` and
`hgl-ai restart HOST`. Restart waits for the agent's decision. The operator
way is `hgl-ai deploy override roll UNIT@VERSION --reason TEXT`. To select a
marked artifact, give `--build BUILD` for each platform. An override can
set aside release tests. Each target platform must still be in the landing
and the version's installation manifest.

## Limits

The hub refuses a document above 1 MiB + 64 KiB. All but the last two of these
figures keep both documents below that. Each is a setting in `[deploy.limits]`
of the host file:

| Setting | Default | Acts on |
| --- | --- | --- |
| `warn` | 0.5 | Health warns with `set-size` or `HOST-size` above this share of the hub's limit. |
| `pressure` | 0.75 | Above this share the set is pruned after any event, not only at a tick. |
| `retire`, `rest` | 0.375, 0.25 | Above `retire` a host report drops finished orders, down to `rest`. |
| `attempts` | 8 | Newest attempts and newest passing ones kept per version and platform, and displaced runs per build. |
| `asks`, `overrides` | 64, 64 | Rolls that can wait, and the places more that an override has. |
| `requests` | 512 | Unsigned request IDs remembered. An older request is refused. |
| `signed` | 1024 | Signed orders from elsewhere, for good. |
| `restarts` | 16 | Finished restarts kept per host. |
| `health_every_seconds` | 2 | Between two health questions of the agent after a hand-over. |
| `health_restored_seconds` | 30 | The least time to ask a version already put back. |

The service and each agent read their own host's file again at each use, so a
change needs no restart. It counts from the next event or tick. A health check
under way ends with the figures that it began with. All the figures are
checked together: `0 < rest < retire < warn < pressure <= 0.926`,
`0 < health_every_seconds <= health_restored_seconds <= 300`, each count is at
least 1, and full request histories and queues must fit below
`warn`. If the file is refused, the last good figures stay, also over a
restart. The set and each host report hold the figures in force under
`limits`, with the reason in `refused`. `deploy status` shows both, and health
has `set-limits` and `HOST-limits`.

Each tick, and each start of the service, drops from `doc.deploy.set` what no
version in use needs. In use are the wanted version and the latest landed one,
each host's installed and prior versions, the target of a waiting roll or the
flight, and every version that a package in use packs. Those keep their
builds, runs, reuse and retry links, and `attempts` more. A roll to any other
version, or of a unit with no landing in the set, is refused.

Dropped results leave a fence: a build or run that is unknown and no newer
than one dropped at its place is ignored, with a warning in the log that
names both. A signed order for such a build is refused. If the target host has
no report, a fence of any platform refuses it. An order can name a build that
is still to come: that build is taken at the order's own place, even if a
fence passes it meanwhile. Deploy's own orders carry a sequence number, and
are valid only as the flight.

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

Nothing is dropped while a host report is unreadable, as its versions are
unknown. To retire a host, stop its agent, let its order finish and delete its
`doc.deploy.host.HOST`. Its versions and health conditions then go too.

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
The agent checks a fresh up event for the host and boot, then requests health
from that host. During a hand-over the old process can answer too, so only an
answer with the `id` of that up event counts. The agent asks again every
`health_every_seconds` until 300 seconds after the hand-over, then the roll
has failed, also when the agent was away meanwhile. A version put back whose
start is recorded still gets `health_restored_seconds` then. A version whose
kit does not give the `id` cannot be verified as a service: it is rolled back.
It can still be the version put back, as it then runs alone. Command checks
receive the agent's selected host file and only the lookup variables `HOME`,
`XDG_CONFIG_HOME` and `PATH`.

## Verification

Run `sh ci/v3-gate.sh deploy` at the repository root. Paused-time tests
exercise interruption, replacement, pins and reboot decisions. Integration
starts the real service on JetStream with played peers and an in-process
host helper. Linux also runs the privileged helper under mapped Podman
users. This helper test is independent of release selection.
Fleet health exposes durable conditions for the coordinator and notifier
(#2399, #2400).
