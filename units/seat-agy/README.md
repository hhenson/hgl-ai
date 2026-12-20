# seat-agy

Agy implements the nine `cmd.seat.*.v1` commands and has no hub identity.
The command frame follows seat-claude after #2605. The kit owns the shared
process, masking, capture, turn, binding and directory logic.

## One native login

Set `account` in the host file’s `[seat-agy]` table to the one rules account
of this dedicated OS user. With no selection or a different account, the
adaptor refuses the login. Separate login directories are unavailable (#2453).
`login` runs `agy login --no-browser` with a pasted code. Agy uses file storage
on both platforms. `usage` checks `models` before the structured `/usage` call.

Optional settings are `program` (default `agy` on PATH), `host` (hostname),
`max_line` (16 MiB), `usage_timeout` (2m) and `logins` (the binding root,
the user’s `.config/hgl-ai/seat-agy/logins`). The native login stays under
the user’s `.gemini/antigravity-cli`. The adaptor checks ownership, file type and
write permissions and accepts the unified or legacy token (#2458).

`where` prepares `<logins>/<account>/sessions/<binding>`. Only that directory
becomes HOME for a turn, including its `models` preflight. It links the
selected native token and its optional unified session file. Cap needs the
checked file reads in #2730 before confined deployment. A denied read stops
the turn. A capture stays in this directory and the result gives its path.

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
and refuses opaque data. Real CLI layout, refresh and transfer remain for
#2450. Both `describe` and `accepts` advertise no transfer beyond task-only.

Run `sh ci/v3-gate.sh seat-agy` from the repository root. The integration
target embeds the stand-in, manifest and contract examples for relocated
release tests (#2656). It resolves the packed program at `bin/seat-agy`.
Tests use disposable homes with no real vendor CLI, fleet login or hub.
