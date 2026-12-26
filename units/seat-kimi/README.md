# seat-kimi

The seat adaptor of Kimi Code CLI (design/v3/3-contracts.md, seat adaptors; #2486 of
#2395). It provides the nine `cmd.seat.*.v1` commands and has no hub identity:

```
seat-kimi describe --json
seat-kimi login    --request FILE --json              (device code)
seat-kimi run      --account A --serves W --binding FILE --cwd D --model M
                   [--effort E] [--resume S] [--writable D]... [--capture] < PROMPT
seat-kimi usage    --account A --json
seat-kimi export|accepts|import|where|forget --request FILE --json
seat-kimi health   --json
```

The shared half lives in `kit/src/adaptor/` (`hgl_ai_kit::adaptor`, #2604). The command
frame follows `units/seat-claude/` after #2605, adapted for Kimi's single native login
(as in `seat-agy`) and device sign-in (as in `seat-codex`).

## One native login

v2 gives Kimi no separate login directory (`supported` of `crates/config/src/login.rs`
is false for it). `describe` reports `login_dir: {"available": false}`, which is no
fault (decision 15). Set `account` in `[seat-kimi]` of the host file to the one rules
account served by this OS user; any other account is refused.

The native login lives under `<home>/.kimi-code/` (`config.toml` and
`credentials/kimi-code*.json`). `seat-kimi login` runs `kimi login` with
`HOME = <home>` and `KIMI_CODE_HOME = <home>/.kimi-code` so the sign-in environment
matches turns (hgl-ai#605).

Optional settings in `[seat-kimi]`:

- `account`: the single rules account on this OS user.
- `home`: absolute canonical user home (default `$HOME`); refuses `/`, `.`, `..`,
  repeated or trailing `/`, and symlinked path components (#2846).
- `logins`: binding root (default `<home>/.config/hgl-ai/seat-kimi/logins`).
- `program`: bare command name or plain absolute path (#2816); default
  `<home>/.kimi-code/bin/kimi` when executable, else `kimi` on `PATH` (v2
  `runtime_program`).
- `host`: reporting host label in usage records (default hostname).
- `max_line`: maximum kept CLI output line length in bytes (default 16 MiB).
- `usage_timeout` (`2m`), `login_timeout` (`15m`), `cleanup_timeout` (`5s`),
  `drain_timeout` (`2s`), `keep_transcripts` (`14d`): bad values keep the last good
  value in `<logins>/.hgl-settings.json` and warn in `health`.
- `[seat-kimi.usage]`: trusted regional usage origins (`managed`, `default_region`,
  `regions`), moved from v2 `[usage.kimi]`. `usage` calls only configured HTTPS origins
  (`/me` and `/usages`).

`describe` runs `kimi --version` with a disposable empty `HOME` (#2847).

## Bindings, sessions and transcripts

`where` prepares and returns `<logins>/<account>/sessions/<binding>`, using the kit's
lowercase binding key (with `~<mask>` hex suffix for mixed-case repositories, #2765,
#2769). Locks live under `sessions/.locks/<binding>` and forgotten marks under
`sessions/.forgotten/<binding>`.

Each binding runs Kimi with `HOME = <binding>` and `KIMI_CODE_HOME = <binding>/.kimi-code`.
`where` and `run` symlink `<home>/.kimi-code/config.toml` and the active credential file
into the binding without following links. If the CLI writes a regular file over a link in
the binding during a token refresh, the native login under `<home>/.kimi-code/` survives
untouched (#605, #2794), and the next `where` or `run` restores the link.

`run` passes `--output-format stream-json -m MODEL [--session=ID] [--add-dir DIR]... --prompt=PROMPT`
with closed stdin, `NO_COLOR=1`, optional `KIMI_MODEL_THINKING_EFFORT`, and Cargo's bin
directory on `PATH` (#2802). Prompts over 100 KiB or containing NUL are refused as
`cannot-start` before launch.

`export` and `import` transfer `<binding>/.kimi-code/sessions/<id>.jsonl`. `accepts`
returns `["task-only"]` alone until #2450 proves handover levels on the real CLI.
`forget` moves `<id>.jsonl` transcripts to `sessions/.ended/<binding>.<utc>/` until
`keep_transcripts` expires them, marks the session forgotten, and removes the binding.

## Health

`health` starts no CLI and writes nothing. It reports `settings`, `cli`, `login-dir`,
`usage` (`[seat-kimi.usage]`), `logins`, `logins-root`, and any interrupted `imports`
or `ending` leftovers.

## Source and proof

Copied from v2 at `96f595fd` (with shared kit adaptor from `4426287d`).

- `src/kimi/parser.rs`, `src/kimi/command.rs`: `check_prompt`, `event`, `finish` from
  `crates/seats/src/adapter/kimi.rs`, the Kimi arm of `command_with_env` and `cargo_path`
  from `crates/seats/src/adapter.rs`, and `model_args`/`model_env`/`EFFORTS` from
  `crates/config/src/lib.rs`, with inline tests on `fixtures/kimi-ok.jsonl` and
  `fixtures/kimi-quota.synthetic.jsonl`.
- `src/kimi/capture.rs`: Kimi arm of `crates/seats/src/adapter/capture.rs` with inline tests.
- `src/kimi/auth.rs`, `src/kimi/usage.rs`: OAuth file login validation, `limits`,
  `account`, `usage_base` from `crates/usage/src/kimi.rs` and `KimiUsage`/`KimiRegion`/
  `https_origin` from `crates/config/src/usage.rs`, with inline tests.
- `src/kimi/mod.rs`: `default_program` from `runtime_program` of `crates/seats/src/lib.rs`.
- `tests/seat.rs`, `tests/examples/mod.rs`, `tests/stand-in/kimi`: contract player tests
  and integration tests with a stand-in CLI (no real CLI, sign-in or fleet login).
