# seat-agy

Agy implements the nine `cmd.seat.*.v1` commands and has no hub identity.
The kit owns the shared adaptor command frame, bounded child helper, kept settings,
process, masking, capture, turn, binding and directory logic.

## One native login

Set `account` in the host file’s `[seat-agy]` table to the one rules account
of this dedicated OS user. With no selection or a different account, the
adaptor refuses the login. Separate login directories are unavailable (#2453).
`login` runs `agy login --no-browser` with a pasted code. Agy uses file storage
on both platforms. `usage` checks `models` before the structured `/usage` call.
Only the CLI's own request to sign in makes that `not-signed-in`: any other failure has
no code, and ends a run as `spawn-failed` (#3031).

Optional settings are `program` (default `agy` on PATH; must be a bare command
name or an absolute path, #2816), `host` (hostname),
`max_line` (16 MiB), `max_prompt` (160 KiB default, 1 to 16,777,216 bytes; exceeding it ends
`run` as `cannot-start` with the size and limit, #8727), `usage_timeout` (2m), `login_timeout` (15m), `cleanup_timeout` (5s, for the CLI’s
killed process group to go), `drain_timeout` (2s, for output still open after the
CLI’s exit), `keep_transcripts` (14d, see below), `home` (the user’s absolute home, default `$HOME`) and `logins` (the
binding root, the home’s `.config/hgl-ai/seat-agy/logins`). The native login
stays under the home’s `.gemini/antigravity-cli`. `~/`, Cargo’s path and the
default `RUSTUP_HOME` follow the home (an inherited absolute `CARGO_HOME` or
`RUSTUP_HOME` wins). `login`, `usage` and `where`’s version check run with it as
`HOME`; a turn and its `models` preflight use the binding’s directory; `describe`
and a turn’s version probe run with a disposable empty `HOME` (#2847). Set `home`
where a confined launch replaces `HOME` with a scratch directory, as macOS
Seatbelt does (#2793), so `where` and a confined command agree on the login. Cap
already restores the service `HOME` for `run` only. Write `home` as cap’s service
`HOME` is spelled: the adaptor refuses `/`, `.`, `..`, repeated or trailing `/`,
and symlinked path components (#2846), because cap compares login link targets
byte for byte and opens them without following symlinks, so a symlinked alias
grants no token read. The adaptor checks
ownership, file type and write permissions. It then takes the token file that the
CLI itself reads. Before 1.6 that is `antigravity-oauth-token`. From 1.6 on it is
`antigravity-oauth-token-unified` while `antigravity-oauth-token-unified-session` is
beside it, and the plain name without that file, whatever else is there (seen with
1.6.1 and 1.6.4). A sign-in may leave either layout. Only the
#2458 migration link from the legacy name to the same directory’s checked unified
file is allowed. A missing or blank active token leaves the binding signed out
even if the other file still holds an old token. `where` then unlinks the
binding’s login and refuses with `no-login` (#2806). The exit of the CLI ends
`login`, `usage` and the version check, with whatever is left of its process
group (#2804). `health` shows the times in force. A bad `usage_timeout`,
`login_timeout` (including zero for either), `cleanup_timeout` or
`drain_timeout` stops no command: the last good one stays in force, kept in
`.hgl-settings.json` in the binding root, and `health` warns. A command that
updates that file reads the host file again under a lock, so an older value never
replaces a newer one. `where` copies it into the binding for a confined run.

The adaptor runs without a hub identity and receives no `doc.rules.v2` record.
Usage looks for the signed-in account in what the newest eight logs that grew have
gained. It opens no other log, and says so when it cannot read one (#7900). It keeps up to
20 unparsed lines per reading, clipped to 240 characters each. The program,
account selection, login directories and credentials are controlled locally.

`where` prepares and returns `<logins>/<account>/sessions/<binding>` (use
`where`’s answer rather than assembling the path), together with `login_files`
naming the regular native login files outside `dir` that the run has to read. `<binding>` is the kit’s
lowercase binding key (`<kind>.<role-or-name>.<repo>.<issue>.<number>`, or
`control.<name>.<number>`); when the repository name contains uppercase letters,
the key is lowercased with a `~<mask>` hex suffix encoding the uppercase
positions so case-insensitive storage keeps session directories, locks
(`sessions/.locks/<binding>`) and forgotten marks
(`sessions/.forgotten/<binding>`) separate (#2765, #2769). Prior mixed-case
session directories and forgotten marks written under the earlier
`case-<sha256>` layout are not migrated automatically and are not read by the
new key. Only that directory becomes HOME for a turn, including its `models`
preflight. It links the
selected native token, and with the unified one its session file. A confined turn
reads them through cap, which grants the regular files that these links name
(#2730). A denied read stops
the turn. Under Seatbelt the turn validates the prepared links and reads
only the pinned native token. The session file may be large or unreadable
(#2806). Without it the CLI would read the plain name, so a turn that finds it
gone asks for `where`. A regular file the CLI writes at a token or
session name in the binding, as a refresh does, is never a login: `where` and an
unconfined turn unlink it and relink the native file, and a Seatbelt turn asks
for `where` (#2794). A directory or other link there is refused. Each name is
inspected, unlinked and linked through one handle on the binding's login
directory, opened without following any component, so a parent the turn
replaces with a link is refused and never reaches the native login. On macOS a positive Seatbelt check enables the v2 vendor override
`--sandbox=false` for the confined turn. A capture stays in this directory
and the result gives its path. Export and forget can reach the configured
account’s existing sessions after the native login is removed.
Cargo’s executable path and the Rust toolchain stay available. Cargo state,
Git configuration and GitHub CLI configuration follow the binding home.

## Health

`health` starts no CLI and writes nothing, the kept settings neither. Beside the
settings, the CLI and the native login’s safety it shows (#5472):

- `logins`: a warning when the native login is safe but has no sign-in token. With no
  CLI version at hand, a token that either CLI layout reads counts.
- `logins-root`: a failure when the binding root is a symlink, no directory, another
  user’s, or writable by group or others. One that is not there yet is no fault.
- `imports`: a warning with the bindings of the selected account whose unfinished
  import blocks export and turns. Health takes no lock, so an import that is running
  can show. A binding whose own permissions a turn took is left out: the next command
  gives them back.
- `ending`: a warning when `sessions/.ending/` has entries. This adaptor’s `forget`
  does not write there and nothing here clears it.
- `bindings`: a failure when the commands would refuse the account’s directory, as a
  symlink, and a warning when the bindings in it cannot be read.

The last four are there only when something is wrong.

## The transcript of an ended task

`forget` moves the conversations of the binding (`<id>.db`, earlier `<id>.pb`) to
`<login>/sessions/.ended/<binding>.<end, UTC>/` and deletes the rest of the
directory, the login names too (#4655). A person reads them there. No run
continues them. Links, files with a second name and anything else there go. A
second end in the same millisecond is `<binding>.again-2.<end, UTC>`.

A `forget` can fail or be cut off at any step and is then repeated (#7900):

- It first moves the conversations to `sessions/.leaving/<binding>/`, out of the turn's
  home. So once it has begun no run continues them. The next `forget` keeps what is there.
- Copies are put together in `sessions/.ended/.staged` and published by one rename, so a
  database and its log stay together. The next `forget`, `where` or `usage` clears a stage
  that was cut off.
- If a conversation changes before the end, or a new one comes, `forget` fails and takes
  back the copies that are out of date. One that is cut off after it published leaves a
  second whole transcript.
- Its error names the step. It notes a name or id once.

- `forget`, `where` and `usage` delete what ended `keep_transcripts` ago or
  longer (default `14d`), also after the native login is removed. The bridge
  calls `usage` at its own interval. A new time holds for what is there already;
  `0d` keeps nothing.
- With a bad value the last good one stays in force, as for the waits above,
  and `health` shows both. If the last good values cannot be read or kept,
  nothing is deleted, and `health` warns.
- An earlier version refuses the key and deletes none of these: before a roll
  back, take the key out of the host file and remove `sessions/.ended/`. Nor does it know
  `sessions/.leaving/`: repeat each `forget` that failed before.

## Known limit: a checkout's MCP servers

A run starts the MCP servers that its checkout names in `.agents/mcp_config.json` and
`.agents/plugins/*/mcp_config.json`. The operator accepted this (hgl-ai#3661): the
checkouts are our own repositories, and no account app is involved.

## Known limit: a checkout's `AGENTS.md`

A run loads `AGENTS.md`, `GEMINI.md` and `.agents/rules/*.md` from the checkout up to
the repository root, so in a session where `roles` supplies the project's layer, the
model also gets the checkout's `AGENTS.md` from the CLI (hgl-ai#5119). `seat-agy` pins
no CLI version of its own (`containers/versions.toml` pins `1.5.20` for v2's
`Containerfile.seats`); v3 tracks the host's 1.6 CLI (`1.6.1`, `1.6.4`; #5171, #5313).
Checked on `agy` 1.6.4 (1.5.x was not checked): no CLI flag, `settings.json` key,
environment variable or global `rules.json` entry turns this off, `agy inspect` does
not exist in 1.6.4, and a custom `--agent` with `inheritCustomizations: false` or
`inheritScopes: none` replaces the built-in coding agent's system prompt and drops its
file-edit and shell tools.

## Source and proof

Copied from v2 at `3ad794f3b9aeb4e8bd601d1fae9444c0cd456b8e` with Agy’s tests
and fixtures. In `src/agy/`, `command.rs`, `parser.rs` and `capture.rs` take
the Agy arms of `crates/seats/src/adapter.rs` and `adapter/capture.rs`, with
model flags from `crates/config/src/lib.rs`. `usage.rs` and `auth.rs` take
the collector, login and usage parsers, file check and unattended probe from
`crates/usage/src/`.

The v3 commands add capability reporting, remote login, per-binding session
management and handover. The stand-in keeps one conversation in
`.gemini/antigravity-cli/conversations/<id>.pb` under the binding. Export
prefixes the file with its id and a newline. Full import restores the bytes.
Replay takes only user and assistant text from the stand-in’s message list
and refuses opaque data. The real CLI keeps
`<id>.db`, a SQLite file, from 1.6 on (#5313): both are found, the database first.
An export is refused while its log `<id>.db-wal` is not empty. Refresh and
transfer remain for #2450. Both `describe` and `accepts` advertise no transfer beyond task-only.

One command at a time holds a binding: a turn to its end, `where`, `export`,
`import` and `forget`. Another is refused at once (#2801). It locks
`sessions/.locks/<binding>`, which stays when the directory is moved or removed,
and the directory itself. A lock or forgotten record that is no regular file is never
waited for (#7900). Cap opens only the directory to a confined turn, which
has that lock alone and cannot move it. A turn writes its tag and capture through
the held directory, so one whose directory was replaced fails and writes nothing
to the successor.

An import keeps the previous conversation and tag in `.hgl-import` under the
binding until it commits. If rollback fails, export and turns stay blocked.
Retrying import restores the previous files before installing the new bundle, and
keeps them if that fails. A turn can write there too: a record that import would
not have written is dropped, one that only lost its permissions is restored,
whatever has the tag’s or conversation’s name is replaced, and permissions the
owner lost on the directories are given back. Forget removes the directory in any
state. A redirected or blocked conversation directory still refuses an import.

A turn that saves its session clears it from the forgotten record. A confined one
cannot reach the record and notes each saved name and id in `.hgl-saved` in the
binding, where the next `where`, `export` or `forget` that can clears them all
(#2803); a turn that can do neither fails. `where` copies the record to
`.hgl-forgotten` in the binding, so that a confined `run --resume` can tell a
forgotten session from an unknown one.

The `limit` line of a run comes at its end, just before the result: the CLI can
recover from an error event and from an error result (#2805).

Run `sh ci/v3-gate.sh seat-agy` from the repository root. The integration
target embeds the stand-in, manifest and contract examples for relocated
release tests (#2656). It resolves the packed program at `bin/seat-agy`.
Tests use disposable homes with no real vendor CLI, fleet login or hub.
