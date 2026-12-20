# Linux v3 hub bootstrap

Operator only, after review. The existing unprivileged service login needs
an existing nologin shell (`/usr/sbin/nologin` or `/sbin/nologin`),
linger, a running user manager and noninteractive sudo access **as that
login** from the SSH operator. No root session, account changes, v2 tools,
Forge provisioning, migration, dispatch or landing setup.

## Stage

Build on a compatible Linux builder from the reviewed checkout. The binary
embeds that revision's `contracts/*/hub.toml` and links the kit. Derive the
local package lock from the same revision's kit and workspace pins before
building or testing. Use a builder with those dependencies cached.
`lock.sh` checks the generated lock against the reviewed SHA-256 digest.

```sh
cd packaging/v3-linux
sh lock.sh
cargo build --release --locked
```

Stage the resulting `hgl-v3-linux` at an absolute path executable by the
service user. Use a trusted operator-owned directory and binary with no
other writers. Check the staged digest against the reviewed build. The
target needs systemd, loginctl, getent, ss, df, `/usr/bin/curl` and a root-owned
`nats-server` in the system or local bin directory (tested with 2.15.3).
All ancestors of the service home must be root-owned directories.
The login must own its home and these existing directories. None of these
paths may include symlinks or allow group or other writes.

- `.config/systemd/user`
- `.local/share/hgl-v3/nats` (empty at first install, same filesystem as its parent)
- `.local/state/hgl-v3/logs`
- `work`

Create an operator-owned 0600 TOML profile outside the checkout. Use the
private reservation in #2675 comment 96024 and limits in comment 96071.
Never include credentials.

| Field | Value |
| --- | --- |
| `machine`, `account`, `home` | Strings matching remote `uname -n`, service login and absolute registered home |
| `uid` | Numeric service UID |
| `host` | Single Linux fleet host token for both the bridge setting and its identity |
| `listen` | Private IPv4 string on the encrypted fleet network, including shared address space |
| `loopback` | Local IPv4 string for the monitor and reserved console port. Non-loopback addresses are rejected. |
| `client`, `local`, `monitor` | Three distinct reserved integer ports above 1023 for private NATS, future loopback WebSocket and loopback HTTP. Leave the WebSocket port unused until a console origin is configured. |
| `memory_mib`, `file_mib` | Integer JetStream ceilings of 4096 and 65536 MiB respectively, reducible to 64 each. Check free resources and allow headroom for v2, builds and logs. |

## Run

Use a pinned, noninteractive SSH config alias. Set the four shell variables
below privately (the profile and remote executable paths must be absolute).
Run from this directory. Stop on the first error.

```sh
set -e
./install.sh prepare "$SSH_ALIAS" "$ACCOUNT" "$REMOTE_BINARY" "$PROFILE"
./install.sh apply   "$SSH_ALIAS" "$ACCOUNT" "$REMOTE_BINARY" "$PROFILE"
./install.sh verify  "$SSH_ALIAS" "$ACCOUNT" "$REMOTE_BINARY" "$PROFILE"
```

`prepare` checks the host, user, resources, manager, files and listeners
without writing. `apply` takes the same directory lock, validates the
candidate with `nats-server -t`, installs private files by rename, reloads
the user manager and enables only `hgl-v3-nats.service`. A changed config
restarts that service. It applies the kit layout and runs verification.
`verify` checks the running generation, health and limits, stream and bucket
settings, every identity's authentication, unit reads and a denied operator
consumer lookup. No verification message enters a stream.

## First Linux profile and handoff to #2412/#2426

Start empty. The kit reads all 24 hub contracts, retains accounts without
users and provisions EVT, NOTE, REQ, REPLY and 17 document buckets. Only
the operator CLI and the following Linux processes get user keys.

- `rules`, `state`, `usage`, `forge`, `coordinator`, `lander`, `builder`, `tester`.
- One `bridge.<host>`. Keep the Mac bridge out until that host joins.
  Builder and tester are singletons under #2544. Keep Mac jobs stopped.
- `deploy` and `deploy-agent` have different NKeys for the same `deploy`
  identity. Only the service may hold an order signing seed. Signing,
  automatic rolls and host helpers are separate (#2667).

All paths below are relative to the service home.

- `.local/share/hgl-v3/nats/` holds `nats.conf`, `nats.pid`, `store/`,
  `admin.cred` and `credentials/<principal>.cred`. Keep the HUB admin
  separate from `operator.cred`. Deliver only each consumer's own file
  through private staging. Distribution is separate.
- `.config/systemd/user/hgl-v3-<role>.service` logs to
  `.local/state/hgl-v3/logs/<role>.log`. The hub runs the detected server.
  All applications stay disabled and stopped. Future reviewed no-argument
  entry points go in `.local/share/hgl-v3/bin/<role>`. The bridge gets
  `HGL_AI_HOST_FILE` pointing to `.local/share/hgl-v3/bridge/host.toml`.
  Complete worker configuration before enabling any application.
- `work/hgl-v3` and the sibling directories under `.local/share/hgl-v3/`
  (`tools`, `skills`, `logins`, `sessions`, `build`, `test`, `contracts`,
  `bin`, `bridge`, `nats`) are private. Same-UID processes still need cap
  confinement. Before admission verify login isolation, individual binding
  sessions and role grants as the service user. Never grant seats, builds
  or tests the shared parent, bridge state or NATS tree. Start at N=1 and
  stagger author and reviewer after checking aggregate headroom.
- After interruption, retry, revise or revert the candidate limits.
  The private `generation` file tracks the running server and both sides
  of a pending config rename. Preflight credits only authenticated JetStream
  usage. With the server stopped it requires the full budget free.
  Restore missing issued keys from private backup. Investigate collisions
  without deleting the store.
  To back out, run `systemctl --user disable --now hgl-v3-nats.service` in
  the same service user manager. Keep its files.
- **Read isolation is pending #2479.** The kit grants reads of all events,
  notes and identified buckets. It does not yet read `unit.toml`. Include
  those inputs when the kit takes them, rebuild and apply with applications
  stopped. Verify allowed and denied reads against `consumes` before relying
  on isolation. Keep the same host and issued keys during reconciliation.

Redacted handoff example (fill from actual output only)

```text
Reviewed revision <sha>. Preflight <result>. Hub <active or failed>.
Health and bounds <result>. Streams and buckets <result>, <count> created.
Authorized <count>, denial <result>. Bridge and other applications <status>.
Shared reads pending #2479. Linux singleton builder and tester only (#2544).
```

## Provenance and checks

Adapted from `564092aba6cbcb1e934fbae7079941e4eb86914e`.
`packaging/hub-deploy/{bootstrap,common}.sh` supplied plan/apply/verify,
clean environment, private input and path checks. `crates/install/src/system.rs`
supplied service ordering and readiness, `service.rs` the restart, log and
user-unit template, and `nats.rs` the PID, store and loopback WebSocket
rendering. Omitted root provisioning, sudo policy, downloads, token prompts,
system units, paired handover, proxy, launchd and v2 rights. The kit owns
credential format, grants and provisioning. No v2 crate dependency.

```sh
sh lock.sh
sh -n install.sh
cargo fmt --check
cargo clippy --locked --all-targets --features integration -- -D warnings
cargo test --locked
cargo test --locked --features integration
```

Integration uses scratch directories, stub SSH and user manager, curl and
a local `nats-server` on ephemeral ports. It restarts after an interrupted
config change and checks data, keys and layout drift. No live SSH, sudo or
systemd changes.
