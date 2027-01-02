# seat-codex

The nine seat commands for Codex (#2484, #2395). No hub client.

```
seat-codex describe --json
seat-codex login|where|forget|export|accepts|import --request FILE --json
seat-codex run --account A --serves W --binding FILE --cwd DIR --model M
               [--effort E] [--resume S] [--writable DIR]... [--capture] < PROMPT
seat-codex usage --account A --json
seat-codex health --json
```

In the host file, `[seat-codex]` accepts `program` (default `codex`),
`logins` (default `.config/hgl-ai/seat-codex/logins` under the home directory), `host` (default
host name), `max_line` (16 MiB), `max_prompt` (16 MiB), `max_prompt_chars` (1,048,576),
`usage_timeout` (`2m` for the version probe;
the read of the current limits has 30 s of it at most), `login_timeout` (`15m`, for device
sign-in), `cleanup_timeout` (`5s`, for the CLI's killed process group to go), `drain_timeout`
(`2s`, for output still open after the CLI's exit) and `keep_transcripts` (`14d`). A bad or
zero `usage_timeout`, `login_timeout`, `cleanup_timeout` or `drain_timeout` stops no command:
the last good value stays in force, kept in `.hgl-settings.json` in the logins root, and
`health` warns. A command that updates that file reads the host file again under a lock, so an
older value never replaces a newer one. `keep_transcripts` is kept under the same lock, in
`.keep_transcripts`.

Each invocation reads the host file for its effective settings. The bridge reads
`doc.rules.v2` for its own decisions, but its adaptor calls supply no rules
record. The `seat_codex` and `usage` entries in that document therefore have no
effect on seat-codex. The login directories, program identity and account
credentials are controlled by the local account and host configuration.

Device sign-in uses a fresh private `CODEX_HOME` under the selected account, `.device-*`,
and holds a lock on it. The next sign-in removes those that a killed one left, and `health`
warns of them.
Only a successful challenge with a new valid file replaces the account's
`auth.json`, under a per-login lock (`.auth.lock`), and updates every existing
binding's copy. Each explicit sign-in records its generation in `.auth.gen` and
stamps updated bindings in `<binding>/.hgl-auth-gen`; if any binding cannot be
updated, `.auth.pending` marks incomplete propagation for retry on the next
`where`, `usage`, or `forget` (or replacement on a subsequent successful
`login`), `health` warns, and `login` reports the incomplete propagation. Login,
exec and resume select file storage.
For a run, `CODEX_HOME` is the binding directory returned by `where`, under
that login's `sessions/`. Each binding holds its own private (`0600`) regular
copy of `auth.json` (no symlink to `<login>/auth.json`), so renewing a login
never invalidates a running turn's Landlock grant (#5692).

cap alone confines a run, on Linux and macOS. The adaptor passes
`--dangerously-bypass-approvals-and-sandbox`, fresh and resumed, because Codex's own
sandbox cannot start inside cap's: bubblewrap fails under Landlock and Seatbelt
profiles cannot nest. Every command would then fail while the turn still ends well
(#3018). Name what a run may write with cap's `--writable`. The adaptor accepts its own
`--writable`, as the contract has it, but it grants nothing. **Without cap,
`seat-codex run` is unconfined**, as `seat-claude run` is.

A run has no MCP server but the CLI's own (#3661): `--disable apps` turns off the
account's apps, mail among them, `--disable plugins` those of plugins, and
`--ignore-user-config` those of the binding's `config.toml`. That file also holds the
trust without which a checkout's `.codex/config.toml` is not read. No role's profile can
name a server yet. The stand-in refuses a run without the three.

Each run, fresh and resumed, passes `-c project_doc_max_bytes=0` (#5112) so the CLI does
not load `AGENTS.md` from the working directory on top of the project's layer that roles
gives it. The stand-in refuses a run without it.

The prompt may have up to `max_prompt` UTF-8 bytes and `max_prompt_chars` Unicode
scalar values. Each setting accepts 1 to 16,777,216. The character default is
Codex's published limit. Exceeding either gives `cannot-start` with the size and
limit in that unit. An early failure reports up to three recognized diagnostic
lines from a CLI error block. Only the configured character limit can appear
in a length diagnostic. Unknown text gives a generic failure.

A result is `refused`, with the recognized reason in `error`, where the provider refused
the content, also after work (#3278), or rejected the turn before any work. Another failure
after work is a crash. Quota messages give a fixed reason. Retry classification
uses the masked stderr tail even after an answer.

Each binding keeps its own dated rollouts, session tag and captures.

## The transcript of an ended task

`forget` copies the binding's rollouts to
`<login>/sessions/.ended/<seat parts>.<number>.<end, UTC>/` and deletes the rest, its
private copy of `auth.json` too (#4125, #5692). A person reads the `.jsonl` files there.
No run continues them, and links and other files that a turn left among them are not kept: a rollout has its
session's id in its name and first line, and its date in both name and directory. `usage`
still reads the limits in the kept ones.

- `forget`, `where` and `usage` delete what ended `keep_transcripts` ago or longer. The
  bridge calls `usage` for each login that it is configured with, every `usage_every_s`
  (15m by default) or sooner where a usage guard needs it. For any other login, run
  `seat-codex usage --account NAME --json`, or its transcripts stay.
- A new time holds for what is there already; `0d` keeps nothing.
- With a bad value the last good one stays in force (`<logins>/.keep_transcripts`), and
  `health` shows both. Where that file is there and cannot be read, nothing is deleted until
  the setting is corrected. Nor is anything deleted by a good value that cannot be kept there: `forget` then keeps
  the transcript also with `0d`, and `health` warns.
- What is kept is a checked copy, made in `sessions/.ending/` where no turn can write, and
  moved to `.ended/` when it is whole. So `forget` needs the room for it, and fails and can
  be repeated without: its error names the step, and a repeat notes the session in
  `.forgotten/` once and keeps the newest copy of a transcript alone. The next `forget` of a binding clears what one that was cut off left.
  One `forget` of a login runs at a time, and `usage` does not read `sessions/.ending/`.
- An earlier version refuses the key and deletes none of these: before a roll back, take the
  key out of the host file and remove `sessions/.ended/` and
  `sessions/.ending/`.

## Health

`seat-codex health --json` is read-only and never starts `codex`, writes kept settings, or
touches a keyring. It checks settings (reporting effective `usage_timeout`, `login_timeout`,
`cleanup_timeout`, and `drain_timeout`, warning when a bad or zero wait falls back), CLI
availability,
`CODEX_HOME`, `keep_transcripts`, the logins root directory (placement apart from the native
Codex directory, non-symlink, owner, and no group/other write bits), each valid account
directory and its `auth.json` via held directory descriptors (failing on symlinks, unsafe
permissions, or unreadable/oversized/malformed JSON; warning when unsigned), leftover
entries under `sessions/.ending/` when no live `forget` holds its lock, and `.auth.pending`:
it warns that bindings may hold older credentials when no live command holds `.auth.lock`.
While one does, the renewal is still in progress and there is no warning. The check never
waits for the lock. A lock that cannot be inspected is a warning too.

## Usage

`usage` asks `codex app-server` for the login's current limits
(`account/rateLimits/read`), which takes no model turn. So a new account has a reading,
and so has one whose limit was reset (#3019). The CLI runs under the login's own
directory and leaves its state files there. Where it gives no answer, `usage` takes the
newest applicable rate limits across this login's rollouts, at their own time, and the
log says why. It reads the 200 newest at most, those of ended tasks among them.

It too gets `--disable apps` and `--disable plugins` (#3687). `app-server` does not take
`--ignore-user-config` (codex-cli 0.177.4), so it still reads a `config.toml` in the
login's directory.

## Sources

Copied from `3ad794f3b9aeb4e8bd601d1fae9444c0cd456b8e` with the Codex tests and fixtures.

- `crates/seats/src/adapter.rs` and `adapter/capture.rs` supply the command,
  event parser and capture. The run contract adds token lines and refusal status.
- `crates/config/src/{lib,login}.rs` supply model arguments, login variable,
  excluded keys and remote sign-in command.
- `crates/usage/src/{lib,auth,parse,tests}.rs` supply credential checks, rollout
  selection, limits and tests. The contract adds the login name.
- `units/seat-claude` supplies the command frame and test layout. The kit's
  `adaptor` owns process handling, bindings, login placement, hashes and capture.

New for v3 are the device challenge stream, binding-local rollout lookup,
handover and capability reporting. Full import preserves the file. Replay
keeps user and assistant text under a new id and model. Only `task-only`
is advertised pending real CLI proof (#2450).

### v2 test coverage

- `codex_arguments` covers fresh and resumed commands. v3 keeps only v2's branch
  for an outer sandbox, because cap owns confinement. The named permission
  profile and its tests (`codex_profile_quotes_paths`, `codex_profile_live`) are
  v2's alone. The stand-in refuses a run without the bypass. It cannot show that
  a command runs under cap: that needs the real CLI (#2636).
- `a_codex_api_key_alone_is_a_native_login` and
  `native_codex_seat_keeps_a_key_only_login` cover native environment
  fallback, which v3 lacks. The saved-file test covers a key in the
  selected file. The stand-in checks inherited keys are absent and
  `CODEX_HOME` selects the account, carrying the login case of
  `codex_login_turn_drops_inherited_keys_and_sets_its_home`.
- The kit covers shared process, masking, capture bounds and directory
  checks. Publication redaction, live tails, v2 seat configuration and
  the usage display (#2398) belong outside these commands.

Run `sh ci/v3-gate.sh seat-codex`. Integration uses a disposable stand-in.
The release tests embed the stand-in, manifest and examples via the builder's
`build.rs` pattern. In an extracted pack they run `bin/seat-codex` beside
`tests/`, with no checkout or compiler dependency.
