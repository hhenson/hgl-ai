# Seat accounts on the Mac and Linux

Use `sh account.sh KIND LOGIN ACTION [SET]` for each account. Copy
`account.sh` and the Mac compatibility command `macbridge.sh` into each
role's `$HOME/golive`. Run there
as the named role with its own HOME. HUB uses the existing `lib.sh` and
`values`. BUILD uses `mac.sh` and `mac.values`. SEAT needs `mac.values` too,
including `REPOS` for its checkouts. Put Mac host, login, peer and expected
print settings in `values` on HUB and `MAC_AGY_LOGIN`/`MAC_CODEX_LOGIN` in
`mac.values` on SEAT, or pass them in the environment. Use the running main
commit on both hosts. Only HUB has an operator key.

## Add GPT beside Agy on the Mac

1. HUB configures `MAC_HOST`, `MAC_AGY_LOGIN` and `MAC_CODEX_LOGIN` (in
   `values` or the environment) and runs `sh macbridge.sh check`. Note the
   running commit, repositories,
   bridge key and current offers. The hub profile must include the Mac in
   `other_hosts`. Keep Agy's key, Git configuration, CLI and login in place.
2. BUILD runs `sh macbridge.sh build SET` on native arm64. Use the set of
   `mac.sh` for that commit. Pipe the verified set between the two roles.

       sudo -H -u BUILD sh BUILDHOME/golive/macbridge.sh pack SET |
         sudo -H -u SEAT sh SEATHOME/golive/macbridge.sh put set NAME

   The `VERSIONS` of the set of `mac.sh` must name `builder`, `tester` and `forge`.
   `build` takes each client from SET if present in its `bin`, else builds it.
   In a turn the relay serves `hgl-ai build log` and `hgl-ai test log` for the
   worker's own task and `hgl-ai issues find` and `hgl-ai issues show` through
   the forge client. These clients need no service, setting or credential on
   the seat. A set missing any of the three is refused by name.

3. On a **new** seat only, pipe the bridge credential from HUB directly to
   `sh macbridge.sh put cred` as SEAT. Feed a read-only Git configuration with
   the forge HTTP extraHeader to `sh macbridge.sh put forge` on stdin. Keep
   keys and headers off command lines and logs.
4. SEAT runs `sh account.sh codex codex-host-1 put < ARM64_CLI`, then
   `sh account.sh codex codex-host-1 check sets/NAME`. Supply a standalone macOS executable.
   The version probe uses an empty private home. No package manager is needed.
