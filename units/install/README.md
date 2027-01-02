# Install and doctor

Copied from v2 at `47b29501cac978b8281528aba621a8704f6e5104`.
The Linux plan, systemd user units, NATS renderer, path checks and fixtures
come through that revision's `packaging/v3-linux` (#2685). The unit also
takes the v2 NATS configuration reader, single-user file checks, command
runner, service path, terminal prompt, doctor report and host checks,
Forgejo rights table and cold-store inventory. The kit owns the credentials,
account renderer, streams, buckets and check format. No v2 crate is linked.

## Operator sequence

Run `hgl-ai-install` with the group word, as the dedicated service user in
a clean environment. The installed front accepts the same arguments after
`hgl-ai`. Add `--json` to any command for one JSON result. Install returns
`ok` and `messages` or `error`. Doctor returns an array of checks. An unreachable
hub gives exit 10. Keep all profiles private. Never supply a seed on
the command line.

1. On Linux use the **same** TOML profile as #2675. Its fields are
   `machine`, `account`, `uid`, `home`, `host`, `listen`, `loopback`,
   `client`, `local`, `monitor`, `memory_mib` and `file_mib`.
   `stream_consumers` (1000 to 100000, 10000 without the field) is how many
   consumers one stream may have. The server's own default of 1000 is too few:
   the bridge keeps one on `NOTE` for each worker, and at the limit v3 stands
   still (hgl-ai#5403).
   `reply_age_seconds` (600 to 86400) is how long the hub keeps a reply and
   knows a request that is asked again. A new hub gets 7200. Without the field
   a hub that is there keeps its own age, so the commands that apply its own
   profile (`install profile` names none) do not change it. Apply sets it on
   the running hub without a restart, also while v3 services run; a bad value
   is refused before anything is written. `prepare` names a change, and
   `doctor` shows the age in force. `memory_mib` is
   64 to 4096, for the range of `file_mib` see "A change of a running hub".
   Keep the running hub's own figures. Run `install prepare` and
   `install verify` with the profile on stdin. Review drift before
   `install apply`. Only apply installs or activates the hub. An unchanged
   apply retains the running process, store, keys and application settings.
   The first installation needs the application units stopped and disabled. What
   may change while they run is in "A change of a running hub". The
   operator key stays in the private hub credential directory. Shared reads
   remain broad pending #2479. Only a new installation with its private
   initialization record can create streams. Missing established
   state requires recovery from a verified backup.

   `buckets` beside `generation` records the units whose bucket this hub was
   given. A hub without it takes the names from its installed `nats.conf`.
   An identity that the contracts add later (#3266) is not in it: apply
   checks every older stream and bucket, makes the new empty bucket, and
   then records it. An interrupted apply goes on at the next run. A
   recorded bucket that is missing still refuses, and nothing is made.
   `receiver` has a key and a bucket but is no service.
2. On macOS use the verified homes and dormant launch jobs from #2663. In
   the seat home supply that host's private 0600 bridge credential. The
   Mac has no operator key. If this Mac runs the fleet scheduler, see below.
   A deploy agent is optional there and has a key of
   its own, see "The deploy agent of a Mac". Builder and tester have a home
   of their own, see "The build home of a Mac". One person's own Mac needs
   no account and no root step, see "One person's own Mac".
3. Feed `install stage` a separate TOML table. Set `machine` to the result of
   `uname -n`, `user` to the service login, `host` to the assigned hub label
   and `endpoint` to the client URL. For each reviewed entry point supply
   `[program."<role>"]` with absolute `path`, lowercase `sha256` and matching
   `unit.toml` path in `manifest`. Use `bridge.<host>`, `rules`, `state`, etc.
   Supply service-specific values in `[program.<role>.settings]`. The
   installer fixes the hub endpoint and credential paths. Stage the
   worker tools first or together with the workers. Set
   `program.builder.settings.toolchain` to the compiler fingerprint and
   `tree.clone_url` to a public URL template containing `{repo}`. For
   further users complete step 6 and set `tree.shared_places = true`
   before staging tree or roles. The work root is pinned. Stage
   this table before or with roles. Roles and workers share these settings,
   including optional `tree.branch_prefix`. Supply reviewed skills
   under `[skills.<name>]` with absolute `path` and `sha256`.
   `[limits] adaptor_seconds`, 300 by default, is how long an adaptor's
   `describe` or `usage` may run. Stage refuses less than 254, the
   adaptor's own default limits together, since the adaptor must end its
   CLI itself. It can be staged alone and acts from the next command. A
   refused value leaves the last one in force, which doctor shows.
   The other figures of `[limits]` work the same way:

   | Figure | Default | Acts on |
   | --- | --- | --- |
   | `command_seconds` | 60, at least 10 | Any other command of `stage`, `login` and `doctor`. Of a sign-in it bounds each step after the adaptor's result or a cancelled paste, and never the wait for the person. The probes of cap get three quarters of it. Before the first stage it is 60. |
   | `health_seconds` | 20 | Doctor's question to a service for its health. On the hub's host alone. |
   | `start_health_seconds` | 90, 1 to 3600 | How long `install start` waits for a started service's health report when no wait is given on the command line. On the hub's host alone. |
   | `usage_age_seconds` | 300 | The oldest reading of a login's usage that doctor accepts. |
   | `program_mib` | 512 | The largest program that stage takes. It counts in the stage that names it. |

   What ends at one names it. Two sizes are no settings: 16 MiB for a managed
   file, since the host file has to be read before any setting in it is known, and
   64 MiB for a backup's manifest, on which the host that writes it and the one
   that restores it must agree.
   `store_warn_percent` (60) and `store_fail_percent` (85) are from how full
   the hub's store is doctor warns and fails, see "Health". They go to the
   hub's host alone, are 1 to 100, and the first is below the second. A
   figure that `[limits]` does not name stays as it is.
   Each save on the hub's host also writes them, with the hub's monitor
   address, to `[hub_store]` of the host file. The bridge takes them from
   there (#4021). Set them in `[limits]` alone. A host that was staged
   before this has the table from its next stage on: `[limits]` with one
   figure is enough.

   On the hub host, these commands use the existing operator connection to
   read `install.client.<host>` from `doc.rules.rules`. An explicit wait for
   `install start` bypasses the rules read. With the default wait, start
   reads `start_health_seconds` alone. A read or validation error stops the
   command before it starts any services. The landing-window health check
   reads `health_seconds` alone and reports a read or validation error as
   unknown lander health. Doctor uses `adaptor_seconds`,
   `command_seconds`, `usage_age_seconds`, `health_seconds`,
   `store_warn_percent` and `store_fail_percent` and reports the effective
   figures. Removing a field restores its staged value or the default above.
   Both store thresholds must be ordered after applying the overrides. Doctor
   reports a failed rules read or invalid value and uses the staged limits.

   The remaining installer settings stay local for these reasons.

   - Stage can run before the hub is reachable. It uses local command and
     program size limits and saves fallbacks for connected commands.
     Build-home setup uses its local read deadline and default to prepare
     the host. The single-user bridge exit deadline is written into the
     launch configuration during setup. The bridge reads its thresholds from
     `[hub_store]`.
   - Pair limits govern a local transition and the service files it writes.
     The clock margin checks local file timestamps, the lander stop
     limit goes into the service file, and the command answer ceiling bounds
     what the local helper returns. These paths have no rules reader.
   - Owner, console, release and pair-manager plan waits, reload intervals,
     shared command and forge call budgets, forge feed rows, sudo answer size
     and root window rounds belong to root-owned deployment operations.
     Hub reply retention and worker name length are bootstrap inputs.
   - Forge backup and restore can run offline. Both sides use the same
     manifest size ceiling. Restore takes its age limit from the command line
     or its fixed default.
   - Read cleanup uses the hub administrator's stream context. Its page,
     fetch, concurrency, age, idle and answer limits have no rules reader.
     The login redaction length, login and weight file ceilings, generic
     command timeout and window history length are local safeguards without
     corresponding installer rules fields.

   `[load]` names the volumes that this host's bridge reports (units/bridge,
   `now.volumes`), on the hub's host and in a seat home:

   ```toml
   [load]
   volumes = [{ name = "system", path = "/" }, { name = "builds", path = "/srv/builds" }]
   ```

   At most as many as `load_volumes` of `[bridge.tuning]` in this host's file says:
   8 where it is not set, else 1 to 64. Where the bridge would refuse that table, a
   stage of `[load]` is refused too. The same stage can set the figure, as below.
   A name is 1 to 32 of `a-z`, `0-9` and `-`, a path is absolute or
   starts with `~/`. It can be staged alone, replaces the whole list and needs no
   restart: the bridge reads it at each sample, and its health row `load` shows
   the list in force. A stage without the table keeps the list, `volumes = []`
   empties it, and a refused one leaves the last.

   `[bridge.tuning]` sets figures of this host's bridge, on the hub's host, in a
   seat home and on one person's own Mac (#7210):

   ```toml
   [bridge.tuning]
   load_volumes = 12
   ```

   units/bridge, "The library", has the figures, their defaults and their bounds. Stage
   checks them by the same rules, together with those that the host has, and takes no
   other key of `[bridge]`. It can be staged alone and needs no restart: the bridge
   reads the figures at each beat of 30 s, and its health row `settings` shows those in
   force. A figure that the table does not name stays as it is. To undo one, stage its
   default. A `load_volumes` below the number of volumes in `[load]` is refused unless the
   same stage gives a shorter list.
   Do not edit the host file by hand: each later stage refuses it as `unexplained host
   file drift`. A bridge from before a figure does not start with it, so stage the newer
   bridge first. **A figure once set cannot be taken out again:** its default is written
   too, and a stage that leaves it out keeps it. So this host cannot go back to a bridge
   that does not know it. Before you set a new figure, be sure that you need no such bridge.
4. The base is `.local/share/hgl-v3` under the Linux service home, or the
   Mac seat home. Service managers call `bin/<role>` with zero arguments.
   The Linux bridge uses `bin/bridge` for `bridge.<host>` and the bootstrap
   host file. The bridge calls `bin/roles`. Other services get private
   `services/<role>.toml` files through `HGL_AI_HOST_FILE`. The builder
   runs `builder serve`, the tester runs `test serve`, each with its own
   `[hub]`, `[tree]` and unit settings. Deploy takes `serve` or `agent`.
   The scheduler takes `serve`. Other service inputs must support a
   zero-argument start. With per-host worker contracts, use the
   qualified principal in the profile. The local worker launcher keeps
   its short name.

   `install deploy-setup` prints the tables of deploy and its agent, see
   "Deploy on the hub's host" and "The deploy agent of a Mac". Deploy takes a version's `unit.toml` and
   `release.toml` from its build record, so stage asks for none. Only a
   version whose record has no `files` needs its reviewed manifests here,
   by landing commit under
   `[manifests.<commit>]`. Each `"<unit>/unit.toml"` or
   `"release/release.toml"` key takes an absolute `path` and `sha256`.
   The release list and `"release/unit.toml"` go together. Staging keeps
   them under `manifests` in the base and sets that location for both
   deploy roles. Leave the `manifests` setting out of their profiles.
   The two roles need different versions:

   - The agent checks each order's target version of its own units.
     Whenever the wanted set includes `release`, an ordinary order for
     any unit rechecks that whole set, so an agent with only `tree` also
     needs the wanted release pair. A signed or override order of
     `release` needs its own.
   - The service makes the same checks for the whole fleet, and checks
     compatibility between units. Supply the target's wanted version and
     the version it replaces on each host. For every other unit on any
     host supply the wanted, installed and prior (rollback) versions.
     Staging cannot see the fleet, so compare the archive with
     `doc.deploy.set` and the host reports before a roll.

   Both profiles need `repo` and `keys.install` with public user NKeys.
   `keys` holds only `install` and `restart`, which stay disjoint. The
   service needs `signer` and the agent its complete `[agent]` table. A
   pinned profile cannot be completed later. Each archived file adds a
   pin to the host file, which stays under 16 MiB. Staging refuses a
   batch that would cross it before publishing any file. Before a
   rollout stage a table with only the new versions. A staged version
   never changes. Take the files from the landing commit: staging checks
   the digest, contract and unit but cannot confirm the commit. An
   archived file without a review stops staging and fails doctor,
   including when no deploy role is staged. After an interruption repeat
   the same table.

   A deploy role staged before this archive receives the location with
   the first versions, so supply every version it needs in that table
   and restart the role afterwards. Until then repeating its program
   leaves it unchanged. If
   `manifests` was set by hand, stage the versions together with the
   program and without that setting. On a Mac the same holds for
   `program."deploy-agent.<host>"`, the one part of deploy there.

   The command tree is `.local/bin/v3` under the role home, inside cap's
   existing read grant. Only commands, manifests and reviewed skills go
   there. Its `bin/hgl-ai` is the front, with separate group binaries
   under `units/<unit>/bin/hgl-ai-<unit>`. Direct `bin/tree` and `bin/cap`
   prepend the group for worker calls. Direct `bin/checks` receives the
   operation first. The base's `bin/hgl-ai` forwards to the front. Bridge
   and roles put the command tree first on PATH. It includes direct seat
   adaptors even when they have no command groups. On Mac the launchers
   retain the bootstrap Git directory before system tools. Private vendor
   programs in the login's `.local/bin` and `.cargo/bin` follow system tools.
   A Mac bridge and its roles also use the seat login's `toolchain/bin`.

   On a Mac seat, the build and test wrappers offer status and log, and the
   seat has no builder or tester service credentials, so direct starts are
   subject to the existing hub permissions and sandbox. `program.forge` gives
   a Mac seat the `issues` client alone: no service, credential, settings
   or includes.

   Stage replaces nothing that it staged before, unless the program's table
   says `replace = true`. Then the program and its settings become the ones in
   the table, which has to be complete. Stop a service before its program is
   replaced: stage refuses while it is not seen stopped. On Linux run
   `systemctl --user stop hgl-v3-<component>.service`. In a Mac's seat home
   empty `queue-bridge`, and have the launchd job `org.hgl-ai.v3.bridge`
   stopped (`launchctl print system/org.hgl-ai.v3.bridge` says `not running`).
   launchd can also keep `spawn scheduled` and start the job every 10 seconds with
   an empty queue. That counts as stopped where two looks 11 seconds apart say so,
   no process of the service is seen and no request comes or goes from the first to
   the second, and root's start script is the bootstrap's own, which refuses
   without a request. `install stopped bridge` says by this rule
   whether it is, with exit code 0, and doctor shows `stopped; launchd still tries`.
   The builder and the tester in the build home have the same rule.
   Settings alone may change while it runs, and
   those that it reads only at its start need a restart. The word may stay in
   the table. The contracts tree, the landing policy, the skills and
   `[tree]` cannot be replaced this way. The owner replaces the policy, see
   "Other landing rules".

   A command that runs from its place is not replaced either, see "A unit without a service".

   No application is enabled. Retry interruptions with the same inputs.
   Stage and doctor check the host generation, file digests and Linux
   application definitions after setup. Keep the original bootstrap stub
   unchanged before staging. A changed managed file stops adoption.
   Hub grants change as "A change of a running hub" says.
5. Stage selected seat adaptors and cap. Keep vendor programs private on
   the staged path. Run
   `install login ACCOUNT --runtime RUNTIME --user USER` before adding a
   rules row. Claude uses a paste, others a device code unless given
   `--pasted`. A successful sign-in records the runtime, user and
   `login_dir` capability in a file of its own, `bridge/logins/<account>.toml`.
   `bridge` is beside `bin` and the `logins` directory of the CLIs. The host
   file is not written, and a bridge with hgl-ai#5684 takes the login up
   without a restart. An older bridge does not see it. Logins that the host file has from before, under
   `[install.logins.<account>]` and `[bridge.logins.<account>]`, stay in force
   until a file of the same account replaces them.
   Sign-ins of several accounts can run at once, and a stage beside them. A
   second one of the same account is refused meanwhile, and so is one of
   another account where the CLI keeps one login per user. A stage that
   replaces the adaptor of a pending sign-in is refused, and so is a handover
   of its user to the console or the release.
   `install login ACCOUNT --remove` takes the registration away: it removes the
   file, or for a login of the host file writes one with `removed = true`. The
   CLI keeps its own sign-in in `logins/<account>`. Take the account out of the
   rules first.
   A failed sign-in shows the adaptor's reason. It shows only "login refused"
   where the reason has a code, an address, a credential or control characters.
   A retry verifies the registered sign-in with usage. Use `--reauth`
   for an explicit new sign-in. Native logins are limited to one per
   user and runtime. AGY needs `--pasted`. AGY and Kimi need their one account selected
   before the sign-in, AGY's by a stage of `seat-agy` with this:

   ```toml
   [program.seat-agy.settings]
   account = "agy-a"
   ```

   The selection registers nothing, and later stages keep it with or without the table.
   Another account is refused.
   A seat takes the settings that its manifest declares by the keys of its own table, as in
   `settings = ["account", "usage"]` of its `unit.toml`, and stage refuses every other key.
   One that declares none takes none. `seat-agy` takes `account` also without a declaration.
   A given setting replaces the one of the same key, and one left out stays.
   `logins` and `host` are stage's own. Stage takes any `seat-<runtime>`, without a list of them.
   Kimi needs both of its settings before the sign-in.
   The manifest that is staged with it has to declare them, `settings = ["account", "usage"]`.
   One from before hgl-ai#8095 does not, and stage says "unexpected program settings":

   ```toml
   [program.seat-kimi.settings]
   account = "kimi-1"
   [program.seat-kimi.settings.usage]
   managed = "managed:kimi-code"
   default_region = "mainland"
   regions = [{ name = "mainland", base = "https://usage.example/v1" }]
   ```

   The host file is
   `bridge/host.toml` on Linux and `host.toml` on Mac. It contains paths,
   never seeds. The bridge supplies account reports and binding checks
   (#2684).
   Each change saves a copy in `.host-recorded` beside its generation.
   `install host-file` shows the current, recorded and saved digests, including when drift prevents an ordinary open.
   `--accept REASON` validates the current file and records its contents and digest.
   `--restore REASON` validates and restores the recorded contents and digest, so the two move together.
6. The first hosts need no further user: every login there runs under the
   bridge's own. A login of another user is reported and takes no turn yet
   (#2684), so give no worker or control seat to one. It would be needed for a
   second account of a runtime whose CLI keeps one login per user: AGY and Kimi.

   For an existing further user, `install root BRIDGE USER` **prints** the
   owner script. Both dedicated logins must already belong to
   `hgl-v3-places`. Review the script and run it as root with the same
   reviewed installer binary as its only argument. It verifies the digest,
   publishes the helper and sudo rule on their respective filesystems and
   provisions `/opt/hgl-v3/places`. A retry finishes a directory that an
   interrupted run left empty. Only the bridge can add registry entries.
   Shared tree and role launchers and the further user's confined turn
   use umask 007 for new checkout files. Bridge, login and transfer commands
   retain umask 077. Keep both homes and login directories private. Login
   and doctor verify that each user can reopen the other's disposable
   source for editing, including a new subdirectory from the further user.

   The helper resolves the target's passwd home, checks ownership and runs
   with a clean environment. Prepare that user's 0700 home, `logins` and
   `bin`, 0600 `host.toml`, and 0700 `bin/seat-<runtime>` and
   `bin/confined-turn`. Only the latter handles `run`. No second bridge.
   For bridge integration (#2684), call `hgl-v3-seat RUNTIME VERB
   --request - --json` for `export`, `accepts`, `import`, `where` and
   `forget`. Where the helper itself refuses a call, it says so in one
   line on stderr: `hgl-v3-seat: refused PART CAUSE: `, then the text of
   these two codes. Both are of a closed set (`src/refusal.rs`). Doctor shows
   its own text for them in the row `<account> shared places`, and nothing
   else of stderr. Sudo and an older copy of the helper give no such line,
   and the row then has the exit code.
   Send one compact JSON line on stdin. Append the bundle through
   EOF for import. Export appends the bundle after the adaptor's JSON line
   on stdout. The helper substitutes private paths for `in` and `out`
   and limits each bundle to 256 MiB.
7. Before landing, stage the contract tree under `contracts` and supply
   `[landing]` with `path` and reviewed `sha256` for a fresh root-owned
   v3 policy outside the service home and the legacy policy directory.
   Staging pins one digest and path, and refuses another policy. Each reader must declare
   `file.lander.landing.v1` and accept the landing setting. The lander
   provides that contract, the coordinator and the forge adaptor consume it. Stage
   writes the path into the settings of each: `landing_settings` for the adaptor,
   `landing` for the others. Doctor checks them and names one that differs. An
   adaptor that was staged without the path needs one stage with `replace = true`,
   also in the file of `install landing`, and a restart. Check remote login, hook and Git rights through their health
   reports. Enable each reviewed service separately. Automatic rolls need
   the protected helper and compatible service manager (#2667, #2681, #2682).

## From a release package

Unpack the release. From its root, print the tables for this host's programs.

```sh
bin/hgl-ai install programs cli install bridge.one > programs.toml
```

Use the assigned host label in place of `one`. Without roles the command
lists every unit under its plain name. Both `deploy-agent` and
`deploy-agent.<host>` use the `deploy` unit. The running installer finds the root
above `units/`. To read another package, pass `--root DIR`. The paths point
to the resolved files. Add `--contracts` for the build home's contract tree
and `--replace` to mark each program for replacement.

Put the host's `machine`, `user`, `host` and `endpoint` before the first
table. Add the settings and other tables from step 3 and supply the host's
credentials separately. Keep the package in place through staging.

```sh
bin/hgl-ai install stage < programs.toml
```

The package does not contain the hub server program.

## One scheduler for the fleet

1. As the Linux service user, run `install prepare` and `install apply` with
   the current hub profile. Adding the scheduler alone reloads the hub and
   leaves all services running. Keep the issued `nats/credentials/scheduler.cred`
   in place.
2. Stage `[program.scheduler]` on the Linux hub for the operator's commands
   with the reviewed `path`, `sha256` and `manifest` from the staging instructions.
   Stage writes `[scheduler.hub]` in `services/scheduler.toml`. It also updates
   an existing `operator.toml` without restarting any service.
3. Run the service on **one** host. If it runs on a Mac, keep the Linux
   service disabled. Privately copy the scheduler key to the Mac's
   `credentials/scheduler.cred` (0600) and stage the macOS build there
   (#6158). The scheduler lease allows one generator.
4. Start rules and deploy before the scheduler. Stop the scheduler first
   for a full shutdown. Disable it on the old host before moving it.

| Host | Start | Stop and disable |
| --- | --- | --- |
| Linux hub | `install start scheduler` | `systemctl --user disable --now hgl-v3-scheduler.service` |
| Single-user Mac | `install apply --single-user` | `install stop scheduler --single-user` |
| Dedicated Mac, after the owner registers the dormant job (#6160) | From the seat home, `../launch-scheduler start` | Remove `queue-scheduler/ready` and end the job |

Linux and single-user macOS need no root command. Doctor checks the local
service or launchd job. On Linux it also asks a running scheduler for its
lease and schedules. Use `rules show schedules` and `rules set schedules.NAME
JSON --reason TEXT` to choose the cadence, grace and expiry. With no schedule
there is no automatic tick. Each tick lets deploy consider a roll.
`schedule trigger NAME` requires the running service.

If the scheduler is down, use the Linux service login with the staged CLI
and scheduler from #6158. Give the schedule name and a one-line reason.

```sh
v3=$HOME/.local/share/hgl-v3
HGL_AI_HOST_FILE=$v3/operator.toml "$v3/bin/hgl-ai" schedule tick NAME --reason "scheduler down"
```

The command refuses a held lease. Otherwise it gives one immediate tick,
records the operator and reason, and leaves planned ticks unchanged.

## Before adding a Mac

Give the owner the reviewed `mac-host.sh` alone. From its directory, in an
ordinary login, run `/usr/bin/env -i /bin/sh ./mac-host.sh --check` (#6159).
This inventory needs no profile, network, sudo or service login. It reads
system limits, space, occupied local role IDs, launchd and slot selections.
It checks tool locations without running the tools. A system compiler may
be a stub. The SDK reading comes from the selected developer directory.

`unknown` or `incomplete` means the reading could not be confirmed. An
override and a running job can disagree during handover. `DONE:` means the
inventory finished. It does not authorize a switch. Private configuration,
the shared memory budget and the build login's actual tools still need
verification. This version accepts only `--check`.

### Fixed shares for simultaneous builds

Use the reviewed installer's read-only check before staging both workers.
The build stage is the caller's private 0600 file. Keep the old builder's
configuration on its own host and out of both v3 homes.

```sh
hgl-ai-install install mac-budget BUILD_STAGE HEADROOM_GIB V2_GIB V3_JOBS < V2_CONFIG
```

Once v2 has retired and its work has finished, pass 0 for its share and
redirect from `/dev/null`.
Otherwise the v2 configuration must set a positive `builder.step_memory_gib`
within that share. The report gives the configured places, pool and reserve.

In each worker's `settings.resources` set positive `concurrency`,
`step_jobs` and `step_pool_gib`. Set the builder's `step_max_parallel=1`.
The two pools, the v2 share and positive headroom for
the system, seats and peaks must fit physical RAM. Each pool must also fit
after its own `step_reserve_gib`. Memory scratch comes out of the tester's
pool once. It must leave space for tests.

Budget `V3_JOBS` across both workers. Each uses `slots` (default
`concurrency`) times `step_jobs`. Leave `jobs_by_step` empty on both workers.
Recipes and live rules can still exceed these defaults (#6180, #6181).
Keep a host requiring a strict ceiling out of routing until that is enforced.

The check only reads startup settings. Before routing work, verify the
running v2 builder's figures separately. Check v3 overrides with
`build resources` and `test resources`. Reservations can be exceeded.
On macOS `cap` limits each command tree. Its host-wide admission settings
apply on Linux only (#6176).

### Fresh dedicated Mac with worker pairs

`install mac-host < profile > mac.sh` prints a host-specific script for
review. Generate it in the private input directory. Keep the inputs, output
and their digests off the forge. Use the same reviewed installer revision
for generation and execution. Do not combine this with the four-job
bootstrap or the bridge migration below.

| Local input | Contents |
|---|---|
| `build.toml`, `deploy.toml` | Private 0600 `install stage` files for the same host, endpoint and `uname -n`, under different role names |
| `build.tar` | Native toolchain, private Cargo and Git settings, read-only forge include, worker keys, contracts, tools (including nats, nats-server and node), programs and stage sources |
| `deploy.tar` | Host deploy-agent key, contracts and stage sources. Only a seat host also takes the bridge key, roles, adaptors, all three Codex executables and the native Rust distribution of the series in `rust-toolchain.toml` under `toolchain/` (including `rustfmt`) |
| `install`, `helper`, `reboot` | Reviewed native hgl-ai-install, hgl-ai-deploy-mac and hgl-ai-reboot-mac |

Use reviewed archives relative to each new home. Include only inputs,
no queues, prior installation state, operator keys or signing keys.
Extracted private directories need mode 0700, secrets 0600. Only the
respective unprivileged role extracts its archive. Stage paths refer to the
final homes `PARENT/build` and `PARENT/deploy`. Use the build stage described
below with disk scratch. The agent settings follow “The deploy agent of a
Mac”, with `UNITS=PARENT/units`. Use exactly builder and tester (both
services), deploy (no service), and bridge (service) only where requested.
The stage needs no archived manifest of these units, as deploy takes them
from the build records. A deploy-only stage has exactly
`deploy-agent.HOST` and no seat or AI programs.

The profile is TOML. Supply all fields locally.

| Field | Value |
|---|---|
| `parent` | New direct child of /Library containing v3 |
| `build_uid`, `deploy_uid` | Distinct free IDs in 450–499. Both stage users start with an underscore and contain v3 |
| `bridge` | false for a worker-only host |
| `headroom_gib`, `v2_gib`, `v3_jobs` | As in the share check above |
| `v2_label` | Existing builder label without the standby suffix |
| `[retire]` | Required only without a bridge. Supply the hub label `lane`, login `user`, numeric `uid` and reviewed `plist_sha256` of the single enabled v2 builder |
| `v2_config` | Only with a positive v2 share on a seat host. Absolute path to the active builder's private config |
| `min_free_kib`, `min_files`, `min_processes` | Positive floors for space including rollback, open files and processes. No global changes |
| `exit_seconds` | Positive launchd allowance at least as long as the longest job |
| `verify_seconds` | Optional positive wait for worker startup and v2 recovery. Defaults to 60. Both require three stable PID observations |
| `[release]` | Each agent unit by name with its staged COMMIT.BUILD |
| `[sha256]` | Lowercase hex for install, helper, reboot, "build.tar" and "deploy.tar" |

Worker-only hosts require `bridge=false` and `v2_gib=0`. For example,
on a daytime worker set `headroom_gib=80`, `v3_jobs=8` and both workers'
`settings.resources` to
`concurrency=1`, `step_pool_gib=24` and `step_jobs=4`, with no named
overrides. Set `step_max_parallel=1` on the builder only. Adjust places,
pools, jobs and headroom to the approved shares. The dry plan prints the
configured figures. Startup defaults can be overridden by recipes and live
rules. No bridge, AI login or seat credentials belong here.

State `includes=["hgl-ai#3193"]` in the tester service's program when
verified. Bare builder, tester and forge commands on a seat take no
settings or includes. Generation checks stage inputs and pins both worker service
files. Replay compares both files under the stage locks before stopping
v2, even when interrupted before the stage marker was written.
Activation checks them again under the locks.

Review `/usr/bin/env -i /bin/sh ./mac.sh --dry-run` as an ordinary user.
It prints the plan without inspecting the target. For an inventory use
`mac-host.sh --check`. Before a switch get clearance, exclude the new
roles from placement and keep deploy orders off the host. Keep an
intermittent host out of landing traffic pending #6162–#6166.

For a worker-only host the hub operator identifies the local builder
`$lane` and every row whose `proxy` is that label in
`hgl-ai builder list --json`. Run `hgl-ai builder retire LABEL` for each,
then set `at=$(date -u +%Y%m%dT%H%M%SZ)`. Confirm accepted and queued work
has settled on every lane. From subsequent heartbeats prepare the private
report on the hub using the same shell.

```sh
umask 077
hgl-ai builder list --json > builders.jsonl &&
jq -se --arg lane "$lane" --arg at "$at" '
  map(select(.label == $lane or .proxy == $lane)) |
  if any(.label == $lane) then {retired_at:$at,builders:.} else error("missing local lane") end
' builders.jsonl > retired.json
```

Include only `retired.json` in the kit from this step. Root requires
each lane to be reachable, retired and idle with the local PID, updated
after retirement and less than 120 seconds ago. Refresh the report if stale.
The script stages both private homes with the reviewed installer under
their respective logins and checks the tools while v2 is still running.
Under both stage locks it rechecks the worker settings, job and retirement
report before disabling and unloading v2. If the report ages out, refresh
it and rerun. The plist and work stay in place. A seat host keeps v2 running.

For an authorized run use one noninteractive root invocation in a protected
root-owned 0700 kit directory. Use single-link root copies, 0700 for
`mac.sh` and `install`, 0600 for the rest. Verify the reviewed script
digest independently before execution. Run `/usr/bin/env -i /bin/sh ./mac.sh
--apply`. It performs the same preflight as the generated script's
`--check` before creating the parent.

On `STOPPED at`, preflight refusals leave the target alone. A failure
during provisioning, private stage, role checks or startup can leave
partial state. Correct the cause and repeat the identical kit. Do not
edit a journal. `DONE:` still needs hub health, live resources, SDK and
access checks before routing. After an external drain, undo locally as
root with `/usr/bin/env -i /bin/sh ./mac.sh --back`. This unloads the
initial jobs, removes the grant and boot files and restores the saved
v2 job. It retains accounts, work and journals. Verify the old builder
before the operator runs `hgl-ai builder resume LABEL` for each retired lane.
Routing stays with the operator. Once deploy has rolled, use its rollback
and handover procedures. The bootstrap refuses a changed slot or binary.

If a permanent kit error prevented staging, use the original kit's
`--back` first. Before unit creation only, run
`/usr/bin/env -i /bin/sh ./mac.sh --retire-plan` with that kit. It requires
the undo record, no grant or jobs and a restored v2 builder on a worker-only
host. It archives the prior homes and programs under a private root directory
and keeps the role identities. Generate the corrected kit for the same roles,
repeat the retirement checks and apply. A partial account can resume only
with the UUID recorded by root before creation.

## The build home of a Mac

The bootstrap ([`mac/`](mac/README.md)) makes two homes. `install` tells them
apart by their directories: `queue-builder` and `queue-tester` make a build
home, `logins`, `queue-bridge` and `queue-deploy` a seat home. A home with
directories of both is refused, and so is a host file of the other role.

| | Seat home | Build home |
| --- | --- | --- |
| Services | `bridge.<host>`, `deploy-agent.<host>`, optional `scheduler` | `builder.<host>`, `tester.<host>` |
| Others | roles, seat adaptors, commands | `cap`, `tree`, `checks`, `cli`, `install` |
| Refused | the services of builder, tester and forge, `[contracts]`, `[build_home]` | logins, `[landing]`, `[skills]`, `[manifests]`, `[limits]`, `[load]`, `[bridge.tuning]`, `tree.shared_places` |

Run `install stage` and `doctor` as the build user, with its `HOME`.

- **Not before #2680.** As long as the contracts give the builder and the tester
  one identity for the whole fleet, stage refuses both here. They run on Linux.
- Put `builder.<host>.cred` and `tester.<host>.cred` in `credentials/`, 0600.
  No step of a build or a test can read them, nor `services/`.
- Give both workers, their commands `cap`, `tree` and `checks`, `[tree]` and
  `[contracts]` in one table. The tester also states its `includes`.
- `[contracts]` has the absolute `path` of the contract tree of the workers'
  build, and as `sha256` the digest of its list of files:

  ```sh
  cd contracts && find . -type f | LC_ALL=C sort | xargs shasum -a 256 | shasum -a 256
  ```

  Stage copies it to `contracts/<sha256>`, which the workers' settings name. A
  newer build comes with its own tree and `replace = true`. The older tree
  stays, and may be removed once no file in `services/` names it.
- Stage makes the work roots `build` and `test`. It makes no other directory of
  the bootstrap and makes no request. A worker is not staged for the first time
  or replaced while its queue holds a request, since launchd would start it.
- While stage puts a service of either home in its place, its queue has mode 0500, and
  `launch-<job>` takes no request. Ask again after the stage. If the stage is cut off, the
  queue stays so until a stage is complete: repeat it. Doctor has a `<job> queue` row then,
  also after a first stage, and the bootstrap refuses that queue.
- The launchers take the Git directory from launchd's `PATH`. The toolchain
  (`toolchain/bin`) and `CARGO_HOME` (`cargo`) are always the home's own.
- If the tester's settings name `scratch` and a non-zero `scratch_memory_gib`,
  its launcher makes an APFS disk in memory of that size with mode 0700 before
  starting the tester when `scratch` is `/Volumes/<name>` and nothing is
  mounted there. Any other path when nothing is mounted there, or any failure,
  warns on stderr and starts the tester anyway.

**What the operator puts there** before the first gate, as the build user. Neither
the bootstrap nor stage does it, and what is missing ends each build as not run
(#4556):

| What | Where | Doctor's row |
| --- | --- | --- |
| The whole Rust distribution of the series in `rust-toolchain.toml`, with `cargo`, `rustc`, `cargo-clippy`, `clippy-driver`, `cargo-fmt` and `rustfmt` | `toolchain`. No rustup is there to raise it: after a change of the series put the new one in its place, then stage the builder with its fingerprint | `toolchain`: its version, and a failure if it is not of the series that this release of `install` was built with |
| `cc`, `git`, `jq`, `tar`, `bash`, `sqlite3`, `nats-server` | macOS and its command line tools have most of them. Put the others in `.local/bin`: the launchers do not look in `/usr/local/bin` or `/opt/homebrew/bin` | `build tools`: each that the launchers' `PATH` does not have. Those of Rust count in `toolchain/bin` alone |
| The login that reads the forge: `http.<url>.extraHeader` | A 0600 file that the global Git configuration includes (`include.path`). Not a credential helper, nor a key file in the home: the builder's Git cannot use them | `forge read`: a `git ls-remote` as the builder's Git asks, with a copy of the Git configuration and an empty home, without a prompt or a helper. So a login in `.netrc` does not count. It says `can read` or `cannot read`, and nothing of Git's answer |

`build tools` looks whether a program is there, not whether it works. Without the
command line tools macOS has a `cc` and a `git` that only ask for them: where the workers
would use one of these, it also asks `xcode-select -p`. Stage looks
for the same tools, warns and goes on. The table `[build_home]` of a stage has the
settings. It can be staged alone, acts from the next command, and keeps each key that
it does not name. A refused value leaves the last one in force, which doctor shows:

```toml
[build_home]
tools = ["cargo", "jq"]             # the whole list in place of the default, all of the above
repository = "demo"                 # asked of the forge. Default: the one install was built from
read_seconds = 30                   # the default limit of that question
```

Doctor also has a `<worker> service` row. `inactive` with a
warning is right after staging: the job is dormant and its queue is empty. Leave
it so until the operator's switch, after the proofs of #2677, #2678 and #2680. A
worker that runs also reports on its own settings. `state unsure: queue-<job> is refused`
comes with the check of the queue that failed, and does not name an entry that is in the way.
Where no service row checks that job (before the first stage, for an unstaged scheduler, or
once root has moved the service), that is a `<job> queue` row. Every other command still
refuses a build home with a refused worker queue, and a seat home whose `queue-bridge`
directory fails the directory check (missing, link, wrong kind, owner or mode; ordinary opens
do not inspect its entries). Its health on the hub is asked on the hub's host, where the
operator's key is.

Once root has moved a service to its own directory (`install mac-pairs`), its row, also of
the bridge and of deploy's agent in the seat home, says which slot launchd runs. Both at once
is right for a unit that hands over its work.

## One person's own Mac

`--single-user` runs the staged bridge, workers and optional fleet scheduler
in your own macOS login: no `sudo`, no other account (#5353). Use accounts of their own
on a shared or unattended Mac. A Mac that has those is refused here.

Everything is in `.hgl-v3-single-user` in your home, 0700, and that directory is the
`HOME` of every service and CLI. Of your own files only the definitions
`Library/LaunchAgents/org.hgl-ai.v3.single.<service>.plist` are written.

**The bridge and workers require a staged cap with the single-user rules (#5423)
before `apply` starts anything.** The scheduler runs no jobs.

All processes have your UID, so Seatbelt is the only boundary. `apply` therefore first asks
cap, in each profile that the services use, whether a run is kept from the service's key,
your home and `launchctl`.

Run these in Terminal at the Mac's own screen: `prepare` and `apply` refuse any other
session. No Mac has run this yet: its tests play launchd, the account records and cap.

| Command, each with `--single-user` | Does |
| --- | --- |
| `install prepare` | Makes the private directories. What is there stays |
| `install stage < FILE` | As step 3, for `bridge.<host>`, `builder.<host>`, `tester.<host>`, roles, seat adaptors and commands. Put `credentials/<role>.<host>.cred` there first, 0600. For `scheduler` see "One scheduler for the fleet". `[load]` and `[bridge.tuning]` are taken as there. The workers also need `toolchain`, `[tree]`, `[contracts]` and their tools, as in "The build home of a Mac". `[landing]`, `[manifests]`, the workers' forge login, shared places and every other service are refused |
| `install login ACCOUNT --runtime RUNTIME [--pasted] [--reauth]` | Signs an account in. A runtime whose CLI has no login directory of its own on macOS (Claude, AGY) is refused: it could replace your own sign-in |
| `install login ACCOUNT --remove` | Takes the registration away, see step 5. The CLI keeps its own sign-in |
| `install apply [--bridge-exit-seconds N]` | Writes and loads a LaunchAgent for each staged service, now and for each login. One that runs with the same definition is left alone, one that ended is started again, and one that was disabled is enabled. `N` is how long the bridge may end its running turns before launchd kills it: 86400, or what an earlier run set |
| `install stop [SERVICE...]` | Ends all or these, and removes their definitions. The stack stays. Do it before a stage that replaces a program, for all services before one that replaces `cap`, then `apply` |
| `doctor` | Also has rows for the directories, for each LaunchAgent and for each profile's confinement. After `prepare` alone it has the first two |

Put a vendor CLI in `.local/bin` or `.cargo/bin` of the stack: its sign-in, `doctor` and the
bridge's turns look there, and in `toolchain/bin`. The workers have `cargo/bin` in place of
`.cargo/bin`.

The services' output is in `logs/<service>.log` of the stack. Each start opens it anew and
runs nothing where it or its directory is a link or not private, where it has a second name,
or where the stack has lost its empty directory `single-user`, by which cap knows it.
A cut-off command is run again.

From v2 at `crates/install/src/client/single_user.rs`: the session check, `env -i`, the order
of `launchctl` calls, the ownership check of a definition and the refusal to start without
the Seatbelt rules. Left out: the copy of the fleet configuration, the GitHub token and the
vendor key files, which v3's stage and seat adaptors have their own ways for.

## The deploy agent of a Mac

The seat home takes the agent of its own host, never the service, a signer or another host's
key (#2777). Nothing here starts it.

1. On the hub's host name the Mac in `deploy_agents`, see "Host changes". Put its
   `deploy-agent.<host>.cred` in the seat home's `credentials/`, 0600, unchanged: stage
   refuses a key that was issued for another part of deploy.
2. Stage the services that deploy shall roll, each in its home: the bridge in the seat home,
   builder and tester in the build home. As the build login print what is staged there, into a
   file that the seat login can read. It holds no secret:

   ```sh
   DIR/units/install/bin/hgl-ai-install install mac-pairs --build > FILE
   ```

   Then as the seat login print the agent's table, and stage it. `DIR` is the unpacked release,
   `NAME` the repository whose landings deploy rolls, and `KEY` the public half of the key that
   signs deploy's orders. On the hub's host `install deploy-setup` prints that as `keys.install`:

   ```sh
   DIR/units/install/bin/hgl-ai-install install deploy-setup --repo NAME --key KEY --build FILE > deploy.toml
   DIR/units/install/bin/hgl-ai-install install stage < deploy.toml
   ```

   - It reads what is staged and needs nothing of root's: `UNITS` comes with step 5. It changes
     nothing, and makes no key.
   - `--build` adds a builder and a tester that the staged agent does not have yet. Those that it
     has stay without it. The first time, a table without `--build` has neither.
   - A comment names each service left out and what to do for it. Until root's step, stage that
     one and run both commands again. After it the units stay as they are, so go back first, see
     below.
   - An `agent.reboot` staged by hand becomes the helper of root's step, and a comment says so.
   - `--units roles,tree` names the commands of the seat home that deploy rolls too, see "A command
     of a Mac" below. Without it they stay as they are staged, and the first time there is none. A
     comment names the staged ones that are left out.
   - Later runs take the repository, the keys and the units from what is staged. They still need
     the release for its manifest: the installer's own, or `--root DIR`.
   - The seat home needs an earlier stage, which gives the host's label and the endpoint. Where
     this host has no bridge, stage a command there first, such as `cli`.

   The entry point is the bootstrap's, `bin/deploy` without arguments, and it runs
   `deploy agent`. Stage refuses the agent while `queue-deploy` holds a request, and the
   bridge while `queue-bridge` does, since launchd would start it. In the table's
   `[….settings.agent]` `lock` is under this home,
   `reboot` is `UNITS/deploy/hgl-ai-reboot`, and `units` has `deploy` and any of the units
   below, with `UNITS` the directory `units` beside the home. One agent rolls them all: the
   build home has none.

   | Unit | `helper` | `stage` | `binary` | `service` |
   | --- | --- | --- | --- | --- |
   | `bridge`, `builder`, `tester` | `UNITS/UNIT/hgl-ai-deploy` | `UNITS/UNIT/stage` | `UNITS/UNIT/bin/UNIT` | `true` |
   | a command, such as `roles` or `tree` | `UNITS/UNIT/hgl-ai-deploy` | `UNITS/UNIT/stage` | `UNITS/UNIT/bin/UNIT` | `false` |
   | `deploy` | `UNITS/deploy/hgl-ai-deploy` | `UNITS/deploy/stage` | `UNITS/deploy/bin/deploy` | `false` |

3. Print root's step as the seat login, with `install mac-pairs < PLAN`. It changes nothing and
   needs no right. For the builder and the tester PLAN ends with what `install mac-pairs --build`
   printed in step 2:

   ```toml
   git_dir = "/opt/git/bin"            # as in the bootstrap's profile
   deploy = "COMMIT.BUILD"             # the releases that are staged now
   bridge = "COMMIT.BUILD"             # these three as in the agent's units, else left out
   builder = "COMMIT.BUILD"
   tester = "COMMIT.BUILD"
   bridge_exit_seconds = 86400         # the default: how long the bridge may end its work
   builder_exit_seconds = 86400        # the same for the builder
   tester_exit_seconds = 86400         # and for the tester
   agent_exit_seconds = 300            # the default, for the agent
   manager_seconds = 540               # the default, for one step of a service's helper
   verify_seconds = 60                 # the default: how often root looks whether a job runs and is `ready to roll`

   [commands]                          # those of the agent's units, else left out
   roles = "COMMIT.BUILD"
   tree = "COMMIT.BUILD"

   [helper]                            # the reviewed hgl-ai-deploy-mac, readable to this login
   path = "/reviewed/hgl-ai-deploy-mac"
   sha256 = "..."

   [reboot]                            # the same for hgl-ai-reboot-mac
   path = "/reviewed/hgl-ai-reboot-mac"
   sha256 = "..."
   ```

4. Before that, each of the two logins and root can run `sh SCRIPT check`. It names every job
   that it sees and what only another login or root can read, and changes nothing. As root it
   refuses all that the real run refuses, but for a lock that is held.
5. **Once, by the operator:** review the script and run it as root, without arguments. It is
   the only protected step. It takes the staged programs and the two helpers by their SHA-256 and
   makes, with the texts that it shows, what units/deploy lists in "The helper of a Mac":
   a directory in `UNITS` for each unit, the sudo rules of the seat login's UID for exactly the
   helper's command lines (`hgl-v3-mac-units`), the pairs and the agent's guard. The build
   login gets no right. The pairs of builder and tester run as that login, with what their
   launchers set. A command gets its directory and the helper's words for it, and no pair. The
   tester's launcher also makes its disk in memory, and a pair has no
   launcher: until #6174 such a tester uses its own directory.

   For a planned restart (units/deploy, "The reboot helper of a Mac") it also puts
   `hgl-ai-reboot-mac` at `UNITS/deploy/hgl-ai-reboot`, root's and 0755, and adds one line to
   these rules, with `UID` the number of the seat login:

   ```
   #UID ALL=(root) NOPASSWD: NOSETENV: UNITS/deploy/hgl-ai-reboot reboot
   ```

The script ends the bootstrap's `org.hgl-ai.v3.deploy`. Then for one service after the other
it disables the bootstrap's job, empties its queue, asks it to stop, waits for its end however
long it works, and unloads it. Only then does it load `org.hgl-ai.v3.UNIT-a`, or starts
one that is there and idle, and sees that it keeps its process. The agent's
`org.hgl-ai.v3.deploy-agent` comes last. So no two of a unit run together, and each takes no new
work from its stop to the end of its last. Cut off, also by a
restart of the host, the Mac may be without a service or an agent until the script runs
again. It then goes on, and changes nothing that a roll has changed since. Before any job is
touched it refuses another program, login or setting than when it was printed, a file or
directory that is not root's alone, an earlier file of another content, a stage, roll or `abandon`
under way, a job of another definition under one of these names, and a service in the other slot,
which may still have work: run it again once that has ended. If the agent's settings were staged
again before the guard was there, print the script again.

Afterwards deploy alone replaces these programs, and stage refuses to. The agent's settings may
change by a stage with `replace = true`, but not its `lock`, which units it has or their places. For
another service or command go back first, and then print the script for all of them. The bootstrap's `verify`
no longer fits these jobs.

**A command of a Mac** (#7292) is one of those in "A unit without a service", in the seat home.
Nothing of it runs all the time, so root's step stops and starts nothing for it. The build login
keeps its own staged commands.

- After root's step run `install pair UNIT` as the seat login, once for each. Its files that held
  the program become launchers of `UNITS/UNIT/bin/UNIT`, and from then on each call has what deploy
  rolled last. Until then the login starts the staged program. Doctor warns of that, and a stage may
  still replace it.
- It makes the checks that are described there, of the health and of the staged cap. For cap it
  asks the profile `seat` alone.
- Before you name a command in `--units`, stage a cap from a release with #7986: from then on cap
  uses `cap.unit_places` on macOS too. With an older copy `install pair UNIT` says that the staged
  cap does not let a confined turn or step start the program, and changes nothing: the login goes
  on with its staged program, while deploy rolls the one in the place. Stage a newer cap with
  `replace = true` and run `install pair UNIT` again.
- The agent has the unit from root's step on, so the place can already have a newer program. Then
  the command names its release, and `--release` with that one accepts it. It never changes the
  program in the place.
- `install pair UNIT --back` gives the login the program that the place has now. The agent keeps
  the unit.
- Both hold the program in the place to their end, so deploy cannot install another one meanwhile.
  It cancels a roll that it begins just then. Both refuse while deploy installs, and where it took
  the version back meanwhile, also during their last write. Run them again then. `--back` leaves the
  launchers in that case. So does the other way, and they start what deploy put there.

**The way back** is `sh SCRIPT back`, as root, and again if it was cut off. It ends the agent, takes
the sudo rules away, and for each service unloads the pair, waits for the end of its work, and
starts the bootstrap's job. That runs the program that is staged, which is the one from before
the first roll. `UNITS` stays as `UNITS.back-N`, and a stage replaces programs again. No stage
runs meanwhile.

- Take the script that was run, or one printed from the same PLAN. It refuses before any change if
  `UNITS` has a unit that it does not name, or the rules, the guard or a definition are of
  another plan.
- It refuses while a file of the seat login starts a command from its place, as the place goes. Run
  `install pair UNIT --back` first.
- It refuses, as `check` and the run do, if a pair or its definition for a restart is there
  while the unit's directory in `UNITS` is not. Put that back first.
- It refuses while a roll or an `abandon` is under way. If one began as the agent ended, the agent
  runs again to end it.
- If launchd refuses a request, it stops there with `UNITS` in place. Run it again.

The agent's report on the hub outlives this, and the agent halts at a roll from any other release
than its report has. So the script lets a unit in again only as the release that it had last, which
the newest `UNITS.back-N` says, and with the program that is there: stage that one, print the script
for it, and let deploy roll on from there.

To add the pinned formatter to a seat set up with this procedure, unpack the
distribution into `toolchain/` as the seat login. If the services are paired,
drain them and use the original script's `back` before changing definitions.
Empty `queue-bridge` in the seat home. Stop the bootstrap bridge and verify
that `launchctl print system/org.hgl-ai.v3.bridge` says `not running`. Use the
updated installer to restage the bridge and roles launchers with the releases
last recorded by deploy. Print and check a new `install mac-pairs` script,
then apply it as root to install the updated launchd definitions.

A later stage may name another `reboot`, but sudo then refuses it and a planned restart fails.
The proof of an automatic roll is #2636. The script has
run on no Mac yet: its test plays launchd, sudo and root.

From v2 at `75a88c90`:

| v2 | Here |
| --- | --- |
| `Registry::issue`, `write_cred`, `remove`, `revoke` (`crates/install/src/users/registry.rs`) | The order: the key's file before the hub's, a retry keeps it, and it goes after the refusal. No registry file: the hub's configuration and the key's first line are the record. |
| `finish_revocations` (`server.rs`) | `revoking-<host>` and its end in `src/plan.rs` |
| `registry_issue_rotate_remove` (`users.rs`) | Issue, retry and removal in `src/tests/reload.rs`. Rotation is omitted: remove, then name it again. |
| `write_plist_function` (`client/macos.rs`), `pair_config` (`client/macos-install.sh`) | The definitions and the unit directories, in `src/mac_pairs.rs` and `src/mac-pairs.sh` |
| `macos-test.sh` | Its order of old and new jobs, retry and refusals, as fixtures in `src/mac_pairs.rs`. Its cases of v2's own services are omitted. |

## First start beside v2

v3's hub is a second server: its own login, ports, store, keys, unit names
and commands. v2 stays as it is, and answers with v3 stopped. Work over SSH
as the service login, with `XDG_RUNTIME_DIR=/run/user/UID` for `systemctl
--user`. The bus needs no root step. The protected steps are the landing
settings (step 7) and a further user (step 6).

For each component, one at a time:

1. Run `doctor`. It works from `apply` on, before anything is staged. On the
   hub host it has a `<component> service` row for each application. A
   component that is not staged must be stopped. The row fails if the unit
   file is masked, linked or enabled for this run of the host only.
2. Check the conditions below. Stage the program from its reviewed build. The
   first stage writes the settings that the later ones extend.
3. Run `doctor` again. No row may fail that did not before. The component's
   row now has its start command,
   `systemctl --user enable --now hgl-v3-<component>.service`. Start it.
4. Run `doctor` once more. The service row says `running` and the health rows
   are ok.

`install start [--wait DUR] NAMES...` starts staged services on the hub's host in
order and waits for each one's health report before moving to the next. Without
`--wait DUR` (or a leading positional `WAIT` duration, kept for existing scripts),
it uses the host's live `start_health_seconds` when set, then the staged
`[limits] start_health_seconds` or the 90 s default. Any non-`ok` check other
than a failed `release list` check — including a `"starting: ..."` warning such as
the builder's `"starting: reads the working copies"` — is reported as not ready yet
and treated as alive so `install start` continues with subsequent services.

Doctor sends no health ask to a service that is stopped or failed, or whose state
is unknown or changed during the check, for the ask would wait in `REQ`. All but
the first fail. It asks a bridge on another host if the hub shows that it waits
for requests. If not, it warns and does not ask: check the service there. Only
doctor on the hub's host can ask, since the operator's key is there alone.

| Component | Before its first start on a live hub | `includes` |
| --- | --- | --- |
| tester | #3193 has landed and the build holds it. To start one earlier, ask the architect first. | `hgl-ai#3193` |
| lander | #3299 has landed and the build holds it: it saves when `EVT` was made in `doc.lander.evidence`, and compares it at each start and before each judgement (#2410 comment 122886, item 1). | `hgl-ai#2410/evt-made` |
| builder, tester, deploy | The contract tree of the build is in `.local/share/hgl-v3/contracts`, directories 0700 and files 0600. | |
| coordinator | The first rules are set, see "First rules". Until then its `pool` row fails. | |
| forge | The forge answers at `api_base`. | |
| notifier | The rules' `urgent` has every row that the owner wants, see "The owner's notices". | |
| watcher | The rules have a schedule named `watch`, and the scheduler runs, see "Words to a seat, and what is stuck". | |
| owner | The rules name the seats, see "Words to a seat, and what is stuck". | |
| console | It has a login of its own and a command of its own, see "The owner's page". | |
| release | The same, see "The release". Stage takes its command alone, without the service, and deploy does not roll it. | |

The installer cannot see what a build holds. Check it in a clone, with
`git merge-base --is-ancestor <landing commit of the change> <commit of the
build>`, then state it in the program's table. Without it `stage` refuses.

```toml
[program.tester]
includes = ["hgl-ai#3193"]
```

The first stage of a tester or lander with its statement also needs the hub
running, and is refused if the hub holds state of one: it was never admitted
here. Ask the architect. Doctor fails `<component> first start` for the same
reason. This includes a program that an earlier installer staged without a
statement. If the hub holds no state of it and its build has the change, stage
the same table again with `includes`. A staged program is not replaced by
another build.

`lander first start` gives the time at which `EVT` loses place 1, by the
stream's own age limit. Start the lander before it. Once place 1 is gone and no
lander has read it, nothing may land: ask the architect, and set no place by
hand. A lander that ran before and is stopped has a `lander restart` row
instead: only it can say whether its saved evidence is complete. In both cases
`lander evidence` must be ok before the next landing, with no place missing.

**The operator's commands.** Stage writes `.local/share/hgl-v3/operator.toml`,
which holds paths to keys on the same hub. `[hub]` uses `operator.cred`.
For an offline tick, `[scheduler.hub]` also names `scheduler.cred`.
Once deploy is staged, `[deploy]` has its `repo`, `host`, `hub`, `manifests` and `taken`,
with `operator.cred`. A stage of deploy with other settings changes it too. A host staged
before that gets it with its next stage.
As the service login:

```sh
v3=$HOME/.local/share/hgl-v3
HGL_AI_HOST_FILE=$v3/operator.toml $v3/bin/hgl-ai rules set KEY JSON --reason TEXT
```

It serves `rules`, `hold`, `status`, `usage`, `build`, `test` and, once they are staged,
`deploy` (`deploy status`, `deploy override`, `deploy recover`), `thread` of the owner unit, `watcher` and `release` (see "The release"). The lander's
commands need its own program with the same file:
`.local/bin/v3/units/lander/bin/hgl-ai-lander pending` or `override`.

**The first task.** The adaptor opens pull requests only in a repository with a
`[[forge.ready]]` row (units/forge). Give one row for each repository at the
first stage, in the forge's settings:

```toml
[[program.forge.settings.ready]]
repo = "demo"
writer_id = 7                       # the number of the adaptor's forge user
[[program.forge.settings.ready.scope]]
label = "unit:{unit}"               # an issue with this label
paths = ["units/{unit}/"]           # may change these paths
```

A task needs no edit and no restart: its worker and branch come from its Ready.
For another scope, stage the forge again with `replace = true`. It may run
meanwhile, and reads the rows again at each Ready. A new repository also joins
`repositories`, which needs a restart. If `install landing` makes the adaptor's
user, its number is known only then: correct `writer_id` the same way before the
first task, and in the file of `install landing` too. Until then a Ready is
refused, and the health check `ready` says why.

**The owner's notices.** The notifier (units/notifier) sends what the rules'
`urgent` names: a `p1` question, an escalation, a roll-back, a landing that a
person must look at. One runs in the fleet, on the hub's host. Its settings name
at least one channel, tried in their order:

```toml
[program.notifier.settings]
issue_url = "https://forge.example/owner/{repo}/issues/{n}" # the link of a notice
[[program.notifier.settings.notify]]
kind = "slack"                      # or ntfy or email, as units/notifier has them
webhook_file = "/path/to/slack.url" # 0600, the service login's own
```

Put the secret in its file first. Stage and doctor neither read nor print it.
Without one the notifier runs, and its health rows `settings`, `channels` and
`delivery` say what is missing. It reads its settings again for each notice, so a
channel changed by a stage with `replace = true` needs no restart.

A hub from before #3782 keeps its rules, which send no escalation. `set` replaces
the whole list, so give every row. First compare `rules show`: a row of your own
there has to be in the list too.

```sh
HGL_AI_HOST_FILE=$v3/operator.toml $v3/bin/hgl-ai rules set urgent '[
  {"event": "evt.roles.question", "when": {"priority": ["p1"]}},
  {"event": "evt.watcher.stall", "when": {"kind": ["disk"], "level": ["critical"]}},
  {"event": "evt.watcher.stall", "when": {"kind": ["ready_stalled"], "on": ["landing"]}},
  {"event": "evt.coordinator.decision", "when": {"action": ["escalate"], "state": ["applied"]}},
  {"event": "evt.deploy.rolled_back"},
  {"event": "evt.receiver.report"}
]' --reason 'escalations, roll-backs and receiver reports reach the owner (#3782)'
```

**Words to a seat, and what is stuck.** The owner unit (units/owner) brings the operator's
`thread start --seat SEAT` to a seat and keeps the threads. The watcher (units/watcher)
reports what is stuck, which the notifier sends as `urgent` says. One of each runs in the
fleet, on the hub's host. Both are optional, and neither needs root. Without the watcher
nothing is reported, and without the owner unit `thread` has no answer.

On a hub that runs they join by "A change of a running hub": `prepare`, `apply`, `verify`,
then stage and `install start watcher owner`. The watcher has no settings. Those of the owner
unit can be left out:

```toml
[program.owner.settings]
forge_url = "https://forge.example/owner"      # for the links to issues
console_url = "https://hub.example:HTTPS"      # for the links to threads
```

- The watcher looks at each tick of a schedule named `watch`, and by itself only for a
  stopped scheduler. Set `schedules.watch` before its start.
- Here the key of the owner unit is in the hub's login, as the operator's is: a program there
  could send what it may, such as `req.rules.set` (units/owner, "The limit").
- Both keys can read every event, note and document, as each service's can (#2479, hgl-ai#2426).
- To be without them, stop and disable both services, and leave their keys, files and settings.
  Downgrades are unsupported. Deleting files in `credentials/` does not revoke the keys on
  the hub.

First check: `watcher check`, which writes nothing, and `thread list`.

**The owner's page.** The console (units/console) shows the tasks, the health and the
accounts. One runs in the fleet, on the hub's host, **under a login of its own**: every
agent runs under the hub's login or a further user's, and one there could read the cookie
key or add a passkey, so the sign-in would prove nothing (#3931). `install console FILE`,
run as root, puts it there:

```toml
account = "hgl-v3"                  # the v3 service login
login = "hgl-v3-console"            # the default: the console's, made before by root
agents = ["v2-user"]                # further logins here with agents; default none
health_wait = "60s"                 # the default
step_wait = "10m"                   # the default, for each step
restart_wait = "10s"                # the default, before a failed console starts again
reload_seconds = 30                 # the default, for the hub to read its file again
reload_check_ms = 100               # the default, between two questions whether it has

[program]                           # the reviewed build
path = "/reviewed/hgl-ai-console"
sha256 = "..."
manifest = "/reviewed/console/unit.toml"

[settings]                          # [console], as units/console has it
port = PORT                         # below 1024 and free
url = "https://hub.example:HTTPS"   # the proxy's name for it
issue_url = "https://forge.example/owner/{repo}/issues/{n}"
pr_url = "https://forge.example/owner/{repo}/pulls/{n}"
[settings.sign_in]                  # with a user; `hub` and `dir` are the command's to set
users = [{ email = "owner@example.com", handle = "Owner" }]
```

Before the first run, as root. `$dir` is the login's home, such as `hgl-v3-console` in
`/var/lib`, and only root may write its parents. The two lines with `sign-in` keep v2's
passkeys:

```sh
useradd --system --user-group --no-create-home --home-dir "$dir" \
  --shell /usr/sbin/nologin hgl-v3-console
own="-o hgl-v3-console -g hgl-v3-console"
install -d -m 0700 $own "$dir" "$dir/sign-in"
install -m 0600 $own "$v2_data/console/passkeys.json" "$dir/sign-in/"
tailscale serve --bg --https=HTTPS PORT
hgl-ai-install install console FILE
```

FILE is a plain file of root's, no link, that no other user can change.

The proxy goes first: the command stops an earlier console of the hub's login for good, and
its port, which any program can then take, must no longer be served. Two conditions of the
proxy are yours to check before the command, which cannot see them (#4030):

- **The console's HTTPS port serves the console alone**, at `/` and with no second path:
  `tailscale serve status`. Paths of one port share what the page keeps in the browser. So
  never put the console on v2's port while another path, such as `/forge`, is on it.
- **No login with agents may change the proxy**, or it could point this port elsewhere:
  `tailscale debug prefs | grep OperatorUser`. No line, or an empty name, is right: then root
  alone may. Else take it away with `tailscale set --operator=`. A sudo rule for `tailscale`
  is among the commands as root that the command prints.

- **It checks first.** The login has no further group, no login shell and no usable password,
  as the `useradd` above makes it, and its home is its own, with mode 0700. sudo lets none
  of the logins with agents run commands as it: the hub's, those in `agents`, and each user
  as whom one of these may run any. The command reads their lists of rules. It refuses a rule
  for all users, one whose users it cannot tell, such as an alias or a group, defaults with
  `runas_default`, and an answer of sudo that is not clear. It says so if there is no sudo. It
  prints each command that one of them may run as root: judge
  those yourself. A refusal has changed nothing.
- **The key** is made by the console's login and never leaves it. Root keeps the public half
  in `/etc/hgl-v3/console-key.toml`, with the hub's login and its home. The installer takes
  the console's key from there alone, so no file of the hub's login says whose it is, and
  only for that home: another v3 home of this host keeps its own console. The host has one
  `hgl-v3-console.service`, so the command refuses to take it over for another hub. The hub's
  login gives up its earlier key. The hub takes the change by a reload, so no v3 service stops.
- **Its login is set apart first**, in `/etc/hgl-v3/console-login`, before the handover. From
  then on no agent signs in under it, also while a run was cut off before the service. To give
  up on that login run the command with another one. Without another one, first stop the service
  with `systemctl disable --now hgl-v3-console`: while it runs, no agent may have its login. Then
  remove the file, and `/etc/systemd/system/hgl-v3-console.service` where its `User=` names the
  login: a stopped service still sets its login apart.
- **To move it to another hub:** `systemctl disable --now hgl-v3-console`, remove the key's
  file, and run the command for the other hub. The next `install apply` of the hub that it leaves gives
  the console a new key in that hub's login, by a reload. That key asks nothing, as at the
  first start, and the earlier one ends. Do not remove the file for less: a console that still
  runs loses its hub with that apply, until `install console FILE` runs again.
- **The console's own key** can send the requests named for it in the contracts (#3931).
  The command puts a key under the console's own login only with a user in `sign_in`.
  A console key held by the hub's login has no request permissions.
- **The port is below 1024**, so no agent can take this one and stand in for the page while
  the console is stopped. That is all it holds. The session's cookie also goes to every other
  HTTPS port of the same name, and an agent behind one of those gets it. The cookie alone is
  worth nothing (#4030).
- **On v2's host name the browser sends v2's session cookie to the console.** So the proxy
  never gives that name to a console under the hub's login, where agents run. The console
  takes other services' cookies off each request before it reads one.
- **One service for each login:** the command refuses the login or the home of the release, and
  `install release` those of the console, before any change (#4646). Each would write its own
  `host.toml` over the other's.
- **The service** is the host's own, `hgl-v3-console.service`: `systemctl status`, and its
  log with `journalctl -u`. Doctor has the rows `console service` and `console login`. The
  second fails if the hub's login can open the console's files.
- **Again** for a new program or other settings, with the whole file. It restarts the
  console, and nobody has to sign in again. After a failure run it again too.
- For GitHub, Apple or Google, put the secret in the login's home, 0600 and its own, before
  the run that names it. A file elsewhere, a link or one that others may read is refused. Enter `<url>/auth/<provider>/callback` at the provider.
- `install login` and `install root` refuse the login of the console, and of the release, for
  an agent. `install start console` refuses too: it would start the old service of the hub's
  login.

**Whoever the network lets reach the page reads it, without a sign-in.** Never give it to
`tailscale funnel`. `install stage` still takes the console, under the hub's login and
without `sign_in`, for a page that is only read.

**The release.** The unit release publishes to GitHub (design on #4341, section 4). What it
publishes with is in **a login of its own**, as for the console, and no login with agents may
run anything as it. `install release FILE`, run as root on the hub's host, puts it there:

```toml
account = "hgl-v3"                  # the v3 service login
login = "hgl-v3-release"            # the default: the unit's, made before by root
agents = ["v2-user"]                # further logins here with agents; default none
health_wait = "60s"                 # these five have the defaults of `install console`
step_wait = "10m"
restart_wait = "10s"
reload_seconds = 30
reload_check_ms = 100

[program]                           # the reviewed build
path = "/reviewed/hgl-ai-release"
sha256 = "..."
manifest = "/reviewed/release/unit.toml"

[list]                              # the reviewed release list
path = "/reviewed/release/release.toml"
sha256 = "..."

[github]
app_id = 123456                     # of the release App
key_file = "github-app.pem"         # the default, in the home of the unit's login

[forge]
api_base = "https://forge.example/api/v1"
owner = "OWNER"                     # the owner's user, whose repositories the list names
user = "v3-release"                 # the default
main = "main"                       # the default
token_file = "forge.token"          # the default, there too; this command makes it
service = "forgejo.service"         # the default
# database: only where the forge's settings do not say it

[limits]                            # as for `install landing`, with the same defaults
[settings]                          # further ones of the unit; default none
```

The owner's steps before the first run, as root. `$dir` is the login's home, such as
`hgl-v3-release` in `/var/lib`, and only root may write its parents:

```sh
useradd --system --user-group --no-create-home --home-dir "$dir" \
  --shell /usr/sbin/nologin hgl-v3-release
own="-o hgl-v3-release -g hgl-v3-release"
install -d -m 0700 $own "$dir"
install -m 0600 $own APP_KEY.pem "$dir/github-app.pem"
hgl-ai-install install release FILE
```

On GitHub the App needs contents, workflows, pull requests, actions and issues (write) and
checks (read), on the listed repositories and the tap, and a place in the bypass list of each
`main` rule. **The command does not ask GitHub, so it checks none of this**, and not that the
key is this App's: the unit's own proof is #4349.

- **It checks first**, as `install console` does: the login, its home, sudo, the App's key (a
  0600 file of the login's own in PEM form; no message shows what it holds) and the hub. Then
  it makes a temporary administrator on the forge, as `install landing` does, and checks there.
  A refusal has changed nothing, and the last line says that the administrator is gone.
- **Program and list must come from the same commit.** The unit has the list built in, and
  nothing compares the two yet (#4438): with another file the rights on the forge would not be
  those that the unit works by.
- **The rights come from the release list.** Each `[[release]]` repository: the user may write,
  and its release tags are protected. Each `[[sync]]` row with `from = "github"`, the tap: it
  may push `main`. Each other `[[sync]]` row: it may read. A repository that left the list is
  only read after the next run.
- **Release tags:** on the forge only `user` and `owner` may make, move or delete a tag that
  begins with a digit, with `v` and a digit, or with the list's own prefix and a digit. The
  forge takes a tag if **one** matching rule allows it. So the command refuses another tag rule
  that names someone else, unless its pattern begins with a letter that no release tag has, and
  a second rule with the pattern of its own. A
  tag that v2 or a person pushes there must come from `owner` from then on.
- **A forge user of its own.** Each user that `install release` and `install landing` make has
  its role in its email address, `NAME@ROLE.v3.invalid`. Both refuse a user of another role
  before any change, since who has its token would get the new rights (#4646). A user of an
  earlier version has `NAME@v3.invalid`. `install release` refuses that: name another user, or,
  if it is the release's alone, set the address to `NAME@release.v3.invalid` on the forge.
  `install landing` takes it, unless a tag protection names it or the forge does not show the
  tag protections of each repository that it sees.
- **No other `main`:** the `main` of every repository where the user may write must be protected
  with a push and a merge whitelist, and only the tap's names it. After the right to write the
  command asks the forge, as this user, whether it could move `main`. If so it takes the right
  away and stops.
- **The keys.** The hub's key is made in the unit's login. The hub knows no release until root
  keeps the public half, in `/etc/hgl-v3/release-key.toml`, and takes it by a reload. The
  forge's token goes there through a pipe. One that lacks a right is made anew: remove the
  earlier one on the forge.
- **What the unit reads:** `[release]` in `host.toml` of its login, named by
  `HGL_AI_HOST_FILE`: `hub` (`url`, `credential`), `list` (the installed copy of the reviewed
  list), `github` (`app_id`, `key_file`), `forge` (`api_base`, `owner`, `user`, `main`,
  `token_file`), and the owner's `settings` beside them.
- **The service** is the host's own, `hgl-v3-release.service`. The program must serve: the
  command ends once it reports its health, and with an error if its check `list` fails: the
  service could not verify that the installed list, which the rights on the forge came from, is
  the one it has built in. The error says why. It only prints other failed checks. Doctor has
  the rows `release service` and `release login`.
- **Again** for a new program, list or setting, with the whole file, and after a failure. A new
  version of the unit is always this step of the owner's: a roll by deploy could reach the key.
- **The operator's command** `hgl-ai release` is the step after, each time: `install stage` as
  the v3 service login, with the same reviewed program.

  ```toml
  [program.release]
  path = "/reviewed/hgl-ai-release"
  sha256 = "..."
  manifest = "/reviewed/release/unit.toml"
  replace = true                    # for a newer program; no service has to stop
  ```

  It puts the command alone into that login: no service, no launcher, no settings (`settings`
  is refused) and no key of the unit. The command asks the hub with the operator's key, by
  `operator.toml`, see "The operator's commands". The stage also works before the first
  `install release FILE`. No other home takes it. Doctor's row `release command` warns if the
  service starts another build, and names this stage. The older command still reads meanwhile.
  In a home whose hub has no release it compares nothing.
- **To take it away:**
  1. As root: `systemctl disable --now hgl-v3-release`. Delete the user `v3-release` on the
     forge, and the App's key on GitHub. The tag rules may stay.
  2. As root, remove `/etc/hgl-v3/release-key.toml`. While it is there, doctor has a failed row
     `release service` and the hub keeps the key. Only where an agent is to have the login
     later, remove `/etc/hgl-v3/release-login` and
     `/etc/systemd/system/hgl-v3-release.service` too: each sets the login apart.
  3. Stop and disable the v3 services, since a key goes. Then apply the hub's own profile
     again (`install profile`, `install apply`), which restarts the hub, and start them.
  4. Remove the unit's login with its home, or `release.cred`, `forge.token` and the App's key
     in it. A `forge.token` without its user on the forge stops the next `install release`.

`sh real.sh` starts the real programs of this checkout from a stage on a hub of
their own, with the row above, doctor, the operator's commands, a first review by
the rules below and its clean receipt up to the lander's ask. It joins units, so no
suite runs it. Run it before a first start from a new release set.

## First rules

The rules take an account only once the bridge has reported its login as
signed in. So start rules, state, usage and the bridge, sign the logins in
(step 5), and set the rules before the coordinator starts.

The first landing uses Claude alone: the implementor on one login, the reviewer
on another. Host, user, names, models and figures here are examples:

```json
{
  "models": {
    "model-a": { "family": "claude" },
    "model-b": { "family": "claude" }
  },
  "accounts": {
    "claude-a": { "host": "host-a", "user": "hgl-v3", "runtime": "claude", "workers": 1 },
    "claude-b": { "host": "host-a", "user": "hgl-v3", "runtime": "claude", "workers": 1 }
  },
  "usage_dispatch": {
    "guards": {
      "claude-a": {
        "runtime": "claude",
        "profile": "claude-a",
        "model": "model-a",
        "account": "7a3c9e1b2d44",
        "max_age_s": 1800,
        "limits": [{ "scope": "all", "window": "week", "stop_at_pct": 90 }]
      },
      "claude-b": {
        "runtime": "claude",
        "profile": "claude-b",
        "model": "model-b",
        "account": "5e1f0c2a9b77",
        "max_age_s": 1800,
        "limits": [{ "scope": "all", "window": "week", "stop_at_pct": 90 }]
      }
    },
    "reservations": []
  },
  "review": {
    "rule": [
      {
        "id": "first-landing",
        "path": [
          {
            "id": "one",
            "stage": [
              {
                "id": "review",
                "reviewer": { "model": ["model-b"] },
                "proof": ["bridge"],
                "writer_family_counts": true,
                "seat_not_in": ["contributors"],
                "main": "any",
                "after_findings": true
              }
            ]
          }
        ]
      }
    ]
  },
  "mix": [
    { "role": "impl", "class": "standard", "models": [{ "model": "model-a", "accounts": ["claude-a"] }] },
    { "role": "review", "class": "standard", "models": [{ "model": "model-b", "accounts": ["claude-b"] }] }
  ],
  "tasks_in_hand": 1
}
```

**A reviewer of the writer's family counts only by `writer_family_counts`**
(#3470). It is a field of one review stage, and absent means no. Set it only
when the rules unit, the coordinator and the lander that all run are builds that
know it. An older rules unit refuses the field. An older coordinator or lander
cannot read the review rules that have it, and the coordinator's `pool` row stays
ok all the same. A coordinator that knows it has a `writer-family` row in doctor,
which says `on` and names the stage. That is its reading alone: the lander has no
such row and can still refuse the field. Check the lander's build apart.

Set the keys in the order of the file, since each is checked against those
before it:

```sh
file=first-rules.json
for key in $(jq -r 'keys_unsorted[]' $file); do
  HGL_AI_HOST_FILE=$v3/operator.toml $v3/bin/hgl-ai rules set "$key" \
    "$(jq -c --arg key "$key" '.[$key]' $file)" --reason 'first rules' || break
done
```

The mix needs a row for each class and role that the first task takes. The
first stage of every path of `review` asks for the role `review`, whatever its
`id`. Without that row the task stops at its Ready. A later stage asks for
`review-<id>`. Without that one the task stops only at that stage, after the
receipts before it, and the coordinator escalates that it has no route.

**Every login has a guard.** Only a guard names the vendor account behind a
login. Without one, a login that was signed in as another account is not
noticed.

- `profile` is the login's name. The guard's own key is free.
- `account` is the fingerprint that `hgl-ai usage show` has under ACCOUNT once
  the bridge has reported the login. Check first that it is the account you
  want: the guard fixes what is there.
- `limits` name only windows that `usage show` always lists for the login. One
  that is missing stops the login. Claude lists `5h` only while a session
  window runs, so name `week`. A full `5h` window stops the login anyway.
  If it lists a week of the model's own, such as `fable`, name that too: only the
  guard makes it count.
- A limit of scope `all` counts for every model of the login, whichever `model`
  its guard names. Where several guards limit the same `all` window, the lowest
  `stop_at_pct` holds. So without a task waiver one guard is enough to stop the
  whole account, also for a login that runs two models. A limit of a narrower
  scope counts for the guard's `model` alone.
- `max_age_s` is the guard's own limit on the age of the login's figures. The
  bridge's `usage_age_s` limits when they were collected as well. A model with
  guards of its own keeps to the lowest age of those. A model without one takes
  the lowest age of the login's guards that have a limit of scope `all`.
- Give a second model a guard of its own where it needs a narrower limit or
  another age. If one login has `all` `week` at 90 in the guard of `model-a` and
  at 80 in that of `model-b`, both models stop at 80 without a task waiver, and
  each keeps to the age of its own guard.
- A task waiver counts for the `model` of its guard alone. For that task the
  bridge sets aside the guard's stops and the `all` stops of other models'
  guards, but never a spent window. The other models still stop.
- After a change of account the login takes no turn until its guard has the new
  fingerprint. That counts from the bridge's next reading of the login. Until then
  it can still take one, so hold the login first.

### Later: Codex and AGY

Before its sign-in AGY needs its account selected, see step 5. Once their logins
are signed in, add them the same way, from a second file.
Its keys add to the maps and replace `review` and `mix`. From then on the
reviewer is of another family. Wait until no review and no Land ask is open
(`.local/bin/v3/units/lander/bin/hgl-ai-lander pending`). An open review moves to
a reviewer of the new rules.
A clean receipt whose Land ask is open does not count under them, and the change
is reviewed again:

```json
{
  "models.model-c": { "family": "gpt" },
  "models.model-d": { "family": "gemini" },
  "accounts.codex-a": { "host": "host-a", "user": "hgl-v3", "runtime": "codex", "workers": 1 },
  "accounts.agy-a": { "host": "host-a", "user": "hgl-v3", "runtime": "agy", "workers": 1 },
  "usage_dispatch.guards.codex-a": {
    "runtime": "codex",
    "profile": "codex-a",
    "model": "model-c",
    "account": "0a1b2c3d4e5f",
    "max_age_s": 1800,
    "limits": [
      { "scope": "all", "window": "5h", "stop_at_pct": 90 },
      { "scope": "all", "window": "week", "stop_at_pct": 90 }
    ]
  },
  "usage_dispatch.guards.agy-a": {
    "runtime": "agy",
    "profile": "agy-a",
    "model": "model-d",
    "account": "f5e4d3c2b1a0",
    "max_age_s": 1800,
    "limits": [
      { "scope": "gemini", "window": "5h", "stop_at_pct": 90 },
      { "scope": "gemini", "window": "week", "stop_at_pct": 90 }
    ]
  },
  "review": {
    "rule": [
      {
        "id": "other-family",
        "path": [
          {
            "id": "one",
            "stage": [
              {
                "id": "review",
                "proof": ["bridge"],
                "family_not_in": ["authors", "signers"],
                "seat_not_in": ["contributors"],
                "main": "any",
                "after_findings": true
              }
            ]
          }
        ]
      }
    ]
  },
  "mix": [
    {
      "role": "impl",
      "class": "standard",
      "models": [
        { "model": "model-c", "accounts": ["codex-a"] },
        { "model": "model-a", "accounts": ["claude-a"] }
      ]
    },
    {
      "role": "review",
      "class": "standard",
      "models": [
        { "model": "model-d", "accounts": ["agy-a"] },
        { "model": "model-b", "accounts": ["claude-b"] }
      ]
    }
  ]
}
```

AGY's scope is `gemini`, not `all`. An AGY login gets no worker without a
guard: only the guard says that the scope holds the model. The coordinator's
build needs #3466 for this. The first landing does not.

## Health

`doctor [--json]` reports local checks and aggregates health for staged
units. Run it on the hub for service health. Missing or malformed reports
fail. CLI and cap lack health reports. Doctor compares each CLI group and
owner with the pinned unit manifests and checks a capped command. It warns
on success and fails a broken command.
The worker checks run inside the cap step profiles, test direct
checks access for the builder and refuse readable service settings or
credentials. The bridge checks verify CLI discovery, skill access and
disposable files under the cap profiles. For a local Claude login with a
login directory, doctor creates a disposable binding and sibling under
`sessions`. It checks the selected credential grant and sibling isolation.
The separate bridge usage probe runs as the login user outside the turn
sandbox. It requires available buckets and observations no older than
`limits.usage_age_seconds`. Other confined login profiles and further-user bindings report
unsupported. The bridge owns admission for each real binding (#2684).

More rows name what would stop or harm a task later:

- `hub store`, on the hub's host: used and limit of the hub's file store, and the two
  `[limits]` figures in force (#3941). A full store refuses every write, so the services
  stop. It is read from the hub's monitor port, with no key and no request, and so shows
  on a full hub too. If the port does not answer, it warns. `doctor --json` has the same
  row for a program that watches the hub.
- `hub consumers`, on the hub's host: live `default_max_consumers` per stream from the
  hub's monitor port (`stream_consumers` of the hub's profile, #5403). Warns if unset in
  the hub's configuration, unlimited, out of sync with the running hub, or if the monitor
  port does not answer.
- `sweep`, on the hub's host: when deletion markers were last cleaned out of each bucket, see
  "Document maintenance".
- `test tools`, where the tester is staged. It reads each `tests.toml` on `main_branch` of
  the tree's shared clones, as last fetched, and names each `tool:` that a step for
  this host needs and the launchers' `PATH` does not have, with those steps. The
  launchers do not look in `/usr/local/bin`: if the tool is there, link it in
  `.local/bin` of the service login's home (#3648). Before the first clone it warns.
- `worker ...`, see "The workers' user".
- `main rule OWNER/NAME`, where the forge adaptor is staged, for each repository that
  it watches. It fails if `main` is not protected, or if the forge lets the adaptor's
  user merge there: the rule has no merge whitelist, or one that names that user
  (#3689). It asks with the adaptor's own token, which cannot read the rule itself.
  So where that user only reads, a missing whitelist does not show. If the forge does
  not answer, it warns.

## First landing

`install landing FILE`, run as root, is the owner's one step for v3's first
landing (#2426, #3266). It works on a hub that already runs. All checks come
first, and a refusal there has changed nothing.

The hub stops for a snapshot, so the v3 services must be stopped and disabled
before the first run, and before a run that changes the hub. It is one of the
checks, also for the console and the release under their own logins, which root stops. A snapshot is named for what the hub has then, `# now` of `install profile`.
A run that does not change the hub also takes the one of the hub's last start. The command starts those that its file names. Start the others again
yourself.

**First condition: v2's landings are stopped until the command has ended.** It
cannot see v2's landing lease. Before the restart, and before the services start,
it compares `main` of each repository that the adaptor watches with where it was
at the beginning. If one has moved it stops.

Then, in this order:

1. The landing rules and the receiver program, owned by root.
2. A snapshot of the hub and of the forge's database, checked against that hub's
   own record of buckets. Then the hub's upgrade, which gives `receiver` its key
   and empty bucket. Then a snapshot again. The hub stops for a moment for each.
3. If the forge sends no webhook to its own host: `loopback` joins
   `[webhook] ALLOWED_HOST_LIST` in its settings, beside what is there, after a
   copy to `/etc/hgl-v3/app.ini.before`. Then one restart, once the forge runs
   no push or merge, and no `forgejo serv` of the host's own sshd. The forge must
   answer, take a push, and still let everyone
   write who may push `main`. If not, the earlier settings come back.
4. On the forge: a user for the lander, one for the adaptor and one for the
   workers, what each may do in the named repositories, their tokens, the webhook
   and its secret. The workers' earlier token of v2's user goes, see "The workers' user".
5. The services are staged.
6. The receiver's key, settings and two Git hooks (#3248, #3255). Before that the
   receiver is asked, in a trial, about a push to a branch and one to `main` by
   each user who may push `main` today. If it would stop one, nothing changes.
   Only after the hooks may the v3 lander push `main`.
7. The services start, the lander first. Each must report its health.

It says what it made and where, never a secret. Run again, it makes only what is
missing. It replaces no other user, file or hook. It reads and writes no file of
v2, and asks nothing. Root itself writes steps 1 to 3. The rest runs as the v3
service user or as the forge's user, and secrets pass between them on pipes.

`install landing FILE --undo` first takes the lander's right to push `main`
away, then the hooks. Then it puts the copy of the forge's settings back, with one
restart, unless they have changed since: then they stay, and it says so. Without
`loopback` the forge sends v3's adaptor nothing any more, so stop
`hgl-v3-forge.service` then. Users, tokens, webhook and services stay. If the forge
does not answer, the hooks stay too. To take them off by hand, stop the v3
lander, remove `hooks/reference-transaction` in the repository's directory and
then `hooks/pre-receive.d/receiver`, and run `--undo` once the forge answers.

```toml
account = "v3"                      # the v3 service login
policy = "/etc/hgl-v3/landing.toml" # the default
health_wait = "60s"                 # the default, for each service and the forge
step_wait = "10m"                   # the default, for each step; one that starts services
                                    # has health_wait for each of them besides

[landing]                           # the reviewed landing rules
path = "/reviewed/landing.toml"
sha256 = "..."

[limits]                            # the defaults, shown at the start of each run
command_seconds = 60                # each command that has no wait of its own
call_seconds = 30                   # each call to the forge
retry_seconds = 1                   # between two looks at the forge
lock_seconds = 30                   # how long the snapshot waits for the forge's database
answer_mib = 4                      # the largest answer of the forge or its database

[snapshot]                          # made if missing, better on another disk
dir = "/var/backups/hgl-v3"         # the default
# accept = "<generation>"           # use an earlier after-snapshot on runs without a hub upgrade
#                                   # at least 12 hexadecimal digits

[forge]
adaptor = "v3-forge"                # the default: the adaptor's user
worker = "v3-worker"                # the default: the workers' user
worker_file = "~/example/worker.git" # its login for Git, by default beside token_file
worker_reads = ["owner/compiler"]   # what builds fetch besides, default none
feed_rows = 500                     # the default, see "Pushes that the adaptor cannot see"

[program.lander]                    # as for `install stage`
includes = ["hgl-ai#2410/evt-made"] # once verified, see "First start beside v2"
path = "/reviewed/hgl-ai-lander"
sha256 = "..."
manifest = "/reviewed/lander/unit.toml"
[program.lander.settings.forge]
url = "https://forge.example/{repo}.git"
credential = "~/example/lander.auth" # made here

[program.forge]                     # and [program.rules], ...
path = "/reviewed/hgl-ai-forge"
sha256 = "..."
manifest = "/reviewed/forge/unit.toml"
[program.forge.settings]
secret_file = "~/example/hook.secret" # made here
token_file = "~/example/forge.token"  # made here
# url, events, api_base, owner, repositories, ... as units/forge has them
[[program.forge.settings.ready]]     # one for each repository, see "The first task"

[receiver]
path = "/reviewed/hgl-ai-forge"
sha256 = "..."
lander = "v3-lander"                # the v3 lander's own user on the forge
repositories = ["owner/name"]       # where v3 lands: one first, more later
shared = []                         # those where v2 can land too, see "The shared landing window"
service = "forgejo.service"         # the default
# root, database and state come from the forge's settings unless given
[receiver.settings]                 # further [receiver] settings, such as waits
```

- **Administrator.** For users, protection and webhooks each run, also `--undo`,
  makes one administrator of its own on the forge, `hgl-v3-tmp-...`, with one token
  (`read:user,write:repository`). At the end, also after a failure or a signal, it
  deletes that user, and the token goes with it. Name and token are in a 0600 file,
  `.hgl-v3-admin-token` beside the forge's database, until then. A run that was
  killed leaves both to the next one, which deletes them first. The last line says
  that they are gone, or names what is left.
- **Rights.** All three users are restricted: they see only the repositories they are
  given. The lander's token and the workers' may only write repositories. The adaptor's may only
  read, unless `[[forge.ready]]` has rows. Then it may also write issues and
  repositories (`write:issue,write:repository`), since it sets the labels and opens
  the pull request, and its user may write in the repositories that the rows name.
  It is never one of those who may push `main` or merge into it. Forgejo lets everyone
  who may write merge, unless the rule of `main` has a merge whitelist. So the command
  refuses a rule without one, or one that names the adaptor's user (#3689) or the
  workers'. It also refuses a rule that names teams in either whitelist, since a user of
  v3 can be in one.
- **A stored token that lacks a right.** Each run asks the forge what the adaptor's
  token may do. If it lacks a scope, or the forge no longer knows it, the run stops
  the adaptor, makes a new token, replaces the file and starts the adaptor. The old
  token still works, and the run names the one to keep: remove the user's others on
  the forge. If the run ends before that start, its last line says that the adaptor
  may stay stopped until a run ends well. Each new token is named as it is made. One
  that reached no file is named again in the error, to be removed. A token that may do
  too much is not noticed, and the lander's is not asked about. For those remove the
  file and run the command again.
- **Pushes that the adaptor cannot see.** The adaptor proves the opening of a pull
  request from the branch's pushes and the opening itself in the repository's activity
  feed. Forgejo leaves out, without an error, the rows of an account that is `private` or
  hides its activity, and the Ready then stays pending (#3657). So each run compares the
  newest `feed_rows` rows of the feed, of every kind, as the administrator and as the
  adaptor's user see them, in each repository that a ready row names. It asks for the two
  settings of each account with missing rows, and of each that may write and has no row.
  Each that it finds, or cannot find out about, is named in a `WARNING` line, there and
  again at the end. The run goes on, since not every account pushes a task's branch. Set
  the account to `limited`: on Forgejo 15.0.12 a `PATCH` of
  the user to `public` answers 200 and changes nothing. Only the account itself can
  show its activity again. A pending Ready then goes on by itself.
- **As whom it asks.** For that comparison the administrator asks the forge as others
  (`Sudo`): as the adaptor's user, and for `GET /user/settings` as each account that it
  asks about, the owner's own included. It names them. It only reads as another user.
- **The webhook's secret.** Forgejo 15.0.12 answers 200 to a new secret for a webhook
  and keeps the old one. So a webhook with another secret than the adaptor's file gives
  way to a new one.
- **Approvals.** An approval by a user who may write counts, unless the rule of `main`
  names those who may approve. If one by the adaptor's or the workers' user would count, a
  `WARNING` line says so.
- **Needed first.** FILE is a plain file of root's, no link, that no other user can
  change. The v3 user can read each program, manifest and credential that it names, and
  root `landing.path`. `main` protected with named users who may push it and a merge
  whitelist, and any other credential that the settings name, such as the mirror's. What is missing is named.
- **v2.** The list of users who may push `main` gets one more name. v2's own checks
  of that list expect its lander alone and report the difference, and its
  `forge provision` takes the name away again. v2 needs a setting for it first.
- **Limits.** Forgejo on SQLite only. The lander is not started if the hub no longer
  holds its first event (14 days, #2426). The
  lander's build must save when `EVT` was made and compare it at each start and
  judgement (#2410, comment 122886, item 1). `includes` is the reviewer's
  statement of that: without it the command refuses before its first change, but
  it cannot see it in the build. `--undo` does not ask for it.

### The workers' user

The task branches are pushed by a forge user of the workers alone (#3560). Every Git
of the v3 user signs in as it: the workers', and the fetches of tree, builder and
tester.

- **It may** write in each repository of `receiver.repositories` and of a
  `[[forge.ready]]` row, and read those of `forge.worker_reads`. It never pushes
  `main` or merges into it: a rule of `main` that names it is refused.
- **`worker_reads`** names what a recipe fetches from the forge (`[[git]]`) and v3 does
  not serve. Without it those builds end as not run.
- **Its login** is in `worker_file`, which the v3 user's Git settings include. The
  command replaces an earlier login for the same forge there and no other file. It
  refuses if Git has a second login for the forge from elsewhere, for Git would send both.
- **Submodule URLs.** Landing writes redirects for the public URLs in
  `submodule-pins.gitmodules` beside the worker login, including when it keeps the token.
  On seat and build accounts, stage uses the forge clone template in `[tree]`
  and keeps redirects in `.config/hgl-v3/submodule-redirects.gitconfig` under the
  account home. The separate include survives rotation of the forge login. Install
  removes older exact rules for those pins from the account's Git configuration.
  Doctor names the host and any pin that Git does not resolve to the configured forge.
- **The token of the go-live**, `hgl-v3-worker-...` of v2's user, is removed on the
  forge, once the new login is in place and the forge has taken its token. The forge
  removes another user's token only for a password. So in a run that finds such a
  token, the file of the temporary administrator also holds its password until the
  tokens are gone. A run with `--undo` removes none.
  **This is for the whole forge:** every token of that name goes, whichever home uses it.
  Confirm first that no other home does. It would get 401.
- **Further tokens of its own.** The forge takes each until it is removed there. If it
  takes more than one, a `WARNING` line names them.
- **Another login for the forge** is looked for as an `extraHeader` in the Git files of the
  system and of the account alone. One in a repository's own settings, the environment,
  `.netrc` or a credential helper is not seen.
- **Restricted.** If somebody ends that for one of the three users, the command refuses.
  `--undo` still works.
- **A new repository** gets the right at the next run with it in the file. One that
  leaves the file keeps its right: doctor names it, take the user off there.
- **Doctor** has a `worker login` row, one `worker OWNER/NAME` row for each repository,
  and `worker elsewhere`, which fails for any other repository that the user sees.

### Other landing rules

`install landing FILE --policy`, run as root, replaces the landing rules in force
(#3260), and nothing else. It is the owner's step: the v3 user can pin only what
root has put there. In FILE, the file of the first landing, give `landing.path` and
`landing.sha256` of the new reviewed rules. Nothing else in it needs to change.

1. It checks the new rules against their contract, also that each tier path can match
   a file (`install landing FILE` does too). It checks the file in force against the
   pin, and that each staged reader (lander, coordinator, forge adaptor) names that
   path. Each must run and be enabled, or be stopped. A refusal has changed nothing.
2. It stops the readers. Then it replaces the file at `policy`, and then the pin.
3. It starts the readers that ran, the lander first and the forge adaptor last. Each
   has `health_wait` to report its health.

The coordinator reads the rules only at its start, and the forge adaptor reads
`followed` again at each use. So no reader runs while they change: each has the new
ones, or is stopped. The adaptor waits for the others, since what it writes on the
forge by a new line stays there. At its start it reads what is open on the forge,
as after any stop. The receiver reads the file at each push. It refuses a landing that
was judged by the rules before, and the lander judges it again. v2's landings need not
stop.

After a failure the old rules, their pin and the readers come back. If that
fails too, or the run was killed, `/etc/hgl-v3/policy-change` keeps the old rules and
the names of the readers: correct the cause and run the same command again. Until
then `install landing FILE` refuses. To go back later, give the earlier
reviewed file the same way.

## The shared landing window

`install window FILE [--to v2|v3|none [--reconciled COMMIT] [--despite REASON]]`, run as
root, is for a `main` that v2 and v3 share (#2674, #2413). One stack at a time may land there.
Without `--to` it only says who has the right to move `main`, who can use it now, and what is
not in order. It makes and deletes one temporary administrator on the forge, as `install
landing` does.

With `--to` it changes one thing: the protection of `main`. It stops and starts nothing, and
moves no mark. What an operator has to do first is a `DO:` line, and what it could not find
out a `NOT KNOWN:` line. Either one holds every write back.

**`--to v2` and `--to none` refuse as long as v3's lander states no result.** It has to state,
under its lease, that nothing is left to settle at the mark on the forge. No contract has that
yet (#5425), and the queue, the health check and `followed` do not show it: an override that is
under way has no ask. That v3's lander owes this is kept in the record, whoever is on the lists
of `main` later, and holds without a record too. `--to v3` works, also where both have the
right: v3's lander settles its own first.

**`--despite REASON`** is the operator's way past that, with `--to v2` or `--to none`. It goes on
only if v3's lander has stated nothing, and

- its queue is there and has no open ask,
- its health check `landing` names nothing of the repository, or it is stopped, in either slot
  and as a single service,
- the mark is there, and names the live receiver, and
- it is stopped, or `followed = true` is set for the repository.

It goes past nothing else, is for one change, and has to hold at each step up to its end: a run
that goes on needs it again, and so does another target. The record keeps who, when, why and
what the three showed, for the last 50 times. The run prints what is not proven: a push that is
still on its way finds no right on `main`, but a landing from just before can be stated late. So
v3 gets the window back only if the newest landing that its lander has stated is of the actual
`main`. Where v3 had the right in between, also for a moment, or its mark
has moved, v2's window needs a new word. Before a stopped lander starts again, set `followed`.

**No write is made unless both stacks are stopped for the repository.** First the right goes
from the stack that has it, then the other one gets it. So a run can end anywhere: at each
moment at most one can land, and mostly none.

| Stopped | Means |
| --- | --- |
| v2 | Each copy in `settings` has the repository on this forge, lists it, and has `lander_serves`, `train` and `coordinator_lands` off. Each of `runners` is down, or started after those files last changed, so it can go on for other repositories. Each of `stopped` is down and disabled, and what such a timer starts is over. Each of `scripts` is where it was, with no right to it (`chmod 0`), and no process names it or has it open. v2's own `doctor --landing-released` says that no lease is held and nothing is left to recover, on the hub that `hub` names. |
| v3 | `followed = true` for the repository in the landing rules that v3 has pinned, no open ask, and for `--to v2` and `--to none` the result of its lander, or `--despite` (above). |

1. Stop new asks for the stack that has the window, and let the open ones end or drop them.
2. Stop both for the repository, as in the table. In v2 it stays listed.
3. Run `install window FILE --to STACK`. It takes the right away. If the incoming stack is not
   known to have the actual `main`, it stops there.
4. Let that stack take `main` into its records, and refresh the checks that rest on an earlier
   one. Then run the command again with `--reconciled` and that commit. If `main` has moved
   since v3's last window, v3's lander has to have stated a landing with the actual `main` as
   well, and so it has where v2 had the right beside v3 or after `--despite`. It does so for
   each merge of a pull request while it follows. After a push without one v3 waits for the
   next merge.
5. Switch the stack on: v2 by its own checks, v3 by taking `followed` out with `--policy`. As
   long as it is off, each run checks it again.

- **`main` or the mark moved** while both were stopped, also during the last write: the run
  stops and names both commits. See whose push it was. The incoming stack then needs the new
  `main` too, as in step 4. A mark that is gone is never taken for one that has moved.
- **The receiver** has to guard the mark, whichever stack gets the window: the reviewed
  program, its settings with the lander's number, `main` and this hub, and both hooks as
  `install landing` wrote them, in the place where Git finds them by the settings of the
  forge's own Git home. A copy of the forge's own hook is tried on a hook that takes and one
  that refuses. The receiver's `state N` has to say that nothing is stalled. The forge's user
  looks, as its service sees the files. After `renew`, or with another repository
  in its place, v3's lander has to make a new mark before v2 can get the window. The receiver
  itself says what it is, by a question as the lander asks it (`receiver-question.v1`).
- **The rule.** It sends only who may push and who may merge. Every other field has to be right
  before, and the same afterwards. A name, team or deploy key that FILE does not know stops the
  run. A user of `keep` may be there. A write takes it off, since sending it again could undo
  that somebody just took it off. Who shall be there puts it back once the window is given.
- **The required statuses** are changed by a person on the forge, once neither stack has the
  right and before the window is given:
  those of the incoming stack in, those that only the other one writes out. A run names each.
  The forge takes only a whole list, so a write of it could lose one that was just added.
- **Other writers of the rule.** The forge takes no condition with a write. The lock of root's
  commands keeps `install landing` out, and v2's repair has to be stopped, with its schedule and
  its last run. Right before the write everything is read again, and a difference stops it.
- **A write without an answer** could still be applied later, also where the forge already shows
  it. The record has the administrator that sent it. The next run sees to it that the same
  forge has it no more, and from then on nothing of it is taken. So no further write is made
  until the forge's service has started after that: run the command again, restart the service
  when it says so, and run it once more.
- **What v3's lander has stated** is read from the hub's events, in a step of its own that
  ends at three quarters of `step_wait`. The record keeps how far it came. On a hub with many events the first time
  takes more runs, as each says. A stream that was made again is read from its beginning.
  Of a train only the last landing's statement counts, since each names the `main` after all.
- **A person** must not change the protection while this runs. The forge takes the two lists
  whole and with no condition, so who is added to them in the moment of a write is lost. Nobody
  gets a right back that was just taken. The record has both lists as they were at the last read
  before each write, and at the first read after it, for the last 50 writes. That
  read is kept also by a run without `--to`, and by one that fails after it. A name that was
  added in between is in neither: whoever added it makes the edit again. This rest is accepted
  (#2674, the operator's ruling on the two lists).
- **`receiver.shared`** in the file of `install landing` has to name the repository. That
  command then never gives v3's lander the right to push there, and does all else. It does the
  same for a repository with a record of this command.
- **The record**, `/etc/hgl-v3/window-OWNER~NAME.json`, keeps the last write asked for, the
  mark, where each stack last had `main`, and the last 50 windows. It has no credential. One
  that cannot be read stops both commands.

```toml
landing = "/reviewed/first-landing.toml" # the file of `install landing`
repository = "owner/name"
keep = ["owner"]                    # who else may stay on the lists of main, default none

[v2]
principal = "v2-lander"             # its lander's user on the forge
user = "example-lander"             # the login of its check
check = ["/usr/bin/hgl-ai", "--config", "/etc/example/landing.toml"]
hub = "lander key ..."              # the reviewed text of the row `lander hub` of that check
api_base = "https://forge.example/api/v1" # default that of v3's forge adaptor
settings = ["/etc/example/landing.toml"] # every copy from which something lands
runners = [{ unit = "example-lander.service" }]
stopped = [{ unit = "example-train@name.timer", user = "controller" }]
                                    # also what repairs the protection by a schedule. A
                                    # masked timer needs `starts = "NAME.service"`
scripts = ["/opt/example/land.sh"]
statuses = ["gate"]                 # required in its window alone, default none
status_writer = "v2-gate"
status_head = "..."                 # a commit that v2 has judged, which shows that writer

[v3]                                # statuses, status_writer and status_head, default none
```

**Limits.** It knows of v2 only what FILE names, and on this host alone. A process that has read
its script to the end and closed it, as Python does, is known by its command line only.

From v2 at `4813c0b98df09c01da4606d898ff7290cdee6224`, the `main` at which the
source was read for this port (#2674 names `564092ab`). No crate is linked:

| v2, in `crates/` | Here |
| --- | --- |
| `install/src/doctor/lander.rs` `released`, `hgl-ai/src/cmd/doctor.rs` `landing_handoff`, `gh/src/land/service.rs` `recovery_pending` | Not copied: they read v2's hub. v2's own command runs them, and its three rows have to be there. That it is listed with all modes off is checked here as well. |
| `install/src/forge/provision.rs` `landing_fields`, `configured_fields`, `protection_differences` | `window.rs` `fields`, `holds`. The tests of the fields, of what is not owned and of the order of names are in `window/tests.rs`. |
| `install/src/doctor/forge.rs` `protection_problems` | `window.rs` `problems`, with its cases. |
| The lander's heartbeat, mirror and candidate checks | Omitted: they are v2's own before it is switched on. |

## A change of a running hub

A newer installer can bring other rights, a new unit or a new service (#4080). Until the
hub has them, its `doctor` and `stage` refuse. No v3 service has to stop for what is only
added:

1. `install profile` prints the profile of the hub that runs here. Feed it to
   `install prepare`. It must say `the hub takes this change by a reload`.
2. Feed it to `install apply`, then to `install verify`.
3. Stage and start a new service as in "First start beside v2". For the console run
   `install console FILE` in place of all three, see "The owner's page".

| Change | While v3 services run |
| --- | --- |
| A new right, key, unit with its bucket, or host in `other_hosts` | By a reload |
| `memory_mib` or `file_mib` larger | By a reload. `file_mib` is 64 to 4194304 (4 TiB), and at most what the store uses now plus what is free on its disk |
| `stream_consumers`, larger or smaller | By a reload. A consumer that is there stays |
| `reply_age_seconds` | At once |
| `[sweep]` | At once, by its service |
| A right goes | Refused, and named. Only `install rights` knows which versions still use it |
| The key of a remote deploy agent goes, by `remove_deploy_agents` | By a reload |
| Any other key, a unit or a host goes | Refused, and named |
| `memory_mib` or `file_mib` smaller, or another setting of the server | Refused, and named |
| Another version of the NATS server | Refused. Stop the services, then the hub, then run apply |
| Another address, port, home, user, machine or host | Refused, also with the services stopped: that is another hub |

A refusal has written nothing. With the services stopped and disabled, apply takes rights
away and makes the store smaller by a restart of the hub.

To raise the limit of the store, here to 128 GiB, as the hub's login:

```sh
umask 077
hgl-ai install profile | sed 's/^file_mib = .*/file_mib = 131072/' > hub.toml
hgl-ai install prepare < hub.toml   # must say that the hub takes this by a reload
hgl-ai install apply < hub.toml && hgl-ai install verify < hub.toml
```

Apply writes the keys, the definitions of services and the hub's configuration,
and lets the hub read that again (SIGHUP). The process, its connections and what
waits on them stay. It does so twice: NATS 2.15.3 serves the account of a new unit only
from the next reload on. No reload changes the server's name, so the
file keeps it, with the generation of the new text beside it. A change by a restart gives
a new name. Apply ends once the hub knows every key.
It waits `reload_seconds` of the profile for that, 30 if not set, asks every
`reload_check_ms`, 100 if not set, and prints both.
If it is interrupted, or the hub refuses the reload, repeat it.

The console's key may also change, or go to a login of its own and back, this way. The console
and the release under their own logins count as services that run: prepare and apply name them
with the others.

### Document maintenance

`install apply` sets up `hgl-v3-sweep.service` on the hub's host and turns it on (#7911). It
starts with the hub, ends before it, and is started again after any end. Its program is
`install` of the staged programs: until that is staged it is tried once a minute. A stop waits
up to 10 minutes for the call under way, which takes seconds on a hub that answers.

Each round goes over the bucket of every unit of the contracts, the one last swept longest ago
first:

1. The kit's sweep: each key with an old deletion marker is purged up to that marker, by its
   exact subject.
2. The passes `stuck` (settled stuck deliveries) and `evidence` (the coordinator's evidence
   part markers), each once to its end.

A bucket whose lock another holder has, or that fails, is passed over until the next round.
It does nothing else with the administrator's key. While another command of install has the hub's
directory, it waits. Those commands wait up to 30 s for its call to end.

The settings are a table of the hub's profile. `install profile` prints them. `prepare`, then
`apply`, changes them without a restart, from the next bucket on. A profile without the
table leaves them as they are, and a figure that the table does not name gets its default:

```toml
[sweep]
marker_hours = 24       # the age at which a marker goes, 12 to 8760
purges_a_second = 100   # over all buckets, 10 to 1000
pause_seconds = 600     # between two rounds, 1 to 43200
leave_out = []          # units whose buckets are left alone
```

One call of the sweep reads at most 100 records, and one of a pass at most 10. Neither reads more
than the purges of the last second leave of `purges_a_second`, so no second has more than that.

`.local/state/hgl-v3/logs/sweep.log` has a line for each bucket after its first whole turn, the
passes included, and then once a day: keys, messages, bytes, markers purged by the sweep and
records purged by each pass. The first also has the keys before, and the records and bytes read
by the first word of the key, for each such word. A start of the service reads each bucket from
its beginning, and later rounds read only what is new.

`doctor` says when the sweep last came to the end of each bucket. It warns after a day without
that, counted from when the service first had the bucket to sweep, and while the service is
stopped. It also names each lock and guard that is on the hub as it looks, since when, and
whose it is: a sweep's, or the holder's id. Where the hub does not answer, it says what stopped
the last turn.

**Turn it off** with `systemctl --user disable --now hgl-v3-sweep.service`, which lets the call
under way end. Turn it on again with `enable --now`. An `install apply` turns it on too. Stop tools
from before the sweep first: they do not know its second lock (kit/README.md, "Kit documents").

`install maintain --coordinated SECONDS RECORDS UNIT...` runs the two passes alone, in the
foreground, for the units named. The service makes it unnecessary.

* For a live replacement or restore the service may stay on: it passes over a
  bucket that is held. Run `install hold-bucket UNIT` in a
  terminal on the hub host. Give the unit name, for example `coordinator`.
  Check that the locked stream printed (`KV_doc_coordinator` in this example)
  matches the replacement target before starting work in another terminal.
  Keep the holder running until the server confirms
  all operations and the restored bucket is verified. Only then type
  `finished UNIT`. Never remove or restore the lock stream with the bucket.
  Apply, clear-reads and maintenance take this same per-unit lock.
* For a whole-store restore, turn the sweep off as above, stop all admin writers,
  disable restarts, settle every operation and stop the hub before moving
  any files. Use `install restore` on the hub directory. It locks the
  destination exclusively against live work and refuses to overwrite
  persistent locks. Never swap directories around the locked destination.
  Keep the installation isolated until the restored store and any locks
  brought back with it have been checked.
* A sweep that was interrupted is taken over by the next one after 10 minutes. Where a
  purge may still have been on its way, the lock `MAINT_doc_UNIT` stays. Where it stopped as
  it released the lock, the guard `MAINT_doc_UNIT=guard` stays too. Sweeps go on, but a
  replacement and the two passes need both recovered as below. A pass that was interrupted
  leaves a lock that also holds the sweep up.
* After any other interruption, never expire or steal `MAINT_doc_UNIT` or its guard. Turn
  the sweep off as above, then stop and fence all holders and their supervisors, including
  remote administrators.
  Drain outstanding requests. If completion is uncertain, stop the server
  completely and restart it isolated with only the recovery administrator.
  Verify the bucket and settle any partial replacement under the existing
  lock. Only then use JetStream administration to delete that exact lock
  stream and confirm deletion, then the same for `MAINT_doc_UNIT=guard` if it
  is there. The guard goes last, as it keeps a replacement out until the lock
  is gone. Then resume work and turn the sweep on. If any step is uncertain,
  leave the lock and the guard, and cleanup disabled.

### Records of the builder's reads

`install clear-reads` takes away the documents that the kit wrote for each
`req.builder.artifact` and `req.builder.log` (#4857). Run it on the hub's host as the
service login; the services go on. It

- purges `request-claim` and `request-host` of these two requests alone, older than an
  hour. Those of `req.builder.run`, `again` and every other request stay;
- reads the records of these two requests alone, not the rest of the bucket;
- leaves no markers, and takes those that an earlier deletion left;
- goes key by key as the hub's administrator, so the builder needs no further right, and
  the hub is never held for the whole job;
- says how many records went and how many keys the bucket then holds, markers included.

Read failures release the lock once all purges have been confirmed.
After interruption or an unconfirmed purge, follow Document maintenance
above for the builder's lock before retrying.

### Rights from the versions in use

`install rights` changes what units may do on the hub, by a reload, while they run (#4104).
Deploy runs it on the hub's host before a roll (#4088). It reads one JSON request on
stdin:

```json
{"in_use": {"bridge": ["<version>", "<version>"]},
 "files": {"bridge": {"<version>": {"contracts/bridge/hub.toml": "..."}}}}
```

- `in_use` names each unit's versions that are wanted, installed or kept, on any host.
- `files` has the `files` of each version's build record, whole. Those of a version that is
  held already need not come again. Another text for a file that is held is refused, and so are
  files of a version that `in_use` does not name.
- A unit with no version named keeps what it has, as the forge's receiver does.
- A version that nobody gave the files of is said. Its unit then loses nothing.

A version brings the rights of its own unit only: its `hub.toml`, and each request row in any
file that names it as a sender. A right goes with the last version in use that has it. Every
unit can still read all events, notes and documents (#2479). The `unit.toml` is held for the
change that ends that, and gives nothing yet.

| Given | Left out and named |
| --- | --- |
| A write under the unit's own names | Any other write, such as `note.>` or `evt.roles.>` |
| A read of events, notes and documents | An `access` row of any other kind, such as `stream` on `REQ` |
| A request to another unit | `req.*.override`; a request to owner, rules, lander, deploy or release, or to every unit, but for `health` and `req.owner.find` |
| | A new identity, a setting of the hub, a right of the operator's, and what this installer does not know |

A left-out right that the hub has already is kept and not named. With `--json` the answer has
`left_out`, a list of `unit`, `version`, `of` (whose right: a unit, `operator` or `hub`), `right`
and `by_apply` (whether this installer's `install apply` can give it). Leaving rights out is no
failure: the exit code is 0 and the rest is given. A unit has to wait only for a right that is
its own (`of`). The console's requests are always named: its row is there, and no key of it may
send one yet (#3931). A version of it that runs lacks them too.

What the operator may ask of every unit is in the common file of each version. Such a right goes
with the last version held that has it. While the files of a held version are not known, or lack
the common one, those that the hub has stay. An older installer brings none back then either.

`install prepare` names the left-out rights, and `install apply` gives them. Once `rights` has
run, apply takes the rights of each unit whose files are held from those and not from its own
build. So an older installer takes nothing back and brings back nothing that went. For a new
identity install the installer that has it, then apply.

The files and the rights given are in `nats/rights`. The first run needs a hub with exactly the
rights of this installer, else it says to run `install apply` first. It says so also where more
than rights would change, as a key that root keeps, or where the hub's service is not enabled.
`verify` takes no left-out right for a drift. A run that was cut off is repeated. So is one that says `another
installer owns the hub`: `doctor` and each other command on the hub hold its lock while they run.
If the hub refuses the reload it keeps the old rights, and the command fails.

### The hub's folder on a filesystem of its own

`.local/share/hgl-v3/nats` may be a mount, such as a dataset of its own (#4200). Its `store`
stays in it: on a third filesystem it is refused. A new hub begins without the mount, and moves
there after its first `install apply`:

1. Stop and disable the v3 services, then `install hub stop`. It refuses while one uses the
   hub. The console and the release under their own logins are root's to stop, such as
   `systemctl disable --now hgl-v3-console`.
2. Make the filesystem, owned by the service login and with mode 0700. Copy the whole folder
   with its owners and modes: `cp -a nats/. NEW/`. Keep the old one, without the name `nats`,
   until step 4 has passed.
3. Mount it at `nats`, and let the host mount it at each boot.
4. `install hub start`, then `install verify` with the hub's profile (`install profile`). Then
   start the services.

**The hub must not start without the mount.** It would find an empty folder, and no
configuration: the start fails, and `install prepare` and `apply` refuse to begin a second hub
there. So that a boot waits for the mount, root puts this on the login's whole user manager,
`/etc/systemd/system/user@UID.service.d/hgl-v3-nats.conf`, with the login's UID and home:

```ini
[Unit]
RequiresMountsFor=HOME/.local/share/hgl-v3/nats
```

It cannot be on `hgl-v3-nats.service` itself: the installer refuses a hub's service with a
drop-in, since it could change anything there. Only a CPU weight passes, see below.

## The CPU weight of a service

`install prepare` and `apply` take one kind of drop-in on the hub and on the single services,
and `install pair` on the services of a pair: one that sets `CPUWeight` in `[Service]` and
nothing else (#6636). To give the bridge a weight, do this as the service login:

1. Create the directory `hgl-v3-bridge.service.d` beside `hgl-v3-bridge.service`.
2. Create the file `weight.conf` in it, with the text below.
3. Run `systemctl --user daemon-reload`.

```ini
[Service]
CPUWeight=200
```

The value is 1 to 10000, `idle`, or nothing for the default. The directory may hold only such
files, plain ones of the login that nobody else can write. A name ends in `.conf` and has only
letters, digits, `.`, `_` and `-`. A drop-in in any other place is refused,
also one that `systemctl --user set-property` made.

**A pair** has the files beside each slot, such as `hgl-v3-bridge-a.service.d/weight.conf` and
`hgl-v3-bridge-b.service.d/weight.conf`. Both slots need the same names with the same text, else
`install pair` refuses before it changes anything. Once it has written the services and reloaded
the user manager, it asks that one which drop-ins each slot has, and refuses any in another place
before it starts or stops a service. Remove that one and repeat the command. Nothing looks for
one that is made later, until `install pair` runs again. Deploy itself has slot a alone, and its
two services may differ. A roll and `install pair UNIT --back` leave the files as they are, and a
later move to the pair uses them again. The single service has its own file: neither direction
copies a weight to the other side.

## A service and its pair

Deploy rolls a service without a gap if it is a pair: two services of which one runs, both
with one program that only root and deploy's helper can write (units/deploy, "Service
pairs"). A unit goes there from its single service, one at a time, and back (#4069).

**Root's part is one command, once for all units.** FILE is a plain file of root's:

```toml
account = "hgl-v3"                  # the v3 service login, which lingers
manager_seconds = 540               # the default: how long one step of a helper may wait
step_wait = "10m"                   # the default, for each question to a helper

[helper]                            # units/deploy/helper of the reviewed release
path = "/reviewed/helper"
sha256 = "..."                      # see below

[unit.lander]                       # one for each unit
path = "/reviewed/hgl-ai-lander"      # the program that is staged now
sha256 = "..."
release = "COMMIT.BUILD"            # the commit, and the builder's ID of its build
hands_over = false                  # the default: true for bridge, builder, tester and state
```

`helper.sha256` is that of `sha256sum common.sh hgl-ai-deploy pair.sh systemd-user-pair` in
that directory. The digests in FILE cover the helper and the programs, so the command
names two digests, of the installer and of FILE, and root uses its own copies of both:

```sh
sudo sh -euc 'umask 077; dir=$(mktemp -d ~root/pairs.XXXXXXXX)
cp -- "$1" "$dir/install"; cp -- "$2" "$dir/pairs.toml"; cd "$dir"
printf "%s  install\n%s  pairs.toml\n" "$3" "$4" | sha256sum -c --strict
chmod 700 install; ./install install pairs pairs.toml' pairs INSTALLER FILE SHA256 SHA256
```

- It checks everything first, and a refusal has changed nothing. It touches no service.
- For each unit it makes `/opt/hgl-v3/units/UNIT` whole or not at all: the helper, the
  program, `stage` of the login and the helper's journal, which starts with `release`.
- `/etc/sudoers.d/hgl-v3-units` lets the login use fixed words of each helper, with no
  argument of its own: what the agent uses, and `install-idle`, `verify` and, for deploy,
  plain `status`. `verify` changes no service. The login stands there as its UID, since sudo
  by default takes a name in any case. A unit that was made for another UID is refused.
- Again for a further unit or a new helper: units that are there keep their program and
  journal, also if FILE no longer names them. During a roll it refuses. It changes neither
  the login nor `hands_over` of a unit: go back first, and remove its directory as root.
- **What this protects** is the journal, and with it the way back: a new program cannot
  write what it is put back to. It is no wall against the hub's login, which can stop its
  own services, start others and give the helper any program. So the console is refused
  here. It keeps its own login and `install console FILE`.

**The move**, as the login. For bridge, builder and tester choose a time when nothing runs
on them: the single service ends its work with systemd's own limit.

1. `install pair UNIT`. If the staged program is not the one that root installed, it wants
   its `--release COMMIT.BUILD` and gives it to the helper while the single service runs on.
   Then one request to systemd stops that one and starts the selected slot, and the helper is
   asked for `ready to roll`. A slot that is not ready within `wait_seconds`, or that ended
   since, is asked to stop, and the single service runs again. **The slot may end its work
   first**, also one that never got ready: it takes requests while a check of its health still
   fails (#4304). Neither side takes new work meanwhile, and the command waits.

   | The slot | How long its end may take |
   | --- | --- |
   | of bridge, builder, tester, state, or one with `hands_over` | `stop_seconds`, by default without a limit |
   | of the lander, without `hands_over` | `[kit] stop_for` and 20 s. One that hangs is killed after 3660 s |
   | of another unit | 90 s, systemd's default |
   | deploy's agent | `agent_back_seconds` |
   | any that did not get ready | also `unready_seconds` at most. Then it is killed |

   The stop signal goes to the slot's own process alone (`KillMode=mixed`) for the units of the
   first row and for the lander, whose running `git push` it would cut (#7337). A pair from
   before has it once `install pair lander` ran again. The 3660 s cover each `stop_for` that the
   kit takes. A roll waits for the lander's end too, so with a `stop_for` of minutes keep
   `manager_seconds` well above it and 20 s.

   To end one that hangs, from another shell: `systemctl --user kill --signal=SIGKILL
   --kill-whom=all hgl-v3-UNIT-SLOT.service`. Its work is lost. The single service
   stays enabled until the slot has proved itself, so a boot in the middle has a service. If the
   command is cut off, repeat it as it was: a move that is not over takes no other release, and
   says which one it has. Only a slot that does not get ready while nobody
   waits for it leaves nothing running, until that or a boot.
2. Then add the unit to the staged agent, not before, and restart it, see "One more unit for
   deploy". The agent reads the journal of each unit that it has, and would roll a unit that is
   no pair. `deploy-setup` writes this table:

   ```toml
   [program.deploy-agent.settings.agent.units.lander]
   helper = "/opt/hgl-v3/units/lander/hgl-ai-deploy"
   stage = "/opt/hgl-v3/units/lander/stage"
   binary = "/opt/hgl-v3/units/lander/bin/lander"
   artifact = "artifacts/pack/bin/hgl-ai-lander"   # as the build lists it
   service = true                    # false for deploy itself
   ```

From then on deploy alone replaces the program. `stage` refuses to, for each unit in the staged
agent's `units`, also a command, and names the way: `hgl-ai deploy override roll`, or take the
unit out first. By hand the unit would be `broken` and hold every roll. Settings are staged
as before: name the staged program, `.local/share/hgl-v3/services/bin/UNIT`. `install pair
UNIT` again writes changed figures into the services, without a restart.

**The way back**: take the unit out of `[deploy.agent.units]`, restart the agent, then `install
pair UNIT --back`. The agent reads its units only at its start. Take a unit out only while no
order for it is under way: `flight` in `hgl-ai deploy status` has the order. The single service
gets the program that the pair has now. `--back` refuses during a roll, and while an old
process of the pair still works. It has the same order as the move: the slot stays enabled until
the single service runs, and runs again if that one does not. If it is cut off, repeat it.

Both directions refuse while deploy's agent can still roll the unit: it has it in its settings, or
has not been restarted since they changed. For deploy itself they refuse as long as `LOCK.rolling`
is there, as an order is open then. End that first, with `deploy` still in the settings.

A pair that gets ready only with a new version goes this way too, as its helper refuses each
install: back, stage the fix, and `install pair UNIT --release COMMIT.BUILD`. A unit that
deploy calls `broken` is another case. Its order is still under way, and an agent without the
unit stops at it. Leave the unit in, repair it and end the order first, as units/deploy says
at `hgl-ai deploy override end`.

**A handoff of state that fails.** systemd sends the stop signal once. If the standby withdraws or
misses `[state] handoff_seconds`, the old state serves on and its service stays `deactivating`.
Deploy has recorded the roll as done by then (#8557), and refuses the next one. Look at both slots:

```sh
systemctl --user show -p Id,ActiveState hgl-v3-state-a.service hgl-v3-state-b.service
```

The proof of a failure is the line `handoff failed; continuing to serve` in `state.log`, later than
the last stop signal. Without it the old state waits for its standby, for the hub, or for its own
work and messages, however long that takes: let it. It serves on until a handoff is accepted.

The line ends with the reason. To ask again is `systemctl --user kill --signal=SIGTERM
--kill-whom=main SERVICE`, with the `deactivating` one:

- `standby did not catch up in time`: no standby answered within `handoff_seconds`. If the other slot
  was idle all that time and the hub was there, state waited for a standby that is gone, and asking
  again only repeats the wait. If the hub was away meanwhile, ask again.
- Any other, such as an error of the hub: it says nothing of the standby. Ask again. With nothing to
  hand over to, state then ends as usual.

What the two slots say:

- One `deactivating`, the other `active`: a handoff is under way, unless the log has that line. After
  it ask again.
- One `deactivating`, the other idle: it ends by itself, unless the log has that line. After it go by
  the reason.
- One `active`, the other `inactive` or `failed`: state runs as it should. After a failed roll a stop
  of it can still wait for the standby that is gone (#8552), and then the log gets that line too.

**SIGKILL is the last resort**, your choice once the reason shows a standby that is gone, or asking
again fails too while the hub is there. It is the command above for a service that hangs. The writer
then does not release its lease, so the next state takes over only when the two minutes of the lease
have run out, and recovers as after a crash. If no other slot runs, start the one that is enabled.

**State on a host from before #8528.** Its service has systemd's 90 seconds, and its profile has no
`hands_over`, so a roll kills the old state before its standby is ready. Both have to change:

1. As the login, with the new installer: take `state` out of the agent's units and restart the agent.
2. Look at both slots as above. Go on only with one `active` and the other `inactive` or `failed`.
   Else settle the handoff first: `--back` refuses while the other slot still works.
3. `install pair state --back`. It waits for the end of the slot before the single service starts.
   After a failed roll, a slot that has the new limit already can wait for the standby that is gone.
   It serves on meanwhile, and after `handoff_seconds` the log has the line above. Go by its reason:
   ask again, or, if the standby is gone, choose the SIGKILL from another shell. The command then
   goes on by itself. Without that line leave it to end.
4. As root: remove `/opt/hgl-v3/units/state`, and run `install pairs FILE` with a `[unit.state]` of
   the program and release that run now, without `hands_over`.
5. As the login: `install pair state`, then give it to the agent again.

State is down for a moment in 3 and in 5, and after a SIGKILL until the lease has run out.
`install pair state` alone is not enough: it writes the new limit, but the helper still waits for
the old state within `manager_seconds`, so a longer handoff fails the roll. A Mac runs no state, so
its `ExitTimeOut` stays.

**Deploy itself** has a helper and no pair: `serve` and the agent end with status 75 once
their program is replaced, and systemd starts the new one. If the agent does not get ready
within `agent_start_seconds`, or fails, its own service (`ExecStopPost`) puts the version before
back, before systemd starts it again. If that is cut off, the next failure repeats it. A run that
began with the program before says nothing of the new one, so its failure puts nothing back. It acts
only while the helper has the version that the agent noted beside its lock (`LOCK.rolling`)
before it installed it. Its first program here must say `READY=1` and write that marker
(#4088, PR #4194). One that does not write it ends the order before the new agent runs, and
ends broken on a version that was put back: nothing is put back if the next version does not
start. Nor does an older one remove the file, so do not roll to one later without watching it.

`[limits.pair]` of a stage has the figures. They go into the services with the next `install
pair`, which also takes its own two, the last ones, from there. Doctor shows them:

| Figure | Default | Of |
| --- | --- | --- |
| `start_seconds` | 0, none | How long systemd gives a slot to get ready. The helper has `manager_seconds`. |
| `stop_seconds` | 0, none | How long bridge, builder, tester or state may take to end its work. Keep it 0 where state is a pair, see below. |
| `agent_start_seconds` | 300 | How long deploy's agent, or its `serve`, may take to get ready. No helper starts them. |
| `agent_back_seconds` | 300 | How long putting the agent's version before back may take, and the agent's own end when it is stopped. |
| `wait_seconds` | 120 | How long `install pair` waits for the slot that it starts. |
| `unready_seconds` | 3600 | How long a slot that did not get ready may take to end its work. Then `install pair` kills it. |

State needs `stop_seconds = 0`. Its stop takes up to `handoff_seconds`, then the time until the hub
confirms the acceptance, which has no limit, then `[kit] stop_for` and the return of its messages. A
finite limit can kill it in any of these: before the acceptance with no standby ready, after it in
the middle of a good handoff, so that the new state waits for the lease to run out. It also kills an
old state that serves on after a failed handoff. The figure is one for all four units.

Two things stay as they were staged: the commands that a service has in `.local/bin/v3`, and
the agent's `reboot` helper. On a Mac root's step places it, see "The deploy agent of a Mac"; on
Linux nothing here supplies one, see below.

### A unit without a service

`roles`, `tree`, `cap`, `checks`, `cli`, `seat-claude`, `seat-codex` and `seat-agy` go live by a
roll too (#7287). Their program starts anew for each turn or call, so there is no pair, no slot
and nothing to stop. The steps are those above, with these differences:

- Root's FILE names the unit in the same way, without `hands_over`. Its directory has no manager,
  and the login gets the words that it has for deploy's helper.
- On a Mac the places are made and given to the agent by root's step, see "A command of a Mac".
- `install pair UNIT` starts and stops nothing. Each file of the login that held the program
  becomes a launcher of `/opt/hgl-v3/units/UNIT/bin/UNIT`: in `.local/bin/v3`, and in `bin` or
  `services/bin` of the base. A roll changes only the program there. What runs goes on with the
  old one, and the next call has the new one.
- A program that is not the one that root installed goes there first, with
  `--release COMMIT.BUILD`. If the command is cut off, repeat it as it was. Meanwhile each file
  starts the staged program or the one in the place, and these are the same version. A stage that
  was cut off is no move: repeat it first.
- `install pair UNIT --back` puts the program that the place has now into those files. Take the
  unit out of the agent's settings first, as for a pair.
- `install deploy-setup --units` takes such a unit too, with `service = false`, once all its
  launchers start the program in its directory, see "One more unit for deploy".
- `stage` refuses another program for such a unit. For a new `unit.toml`, such as one with
  another command group, or for the account of `seat-agy`, name the launcher as the program. The
  refusal gives its path. A roll leaves `unit.toml` as it was staged.
- Neither direction changes a seat adaptor while a sign-in with it is pending. A roll does not
  look for one.

- `install pair UNIT` also writes `unit_places` into `[cap]` of `bridge/host.toml`, the directory
  of the places, if it is not there (#7341). By it cap lets a confined run start what is in them.
  The steps of a staged builder or tester have a cap that reads `services/builder.toml` or
  `services/tester.toml`, so these get it too, and a later stage of one keeps it. The other keys
  stay, and so does this one after `--back`. A value that names another directory is refused
  before anything changes. Cap is asked with copies that have the key, and the files get it only
  once cap agrees.

It checks two things before it changes a launcher, and a refusal leaves the login as it was:

| Check | Why | Refused today |
| --- | --- | --- |
| The program in its place answers `--json health` without a failure and in less than 128 KiB, with the agent's host file | The agent asks just that after a roll, and else puts the version back | `cli`, which has no `health` yet (#7334). `tree`, if the agent was staged before #7287: its file lacks `[tree]`. Run `install deploy-setup` and stage its table |
| The staged cap lets a confined run start the program, with the profile `seat` and the host file, with `build` and the file of a staged builder, and with `test` and that of a staged tester. Without either, `build` has the host file | A turn and a step start these commands inside the sandbox | All of them, until a cap with #7333 is staged |

### Deploy on the hub's host

After root's step above, with `deploy` among its units, two commands of the login stage deploy
and its agent. `DIR` is the unpacked release and `NAME` the repository whose landings deploy
rolls:

```sh
DIR/units/install/bin/hgl-ai-install install deploy-setup --repo NAME > deploy.toml
DIR/units/install/bin/hgl-ai-install install stage < deploy.toml
```

- The first makes the key that signs deploy's orders, `deploy/signer.cred` in the base, 0600, and
  prints only its public half. One that is there stays. It changes nothing else, and a refusal
  makes no key. Keep a backup of the key: a staged one that is gone is not made again.
- The table has the program in `/opt/hgl-v3/units/deploy`, the manifest of the release, and for
  the agent the units that you name, see below. The first time that is none. A comment names each
  one left out that has a directory of root's, and what to do for it.
- Then run `install pair deploy` and add `deploy` as the first unit.
- Later runs take the repository from what is staged, so they need no `--repo`. They need no
  release either if deploy's service is staged and its manifest is there,
  `.local/bin/v3/units/deploy/unit.toml` in the login's home. If `install` is staged here, its
  installer does then, from that home:

  ```sh
  .local/bin/v3/units/install/bin/hgl-ai-install install deploy-setup > deploy.toml
  .local/bin/v3/units/install/bin/hgl-ai-install install stage < deploy.toml
  ```

  Without that file the manifest comes from a release: run the installer of one, or name it with
  `--root DIR`. So it is before the service is staged, and where it was staged from a manifest
  without command groups, which stage does not keep.
- It refuses a staged `manifests` that was set by hand. Move that first, see step 4.
- Once staged, the table says `replace = true` and names the staged programs. Other settings and
  keys that are staged stay as they are.
- `reboot` is `/usr/bin/systemctl`. The agent asks for `sudo -n -- /usr/bin/systemctl reboot`, which
  sudo refuses until root allows just that, so a planned restart fails until then.
- `--root DIR` names another release than the installer's own, `--places DIR` other directories
  than `/opt/hgl-v3/units`. `--units DIR` with an absolute path is the same, beside a list or not.

**One more unit for deploy.** `--units A,B` are all the units that the agent rolls, and
`--observe C,D` all those that it only reports (units/deploy, "Observed units"). Name each list
whole: a unit that it leaves out is taken out. `none` is an empty list. A list that is not given
stays as it is staged, so without both the table changes nothing. To add `notifier` to an agent
that has `deploy` and `rules`, once `install pair notifier` is done, from the login's home:

```sh
install=.local/bin/v3/units/install/bin/hgl-ai-install
$install install deploy-setup --units deploy,rules,notifier > deploy.toml
$install install stage < deploy.toml
systemctl --user restart hgl-v3-deploy-agent-a.service
```

The way back is the same without the unit, while no order for it is under way (`flight` in
`hgl-ai deploy status`), and then its single service, if you want that:

```sh
$install install deploy-setup --units deploy,rules > deploy.toml
$install install stage < deploy.toml
systemctl --user restart hgl-v3-deploy-agent-a.service
$install install pair notifier --back
```

- A unit in both lists is refused, and so is one in `--units` that is no pair yet or does not
  run from its place. One that was observed leaves `observed` once `--units` has it, also
  without `--observe`.
- For an observed unit the table has the program that really runs: that of its pair or in its
  place, wherever that is, else the one that stage put here. After an `install pair` of an observed
  unit, name `--observe` again.
- `stage` replaces no program while the agent runs since before its settings changed, as it can
  still roll a unit that was taken out. Restart it first.
- `stage` refuses an observed path that is not absolute or has no program that the login can run,
  and an agent whose deploy does not know `observed`: that one would say nothing of it. It asks
  the program for its offline health, of a pair the one in root's directory.

On a Mac the same command prints the agent's table alone, see "The deploy agent of a Mac".

## Host changes

List other host labels in `other_hosts`. A label has at most 24 characters,
as each host gets a builder and a tester identity and the lander takes no
result with a longer host. Install refuses a longer one. To revoke one, remove it from
that list and include it in `remove_hosts`. Quiesce senders, drain the
host's deliveries and stop its readers. Keep the hub running. Apply checks
the host's readers before recording removal and again before restart.
After revocation it purges only that host's addressed REQ subjects, then
removes the drained readers and the exact keys recorded at revocation.

Retry an interruption with the same profile. While the old grant is live,
drain any outstanding deliveries with the original reader. If a late pull
survived revocation, keep senders and readers stopped and reconcile all
effects and replies for the pending removals. Only then run
`install recover-removal --quiesced --effects-settled` with the same profile.
It requires a matching journal and the revoked generation already running.
It can discard the reconciled deliveries without restoring the old grant.

`deploy_agents` lists those of `other_hosts` whose deploy agent gets a key (#2777). A bridge
alone brings none, and the hub's own host has its agent already. Apply writes
`nats/credentials/deploy-agent.<host>.cred`: the identity `deploy` with its rights as in
`contracts/deploy/hub.toml`, and a key pair of its own. Copy this file, and no other, to the
host as "The deploy agent of a Mac" says. The hub's file stays, so a repeated apply gives
the same key.

To revoke one, move the host from `deploy_agents` to `remove_deploy_agents` and run apply. It
is a reload: every service and every other key stays, the host's bridge too. A key that is
only left out is refused. `nats/revoking-<host>` records the removal until the hub has
refused the key and its file is gone. If apply is interrupted, repeat it with the same
profile: until then every other one is refused. Afterwards `remove_deploy_agents` may go. A
host in `remove_hosts` whose agent has a key also belongs in `remove_deploy_agents`.
A host that is named again later gets a new key.

Singleton wildcard durables can cause JetStream 10100 even after a stop.
Doctor checks each staged singleton independently. A persistent worker
health ask requires a waiting pull on its route and either an active local
service or a fresh per-host worker heartbeat on the hub. The heartbeat
comes from the worker itself, including on a build-only host. During a
per-host switch doctor requires the complete reader set for both workers
before sending asks.

For a host that can sleep or go offline, set `intermittent_hosts = ["portable-build"]`
at the top level of the hub's `install stage` input. Use labels already in
the hub's `other_hosts`. Stage can take this setting on its own and an empty
list clears it. The exemption applies to the current registration. Stage
the list again to exempt a host that has been removed and registered anew.
An expired heartbeat on a listed host gives an away warning and doctor
queues no health request. A fresh heartbeat lets doctor check
health again. Expired heartbeats on required hosts, missing or malformed
heartbeats, reader errors, and failed health checks still fail.
A staged singleton pins its credential in the private service file. `prepare`
and `apply` refuse grants that this file does not fit, before they withdraw a
grant or retire a reader.

### One builder and tester for each host

This applies once the contracts give each host's builder and tester an identity of
its own (`per_host`). On the hub's host, with the installer that has those contracts:

1. Quiesce asks and automatic work. Settle effects and replies and drain both
   workers. Then `systemctl --user disable --now hgl-v3-builder.service
   hgl-v3-tester.service`.
2. `install migrate-workers` states the change and makes none: for each staged
   worker the path of its key and the SHA-256 of its settings, before and after.
3. `install migrate-workers --quiesced --effects-settled` makes it. It changes just
   that path and the recorded digest. It refuses if a worker runs or can restart, if
   work or a pull is outstanding, if a reader is unknown, if the hub does not run the
   recorded generation, or if the settings name any other key.
4. `install prepare`, then `install apply`, with the profile that lists both hosts.
   Prepare names the services that must stop first. Apply makes the new keys and
   changes the grants.
5. `install switch --quiesced --effects-settled` with the same profile. It proves
   that the hub refuses each old key, then removes the old addressed readers. The
   shared readers and the requests stay.
6. Start the new workers. Verify addressed filters and grants, and require the worker
   replay proofs (#2677, #2678, #2680) before admission.

After an interruption repeat the same step. Start no worker before step 6. To give up
before step 4, stage both workers again with the earlier installer and
`replace = true`. The old key files stay, without access. Workers that were staged but
never ran go the same way.

## Offline checks and validation

`install check-rights` reads TOML with `role` and a `[statuses]` map of
scope to observed status code.

### Offline Forgejo configuration

Run `install check-forge DIR [--json] < profile.toml` before adopting the
existing service. Use a frozen 0700 directory with two 0600 single-link
copies owned by the checking user, each at most 1 MiB. Keep this directory
separate from the backup input. The final directory and each copy must
be real entries, including when DIR has a trailing slash.

- `app.ini` is the owner's configuration.
- `forge.service` contains the systemd unit followed by its drop-ins in
  load order. Include each file's section headers on separate lines.
  Use UTF-8 without byte-order marks in the drop-ins. The combined file
  cannot establish where those marks would start a new file. Do not
  continue a line into a section header or across files.

Supply the independently reviewed SHA-256 hashes in lowercase hex.
Use the connection URL for `url`. Set optional `public_url` if `ROOT_URL`
differs. For example

```toml
url = "https://forge.example"
binary = "/opt/example/forgejo"
app_ini_sha256 = "<reviewed app.ini digest>"
unit_sha256 = "<reviewed forge.service digest>"

[server]
listen = "forge.example:3000"
run_user = "forgejo"
data_dir = "/opt/example/data"
database = "sqlite3" # or postgres
```

The checks come from v2 `forge/adopt.rs`, `render.rs`, `install.rs` and
`config/forge_install.rs` at the revision above. They compare the service
user and direct `ExecStart` (`binary web --config DATA/custom/conf/app.ini`),
the effective `WorkingDirectory`, INI work path, TCP listener, web URL
and database type. Set `WorkingDirectory` to `data_dir`. The check refuses
root changes, bind mounts and other unsupported filesystem mappings.
Use a static service user other than `root` or UID 0.
The same holds for `Group` and each of `SupplementaryGroups`.
`Environment` may set `FORGEJO_WORK_DIR` or `GITEA_WORK_DIR` to exactly
`data_dir`, but no other `FORGEJO_*` or `GITEA_*` variable.
`EnvironmentFile`, `PassEnvironment`, `ExecCondition`, `ExecStartPre`,
`ExecStartPost`, `ExecReload`, `ExecReloadPost`, `ExecStop` and
`ExecStopPost` must be absent or reset to empty.
The check considers `PrivateTmp`, `ProtectHome`,
`ProtectSystem` and explicit mounts. The binary must remain executable,
the config visible and the work directory writable. With the v2
`ProtectSystem=strict` layout, preserve the `ReadWritePaths` entry for
the work directory across drop-ins. The check supports literal absolute
paths in `ReadWritePaths`, `ReadOnlyPaths`, `InaccessiblePaths`,
`NoExecPaths` and `ExecPaths`, including repeated assignments and empty
resets. Exceptions must be more specific than the restriction.
The check also recognizes literal, non-overlapping `StateDirectory`,
`RuntimeDirectory`, `CacheDirectory` and `LogsDirectory` entries, including
`::ro`. Review aliases, `ConfigurationDirectory` and other mount forms
manually. Use complete percent escapes in URL paths.

For an explicit SQLite `[database] PATH`, the check tests the mount rules
for the file, its parent and the journal, WAL and shared-memory files.
Relative database paths start at the work directory. Use a plain file path.
After INI interpolation, a percent sign or a leading `//` in the database
path requires manual review. Use literal spaces in filenames.

The service must be able to read each secret file that it uses, and to
write each directory inside `data_dir` that a setting names and Forgejo
uses. The check compares these paths with the unit's mount rules and names
the setting that fails. It resolves them as Forgejo 15 does:

- `[repository] ROOT`, `[server] APP_DATA_PATH`, `[log] ROOT_PATH` and the
  indexer paths start at the work path. An indexer path counts only for a
  `bleve` indexer that is on.
- Attachments, LFS, avatars, archives, packages and Actions files start at
  `APP_DATA_PATH`, or at the path of the `[storage]` or `[storage.*]`
  section that they use. `LFS_CONTENT_PATH` and the avatar paths of
  `[picture]` stand in for the `PATH` of their own section. Storage that is
  off or remote is left out. A storage type that Forgejo refuses fails,
  also for storage that is off.
- A secret file has the escaped spelling of its URI as its name, so `%20`
  is three characters. A character that Forgejo would escape itself fails.

The install lock, sign-in and closed registration including OpenID are
required. Supply each required secret once, either as a nonempty value or
as a local absolute `file:/path` or `file:///path` reference in its
`_URI` setting. The check validates the reference without reading the file.

Use single-line Forgejo 15 assignments. Section and key names are case
sensitive. The last assignment wins, including across repeated sections.
The unnamed section is `[DEFAULT]`. Values support inline comments,
surrounding quotes and bounded `%(NAME)s` interpolation. Unresolved or
recursive references fail the check.

The count covers distinct external directories in explicit absolute
settings for SQLite, repositories, application data, logs, LFS, attachments,
indexes, pictures and `PATH` in `[storage]` or `[storage.*]`. With LFS
enabled, an absent or empty `[lfs] PATH` falls back to
`[server] LFS_CONTENT_PATH`. The count excludes
implicit defaults, relative settings and backend selection. Review those
and the unit’s `ReadWritePaths` separately. Output omits field values.

This checks only the supplied text. It never opens referenced files,
runs a command from the unit, contacts Forgejo or changes the installation.
Confirm the loaded unit, binary contents, permissions and secret validity
separately before live use.

### Offline backup and recovery

The local archive checks, dump age and SQLite integrity check come from
v2 `forge/backup.rs` at the revision above. Use a frozen 0700 staging
directory containing only the cold `store/`, one Forgejo capture and, if
wanted, the repositories in `repos/`. Use
the v2 SQLite `.backup` output `forge.db` with optional `app.ini` (both
0600), or the existing 0600 `forge.zip` format. The SQLite path requires
`sqlite3` and checks the repository table and database integrity
read-only, however long that takes. ZIP contents are opaque. Keep the
original dump modification time. Prepare all parts together while
writes are quiescent.

`repos/` holds a bare mirror of each repository as the forge names it,
`repos/OWNER/NAME.git` in lower case. Bundles are refused. Directories are
0700. Files are the owner's alone, with one link and no symbolic links. A
mirror borrows nothing: no alternates, no shallow or partial clone. Each
passes `git fsck` and has refs if it has objects. With `forge.db`, every
repository that the database names must be there. If old history has a flaw
that `git fsck` refuses, set `fsck.<msg-id>` in that mirror's `config`, which
the backup keeps. The manifest records each file's SHA-256 and, of `repos/`,
each directory and which files are executable. A backup without `repos/` has
the same manifest as before, and older backups still restore. An older
`install` refuses a backup with `repos/`.

1. Run `install backup SRC DEST` with an empty private destination on an
   operator-mounted off-host volume. Keep the printed manifest SHA-256
   separately. The manifest commits last. Discard an interrupted destination
   and retry in a fresh empty directory.
   With the hub's own record, `install buckets` as the v3 user, in a 0600 file
   `buckets`, the store is checked against that hub's buckets, else against
   today's contracts. After a restore of such a store, put that file in place of
   `nats/buckets`. The next `apply` then makes only the buckets that are new.
2. Run `doctor backup DEST MANIFEST_SHA256 [--max-age-secs SECS]
   [--verify-restore DIR] [--json]`
   directly against the mounted copy. This checks the inventory, file
   digests and original dump age without connecting to a service. The
   default limit is two hours with five minutes of future clock skew.
   `--verify-restore DIR` also practises the restore: into a private directory
   made in DIR, with every check of step 3. It reports as `forge restore` and
   removes that directory. DIR needs room for the whole backup. If the command
   is killed, remove `hgl-v3-restore-*` there by hand.
3. Run `install restore SRC DEST MANIFEST_SHA256` from the mounted copy
   into an empty private recovery directory. Age never prevents recovery.
   Older file-map manifests remain restorable but cannot prove freshness.
   The whole backup is copied to `.restore-ID` in DEST and checked there
   (digests, hub store, SQLite, Git) before anything is moved into place. If the
   command is killed, remove that stage by hand: no restore removes a
   directory that it did not make.
   With `--replace`, DEST may hold live data in the layout of a backup. Stop
   its servers first and follow Document maintenance above for the hub.
   What the backup replaces, with the old database's
   journals, moves to `.replaced-ID` in DEST and is never deleted. Other
   entries stay. A bad backup or a failed move leaves DEST as it was. It is
   refused if DEST has `repos/`, `app.ini` or `buckets` and the backup does
   not. If the command is killed during the moves, run it again: the old data
   is then spread over the `.replaced-ID` directories.
4. To limit how many are kept, name each DEST by its UTC time,
   `YYYYMMDDTHHMMSSZ`, in one private (0700) directory, and run
   `install prune-backups DIR --keep COUNT`. It keeps the newest
   COUNT and removes the older ones. It first checks each whole against its own
   manifest, so a run reads them all. One that is damaged, in use or holds
   anything else is reported, stays and does not count. Other names stay.

The commands never provision, stop or import a server. The integration
fixture restores a disposable SQLite repository table and restarts an
isolated JetStream from the recovered store without reprovisioning.
It exercises the data path only. Operators still own quiescence, transport,
making the mirrors, the schedule, credential recovery and a full service
rehearsal.

Run `sh ci/v3-gate.sh install` from the checkout. Integration runs real
programs, played peers and disposable local JetStream servers, including
v3's hub beside a stand-in of v2's, both 10100 conflicts, interrupted retirement, a late pull across restart and
connection loss during checks. When the recipe supplies `install-tests.tar`,
the integration harness also runs the packed `tests.toml` steps in a fresh
directory with four test threads. The integration recipe runs from a checkout with
`sh ci/v3-gate.sh --integration install` on Linux. No live host setup.
