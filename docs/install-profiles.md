# Install profiles

Status: proposed; implemented.

Add these profiles to the [solo install](install.md) as needed.

On Apple Silicon Macs and Linux on x86_64 or arm64, install `hgl-ai` with
`brew install hhenson/hgraph/hgl-ai`. Until the first release's tap PR is
merged, use the Cargo fallback wherever these profiles show the Homebrew
command:

```sh
cargo install --locked --git https://github.com/hhenson/hgl-ai hgl-ai
```

## Identifying a build

Set `HGL_AI_BUILD_COMMIT` to the source commit’s 40 hex digits when building.
`hgl-ai --version` appends the first 12 in parentheses. The bridge, builder
and host agent report all 40 as `running_commit` beside `running_version`.
Without the variable, the version line stays unchanged and the field is absent.

## Service identities

Copy the install profile (`crates/config/examples/install.toml`, gone with v2) to
`/etc/hgl-ai/install.toml` to set this host's launchd namespace, service
accounts, and local Git authors. Keep it root-owned and readable by the
service accounts, with the file and its parent directories writable only
by root. Without the file, the example's values preserve existing installs.

Fresh launchd jobs use `service_namespace`. The installer keeps a label
already registered or present on disk. When changing a custom namespace,
list the old one in `previous_service_namespaces`. The original bundled
namespace is always checked. If two candidate namespaces already have the
same job, stop and remove the redundant registration before reinstalling.

`bridge_git` and `builder_git` name the authors of local review and build
merges. Public release commits use `release.identity` in the fleet
configuration. Forge-generated users have their own install settings.

## Guarded server (one host)

```sh
brew install hhenson/hgraph/hgl-ai
hgl-ai server install --listen <tailnet-address>     # as yourself; root steps via sudo
```

The server side (hub, coordinator, console) runs as the profile's
`linux_server` or `macos_server` account. Its configuration, credentials
and data go in the registered mode-0700 home. You can override the account
or home with `--server-user` and `--server-home`. The client side
(bridge, agent CLIs, their sign-ins) stays yours, or another OS user's
(`--client-user NAME`, kept for a reinstall). Each step that needs root is shown and
runs through `sudo` only when you confirm it, on your terminal (`sudo` may ask for
your password); `--print-root-steps` prints them as a script instead and runs none.
The script is quoted for `sh` and names absolute paths (no `~`):

