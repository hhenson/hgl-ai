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
`hgl-ai`. Keep all profiles private. Never supply a seed on the command line.

1. On Linux use the **same** TOML profile as #2675. Its fields are
   `machine`, `account`, `uid`, `home`, `host`, `listen`, `loopback`,
   `client`, `local`, `monitor`, `memory_mib` and `file_mib`. Keep the
   running hub's 4096 and 65536 MiB ceilings. Run `install prepare` and
   `install verify` with the profile on stdin. Review drift before
   `install apply`. Only apply installs or activates the hub. An unchanged
   apply retains the running process, store, keys and application settings.
   Use this sequence with application units stopped and disabled. The
   operator key stays in the private hub credential directory. Shared reads
   remain broad pending #2479.
2. On macOS use the verified seat home and dormant launch jobs from #2663.
   Supply only that host's private 0600 bridge and deploy agent credentials.
   The Mac has no operator key. Keep builder and tester on Linux alone.
3. Feed `install stage` a separate TOML table. Set `machine` to the result of
   `uname -n`, `user` to the service login, `host` to the assigned hub label
   and `endpoint` to the client URL. For each reviewed entry point supply
   `[program."<role>"]` with absolute `path`, lowercase `sha256` and matching
   `unit.toml` path in `manifest`. Use `bridge.<host>`, `rules`, `state`, etc.
   Each service input must start with **no arguments**. Provide any required
   unit configuration in the reviewed launcher or its unit table. Only the
   Linux bridge unit exports `HGL_AI_HOST_FILE` automatically. Supply that
   variable in other launchers that need it.
4. The base is `.local/share/hgl-v3` under the Linux service home, or the
   Mac seat home. Staging installs private `bin/<role>` files, the launch
   aliases `bridge` and (on Mac) `deploy` for `deploy-agent`, and `hgl-ai`
   for `cli`. Units declaring commands also get the front's
   `units/<unit>/unit.toml` and `units/<unit>/bin/hgl-ai-<unit>`.
   Identical files are reused. Conflicting files stop installation. No
   application is enabled. Retry an interruption with the same inputs.
5. Stage selected seat adaptors and cap. Keep vendor programs private on
   the staged path or set their adaptor's program setting. Run
   `install login ACCOUNT --runtime RUNTIME --user USER` before adding a
   rules row. Claude uses a paste, others a device code unless given
   `--pasted`. A successful sign-in records the runtime, user and
   `login_dir` capability under `[install.logins.<account>]`. Native logins
   are limited to one per user and runtime. The host file is
   `bridge/host.toml` on Linux and `host.toml` on Mac. It contains paths,
   never seeds. The bridge supplies account reports and binding checks
   (#2684).
6. For an existing further user, `install root BRIDGE USER` **prints** the
   owner script. Review it first. Both dedicated logins must already share
   the places group. The second needs its private logins directory, host
   file, seat programs and confined-turn launcher. It gets no bridge.
7. Before landing, stage the contract tree under `contracts` and supply
   `[landing]` with `path` and reviewed `sha256` for a fresh root-owned
   policy outside the service home. Coordinator and lander get the same
   path. Check remote login, hook and Git rights through their health
   reports. Enable each reviewed service separately. Automatic rolls need
   the protected helper and compatible service manager (#2667, #2681, #2682).

`doctor [--json]` reports local checks and aggregates health for staged
units. Run it on the hub for service health. Missing or malformed reports
fail. The bridge checks use disposable files under the cap profiles and
require confined usage matching the selected login with available buckets
and observations no older than five minutes. Missing confined access,
including an unverified further user, fails closed. This does not prove
a specific binding can run or authorize work.

## Host changes

List other host labels in `other_hosts`. To revoke one, remove it from
that list and include it in `remove_hosts`. Quiesce senders first. Apply
revokes its access before purging only its addressed REQ subjects and
removing its issued files. Repeat the same inputs after interruption.

Singleton wildcard durables can cause JetStream 10100 even after a stop.
Before a future switch, quiesce asks and automatic work, settle effects
and replies, drain and disable both workers and prevent restarts. Apply
the reviewed per-host layout and keys for both hosts first. Only then run
`install switch --quiesced --effects-settled` with the profile. It refuses
singleton contracts, ambiguous ownership, outstanding pulls or work.
Run it again after interruption before starting any new reader. Preserve
the shared consumers. Verify addressed filters and grants and require the
worker replay proofs (#2677, #2678, #2680) before admission.

## Offline checks and validation

`install check-rights` reads TOML with `role` and a `[statuses]` map of
scope to observed status code. For a frozen private snapshot containing
`forge.zip` and `store/`, `install backup SRC DEST` copies to an empty
private directory on an operator-mounted off-host volume. Keep the printed
digest separately. `install restore SRC DEST MANIFEST_SHA256` verifies and
copies into an empty recovery directory. The operator provides the dump
and cold image. These commands never provision, stop or import a server.

Run `sh ci/v3-gate.sh install` from the checkout. Integration runs real
programs, played peers and disposable local JetStream servers, including
both 10100 conflicts and an interrupted retirement. No live host setup.