5. HUB uses `export ACCOUNT_HOST=host-1` for the following account commands.
   Run `sh account.sh codex codex-host-1 hold` and wait for the Mac to drain (#5684).
   Serialize all stage, sign-in and removal commands on this host.
6. SEAT runs `sh account.sh codex codex-host-1 add sets/NAME`. This places the program
   in the seat's `.local/bin`, stages both adaptors and leaves a running
   bridge in place. If the bridge binary differs, use the roll below.
   The owner runs the printed line from their terminal on the Mac or via
   `ssh -t`, opens the displayed URL and enters the device code.

       sudo -u SEAT -H env PATH=SEATHOME/.local/bin:/usr/bin:/bin:/usr/sbin:/sbin SET/bin/install install login codex-host-1 --runtime codex --user SEAT

7. HUB runs `sh account.sh codex codex-host-1 release` after sign-in, or immediately if the
   owner defers it. Hold again for a retry. Add `--reauth` for a new sign-in.
8. For this shared account, pipe a fresh SEAT reading into HUB after sign-in
   or reauthentication. Run the pipe from HUB with the Mac's SSH alias and seat
   paths. Both ends need jq. Only the host, login, runtime, print and OS user cross the pipe.

       ssh MAC sudo -n -H -u SEAT sh SEATHOME/golive/account.sh codex codex-host-1 reading |
         sh account.sh codex codex-host-1 rules --reading

   The hub keeps one usage record per runtime and print. Linux may have
   reported last. The preview uses those shared windows and the verified Mac
   user. Later previews can use plain `rules` with the existing guarded login.
9. Check the print, worker count, guards and diff.
   Run `sh account.sh codex codex-host-1 set` only after inspection.
   A stale edit stops the sequence. Earlier writes stand. Run `rules` again
   and inspect before retrying. Watch the first review and coding receipts.
   Coding that pushes needs a worker Git identity and write access. Check
   the seat's compiler and tools before assigning builds.

For Agy substitute `agy agy-host-1` for `codex codex-host-1` throughout.
The owner pastes Google's code with the printed `--pasted` line. For a
distinct account use plain `rules` in step 8 once the bridge reports it.
Agy keeps one native login per OS user. Run Agy rules again if a later hub
edit replaces the peer's review offers.

| Mac login setting | Peer setting and placement | Print setting | Default limits |
| --- | --- | --- | --- |
| `MAC_CODEX_LOGIN` (e.g. `codex-host-1`) | `CODEX_LOGIN` in matching GPT offers, including review and impl | `MAC_CODEX_PRINT` or `CODEX_PRINT` | all, week 98% |
| `MAC_AGY_LOGIN` (e.g. `agy-host-1`) | `AGY_LOGIN` in Gemini review offers | `MAC_AGY_PRINT` | gemini, 5h 97%, week 95% |

Each starts with two workers. The hub uses one guard per distinct matching model.
Codex can report both `all` windows. A weekly guard needs only `week`.
Set `MAC_CODEX_5H` to require a five-hour bucket too. Configure `MAC_HOST`,
`MAC_{AGY,CODEX}_{LOGIN,PRINT}`, and optionally `AGY_LOGIN`, `CODEX_LOGIN`,
`MAC_{AGY,CODEX}_{WORKERS,WEEK,5H}` or `AGY_MODEL` (one review model) in
`values` on HUB (and `MAC_AGY_LOGIN`, `MAC_CODEX_LOGIN` in `mac.values` on
SEAT) or in the environment. Environment variables override the settings file.
`macbridge.sh` requires `MAC_HOST` on HUB and the relevant `MAC_*_LOGIN`
(and `MAC_*_PRINT` for `rules`); `account.sh KIND LOGIN` selects any login
without configuring a Mac pair. Confirm every expected print with the owner,
and use the same login names on both sides.

## One command for other accounts

The kind table in `account.sh` covers Claude (paste), Codex (device), Agy (paste) and Kimi
(native key file, stand-in only until #2486). Each login has its own rules
name even when the same account is used on two hosts. Claude and Codex
support multiple logins per home. The installer enforces native login limits.

- On HUB, `ACCOUNT_HOST` defaults to the hub's host. For a Mac, set it to
  the Mac label for every HUB action. Use `check`, `hold`, `release`,
  `rules`, `set`, `back` and `away` in the order above and below. On SEAT
  use `put < CLI`, `check [SET]`, `add SET`, `away`. Use the same entry
  point for a hold and its release.
- For a Linux login unset `ACCOUNT_HOST`, run `check`, then `add SET` on HUB.
  Use a CLI on the service PATH, an executable `golive/KIND-cli` or an
  absolute `ACCOUNT_PROGRAM` to link. When `AGY_LOGIN` is configured and
  matches `LOGIN`, `rules` reads `AGY_PRINT` (or `ACCOUNT_PRINT`),
  `AGY_WORKERS` and `AGY_5H` (default 90%).
  Stage requires checksum entries for the adaptor, manifest, installer,
  roles and commit of the running release. The command holds every seat on
  that host, including the controller. Run `rules` to release and
  preview, then `set`. Use `release` if sign-in is deferred or a step fails.
  For a shared Linux login, run `sh account.sh KIND LOGIN reading |
  sh account.sh KIND LOGIN rules --reading` in the service home.
- Give `rules` the expected `ACCOUNT_PRINT` and optionally a same-runtime
  `ACCOUNT_PEER` whose offers it should join. Use `ACCOUNT_ROLE` to limit
  placement to one role, or clear it with `ACCOUNT_ROLE=''` to include all.
  Without a peer (`ACCOUNT_PEER=''` to clear a default), the account
  gets guards for its family's models in the rules and the mix stays intact.
  Add the first offer separately before dispatch. Set `ACCOUNT_WORKERS`,
  `ACCOUNT_WEEK`, `ACCOUNT_5H` as needed. Adding a model in the hub rules
  and rerunning `rules` keeps existing waivers with their original model.

## Withdraw or roll

HUB runs `sh macbridge.sh back codex` to stop new assignments. Reassign
any control seat or deputy that still names the login. After the last task
finishes run `sh macbridge.sh away codex` to remove the account and then
its guards. To unregister on the Mac, hold the host, run
`sh macbridge.sh away codex` as SEAT and release. Substitute `agy` to
withdraw only Agy. Linux `account.sh` handles the local hold and removal
together. Both use `install login LOGIN --remove` of the staged set. It
removes the login's own file, `bridge/logins/LOGIN.toml`. For a login that the
host file has from before hgl-ai#5693 it writes one with `removed = true`, and
the old tables stay. An installer from before that cannot: `away` then stops
before it changes anything. Roll the set first.
Programs and vendor sign-ins stay.
The owner revokes the session separately.

For Linux rolls, feed `sh account.sh KIND LOGIN table NEWSET` to the
installer's stage once per installed kind. The installer keeps every
login and the native Agy selection. Use the same set as the other programs.

For a paired bridge, `check` shows the running slot or both during handover.
HUB holds the host and SEAT runs `add` directly for an adaptor change.
If the bridge program differs, deploy rolls it first. The pair runs from
`units/bridge/bin/bridge` beside the homes. `stop` reports the running slots
and leaves them to deploy.

For a new Mac set with the bootstrap job, repeat build, pack and put set under a fresh name. HUB holds,
SEAT runs `sh macbridge.sh stop`, then `sh macbridge.sh add sets/NEW codex`
with an installed CLI. Check both registrations before HUB releases.
Both sign-ins survive. Roll back the same way with a set containing both
adaptors, `builder`, `tester` and `forge`. To go back to a set missing a client,
put its own `account.sh` back first.
If restoring files by hand instead of running `add`, restore `host.toml`,
`.host-generation` and every staged copy pinned by `host.toml` together
(including both `bin/` and `.local/bin/v3/bin/` for each changed adaptor).
If `host.toml` alone was restored, run `install host-file` and
`--restore REASON` (or `--accept REASON`) to mend the drift before staging again.
A bridge from before hgl-ai#5684 reads only the host file's tables, not
`bridge/logins/*.toml`. After going back to one, a login first signed in under
the new set is missing, and one of the tables that was removed is registered again.
Include the stopped bridge in `SKIP_READERS` for `roll.sh`.
Use `check` for missing inputs, launch state and health, or `doctor` for
installer diagnostics. A stop refuses a running adaptor. Repeat stop to
wait again. Tune `JOBS`, `START_SECONDS`, `STABLE_SECONDS`, `STOP_SECONDS`,
`WAIT_MINUTES`, `SETTLE_SECONDS`, `WAIT_SECONDS`, `RETRY_SECONDS` and
`MAX_AGE_SECONDS` for the installation.

## Local proof

From the checkout on arm64 macOS with Cargo, jq, private TMPDIR and
CARGO_TARGET_DIR, run `hgl-ai cap 16G --time 30m -- sh golive/bench-macbridge.sh`.
The bench builds real units with optimizations off, stages and signs in
with the installer, runs bridge health, rolls and checks Agy and two Codex logins.
It plays launchd, Git transport, the Linux installer, operator and vendor
CLIs. It checks the help of `build` and `test` on the seat, both issues commands
with a local relay, and refusal of a set missing any client. It plays both
bridge slots, their handover and an adaptor add. Fetch a log and check both
issues commands in a real turn after the roll.
It checks review and coding work and the final seat result for each.
No live provider, forge push, NATS or coordinator receipt is involved.

Use `BENCH_INHERITED=1` only inside an existing Seatbelt seat. When cap
confirms nested profiles are refused, the turns use the outer Seatbelt
and cap limits. Run from an unconfined
Mac to verify separate reviewer and implementor profiles.