| Step (root) | Linux | macOS |
| --- | --- | --- |
| the server user | `useradd --system --user-group --home-dir /var/lib/hgl-ai --shell /usr/sbin/nologin hgl-ai` | Create a hidden role account and register its home with `dscl` |
| its home | `install -d -o hgl-ai -m 0700 /var/lib/hgl-ai`, `chown hgl-ai:hgl-ai` | `install -d -o SERVER_USER -m 0700 SERVER_HOME` |
| `hgl-ai` it can run, when yours is under your home | `install -m 0755 <yours> /usr/local/bin/hgl-ai` | same |
| its files, as the server user | `sudo -u hgl-ai env HOME=... hgl-ai server install --same-user --no-services --github-token-file /var/lib/hgl-ai/.config/hgl-ai/github.token --nats-server <chosen> ... --handoff ID` (ID: this install's handoff) | same |
| their logs | none: the journal | `install -d -o root -g wheel -m 0755 /Library/Logs/hgl-ai` |
| units | Atomically publish rendered units mode 0644 in the system unit directory, `systemctl daemon-reload`, `enable`, `restart` | `<namespace>.*.plist`, `launchctl bootout system/...` when loaded, `bootstrap system`, `kickstart` |
| provisioning, as the server user's admin hub user | `sudo -u hgl-ai env ... HGL_AI_HUB_CREDENTIAL=.../<hub>-admin.cred hgl-ai init` | same |
| the registry, as the server user, under its lock, ending the handoff | `sudo -u hgl-ai env ... hgl-ai server user apply --handoff ID` (the same ID) | same |
| the coordinator's GitHub token (not `--no-coord`), before it starts | `hgl-ai` (the script: its shell) reads it from your terminal without echo and pipes it to `sudo -u hgl-ai sh -c '...' sh <its home>/.config/hgl-ai/github.token`, which writes it mode 0600; nothing under `sudo` reads the terminal. Enter keeps the current one and runs nothing; `--keep-token` does not ask | same |
| this host’s client credential, for you | The server user reads the file named by its own `hub.token_file`. Your account writes it to your configured credential path with mode 0600. | same |
| with `--client-user NAME` | The named account receives `hub.token` in its own config directory. New directories have mode 0700 and the file has mode 0600. | same |

The receiving account renames a temporary file over the destination after a
successful, nonempty read. The server home’s parent must be owned by root.

The same holds for the services' output, which systemd and launchd open as root:
system units log to the journal (`journalctl -u hgl-ai-hub.service`; as a member of
`systemd-journal` or `adm`, else with `sudo`), launch daemons to
`/Library/Logs/hgl-ai/<service>.log` in a directory only root writes (`sudo tail`).
Neither is in the server user's home. `server status` names them.

`nats-server` is chosen once, by the install: the first on the server user's `PATH`
(yours without your home), else the pinned release in its `<data_dir>/bin`. The unit
and the server user's step (`--nats-server`) use the same one.

`--same-user` installs the server side as yourself with user services; `doctor`
warns that agents can then read the console's credential. See the [solo install](install.md).

The server user's step of `server install`:

1. Uses `nats-server` from `PATH`, or installs it (`brew install
   nats-server` where Homebrew exists and the install is `--same-user`, else the
   pinned release, checksum verified, into `<data_dir>/bin`). In a system install it
   uses the one chosen for the unit, downloading only the pinned release.
   `--artifact-lock FILE` selects the NATS version, platform SHA-256 and source
   profile for a download. Both files must be readable by the server user.
   Reinstalls reuse `server.artifact_lock`. The default is bundled with the binary.
2. Makes the hub users (below): `<host>-admin`, `<host>` (this host's client,
   in `hub.token_file`), `<host>-coord`, `console` and `viewer`, keeping existing
   keys, and writes `<data_dir>/nats.conf` (mode 0600: listen address, JetStream
   store, one NKey user per client with its role's permissions; with `[console]`,
   the WebSocket listener for the console's page, below).
3. Writes the `[server]` section, installs and starts the hub user service (its log
   in `<data_dir>/logs`; a system install has none there),
   waits for the port, provisions the streams and buckets as the admin user (as
   `hgl-ai init`), then installs the coordinator service (`--no-coord` skips it)
   and the console service (`--no-console` skips it; it needs `[console]`).
4. Prints the client commands. A credential is copied to its host by hand or a
   secret manager; no secret is ever printed.

`server start|stop|status` manage the services (`start`, `stop` as root steps);
`server uninstall` removes them, keeping the server user's home and JetStream store
unless `--purge`, which also removes the user. On macOS `stop` unloads each daemon
(`launchctl bootout`); `status` then reports it `installed, not loaded`, and `start`
loads it (`bootstrap`) before `kickstart`. `uninstall` boots out only loaded
daemons and removes every installed plist; if a daemon stays loaded, it reports it,
purges nothing, and can be run again.

For the coordinator token and its permissions, see the [credential table](install.md#credentials).

The token step above stores the credential as the server user (`[github] token_file`).
Run that step again to replace it. Run `hgl-ai doctor` as the coordinator user.
Its `github tier labels` check probes the configured credential's access on
`hgl-ai` by requesting removal of an impossible blank label from a PR.
If tier processing fails, the controller receives a note and `coord.tiers` records
the Ready head, timestamp and failure reason. The coordinator retries on later rounds.

### Hub bootstrap (one owner session)

`packaging/hub-deploy/bootstrap.sh` performs the hub host's pending root steps
in one run (hgl-ai#2371): review-recipe staging for the controller's login,
the lander switched off, the deploy account and helper of
[Hub deploy](#hub-deploy-linux-systemd), the grants reload, then the checks.
It asks only for the lander's Forge token, when that file is missing. Each
step reports `changed`, `unchanged` or, in `plan`, `would change`. A second
`apply` changes nothing. A failed step stops the run and names itself.

The installed `hgl-ai` must render the lander unit
(`server install --print-lander-unit`). Run from a root-owned copy of the
reviewed main, never from an account's checkout:

```sh
sudo install -d -m 0755 /usr/local/share/hgl-ai-bootstrap
git -c tar.umask=022 -C CHECKOUT archive MAIN packaging/hub-deploy |
  sudo tar -x --no-same-owner -C /usr/local/share/hgl-ai-bootstrap
sudo /usr/local/share/hgl-ai-bootstrap/packaging/hub-deploy/bootstrap.sh plan PROFILE
sudo /usr/local/share/hgl-ai-bootstrap/packaging/hub-deploy/bootstrap.sh apply PROFILE
```

Later runs take the installed profile: `apply` or `verify` with no argument.
The operator writes `PROFILE`. It holds the
[Hub deploy](#hub-deploy-linux-systemd) rows, which go to `deploy.conf`
after the deploy installer's own parser accepts them, and these rows:

```text
controller CONTROLLER_BRIDGE_LOGIN
controller_seat CONTROLLER_SEAT
lander_token ABSOLUTE_TOKEN_FILE_IN_LANDER_HOME
mirror_host SECOND_HOST
admin_credential ABSOLUTE_SERVER_ADMIN_CREDENTIAL
forge PRODUCT VERSION ABSOLUTE_BINARY
forge_profile FORGEJO_PROFILE_ID
forge_attestation_key ISSUER_NKEY
lander_forge_user LANDER_FORGE_LOGIN
backup MIRROR_URL_WITH_{repo} OFF_HOST_DIR
```

The first row is the bridge's login; `controller_seat` is its seat (the
`[github]` controller seat), which the bridge passes the staging helper last.
From the `forge` to `backup` rows the script renders `[forge_install]`,
`[forge_install.credential]` (that user, `role = "lander"`, the
`lander_token` file) and `[forge_install.backup]`, as in
[owner setup](#auto-land-owner-setup); `lts_line` is the version's major.
`forge_profile` names the Forgejo profile in `landing.toml`'s `[forge]` that
serves hgl-ai: the lander serves no other provider. Values are plain: no quote, backslash or space. It appends them between
`# hgl-ai bootstrap` markers to a `landing.toml` that has no
`[forge_install]`, keeps the existing text byte for byte, and publishes the
result only after the lander's `config check`. TOML refuses a repeated table
or key, so gates, repositories and runner switches read as before. The lander
account comes from the install profile. The lander makes its own directories
and writes its token file, which is never replaced. The mirror key's host
entry is copied from root's `known_hosts`. Grants run `server user apply`
then `hgl-ai init` with `admin_credential` (per-message TTL on `HGL_STATE`),
once for each hub user registry, binary and server configuration.
`STATE/grants.done` holds their hashes, published by rename after init. The
registry's is the one `server user apply --print-registry-digest` reports
under the registry lock for what the hub then serves, so a registry the apply
itself rewrote is not applied again. A registry, binary or configuration that
differs after init (another writer's unserved save included), or any failed
read, leaves no evidence and fails the step.
The deploy step refuses a different `deploy.conf`, as its installer does.

The checks need positive evidence: the protected paths and `landing.toml`,
its marked tables as the profile renders them, `deploy.conf` holding the
profile's rows, no owed systemd reload, `grants.done` for the current
registry, binary and configuration, the sudoers fragments as rendered,
root's `sudo -n -l` for the exact staging command from the controller as the
lander, the controller's own `sudo -k -n` run of that exact command, from
the bridge's login and ending in `controller_seat` as the bridge passes it, reaching an argument recorder that only its private mount namespace
sees at the helper's path (nothing is staged), the
deploy installation's `verify`, the lander unit `disabled` and `inactive`,
and the lander's `doctor --landing preflight --landing-candidate hgl-ai`.
No repository is served before the first switch, so that checks hgl-ai as its
switch would serve it, train and coordinator landing off; it refuses once any
repository is switched on. If the mirror read fails, authorize the printed
public key on the second host and run `verify`. `verify` runs every check and
fails once the unit runs or a repository is switched on. A failed check
withholds the switch instructions.

The lander stays off. After hgl-ai#2275, #2313 and #2154 land, follow
[Lander service](#lander-service) "Exclusive switch" in its order: stop new
asks, drain the operator's `forge-land.sh`, stop every runner, and pass
`doctor --landing-released hgl-ai` as the lander with the switch still off.
Only then set `lander_serves = true` in `[github.gate.hgl-ai]` of
`landing.toml`, with the same gate in the coordinator's and controller's
configurations. Start the unit only after the protection check as the Forge
administrator and the switched `doctor --landing preflight` as the lander
both pass, as [Lander service](#lander-service) lists them.

Ways back, as root, newest step first. `STATE` is the script's `state`
directory. `STATE/created` lists what the script made, added or replaced;
undo only those lines. Replaced files are in `STATE/saved/`, named by path.

| Step | Way back, for the lines in `STATE/created` |
| --- | --- |
| deploy | `systemctl disable --now hgl-ai-deploy.service`. Each `created PATH`: remove it, a created `private` state directory before its parent. Each `replaced PATH`: restore it from `STATE/saved/`. `created account USER`: keep or remove it. Run `visudo -c` and `systemctl daemon-reload`. |
| grants | `reloaded hub grants` (listed before the reload): install the previous binary, run `server user apply` as the server account again and remove `STATE/grants.done`. Streams and buckets `init` made stay. |
| lander | `systemctl disable --now hgl-ai-lander.service`. A created unit: remove it and run `systemctl daemon-reload`. Added tables: restore `landing.toml` from `STATE/landing.toml.before`. A created token: remove the file and revoke the token on the forge. A created key: remove it and its entry on the second host. An added `known_hosts` entry: remove it. |
| sudoers | Remove a created fragment; restore a replaced one from `STATE/saved/`. Run `visudo -c`. |
| profile | Remove `/etc/hgl-ai/bootstrap.conf`. |

`hgl-ai-units` lets the operator start, stop, restart, enable and disable the
lander and deploy units. Their configuration and the `lander_serves` switch
stay root-owned.

### Hub deploy (Linux, systemd)

One-time operator bootstrap from a reviewed, protected checkout. Stop hand
deploys first. Save the old helper and its sudoers fragment privately for
bootstrap recovery. Check for other grants to either account. Require GNU
coreutils, util-linux with PID and mount namespaces, jq, sudo and systemd.
The installed D1 binary and
every listed helper must already be regular root-owned executables (0755).

Prepare an absolute root-owned profile under a root-only writer path. Use
one directive per line, no quoting or spaces in paths. Substitute the host's
identities and paths. Include the server once and a service row for every
other account/config pair, including all seat and builder accounts.

```text
deploy_user DEPLOY_LOGIN
operator OPERATOR_LOGIN
home ABSOLUTE_PRIVATE_HOME
stage ABSOLUTE_PRIVATE_STAGE
server SERVER_LOGIN ABSOLUTE_CONFIG
service SEAT_LOGIN ABSOLUTE_CONFIG
service BUILDER_LOGIN ABSOLUTE_CONFIG
file /usr/local/bin/hgl-ai
file /usr/local/libexec/hgl-approve-and-merge
```

For each `landing train REPO` doctor check, add
`train SERVICE_LOGIN LANDER_LOGIN REPO`. Use the listed service account
and the install profile's lander. Omit these rows where trains are off.
Candidate probes cannot gain privileges. Verify, check and post-install
verification separately run the installed read-only `--check-train` crossing
as that caller. A train failure without a configured probe blocks deployment.

Choose a fresh dedicated login and two separate directories with existing,
root-controlled parents. Keep the stage and the helper's state directory
under `/var/lib` on the same executable filesystem for hard links.
Other permitted files are `/usr/local/bin/hgl-buildwatch` and
`/usr/local/bin/hgl-builder-step` where installed. Never list the root
helper itself. The separate profile keeps older `install.toml` readers working.

Use a stamped bootstrap with `host verify-deploy` before verification. This
cut needs the matching D2 helper and sudoers update as a host step. Keep the
unit disabled during setup and rehearse on an isolated installation first.

```sh
sudo packaging/hub-deploy/install.sh install "$PROFILE"
sudo packaging/hub-deploy/install.sh configure
sudo packaging/hub-deploy/install.sh verify
```

1. Install creates the account, private directories, helper and
   `/etc/hgl-ai/deploy.conf`. Configure snapshots the installed set, replaces
   `/etc/sudoers.d/hgl-ai-deploy` and installs the disabled D3 unit. Only
   the operator gets scheduler start, stop and restart. Retire the old stage.
2. Verify checks the protected paths, negative write tests, unit, policy
   and deploy login's noninteractive status. Inspect the printed sudo list
   for exactly the four helper verbs. Only `status` and `check` also accept
   the literal `--supervised` prefix. Only `install` also accepts
   `--reserved`. Compare the installed stamp with the
   known live commit. On failure keep deployment off, correct the bootstrap
   or restore the saved files as root and recheck with `visudo -c`.
3. Before enabling the unit, provision D3's private Rust toolchain,
   read-only Forge access and host-role configuration in the new home, and
   complete the authorized grants reload after L1 and D3. Verify a private
   fetch of main. No credential is copied from an operator, seat or builder.

Timed recovery runs `sudo -n /usr/local/sbin/hgl-ai-deploy --supervised status`
or `--supervised check`. This requires Bash, Linux PID namespaces and sudo
that passes the deployer's Unix socket through stdin. The helper refuses
missing supervision before locking. The supervisor runs the same fixed verb
with null input. Closing the socket stops the namespace and releases the lock.

`install.sh verify` holds the lock and sends pipe input through sudo for
both supervised forms. Each must refuse the missing socket before reporting
busy. Under that same lock, `--reserved install` must refuse null input
and reach busy with the locked executable on stdin. After releasing the
lock it checks ordinary status and runs the installed
`hgl-ai host verify-deploy` as the deploy login. That read-only probe requires
the supervision marker and clean status through the daemon's native runner.
It needs no hub credential and never repairs debt. If sudo intercepts stdin
(for example, for input logging), keep deployment off. Rehearse expiry,
pipe closure and lock reacquisition on the isolated host before enabling.

D3 passes its exclusively locked executable through sudo stdin to
`--reserved install`. The helper checks the inode and lock, then keeps
the descriptor open even if the caller expires. In the isolated installed
policy rehearsal, pause the helper before rename and let the caller time
out. Check that both handovers remain blocked and the record remains
`installing`. Resume the helper. Check that a shared lock succeeds after
helper exit or on the new inode after rename, then verify journal recovery.
Leave deployment off if the descriptor is replaced or lost.

D3 alone selects Forge main. Run `sudo -n /usr/local/sbin/hgl-ai-deploy VERB`.
`status` reports `installed SHORT`, `previous SHORT` (initially `none`),
one `artifact BASENAME` per selected file and the journal tail. Stage each
basename under `HGL_AI_DEPLOY_STAGE` from that build (binary, up to 512 MiB)
or its `packaging/` tree (scripts, up to 1 MiB each). Private recorders check
train, review, merge and stale-release arguments, watcher startup with and
without a watermark and builder UID, environment and recipe arguments.
Resolve D1's 12 hex digits uniquely in the clone. Compare
`check`'s final `checked SHORT over SHORT` with the target and baseline before
`install`. A new check invalidates the old one. Each account's doctor failure
names and counts must introduce no regression. Stage edits after check have
no effect. The helper syncs both sets and the journal before publishing
the transaction, then syncs each file and its directory across the rename.
For `incomplete install` or `incomplete rollback`, run `rollback` to finish
restoring the saved set.

After install or rollback the installed binary runs `server user apply
--dry-run` as the server account. Failure here comes **after** the file
change. A nonzero status reporting `grants-owed`, `grants-failed`,
`landing-owed` or `landing-failed` calls for `check` to retry verification
without a file swap. Success prints `verified installed` and gives no
install approval. Read status again. Alert on failure or roll back a
failed install. Grant changes still require
an authorized `server user apply` and verification as that account.
D3 verifies daemon commits and handles failed health checks. No routine
deploy edits units or sudoers or restarts the hub.

### Hub deployment

Use the disabled unit and private account above. Install a stamped D3 build
first. In that account's private configuration set `host` to the shared
bridge and local builder label. Configure the hub URL, credential path,
controller and Forge inventory for this repository. Give Git read-only
access to the final clone URL. Deployment rejects Git URL rewrites and
HTTP redirects. Install Rust, Cargo, chrt, ionice and busctl.

Keep deployment disabled until both slots and the rollback build pass
these checks. In `[hub_deploy]`, pin `builder_key` to the local builder's
public user NKey. Use that key for every lane served by the unit and
keep its seed private to this builder. Generate an
independent service NKey for the bridge and pin its public V key as
`bridge_key`. Never reuse the seat seed. Rotate the corresponding pin
when replacing either key.

* For both systemd bridge slots set `HGL_AI_BRIDGE_SIGNER_FILE` to the
  absolute path of the service seed in a root-controlled directory.
  Use a root-owned regular file with mode 0440. The variable contains
  only the path. Ordinary turns share the bridge login. File mode and
  a user unit alone cannot isolate this key.
* Require a kernel-enforced service domain that only the managed bridge
  can enter. For example, use mandatory access control with a transition
  to an unprivileged domain on child exec. Deny turns access to the seed,
  bridge process memory, service configuration and the privileged launch
  path. The bridge refuses signing if a child read-access probe succeeds.
  From a real ordinary turn verify that opening the file fails and the
  shared seat key cannot establish readiness. Without this boundary leave
  the signer unconfigured and deployment off.
* Run the deployer, both A/B pairs and any manual handovers from the same
  installed executable. Check the bootstrap and rollback versions implement
  the handover lock. Rehearse a busy sibling lane and a simultaneous manual
  handover. A busy pair must defer deployment. The deployer exclusively locks
  the current executable through the switch. Unit managers share that lock
  and reopen the path after D2 replaces the file by rename. Direct systemd
  changes and other copies of the executable bypass this coordination.
  Stop deployment before using them.
* Keep each pair in one systemd user slice on cgroup v2. From the deploy
  login verify read access to the signed PIDs' `/proc/PID/cgroup` and both
  slots' `cgroup.events` under `/sys/fs/cgroup`. Check the old PID before
  the successor's first heartbeat. If both groups are populated, even
  after the manual handover command returns, the next deploy must defer.
* For both slots of each pair, set `HGL_AI_DEPLOY_UID` to the numeric
  deploy UID in the service environment. Require the same Linux network
  namespace and a user manager supporting `ListUnitsByNames`. Each signed
  service checks its own selection file and both units via
  `busctl --user --json=short`. The deployer needs no user bus access.
  Rehearse a queued start with an empty standby after the manager caller
  exits. Check both services defer until the journal selects the running
  slot, the other is inactive and both job IDs are zero. Verify this on
  bootstrap and rollback builds before enabling deployment.
* Bootstrap stamped signing builds on the builder and bridge. In scratch,
  verify fresh signed readiness for the installed commit, the successor
  and the restored commit after rollback. Repeat after key or policy
  changes. The deployer requires baseline proof before it builds.

Set both flags in `[hub_deploy]` explicitly. Use `slack = true` for the
Slack adapter and `lander = true` when the lander is serving. Coordinator,
console and scheduler are always checked. Allow read-only access to their
system bus start timestamps and running states.

1. Register `deploy_CONTROLLER` (replace CONTROLLER with the controller seat)
   with role `host`. Keep its NKey private to this account. Apply the reviewed
   L1 and D3 grants together as the server user. Run `hgl-ai init` as admin
   to provision the tick durable. Verify the grants and a private main fetch.
   Provision direct reads on `HGL_NOTES` and refresh the controller inbox
   filter before the first alert. Verify delivery and lookup on
   `hgl.notes.deploy.CONTROLLER` and denial of ordinary notes, other
   controllers, generic direct reads and stream sequence reads.
2. The controller registers `hgl-ai schedule add hub-deploy --every 5m`.
   Enable the unit only after the helper verification and a scratch refusal
   and rollback rehearsal. Check `hgl-ai --version` against landed main.
3. Check `HGL_MANAGEMENT/deploy` after each of the first three landings.
   Record landing and ready times, the version and heartbeat commits, unit
   starts, and completion of a concurrent turn and gate. Compare five
   overlapping and five separate Linux gates on one recipe and one Mac
   before and after. A five-minute readiness failure starts rollback.
4. On restart a pending alert is checked against the last stored alert
   for this controller. Missing proof leaves its ID in `unconfirmed`.
   This is the failed commit for an attempted deployment. A baseline or
   capacity fault has a separate ID and records its cause in `reason`.
   Check the controller's inbox and the recorded failure reason, then
   reconcile manually. The daemon never repeats an ambiguous send.
5. On `broken`, stop the deploy unit, inspect helper status, complete the
   recovery above and verify every daemon. Preserve the failure history.
   As admin, after checking the installed full commit, update the record
   at its observed revision to idle with that commit and no pending work
   before re-enabling the unit.
6. The deployer reserves 8 KiB of the 1 MiB record before new work for
   transaction state, alerts and broker headers. At capacity it saves
   `broken` and alerts the controller. Keep the unit off while reconciling
   unconfirmed alerts. Archive the record before clearing reconciled IDs
   or shortening failure descriptions. Preserve every failed commit and
   its cause. Use the typed reader for capacity stops. A legacy write can
   fill the entire 1 MiB without leaving room for a revision header.
   When the stop and its header would exceed that limit, the writer
   prefixes the record with `J` and packs the first 32 KiB of compact
   JSON into 512 blocks of 63 bytes. Each block represents 64 JSON
   bytes as base-224 digits offset by 32. The remaining JSON is unchanged.
   The reader also accepts earlier `P`, `C`, `U` and `broken_full` stops.

### Auto-land: owner setup

1. Create the dedicated service account named by `lander_user` in the install
   profile. Register its private mode-0700 home in the OS account database.
   Run agent seats and builders under other accounts. Install the reviewed `hgl-ai` binary at
   `/usr/local/bin/hgl-ai` and `packaging/hgl-approve-and-merge` at
   `/usr/local/libexec/hgl-approve-and-merge`, root-owned, mode 0755.
   Keep both installation paths and the helper's PATH writable only by root.
2. Give the lander a dedicated hub user with the `lander` role. This role adds
   writes to active `HGL_BUILD/recipe.*` and `HGL_BUILD/release.*`, and to
   review imports `HGL_BUILD/review-recipe.*`, to the
   existing landing permissions. Register it with
   `hgl-ai server user add LANDER_LABEL --role lander` on the hub and install
   its credential for the helper. Refresh the hub configuration before
   upgrading an existing landing helper.
   Install its trusted fleet
   configuration at `/etc/hgl-ai/landing.toml`, root-owned and readable by
   the lander. Keep its parent directory writable only by root. In
   `[github] repos`, list the repositories this helper may land. Match their
   gate, tier and review settings to the controller. Leave `landing_via_sudo`
   off in the helper's configuration.
3. For Forgejo, select the repository's profile in `[forge_install] profile`.
   Give it its ordinary token in `[github.profile_tokens]`. Set
   `[forge_install.credential]` to the dedicated lander's `user`, `role = "lander"`
   and private mode-0600 token `file`. Configure the staging mirror in
   `[forge_install.backup]`. A Forgejo-only helper needs no GitHub credentials.
   If the helper also raises pins, include the wrapper in the helper's allowlist
   and configure it for landing too. The helper checks both targets before merging.

   For GitHub, set the profile token or `[github] token_file` to a **fleet bot**
   token for ordinary calls. Create an empty root-owned `/etc/hgl-ai/gh-empty`
   for the privileged GitHub CLI's configuration.
   In the owner's GitHub developer settings, create a fine-grained PAT with
   **Only select repositories**, select the repositories the lander may land,
   and grant **Contents: read and write** and **Pull requests: read and write**.
   Provision it with the secret manager directly into the lander's private
   home, owned by the lander, mode 0600. Set `[github] merge_token_file` in the
   lander's config to the canonical
   absolute path. Every directory from the filesystem root must be owned by
   root or the lander, with group and other write disabled. The reader opens
   each component without following symlinks.
4. In the controller agent's configuration, set `[github] landing_via_sudo = true`
   and keep its ordinary bot credential. Use `visudo` to grant its OS login
   only the installed helper, running as the lander. Substitute the controller
   login and the profile's `lander_user` for the placeholders.

```sudoers
Cmnd_Alias HGL_LAND = /usr/local/libexec/hgl-approve-and-merge
Defaults!HGL_LAND env_reset, !setenv
controller-login ALL=(LANDER_USER) NOPASSWD: NOSETENV: HGL_LAND
```

`gh land` and `gh merge-if-clean` invoke the helper with the repository, PR
number, head and current main SHA. `build recipe import --review --repo R --pr N
--head SHA` from a seat credential invokes it as `--review-recipe R N SHA SEAT`
(hgl-ai#1550). With `--source-repo SOURCE`, the helper receives SOURCE as its final
argument (hgl-ai#1659). It checks SHA against open PR N in SOURCE (default R), reads
`recipes/R.toml` there at SHA, and stages a review revision as the lander. This uses
the source's `[forge]` profile and token in `landing.toml`. The helper takes its home from the OS account database and resets the
environment and working directory and authorizes the target against `[github] repos` in the root-owned
landing config. It checks the registered task and applies the repository's gate
under its landing lock. Any `[github.gate.<repo>]` table replaces the entire
built-in gate map. In the lander's `landing.toml`, the coordinator config and
the controller config, include an explicit table for every repository in use.
Set `train = true` for each train repository.

#### Review publisher visibility

For shared Notes intake the coordinator and lander need the same authoritative
public bindings. Use the server's existing user registry on the server account.
For separate accounts, registry saves also refresh a public view when a
server-owned `review-authority` directory exists under the server data directory.
Give readers search access through the parent directories and read access to
that view only. Keep the directories and file protected from reader writes.
The private registry and credentials keep their existing modes.
After enabling the directory on an existing server, run
`hgl-ai server user apply` on that server. A successful apply also repairs an
interrupted publication when no user changes are pending.

In each trusted client profile, `fleet.review_registry` names the absolute
path to the live `review-authority/hub-users.toml` file. Use the directory
across the account boundary so atomic replacements remain visible. A copied
file or a mount of a single inode can retain revoked keys. Registry writes
invalidate the view before updating the private file. A pending install
leaves it empty and revocations exclude affected users.

Register new reviewers with `hgl-ai seat add ... --review-config FILE`.
Repeat the option for each trusted verifier configuration you manage in that
command. If a registration fails, correct the reported problem and rerun the
same command to finish. For an existing reviewer use
`hgl-ai --config FILE seat register-review SEAT --host HOST` as the operator
who manages that verifier. The command records the placement in
`[fleet.bridge_hosts]` using the existing, unrevoked seat user named `HOST`.
Use an absolute `fleet.review_registry`, or set an explicit absolute
`paths.data_dir` for a verifier running a user-authenticated hub.
Use `hgl-ai server user add --role seat HOST` on the hub host when that
bridge user has yet to be issued.

Load the updated configuration in services that keep it open. `land check`
reads it on each invocation. The ordinary controller bridge also needs its
placement. A dedicated controller user qualifies when issued for that
controller seat. Older entries without a recorded seat and unbound operator
credentials supply no dedicated authority. For a distinct coordinator set
`fleet.review_coordinator_user` to its registered coordinator user name.

When the controller's bridge shares its configured host with another bridge,
the host's seat user is the other bridge's. Set `fleet.review_controller_user`
to the registered seat user that the controller's bridge signs as, in each
profile that verifies reviews. The controller seat then resolves only to that
user's key, plus a controller user issued for that seat. A missing, revoked or
duplicate user supplies no key. Other seats keep their placement. Leave it
unset when the controller's bridge signs as its host's user. Older binaries
refuse the field, so upgrade before adding it and remove it before a rollback.

Missing or ambiguous bindings block shared verification. Restricted intake
and existing reviewer keys retain their own checks.

For hgl-ai on Forgejo use the landing gate (`examples/forge-landing.toml`, gone with v2)
in all three configurations. Keep the train and coordinator landing off.
Follow the [lander service handover](#lander-service) for Land asks.
The recipe (`recipes/hgl-ai.toml`, gone with v2) supplies this FORGE-5 coverage.

| Required check | Builder verdicts | Recipe steps |
| --- | --- | --- |
| `lint` | Linux and macOS | `deployment-literals`, `structure`, `test-time`, `timer-loops`, `fmt`, `clippy` |
| `test (ubuntu-latest)` | Linux, plus macOS on supported steps | `test-workspace`, `test` with `HGL_AI_OOM_TESTS=1` on Linux, and path-selected integration steps |
| `web` | Linux and macOS | `web` checks types, tests and the checked-in build |
| Every path, including docs and workflows | Linux and macOS | `deployment-literals` and `structure` have no path filter |

Keep `verdicts_skip_paths` empty. Both verdicts must pass for the head on
current main under the active recipe before hosted checks become advisory.
The Linux `forge-reads-integration` step rehearses the gate, restart and
rollback on disposable services. It runs the caller with
`podman unshare unshare --setuid 1`. The recipe sets `HGL_AI_REQUIRE_TWO_UID=1`
so an unavailable caller fails the step. Check the Linux verdict log at the
landing head for `PASSED two-UID landing rehearsal`.
Also verify account separation and a missing receipt refusal through the
installed helper before switching protection.

Set `train_wait_minutes` in the same table to change the 20-minute limit
for a front car waiting on a merge-only Ready. With coordinator landing,
an idle seat from `github.implementor_pool` can handle a new front-car conflict
if the author is running another task. A timed-out car yields its place until
a fresh Ready passes readmission.

With `verdicts` set, the coordinator asks for those builds when a Ready arrives,
beside the review. Set `at_ready = false` in the same table to leave them to the
landing and `build gate`; the default is on.

Where configured, require the repository's builder verdicts at the PR head on
current `main`. On GitHub keep hosted checks running on PRs and `main`. Triage a failure
on `main` and fix forward. Revert only if the change is fundamentally wrong.

Give the lander access to the train state.
Run `hgl-ai doctor` from the train login to verify each repository's opt-in
through the installed helper. The helper rechecks the queued front under the lock.
The train logs the helper's diagnostics and exit status.
After manually landing a car with `hgl-ai gh land`,
run `hgl-ai gh train drop <repo> <pr>` so the train advances.

Automatic landings exclude PRs labelled `risk-high`, `hold`, or
`needs-native-check` by default. Configure `auto_land_block_labels` in the
repository's gate table in both the coordinator and lander. `risk-high` on the
PR or a linked issue always blocks auto-landing.
Dry runs use the agent's bot account locally.
During setup, verify from the agent login that the token file is unreadable
and that `sudo -l` grants only the intended landing command as this user.

The helper returns the reason for a gate deferral and releases the landing
lock. An unresolved review thread, pending required check or requested build returns
exit 3. Retry the same command after the condition clears. The new attempt
checks the current head, main and verdict. Once GitHub accepts a merge, the
helper polls its status within the remaining deadline and lease time.
Slow reads report their stage on stderr.
The delegated operation has an 18-minute ceiling (or a shorter positive
`gh land --timeout`). On timeout or SIGTERM it drains lease releases. The
client allows another 20 seconds for startup and cleanup, then sends TERM to
sudo and allows ten seconds before KILL.

After a hard kill, run `hgl-ai gh release-stale-land <repo> --dry-run` from
the landing client. Omit `--dry-run` to release. A train lease is checked on the client installation; a delegated landing lease
is checked by the updated installed helper. Recovery requires the recorded
host identity, a missing local PID, and the lease's observed revision. Older
leases without an installation identity expire normally. Run `hgl-ai init`
on the hub after upgrading to apply the five-minute lease expiry.

For each repository, merge an agent-authored PR adding `.github/CODEOWNERS`
on `main` with a catch-all `* @<owner>` entry. Add the repository to the
lander PAT and `[github] repos` in `landing.toml`. For the specification and
Core, deploy the owner-bar gate to the controller, coordinator and lander.
Add the repositories to `[github] repos` on the controller and coordinator as
well. Merge these settings into all three configurations before starting the
[train timers](#landing-train-timer).

```toml
[github]
spec_repos = ["hgl_spec", "hgl_core"]

[github.gate.hgl_spec]
owner_bar = true
review_receipt = true
train = true
checks = []
verdicts = []

[github.gate.hgl_core]
owner_bar = true
signoff_paths = ["spec/", "hgl/"]
review_receipt = true
train = true
checks = []
verdicts = []

[github.gate.hgl_std]
owner_bar = false
review_receipt = true
train = true
checks = []
verdicts = []
```

Keep any additional entries in `spec_repos`. The default owner-question label
is `needs-owner`. Create it in each owner-bar repository, or set
`owner_question_labels` to the labels used there. The controller routes the
independent review for the specification and Core to Astra high, falling back
to Carbon high under ROLE-11. Both repositories need architect sign-off or
owner approval, and every associated owner question must be cleared.

Before the first helper landing, install `gated_main` with code-owner and
last-push approval and no required hosted checks, disable `merge_by_admin`,
and install the [train timers](#landing-train-timer). The owner can install `gated_main`
with the following script. Apply the same payload to each repository and
enable merge commits in its GitHub settings.

```sh
set -eu
owner=${1:?owner login required}
repo=${2:?repository name required}
gh api --method POST "repos/$owner/$repo/rulesets" --input - <<'JSON'
{
  "name": "gated_main",
  "target": "branch",
  "enforcement": "active",
  "bypass_actors": [],
  "conditions": {"ref_name": {"include": ["refs/heads/main"], "exclude": []}},
  "rules": [
    {"type": "pull_request", "parameters": {
      "required_approving_review_count": 1, "dismiss_stale_reviews_on_push": true,
      "require_code_owner_review": true, "require_last_push_approval": true,
      "require_extra_approval_for_unattributed_changes": true,
      "required_review_thread_resolution": false, "allowed_merge_methods": ["merge"]
    }}
  ]
}
JSON
```

The specification, Core and standard library require an independent review
receipt, with no named checks or local build verdicts. The gate still judges
hosted checks that run. See the [gate tables](design.md#3-configuration) for
the other repositories.

Keep `protect_main` active for deletion and force-push protection and strict
up-to-date checks disabled.

The owner is the single code owner. Only the owner's approval satisfies the
code-owner requirement; the lander supplies that approval at the exact head.
With no bypass actors, a PR authored or last pushed by the owner cannot obtain
the required code-owner approval, so agents author and push PRs.

After applying the ruleset, use a test PR to verify that a non-owner approval
leaves code-owner review pending and the lander's approval at the current head
satisfies it. GitHub requires approval from someone other than the last pusher.
Verify that a new bot push requires fresh approval, including when the old head
received its approval after the push. On the first merged PR, verify the
approval's `commit_id`, the PR's `merged_by.login` and the merge commit.

During the intake cutover, deploy and verify the coordinator's triage delivery
before disabling the interim `hgl-intakewatch` timer.

For an existing `hgl-buildwatch` user timer, upgrade the CLI and set
`github.note_authors` in the timer's configuration to the fleet logins
allowed to post Ready comments (the owner already counts). The timer needs
read access to repository contents, pull requests and issue comments.
Install the filtered sender in place of the script its service runs:

```sh
install -m 0755 packaging/hgl-buildwatch "$HOME/.local/bin/hgl-buildwatch"
```

The next tick imports the old watermark. A fresh install starts with the
already finished runs marked seen. Later ticks batch failed and not-run builds
from clean main or an open PR's current head built after Ready. Dirty and
pre-Ready author builds stay with the author. The cursor is on the hub.

The server user's own commands run with `sudo -u hgl-ai env HOME=/var/lib/hgl-ai
hgl-ai ...` (`server user add`, `doctor`).

### Lander service

**First handover only — hgl-ai (#2153).** The operator retains responsibility
through acceptance. Keep every switch off during preparation. These checks
use landed L1 (#2253). Confirm them against reviewed L2 (#2281) before
enablement. Owner-authored merges, tags and publication stay with the owner.
The restricted `sudo` helper remains an exception path after an exclusive
handoff. Never run it alongside the service. The controller needs no new
credential or grant.

**Owner-authored work (#2322, q-4385a650).** Keep both Forge allowlists
lander-only. The owner alone requests these merges. The commands below
require the console NKey on the role-restricted hub and the same served
repository route and gates as the lander. Keep the switch off pending
#2153. Exercise this procedure in isolation before cutover. Verify the
updated hub grants first. Only the console may write `ownland.REPO.PR`
in hub state. Only the coordinator may write the author ledgers.

1. Identify the actual task issue in the repository, the contributor seat
   and family, the current PR head and main, and the tree from merging
   head onto main. Use the owner's handle for `BY`. Register with
   `hgl-ai land owner register REPO PR HEAD MAIN TREE --task ISSUE --author SEAT --family FAMILY --by BY`.
   Save the returned Notes sequence as `REG`. The coordinator verifies the
   owner PR and task and adds attribution to both author ledgers. Check
   `authors.REPO.PR` and `authors.REPO.ISSUE` before requesting execution.
2. Obtain fresh review at that head and main, applicable sign-off, and
   protected Linux and macOS passes for this PR, pair, tree and current
   recipe. Ordinary Land still refuses the owner. Registration alone does
   nothing to either Git repository.
3. Only the owner runs
   `hgl-ai land owner request REG REPO PR HEAD MAIN TREE --task ISSUE --author SEAT --family FAMILY --by BY`.
   Save the request sequence. Both messages travel on the console-only
   `hgl.notes.owner.lander` subject. Check the lander's
   `controller.runbook.lander.ask.STREAM.SEQ` record for the registration,
   target, writer and outcome. A sequence confirms publication only.
   The service takes the usual repository lease and rechecks protection
   before pushing. Verify both mains, hub main, ledger and notifications.
4. Use `withdraw` in place of `request` with identical arguments to cancel
   outstanding authority. A new registration supersedes the old one.
   Both commands change the registration generation before publishing
   their Notes message. This stops pending attribution writes and leaves
   committed history intact. If publication fails, check the generation
   and register again before requesting a landing.
   Register again after a refusal or changed target. These requests are
   outside the operator's `land pending` queue. The stopped-runner check
   covers them and the normal recovery journal, including after withdrawal.

**Reviewed bootstrap.** After L2 lands, the authorized operator records
the following on #2148. Keep secrets and private paths out of the record.

1. Verify the root-owned helper and `/usr/local/bin/hgl-ai` against the landed
   build's artifact digest and full `HGL_AI_BUILD_COMMIT`. Check the version
   prefix too. Verify the dedicated `lander_user`, private home and restricted
   `landing.toml` from [owner setup](#auto-land-owner-setup). Set `hub.token_file`
   to the private `lander` NKey file. Check the public key against the
   hub registry. Configure the actual Forgejo profile, distinct ordinary
   service read token, non-admin lander credential and remote backup mirror.
2. Review `hgl-ai server install --print-root-steps`. Apply the reviewed
   system install, reload the generated grants and verify the hub accepted
   them. Confirm admin `hgl-ai init` applied per-message TTL support to
   `HGL_STATE`. Check the hub account audit, including lander-only writes and
   coordinator reads for `controller.runbook.lander.>`. A declared credential
   role alone cannot prove live grants. From the intended hub inventory
   record the creation times in Unix nanoseconds of the locks, state and
   Notes streams. Record SHA-256 of the configured broker URL and each
   role's public NKey (exact strings without a trailing newline).
3. The Linux system install creates `hgl-ai-lander.service` only with the
   landing configuration. It preserves an existing unit and leaves activation
   to the operator. Inspect `systemctl cat hgl-ai-lander.service`, including
   overrides. Require the reviewed executable and configuration, installed
   account, no hub credential override and `Restart=on-failure`. Verify
   disabled and inactive before the first switch.

On Linux, `server stop` stops the installed lander before the hub.
`server start` leaves lander startup to the operator. Both `server uninstall`
and `server uninstall --purge` disable, stop and remove the lander unit
before removing the hub. Complete the handback below before uninstalling.

**Exclusive switch.** Stop new asks. Reconcile or withdraw open asks and
finish outstanding journals and notifications under the sole current runner.
Save fresh `hgl-ai --json land pending` output showing no hgl-ai asks on
#2148. Check the same controller identity in each configuration. Disable the operator's
`forge-land.sh` path for hgl-ai and verify it has drained **before** switching
the repository on. The script takes no service lease. With **all runners
stopped** (including the unit, train, timers and coordinator landing) and the
switch still off, run the following as the lander and save the result on #2148.

```sh
hgl-ai --config /etc/hgl-ai/landing.toml doctor --landing-released hgl-ai
```

Keep hgl-ai listed in `github.repos`. Compare the installed user, private
lander key fingerprint, broker fingerprint and all three stream identities
to the recorded baseline in both directions. Require `lock.land.hgl-ai`
absent in `HGL_LOCKS`, no retained `landing.hgl-ai.<pr>` and no ask with
`active`, `owed` or `repair_move` set for hgl-ai. The doctor also requires
no open ask in retained Notes, even if `land pending` filters out a moved
or closed head. Reconcile or explicitly withdraw such asks by their original
sequence and head. Any mismatch, failed read or invalid service record
blocks handover.

**Interrupted dispatch.** A free lease, empty queue, withdrawal or missing
stage cannot rule out an accepted push. Preserve the PR journal (including
`closed_stage`), ask and `primary_merge` evidence. A stop for a submitted
push must match the issuing store and revision in `submission_id`. A lost
reply or reused revision proves nothing. Keep the script off for service
recovery under exclusive control. Follow the [landing protocol](protocol.md)
and repeat the stopped-runner check. Never clear records to pass it.

Set `lander_serves = true` only in `[github.gate.hgl-ai]`, with `train` and
`coordinator_lands` false. List hgl-ai in `github.repos`. Stop this single-repo
exercise if hgl-ai is a pin source for another repository. Pin sync can
also land a wrapper PR. Before any later source opt-in, complete exclusive
handover of its `github.wrapper` first. The wrapper needs its own listing,
service opt-in, primary and mirror checks and verified protection. Keep it
served until every served source that can update it has been handed back.

Match the complete gate map across the landing, controller, coordinator and
authorized protection check configurations. Reload affected readers. Run the
following read-only checks with the reviewed binary and each role's actual
configuration.
Stop on any failure or differing served list, target hash (API, owner,
repository and Git push URL), lander identity, build commit or gate digest.
Compare the repository ID returned to the administrator and to the lander.
Both must read the expected `full_name` and the exact configured HTTP(S)
`clone_url` from the working forge's repository API. The service repeats
this check on its loaded settings before processing asks.

| Check | Required evidence |
| --- | --- |
| `doctor --landing protection` as the existing Forge administrator | GET main protection on the working forge for each served repository. Push and both allowlist switches on, push users exactly the configured lander and that repository's `push_users`, merge users exactly the lander, both team lists empty, deploy-key pushes off and administrators bound. |
| `doctor --landing preflight` as the installed lander | Fixed landing config, lander hub role and heartbeat key readable, authenticated distinct non-admin Forge identities, profile reads main, isolated landing Git workspace reads mirror `refs/heads/main` without global or system Git config or credential helpers. Compare those SHAs with forge main. |
| `doctor --landing lander` as the installed lander | Repeat preflight and require active system unit under that account, matching MainPID, InvocationID and full running commit, no heartbeat errors, `last_round` age 0–120 seconds and matching gate digest, loaded targets and staging mirror routes. |
| `doctor --landing coord` as the running coordinator with its own hub key | Same fresh heartbeat and running commit, SHA-256 of the full JSON gate map matches `gate_digest`, no competing runner in the served tables. |

The #2153 inventory has **both the lander and owner** in both user lists.
This fails the protection check. Resolve the owner entry on #2153 before
starting. Do not use `--fix`, change protection or give the service an admin
token. The lander cannot read the protection API. The administrator's check
is a separate cutover prerequisite. An operator SSH result cannot establish
lander access. Run the lander checks through the authorized host procedure
with the unit's environment. No general account command grant is assumed.

**Runtime evidence on #2148.** L1 requires an enabled repository. Keep the
queue empty and all asks paused through these checks.

1. After protection and preflight pass, confirm no unfinished work. Save the
   preflight's HGL_STATE store identity and prior revision and UTC write time
   for `controller.runbook.lander.heartbeat`, or its confirmed absence in
   that store. Stop on a read error.
2. Start the unit without enabling it at boot. Save the `ExecStartPre`
   journal evidence from the actual service user. Record the UTC process
   start, active PID and invocation from `systemctl show hgl-ai-lander.service`
   (`ExecMainStartTimestamp`, `MainPID` and `InvocationID`).
3. Require both `doctor --landing lander` and `doctor --landing coord` to
   pass on a fresh heartbeat **published after that start**. Both doctors
   check that the hub write and `last_round` are each 0–120 seconds old.
   Compare each role's key and broker fingerprints and the three stream
   identities with the baseline. Require the same new revision in both outputs
   (higher than any prior revision), both times after start and matching
   `MainPID` and `InvocationID`. Verify the heartbeat's `targets` map covers
   exactly the intended served set with the checked Git routes. The lander
   doctor compares the heartbeat's `mirrors` map with the SHA-256 of each
   exact mirror URL it probed. A route change requires restart and new
   evidence even when both mirrors have identical main. If the revision
   changes between checks, capture a consistent pair again. Recheck that
   start, PID and invocation are unchanged. Save both outputs with the agreed full commit
   and gate digest. A restart invalidates this evidence. Keep fixture and
   ordinary traffic paused until the checks pass.

**Per-ask evidence on #2148.** Record the refusal fixture and each eligible
landing separately. From the authenticated Notes entry and, while open,
`hgl-ai --json land pending`, bind `controller.runbook.lander.ask.<stream>.<seq>`
and its contents to the exact Notes stream incarnation, sequence, repository,
PR and full head. Save `first_check`, `last_check`, base, tree, state, reason
and before/after evidence for each ask. The heartbeat proves only service
health.

1. Use a fresh open, non-owner hgl-ai fixture with no clean receipt,
   review carry or saved Sol approval. Keep review intake paused for it. Confirm
   `land check` item 2 fails or is missing. For this authorized negative
   rehearsal alone, send an authenticated `Land: hgl-ai#PR head SHA` note to
   `operator` with valid protected `Builds:` citations. Never weaken a gate.
   Require `controller.runbook.lander.ask.<stream>.<seq>` to report `refused`
   for the missing receipt and one reason note across a recheck. Record
   `refused_since` for this episode. It survives rechecks, reason changes
   and restarts. A new episode or reissued ask starts its own clock. For
   legacy records wait for a confirmed recheck. Expect one notice per
   distinct refusal reason per ask. Require no landing writes.
   Compare PR state and comments,
   main and staging refs on both hosts, hub main, landing journal, active
   recipe, pins, `landed.log` and landed notifications with the baseline.
   Withdraw the exact ask and verify it left `land pending` before proceeding.

   Fixture body for the controller's authenticated `note` to `operator`,
   substituting the actual identifiers. Address the envelope to hgl-ai and
   the PR number with the same full head. Record the returned sequence.

   ```text
   Land: hgl-ai#PR head SHA
   Builds: linux LINUX_ID, macos MACOS_ID
   #2153 refusal fixture. Missing clean receipt. Operator runner disabled.
   ```

   Withdraw with `Land update: hgl-ai#PR head SHA. Land ask SEQ is withdrawn.`
   A publication refusal alone does not prove the service refused the ask.

2. Use one eligible PR. Capture exact-head receipts, applicable sign-off,
   current forge base, merge tree, active recipe revision and protected Linux
   and macOS verdict IDs. Require `hgl-ai land check hgl-ai PR HEAD` exit 0
   and `hgl-ai land verify-builds hgl-ai PR HEAD BUILD...`. Send the normal
   authenticated ask. Verify its `landed` result, merged head and tree,
   identical forge, hub and mirror main SHA, completed journal, recipe and
   pins, and no open ask. After another round require one ledger entry and
   one landed notification per intended recipient. Count the task broadcast
   separately from review cleanup when the PR and task numbers differ.
   Retain the per-ask evidence for L3 (#2154).
3. **Rollback drill.** Pause asks for all served repositories. Reconcile
   or withdraw open asks and drain partial work and notifications under
   the sole service runner. Save fresh `hgl-ai --json land pending` output
   showing an empty queue for these repositories. Switch hgl-ai off in
   every copy and stop the unit **even if other repositories remain**.
   Verify inactive, no old process and all other runners stopped. Disable
   the unit at boot if this was the last repository. Save a fresh
   `doctor --landing-released hgl-ai` result on #2148 with the same lander
   configuration, identity and hub checks as above. Require lease release
   and no outstanding asks or recovery work before proceeding. The release
   check also refuses a wrapper still reachable by a served pin source.

   Reload the affected readers. If other repositories remain, repeat
   protection and preflight for the reduced set, start the unit and repeat
   both runtime checks in the empty queue window. Require a new invocation
   with exactly the remaining targets, excluding hgl-ai, and the new gate
   digest. Only then resume and verify the operator runner for hgl-ai.
   Repeat the exclusive switch before enabling the accepted unit at boot.
4. Exercise 24 hours with owner and operator disconnected. Record a normal
   landing, a refused or failed action and its recovery or alert, controller
   deployment of the landed commit, service health and the reviewed Mac
   config, drain, idle restart and resume (#2036). Keep L4 early asks
   (#2156) blocked through live acceptance and a day of service landings.
   Repeat the handover separately for any later repository.

### Landing train timer

Linux. A systemd user timer per repository with a train, so landing runs
without an operator. Run it as the account the sudoers rule above allows
(`controller-login`), with `[github.gate.<repo>] train = true` in its
configuration and `gh` and `git` on its `PATH`:

```sh
hgl-ai client train install --token-file <bot-token-file> --linger
```

It writes `~/.config/systemd/user/hgl-ai-train@.service` and
`hgl-ai-train@.timer` (replacing hand-made ones) and enables
`hgl-ai-train@<repo>.timer` for each repository in `[github] repos` with
`train = true` in its gate table. Timers enabled by hand for those repositories
are kept as they are; one for a repository without `train = true` is disabled. Each runs
`hgl-ai gh train <repo>` 3 minutes after the last step ended. `--dry-run`
previews; rerun after changing the repositories or moving a program. Change a
unit with `systemctl --user edit`, which a reinstall keeps. The lander's
configuration enables the same trains (above).

**Identity.** The train's merges, pushes and comments must be the **fleet
bot's**: the owner approves, and `gated_main` refuses the last pusher's
approval. The install refuses a token that signs in as `[github] owner`.

- With `[github] token_file`, the train uses that token.
- Otherwise `--token-file` (mode 0600) is copied into
  `~/.config/hgl-ai/train-gh.env` (`GH_TOKEN=...`, mode 0600), which the service
  loads; Git pushes use it too. A rerun without the flag keeps the file; pass the
  flag again to rotate.

**One runner per repository.** No timer is installed for a repository with
`coordinator_lands` (the coordinator advances its train). Overlapping passes
are refused by the repository's landing lock (exit 3). Do not also run a script
or a second host's timer.

**Order** is the state key `train.order.<repo>` (`hgl-ai gh train order`). PRs
inside an integration PR carry `hold`.

| `gh train` exit | Meaning | Unit result |
| --- | --- | --- |
| 0 | the pass finished; its lines may show cars waiting | success |
| 1 | a car is blocked, or the step failed | success (`doctor` warns) |
| 3 | waiting or deferred: gate, hold or lock | success |
| 10 | hub unreachable | failed |
| other, timeout (25 min) | usage error or killed | failed |

Logs: `journalctl --user -u hgl-ai-train@<repo>.service`. `doctor`, run as this
account, checks that each timer is active, the last run's result and the train's
GitHub login (not the owner; listed in `note_authors` when that is set). It
reports a timer beside `coordinator_lands`, and another host's pass while that
holds the lock; a second runner idle at that moment is not seen.

Remove with `hgl-ai client train uninstall` (`--purge` also removes
`train-gh.env`); `client uninstall` removes the timers too.

### Slack Q&A, design and status

Use the existing Slack app with Socket Mode, `chat:write`, `groups:history`,
`app_mentions:read`, and the `message.groups` and `app_mention` bot events.
Do not grant `channels:history`, `im:history`, or `mpim:history`; the adapter
requires private channel history only. Reinstall the app after changing scopes.
Enable `settings.interactivity.is_enabled` in the
app manifest for the answer and Close buttons. Socket Mode delivers their callbacks
over the outbound connection. Install it in the workspace and invite it to the
private `#hgl-qa` channel. In the server user's configuration add the workspace,
channel and owner member IDs, and use the owner's console handle:

```toml
[slack]
team = "T12345678"
channel = "C12345678"
user = "U12345678"
handle = "Owner Handle"
api_base = "https://slack.com/api"
permalink_origins = [".slack.com"]   # trusted workspace link hosts; empty: no links
```

In the app settings, generate an app-level token with `connections:write` under
**Basic Information** and copy the installed bot token from **OAuth &
Permissions**. Run `hgl-ai server install --slack --keep-token --print-root-steps`
and review the printed script before running it. Paste the tokens at its
no-echo prompts. The script writes `slack-app.token` and `slack-bot.token` under
the server user's `~/.config/hgl-ai/`, both mode 0600. Enter keeps a token file
already in place. With `--keep-token`, only missing Slack tokens are prompted for.
A plain server reinstall retains the Slack service once enabled.

The script provisions the Slack hub user and starts `hgl-ai-slack` as the server
user alongside the console. The adapter opens outbound HTTPS and WebSocket
connections. `server status` shows its service state and log location. `doctor`
reports a recorded startup error and its fix. After upgrading an existing Slack
install, rerun `hgl-ai server install --slack --keep-token --print-root-steps` and
apply the reviewed root steps to refresh hub permissions and restart the services.

For design conversations, invite the app to private `#hgl-design`, set
`design_channel = "C12345680"` under `[slack]`, and restart the adapter.
Use a different ID for each channel. At startup the adapter checks access to
the design channel and records any error for `hgl-ai doctor`. Mention the app
to open a thread with the architect.

For hourly status digests, invite the Q&A bot to a separate private channel
such as `#hgl-status`. Add its ID to the server user's existing `[slack]`
section.

```toml
status_channel = "C12345679"
```

Apply the steps printed by `hgl-ai server install --slack --keep-token --print-root-steps`
to refresh hub permissions and restart the console and adapter. Both channels
use the same app scopes and tokens. Run `hgl-ai doctor` as the server user to
check whether `status_channel` is set. Leaving it unset disables hourly digests.

The console's Status page and telemetry's Status reports tab render report
Markdown. Slack displays reports in native Markdown blocks and links each
preview to the full report in the console.

### Upgrading the binary: daemons restart themselves

Every daemon (bridge, coordinator, console, Slack adapter, builder) checks every 30
seconds whether the path its service starts (`argv[0]`, through symlinks, such as
Homebrew's `opt/hgl-ai`) names a new file: a new inode, size or modification time,
seen at two checks in a row. It then finishes or hands off its running work and
exits 75. systemd (`Restart=on-failure`) and launchd (`KeepAlive`, `SuccessfulExit`
false) both restart a job that exits non-zero, so the new binary starts with no root
step and no unit change (hgl-ai#1136).

- Bridge: a Linux user slot starts the other slot with its own unit and drop-ins, as
  `client install` does, and drains on the SIGHUP that follows; it exits 0. Any other
  bridge, or a slot whose standby cannot start, drains as on SIGHUP and exits 75.
  Screen and precheck bridges finish their running work and exit 75.
- Builder: a Linux user unit starts the other unit with its own unit and drop-ins and
  hands over on the SIGHUP that follows (Builder handover (Linux)); it exits 0. Any
  other builder (a macOS daemon, whose account cannot start the other one), or a unit
  whose standby cannot start, takes no new job, lets running jobs finish and publish,
  and exits 75. SIGTERM still cancels them.
- Coordinator: the round or check in progress finishes; then it exits.
- Console: takes no new connection; requests in flight get 30 seconds, then the
  queued state is written to the hub.
- Slack adapter: the delivery or owner action in progress is acknowledged. A message
  taken but not started is redelivered to the next process.

`systemctl stop` or `launchctl bootout` during the drain stops the daemon as before.
The service manager's restart step is no longer needed after an upgrade.

### Upgrading an install from before hgl-ai#63

Its units append to `<data_dir>/logs/*.log` in the server user's home, opened by
root; `doctor` (`service <name> log`) and `server status` report it. Rerun
`hgl-ai server install` as yourself (the earlier address, host and console are
kept). Its root steps reinstall the units, then `systemctl daemon-reload` and
`restart` on Linux. On macOS it first makes `/Library/Logs/hgl-ai`, then for each
loaded daemon runs `launchctl bootout`, `bootstrap` and `kickstart`. The old logs stay
in `<data_dir>/logs`; the server user may delete them (`sudo -u hgl-ai rm -r
/var/lib/hgl-ai/.local/share/hgl-ai/logs`).

## Hub users

Before upgrading landing clients, refresh the hub permissions for
`HGL_BUILD/landing.>`. Upgrade all landing clients before resuming releases.
Older clients do not advance the release write fence.

Every client has its own NKey user (OWN-5). `<data_dir>/hub-users.toml` lists
names, roles and public keys; a credential (`user`, `role`, `seed`, mode 0600) is
written once to `~/.config/hgl-ai/hub-users/<name>.cred` (the server user's home in
a system install: run `server user` there as `sudo -u hgl-ai env HOME=/var/lib/hgl-ai
hgl-ai server user ...`).

| Role | May publish |
| --- | --- |
| `seat` | `hgl.notes.<seat>`, `hgl.console.>`, `hgl.turns.record.>`, `HGL_STATE`, `HGL_HOSTS`, `HGL_TREES`, `HGL_LOCKS`, `HGL_ENDED`, `HGL_SCREEN/intake.>`, `HGL_BUILD/run.*`, `HGL_BUILD/landing.*`, `HGL_USAGE`, `hgl.usage.>`; never `hgl.owner.>`, `hgl.notes.owner.>`, `HGL_THREADS`, recipes (`HGL_BUILD/recipe.*`), verdicts (`HGL_STATE/verdict.*`, `HGL_VERDICTS`), stream changes |
| `lander` | a seat's, the active `HGL_BUILD/recipe.*` and `release.*`, review imports `HGL_BUILD/review-recipe.*`, release records `HGL_BUILD/release-back.*` and `release-back-epoch.*`, and the controller's runbook |
| `forge-adaptor` | `hgl.events.issue`, `hgl.events.comment`, `hgl.events.review`, `hgl.events.push`, `hgl.events.pull-request` and `hgl.events.merged` |
| `controller` | a seat's, the review imports `HGL_BUILD/review-recipe.*`, the capability table `HGL_CAPS` and ordered task plans; never the active `recipe.*`, release decisions or the runbook. Publishes `hgl.host.*.order` and reads `HGL_MANAGEMENT` by key on the role-account layout. Reads `HGL_TURNS`. |
| `review-recipe` | `HGL_BUILD/review-recipe.*` on the role-account layout, for supervised macOS bridges |
| `coord` | a seat's, `HGL_METRICS`, `HGL_PRECHECK/counter.>`, judgement requests in `HGL_PRECHECK_REQUESTS`, and `hgl.notes.build-recovery.*`. Reads `HGL_TURNS` and reads `HGL_MANAGEMENT` by key on the role-account layout. Cannot publish host orders. |
| `host-restart` | Publishes `hgl.host.*.restart` and reads `HGL_MANAGEMENT` by key on the role-account layout. No seat rights. |
| `host` | LABEL-host has `HGL_ORDERS/host-LABEL` and writes `HGL_MANAGEMENT/host.LABEL` and `host.LABEL.result.ID`. The separate deploy_CONTROLLER has only the hub-deploy tick feed, deploy record, heartbeat reads and notes to CONTROLLER. Both have private inboxes and canary reads. |
| `builder` | a seat's, the local build verdicts `HGL_STATE/verdict.*` and `HGL_VERDICTS` (BUILD-15), `hgl.notes.builder.*`, and `HGL_BUILD/completion.>`; a builder starts only as this role (BUILD-16) |
| `console` | `hgl.owner.thread.<id>`, `hgl.owner.digest.<team>.<channel>`, `hgl.notes.owner.<seat>`, `tick` notes, `HGL_THREADS`, `HGL_BUILD/run.*` (build cancellation), `decisions.log`, the capability table `HGL_CAPS` and ordered task plans. Reads `HGL_TURNS`, and `HGL_SCREEN/rule.>` by key (no log or intake record, no stream info, no consumer; writes none). |
| `slack` | `hgl.owner.thread.<id>.slack.<team>.<channel>.<source>`, `HGL_SLACK`, and `HGL_STATE/slack.startup` |
| `screen` | publishes `hgl.notes.screen.<seat>`; reads and writes `HGL_SCREEN/log.>`; pulls and acknowledges `inbox-screen`; reads `HGL_STATE`, `HGL_TREES`, `HGL_SCREEN/rule.>` and `HGL_PRECHECK` rules and counters |
| `screen-rules` | reads and writes `HGL_SCREEN/rule.>` and `HGL_STATE/decisions.log`; lists and reads `HGL_SCREEN/log.>` and `intake.>`; gets one `HGL_THREADS` record by key (no listing) |
| `precheck-rules` | reads and writes `HGL_PRECHECK/rules` only |
| `precheck` | lists and reads `HGL_PRECHECK_REQUESTS` and creates claims and replies in `HGL_PRECHECK_RUNS` |
| `controller-bridge` | reads and writes `HGL_STATE/inbox.release.>` only (durable, signed release decisions and pending termination notices for headless controller seats) |
| `viewer` | nothing by subject (replies are not enforced until hgl-ai#141): reads and watches `HGL_HOSTS`, `HGL_METRICS`, `HGL_BUILD`, `HGL_USAGE`, and of `HGL_STATE` only `prs`, `backlog`, `landed.log`, `tasks`, `mode`, `hold`, `power`, `dispatch.idle` and the one-token `train.*` (each repository's train state; the console's page, docs/owner.md §3); consumers only in the filtered create form; subscribes to `_INBOX_VIEWER.>` only; no other stream or bucket, no consumer delete (docs/design.md §9) |
| `admin` | everything (`hgl-ai init`, `server install`, `build recipe import`) |

On an existing role-account hub, register each host with
`hgl-ai server user add LABEL-host --role host`. Run `hgl-ai init` as admin
on the hub to provision the filtered consumers. Adding a user preserves the
layout. Account cutover is separate (#147). A shared token or single account
disables orders and the agent reports the reason in its record.

Issue the operator a separate credential with
`hgl-ai server user add NAME --role host-restart`. Run the host agent under
a dedicated OS account with its own configuration, data directory and
credential. Bootstrap supplies two lists of public NKeys in `[host_keys]`.
The `install` list authorizes controller signatures for install and rollback
on `hgl.host.LABEL.order`. The `restart` list authorizes operator signatures
for restart on `hgl.host.LABEL.restart`. The agent rejects a key listed in
both. Keep the coordinator service's key off both lists.

The signature covers the destination, verb, operation ID and arguments.
Restart times are Unix seconds. IDs are 1–96 ASCII letters, digits, hyphens
or underscores. Keep the local journal across upgrades to reject repeats.

`hgl-ai host probe` connects without taking an order. `hgl-ai host run`
requires the fixed helper (#2043). Its `status` JSON gives `installed`,
`previous` and the `bridge` and `builder` observations (null when absent).
Each observation gives `running_version`, `pid`, UTC `started_at` in protocol
format, `ready` and optional `work` IDs. A daemon still running the old
version can drain without a time limit. A missing or unready daemon after
activation triggers rollback after two minutes. A restart fails if its
replacement is still absent or unready after two minutes. The restart
receipt starts with SIGTERM or SIGKILL followed by the new PID.

`doctor --local` limits power and builder tool checks to this host and
skips fleet recipe drift and release preflight. The host agent's credential
does not read fleet host or build records. Plain `doctor` retains fleet checks.

The operator provisions the Forgejo publisher with
`hgl-ai server user add forge-adaptor --role forge-adaptor`. Give its private
credential file to the adaptor service. The lander keeps its `merged` grant during rollout.
The adaptor's Forgejo profile token reads reviews and repository activity with `read:repository`
and PR push timeline records with `read:issue`.

Refresh the hub's role grants with `hgl-ai server install` before registering
ordered tasks or switching on their responder on an existing hub. The controller, the
console and the coordinator (its responder, hgl-ai#1466) write `HGL_STATE/sequence.>`.
Whole-bucket `HGL_STATE` readers can read the sequence keys in either NKey layout.

The `lander`, `controller` and `admin` roles can write review recipes directly.
A supervised macOS bridge can publish a seat's verified review import with a
dedicated `review-recipe` credential on a role-account hub. Active recipes
(`recipe.*`) require the lander or admin credential.

The scheduled release-back watcher uses its own `lander` hub user. Installation,
App provisioning and schedule activation are the operator's steps.
[Scheduled release back](release-back-install.md)

#### Controller and operator accounts

Keep credentials only in the recipient's default hgl-ai config directory,
mode 0600. Run other seats as another OS user. File permissions provide
isolation. The account check detects installation mistakes.

| Credential | Permitted seat rows |
| --- | --- |
| Operator's `controller` without a seat line | None |
| Controller's `controller.cred` with a seat line | None or just that seat, role controller, with the same name in `[github] controller` |
| Operator's `host-restart` | None |

Every credential must allow the rows in both the default config and the
file in use. The check looks for role and seat lines in the account's config
directory, both configs' `[hub] token_file` and `HGL_AI_HUB_CREDENTIAL`.
Files elsewhere are invisible unless named there. Startup and local seat
addition refuse a violation. The screen and precheck services also need
accounts without these credentials, even when there are no seat rows.
An invalid reload leaves the serving seats unchanged. `doctor` also reports
credentials without a role as unknown.

Before installing the credential, run
`hgl-ai config check FILE --credential-role controller --seat S` as the
recipient. Omit `--seat S` for the operator. Use
`--credential-role host-restart` for the restart key. Issue the controller's
credential with `hgl-ai server user add NAME --role controller --seat S`.
Repeat `--seat S` on `--rotate`. Other roles refuse `--seat`.

Leave `HGL_AI_HUB_CREDENTIAL` unset for the bridge and ordinary turns.
They use `[hub] token_file` of role `seat`. Fleet writers use the explicit
variable first, otherwise exactly one credential beside the active config
with role `controller` (upgrade, settings, SDK and remote seat changes) or
`host-restart` (forced restart). Reads use the ordinary credential.

**Moving a headless controller** (#2054, operator setup)

1. Remove only the controller seat row from the shared config. Wait for
   the turn to end and the hub's `seat.<name>` lease to clear.
2. Prepare a separate OS account, data directory, login profiles, fallbacks
   and bridge. Keep the host label. Copy the seat row and `[controller]`
   table. Check the config, issue a seat credential and a bound controller
   credential. Copy the **current** release credential to the new account
   at `[controller] credential_file`. Both bridges can now verify pending
   decisions. The lease fences writes.
3. Start the new bridge. Check one lease, one settlement of a pending
   decision and a note in, turn and note out. Run `doctor` in both accounts.
4. To back out before cleanup, stop the new bridge, delete its copy of the
   release credential and restore the old seat row. Retry from step 1.
5. To finish, remove the old table and release credential and run
   `hgl-ai bridge handover` in the shared account. Rotate with
   `hgl-ai server user add NAME --role controller-bridge --rotate`. Immediately
   install the new credential and its adjacent `.previous` file only in the
   new account and hand over that bridge. Until then handled deliveries wait.
   Destroy old credential copies. Check one settlement with the new key, no
   unauthenticated release warning, hub refusal of the old key and file
   unreadability from the shared account. Returning requires a new setup.

Release rotation requires server issuance and refuses `--nkey`. The server
stages the replacement privately and records the old public key with the
registry change. If interrupted, run `hgl-ai server user apply` before
copying either file. It finishes a pending rotation with the same replacement
and reuses any saved cutoff. Other user changes wait for this step. If the
registry never changed, the previous key still serves and rotation can be
retried. Never deploy the staging file.

The server pins the registry's old public key and the last `HGL_STATE`
sequence read after confirmation. The bridge accepts that key for the
index and notice slots only through that sequence. Earlier forgeries remain
indistinguishable from legitimate records. All writes use the new key.
Remove `NAME.cred.previous` when the bridge logs `used=false` for the
previous release key at startup. **Never retain a pin across replacement
of the bucket.** Its sequences would start over.

Before host bootstrap, provision the operator's restart user and both
controller users with their respective grants (#2056). Bootstrap both
controller public keys on the install list and only the operator's restart
public key on the restart list.

Re-provisioning after upgrading to the release with this grant (operator, on the hub):
1. Refresh the hub configuration so the lander's user carries
   `HGL_BUILD/review-recipe.*`. Its credential and registration stay as they are.
2. `hgl-ai server user add controller-review --role controller` (or `--nkey U...`),
   keep the credential in the operator's seatless account and select it with
   `HGL_AI_HUB_CREDENTIAL` for the review import alone.

To enable seat imports (hgl-ai#686), provision a `review-recipe` hub user per bridge
with `hgl-ai server user add <label> --role review-recipe`. Drain the old bridge
turns before installing its credential outside the work root. Set
`[bridge] review_recipe_credential` to the credential file and
`review_recipe_assigners` to an array of public user NKeys used by trusted
dispatchers to sign `assign` and `sendback` notes. Keep those signing credentials
private to the dispatchers. Restart the bridge to apply the profile. The task's
signed handoff must still be retained on the hub. A dispatcher can send a fresh
handoff for an older task.

A review import validates the exact text it stores. That text is the recipe, without a
leading byte-order mark, under `# imported-by: <seat>` on its first line, so each
revision names the importing seat (`build recipe show --rev REV` prints it; `--json`
gives `imported_by` for review revisions only). For a seat import, the bridge
supplies the seat from the authenticated turn. A direct import takes its seat
label from `--imported-by` or `HGL_AI_SEAT`, for example `HGL_AI_SEAT=operator
hgl-ai build recipe import --review FILE`. A revision read from a commit records its
full head as `# head: SHA` on the second line, then `# pr: N` when a PR was named.

The console keeps session state in `HGL_CONSOLE`. The Slack adapter reads its own
delivery state, its durable `HGL_OWNER` feeds and opening events by sequence.
The controller uses `screen-rules` for rule writes and log reads. The `SCREEN`
and `SCREEN_RULES` accounts isolate JetStream replies on the role-account layout.
The console can read the Slack permalink index and, for its Screen rules page, the
`HGL_SCREEN` rules by key (hgl-ai#1786).
Seat, coordinator and builder users read `HGL_OWNER` through short-lived consumers.
The `viewer` reads only the telemetry, as above.

Each user's replies go to its own inbox, `_INBOX.<public key>`, and that is all it may
subscribe to: no user reads another's JetStream or KV replies (the console's sessions,
threads, notes); the `viewer`'s is `_INBOX_VIEWER`. A client before this used the shared
`_INBOX.>`, which the hub then refuses. Upgrade the clients first (their inbox works on an
older hub too), then rerun `hgl-ai server install`; until then `doctor` on the hub warns
`hub inboxes`. Rerun `hgl-ai client install` to replace the running bridge and
builder processes, which keep using the shared inbox until replaced.

A change to a role's grants (hgl-ai#1861 adds `HGL_TURNS` reads for two roles of
the table below) takes effect when the upgraded binary rewrites `nats.conf`: rerun `hgl-ai
server install` on the hub.

`doctor` checks the role boundaries (hgl-ai#141):

- `hub boundary` (every host): tries writes to `HGL_CANARY`, which no role may make,
  directly and as a JetStream reply subject, and reports one that arrives. That is a
  breach detector, never proof of isolation:
  - a write seen fails on role accounts;
  - one account warns until the cutover (hgl-ai#147);
  - `ok` only on the hub, when it serves role accounts and `nats.conf` passes the account
    audit;
  - elsewhere it warns "cannot test".
- `hub accounts` (the hub): `nats.conf` against the registry: each role's users in its
  own account, the admin alone in `HUB`, no stream exports, no export wider than the
  access table, imports within it. Users in one account warn.
- `hub clients` (the hub): live hosts whose client cannot use role accounts yet.
- `hub` looks up only the streams and buckets the host's role may read.

```sh
hgl-ai server user add build-1 --role seat         # writes hub-users/build-1.cred
hgl-ai server user add build-2 --role seat --nkey U...   # a host's own key; no secret here
hgl-ai server user add lab1-builder --role builder # its builder: [builder] credential
hgl-ai server user list
hgl-ai server user remove build-1                  # the hub refuses it from then on
hgl-ai server user apply                           # finish removals the hub has not confirmed
```

Registry changes take turns under `<data_dir>/hub-users.lock`, held until the
hub serves the result: `server install` (any auth mode), `server uninstall`,
and `server user add|remove|apply`. Each reads its configuration once it holds
the lock. A removed key the hub has not confirmed stays pending in
`hub-users.toml` (`revoking`, with its key) and `doctor` warns. Any change the hub
confirms finishes it and removes the old credential file; a token hub keeps it.
`server user apply` does that without changing a user; a later user of the same
name keeps its key, and the pending key itself is refused until then. The hub's
own provisioning at start (`server run`) takes the lock too. A system install's
server step marks the registry `installing` with the install's handoff id; user
changes wait until its last step, `server user apply --handoff ID` after `init`,
clears it. No other `apply` does, and the printed script stops at a failed `init`.
While that handoff is active, any other server step is refused before it installs
anything, even one with the same ID (a saved script run twice), and the printed
server step stops the script. If the install stopped, rerun it with
`--take-over-handoff ID` (the ID the refusal names). `server install` and
`server uninstall` also exclude each other through `hub-install.lock` until the
last unit change. A users hub's writer
refuses when `hub-users.toml` is missing rather than render an empty `nats.conf`.
`server install` saves the configuration before `nats.conf`.

Generate the `screen-rules` credential in the owner's OS account on the hub host.
Keep the seed in that account's private configuration. Only the public key goes
to the server user. [NATS `nk` commands](https://github.com/nats-io/nkeys/blob/main/nk/README.md)

```sh
(
    umask 077
    set -C
    mkdir -p ~/.config/hgl-ai/hub-users &&
        nk -gen user > ~/.config/hgl-ai/hub-users/controller-rules.seed
)
nk -inkey ~/.config/hgl-ai/hub-users/controller-rules.seed -pubout
```

Register the printed public key as the hub's server user with
`hgl-ai server user add controller-rules --role screen-rules --nkey U...`.
Rerun `hgl-ai server install` on an existing hub to load the updated grants.

After re-provisioning B2c readers, verify their durable consumers with
`hgl-ai note inbox-info` under the existing host/operator credential, or an
admin credential through `HGL_AI_HUB_CREDENTIAL`. With no seat it checks the
host's configured seats and screen; `hgl-ai note inbox-info SEAT` checks one.
The read-only report includes every filter, the acknowledgement floor and the
screen's shadow start. It checks the same filters, serial delivery limit and
shadow cursor as the shadow worker. A missing durable or any failed readiness
condition is reported and exits with status 3 after all targets are checked;
the command never creates, updates, pulls or acknowledges a consumer delivery.
On a single-user host, the admin override is specific to this consumer-info
path and leaves restricted note intake and ordinary credential rules unchanged.

Use that key as `HGL_AI_HUB_CREDENTIAL` with `hgl-ai screen rule add FILE`,
`rule retire ID`, `rule list`, `rule show ID` and `screen log [--since SEQ]`.

A headless controller screens each original delivery locally. Inspect its
configuration with `hgl-ai screen rule list --delivery` or
`screen rule show ID --delivery`. The defaults defer applied automatic Ready
and receipt routes, routing and shadow digests, bridge disk and mode notices,
and triage completions (including build watch). Owner, operator, escalation,
alert and unrecognized deliveries wake the seat. A missing routing decision or
a routing lookup failure wakes it too.

On the controller host, set `[controller] wake` to give additional kinds
precedence. An explicit `defer` list replaces the defaults. For example:

```toml
[controller]
wake = ["done"]
operators = ["operator"]
defer = [{ id = "routed-ready", kind = "ready", source = "routed" }]
```

The bridge holds deferred originals on the durable inbox until a successful
console tick turn. Restarting or moving the seat replays outstanding deliveries.
For the inbox watchdog, the bridge keeps a record in `HGL_STATE/inbox.held.<seat>`.
It lists held deliveries and owed ones (queued, deferred or running). The watchdog
record only dates watchdog alerts and never authorizes discarding a delivery.
Durable release decisions and pending cannot-start notices live separately in
`HGL_STATE/inbox.release.>`, writable only by the dedicated
`controller-bridge` hub role (`[controller] credential_file`) in both NKey hub layouts
and always authenticated with an isolated Ed25519 NKey signature (including on legacy
shared-token hubs). Only bridge processes serving a headless controller seat load
`[controller] credential_file`, which must be isolated from the bridge's ordinary hub
credential. The seat index (`inbox.release.<seat>`) is fenced by the active seat lease
generation and updated with JetStream compare-and-set so a paused predecessor cannot
overwrite a replacement bridge's confirmed decisions; each pending notice payload lives
in its own signed reusable slot (`inbox.release.<seat>.n.<slot>`) so a large notice batch
stays within the KV value limit and completed slots are purged via subject rollup
to reclaim stream storage. Before a handled delivery leaves the watchdog record or
is acknowledged or terminated, the bridge persists its release decision (and any pending
notice, with a stable message ID) to `inbox.release.>`. Until both writes succeed, the
delivery waits where no turn can start it. Both acknowledgements and terminations wait
for consumer confirmation before clearing their decision; a failed or unconfirmed
settlement keeps its decision pending for redelivery, restart, or ongoing consumer
`ack_floor` reconciliation without running the note again. The signed index binds
decisions and notice wait sets to the creation time of `HGL_NOTES`. Read the
consumer floor within that generation. A replacement stream retires unresolved
decisions and unconfirmed notice waits even when its floor is zero. On upgrade,
an index without a stream stamp cannot prove which delivery was handled.
Discard its decisions and waiting notices. Redelivery can run a turn again.
Keep notices whose terminations were already confirmed. A stamped record
with the former dead-letter reason still settles and sends its notice once.
Cannot-start notices stay distinct; each pending notice stays persisted across termination and
restart until publication is confirmed, reconciling prior publication against
`HGL_NOTES` retention beyond the 24-hour duplicate window.
Before a tick's acks, the record moves the batch to settling,
which is owed from the tick's publish time. If that write fails, nothing is acked
and the tick returns. An ack whose confirmation is lost stays settling. A later
handle of a note whose ack was confirmed is not held again while handles fetched
before the ack can still arrive. A write that fails may still have committed, so
the next write repeats it in full. A restarted bridge writes and removes nothing
until it has read the previous record. It then treats the previous holds as
settling, and keeps each adopted entry until its own delivery is handled, held
again or six hours pass. The record lists at most the 1,024 oldest owed
deliveries. If a record left near the KV limit cannot take the adoption, its
adopted dates move to the latest of them, so none moves earlier. Settling sequences are stored as gaps under
one timestamp, so a restarted bridge can always rewrite a full record. The bridge
stops holding notes when the record nears the KV value limit.

JetStream reports how many deliveries are unacknowledged, but not which. The
watchdog subtracts held deliveries from that count. An owed delivery in the
record is a known unread note. Otherwise the watchdog dates the remaining count
from the latest unheld notes that could account for it, or, if its listing is
cut short, from the newest note or settling time. An overdue alert may come late,
but never early. It names a note only when that note is known to be unread;
otherwise it reports only how long a note has waited. If the record (or its
deletion) changes during every read, the check fails instead of guessing. Owed
deliveries are read before the listing. The whole check has a time budget, and
when it runs out the evidence already found stands. If the budget leaves pending
work undated, the check is unavailable rather than clear. A stopped controller leaves
its next tick unread, and that tick raises the alert.

The host credential writes delivery evidence under `HGL_SCREEN/intake.>`.
`screen log` shows delivery and shadow decisions for the same sequence.
`screen log --turns [--since SEQ]` counts controller runs by trigger. A coalesced
turn counts once under the console tick, otherwise under its oldest waking kind.

Set `[github] screen_intake = "screen"` and provision the hub to subscribe the
screen to the controller's notes. Give `[screen] credential_file` the screen
role's NKey credential and run `hgl-ai bridge run --seat screen` alongside
the ordinary bridge. The ordinary host credential records usage and holds
the screen lease. The screen runs the `[screen]` `bindings` with tools
disabled; set them explicitly (the compiled defaults are retired, hgl-ai#850;
see `examples/hgl-host.toml`).
Load one JSON rule with `id`, `kinds`, `roles`, a one-sentence `when`,
`action` (`close`, `answer`, `review`, `sendback`, `land-ask` or `batch`),
`reply` for an answer, `cites` (`repo#number` or an exact decision line), and
`expires` (UTC `YYYYMMDDTHHMMSSZ`). Three optional one-line texts fill the
owner's listing: `checks` (what code checks first), `does` and `escalate`
(when the note goes to the main controller instead). New rules start in
`shadow`. If a rule command reports a pending decision-log write, repeat the
same command to finish it.

`screen rule act ID --thread Q` moves a rule to `act`. It refuses unless the
rule has its shadow record (200 shadow decisions in the log, or 7 days since
the first one) and thread Q is a question the owner answered, with the rule's
ID as a word in the answer's text or note, or in the line of the option the
answer chose. `screen rule shadow ID --reason TEXT` moves it back. Both write
a line to `decisions.log`. No other command, setting or default sets `act`; a
stored rule in `act` without its thread is invalid. `screen rule list
--markdown` prints what the owner reads: the fixed list (the code's own
table), then each rule with its checks, action, escalation, citation and counts.
The `screen-rules` user reads one thread by its key for this check.

`user add` and `remove` rewrite `nats.conf` and reload the hub (SIGHUP through
its pid file; connections that stay valid are kept). On the client: `hgl-ai client install --token-file <the .cred>`. A
credential file may also be a bare NKey seed (`SU...`). `hgl-ai init` needs the
admin user: `HGL_AI_HUB_CREDENTIAL=~/.config/hgl-ai/hub-users/<hub>-admin.cred hgl-ai init`.

### From a single token

A hub installed before hub users keeps its shared token (`[server] auth =
"token"`); `doctor` warns that any client can then publish as the owner. To move:

1. On the hub, `hgl-ai server user add <label> --role seat` for every other host;
   copy each credential to its host.
2. `hgl-ai server install --users`: users replace the token, the hub restarts,
   this host's `hub.token` becomes its seat credential and its bridge restarts.
   Other clients are refused until step 3.
3. On each other host, `hgl-ai client install --hub ... --token-file <credential> --host <label>`.
4. `hgl-ai doctor` everywhere: `hub auth` is `ok`.

## Multi-host and builders: clients

### Builder credential

A builder starts only with a hub user that may write `HGL_VERDICTS`: a `builder`
user, or any client of a hub with one shared token (`docs/build.md` BUILD-16). With a
seat's credential it exits at start and logs why; earlier versions served ordinary
jobs and reported gate builds not run. `hgl-ai doctor`, as the builder's OS user,
probes the credential `builder run` uses (`[builder] credential`, else `hub.token`)
and fails `builder role` when the hub refuses it. Before upgrading a builder:

```sh
hgl-ai server user add <label>-builder --role builder   # on the hub
```

Copy the credential to the builder's OS user (mode 0600), set `[builder] credential`
to it, restart the builder and check that `builder role` is `ok`. `client install
--token-file` refuses a builder credential: it would let every seat of the host
write verdicts. A host that builds nothing installs with `--no-builder`.

### Renaming a host

Wait for turns and builds to finish, then stop the bridge and builder services
for the host. Keep them stopped until every client config has been relabelled.
Run these commands as the bridge user, or the user running both services.

```sh
hgl-ai client relabel NEW --dry-run
hgl-ai client relabel NEW
```

Run the same commands with `--builder-only` as any separate builder user.
Use the global `--config` option for a service with a private config path.
Restart with the new label after both edits. If interrupted, rerun the same
command before restarting. Allow any abandoned hub lease to expire first.

The command moves the tree registrations and retires the old client heartbeats,
including their main-node reports. Pending owner alerts are preserved.
The worktrees stay on disk, with their task sequences and metadata intact.
JetStream assigns new revisions to the new keys. Past build records keep
their original labels. New disk readings use the new label, idle tracking
uses seat names, and Landings uses repository and PR numbers. The server
and coordinator can keep their own config and service label.

### macOS seat host and builder

Run `client install` from the owner's login. On macOS it creates or verifies
two non-admin accounts from `macos_bridge` and `macos_builder`. The builder
has its own home, configuration and hub credential. Both jobs run at boot from `/Library/LaunchDaemons`.

The bridge wraps seat turns in the built-in Seatbelt seat profile. The native
builder wraps each recipe step in the loopback-only builder-step profile.
Both services keep their process watchdog outside the profile. Each child
gets a temporary home and scratch directory. Seat turns receive their runtime's
login environment and read-only access to the configured GitHub token file.
A foreground build started by a confined seat inherits its profile and retains
the recipe's resource limits. A confined step starts with a clean environment
containing recipe variables and tool paths. An unconfined foreground build by
the logged-in console owner uses the owner's normal shell environment and the
recipe's resource limits. Other unconfined callers require the multi-user
profile. Set `HGL_AI_LOG=info` to log the selected macOS step mode.

Confined steps build offline. Before the first step of a build, the builder
fetches dependencies, with network, into the builder account's fetch cache,
`~/.cache/hgl-ai/seatbelt-fetch`. Its `cargo/` and `npm/` hold the downloads.
`runs/` holds one directory per fetcher run. `control/` holds npm's empty global
configuration. The root, `runs/` and `control/` belong to the builder; a fetch
cannot write them. The invariants note on hgl-ai#555 states the boundary.
`hgl-ai build log ID fetch-npm-0.log` reads a fetch log by the name its error
gives.

Every fetcher (`cargo fetch`, `npm ci`, and the `mkdir` that makes the
directories steps link to) runs under the Seatbelt fetch profile. That profile
composes its own base, not `common.sb`. It can write only `cargo/`, `npm/` and
its own fresh `runs/<random>/`, which also holds its temporary directories. It
reads the checkout, but not its `.git`, the toolchain and system code, the
Homebrew program trees and CA bundle, and a short list of `/private/etc`
files; nothing else of `/opt/homebrew/etc`. It connects only to port 443 and
DNS, with loopback denied. It reads no
home, credential, keychain, account preferences, `/opt/homebrew/var`, step
cache or other run directory. The builder writes a run directory only before
its child starts: an empty `home/` and, for npm, a copy of the checkout. After
that it only reads the fetch-writable trees, through no-follow directory
handles, to verify. It removes each run directory the same way when its child
has exited.

Every fetcher gets one environment, built by `fetch_env` for the fetch and its
probe alike (hgl-ai#611): `env -i`, `PATH`, the locale, the developer
directory, `OPENSSL_CONF=/dev/null` (Homebrew's OpenSSL configuration is a
versioned path the profile denies, and node exits when it cannot read it), and
`SSL_CERT_FILE` and `NODE_EXTRA_CA_CERTS`, Homebrew's CA bundle where present,
else
`/private/etc/ssl/cert.pem`. Cargo also gets `CARGO_HOME`, the canonical rustup
home resolved once at planning, which every fetch launch grants as that path
and names as `RUSTUP_HOME`, and, where `cargo` is a rustup proxy (it runs the
same executable as `rustup`, through links or Homebrew's wrapper scripts; a
standalone Cargo beside `rustup` is not one), `RUSTUP_TOOLCHAIN`: the default toolchain the
builder resolves with `rustup show active-toolchain`, outside the profile, from
the fetch cache's root. Inside the profile the proxy cannot read a fallback
settings file under `/opt/homebrew/etc` (Homebrew's wrapper names one), so it
would find no default. A proxy with no rustup home or no default stops the
build at planning, naming it.

Before the fetch, where `cargo` is a rustup proxy and the checkout has a
`rust-toolchain(.toml)`, the builder installs the pinned toolchain itself,
outside every profile (hgl-ai#703): steps cannot write the rustup home, so a
pin that is not installed would fail the first step. It reads the file, not
rustup, and names to rustup only a channel (`stable`, `beta`, `nightly[-date]`
or a release), components and targets of a bounded form; any other name, or a
`path`, stops the build, named. A warm toolchain with `rustfmt`, `clippy` and
the listed components is only looked at. Otherwise it runs
`rustup toolchain install CHANNEL --profile minimal --no-self-update -c ...`,
one install at a time per builder (a lock in the fetch cache root). Logs:
`rustup-*.log` beside the fetch logs. Linux builders have the pins in their image.

The builder never writes `cargo/` or `npm/`. Steps read `cargo/` and `npm/`
read-only. The steps' own Cargo home, `~/.cache/hgl-ai/seatbelt-builder/cargo`,
keeps their extracted sources. Its `registry/cache`, `registry/index`,
`git/db` and `git/checkouts` link into the fetch cache, and the builder
restores any link a step replaced.

The builder checks the fetch profile at every start, with the same
composition: a home canary unreadable, a positive marker written in its run
directory, the checkout read-only and its `.git` unreadable, `cargo/` writable,
the root, `runs/`, another run directory and the npm configuration not
writable, account preferences and `/opt/homebrew/var` unreadable,
`localhost:443` refused, a hard link of a toolchain file not writable, and
`/opt/homebrew/etc`'s OpenSSL configurations and rustup settings unreadable.
It then runs the real fetchers, with the fetch's environment, in a run
directory of their own: `cat` of the CA bundle; the rustup resolution,
`cargo --version`, `rustc --version` and `cargo fetch --offline` on a
one-package fixture; `node` using crypto and holding the CA bundle (its
extra certificates where node lists them, else the bundle parsed; never
skipped), `npm --version` and
`npm ci --offline` on a one-package fixture. `node --version` alone loads no
OpenSSL configuration. A failing canary stops the builder, named; a tool not on
its PATH is skipped with a warning. `doctor` repeats the check as
`Seatbelt fetch`, on the loaded job's PATH, with a permitted connection on 443,
`cargo search` and `npm ping` as well; a skipped tool is a warning. If the job
shows no PATH, doctor passes an empty one and the tools are unverifiable (a
warning). The whole probe has one deadline (180 s), each canary its own limit
within it (60 s for a registry request); doctor waits for it, and a failure or
timeout names the canary. The
builder-step check, composed with the steps' grants, adds that
a step reads `cargo/` but cannot read `runs/`.

Inside the profile, configuration and project code are still kept out. Each
fetch runs offline first. If that fails, or leaves a package out, it runs
online, and then offline again, which must succeed. Cargo's downloads must
match the lockfile's checksums; npm's installed tree must hold every package
this host is eligible for. Lockfile names and versions are validated before
they become names. npm runs on its run directory's copy of the checkout with
no `.npmrc` in any case (the volume's own lookup confirms it), with
`/dev/null` as its user configuration and the builder's empty file as its global
one. A Cargo source that is not HTTPS is refused. An npm lockfile or
`npm-shrinkwrap.json` naming a git or `http:` source,
or a local path outside the checkout, is refused. A checkout with a symlink
out of its tree is refused. A failed fetch reports the build `not-run`, never
`fail`; its logs are `fetch-*.log` beside the step logs, written by the builder
from the fetch's output pipe (the fetch never holds the log file). `doctor`, run as the
builder account, checks main's `Cargo.lock` against the downloads and warns
about anything missing and about a clone it cannot inspect.

SSH-only macOS builders require a native builder installation. The builder
skips such a `[[builder.remote]]` entry with a warning, alerts the controller,
and serves its other lanes.

Reinstall existing daemon plists to enable the startup confinement check.
Doctor repeats it as each running role on every invocation, including after
macOS updates. It checks a private canary, LaunchServices, the keychain,
launchd and process visibility. For the builder role it also runs
`node --version` as a step would: the builder-step profile, the loaded
builder job's PATH, and stdout and stderr in a file outside the step grants
(hgl-ai#583). Doctor reads that PATH from `launchctl print` of the loaded job,
never the plist. Without node on it the probe reports "node not found"; if
the job shows no PATH, node is unverifiable (both doctor warnings). A failing
recipe step keeps
its own stderr in the step log. The separate live console check requires the
owner to watch while each role invokes `open`.

Provision a seat-role and a builder-role credential on the hub. Copy them
privately to the owner on the Mac. Install hgl-ai and the agent CLIs where the
role users can execute them (Homebrew or the role user's own `~/.local/bin`).
From the owner's login, `chmod 700 "$HOME"` prevents other users from reaching
credential directories such as `~/.aws` and `~/.cargo`. Check any ACLs that
still grant access. From that login, review the script:

```sh
hgl-ai client install --hub nats://<hub>:4222 --host <label> \
  --token-file ~/seat.cred --client-user SEAT_USER \
  --builder-user BUILDER_USER --builder-token-file ~/builder.cred --print-root-steps
```

Run the reviewed script as the same owner, or repeat the command without
`--print-root-steps` and confirm. It removes the owner's bridge and builder
LaunchAgents, unloads their jobs, verifies UIDs and admin membership,
creates each role's configured work directory as that user, and prepares the
role-owned logs in a root-owned directory. The bridge log stays private (0600).
Members of the macOS `admin` group can read the builder log (0640) without
`sudo`. Rerun `client install` to update an existing builder log in place
when the builder account is unchanged.
It then loads root-owned plists with explicit `UserName` and private `HOME`.
For existing accounts, the installer uses the registered home directory.
New role homes use the configured path, mode 0700, under a root-owned parent. A new account takes the first
free UID in 450-499 (`sysadminctl -roleAccount` requires one), and the script
registers its configured home: `-roleAccount` would leave the
account at `/var/empty`. A reinstall can reuse the
builder's installed credential. For a seats-only host use `--no-builder` in
place of both builder flags. This also retires an installed builder daemon.

Open a clean shell as the bridge account. Substitute its registered home if
using an existing account. The explicit shell works for role accounts with a
disabled login shell.

```sh
sudo -u "$seat_user" /usr/bin/env -i HOME="$seat_home" USER="$seat_user" LOGNAME="$seat_user" \
  PATH="$seat_home/.local/bin":/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin \
  /bin/sh
cd "$HOME"
```

For seats using `agy`, run the macOS CLI installer in this bridge-account
shell. It installs `$HOME/.local/bin/agy`. Verify it there with
`"$HOME/.local/bin/agy" --version`. [Google Antigravity CLI installation](https://antigravity.google/docs/getting-started?tab=cli)

Sign in to the runtimes the seats use in the same shell. On macOS, `agy` needs
`AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1` so it writes its OAuth login to a file
instead of the Keychain (which the LaunchDaemon cannot unlock).

```sh
claude auth login
codex login
AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1 agy
gh auth login
gh api user --jq .login
```

For Kimi seats on Linux or macOS, install [Kimi Code CLI](https://www.kimi.com/code/docs/en/kimi-code-cli/guides/getting-started.html)
as the fleet user. The bridge, client installer and doctor check
the native Kimi install’s `bin` directory and PATH. As the owner, run the following from the fleet
user's clean shell with that `bin` directory on PATH and complete the device-code flow in your browser.

```sh
kimi login
hgl-ai seat add r1 --role reviewer --runtime kimi --model kimi-code/k3 --effort high
```

Doctor checks the saved OAuth login. The usage collector reads the account's
limits using its saved access token. Kimi refreshes the login during normal use.

For `gh`, select the fleet bot in the browser and verify the last command
prints its exact login. Keep the owner's
Keychain, SSH keys and GitHub credentials in the owner's account. Configure
the desired seats (including seats from the former login) with `hgl-ai seat add`
in the bridge shell. Configure builder SDKs and private-repository access
separately in the builder account. After installing a new CLI, rerun the
client install as the owner to install its hgl-ai skill and hand over the jobs.
Run `hgl-ai doctor` in each role's shell. `hgl-ai seat add` and `hgl-ai seat remove`
apply to a running bridge automatically. A removed seat stops taking work and
releases its lease after its last turn finishes. A change to hub credentials,
headless controller service or other host settings can require a handover:

```sh
hgl-ai bridge handover --dry-run
hgl-ai bridge handover
```

On a host that still runs an older singleton bridge, leave it serving until the
owner can apply `hgl-ai client install`. If the seat change must take effect
before then, use `launchctl kickstart -k` only with the owner's explicit OK.
That command stops running turns.

Run doctor in the bridge account to see the sign-in state recorded at bridge
startup. Doctor checks the recorded PID against the running LaunchDaemon.
Hand over the bridge after changing its credentials to refresh the observation.

The bridge has two LaunchDaemons with the resolved bridge label and its `-next`
suffix. The root-owned `bridge.slot` journal selects the active daemon.
`client install` can migrate a running singleton when both daemons use the same
account. `bridge handover` starts the other daemon with the selected daemon's
plist. The incoming bridge connects to the hub and writes its PID to a ready file.
Only then does the installer select it and signal the outgoing bridge. Each seat
moves once idle. `hgl-ai bridge status` shows the outgoing instance while its
turns finish. Failed readiness leaves the incumbent serving. Rerun `client
install` to recover an interrupted handover.

Doctor checks each live daemon's UID against the console login and the hub,
coordinator, console and Slack service accounts. It also checks admin group
membership and access to the installing owner's home. To probe both accounts from the
owner's shell, run `sudo -v` first. Service output goes to
`/Library/Logs/hgl-ai/{bridge,builder}.log`.

### Attended single-user Mac

Use separate service accounts on shared or unattended hosts. The optional
single-user client shares the console user's UID and kernel. It relies on
Seatbelt around every seat and builder step. Builder steps can reach services
on loopback. A Mac running the hub or a controller must stay awake.

**Rollout.** This installer prepares private state. Activation requires both
installed launchers to support the selected roles' single-user profile check.
The required profile is the owner's 172-pass revision `bcfd2cbf`, including
its final process-info rules. Recheck it in the owner's login after a macOS
update. The launcher integration and live install are tracked on
[#412](https://github.com/hhenson/hgl-ai/issues/412).

Use a client configuration with the fleet's repository owner, bare repository
names, GitHub note authors and seats. Set `single_user.fleet_bot` to the
expected bot login in `github.note_authors`. Under `[single_user.seat_keys]`,
map each permitted sender name to its publishing host's **public** user NKey.
To receive screen answers and digests, set `screen` in that table to the
screen-role credential's public NKey. The bridge publishes these messages
on its screen connection. For controller ticks, map `console` to the
console-role key. For forwarded Ready and Receipt notes, map the original
sender and the configured coordinator seat to their respective public keys.
The coordinator verifies the stored source signature before signing the
forward with the original publisher's key identity.

Install the signing update on the publishers and coordinator first. A key shared by
several seats authenticates the host for all names mapped to that key. Owner
notes use the console's protected subject. Single-user clients require a hub
with separate role accounts. Setting `single_user.sleep_capable`
to true requires a host without the hub or controller.

From the console login, run

```sh
hgl-ai --config "$fleet_config" client install --single-user --host "$label" \
  --hub "$hub" --token-file "$seat_credential"
```

Supply `--builder-token-file` with a separate builder-role NKey to include the
builder. The installer creates `~/.hgl-ai-single-user` with mode 0700. Place
the following files beneath it with mode 0600, then rerun the command.
The Codex and Kimi homes in this table are their native directories under
`cli-home`. The directory names come from the native account paths (`crates/config/examples/account-paths.toml`, gone with v2).

| File | Used for |
| --- | --- |
| `github.token` | A fleet bot token. Install checks the identity with `gh api user` in a clean environment. |
| `auth.json` in the private Codex home | A Codex file login. The installer selects file storage in the adjacent `config.toml`. |
| `config.toml` and `credentials/<key>.json` in the private Kimi home | A managed Kimi file login. |
| `claude.oauth` | A Claude setup token for the CLI process. |
| `gemini.key` | A Gemini API key for agy. All agy bindings, including fallbacks, must use Gemini. |

When the source configuration includes a screen, install also verifies and
copies its screen-role credential and checks the logins for its bindings.
Plain `hgl-ai doctor` uses the private installed configuration and seat key
for its hub boundary check, including when an older default configuration
exists.

The bot token is required on every client. Vendor credentials are required
for the configured runtimes. Keep the personal CLI homes and login keychain
separate. Use `client uninstall --single-user` to remove the login items.
Adding `--purge` also removes the generated configuration and copied hub
credentials. The stack's vendor logins and worktrees are retained.

### Linux seat host and builder

Seat hosts need Git 2.43.0 or newer on the bridge's `PATH` for the task tree's
`git show-ref --exists` check. `hgl-ai doctor` checks the bridge service's recorded
`PATH` when available. If the upgrade changes which directory provides Git, rerun
`hgl-ai client install` with the updated `PATH`.

```sh
brew install hhenson/hgraph/hgl-ai
hgl-ai client install --hub nats://<hub>:4222 --token-file ~/hub.token --host build-1
hgl-ai seat add w1 --role implementor --runtime codex --tier frontier --effort high
hgl-ai seat add r1 --role reviewer --runtime claude --tier frontier --effort xhigh
hgl-ai doctor
```

The account's `XDG_CONFIG_HOME` and `XDG_DATA_HOME` select the default
config and data roots. `--config` or `HGL_AI_CONFIG` selects a specific file.
The server reads `paths.data_dir`, `hub.token_file` and `server.store_dir` from
its own config. Clients use `paths.work_root` for their task trees. Dedicated accounts
use their own homes. To set other XDG roots under each dedicated home, set
`target_paths.config_home` and `target_paths.data_home` in the administrator’s
install profile before installation. The private single-user stack uses its own
clean role environments.

`CLAUDE_CONFIG_DIR`, `CODEX_HOME` and `KIMI_CODE_HOME` select runtime state.
`HGL_AI_USAGE_AGY_HOME` selects agy’s usage and preflight directory. Run
`hgl-ai client skill-path <runtime>` to inspect the skill location.

The client installer performs these steps.

1. Writes or merges the selected configuration. A login client copies the
   supplied credential to `hub.token_file` with mode 0600. New installs and
   managed daemon accounts keep their copy beside the config file. A purge
   removes the installer-managed copy. A separately configured credential
   remains under the account’s control.
2. Checks the hub connection. When it fails, the files stay and the command
   exits 10.
3. Finds the installed agent CLIs (`claude`, `codex`, `agy`, `kimi`) and installs the
   skill into each.
4. Installs and starts the bridge user service, with the `PATH` of the install, and
   the builder service (`hgl-ai builder run`; `--no-builder` skips it), which builds
   this host's platform for the fleet (`docs/build.md`). SDK prefixes for recipes go in
   `[builder.sdk]`. The builder needs its own `builder` hub user (below).

On Linux, the first install over a bridge without handover support restarts it
normally. Later installs alternate between `hgl-ai-bridge.service` and
`hgl-ai-bridge-next.service`. The replacement starts in its own service cgroup,
signals readiness after connecting to the hub, and waits for the seat leases.
If startup fails, the incumbent stays selected and the install can be retried.
The installer disables automatic restarts for the retiring unit before asking
it to drain with SIGHUP. The old bridge
hands back unacknowledged notes and releases each seat as soon as that seat's
turn finishes. Once all seats are released, the old service exits cleanly.
`hgl-ai bridge status`, `hgl-ai hosts`, `hgl-ai doctor`, and telemetry show the
bridge PID for each seat and how many turns the outgoing bridge is waiting for.
Doctor also reports the selected service unit. An install attempted during a handover
refuses, naming the flag: rerun it with `client install --wait[=DURATION]` to wait for
the outgoing bridge to exit (reporting its PID and the open turns), or retry it after
the outgoing bridge exits. On timeout the install exits non-zero and changes nothing.

`hgl-ai client start` starts the selected unit of the bridge and the builder; restore
scripts use it, not unit names. When the unselected unit is the one running (a script
started it by hand) and the selected one is idle, `doctor` warns instead of failing and
names `client start`, and `client start` and `client install` (also `--builder-only`)
select the running unit; the install then hands over from it as usual. Neither starts a
second unit beside a running one; a selected unit that is stopping counts as idle, and an
install then waits for it to stop. The same holds for the builder.

Operator drop-ins (`<unit>.d/*.conf`, such as a `toolchain.conf` that extends `PATH`)
are copied from the running unit to the incoming one at each handover, replacing
those of the same name; `90-hgl-ai-retirement.conf` is not copied. Drop-ins only the
incoming unit has are kept and named. `doctor` warns (`bridge slots`) while the two
units' drop-ins set different environments, and (`bridge PATH`) when a seat's CLI is
not on the `PATH` the selected unit gives the bridge. At startup the bridge tells the
controller which seat runtimes it cannot start, before a turn drops a note for them.

For bridges managed outside these systemd units, start the replacement with the
same configuration and seats under a separate supervisor job and send SIGHUP to
the old bridge PID. Use separate jobs on macOS too. `bridge run` waits up to
`limits.turn_timeout` after SIGHUP by default. Set `--handover-timeout` when
starting a bridge to override that wait. At the deadline the old bridge stops
remaining turns, makes their unacknowledged notes available for redelivery, and
alerts the controller.

After starting the upgraded bridge, retire the interim usage schedule on Linux with
`systemctl --user disable --now hgl-usage.timer` wherever that timer was installed.

For a builder running as a separate OS user, pass `--builder-user NAME` to
`client install`. It records the user and leaves installation of that user's
builder service to the administrator. Configure that user's own `config.toml`
with `seat = []` and a `[builder]` section, and put its builder-role credential
in `[builder] credential`, readable only by that user. Start the builder service
under that account. Doctor checks the system service or the named user's service
when its service manager is accessible. Remove any old client-user builder
service when moving it to the separate account.

Leave `[builder] worktree = false` on hosts with separate work roots. The seat runs
local builds in the turn and needs no shared directory or change to home permissions.
Explicit `--platform` builds still use the builder queue.

For the one-host worktree-builder trial, set `worktree = true` in that host's seat
configuration's `[builder]`, and set the same absolute `[builder] snapshot_dir` in the seat
and builder configurations (default `<work_root>/snapshots`). The builder user must search
every directory down to it and write it; seats write it too. Where `work_root` is under a
private seat home, put it outside, e.g. a directory group-owned by a group both users
share, mode 2770 (no sticky bit: the builder removes seat-owned bundles); do not open the
seat home (hgl-ai#1926). Leave `worktree` false on every other host. On an opted-in host
with seats, seat-side doctor fails unless the builder's effective UID differs, the seat
credential lacks the builder role, the builder's credential path is unreadable by the seat
(a private builder home suffices; no seat-side `lstat` is required), and the builder
user's owner, group and mode bits reach the snapshot directory, symlinks resolved, and
let it write there (no sticky bit unless the builder owns it); `config check` refuses the
same directory.
Builder-only doctor verifies its regular mode-0600 credential and ownership. The service check
warns when an unprivileged seat cannot query the other user's manager; run doctor as the
builder too, rather than treating that warning as proof the service is running.

#### Builder handover (Linux)

The Linux builder service alternates between `hgl-ai-builder.service` and
`hgl-ai-builder-next.service` (selection `hgl-ai-builder.slot`), as the bridge does.
`client install` (a builder of the client user) and `client install --builder-only`
(run as a separate builder account, with its builder-role credential as
`--token-file`) start the other unit. `hgl-ai builder handover`, as the builder's
account, does the same with the running unit's own file and drop-ins: a configuration
change with no upgrade. A handover recorded as unfinished whose outgoing unit has
exited (a builder that handed itself over can exit on its own SIGHUP before it records
the switch) is recorded as finished, with a line saying so, and the new handover goes on;
one whose outgoing unit still runs is refused, naming both units and the outgoing
one's state (hgl-ai#1530). The first install over a builder without handover support
restarts it.

The incoming builder signals readiness after it has connected to the hub, read its
configuration and passed its self-checks: each `[builder.sdk]` prefix is a directory,
each `[builder] toolchains` tool is on its `PATH`. These checks gate every start of the
unit. If it fails, the incumbent stays selected and keeps taking jobs. On readiness the
installer sends the outgoing builder SIGHUP: it takes no new job, gives the label (hub
lease and host lock) to the incoming one, finishes its running builds, releases their
cache slots and exits 0. The label stays `active` throughout. The incoming builder takes
at most `concurrency` minus the outgoing one's running builds, and its startup recovery
leaves the outgoing one's runs, job directories and cache slots alone. Drop-ins are
carried as for the bridge. An install interrupted mid-handover is finished or undone by
the next install.

`builder run --handover-timeout` bounds the wait. The default covers two attempts
of the longest step in the active recipes for the builder's platforms. At the deadline the remaining builds
end `stopped`; the sender may run them again. `hgl-ai builder list` shows a handover in
progress (`handover: outgoing PID <pid> has <n> jobs left`); `doctor` names the selected
unit and its PID, and both units of a separate builder account. An install during a
handover refuses, naming the flag: rerun it with `--wait[=DURATION]` to wait for the
outgoing builder (reporting its PID), or rerun it once the outgoing builder exits. On
timeout the install exits non-zero and changes nothing.
Windows builders behind the ssh proxy run in its process and hand over with it; each
process runs its own SSH master (`<label>.<tag>.sock`, or `<tag>` where that is too
long), so neither closes the other's connection. `<label>.sock` links `build shell` to
the master of the lane's current owner.

#### Builder handover (macOS)

The macOS builder account has two LaunchDaemons, the builder's label and the same with
`-next`, with the same handover. A root-owned journal, `builder.slot` in the daemon log
directory, names the selected one (`a`, `b`, `start <x>`, `switch <x>`, as the Linux
selection file). The owner's `client install` script, and `hgl-ai builder handover` run
as the owner (its root steps; `--dry-run` prints them), start the other daemon: the
install with its new plist, the handover with the selected daemon's own. The first
install over a single builder daemon, a stopped builder or a change of builder account
restarts it instead, and writes the other daemon disabled.

The incoming daemon (`builder run --launchd-slot <x> --ready-file <file>`) runs the same
self-checks after it has connected to the hub, then writes its PID to
`builder-<x>.ready` in its data directory. The script waits up to five minutes for that
PID to be the one launchd runs. If the daemon exits or the time passes, it is booted out
and disabled and the incumbent stays selected. On readiness the script journals the
switch, disables the outgoing daemon and sends it SIGHUP (`launchctl kill HUP`); it
hands over as on Linux and exits 0, which launchd does not restart. A retired daemon
that launchd restarts anyway (after a crash) finds the other one selected and exits 0.
A disabled daemon is not loaded at boot. launchd has no drop-ins: the plist is the whole
definition; both daemons append to the builder's daemon log. An install interrupted
mid-handover is finished or undone by the next one; an install during a handover
configures the accounts and leaves the builder as it is. `doctor` names the selected
daemon and its PID, and the outgoing one while it drains. A replaced binary restarts
the selected daemon in place (Upgrading the binary).

#### Builder JDK for Gradle recipes

`recipes/hgl_jetbrains_plugin.toml` needs JDK 25. Install Eclipse Temurin's 25
LTS Linux x64 archive user-locally for the builder account and link the stable
`~/.jdks/temurin-25` the recipe reads; no root, host package or builder
configuration is used. The pinned asset is
`OpenJDK25U-jdk_x64_linux_hotspot_25.0.5.1_2.tar.gz`, SHA-256
`760f91b22c3efc9bd1b64ff950598231be82928cc807e30691a0e7a2995a62c0`. As the
builder account (for example `hgl_build`), from its own shell:

```sh
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
# Download the pinned asset from its Eclipse Adoptium release to "$work/jdk.tar.gz".
echo "760f91b22c3efc9bd1b64ff950598231be82928cc807e30691a0e7a2995a62c0  $work/jdk.tar.gz" | sha256sum -c -
mkdir -p "$HOME/.jdks/temurin-25.0.5.1_2"
tar -xzf "$work/jdk.tar.gz" -C "$HOME/.jdks/temurin-25.0.5.1_2" --strip-components=1
ln -sfn "$HOME/.jdks/temurin-25.0.5.1_2" "$HOME/.jdks/temurin-25"
"$HOME/.jdks/temurin-25/bin/java" -version
```

The recipe sets `JAVA_HOME` from that symlink (or `HGL_SDK_JAVA` when set) and
fails when it is not JDK 25, so the builder service needs no `JAVA_HOME`, extra
`PATH` or `[builder.sdk]` entry, and no restart. Optionally add `"java"` to
`[builder] toolchains` with the symlink's `bin` on the service `PATH` to report
the version in `hgl-ai builder list`.

`client uninstall` removes the services and the skills, login profiles' copies
included (their logins stay), keeping the configuration unless `--purge`. Both installers take `--dry-run`, and
`--linger` to run `loginctl enable-linger` on Linux so services survive logout.

## Forge (hub host)

The fleet's internal forge (docs/design.md §12, FORGE-3, FORGE-4 and FORGE-19; hgl-ai#820):
Forgejo on its LTS line, on the hub's hardware, with no public address (the owner's decision
A on #820). The product, its address, the owner account and the download source are
configuration, not code. Linux only (a systemd service). Backup, restore and the import are
separate (hgl-ai#826, #827).

This section's `[forge_install]` is private to the install: how this host installs,
provisions and checks the forge, and which token it holds. The shared `[forge]` profiles
(endpoints, owners and the per-repository selection; hgl-ai#839, #847) are not defined here.
`profile` names the `[forge.profiles.<id>]` this installation serves (a Forgejo profile): its
owner and `web_base` are this forge's owner and address, and its repositories are those of
`[github] repos` that resolve to it (`forge.repos.<repo>.profile`), or the subset `repos`
names. A repository of that profile with another owner is refused: one installation, one
owner, and a `[forge_install] owner` that differs from the profile's is refused too. The web,
API and Git routes stay the profile's own, each used for what it serves: the service's
`ROOT_URL` is the profile's `web_base`, the API checks use its `api_base`, and Git (the probe's
fetch, the credential helper's origin) uses each repository's clone URL. `url`, when given, is
the one address this host connects to: it replaces the API and Git routes, never `ROOT_URL`.
With no `[forge]` table (the legacy fleet), `owner`, `url` and `[github] repos` are what
remain, and an explicit `repos` list stands as given. A `[forge]` table with no `profile` here, or a `profile`
with no `[forge]`, or a GitHub profile, is refused.

```toml
[forge_install]
product = "forgejo"
lts_line = "15"
version = "15.0.12"            # what `forge install` installs; `forge upgrade` moves it
profile = "local"              # the [forge.profiles.local] this installation serves
url = "http://<host>:<port>"  # optional: the address the install uses (default: its web_base)
binary = "/usr/local/bin/forgejo"   # a link `forge install` makes to the release in bin_dir
code_owner = "<login>"           # optional: the repository code owner (CODEOWNERS)
seat_access = "interim"        # or "confined", after cut-over (FORGE-19)
seat_launcher = ["/usr/bin/env"]  # how a turn is run on this host; see Contexts
attestation_key = "U..."       # the issuer's public key, on a host that holds a credential

[forge_install.server]         # the forge's host only
listen = "<host>:<port>"        # not a public address
run_user = "forgejo"
data_dir = "/var/lib/<product>"  # the service's: database, repositories, tokens
bin_dir = "/opt/forgejo"       # root's: releases, apart from data_dir
database = "sqlite3"
download_base = "https://releases.example/download"      # <base>/v<version>/<asset>
releases_url = "https://releases.example/api/releases"   # JSON array with `tag_name`
admin_token_file = "/var/lib/<product>/admin.token"   # under data_dir
# service_manager = "systemctl"     # the command that asks the manager about the unit

[[forge_install.user]]         # one per row of the table below
name = "lander"
role = "lander"
[[forge_install.user]]
name = "bridge-host1"
role = "bridge"

[forge_install.credential]     # on a host that holds a token (a bridge host, a builder)
user = "bridge-host1"
role = "bridge"
file = "<home>/.config/<name>/forge.token"

[forge_install.backup]         # off-host backup, landing staging and reconcile (FORGE-15)
mirror_url = "ssh://<backup-user>@<backup-host>/<backup-root>/{repo}.git"
# public_url = "ssh://<public-user>@<public-host>/{owner}/{repo}.git"
off_host_dir = "<backup-user>@<backup-host>:<dumps-dir>"
# dump_dir = "<data_dir>/backup"
# hub_store_dir = "<hub-store-dir>"
# max_dump_age_secs = 7200
```

**Note authors.** `[github] note_authors` names the fleet account of each forge that serves
a repository: the account whose token posts the fleet's comments there (the forge's is
`hgl-bot`; GitHub's was `hhenson-hgl-bot`). The coordinator reads Ready and the other note
comments only from these accounts and the owner. `hgl-ai doctor` fails a forge profile that
serves a configured repository when its `[github.profile_tokens]` token belongs to an account
not in the list (hgl-ai#1905).

1. **Install** (root, on the forge's host). `sudo hgl-ai forge install` makes the service
   user, downloads the release and checks its SHA-256 against the one published beside it
   (nothing runs from where it was downloaded), installs it under `bin_dir` with the hash
   recorded beside it (a release found there later is used only while it still matches),
   generates the secrets once, writes `app.ini` and the unit, migrates, starts, and makes
   the owner's administrator account and its token. Everything from `/` down to `bin_dir` and
   to the directory that holds `binary` must be root's and not group- or world-writable. The
   path is walked one component at a time as the kernel walks it: every directory passed through
   is checked, each one that holds a link and each one a link leads through, however long the
   chain (a cycle or more than sixteen links is refused). Each entry is looked at without being
   followed and a link's target is taken byte for byte as the kernel would follow it (a trailing
   space is part of the name); a dangling link, an unreadable link and unreadable metadata are
   refused, not skipped. Whoever owns or can write a directory
   can replace its entries, and a service-owned parent is named as such. The install refuses before it writes anything
   otherwise, and also when metadata or a link cannot be read, or when the binary that runs now
   has a path no command line can carry (not valid UTF-8): it is refused, never altered. One
   install or upgrade runs at a time per unit and per INI: a lock file in `unit_dir` (root's,
   under checked parents; named for the unit) and a lock on `data_dir` itself (the INI lives
   under it, so two configurations that name one INI share the lock whatever their `unit_dir` or
   `bin_dir`) are taken before the install decides whether the host is fresh or adopted, so a
   second installer sees what the first made. Nothing that already exists (the release
   directory, `unit_dir`, `data_dir`) is changed until the locks are held and the preflight has
   passed; a directory the install itself creates is made 0755.
   `--dry-run` lists every step.
   - **Adoption.** A forge that already runs has an `app.ini` the install never rewrites.
     It checks that the file says what `[forge_install]` says (run user, work path, address,
     `ROOT_URL`, database type, a locked, closed service, every secret present as a value or a
     `*_URI` file reference) and stops before the first write with the differences when it
     does not. A custom database or repository root stays where it is, and the unit may write
     it; a path with whitespace or quoting cannot be listed in the unit's `ReadWritePaths`
     and is refused before any write. A unit file staged on disk and not yet loaded (awaiting a reload) counts as installed, and one
     that cannot be read is refused; an installed unit that runs from another configuration
     file, one that names no `--config` at all (the forge would then choose its own), or one whose
     `app.ini` is missing, is not a fresh install and is refused; the unit is what the service
     manager has loaded (`systemctl show`: its state, its `ExecStart` with drop-ins merged,
     and the command line of the running process), not the files on disk. A manager that cannot
     answer is not a unit that is absent: the install refuses. The running process must have been
     started with the same `--config`. The files on disk with their drop-ins (`systemctl cat`,
     which a reload would load) must say it too: a pending drop-in that changes the profile is
     refused before any write, and nothing staged is written over. The effective command is read
     as systemd reads a unit: only `[Service]`, white space around `=`, continuation lines (the
     next line's white space kept), comment lines, the `@-:+!` prefixes, quoting, C escapes
     (`\x2f`, `\057`, `\s`, `\u00e9`, ...) decoded as systemd decodes them, a reset by an empty
     `ExecStart=`; a command that cannot be read with certainty is refused: a `%` specifier or
     `$` variable in the path (also one an escape spells), unbalanced quotes, an unknown or
     truncated escape, bytes that are not UTF-8, a second command after `;`, a comment that ends
     in a backslash or sits inside a continuation, a continuation that ends the text, and any
     list of more than one start command (the loaded list and the staged files are each
     validated whole). The
     binary that runs now is copied once to `bin_dir` as `<product>-previous`, which is the
     rollback target.
   - **Restart owed.** Before the link or the unit of a running forge changes, a marker
     (`bin_dir/.restart-pending`) is written; the service is restarted onto the files and the
     marker removed only once the process the manager reports runs the installed release. A
     run stopped between the two is finished by the next, even with nothing left to change.
   - **Owner token.** A token issuance interrupted between the forge making the token and
     the file holding it leaves a token nobody can read; the next run issues another under a
     new name. A file written (root's, 0600) and not yet handed to the service user is handed
     over on every run, through its open descriptor: it must be one regular file under
     `data_dir` with one name, reached through no link (the service user owns that directory),
     and its mode and owner are set on that descriptor, not on a pathname. A new token file is
     created exclusively, filled, and given its mode and owner on one descriptor, never by
     pathname, so nothing the service user does to the name in between changes where it goes;
     a leftover that is empty or not a token is replaced. An existing token file is looked at the
     same way before it is read: opened without blocking and without following a link beneath
     `data_dir`, checked to be one regular file with one name, read within a bound; a leftover is
     removed through its verified parent directory. A link, a FIFO, a directory or a second name
     at the name is refused as it is, never read, replaced or removed. So
     `admin_token_file` must be under `data_dir`.
2. **Provision** (as `run_user`). `hgl-ai forge provision` applies the selected profile's
   `[forge]` inventory. A repository marked `make` is created privately with an initial `main`;
   one marked `adopt` is used where it is, and an absent one is skipped until the import makes it.
   Configured teams are created or adopted with exactly their configured members and permission,
   attached to their repositories, and each configured repository label is created or updated.
   Read/write teams receive the code, issue and pull-request units. The built-in `Owners` team
   satisfies an `owners` admin row. Any configured `teams` or `merge_teams` requires the profile
   owner to be an existing Forgejo organization; provision refuses a user owner before changing
   anything. Install and provision do not create the organization. A user-owned forge can still
   provision repositories, labels and protection when neither team field is used.
   The command also makes each user, issues its token with its row's scopes into
   `<data_dir>/tokens/<name>` (mode 0600), gives it its row's permission on each repository, and
   gives the code owner admin. Every resource is read first: a second run changes nothing, and a
   hand change is put back.
   Protection sets the configured merge users and teams, required approvals and up-to-date rule.
   With none of those set, `landing_fields` / `protection_body` remain the lander-only default: a
   new rule asks for the landing fields only, and an existing rule is changed in those fields
   alone (pushes and merges for the lander only, no team, no deploy key, administrators bound).
   `push_users` in `[forge.repositories.<name>.protection]` (default none) names further users who
   may push `main` of that repository, such as a second lander (hgl-ai#3294); they get no right
   to merge. Provision writes the lander and these names; `doctor` and `doctor --landing
   protection` expect exactly those, in any order. Each user must exist on the forge and may
   write to the repository: the forge refuses an unknown name and leaves out one without write
   access. Before you take a user's push right away by hand, remove the name here, or the next
   provision gives it back.
   Existing status checks and signing stay as they are. Configured required status names are
   recorded but not enforced until the per-repository landing slices enable them. Each step looks
   first, so a run stopped anywhere is finished by the next; two runs cannot overlap.
   `doctor` compares the running forge against the same inventory and names every difference:
   a repository missing (a `make` one the provision creates, an `adopt` one the import makes),
   a team or its members, a repository label, a team attachment, and each protection field.
   Without `--fix` nothing is changed. `hgl-ai doctor --fix`, run as the forge service user,
   restores only the findings owned by provisioning. It prints each finding and restoration,
   then appends one JSON record per actual change to `HGL_STATE/forge.fixes.log`; a clean pass
   appends nothing. Each mutation is written as an intent in an atomic local pending file before
   it runs, then marked complete; after interruption, idempotent provisioning and each intent's
   own passing doctor check reconcile uncertain outcomes before publication. A missing or failed
   check retains the intent. Server-token intents use an explicit internal server identity, never
   a same-named client credential or aggregate check. A stable change ID and idempotent append make a retry after a lost
   hub response a no-op. The initial findings do not fail a successful repair:
   the recheck and repair or recording errors determine the exit.
   For the scheduled pass, run `hgl-ai doctor --fix --watch` with a hub
   credential that can consume `forge-doctor` ticks and append that log (the `forge-backup`
   role has both grants). A tick stays unacknowledged when repair, recheck or recording fails.
   Deploying the watcher and adding the schedule are operator steps, for
   example `hgl-ai schedule add forge-doctor --every 1h`.
3. **Deliver.** On each consuming host, as the bridge's own user, `hgl-ai forge credential
   install --from - --attest FILE` takes the token on standard input (never as an argument) and
   the attestation `provision` wrote beside it (`<token file>.attest`). The attestation is the
   forge's own record of the scopes it issued the token with, read back from its table and
   bound to the token by its SHA-256, its last eight characters (the forge's handle for the
   row), its user and its role, all under an Ed25519 signature of the hub's issuer key. `provision`
   makes the key once (`attest.seed`, the service user's, 0600; its public half `attest.pub` is
   published from the seed again on every run) and prints the public half, which
   each host that holds a credential sets as `attestation_key`; nothing is accepted that the key
   did not sign, so editing the scopes breaks it. It holds no secret. A token whose attestation
   is missing or no longer verifies (a run stopped before it, a table that could not be read, a
   token from before attestations) is attested by the next `provision`, found by its last eight
   characters.
   The command refuses, and writes nothing, unless the attestation names this token, this user
   and role and lists nothing beyond the row. It then checks that the token is that user's and
   has its row's rights and no others, and only then writes it to
   `[forge_install.credential] file` (mode 0600) and makes Git read it through a credential
   helper in an included configuration file: no token is in a Git configuration or a process
   argument. The include has one section for the Git origin of each configured
   repository's clone URL (repositories on other hosts or prefixes each get their own). A host
   that installed with an earlier version has its include under another name, and a token may
   have moved to another path: once the new include is in place, each section of another listed
   include that this command wrote (its first line says so) is retired when it is for one of
   these origins or its helper reads this token file; the include is unlisted and removed when
   every section goes, and rewritten with the rest when some are for other origins that read
   other tokens. A listed include is read where Git reads it: `~/` is the
   home directory and a relative path is relative to the configuration file that lists it
   (`git config --show-origin`), not the working directory; one whose file is not known, or
   `~user/`, stops the install. A path that follows the destination through its atomic
   replacement (`dir/./name`, a symbolic link, the same directory under another name such as a
   bind mount, with the same final name) is the destination and is kept; a separate hard
   link to it is the same file only until the replacement, so it is retired like any earlier
   include. The Git value that was listed is the one unset, and it is kept exactly: the listing is read
   NUL-delimited (`git config -z --show-origin`), so a value that ends in a newline or white
   space, or differs from another only by that, names the file it names. A section is retired for its token
   only when a `helper` value, parsed as Git parses it (quotes, escapes, comments), reads the
   token file: text in a comment or another key does not count. A listed include that is
   absent is skipped (Git skips it), and one that cannot be read or decoded stops the install
   before the token is placed. Sections are split as Git reads them: a line that starts (indented or not) with
   `[` opens one, and only `[credential "<origin>"]` sections of `name = value` lines are
   understood. A file this command wrote that holds anything else (another section, a comment,
   a continued line) refuses the install before anything is written, naming the file. The
   include already at the destination pathname is read the same way before it is replaced:
   one this command did not write, or one it cannot split, refuses; sections in it that the
   new include does not replace are carried across. If the global Git configuration cannot be
   read (anything other than the key being unset), the install stops before it changes a file. A file that merely shares a
   name prefix, an include for another token and origin, and any file this command did not write
   stay. A confined turn has neither the file nor the configuration.
4. **Check.** `hgl-ai doctor`. `forge upgrade --to X.Y.Z` stays on the line and goes
   forward: it keeps the running binary where a rollback finds it, dumps the data, stops the
   service, switches, restarts, and checks that the process answering is the new executable. On
   any failure after the stop it links the previous binary back, restarts the service (so a new
   process left running is replaced) and checks that the process answering is the previous
   executable; the error says whether that worked (`ROLLBACK FAILED` when it did not). A new LTS line is the owner's
   decision.
5. **Backup and reconcile (FORGE-15).** When `[forge_install.backup]` is configured:
   - `hgl-ai forge backup` and the `forge-backup` watcher take a database snapshot and,
     on a shared host, archive JetStream. Set `hub_store_dir` to the absolute path of the
     live store if Forge runs under a different user. The backup service user needs read
     access to the store and permission to signal NATS. The live file copy briefly pauses
     NATS and logs its pause and resume. Both backups verify the expected JetStream files
     and compare the archived file sizes with the source before publishing to
     `off_host_dir` and updating `latest.json`. `hgl-ai forge backup --install-timer`
     installs an hourly systemd timer (`<product>-backup.timer`).
   - `doctor` checks `latest.json` and fails when the newest dump is missing, corrupt,
     or older than `max_dump_age_secs` (default two hours).
   - Landing (the Forgejo provider, hgl-ai#834) makes the merge commit itself. It stages the
     commit on the second host (`mirror_url`) as `refs/landing/<pr>`. It then moves the
     forge's `main` from the exact base the gate passed, with the lander's token
     (`[forge_install.credential] file`, `role = "lander"`). It moves the second host's
     `main` and uses the same lander token to mark the pull request merged by that
     commit (`manually-merged`, which each repository must allow). It deletes
     `refs/landing/<pr>`, since both `main`s now hold the commit. Only then does it
     acknowledge (`landed.log`, `landed`). A landing stopped after the forge's `main` moved
     is finished by the next `gh land` of that head. Without `[forge_install.backup]`
     nothing lands.
   - After a restore, `hgl-ai forge reconcile` keeps landing fenced until it finishes:
     ensures issue/PR numbering is above every hub record, task tree and staged ref (stopping
     with `cannot satisfy` when the provider cannot), sets forge `main` to the second host's,
     verifies recorded landings in Git, closes open PRs whose head is in `main`, reconciles
     `public` and the release record against GitHub's `main`, takes up staged refs (opening
     `recovered/<change>` PRs for orphans), and lists missing hub-recorded items for the
     controller.

What each user's token holds (FORGE-4). Every token also reads its own user.

| Role | Scopes | Repository permission | Moves `main` |
| --- | --- | --- | --- |
| `bridge` (one per bridge host), `coordinator`, `service` | `write:repository`, `write:issue` | write | no |
| `builder` | `read:repository`, `read:issue` | read | no |
| `lander` (exactly one) | `write:repository`, `write:issue` | write | yes |
| `release` | `write:repository` | write | no |
| the owner (`[forge_install] owner`) | all, in `admin_token_file` | administrator | by the lander's rule only |

**Contexts (FORGE-19).** The provider owns its address and credential delivery on each host.
`doctor` runs the provider's probe, `hgl-ai forge probe` (can the credential file be opened,
does it hold a token the install accepts, can a fleet repository be fetched with the host's
own Git configuration, can the port be read, can a connection be made to the forge's address at all, below HTTP and with no
credential), in each context that consumes the forge on the
host: always the bridge's own, and a turn's through `seat_launcher`, the command line that
runs a program the way a turn is run (an unconfined host: `["/usr/bin/env"]`). The bridge's
probe runs as the caller, so the caller must be the user the credential belongs to; a
privileged `doctor` reads what the bridge cannot, and fails the identity check instead of
passing for it (`sudo -u <user> env HOME=<its home> hgl-ai doctor`).

| `seat_access` | The bridge cannot open its credential, hold an acceptable token, fetch or read the port | A turn cannot fetch | A turn can open the credential, fetch or read the port | No `seat_launcher` |
| --- | --- | --- | --- | --- |
| `interim` (a turn fetches) | fails | fails | healthy | fails |
| `confined` (after cut-over) | fails | healthy, when the bridge's probe passes | fails (also if it only reaches the address) | fails |

A credential file that can be opened but holds no acceptable token (mode, form) is reported
as that, not as unreadable; a turn that can open the file fails the confined host whatever the
file holds. A host that configures the forge and has neither a server nor a credential fails.
Reachability is measured on its own, so a turn that reaches a private forge but cannot log
in is not mistaken for one with no route; a connection to the web address, the API
address or any repository's Git address (HTTP, `ssh://` or scp-style SSH, or `git://`) is a
route, so a confined turn that reaches any of them fails; a Git address is measured where Git would go in
that context (its `url.<base>.insteadOf` rewrites applied, read with `git ls-remote
--get-url`); an SSH address is measured where SSH's own configuration
takes it (`HostName` and `Port`, read with `ssh -G` in that context, given the port, the target and
the remote command Git gives ssh, `git-upload-pack '<path>'`, so a `Match` on the command reads
as it will in the fetch); one Git does not
expand, a remote-helper address (`<transport>::<address>`), an ssh:// address with a `%` (Git decodes only an ssh:// URL, before it splits it)
or a `/~user` path (an scp-style address is read as it stands, `host:/~user/x` being
`~user/x`; an scp-style address is always SSH, never taken at its literal host), a replaced ssh program (`GIT_SSH`, `GIT_SSH_COMMAND`, `core.sshCommand`), a jump host or proxy command, or an
`ssh -G` that does not answer, has no known destination. An address of a kind the probe cannot test, with nothing else
connecting, is "route UNKNOWN", which fails a confined host as well. A skill or a prompt names no forge address and no credential path; a test scans `skill/` and
the bridge's prompts for the install's keys, the credential's file names, the API path and
the product's names. The real seat sandbox launchers (macOS Seatbelt, a Linux container) are
wired through `seat_launcher` and are not exercised by this repository's tests.

`doctor` fails when:

- the service does not answer the owner's token, or runs another LTS line than `lts_line`;
- its version is behind the latest of the line in `releases_url` (a warning when the
  listing cannot be read);
- `main` protection differs from its `[forge]` configuration (or the lander-only default);
  the code owner does not administer a repository; a user is missing, is an administrator
  without being the owner, or has another permission than its row, or the forge has no permission record for it on a repository
  that exists;
- a token is refused, belongs to another user, or has a right outside its row, or a probe
  gets an answer that is not the scope's own (a missing resource, a throttle, a server error:
  ambiguous means failed);
- a context fails as the table says.

A token's scopes cannot be read back with the token (the forge lists them only against the
user's password), and no request can show every scope without risk of changing something. So
there are three checks. On the forge's host `doctor` reads the forge's own record, the
`access_token` table of its SQLite database (read-only, by `sqlite3`): every token of every
provisioned user, wherever it is held, may hold its row's scopes and nothing beyond, and an
empty scope list (the forge's oldest `all`) fails. That is the authoritative check; when it
cannot be made (another database, no `sqlite3`, an unreadable file) it fails and does not
pass. On a token's holder, and in `credential install` before a token is placed, the
attestation above supplies the whole scope list and `doctor` fails a token that has none that
names it (a holder cannot read the table, and the probes alone never establish the full list).
Probes then ask the forge: for each scope, one request that is refused for want of the scope (403) and
otherwise answered in one way (a read: 200; a write: a rejected empty body, or a thing that
cannot exist). They cover the read scopes of repository, issue, organization, notification
and package, and the write scopes of repository, issue, organization, user, admin and
notification. The scopes `read:admin`, `write:package`, `misc` and `activitypub` have no
probe that cannot change anything (a delete of a package that exists would succeed), so the
probes say nothing of them: only the table and the attestation do, and the probe result names
them as unprobed. The owner's token is never used for a probe.

**API limits.** Nothing limits a fleet user's requests: `[quota]` (storage) is off, and
the 15.0.12 binary has no setting for a request limit.

**Database: SQLite, WAL.** A one-off benchmark (`ci/forge-sqlite-bench.py`, removed in
hgl-ai#1448) measured write transactions (one issue, comment and action row each,
`synchronous=FULL`, a full fsync per commit) in one and in several processes. On the
development Mac, SQLite 3.54.1, one writer took 235 per second (median 4.2 ms, p99 6.0 ms),
four 229, sixteen 215. The fleet's load is tens of pull requests and hundreds of comments a
day, under one write a minute. At one write a second (86,400 a day, about a hundred times
that) SQLite would be at under half a percent of what it took. With sixteen writers saturating
it, one waited up to 5.5 s: contention shows only at the saturation point, which the fleet is
far from. This measures the engine on that Mac's disk, not the forge on the hub's; the
integration tier measures the forge itself. Choose another database (`database =
"postgres"`, whose connection settings are the owner's to add to `app.ini`) when the
measured rate of the hub's own load approaches a tenth of the saturation figure.

The forge's own commands were checked on Linux against Forgejo 15.0.12 in the review of
hgl-ai#858: the four secret generators, migration, admin user create and list, raw token
generation with each role's scopes, and `dump`. The integration tier (`forge-integration`,
needs `forgejo`, `git` and `sqlite3`) creates a fresh organization and repository, adopts the
built-in owner team, creates a write team and label, proves a second provision sends no writes, covers real pushes for each row, checks `doctor` after
a fresh provision and after a hand protection change is put back, and checks that configured
status names are not enforced. It also covers `doctor` departures, the token table read by the
scope check (clean, then failing on an over-scoped token), and an adopted forge with a custom
database and repository root through a restart (the repository read back through its API record
and a clone). The `access_token` table's columns are those
of Forgejo 15's schema as the check expects them, and are confirmed only by that test. Not
exercised by any test: the seat sandbox launchers, and `forge credential install` against a
real Git (its credential helper is written, not run).

## Console (hub host)

The installation network profile (`crates/config/examples/install-network.toml`, gone with v2)
lists the defaults. On macOS the seat profile uses the port in `hub.url`.
Builder steps deny the local `egress.proxy_port`. Doctor uses
`egress.registry_probe_host` for the fetch reachability check on TCP 443.
The registry name selects the probe destination and grants no access.

The console (docs/owner.md) serves the owner over HTTPS at a stable name, as its
own hub user `console`.

1. **Name and TLS.** Set `console.url` to the public HTTPS origin, including its
   port if needed. `console.listen` selects the backend. Plain HTTP requires a
   loopback address. For direct TLS, set `tls_cert` and `tls_key` on the console.

   The telemetry page connects to `console.websocket_path` on that same origin.
   With hub-user authentication, the installer renders a loopback-only WebSocket
   listener on `server.websocket_port` and allows the console's origin. The native
   NATS listener uses `server.listen` and `server.port`. For example:

   ```sh
   hgl-ai server install --console-url https://console.example.test:9443 \\
       --console-listen '[::1]:9080' --websocket-port 5123 \\
       --websocket-path /telemetry/view --console-user "owner@example.test=Owner"
   ```

   Run the proxy commands printed by the installer. A fresh root install shows
   them in the printed plan. On reinstall the server-account step prints them
   after reading its private configuration.
   The page reads as hub user `viewer`, whose credential the installer records
   in `console.viewer_credential`.
2. **Users.** `[console] users`, one entry per person, keyed by email:

   ```toml
   users = [
     { email = "owner@example.com", handle = "This Dude", github = "<login>",
       apple = "<relay>@privaterelay.appleid.com" },
     { email = "second@example.com", handle = "Two" },   # Apple and Google by this email
   ]
   ```

   `handle` is the name the user signs with (OWN-10). `apple` and `google` default to
   `email`; set `apple` when Apple hides the address behind a relay. Without `github`,
   a GitHub account whose verified emails include `email` signs in as the user. Edit
   the list, then restart the console service; `doctor` fails on the earlier forms
   (`"hhenson"`, `{ id, handle }`) and names the email to add.
3. **GitHub OAuth app** (github.com → Settings → Developer settings → OAuth Apps → New):
   homepage `https://<name>`, callback `https://<name>/auth/github/callback`. Put the
   client id in `[console.github] client_id` and the client secret in
   `~/.config/hgl-ai/console/github.secret` (mode 0600). The console asks for
   `user:email` (read-only) to match a user without a `github` login.
4. **Sign in with Apple** (developer.apple.com → Identifiers): an App ID with Sign in
   with Apple, a Services ID for the console with domain `<name>` and return URL
   `https://<name>/auth/apple/callback`, and a key with Sign in with Apple. Put the
   Services ID, team id and key id in `[console.apple]`, the `.p8` key in
   `~/.config/hgl-ai/console/apple.p8` (mode 0600).
5. **Google** (console.cloud.google.com): a project; APIs & Services → OAuth consent
   screen (External or Internal, scopes `openid` and `email`, the users as test users
   while it is in testing); Credentials → Create credentials → OAuth client ID → Web
   application, authorised redirect URI `https://<name>/auth/google/callback`. Put the
   client id in `[console.google] client_id` and the client secret in
   `~/.config/hgl-ai/console/google.secret` (mode 0600).

   One of GitHub, Apple or Google is enough.
6. **Notifications** (`[[console.notify]]`, tried in order): an ntfy topic URL (a
   hard-to-guess topic, or a token in `token_file`), a Slack incoming webhook URL in
   `webhook_file`, SMTP as the last resort (without `to`, every user's `email`).
   Secrets in mode-0600 files.
7. `hgl-ai doctor`, then open `https://<name>/signin`: a provider once, then register a
   passkey; later sign-ins use the passkey. A new device: a provider again.

The console's credential and secrets belong to the server user; `doctor`, run as
the client user, checks that it (and so its agents) cannot read them. It finds the
server user and its home from the hub's system unit (`User=`, `HOME`). With
`--client-user NAME`, `doctor` as you checks the server side only and points at
`sudo -u NAME env HOME=<its home> hgl-ai doctor`; there it finds the bridge without a
login session (`/run/user/<uid>`) and the CLIs.

`client install` and `doctor` find each agent CLI the same way: the bridge unit's
recorded `PATH`, the CLIs' native directories, `~/.local/bin`, then the caller's `PATH`. `install` prints a `skill:` line for every
runtime, written or skipped with the reason.

## Agents

The bridge starts headless turns by itself when notes arrive, for every seat but
an interactive controller. The controller is interactive by default; with
`hgl-ai seat add controller --role controller ... --headless` (`headless = true`) the
bridge serves it too (OWN-7) and no session waits for it. An interactive session
for a seat, for example the controller:

```sh
hgl-ai agent start controller      # tmux session hgl-controller
hgl-ai agent attach controller
hgl-ai agent stop controller
```

The session starts the seat's runtime with its model and effort in
`<work_root>/<seat>/_interactive` (`--cwd` overrides), with `HGL_AI_SEAT`,
`HGL_AI_ROLE`, `HGL_AI_TASK_DIR` and `TMPDIR` set.

Each CLI must be signed in once by its user (`claude`, `codex login`, `agy` — with
`AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1 agy` on macOS —, `kimi login`).
`doctor` reports a CLI that is installed but not signed in, and for `codex`
whether it applies the turns' permission profile (`codex profile`) and loads its
`config.toml` under `--strict-config` (`codex config`).

Doctor and usage probes run only for configured seat runtimes, including
fallbacks. Before starting a CLI they check for a credential in the role's
environment or its credential file. The file locations for subscription
logins are `.credentials.json` in the Claude config directory, `auth.json` in
the Codex home, and `antigravity-oauth-token-unified` (agy 1.6) or
`antigravity-oauth-token` (agy 1.5) in the agy usage directory.
Doctor checks `gh`
for the configured bot token, a GitHub token in the environment, or an inline
token for the active github.com account in `gh/hosts.yml`. Operator commands such
as `hgl-ai gh land` let `gh` use its normal login, including the OS keyring.
An unattended seat runtime reports `not signed in` when there is no file or
environment credential. On such a Mac, leave that runtime out of the seat's
primary and fallback bindings. Unattended CLIs run without a controlling terminal
and read a finite pipe. Browser helpers are disabled. Before an agy turn or
quota probe, the launcher runs `agy models` to check the login. Both commands
use noninteractive headless mode, and on macOS set
`AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1` (as does `doctor`).

## Proxy builders

A Windows host is built from a Linux or macOS host over ssh (`docs/build.md` §2a); it
runs no hgl-ai.

1. On the remote: the OpenSSH server, key authentication for the proxy's user, `git`
   and the toolchains on that user's `PATH` (Rust, CMake, Ninja, MSVC as the recipes
   need), and a work directory.
2. On the proxy: an alias in `~/.ssh/config` that logs in without a prompt
   (`ssh winbox exit` works), then in `config.toml`:

   ```toml
   [[builder.remote]]
   platform = "windows"
   ssh = "winbox"
   work_dir = "C:/hgl-ai/work"
   shell = "powershell"
   ```

3. Restart the builder service. `hgl-ai builder list` shows the remote with `via
   <proxy>`, its reachability, free disk and tool versions.

The alias and directory stay in the proxy's file, never on the hub.

The pre-check rule writer uses a separate owner-held `precheck-rules` NKey. Generate
its seed in the owner's account and register only its public key with
`server user add --role precheck-rules --nkey`; the installer writes no seed.
The controller applies proposed files with that credential. Isolated accounts are
required for the write boundary.


### Judgement model service

1. Upgrade the hub with `hgl-ai server install` to provision the mailbox and grants.
   Use the role-account layout to enforce JetStream reply isolation (hgl-ai#141).
   Issue a separate credential with `hgl-ai server user add precheck --role precheck`.
   Install it with mode 0600 in the bridge user's account.
2. Set matching `[precheck]` model names and named bindings in the coordinator's
   and bridge user's configurations. The following configuration selects one model.

   ```toml
   [precheck]
   models = ["fast-review"]
   shadow = true

   [precheck.bindings.fast-review]
   runtime = "claude"
   model = "claude-haiku-4-5"
   ```

3. Set `precheck.credential_file` in the bridge user's configuration and run
   `hgl-ai bridge run --seat precheck` alongside the ordinary bridge under that
   user. Use the ordinary host credential for the seat lease and usage and the
   service credential for the mailbox. Run `hgl-ai doctor` as the bridge user
   to check the credential and saved CLI logins. Restart the bridge service and
   coordinator after changing their bindings.

A Claude provider profile reads its private env file as the bridge user. Set its
mode to `0600`, use a separate Claude configuration directory, and keep the env
file outside task and clone writable roots. `hgl-ai doctor` validates the file
and sends a one-token request to the configured provider; it does not print the
provider response. Add a seat with `hgl-ai seat add --profile NAME` alongside
its runtime and model or tier. For a separate Claude or Codex account use a login profile with `config_dir`; `doctor`
checks its private directory and prints sign-in commands. Login profiles require
Linux. A daemon without access to the login keychain can instead use a native
Claude profile with `oauth_token_file`. Run `claude setup-token` as the bridge
user and store only the token in a mode `0600` regular file owned by that user,
outside task and clone writable roots. The bridge loads it per turn and `doctor`
checks it without printing it. Client installation leaves the file in place and
does not put its value in a service definition. See the profile examples in
`docs/design.md`.

To sign a new login in from a remote terminal, as the bridge user, add its
`[profile.NAME]` table, then create the directory and sign in with the
runtime's device flow. Each command prints a URL and a code to open in any
browser:

```sh
dir="<bridge-config-dir>/logins/codex-b"
mkdir -p "${dir%/*}" && mkdir -m 700 "$dir"
env -u OPENAI_API_KEY -u CODEX_API_KEY CODEX_HOME="$dir" codex login --device-auth
env -u OPENAI_API_KEY -u CODEX_API_KEY CODEX_HOME="$dir" codex login status
hgl-ai bridge handover
hgl-ai seat add w5 --role implementor --runtime codex --profile codex-b --model MODEL
```

A running bridge reloads seat edits only: after adding the `[profile.NAME]`
table, hand the bridge over so it loads the profile before a seat names it.
The CLI reads its skills from the profile's directory: once the seat is added,
rerun `hgl-ai client install` to write the hgl-ai skill there. `doctor` warns
while it is missing.

For Claude use `CLAUDE_CONFIG_DIR="$dir" claude auth login` with
`CLAUDE_CODE_OAUTH_TOKEN`, `ANTHROPIC_API_KEY` and `ANTHROPIC_AUTH_TOKEN`
unset. `agy login --no-browser` signs in the native agy login only; agy has
no login profile yet (hgl-ai#2453). On macOS run
`AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1 agy login --no-browser`: without it agy
writes the Keychain, which the bridge cannot read, and its seats report not
signed in. `seat add` and `config check` refuse the
profile until its directory is signed in.
