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

The facts about the CLI here are those of Kimi Code 2.8.1, by its published source
(`MoonshotAI/kimi-code`, tag `@moonshot-ai/kimi-code@2.8.1`) and manual. What only a run of
the real program can settle is under "Open".

## One native login

v2 gives Kimi no separate login directory (`supported` of `crates/config/src/login.rs`
is false for it). `describe` reports `login_dir: {"available": false}`, which is no
fault (decision 15). Set `account` in `[seat-kimi]` of the host file to the one rules
account served by this OS user; any other account is refused.

The native login lives under `<home>/.kimi-code/` (`config.toml` and
`credentials/kimi-code*.json`). `seat-kimi login` runs `kimi login` in a directory of its
own, `<login>/sign-in.<id>`, and then installs what it wrote there: with a sign-in present
the CLI would renew that and show no code. The next login removes what a stopped one left.

Optional settings in `[seat-kimi]`:

- `account`: the single rules account on this OS user.
- `home`: absolute canonical user home (default `$HOME`; in the scratch home that `cap`
  gives a run on macOS, the user's home by the system's list). A service on macOS whose
  `HOME` is another has to set it: `where` refuses and `health` fails until then; refuses `/`, `.`, `..`,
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

`run` passes `--output-format stream-json -m MODEL [--session=ID] [--add-dir DIR]... --prompt=PROMPT`
with closed stdin, `NO_COLOR=1`, no update and no telemetry, optional
`KIMI_MODEL_THINKING_EFFORT`, and Cargo's bin directory on `PATH` (#2802). Not `--auto`: the
CLI refuses it beside `--prompt`, which already asks nobody. No inherited `KIMI_*` or
`MOONSHOT_*` reaches the CLI. Prompts over 100 KiB or containing NUL are refused as
`cannot-start` before launch.

The CLI keeps a session as `sessions/<workspace>/<id>/`, with `state.json` and
`agents/<name>/wire.jsonl`. It names the session at the end of a turn that succeeded, and
not otherwise. It goes on with one only in the directory that `state.json` names, so
`--resume` sets that to the run's first.

`export` writes all files of the session but links and logs into one file of JSON lines, and
`import` reads that (`src/kimi/session/bundle.rs`); `kimi export` makes a ZIP for a bug
report that no command reads. `replay` keeps what the user and the assistant said, in the
form in which the CLI writes sessions that it imports. `accepts` returns `["task-only"]`
alone until #2450 proves handover levels on the real CLI.
`forget` moves `sessions/` in one step to `sessions/.ending/`, takes links out, and publishes
it as `sessions/.ended/<binding>.<utc>/` until `keep_transcripts` expires it. What a stopped
one left there the next `forget`, `where` or `usage` finishes. It marks the session
forgotten, and removes the binding.

## One sign-in for all bindings

