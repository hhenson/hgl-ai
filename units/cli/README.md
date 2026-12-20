# cli

`hgl-ai help [--json]` lists installed groups. The install root is the parent of
the directory containing `hgl-ai`, overridable with `HGL_AI_ROOT`. Each
`units/<unit>/unit.toml` supplies its groups. A unique match replaces the
front with `units/<unit>/bin/hgl-ai-<unit>` and the original arguments.
Unknown and contested groups exit 1. The CLI owns `help` and reports any
unit that also claims it as a conflict. It passes `help <group> ...` intact
to the group's owner. An unreadable or invalid manifest stops dispatch
because it could hide a second owner.

## Source

Copied from v2 at `f1bda8ff330f6c1a0c6f23c702de3f5c74a38267` for #2396.

- `crates/hgl-ai/src/main.rs` supplies the parser, globals, version and exit
  path. The build stamp and its check come from `crates/bus/src/upgrade.rs`
  and `crates/proto/src/turns.rs`. The installed lookup and help replace the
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
