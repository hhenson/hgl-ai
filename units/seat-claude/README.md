# seat-claude

The seat adaptor of Claude Code (design/v3/3-contracts.md, seat adaptors; #2483, slice 1
of #2395). It provides the nine `cmd.seat.*.v1` commands and consumes nothing:

```
seat-claude describe --json
seat-claude login    --request FILE --json            (a pasted code on stdin)
seat-claude run      --account A --serves W --binding FILE --cwd D --model M
                     [--effort E] [--resume S] [--writable D]... [--capture] < PROMPT
seat-claude usage    --account A --json
seat-claude export|accepts|import|where|forget --request FILE --json
seat-claude health   --json
```

Copied from v2 at `4426287d6c542f155ff9cfbe9fc00d68f0416b1c`.

## Settings

`[seat-claude]` of the host file, every key optional:

| Key | Default | |
| --- | --- | --- |
| `logins` | `.config/hgl-ai/seat-claude/logins` in `$HOME` | account `A`'s login is `<logins>/A` |
| `program` | `claude` on `PATH` | |
| `host` | the host name | a usage record's `host` |
| `max_line` | 16 MiB | the longest line of the CLI's output kept |
| `usage_timeout` | `2m` | one usage or version probe |

A binding's directory, `where`'s answer, is `<login>/sessions/<seat parts>.<number>`.
It is the CLI's `CLAUDE_CONFIG_DIR` for that binding's runs and links the login's saved
credentials, so a binding signs in as its login and holds no other binding's session.

## Layout

- `src/shared/`: the shared half, for the next seat units (#2484-#2486): the
  process start, `Masker`, `Ended`, the turn's types, the capture, the binding, the
  login's place, stamps, the unattended launch. About 1155 lines without tests,
  blank lines or comments; 667 of them are the process start (`proc.rs`).
- `src/claude/`: the Claude arm: the parser, the command line, the capture, the
  credential probe, usage, the session files, `run` and `login`.
- `src/commands.rs`, `src/cli.rs`: the commands, through the kit's `command::run`
  where they answer with one value. `run` and `login` write their lines through one
  function, `cli::lines`, on the reader and writer that it is given; the CLI is the
  host file's `program`, so a test gives a stand-in (#2483 point 8). #2500 replaces
  that function with the kit's (#2499).
- `tests/`: the integration tier (`--features integration`): the built program with
  `tests/stand-in/claude`, which stands in for the CLI, and v2's real-process tests of
  the process start.

## Contract tier

Each record that the integration tier makes of the nine commands (`args`, the request,
the binding and `env` of a run, its `lines`, its `result`, its `exit`) passes its
schema by the kit's `testing::player::Contracts::check`, and one test reaches each arm
of each contract that the adaptor can (`every_arm_of_the_nine_contracts_…`).
`accepts`' `bad-tags` is reached only by tags that the schema refuses, so no record of
it can pass; its unit test has it. A session of another vendor is `task-only` to
`accepts` and `not-accepted` to `import`. The one call `testing::contract::command`
is #2500's, after #2499.

## Moved from v2, with their tests

| v2 | here |
| --- | --- |
| `crates/seats/src/adapter.rs`: `Parser` (claude), `command_with_env`, `cargo_path`, `TurnInput`, `Parsed`, `TurnOutput`, `is_quota`, `is_rate_limit`, `is_network` | `claude/parser.rs`, `claude/command.rs`, `shared/turn.rs` |
| `crates/seats/src/adapter/capture.rs` (claude) | `shared/capture.rs`, `claude/capture.rs` |
| `crates/seats/src/proc.rs`: `run`, `reap`, `Masker`, `Ended`, the listing | `shared/proc.rs` |
| `crates/seats/src/proc/testing.rs` | `shared/proc.rs` `testing` |
| `crates/usage/src/lib.rs` `collect_claude`, `run_claude`; `parse.rs` claude; `auth.rs` claude; `unattended.rs` | `claude/usage.rs`, `claude/auth.rs`, `shared/unattended.rs` |
| `crates/config/src/login.rs` claude: `variable`, `overriding_credentials`, `sign_in`; `provider.rs` `login_dir` checks | `claude/mod.rs`, `shared/login.rs` |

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

- `where` gives an absolute path; the example's `sessions/impl-demo-12.2` is relative.
- `--capture` writes v2's `Captured` to `<binding dir>/captures/<uuid>.json`, and the
  result line names it as `capture` (#2395). run.v1 names no field for it, and the
  file is not in the turn's directory: the adaptor reads none of the run's `env`.
- For #2450, on the real CLI: that it refreshes credentials through the link, signs in
  without a terminal, and finds a session moved into its cwd's project for `--resume`.
- On macOS a login's own directory is not available (v2: login profiles need Linux).
- `recipe.toml` and `tests.toml` have no settled format yet.
