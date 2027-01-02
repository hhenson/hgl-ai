# Mac SSH bootstrap

The owner runs one privileged SSH command. Later starts use only the existing
role grants. No GUI, broker, vendor login or grant changes required.

1. Verify the reviewed script and profile offline. Stage them in a private
   owner directory as `bootstrap.sh` and `profile`. Record both SHA-256 values
   independently. Select an existing complete Git installation accessible
   to both roles, including its HTTPS helpers. Homebrew symlinks and Apple
   hardlinks are supported. Neither role may own or write any part of the
   link chain. After both checks each role runs `git --version` offline.
   Keep protected inputs free of symlinks and ACLs.
2. As the build user stage the complete native Rust distribution offline in
   `$HOME/toolchain`, including libraries and real executable `bin/cargo` and
   `bin/rustc` (no download shims). Set the toolchain and bin directories to
   0700. No owner caches or shared writable tool paths.
3. Use a private 0600 profile. Both homes are 0700 under an existing
   root-owned 0755 `/Library/<parent>`.
   Supply these lines in order, replacing brackets locally. Use simple ASCII
   names and absolute paths without spaces. Parent and both underscore-prefixed
   role names include `v3`. UIDs are distinct existing hidden role IDs in
   450–499. Supply a bare nats or tls endpoint without user info or query.
   Never stage secrets in this file.

```text
host=<scutil --get LocalHostName>
seat=<bridge user>
seat_uid=<expected UID>
seat_gid=<expected primary GID>
seat_home=<absolute home>
build=<build user>
build_uid=<expected UID>
build_gid=<expected primary GID>
build_home=<absolute home>
git_dir=<directory containing git>
min_free_kib=<positive storage budget>
endpoint=nats://<DNS name>:<port>
```

## One owner invocation

From the private staging directory over SSH, with noninteractive root sudo
and the two trusted digests in `script_sha` and `profile_sha`, run once.

```sh
sudo -n /usr/bin/env -i PATH=/usr/bin:/bin:/usr/sbin:/sbin /bin/sh -efu -c '
    umask 077
    library=/Library
    d=$(mktemp -d "$library/.v3-install.XXXXXXXX")
    cleanup() { rm -rf "$d"; }
    trap cleanup EXIT
    trap "exit 130" INT TERM HUP
    cat ./bootstrap.sh > "$d/bootstrap.sh"
    cat ./profile > "$d/profile"
    cd "$d"
    hash=$(shasum -a 256 bootstrap.sh)
    [ "${hash%% *}" = "$1" ] || exit 1
    hash=$(shasum -a 256 profile)
    [ "${hash%% *}" = "$2" ] || exit 1
    chmod 755 bootstrap.sh
    "$d/bootstrap.sh" apply
    "$d/bootstrap.sh" verify
' sh "$script_sha" "$profile_sha" </dev/null
```

Only protected, verified copies run. Use `plan` in place of both calls to
inspect only. On interruption repeat with the same inputs. Existing launchers
and plists must match exactly. All four system jobs register with empty
queues. No application starts during setup.

## Later starts for #2412 and #2426

As the designated role, stage the reviewed executable at `$HOME/bin/<job>`
as a single-link 0700 file, then request activation. For example, set
`role`, `home`, `parent`, `job` and an absolute role-readable
`reviewed_program` path privately and run over SSH.

```sh
sudo -n -H -u "$role" /usr/bin/install -m 700 "$reviewed_program" "$home/bin/$job" </dev/null
sudo -n -H -u "$role" "$parent/launch-$job" start </dev/null
```

The persistent `queue-<job>/ready` request makes launchd keep the job
running under its role. Retry the start safely. Check application health
separately. Never replace a running program with this procedure.

- Seat role, `bridge` and `deploy`. Use the host-specific bridge identity
  and a separate deploy agent key. Automatic rolls await #2667 and a native
  Mac helper. Complete vendor sign-in separately (#2412).
- Build role, `builder` and `tester`. **Leave both dormant for #2668.**
  Only Linux runs them. After #2677, #2678 and #2680, stage their reviewed
  programs and identities and use `start-multi-host` instead of `start`.
  They use the offline toolchain and `CARGO_HOME=$HOME/cargo`.

Programs run without arguments. Use private `work/`, `logs/`, `cache/`,
`credentials/` and seat `logins/` under HOME. Bootstrap also prepares
`<parent>/cap-shares` (root-owned, mode 1770 for a shared role primary GID or
1777 when they differ) for `cap` host-wide admission when `[cap] shares_dir` is
configured. Use `HGL_V3_ENDPOINT` for
the single Linux client endpoint (#2675 comment 96071). Supply fresh 0600
kit credentials privately. Keep admin, operator and signing keys off the Mac.

## Provenance and test

Adapted from `564092aba6cbcb1e934fbae7079941e4eb86914e`, `crates/install/src/`.
Kept `macos-account.sh` ancestor checks, `macos-launchd.sh` inspection and
collision checks, `client/macos.rs` lock, rendering and redirected tests,
`client/macos-{install,test}.sh` identity checks, atomic publication and
doubles, and `system.rs` print-only planning. One staged script replaces
Rust emission. Uses descriptor lockf and four queue-driven jobs. Omits
UID allocation, account changes, agent migration, credential setup, live
hub checks and A/B handover. Run `sh units/install/mac/test.sh` on macOS
with a private TMPDIR. Only fixtures change. The integration tier of `install`
runs the same script on macOS.
