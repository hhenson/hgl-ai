# cli

`hgl-ai help [--json]` lists installed groups. The install root is the parent of
the directory containing `hgl-ai`, overridable with `HGL_AI_ROOT`. Each
`units/<unit>/unit.toml` supplies its groups. A unique match replaces the
front with `units/<unit>/bin/hgl-ai-<unit>` and the original arguments.
Unknown and contested groups exit 1. The CLI owns `help` and `health` and
reports any unit that also claims one as a conflict. It passes `help <group> ...` intact
to the group's owner. An unreadable or invalid manifest stops dispatch
because it could hide a second owner.

In a turn of roles `HGL_AI_ROLES_CLIENT` is the absolute path of the program that serves the
turn (hgl-ai#8575). The front starts it for the groups of the unit `roles`. If it cannot be
started the front says so and starts the installed one. Its own exit status stands.

`hgl-ai health [--json]` is the front's own too. It reports `health.v1` of the
unit `cli`, with `running_commit` in a stamped build. Its check `groups` is ok
without a command tree, since deploy starts the program where none is beside
it. It warns of a contested group and fails on a manifest that stops dispatch.

Run `hgl-ai health` with `HGL_AI_HOST_FILE` pointing to the operator settings
to include retained EVT counts by kind for the current UTC minute and the nine
preceding minutes. JSON carries the buckets in `events_per_minute`. The scan
starts at the newest sequence and visits older ranges, with a limit of 4,096
read steps and a five-second hub deadline. Gaps, unreadable records and scan limits
warn that counts are incomplete. A hub read failure warns and leaves the
local health result usable.

## Source

Copied from v2 at `f1bda8ff330f6c1a0c6f23c702de3f5c74a38267` for #2396.

- `crates/hgl-ai/src/main.rs` supplies the parser, globals, version and exit
  path. The build stamp is the kit's. The installed lookup and help replace the
  compiled group list.
- The kit's `command` module carries `crates/hgl-ai/src/cmd/mod.rs`'s exit
  codes and error mapping and `crates/output/src/lib.rs`'s stdout handling.
  `output.rs` carries the byte formatter and its cases from `crates/cap`.
- Integration tests adapt `closed_stdout.rs`, `non_utf8_args.rs` and
  `bus_cli.rs`'s unreachable status test from `crates/hgl-ai/tests`. Programs
  stand in for the units. The front has no hub identity.

Run `sh ci/v3-gate.sh cli` at the repository root. For the tester, the
programs in `tests.toml` embed their contract data and use `bin/hgl-ai`
from the same pack.
