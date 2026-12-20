# Mac SSH bootstrap

For the operator after account provisioning. Use an authorized SSH session
with noninteractive root sudo for system LaunchDaemons. Role-only sudo cannot
perform that step. No GUI, network installation, hub, credentials or sign-in
needed. Do not change accounts, grants or existing jobs to make a check pass.

1. Verify the reviewed files offline. Under the existing root-owned 0755
   `/Library/<parent>` containing the two private 0700 homes, stage
   `bootstrap/`, `bootstrap/bin/` and this `bootstrap/bootstrap.sh` as root
   0755. Keep this location permanent. Use real directories and files, no
   symlinks or ACLs. Stage a root-owned 0755 Git executable under a trusted
   directory accessible to both roles. Use a standalone Git distribution
   with its helpers or an already provisioned system Git.
2. As the build user stage the complete native Rust distribution offline in
   `$HOME/toolchain`, including libraries and real executable `bin/cargo` and
   `bin/rustc` (no download shims). Set the toolchain and bin directories to
   0700. No owner caches or shared writable tool paths.
3. Put a private root-owned 0600 text file named `profile` beside the script.
   Supply these lines in order, replacing brackets locally. Use simple ASCII
   names and absolute paths without spaces. Parent and both underscore-prefixed
   role names include `v3`. UIDs are distinct existing hidden role IDs in
   450–499. Supply a bare nats or tls endpoint without user info or query.
   Never stage secrets in this file.

```text
host=<scutil --get LocalHostName>
seat=<bridge user>
seat_uid=<expected UID>
seat_home=<absolute home>
build=<build user>
build_uid=<expected UID>
build_home=<absolute home>
git_dir=<directory containing git>
min_free_kib=<positive storage budget>
endpoint=nats://<DNS name>:<port>
multi_host=none
```

With `script` set to the absolute staged script path, run on the target over SSH.

```sh
sudo -n "$script" plan </dev/null
sudo -n "$script" apply </dev/null
sudo -n "$script" verify </dev/null
```

Plan only inspects. Apply creates missing private directories and disabled
`org.hgl-ai.v3.{bridge,builder,tester,deploy}` definitions. Verify requires
that layout and reports pending components. On failure check the named step,
resolve the mismatch and rerun with the same inputs. Existing definitions
must match byte for byte. No job is unloaded or replaced.

## Remote start for #2412 and #2426

Stage each reviewed standalone executable or fixed launcher at
`bootstrap/bin/<job>` as root 0755. It runs without arguments, as the seat
user for bridge/deploy or build user for builder/tester. Use `HOME` with
`work/`, `logs/`, `cache/`, `credentials/` and seat `logins/`. The build
pair gets the offline toolchain first on PATH and `CARGO_HOME=$HOME/cargo`.
Use the single Linux client endpoint from #2675 comment 96071 through
`HGL_V3_ENDPOINT`. Supply fresh 0600 kit credentials privately. Keep admin,
operator and signing keys off this host. Finish vendor sign-in separately
(#2412).

- After configuring the host-specific bridge identity, run
  `sudo -n "$script" start bridge </dev/null`.
- For #2668 leave `multi_host=none`. Only Linux runs builder and tester.
  Do not issue Mac build or test credentials yet. After each unit supports
  multi-host routing (#2544 follow-ups), stage its reviewed configuration,
  set the protected field to `builder`, `tester` or `both` as appropriate
  and run the same start command for each released job.
- Use `start deploy` for the deploy **agent** with its own deploy key.
  Automatic rolls are pending #2667 and a native Mac helper. The Linux
  helper does not apply. This script grants no sudo access.

Recheck with `verify`. Loaded means registered with launchd. Check service
health separately. Rerunning start leaves a loaded job alone.

## Provenance and test

Adapted from `564092aba6cbcb1e934fbae7079941e4eb86914e`, `crates/install/src/`.
Kept `macos-account.sh` ancestor checks, `macos-launchd.sh` inspection and
collision checks, `client/macos.rs` lock, rendering and redirected tests,
`client/macos-{install,test}.sh` identity checks, atomic publication and
doubles, and `system.rs` print-only planning. One staged script replaces
Rust emission. Uses descriptor lockf and four disabled single jobs. Omits
UID allocation, account changes, agent migration, credential setup, live
hub checks and A/B handover. Run `sh packaging/v3-macos/test.sh` on macOS
with a private TMPDIR. Only fixtures change.
