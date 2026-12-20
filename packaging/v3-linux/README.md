# Linux v3 hub bootstrap

Operator only, after review. The existing unprivileged service login needs
linger, a running user manager and noninteractive sudo access **as that
login** from the SSH operator. No root session, account changes, v2 tools,
Forge provisioning, migration, dispatch or landing setup.

## Stage

Build on a compatible Linux builder from the reviewed checkout. The binary
embeds that revision's `contracts/*/hub.toml` and links the kit.

```sh
cd packaging/v3-linux
cargo build --release --locked
```

Stage the resulting `hgl-v3-linux` at an absolute path executable by the
service user. Use a trusted operator-owned directory and binary with no
other writers. Check the staged digest against the reviewed build. The
target needs systemd, loginctl, getent, ss, df, curl and a root-owned
`nats-server` in the system or local bin directory (tested with 2.15.3).
The existing user home must contain these user-owned directories without
symlinks or group/other write access.

- `.config/systemd/user`
- `.local/share/hgl-v3/nats` (empty at first install)
- `.local/state/hgl-v3/logs`

Create an operator-owned 0600 TOML profile outside the checkout. Use the
private reservation in #2675 comment 96024. Never include credentials.

| Field | Value |
| --- | --- |
| `machine`, `account`, `home` | Strings matching remote `uname -n`, service login and absolute registered home |
| `uid` | Numeric service UID |
| `hosts` | Nonempty array of distinct fleet host tokens for per-host identities |
| `listen` | Private IPv4 string on the encrypted fleet network, including shared address space |
| `client`, `local`, `monitor` | Three distinct reserved integer ports above 1023 for NATS, loopback WebSocket and loopback HTTP |
| `memory_mib`, `file_mib` | Positive integer JetStream limits of at least 64 MiB each, within free resources. Leave headroom for v2 and logs. |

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
the user manager and enables only `hgl-v3-hub.service`. A changed config
restarts that service. It applies the kit layout and runs verification.
`verify` checks the running generation, health and limits, stream and bucket
settings, every identity's authentication, unit reads and a denied operator
consumer lookup. No verification message enters a stream.

For #2412/#2426, all paths below are relative to the service home.

- `.local/share/hgl-v3/nats/` holds `nats.conf`, `nats.pid`, `store/`,
  `admin.cred` and `credentials/<identity>.cred`. Keep the admin seed on
  the hub. Deliver only the required identity file to each consumer through
  private staging. Distribution is separate.
- `.config/systemd/user/hgl-v3-{hub,builder,tester}.service` logs to
  `.local/state/hgl-v3/logs/<role>.log`. The hub runs the detected server.
  Builder and tester stay disabled and stopped. Their future entry points
  are reviewed no-argument executables in `.local/share/hgl-v3/bin/`
  named `builder` and `tester`. Enabling them ends this bootstrap phase.
- After interruption rerun the same invocation. Restore missing issued keys
  from private backup. Investigate collisions without deleting the store.
  To back out, run `systemctl --user disable --now hgl-v3-hub.service` in
  the same service user manager. Keep its files.
- Rebuild and apply for changed grants or host lists. The renderer drops
  removed identities from NATS and leaves their private files for recovery.
  The kit currently grants common reads as tracked by #2479. When its layout
  takes unit manifests, include those inputs in the embedded contract set.
  No extra test grants are added here.

Redacted handoff example (fill from actual output only)

```text
Reviewed revision <sha>. Preflight <result>. Hub <active or failed>.
Health and bounds <result>. Streams and buckets <result>, <count> created.
Authorized <count>, denial <result>. Builder and tester <status>.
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
sh -n install.sh
cargo fmt --check
cargo clippy --locked --all-targets --features integration -- -D warnings
cargo test --locked
cargo test --locked --features integration
```

Integration uses scratch directories, stub SSH, curl and a local
`nats-server` on ephemeral ports. No live SSH, sudo or systemd changes.
