# seat-claude

The seat adaptor of Claude Code (design/v3/3-contracts.md, seat adaptors; #2483 and
#2500 of #2395). It provides the nine `cmd.seat.*.v1` commands and consumes nothing:

```
seat-claude describe --json
seat-claude login    --request FILE --json            (a pasted code on stdin)
seat-claude run      --account A --serves W --binding FILE --cwd D --model M
                     [--effort E] [--resume S] [--writable D]... [--capture] < PROMPT
seat-claude usage    --account A --json
seat-claude export|accepts|import|where|forget --request FILE --json
seat-claude health   --json
```

The Claude code listed under “Moved from v2” came from
`4426287d6c542f155ff9cfbe9fc00d68f0416b1c`.
The shared half lives in `kit/src/adaptor/` (`hgl_ai_kit::adaptor`, #2604).

## Settings

`[seat-claude]` of the host file, every key optional:

| Key | Default | |
| --- | --- | --- |
| `logins` | `.config/hgl-ai/seat-claude/logins` in `$HOME` | account `A`'s login is `<logins>/A` |
| `program` | `claude` on `PATH` | |
| `host` | the host name | a usage record's `host` |
| `max_line` | 16 MiB | the longest line of the CLI's output kept |
| `usage_timeout` | `2m` | one usage or version probe, one renewal, or one question for its account |
| `login_timeout` | `15m` | one sign-in, from the start of the CLI |
| `cleanup_timeout` | `5s` | for the CLI's killed process group to go after exit |
| `drain_timeout` | `2s` | for output still open after the CLI's exit |
| `renew_before` | `30m` | how long before its end a login's sign-in is renewed, at most `4h` |
| `usage_every` | `15m` | the bridge's `usage_every_s`: set both |
| `keep_transcripts` | `14d` | how long the transcript of an ended task is kept |

The adaptor runs as a local command without a hub identity or a rules input.
The `doc.rules.v2` seat, bridge cadence and usage collection overrides therefore
have no effect on this command. Its effective settings come from the host file
and the defaults above, subject to the fallbacks below. The program, login
directory and account credentials are controlled locally.

Each command reads the file afresh. A bad or zero `usage_timeout`, `login_timeout`,
`cleanup_timeout`, or `drain_timeout` stops no command: the last good value stays in force
(kept in `<logins>/.hgl-settings.json`, updated under a lock after re-reading the host
file), and `health` reports the effective `usage_timeout`, `login_timeout`,
`cleanup_timeout`, and `drain_timeout` without writing anything, warning on fallback.
`renew_before` is at least `usage_every`, `usage_timeout` and 5 minutes together (22m), or
no reading of the bridge comes before a worker's CLI renews by itself. A bad value stops no
worker: the default is in force, or that least where it is more. `health` shows the value in force, the least, and what is
wrong with the ones written. When `<logins>` exists, `health` also enumerates per-account
directories, reports the count of healthy signed-in accounts (excluding accounts without
`.credentials.json`), fails on symlinked or non-directory login entries, account
directories that are not `0700` owned by the current user, and (on Unix) symlinked or
group/world-accessible (`mode & 0o077 != 0`) credential/config files (including copies in
binding and renewal/sign-in staging directories) without reading their contents, and warns
on leftover `sessions/.ending/` entries or unlocked stale renewal, canonical
`sign-in.<uuid>`, or `.hgl-tmp-<uuid>` import/session temp entries.

Ask `where` for a binding's directory rather than building the path by hand. It lives at
`<login>/sessions/<key>`, where `<key>` is the kit's binding key (`Binding::key`):
`<seat parts>.<number>` in lowercase, with a `~<mask>` hex suffix recording uppercase
positions when the repository name contains uppercase letters so case-insensitive storage
keeps mixed-case bindings distinct (#2769). `forget` records forgotten sessions at
`<login>/sessions/.forgotten/<key>` under the same key. A link, a FIFO or a directory in
place of that file is refused by a command that has to open it, and no session changes
(hgl-ai#6108). `import` and `forget` change it under the login's lock. A `forget` that is
tried again adds no line twice, and its error names the step that failed.
Prior session directories and forgotten marks created under mixed-case names without `~<mask>` are not migrated: they
stay separate from the new `~<mask>` mixed-case paths, but on case-insensitive storage an
unsuffixed legacy mixed-case entry (such as `worker.impl.Demo.12.2`) aliases the
all-lowercase binding's path (`worker.impl.demo.12.2`), so a lowercase binding can reuse
its directory or mark, or remove the legacy directory on `forget`. The binding's directory
is the CLI's `CLAUDE_CONFIG_DIR` for that binding's runs and holds a copy of the login's
saved credentials, so a binding signs in as its login and holds no other binding's session.

## The transcript of an ended task

`forget` moves the CLI's `projects/` of the binding to
`<login>/sessions/.ended/<key>.<end, UTC>/` and deletes the rest, the copy of the sign-in
too (hgl-ai#3765). A person reads the `.jsonl` files there. No run continues them, and
links that a worker left among them are gone.

- `forget`, `where` and `usage` delete what ended `keep_transcripts` ago or longer. The
  bridge calls `usage` for each login every 15m. A new time holds for what is there already;
  `0d` keeps nothing.
- With a bad value the last good one stays in force (`<logins>/.keep_transcripts`), and
  `health` shows both. A command notes a new good value as it loads the host file, under the
  lock of the settings. Where it cannot, nothing is deleted. `health` says why where that
  shows without a write: a root, lock or file that cannot be written or replaced. It does
  not foresee others, such as a full disk; the command's own warning names those. In a
  logins root that others can write, or that is a link, none is read or noted, until the
  root is safe, and `health` says so. The default alone holds there, where no time was noted.
- An earlier version refuses the key and deletes none of these: before a roll back, take the
  key out of the host file and remove `sessions/.ended/`.

## One sign-in for a login's bindings

A sign-in lasts 8 hours. The CLI (2.1.354) renews it from 5 minutes before its end, by a
file renamed over `.credentials.json`, and that uses the old refresh token up. A run in
`cap`'s sandbox can write its binding's directory alone, so what it renews stays there
until a command outside does the rest (hgl-ai#3797, `src/claude/renewal.rs`).

- `where`, `usage` and `forget` do it under one lock per login, and so does `run` where it
  is not in a sandbox. They give the login's file to every binding, each in one step.
  `usage` holds the lock until its CLI has ended, since that runs in the login's directory.
- A binding's copy is only an offer: a worker can write anything there, also a far end
  (hgl-ai#3826). One that says it is newer is renewed by the vendor first, outside the
  sandbox, and what comes of that is the login's. A refused one changes nothing and is
  overwritten. While the vendor does not answer the offer stays, and `forget` refuses to
  delete its binding. It goes once the vendor renews the login's own sign-in, which shows
  that the offer was no renewal of it (hgl-ai#3730).
- An offer that still has the login's own refresh token is no renewal: the vendor is not
  asked, and it is overwritten. It counts only where the login's own file is partly
  cleared, with no access token or no end.
- `where` and `usage` also renew a login once that ends within `renew_before`. A renewal is
  `claude auth status` in `<login>/renewal`, with a copy that says it has ended.
- A running CLI reads its file again before each request, so a worker goes on under the
  new sign-in, also when the old access token is no longer good.
- The copy is no link. `cap` would grant the link's target by its inode, and a running
  worker could not read the file that takes its place. Do not put a link back.
- `.renewal.refused` holds the hashes of the refresh tokens that the vendor refused, which
  are not tried again. A login with no `.credentials.json` is signed out, and no copy
  changes that. One whose file is cleared, empty or cut off is signed in from a binding.
- `seat-claude login` signs in in `<login>/sign-in.<id>` and, under the same lock, makes the
  tokens and the account the login's together (hgl-ai#4670). A renewal that runs is waited
  for. The new sign-in goes to every binding, whatever it holds. The next login removes the
  directory that a stopped one left. A `.claude.json` in the login's directory that cannot
  be read fails the login before anything changes: correct it, or move it away.
- A login is bound to the account of its sign-in (hgl-ai#3835): `.renewal.account` in its
  directory, which no worker can write, holds a fingerprint of the vendor's two ids
  (`organizationUuid`, `accountUuid`).
  - What the vendor renewed of an offer must name that account. Another one is refused, the
    offer is overwritten, and a warning says so without a name. The login's own renewal is
    not checked: no worker can write that file.
  - The name is the vendor's answer to `claude -p /usage` in `<login>/renewal.offer`, which
    the CLI writes to `.claude.json` (`oauthAccount`). `claude auth status` there names
    nobody: it only reads that file (2.1.354).
  - With no name the renewed sign-in stays in `renewal.offer`, neither taken nor lost, and
    each command asks again. Until then no other offer is renewed. It goes once the login
    has a newer one.
  - A login without a record is bound, with a warning, to the account it has at the first
    command. If that is the wrong one, `seat-claude login` repairs it.
  - `seat-claude login` binds the login anew, also to another account. Do not sign in with
    `claude auth login` in its directory: the record would stay the old account's.

Roll back to a version before hgl-ai#3804, whose bindings need links, in this order:

1. Stop the bridge and end every Claude worker. One started here cannot read a link.
2. Run `seat-claude usage --account A` for each account.
3. Remove each binding's copy that is the login's, in each login's directory:
   `for c in sessions/*/.credentials.json; do cmp -s .credentials.json "$c" && rm "$c"; done`
   A copy that is left holds a sign-in that the login has not: go back to 2.
4. Remove `sessions/*/.credentials.json.hgl`, `.credentials.json.hgl`, `renewal/`,
   `renewal.offer/`, `sign-in.*/`, `.sign-in.lock`, `.renewal.account`, `.renewal.lock` and
   `.renewal.refused` there, and `renew_before` and `usage_every` from
   the host file: an earlier version refuses a key it does not know.
5. Install the earlier version and start the bridge. Its `where` makes each link.

In `cap` a binding that keeps its copy under the earlier version ends "not signed in".
Without a sandbox it runs on that copy until the next renewal, which reaches no other.

## A login on macOS

There the CLI prefers the user's keychain, which on a single-user Mac is the person's own
(hgl-ai#5426, `src/claude/keychain.rs`). A login is a file in its own directory all the same:

- Each start of the CLI is under a Seatbelt profile that denies the users' keychains. The
  CLI then keeps the sign-in in `.credentials.json`, as the vendor documents for a keychain
  that rejects the write. If it does not, `login` fails and nobody is signed in.
- The profile also denies the start of `/usr/bin/security`. For an account without a login
  keychain that program opens a dialog and waits, so the CLI did not fall back
  (hgl-ai#6561). `cap`'s profile does not deny that start yet (hgl-ai#6562).
- `login` that fails adds the CLI's last line on stderr to its error, on Linux too, without
  addresses, codes and what could be a credential.
- In a sandbox already the CLI starts as it is, since profiles do not nest. `cap`'s denies
  the keychains. In one that allows them no CLI starts, and the command says so.
- `cap` hides the login's `.credentials.json` from a run there, so the run goes by its
  binding's copy. That the login was signed out since is then seen by `usage`, not by `run`.
- The CLI's own renewal wants to write the keychain (2.1.354: "can't save to the Keychain").
  So `where`, `usage` and `forget` renew by `claude auth login` with the refresh token in
  `CLAUDE_CODE_OAUTH_REFRESH_TOKEN`, which asks no person. An answer 400 or 401 is a refusal.
  All else under "One sign-in for a login's bindings" holds.
- No setup token (v2's `claude.oauth`): its scope is `user:inference` alone, so `/usage` has
  no figures for it, and the bridge starts no turn under a login without figures.

## MCP servers

A run has none (hgl-ai#3661). A worker reads text that others wrote and runs with no
prompts, and the account's connectors can send mail.

- `ENABLE_CLAUDEAI_MCP_SERVERS=false` (`UNATTENDED`) turns the connectors off at every
  start of the CLI. The CLI connects them late, so its start event does not list them.
- `--strict-mcp-config` keeps out the servers of the user, the project and plugins too.
  Servers in an `--mcp-config` would stay, but no role's profile can name one yet.
  `claude -p /usage` has the flag too.

The stand-in refuses a start without the first, and a run or `/usage` without the second.

## Project instructions

A run loads no project instructions by itself (hgl-ai#5118): **roles** gives the project's
layer (`AGENTS.md`), and the CLI would otherwise load `AGENTS.md` or `CLAUDE.md` from the
working directory on its own.

- `pluginConfigs["cc-plugin-agents-md@builtin"].options.instructionFiles` is set to
  `"managed-only"` in `--settings` (2.1.354), which leaves both `AGENTS.md` and `CLAUDE.md`
  out.

The stand-in refuses a run without this setting, and `tests/real/` checks it against the
real CLI.

## The CLI's tools that reach other sessions

They are not MCP servers, so the switches above leave them (hgl-ai#3684).

- `RemoteTrigger`, `ListAgents` and `Workflow` are denied (`--disallowedTools`), for
  subagents too. A cloud task that `RemoteTrigger` creates can get the account's
  connectors, mail among them, even with the connectors off here. A run whose start event
  lists one of them all the same is stopped before its `started` line (hgl-ai#3686). A
  tool with a new name is not noticed.
- Such a run ends as `cannot-start` only if that event was the CLI's one line and no
  process of the run is left: roles takes this as proof that nothing was written. Else it
  is a failed run, `exited` with `result_ok: false`, as with a hook's event before it, any
  line after it, or a later event that lists the tool (hgl-ai#3730). Off Linux it always
  is, since a process that left the CLI's group is not found there.
- `started` goes out at the CLI's `init` event, not at one of a `SessionStart` hook.
- `SendMessage` stays, for a run's own subagents. Without `ListAgents` it still reaches a
  session whose name it is given, and the CLI has no rule for that part. A `PreToolUse`
  hook in `--settings` refuses every address but `main` (the run itself) and an agentId,
  so a run continues a subagent by agentId, not by name. The settings also hold
  `disableAllHooks: false`, or a checkout's own could turn the hook off. A session that is
  named like an agentId (`a`, then 16 hex digits) passes the hook.
- `crossSessionInbound: refuse` in the same settings drops what another session sends to
  the run by its name. The run's own subagents still reach it.
- All of this is in one `--settings`: of two, the CLI takes the last alone.
- No `Agent` call of a run starts one in the vendor's cloud, whatever an agent file of
  the checkout (`.claude/agents/`) says (hgl-ai#3728). Such a file can hold
  `isolation: remote`, also under the name of one of the CLI's own agents, and a call of
  `Agent` does not show it.
  - `--agents` defines `general-purpose` and `Explore`. The CLI takes these before a file.
  - A hook on `Agent` lets through a call that names one of the two, or that asks for
    `isolation: "worktree"`, which the CLI takes before the file's. It refuses the rest: a
    call with no `subagent_type`, and the CLI's other agents (`Plan`) without a worktree.
  - `isolation: "remote"` in the call is refused by the hook, and by a deny rule, which
    also sees a call that a hook of the checkout has rewritten.
  - `Workflow` is denied: its script's `agent()` takes the same option, and the hook does
    not see those agents.
  - Not closed: a hook of the checkout can rewrite a call to name another of its agents. It
    can run any command as well, and so can the run's `Bash`: a `claude` started there
    has the login and none of these arguments. `RemoteTrigger` is back in it, and it can
    take `--cloud`; only the connectors stay off, by the environment (hgl-ai#3730).

The stand-in refuses a run without the denied tools or `--agents`. `integration/seat.rs` runs the
hooks. `tests/real/` starts the real `claude` of `PATH` with an API of its own in the
model's place, so it needs no account and reaches no other host. It reads the CLI's debug
log, which names each remote agent that the CLI wants (2.1.354). The builders have no CLI,
so the nightly leaves these tests out. Run them by hand, at least for each new CLI version:
`cargo test --locked --features integration --test integration_seat -- --ignored real::`

## Frame for the next adaptors

For #2484, #2485 and #2486, copy these files and change the vendor hooks.

- `src/main.rs`, `src/lib.rs` and `src/cli.rs` connect the process to the kit.
  `parse_process` supplies the environment and `run_parsed` handles I/O and exits.
  The login reader waits off the runtime thread for one bounded line.
- `src/commands.rs` maps contract IDs to words, checks requests and dispatches all
  nine verbs. `run` and `login` use `command::write_line` before the final result.
  `command::Usage` gives exit 2 with usage on stderr and empty stdout. The
  contracts for `run` and `usage` require exit 1 for invalid arguments.
- Use the kit's `adaptor` for process handling, masking, the turn, capture,
  bindings, logins and stamps. `src/claude/mod.rs` supplies the login filter,
  secret names and unattended settings. Each CLI starts with the filtered
  `ctx.env` and the adaptor's overrides. Inherited credentials cannot override
  the chosen login.
- `integration_proc` includes the items from `kit/tests/proc.rs` at the crate root.
  Its Linux tests start the same binary with exact helper names.
  `build.rs` takes them only below a real integration gate (`src/gate.rs`).
  `integration/seat.rs` and `tests/examples/mod.rs` exercise the built program
  and contracts.
  Replace `src/claude/`, `fixtures/` and `tests/stand-in/claude` together for
  the new vendor.

## Contract tier

With `--features integration`, one `testing::contract::command` call plays
`contracts/seat/` against the stand-in. Each built-program record still passes
`testing::player::Contracts::check`. The unit test covers `accepts`' `bad-tags`
because the request schema excludes those tags.

The eleven examples in #2500 each start with their own login and session state.
`contract::within` compares the record and each ordered line. For `where` the
test checks the actual absolute directory and compares its login-relative
display name. The stand-in supports both login methods on both platforms.
`describe` omits `proven` and `fork` from the comparison until #2450. These
tests need no real CLI or account; `tests/real/` needs the CLI and is run by hand.

## Release tests

`tests.toml` runs `tests/hgl_ai_seat_claude` from the extracted pack.
`sh ci/v3-gate.sh --integration seat-claude` selects `integration.toml` to build
and run `integration_proc` and `integration_seat` separately.

## Moved from v2, with their tests

| v2 | `src/claude/` in this unit or `kit/src/adaptor/` |
| --- | --- |
| `crates/seats/src/adapter.rs`: `Parser` (claude), `command_with_env`, `cargo_path`, `TurnInput`, `Parsed`, `TurnOutput`, `is_quota`, `is_rate_limit`, `is_network` | `claude/parser.rs`, `claude/command.rs`, `adaptor/turn.rs` |
| `crates/seats/src/adapter/capture.rs` (claude) | `adaptor/capture.rs`, `claude/capture.rs` |
| `crates/seats/src/proc.rs`: `run`, `reap`, `Masker`, `Ended`, the listing | `adaptor/proc.rs` |
| `crates/seats/src/proc/testing.rs` | `adaptor/proc.rs` `testing` |
| `crates/usage/src/lib.rs` `collect_claude`, `run_claude`; `parse.rs` claude; `auth.rs` claude; `unattended.rs` | `claude/usage.rs`, `claude/auth.rs`, `adaptor/unattended.rs` |
| `crates/config/src/login.rs` claude: `variable`, `overriding_credentials`, `sign_in`; `provider.rs` `login_dir` checks | `claude/mod.rs`, `adaptor/login.rs` |

Changed where the contracts need it: `Parsed` gains `refused` and `resets`; `Ended`
keeps the three endings the adaptor sees; a run keeps the inherited environment apart
from the credentials that would override a login; a login is placed by its account.

## Written new, and why

- `where`, `forget`, `export`, `accepts`, `import`, `login`, `describe`: v2 has none.
- The binding and the session's name (`<model>-[<serves>]`): v2's session was a seat's.
- `accepts` names `task-only` alone until #2450 proves a level on the real CLI.
  `import` does `full` and `replay` on the stand-in (#2416 item 12).
- `run`'s arguments and lines: cmd.seat.run.v1. A refused run, including one whose
  arguments are not a run's, is a `cannot-start` result, exit 1 (the contract has no
  exit 2); `usage` likewise fails with exit 1.

## v2 tests not carried

| Test | Why |
| --- | --- |
| codex, agy, kimi arms of the parser, capture and usage tests | seat-codex, seat-agy, seat-kimi (#2484-#2486) |
| `LiveCapture` | run.v1 has no live line |
| `every_runtime_thinking_is_redacted_on_publish` | the turn record's sanitizer, not a seat's |
| the Seatbelt `--settings` assertion | cap's (the sandbox) |
| `stop_now_and_graceful` | cap and roles end a run from outside |
| `a_dropped_run_kills_its_tree`, the ps, lsof, flock and child-proof tests, `the_portable_listing…` | the turn lock (tree) and cap's processes; they poll and sleep |
| `seat_environment_keeps_only_its_runtime_auth`, `…preserves_kimi…`, `native_codex_seat_keeps_a_key_only_login` | native seats are gone; kimi and codex go with their units |
| usage `show`, stale, window, reset cell | the usage unit (#2398) |
| config `login_refusal`, `checked_dir`, `used` | a login is placed by its account, not read from config |
| `collects_one_record_per_login`, `a_failing_source_skips_its_runtime_only` | carried for claude as `usage_is_the_logins_record_or_why_there_is_none` |

## Open

- `--capture` writes v2's `Captured` to `<binding dir>/captures/<uuid>.json`, and the
  result line names it as `capture` (#2395). run.v1 names no field for it, and the
  adaptor keeps the file in the binding directory even when given `HGL_AI_TASK_DIR`.
- For #2450, on the real CLI: that it signs in without a terminal, and finds a session
  moved into its cwd's project for `--resume`.
- On macOS (hgl-ai#5426) nothing has run against the real CLI yet: that its sign-in falls
  back to the file under the profile, that a running worker's CLI reads the file again after
  a renewal, and that the sign-in of a run in `cap` is found. Open for hgl-ai#6561,
  by hand on an account without a login keychain, under this profile: how long
  `security add-generic-password` takes (wanted: under a second), whether `SecurityAgent`
  starts, and whether the CLI then writes `.credentials.json`. The same under `cap`'s
  profile goes with hgl-ai#6562.
- `recipe.toml` and `tests.toml` have no settled format yet.