The CLI renews a sign-in when half its life is over, by a new file renamed over the old. In a
binding that would replace a link, and the login's own refresh token can be used up by it
(#605). `cap` grants this adaptor no read of the native login either. So, after seat-claude
(hgl-ai#3797), in `src/kimi/renewal.rs`:

- A binding holds copies of `config.toml` and the credential. The copy says that its sign-in
  has no life, so that a worker's CLI renews it only in the last 5 minutes.
- Until the login is bound to an account, a copy has no refresh token: nobody could say
  whose a renewed one is.
- A running CLI writes its new sign-in with no lock. A copy is therefore exchanged, not
  written over, and what it took the place of is looked at.
- Where the file system cannot exchange, or a binding lacks a part of its copy, it is put
  right as a whole, and only while no run holds it.
- A sign-out, and a new sign-in also of the same account, ends every copy of before. Each
  binding is first noted as void in `<login>/renewal.void/`, where no worker can write: what
  is written there counts for nothing until a command has put the binding right, which it
  does while no run holds it. Only then does `seat-kimi login` install the new sign-in. The
  note names the new one and counts only if that became the login's, so a login that is
  stopped before loses no renewed sign-in, also where the old one cannot be read then. An
  offer that is kept for its binding names the sign-in that it was made for. A sign-in made
  by hand in the native place is found by the next `where`, `usage` or `forget`.
- A run that holds its binding then goes on with the new access token, without what renews
  it, where its CLI finds that under the same name. Else it loses its copy.
- A run begins only with `.hgl-ready` in its binding, which goes when the binding is void. A
  worker can write that file, so it guards against a mistake and not against a worker. What
  a caller can trust is `where`, before each run as **roles** does it: it is outside the
  sandbox, fails while a run holds the binding, and puts both files of the login right.
- `where`, `usage` and `forget`, and `run` where it has no sandbox, renew a login once half of
  its life is over, at the latest 20 minutes before its end, and give it to every binding. A
  running CLI reads its file again before each request.
- A newer sign-in in a binding is only an offer, since a worker can write there. The vendor
  renews it outside the sandbox (`kimi login`, which asks nobody while it has one) and names
  its account (`/me` of `[seat-kimi.usage]`). That of another account is refused. Without an
  answer it stays, also when its binding is forgotten: `forget` holds the binding while it
  saves that, and where it cannot, the binding stays.
- `.renewal.account` binds the login to its account. A person may also sign in by hand with
  `kimi login` in the native place: the login is then bound anew.

## Known limits

- The CLI loads `AGENTS.md` of the checkout by itself and 2.8.1 has no switch for it, so a
  session whose layer comes from **roles** reads it twice, as with seat-agy (#5119).
- MCP servers of a checkout do not start: the CLI takes them only from a folder that a person
  trusted, and a binding has no such record.
- `cap` lets a run read `.local/bin` of the home, not `.kimi-code/bin`: install the program
  there, or set `program` to a place that `cap` grants.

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
- `integration/seat.rs`, `integration/examples/mod.rs`, `tests/stand-in/kimi`: contract player tests
  and integration tests with a stand-in CLI (no real CLI, sign-in or fleet login).

The v2 role tests are covered here at the adaptor boundary:

- `kimi_print_turn_resumes_after_bridge_restart` supplies the prompt, cwd, model,
  effort, and resume cases. The stand-in runs in a fresh adaptor process on each
  call. Bridge restart, the turn lock, bus acknowledgement, and saved task
  families belong to the role.
- `kimi_seat_without_usage_kimi_refuses_to_start` supplies the missing usage
  configuration case. The bridge startup refusal and dead-letter routing belong
  to the role.
- `kimi_print_quota_refusal_uses_the_next_binding` supplies the quota result and
  diagnostic redaction cases. Selecting the next binding and sending the notice
  belong to the role.

The frame is copied from `seat-claude`. What differs, and why:

| `src/cli.rs` | Why |
| --- | --- |
| `Paste`, `MAX_CODE` and the thread that reads a code: gone; `login` reads its request like the rest | a device code asks nothing back |
| `main` calls `dispatch`, which takes the parser; the tests' `call` gives one with a home of its own | the native login is in the home, which no test may read |
| The names of the unit, the program and the account; `by` is `pasted` where a refusal is tested | the vendor; `device` is the way that works here |

| `src/commands.rs` | Why |
| --- | --- |
| `SeatKimi`, `stand_in`, `config_by`: no reader of a code, the account as a setting, the fixture's home | one native login for an OS user, in the home |
| `turn`: `check_prompt` in place of the one bound; `cannot_start` by `run_error` | the prompt is an argument: 100 KiB and no NUL |
| `sign_in`: no code is read | a device code |
| `describe_value`, `describe`: `login_dir` is never available; the version is asked with an empty home | decision 15; #2847 |
| `login_of`, `store_of`, `login_error`: new | the login and its bindings are in two places; sessions outlive the login |
| `usage_of`: `expire` first, `settle`, the vendor's address, the account noted | no CLI runs here; an idle login is renewed |
| `settle`, `expire`, `in_words` | the held lock goes to the caller; the shared settings of `kept.rs`; the injected clock |
| `export`, `import`, `read_bundle` | `store_of`; the time of a replay; the unit has no `read_regular` |
| `where_`, `forget` | the binding is held while its copy is placed or saved |
| `checks`, `unsafe_root`, `left_behind` | one native login, its regions and the bindings, in place of a directory for each login, its renewal and its staging |
| The tests | the same cases on Kimi's login and session; those of pasted codes, the keychain and login directories are gone |

`build.rs` embeds the contracts' examples and not the kit's process suite, which seat-claude
runs. `integration/` has the same two parts, with Kimi's stand-in and fixtures.

The Kimi-specific device login, binding setup, transcript transfer and retention
are new because the v2 adaptor has no implementation of those v3 commands. The
usage transport connects the moved v2 usage mapping to the standalone command.

## Taken over from the other adaptors since 27 December

- One sign-in for all bindings, offers, the bound account, the staged sign-in (seat-claude).
- One step for the kept transcript, and locks and records that are no regular file are
  refused at once: #7900 points 1 and 3. A retried `forget` adds no line twice: #7900 and
  #7901 point 6. A retention setting is read again under its lock: #7901 point 2.
- Not applicable: the keychain on macOS (this CLI keeps a file), the CLI's log scans (#7900
  point 7, #7496 point 8: usage comes from the vendor's address), the denied tools and hooks
  of Claude Code, and the kit's `forgotten` record, which needs the login's lock in a run.

## Open

For a run of the real program, each an assumption of this adaptor:

1. `kimi login` in an empty `KIMI_CODE_HOME` shows its address and code without a terminal,
   and its two files work when moved to the native place.
2. `kimi login` with a credential whose `expires_at` is 1 renews it and ends with exit 0.
3. The life of a sign-in (`expires_in`). At 20 minutes or less two workers can renew one
   token at the same time, and the slower is refused: then allow one worker.
4. A turn in `cap` signs in with its binding's copy, and the next `usage` takes over what the
   CLI renewed.
5. A spent allowance ends with `provider.rate_limit` on stderr, and not with HTTP 403.
6. `-S ID` finds a session after `state.json` was given another `cwd`.
7. `KIMI_MODEL_THINKING_EFFORT` is taken for each model of the account.
8. `/me` gives `user_id`, and `/usages` the four windows.
9. For #2450: a session imported with `full` and with `replay` goes on.
