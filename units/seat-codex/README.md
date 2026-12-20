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
host name), `max_line` (16 MiB) and `usage_timeout` (2m for the version probe).

Device sign-in uses `CODEX_HOME=<logins>/<account>`. For a run, `CODEX_HOME`
is the binding directory returned by `where`, under that login's `sessions/`.
Its `auth.json` links to the selected login's regular file. Confined runs
need cap's checked read of that file (#2724). No wider grant or fallback.
Each binding keeps its own dated rollouts, session tag and captures.
Usage takes the newest applicable rate limits across this login's rollouts.

## Sources

Copied from `3ad794f3b9aeb4e8bd601d1fae9444c0cd456b8e` with the Codex tests and fixtures.

- `crates/seats/src/adapter.rs` and `adapter/capture.rs` supply the command,
  event parser and capture. The run contract adds token lines and refusal status.
- `crates/config/src/{lib,login}.rs` supply model arguments, the named permission
  profile, login variable, excluded keys and remote sign-in command.
- `crates/usage/src/{lib,auth,parse,tests}.rs` supply credential checks, rollout
  selection, limits and tests. The contract adds the login name.
- `units/seat-claude` supplies the command frame and test layout. The kit's
  `adaptor` owns process handling, bindings, login placement, hashes and capture.

New for v3 are the device challenge stream, binding-local rollout lookup,
handover and capability reporting. Full import preserves the file. Replay
keeps user and assistant text under a new id and model. Only `task-only`
is advertised pending real CLI proof (#2450).

Run `sh ci/v3-gate.sh seat-codex`. Integration uses a disposable stand-in.
The release tests embed the stand-in, manifest and examples via the builder's
`build.rs` pattern. In an extracted pack they run `bin/seat-codex` beside
`tests/`, with no checkout or compiler dependency.
