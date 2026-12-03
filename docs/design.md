# Design

Status: proposed; implemented. The contract between the crates of this repository.

**Principle — generic by design.** Repositories, paths, models, hosts and release
flows are configuration; the HGL fleet's needs decide which features come next, and
none of its names are compiled in. HPH, 2026-11-30 (hgl-ai#433): "this tooling was
developed to support the creation of the hgl tool set, but it should be generic in the
sense that other projects could use this for their AI Fleet. So we should ensure that
whatever we do is not tied to our current use-cases, but rather the current use-cases
drive the feature expansion." Known exceptions are tracked in hgl-ai#441.

## 1. One binary

`hgl-ai` ships one Rust binary for Linux (x86_64, aarch64; static musl) and
macOS (Apple Silicon). It replaces the Python package, the MCP server and the
shell scripts of the earlier file queue. It shells out to `git`, `gh`,
`nats-server`, `systemctl`/`launchctl`, `tmux` and the agent CLIs; it links
no GitHub or git library.

| Crate | Owns | Depends on |
| --- | --- | --- |
| `proto` | Note, kinds, receipts, host, tree and lock records, name and key validation, message ids. No I/O. | — |
| `config` | `config.toml` schema, defaults, path expansion, load and save. | `proto` |
| `bus` | NATS connection, provisioning, send, inbox fetch, ack/nak/term/in-progress, KV, leases. | `proto`, `config` |
| `cap` | Memory and time caps for a command tree (`systemd-run --user --scope` on Linux, `setrlimit` and a resident-memory watchdog elsewhere; macOS does not enforce `RLIMIT_AS`, so there the watchdog alone limits memory). A bridge turn gets a transient slice of its own, `app-hgl_ai_turn_<id>.slice` with the seat's `MemoryMax`, named in `HGL_AI_SLICE`; a cap inside the turn puts its scope there. The command leads a process group, which is signalled too. Tests that go over a cap on purpose run only with `HGL_AI_OOM_TESTS=1` (CI sets it). | — |
| `tree` | Worktree layout, create, register, salvage, remove, stale listing. | `proto`, `config`, `bus` |
| `bridge` | Seat loops, runtime adapters, prompt building, heartbeats, failover, usage scheduling, cleanup on `landed`. | `proto`, `config`, `bus`, `cap`, `tree`, `usage` |
| `install` | Hub and client installers, user services, `nats-server` provisioning, skill installation, agent launch. | `config`, `bus` |
| `gh` | Coordinator service, merge gate, landing, pin sync, release watch, tap release; `backlog` and `HGL_METRICS`. Landing and release watch hold the hub lease `HGL_LOCKS/lock.land.<repo>`, so they exclude each other across hosts. | `proto`, `config`, `bus` |
| `owner` | Owner channel: thread records, events, the console's fold, status reports, `decisions.log`. | `proto`, `bus` |
| `notify` | Owner notifications: ntfy, Slack webhook, SMTP; first channel that accepts. | `config` |
| `usage` | Runtime usage sources, account fingerprints and the `usage show` table (PROTO-23). | `proto` |
| `console` | The owner's web console: pages, the telemetry page (`web/`), its API, passkey and OAuth sign-in, the fold, ticks. | `proto`, `config`, `bus`, `owner`, `gh`, `notify` |
| `build` | Recipes, output parsers, bounded summaries, executors (this host under `cap`; a remote over one owned ssh connection), the build driver, the builder service (`docs/build.md`). | `proto`, `config`, `bus`, `cap`, `tree` |
| `hgl-ai` | The `clap` command line; thin over the crates. | all |

Async runtime `tokio`; NATS client `async-nats`; errors `anyhow` at the edge,
`thiserror` in libraries; logs `tracing` to stderr. Web: `axum`, `axum-server`
(TLS), `webauthn-rs` (passkeys), `reqwest` (GitHub, Apple and Google sign-in,
notifications), `ring` (`id_token` signatures), `lettre` (SMTP).
TLS is `rustls` with `ring` only. Rust 1.89 or later.

The signed-in console (`crates/console/web`) is a React 18 single-page app in
TypeScript (strict), built by Vite: AG Grid React (Community) for the tables, Tailwind
and Radix for tabs, a small CSS token layer for the light and dark themes, TanStack
Query for the console's JSON API, and `@nats-io/nats-core` with `@nats-io/kv` to watch
the hub's buckets over WebSocket (docs/owner.md §3). Versions are exact, with a lockfile. Its build output,
`web/dist`, is checked in and embedded (`include_dir`), so building the binary needs no
Node; changing the page means `npm ci && npm run build` in `web/` and committing
`dist` with the sources. CI and the `web` step of `recipes/hgl-ai.toml` (Node 22) run
the types, the vitest tests and the build, and fail when `dist` is not what the
sources build to.

## 2. Command line

```
hgl-ai server install [--listen ADDR] [--port 4222] [--store DIR] [--users] [--no-coord]
                [--no-console] [--console-url URL] [--console-user EMAIL=HANDLE ...]
                [--console-listen ADDR] [--server-user NAME] [--server-home DIR]
                [--print-root-steps] [--same-user]
hgl-ai server start|stop|status|uninstall
hgl-ai server user add NAME --role ROLE [--nkey PUBKEY] [--rotate]
hgl-ai server user list|remove NAME
hgl-ai client install --hub URL --token-file FILE --host LABEL [--work-root DIR] [--no-builder]
hgl-ai client uninstall
hgl-ai client train install|uninstall     the landing train's user timers (Linux)
hgl-ai init                               provision stream and buckets (idempotent)
hgl-ai doctor                             check config, hub, CLIs, skills, services, disk

hgl-ai seat add NAME --role ROLE --runtime claude|codex|agy|kimi (--tier T [--family F] | --model SLUG)
                [--effort E] [--fallback RUNTIME:FAMILY:TIER[:EFFORT] ...] [--headless]
hgl-ai seat list|remove NAME
hgl-ai agent start SEAT                   interactive session in tmux `hgl-SEAT`
hgl-ai agent attach|stop SEAT

hgl-ai bridge run [--seat NAME ...]       the daemon (the user service runs this)

hgl-ai note send --to SEAT --kind KIND [--repo R] [--issue N] [--head SHA] (--body TEXT | --body-file F)
hgl-ai note wait SEAT [--timeout DUR]     block, print, ack; holds the seat lock and lease
hgl-ai note peek SEAT                     print what the inbox has not acked; spends no delivery
hgl-ai state get|put|del KEY [VALUE|-] [--if-revision N]
hgl-ai state append KEY LINE|-
hgl-ai precheck rules get
hgl-ai precheck rules put FILE --if-revision N --reason TEXT
hgl-ai precheck judgement REPO PR HEAD [--dry-run]
hgl-ai precheck report [--since YYYY-MM-DD] [--json]
hgl-ai hosts
hgl-ai usage collect [--runtime R ...] [--dry-run]   one record per signed-in login (PROTO-23)
hgl-ai usage show                         every login's limits, with hours to reset
hgl-ai usage label ACCOUNT LABEL          an owner's label for a fingerprint; empty removes it

hgl-ai tree list [--stale] [--local] [--json]   HGL_TREES, or this host's work_root
hgl-ai tree remove SEAT REPO ISSUE [--review]  what the bridge does on `landed`, by hand

hgl-ai cap SIZE [--time DUR] [--no-address-limit] -- CMD ...   memory and time cap for a command tree

hgl-ai gh coord run [--once] [--dry-run]  coordinator service loop
hgl-ai gh tier REPO PR HEAD [--json]      minimum review tier and deciding paths
hgl-ai gh approve|sendback REPO PR HEAD (--body T | --body-file F)
hgl-ai gh merge-if-clean REPO PR HEAD     one gate attempt under the landing lock
hgl-ai gh land REPO PR HEAD               the gate until it decides, then the steps after the merge
hgl-ai gh pins sync
hgl-ai gh release watch SHA
hgl-ai gh tap release VERSION | tap formula --version V --checksums DIR

hgl-ai console run                        the owner's console (its user service runs this)
hgl-ai ask --title T --priority P [--issue R#N] [--context-file F] --question Q [--option L:LINE ...] [--suggest L]
hgl-ai thread list|show|reply|withdraw
hgl-ai status post|list
hgl-ai decision add|tail
hgl-ai build run [REPO] [--steps A,B] [--platform P [--builder L] [--base REF]] [--keep-going]
                [--detach] [--notify SEAT] [--dir D] [--log-dir D] [--recipe FILE]
hgl-ai build status|wait ID [--timeout DUR]
hgl-ai build list [--repo R] [--failed] [--limit N]
hgl-ai build log ID [STEP] [--bytes START-END]
hgl-ai build shell --platform P [REPO] [--head SHA]
hgl-ai build recipe show|edit|import|export|history [REPO|FILE] [--rev N]
hgl-ai builder run                        the builder service (the user service runs this)
hgl-ai builder list
hgl-ai builder drain|retire|resume LABEL
```

Every `gh` command takes `--dry-run`. Exit status: 0 success, 1 failure, 2 usage,
3 not ready (a gate is not satisfied, or `PARTIAL`: merged with a step after the
merge not done; the message says which), 10 hub unreachable.

## 3. Configuration

One file per host: `$XDG_CONFIG_HOME/hgl-ai/config.toml` (default
`~/.config/hgl-ai/config.toml`, also on macOS). `~` is expanded.

```toml
host = "build-1"                       # label; never a network name

[hub]
url = "nats://127.0.0.1:4222"
token_file = "~/.config/hgl-ai/hub.token"   # mode 0600

[paths]
work_root = "~/hgl-ai/work"            # every task directory lives here
data_dir = "~/.local/share/hgl-ai"     # bridge state, server store, logs

[limits]
memcap_gb = 96                         # GiB: cap of one agent turn's command tree (its slice)
min_free_gb = 200                      # decimal GB free under work_root; no new tree below it
stale_after = "3d"
turn_timeout = "2h"
failover_cooldown = "1h"               # back to the primary binding after a failover
disk_alert_every = "1h"                # a low or critical disk alert repeats this often (PROTO-26)
reclaim = "dry-run"                    # the daily reclaim pass of build output (PROTO-27): dry-run or off
target_budget_gb = 50                  # decimal GB an idle task tree's build dir may use

[github]
owner = "hhenson"
# token_file = "~/.config/hgl-ai/github.token"   # coordinator token, mode 0600
repos = ["hgl-compiler", "hgl_spec", "hgl_core", "hgl-project", "homebrew-hgraph"]
branch_prefix = "codex/"
wrapper = "hgl-project"
clone_url = "https://github.com/{owner}/{repo}.git"   # default
controller = "controller"              # default; the seat that gets the bridge's and coordinator's notes
queue_priority = ["hgl-compiler"]      # optional: these repositories first in the backlog's queue
# note_authors = ["<fleet login>"]     # logins whose Ready/Approved/Sent back/Blocked/Landed comments
                                       # count; `owner` always does, nobody else (default: owner only)

# [github.implementor_pool] (place after the other github keys)
# seats = ["worker-a", "worker-b"]     # explicit allowlist, in fallback order
# exclude = ["worker-b"]               # optional; exclusions always win
# max_active = 2                       # free below this many active tasks; 0 disables picking
# count_in_review = false              # whether a task waiting on review counts
# prefer_balanced = true               # default false
# balanced_models = ["gpt-6.1-terra"] # optional extra active model slugs
# frontier_models = []                 # optional extra active model slugs

# Specification repositories send review notes to the controller.
spec_repos = ["hgl_spec", "hgl_core"]

[github.review_pools.hgl-compiler]      # set this pool on the coordinator and sending hosts
seats = ["r1", "r2"]                    # fallback for omitted tiers
# tier1 = ["r1"]                       # balanced reviewer seats
# tier2 = ["r1"]
# tier3 = ["r2"]                       # frontier reviewer seats

# Defining [github.gate] (including any [github.gate.<repo>] table) replaces the
# entire default gate map; include every repository whose defaults you need.
[github.gate.hgl-compiler]             # per repository; every key optional
review_receipt = true                  # default: a clean receipt from another family (ROLE-11)
verdicts = ["linux", "mac", "windows"] # local build verdicts the merge needs (a platform; `mac` is macOS)
hosted = "required"                   # default: enforce hosted checks (ROLE-20)
# train = true                        # opt in per repository, including specs
checks = ["lint", "test (ubuntu-latest)", "cpp (plain, runtime and core)", "cpp (plain, sdk)",
          "cpp (sanitize, runtime and core)", "cpp (sanitize, sdk)"]   # required (ROLE-20)
relax_required = ["lint", "test (ubuntu-latest)", "cpp (plain, runtime and core)", "cpp (plain, sdk)",
                  "cpp (sanitize, runtime and core)", "cpp (sanitize, sdk)"]

[github.gate.hgl-ai]
checks = ["lint", "test (ubuntu-latest)"]
# Empty by default for other repos. Both sides of a rename must match.
verdicts_skip_paths = ['^docs/', '\.md$', '^\.github/workflows/']
relax_paths = ['^docs/', '\.md$', '^\.github/workflows/']
relax_required = ["lint", "test (ubuntu-latest)", "web"]
verdicts = ["macos"]
hosted = "advisory"                   # built-in hgl-ai setting, after all local verdicts pass
train = true
# coordinator_lands = true             # explicit opt-in, default false in every repository
# Repositories in spec_repos need owner_bar = true for coordinator_lands or train.
# tier3_paths defaults to the built-in hgl-ai prefix list. Set it to replace that list.
# tier3_new_exceptions = ["crates/gh/tests/example.rs"]  # clear an exact new path

[github.gate.hgl-project]
checks = ["docs/readthedocs.org:hgl-project"]   # a commit status

[github.gate.hgl_spec]
owner_bar = true                      # architect sign-off and no open owner question
# owner_question_labels = ["needs-owner"]  # default
review_receipt = true                 # also hgl_core and hgl_std; no named checks or verdicts

[github.gate.hgl_core]
owner_bar = true
review_receipt = true

[github.gate.hgl_std]
review_receipt = true

[github.gate.hgraph]
hosted = "required"                   # require hosted checks on the head while builders are unavailable

[github.gate.hgl-runtime]
review_receipt = true

[github.gate.homebrew-hgraph]
checks = ["linux-formula"]

[models.claude]
frontier = "claude-opus-5-5"
balanced = "claude-sonnet-5-5"
fast = "claude-haiku-5-5"

[models.gpt]
frontier = "gpt-6.2-astra"
balanced = "gpt-6.2-sol"
fast = "gpt-6-luna"

[models.gemini]
frontier = "gemini-4-neon"
balanced = "gemini-4-hydrogen"
fast = "gemini-3.8-flash"

[[seat]]
name = "w1"
role = "implementor"                   # controller|architect|triage|implementor|reviewer
runtime = "codex"                      # claude|codex|agy|kimi
tier = "frontier"                      # or `model = "<slug>"` to pin one
effort = "high"
fallback = [{ runtime = "agy", family = "claude", tier = "frontier" }]

[builder]                              # all optional
concurrency = 1                        # builds at a time on this host
sdk = { hgraph = "~/sdk/hgraph" }      # needs = ["sdk:hgraph"]; steps see HGL_SDK_HGRAPH
local = true                           # false: only drive the remotes
credential = "~/.config/hgl-ai/hub-users/lab1-builder.cred"  # a `builder` hub user: writes verdicts

[[builder.remote]]                     # a proxy builder's remote (docs/build.md §2a)
platform = "windows"
ssh = "winbox"
work_dir = "C:/hgl-ai/work"
shell = "powershell"

[server]                               # hub host only
listen = "127.0.0.1"
port = 4222
store_dir = "~/.local/share/hgl-ai/nats"
nats_version = "2.15.3"
auth = "users"                         # a hub user per client; "token": older single token
units = "system"                       # the server user's: system units; default "user"

[fleet]                                # headless controller policy (docs/owner.md §5)
status_post_every = "3h"               # default: every tick
[fleet.open_prs]
hgl-compiler = 6                       # a repository not listed has no cap
[[fleet.track]]                        # tick step 8: a phased programme (docs/owner.md §5)
issue = "hgl-ai#728"
through = 6
[[fleet.prefer]]                       # first matching row wins; see examples/hgl-fleet.toml
class = "simple"
models = ["gpt-6.1-terra"]

[console]                              # hub host only (docs/owner.md)
listen = "127.0.0.1:8443"              # loopback or tailnet address, never 0.0.0.0
url = "https://hub.example.ts.net"     # the stable name passkeys are bound to
# tls_cert = "~/.config/hgl-ai/console/cert.pem"   # omit both behind a TLS proxy
# tls_key = "~/.config/hgl-ai/console/key.pem"
users = [{ email = "owner@example.com", handle = "This Dude", github = "<login>" }]
status_every = "2h"
session_ttl = "7d"

[console.github]
client_id = "Iv1.0123456789abcdef"
secret_file = "~/.config/hgl-ai/console/github.secret"   # mode 0600

[console.apple]
client_id = "com.example.hgl-console"  # Services ID
team_id = "ABCDE12345"
key_id = "KEY1234567"
key_file = "~/.config/hgl-ai/console/apple.p8"           # mode 0600

[console.google]
client_id = "0123-example.apps.googleusercontent.com"
secret_file = "~/.config/hgl-ai/console/google.secret"   # mode 0600

[[console.notify]]                     # tried in order
kind = "ntfy"
url = "https://ntfy.sh/<topic>"
# token_file = "~/.config/hgl-ai/console/ntfy.token"

[[console.notify]]
kind = "slack"
webhook_file = "~/.config/hgl-ai/console/slack.url"

[[console.notify]]
kind = "email"
smtp = "smtp.example.com:587"
tls = "starttls"                       # or "tls", or "none" (loopback only)
from = "console@example.com"
# to = ["owner@example.com"]         # default: every user's email
# user = "console@example.com"
# password_file = "~/.config/hgl-ai/console/smtp.password"
```

`gh tier` checks the PR's current head and reads its diff by commit ID. It
refuses a moved head or an incomplete file list. GitHub's comparison API
returns at most 300 files. `tier3_paths` matches
repository-relative prefixes on either side of a rename. hgl-ai also treats
unlisted paths in sensitive crates as tier 3 until an exact path is cleared
through `tier3_new_exceptions`. A `risk-high` label on the PR, a same-repository
branch's task issue or a GitHub closing issue raises the minimum to tier 3.

Docs and standalone test files qualify for tier 1. GitHub workflows, recipes,
`AGENTS.md`, `Cargo.toml` and `Cargo.lock` files at any depth, `skill/`,
`docs/roles.md` and `docs/protocol.md` require at least tier 2.
A source fix can qualify for tier 1 on a same-repository PR with at least
one task or closing issue. Every associated issue must be in the PR's
repository and labelled `bug`. The fix can touch at most three files and
have at most 40 added plus deleted lines outside tests. Paths with a tier
2 or tier 3 minimum keep that minimum. Other changes default to tier 2.

`hub.token_file` holds the host's hub credential: its own hub user's NKey seed, or
the shared token of an older hub. `HGL_AI_HUB_CREDENTIAL` overrides it for one
process; the coordinator and console services set it to their own users.

A model's family comes from the `[models.<family>]` table that names it; an
`agy` seat with a Claude slug is family `claude`.

## 4. Runtime adapters

| Runtime | Turn | Resume | Model and effort |
| --- | --- | --- | --- |
| `claude` | `claude -p --output-format stream-json --verbose` | `--resume ID` from the last turn's `session_id` | `--model`, `--effort` |
| `codex` | `codex exec --json --strict-config -` | `codex exec resume --json --strict-config ID -` | `-m`, `-c model_reasoning_effort=E` |
| `agy` | `agy --input-format stream-json --output-format stream-json` | `--conversation ID` | `--model SLUG-EFFORT`, `--effort` |
| `kimi` | `kimi --output-format stream-json --prompt=PROMPT` | `--session=ID` from `session.resume_hint` | `-m`, `KIMI_MODEL_THINKING_EFFORT` |

- The bridge delivers prompts on stdin. `claude -p` and `codex exec -` read text. `agy`
  reads one line `{"event":"user","message":{"role":"user","content":PROMPT}}`
  in stream mode. Kimi print mode requires a command-line argument. The launcher
  passes it at exec and rejects prompts over 100 KiB or containing NUL. Each turn's
  prompt is kept in the task directory's `prompts/`.
- A seat keeps one session per task, so context carries across that task's
  turns and is dropped when the task ends. Reviewers always start fresh.
- The bridge runs each turn under `cap` with the seat's limit, in its own slice,
  in the task's worktree. `codex` runs under a named permission profile
  (`default_permissions`, `permissions.hgl_task`): the disk readable, the task
  directory and the clone writable, the network on. Not `workspace-write` with
  `writable_roots`: that makes each root's `.git`, and a `gitdir:` pointer's
  target, read-only, so a worktree could not commit (hgl-ai#29). With
  `--strict-config` a CLI without profiles fails the turn instead of ignoring
  the keys and running read-only, without network; `doctor` runs the profile
  under `codex sandbox` and loads the configuration under `--strict-config`
  (hgl-ai#59). `claude`
  (`--permission-mode bypassPermissions`, `--add-dir`) and `agy`
  (`--dangerously-skip-permissions`) run with the user's own permissions. Kimi
  print mode auto-approves tools and uses the Linux seat account or macOS
  Seatbelt profile, with a grant for the seat's Kimi state. A turn
  that exceeds `turn_timeout` is stopped and counted as a failure (PROTO-8).
- The adapter recognises quota from the runtime's error protocol. Kimi 2.8.1
  uses a terminal `provider.rate_limit` diagnostic on stderr. A retry event
  alone does not trigger fallback.

## 5. Worktree layout

```
<work_root>/
  <seat>/<repo>-<issue>/
    src/        git worktree of the seat's clone, branch <branch_prefix>q<issue>-<slug>
    build/      CARGO_TARGET_DIR, CMake build trees
    tmp/        TMPDIR
    task.json   seat, repo, issue, head, branch, created, session ids, seq of the note that made it,
                families of the turns that ran (implementor trees)
    turn.lock   flock held for a turn; inherited by the agent while it reads the prompt from a pipe
    log/        the last turns' stdout and stderr
    prompts/    the last turns' prompts, <UTC>-<runtime>.md beside their logs
  clones/<repo>/  one bare-ish clone per repository and host, shared by seats
  salvage/<seat>-<repo>-<issue>-<UTC>.patch
```

A pushed or local `<branch_prefix>q<issue>-*` branch is resumed whatever its slug. Only a
new branch asks GitHub for the issue's title, every word kept in `<slug>`; when `gh` fails
or times out, or during a hold, the note's first line names it, less its `[runtime] Head:`.

Reviewer tasks use `<seat>/<repo>-<pr>-review/` with a detached checkout of
`head` merged onto `main`.

## 6. Services

`hgl-ai server install` writes system services run as the server user (`hgl-ai`,
home `/var/lib/hgl-ai`; on macOS `_hgl-ai`, `/Library/hgl-ai`); `client install`
writes the owner's user service. `server install --same-user` writes user services
for all four.

| Service | Runs as | Linux | macOS |
| --- | --- | --- | --- |
| Hub | server user | `/etc/systemd/system/hgl-ai-hub.service`: `nats-server -c <data_dir>/nats.conf` | `/Library/LaunchDaemons/io.github.hhenson.hgl-ai.hub.plist` |
| Coordinator | server user | `hgl-ai-coord.service`: `hgl-ai gh coord run` | `io.github.hhenson.hgl-ai.coord` |
| Console | server user | `hgl-ai-console.service`: `hgl-ai console run` | `io.github.hhenson.hgl-ai.console` |
| Bridge | owner | `systemd --user` `hgl-ai-bridge.service`: `hgl-ai bridge run` | LaunchAgent `io.github.hhenson.hgl-ai.bridge` |
| Builder | owner | `systemd --user` `hgl-ai-builder.service`: `hgl-ai builder run` | LaunchAgent `io.github.hhenson.hgl-ai.builder` |

Linux services enable lingering (`loginctl enable-linger`) when the user
allows it, so they survive logout.

## 7. Skill

`skill/SKILL.md` teaches an agent its role and the `hgl-ai` commands it may
use. `client install` copies it to each installed CLI:

| CLI | Path |
| --- | --- |
| Claude Code | `~/.claude/skills/hgl-ai/SKILL.md` |
| Codex | `~/.codex/skills/hgl-ai/SKILL.md` |
| Antigravity | `~/.gemini/config/skills/hgl-ai/SKILL.md` |
| Kimi Code | `~/.kimi-code/skills/hgl-ai/SKILL.md` |

## 8. Release

The lander imports a changed `release.toml` from the merge commit to
`HGL_BUILD/release.<repo>`. An admin can also run
`hgl-ai gh release import REPO FILE`. Run `hgl-ai gh bump REPO[:NAME] --dry-run`
to inspect the selected release and active revision. With explicit version
sources, the preview reads every file at the same main commit, checks the
versions agree, and calculates a candidate from the current version and
remote tags. Semver supports `--part major|minor|patch` (default `patch`).
See the [workspace, lockfile and TOML key configuration](../release.toml).

Execution takes a per-repository hub lease and records the version, base,
configuration revision, PR head and publication progress under
`HGL_BUILD/bump.<repo>`. The authenticated fleet account pushes the branch and opens
the version PR. The owner requests bot review and the lander supplies the
code-owner approval. The ordinary landing gate checks the exact version edits
and file modes against main before granting tier 1. A verified landing and
the owner's authenticated GitHub login authorise a create-only tag push.

For tag-triggered releases, the monitor checks each named workflow on the tag
and merge SHA. The GitHub release target verifies uploaded asset and sidecar
digests. A workflow-created tap PR must contain the exact rendered formula
from the tagged repository's `packaging/<formula>.rb.tmpl`. The default tap
branch is `<branch_prefix><formula>-<version>`. A target can override
`template` and `branch` (with one `{version}` placeholder). Status publication
uses a stream checkpoint so retries report each release once.

## 9. The console's page

The page holds the `viewer` hub user's credential in a browser, so `viewer` is
granted what the page's own watches need and no more (`users::permissions`):

- Its inbox prefix is `_INBOX_VIEWER`, the only subjects it may subscribe to: it never
  sees another client's replies on `_INBOX.>` (the console's reads of sessions and
  threads). Every other user's is `_INBOX.<public key>`, likewise its own (hgl-ai#111).
- Of `HGL_STATE`, only `prs`, `backlog`, `landed.log`, `tasks`, `mode`, `hold`, `power`,
  `dispatch.idle` and the one-token `train.*` (each repository's `train.<repo>`, never
  the `train.order.<repo>` beside it), by subject: direct gets
  `DIRECT.GET.<stream>.<subject>`, never the forms whose body names
  the key (`DIRECT.GET.<stream>`, `STREAM.MSG.GET`). No `verdict.*`, `decisions.log` or
  `coord.alerts`. The page watches each key on its own.
- Consumers only in the filtered create form,
  `CONSUMER.CREATE.<stream>.<name>.<filter>`, for an allowed key subject: the server
  refuses a body whose filter is not the subject's. The bare and durable forms are
  denied.

What subjects cannot stop:

- Writes through replies. The subject permissions above are read-only, but replies are
  not enforced: with one NATS account, JetStream replies let any role, `viewer`
  included, write any subject. The account split that closes this is hgl-ai#141.

- A `durable_name` in a filtered create's body makes a durable consumer, and a long
  `inactive_threshold` one that lasts as long; either outlives the page. No part of the
  fleet makes one on the telemetry streams, so `doctor` on the hub's host lists any
  durable or idle for over an hour (`telemetry consumers`). It also lists every consumer
  delivering to `_INBOX_VIEWER.` on `HGL_TREES`, which the viewer read until hgl-ai#173;
  `hgl-ai server install` and `hgl-ai init` (the system installer's upgrade) delete
  those, and fail if they cannot.
- `deliver_subject` may be any subject: the consumer delivers only the allowed keys'
  values, and only to a subject with interest.
- `STREAM.INFO` with `subjects_filter` lists `HGL_STATE`'s key names, not their values.
- `viewer` may make many consumers at once; each without a durable name ends once
  idle for its threshold (5 s unless the body says otherwise).


The pre-check rules live in `HGL_PRECHECK`, not in this repository. The controller
uses an owner-held `precheck-rules` credential to apply a proposed JSON file; the
architect proposes changes to the controller. `get` returns the rules, reason and
revision; `put` validates the file and atomically compares the supplied revision.
See docs/protocol.md for the schema and account permissions.

`[precheck] models` selects entries in `[precheck.bindings]` for the bridge's
`precheck` service. The coordinator and bridge resolve the same named bindings.
The bridge uses its saved runtime logins. Existing configurations can name
local seats to use their primary bindings. With a hub rule list installed, the
coordinator screens Readys that
would route to a reviewer. Active mechanical findings go straight to the
author. One model with `shadow = false` can send active judgement findings.
Multiple models or `shadow = true` record results asynchronously. The standalone
judgement command only records results. A dry run lists bindings and applicable rules.

The coordinator routes open bot threads at the Ready head to the reviewer.
Advisory bot findings do not consume pre-check sendback slots. The legacy
`[precheck] bot_wait` setting and mechanical rule PC-6 no longer affect
routing. An unavailable active judgement run is named in the review note. If a
posted sendback names an obsolete main when delivery resumes, the coordinator
forwards the current Ready to the controller. A pre-check is independent of
review tier and landing receipts.

Judgement runs use the current `main` base and full PR head, a Ready from a
configured note author, and the active and trial judgement rules at one hub
revision. The command revalidates the main ref, PR head and Ready before and
after each model turn and checks that the rule revision still matches. A finding quotes one source line and uses the old line
number for deletions or the new line number for additions and context.
A rule's `applies` accepts path globs (`*` for any path, `**` across
directories, `?` for one non-slash character) and `diff:<literal>` matches.
The command skips incomplete or oversized input with an error.

### Claude profiles

A named profile binds a Claude seat to an Anthropic-compatible endpoint and a
separate model family. For example:

```toml
[profile.example]
runtime = "claude"
family = "vendor-name"
env_file = "~/.config/hgl-ai/providers/example.env"

[[seat]]
name = "w1"
role = "implementor"
runtime = "claude"
profile = "example"
model = "vendor-model"
```

The provider env file must be a regular file owned by the bridge user, mode
`0600`, outside the writable task and clone grants. It supplies
`ANTHROPIC_BASE_URL`, `ANTHROPIC_AUTH_TOKEN` (or `ANTHROPIC_API_KEY`) and a
separate `CLAUDE_CONFIG_DIR`. Only `ANTHROPIC_*`, `CLAUDE_*`, and
`API_TIMEOUT_MS` entries are accepted; `CLAUDE_CODE_OAUTH_TOKEN` is rejected. Values are loaded per turn. The provider
family is used for independent-review checks. Use the same family name for
profiles of the same vendor. Profile sessions use `claude@<profile>` so they
cannot resume a native Claude session.

A separate Claude login uses `config_dir` instead of `env_file` and the native
Claude family:

```toml
[profile.claude-b]
runtime = "claude"
config_dir = "~/.config/hgl-ai/logins/claude-b"
```

Create the directory with mode `0700` and sign in once as the bridge user with
`CLAUDE_CONFIG_DIR` set to that directory and native credential environment
variables unset. `hgl-ai doctor` prints the sign-in commands when needed. Login
profiles currently run on Linux only. Usage and quota refusals use the login's
account fingerprint; a fallback to the same account is skipped.

Upgrade all hosts before advertising a new family: older binaries reject names
they do not know. On Linux, same-user processes can read the env file; on macOS,
Seatbelt denies it to the turn. The runtime holds the token in its environment,
and bridge output masking does not cover files the agent writes itself.

## 11. GitHub access

Status: **proposed, not implemented** (hgl-ai#755). Each rule is marked *agreed* (the
owner's recorded words, or a design already agreed), *proposed* (this design) or *open*
(a decision for the owner, §11.9). §10 is the hub timer service (hgl-ai#742, PR #746);
§11.8 says what the two share.

Owner, HPH 2026-12-02 (hgl-ai#755): "Github access is not meant to be available directly
to agents. The bridge is meant to handle checkout and check-in of branches. Status checks
etc. should be going through the bridge / hub." It extends HPH 2026-11-30 (hgl-ai#497):
"managing the branch is a hub responsibility".

### 11.1 What exists (at 5abf5cae)

| Who | Reaches GitHub with | For |
| --- | --- | --- |
| Agent turn | the seat user's `gh` sign-in (the fleet bot) and `GH_TOKEN`/`GITHUB_TOKEN` from the bridge's environment | every read; push, pull request, comments, labels, reviews, sign-offs |
| Bridge | `[github] token_file`, REST | issue title, the task's pull request and branch heads; the pull requests of a commit, for removing a merged tree (PROTO-25) and `tree list --stale`; Git fetch |
| Coordinator | `token_file`, one batched GraphQL read per round | `prs`, `backlog`, intake, tier labels, alerts |
| Controller commands (`gh approve`, `sendback`, `batch`, `pins`, ...) | `token_file` or the sign-in, in the controller's own process | comments, labels, branches, pull requests |
| Lander, trains | the merge token behind the sudo helper; `token_file` | approve and merge at the exact head (docs/protocol.md §8) |
| Owner bot worker | the owner's sign-in | the bot request (`botreq.*`) |
| Builder | `token_file`, REST (`pr_ended`); Git fetch | whether a pull request ended, to purge its verdicts (BUILD-15); checkouts |
| `hgl-ai` commands run in a turn (`gh pick-worker`, `gh tier`, `gh precheck`, `build gate`) | the turn's sign-in, through `GhCli` | issue, open pull requests and comments; changed files, renames and line counts of a head; label events; a pull request's head |
| Console | OAuth sign-in of its users | who is signed in |

- `AgentEnv::Seat` and `AgentEnv::Provider` (crates/bridge/src/proc.rs) allow `GH_TOKEN`
  and `GITHUB_TOKEN`. On Linux a turn that is neither Kimi nor a provider profile is not
  filtered at all and inherits the bridge's whole environment.
- Only macOS confines a turn (Seatbelt), and that profile grants the `gh` configuration
  directory and `token_file`. On Linux a turn runs as the bridge's user with no sandbox.
- Hub state holds derived facts only: `prs` has head, draft, bot state, the count of
  unresolved threads and the check rollup; `backlog` has issues by label. No body, comment,
  thread text or check name is published, so every agent reads those from GitHub itself.
- `doctor` has no check of what a turn can read.
- The five repositories checked (hgl-ai, hgl-compiler, hgl_core, hgl_spec, hgraph) are
  public; a fetch of them needs no credential.

What this costs today: the shared REST allowance runs out inside each hour (hgl-ai#753);
hand-written Ready and sign-off comments the gate cannot read; wrong or short heads;
duplicate pushes.

### 11.2 The rule

- **ACCESS-1 — No agent reaches GitHub** (*agreed*, the owner's words above). GitHub is
  reached by the bridge, the hub services (coordinator, gateway, train runner, lander,
  owner bot worker, console) and the builders. An agent holds no GitHub credential: not
  in a bridge turn, not in an interactive session (PROTO-6). A person using their own
  sign-in is not an agent.
- **ACCESS-2 — Reads are hub state** (*agreed* in the rule; the model is *proposed*,
  §11.3). An agent reads issues, pull requests, heads, checks, threads, comments and
  labels with `hgl-ai`, from what the hub mirrored. Diffs and history come from Git in
  the tree the bridge made.
- **ACCESS-3 — Writes are named operations** (*agreed* in the rule; the catalogue is
  *proposed*, §11.4). An agent asks for an operation; it never sends a GitHub request.
  Each operation has a fixed target and shape, is checked against the asking seat's
  role and task, stamped with seat, family and model, done once, and recorded.
- **ACCESS-4 — Where each credential lives** (*open*, decision A; suggested):

  | Credential | Holder | Never on |
  | --- | --- | --- |
  | Read | coordinator (the mirror), hub | a worker host |
  | Write: issues, pull requests, comments, labels, reviews, re-runs, task branch pushes | gateway, hub | a worker host; the lander |
  | Merge | lander (unchanged) | anywhere else |
  | Controller's Git work: batch, pins, release, tap | train runner (§10.6), hub | the controller's turn |

  A worker host then holds no GitHub credential at all, so the rule does not rest on
  confining a turn. This matters on Linux, where a turn shares the bridge's user and can
  read any file the bridge can: with a token on the host the rule would hold there only
  after hgl-ai#479's confinement exists. A private repository adds one read-only fetch
  credential in a bridge-private file; `doctor` reports that a shared-user host cannot
  hide it.
- **ACCESS-5 — What an unconfined turn can still do** (*proposed*; the limit of
  hgl-ai#473, stated the same way). On a shared-user host a turn can read its bridge's
  hub key and so ask as that bridge. It gains only the catalogue, for the seats and
  tasks the hub user registry and the task records give that user (ACCESS-19),
  recorded and rate-limited; it gains no token, no merge and no other host's seats.
  Closing that is hgl-ai#479 and hgl-ai#16, not this design. A seat with more than a
  task seat's authority (controller, triage, architect) is therefore never asked for
  through a shared login's key (ACCESS-20).

### 11.3 Read model

- **ACCESS-6 — One reader** (*proposed*). The coordinator is the only GitHub reader and
  the only writer of the mirror. `prs`, `backlog` and `tasks` stay as they are. A new
  file-backed bucket `HGL_GH` holds the items:

  | Key | Content |
  | --- | --- |
  | `i.<repo>.<n>` | an issue or pull request: kind, title, state, author, labels, assignees, body, created, updated, `read_at`; for a pull request also head, base, draft, mergeable, `closes`; the number of pages of each kind below |
  | `c.<repo>.<n>.<k>` | comments, page `k`: id, author, author class, time, edited, body |
  | `r.<repo>.<n>.<k>` | reviews, page `k`: id, author, author class, state, commit, time, body |
  | `t.<repo>.<n>.<k>` | review threads, page `k`: id, path, line, commit, resolved, outdated, and their comments |
  | `ti.<repo>.<n>.<k>` | the thread index, page `k`: id, path, line, resolved, outdated; no text |
  | `k.<repo>.<n>.<k>` | checks at the head, page `k`: name, state, conclusion, run, job, link |
  | `x.<repo>` | the mirror's cursor and the time of its last full pass |
  | `ix.<repo>.<k>` | the item index, page `k`: number, kind, state, title, labels, assignees, updated. `gh list` and `gh pick-worker` read it; nobody lists the bucket's keys |
  | `h.<repo>.<sha>` | a head commit of a pull request: its number, branch, state and whether it merged. Written at every head the mirror sees and kept after closing |
  | `hb.<repo>.<branch>` | a head branch: the pull requests on it, their state and last head. The branch is encoded so that it reads back exactly: every byte outside `A-Z`, `a-z`, `0-9`, `_` and `-` becomes `=` and two hex digits (a slash `=2f`, a dot `=2e`), case kept. Over 200 characters the key is the first 150 of that form, `=h` and 24 hex digits of the name's SHA-256, with the full name in the value |
  | `df.<repo>.<n>.<main>.<head>` and `df.<repo>.<n>.<main>.<head>.<k>` | the comparison of a head with a `main` commit (from their merge base, as GitHub's three-dot compare): both commits, then per file the path, old path of a rename, status, lines added and removed and its patch text, in pages. From `git diff` in the coordinator's clone. A patch over 256 KiB or binary is left out and its file marked `complete: false`; over 4 MiB or 3,000 files in all the record is `complete: false`. A reader is told which |
  | `tier.<repo>.<n>.<head>` | the minimum review tier at a head, its deciding paths and the `risk-high` label history it used (ROLE-11's routing rule) |
  | `l.<repo>.<job>` and `l.<repo>.<job>.<k>` | a finished job's log: size, chunk count and SHA-256, then chunks of at most 256 KiB |
  | `rr.<user>.<id>` | the result of a read request (ACCESS-23) |
  | `q.<principal>.<resource>` | what GitHub reports for a rate-limit principal and resource: limit, used, remaining, reset |

  Every kind pages by encoded bytes: a page is closed before it would pass 256 KiB,
  whatever the count, so no value nears the 512 KiB limit. One body is cut at 64 KiB
  with `truncated`; a thread's comments that alone pass a page continue on the next
  with the thread's id repeated. The index lets a reviewer list every open thread id
  without reading text.

  A refresh may repack pages, so a traversal is pinned to one generation. Every page
  key carries a generation `g` before its `k` (`t.<repo>.<n>.<g>.<k>`), one per kind
  and item. A refresh that changes a kind writes all its pages under a new `g`, then
  the item record naming that `g` and its page count, and removes the old pages 10
  min later. A reader takes `g` from the item record and reads only that
  generation's pages: it sees one consistent set, however many refreshes pass. A
  page gone after the 10 min is reported as changed and the read starts again from
  the item record; it never continues into another generation. `--page K` prints
  and takes the generation it belongs to.

  The `prs` round reads at most 100 threads and its check contexts by one page a
  pull request. Where the total GitHub reports is larger, the mirror follows the
  nested cursors for that pull request within the round's budget (ACCESS-8). When
  the budget ends first, that kind is stored `incomplete` with the time of its last
  complete read, every output of it says so and counts as stale, and the next
  round starts with it. Author class is `owner`, `fleet`
  (`[github] note_authors`),
  `bot` or `other`, set by the mirror from the login (PC-12). `<repo>` in every key
  and subject of this design is encoded as routing events encode it (a dot is
  `=2e`), by one function in `proto`: `check_repo` allows a dot, and a dot would
  split a subject token. A check's log is fetched once, on request (ACCESS-23),
  into the `l.` keys, bounded at 16 MiB (the tail is kept), removed after 7 days,
  and read by byte range as `build log` is. No object store is used anywhere in
  this design: on the role-account layout an object store's push consumer delivers
  nothing across accounts (r3, nats-server 2.15.3), while a direct get does.
- **ACCESS-7 — Freshness** (*proposed*).

  | What | How | Fresh within |
  | --- | --- | --- |
  | Head, draft, check rollup, bot state, unresolved count | the `prs` round, as now | 5 min |
  | A changed item: comment, label, body, review, thread | per repository, one conditional REST list of items updated since the cursor, every 60 s (a 304 is free); then one GraphQL read per batch of changed items | 2 min |
  | Checks by name at a head; each thread's resolved flag | their own bound, not the item's cursor or the rollup: the `prs` round's one batched read also returns the named checks and the thread flags of every open pull request that is not a draft, and the mirror writes the pages that differ. A check finishing while another starts changes neither the head nor a pending rollup. Past the first page of threads or checks the nested cursors are followed, or the kind is marked `incomplete` (ACCESS-6) | 5 min, or marked |
  | The item an operation wrote | the gateway tells the coordinator, which reads it then; the operation's result already carries what was written | 10 s |
  | The task's issue and pull request at turn start | the bridge asks before it writes the prompt, waits 10 s at most, and otherwise names the stored age | 10 s |
  | Any item, on request | `--fresh`: once per item per 30 s, 30 an hour per seat | 10 s |
  | A closed item | its record at closing; comments on first request | on request |
  | Everything open | a full pass a day, which also finds deletions | 1 day |

  Every read prints the item's age; one older than 15 min is marked stale, as `prs` is.
  Webhooks are not used: the hub has no public endpoint.
- **ACCESS-8 — Budget** (*proposed*; the first numbers, to be replaced by hgl-ai#753's
  measurements). Per hour and rate-limit principal (ACCESS-18), in charged units: the
  mirror 1,500 GraphQL points and 500 counted REST calls;
  the gateway 1,000 REST calls and GitHub's own limit on created content; bridges and
  turns none. 20% of each allowance stays reserved for landing (hgl-ai#698). Below the
  reserve the mirror stretches its 60 s pass to 5 min and refuses `--fresh`, and the
  gateway keeps Ready, receipt, approve, sendback and blocked and defers the rest.
  That throttle is the two services' own level, shown in `q.`; it is not
  `HGL_STATE/hold` and never writes it. `gh land`, `gh merge-if-clean` and `gh train`
  refuse while `hold` is set (crates/hgl-ai/src/cmd/gh/crossing.rs), so a throttle
  that set `hold` would stop the landings the reserve is kept for. `hold` keeps its
  writers and meaning (ROLE-19); while it is set the gateway defers what the
  throttle would defer.
- **ACCESS-9 — Reading** (*proposed*). Reads go straight to the hub with the turn's
  credential, which may read `HGL_GH` by direct get of a named key and write nothing
  in it. Every key a reader needs is computed from the index or an item record.

  ```
  hgl-ai gh show REPO N [--comments [--since ID]] [--reviews] [--threads [--open]] [--checks] [--page K] [--fresh]
  hgl-ai gh list REPO [--pr|--issue] [--state S] [--label L]... [--search TEXT] [--limit K]
  hgl-ai gh log REPO PR CHECK [--bytes A-B]
  hgl-ai work status                         the task's own branch and pull request (#497)
  ```

  Output that stops before the last page ends with the next `--page`; `--threads
  --open` without a page lists every open thread's id, path and line from the index,
  through its last page. `list --search` matches titles and labels from the index,
  and the bodies of open items, read one by one, 500 at most; it is triage's
  duplicate search. Mirrored text is data from outside: output names each author's
  class, is bounded and passes the turn's masker (PC-4). Only repositories of
  `[github] repos` are mirrored. A public page elsewhere is ordinary web reading,
  without a credential, and outside this rule.
- **ACCESS-23 — Read requests** (*proposed*). What the mirror does not hold until
  asked: `--fresh`, a job's log, the changed files and the tier at a head the
  coordinator has not yet computed. The asker publishes a signed request to
  `hgl.gh.read.<user>` on `HGL_GH_REQ`; one provisioned consumer `gh-reads` is pulled
  by the coordinator alone; the result is `rr.<user>.<id>` in `HGL_GH`, naming the
  keys now written or the refusal. Limits are ACCESS-7's. The gateway asks the same
  way for the item it just wrote.
- **ACCESS-25 — Every other caller** (*proposed*). Commands and services that call
  GitHub today and are neither a catalogue operation nor the mirror:

  | Caller | Run by | Today | Becomes | Step |
  | --- | --- | --- | --- | --- |
  | `gh pick-worker` | triage, controller | REST: the issue, open pull requests, comments | `ix.`, `i.` and `c.` from `HGL_GH`; no call | 3, before triage's switch |
  | `gh tier REPO PR HEAD`; the coordinator at each Ready | controller; coordinator | REST: compare (files, renames, line counts), the label events for `risk-high` removals | the coordinator computes `df.` and `tier.` at that exact head, at each Ready and on a read request; the controller's verb reads them. The label write stays the coordinator's. `gh land` computes again where it runs | 3 |
  | `gh precheck`, the judgement run (crates/hgl-ai/src/cmd/precheck/judgement/evaluate.rs) | controller, with no checkout; the bridge's pre-check at Ready | `GhCli`: the pull request, then the compare of the reviewed `main` with the head, files and patches | `i.` for the head and base, and `df.` at exactly that `main` and head, asked for by a read request when absent. An incomplete record, or one for another `main` or head, is "incomplete comparison" and the run is unusable, as an incomplete compare is today; nothing is judged on part of a diff | 3 |
  | `build gate REPO PR` | controller | `GhCli`: the pull request's head | `i.` and `state get main`; the lander still checks the head at GitHub when it lands | 3 |
  | Builder `pr_ended` | builder service | REST: is the pull request merged or closed | `i.<repo>.<n>` state; the builder then holds no GitHub credential | 3 |
  | Bridge: removing a merged, clean tree (PROTO-25) | bridge | REST: the pull requests of a commit | `h.<repo>.<sha>` for the tree's `HEAD`; when that is not a pull request's head, `hb.` for the tree's branch and a local check that `HEAD` is an ancestor of that pull request's last head, fetched without a credential. A commit on no mirrored pull request is "none", as now | 3, before any bridge loses `token_file` |
  | `tree list --stale` (crates/tree/src/stale.rs) | any seat | every tree of `HGL_TREES`, fleet-wide, is stale when old or when its issue, or for a review tree its pull request, is closed; closure is asked of GitHub once per item | the age from the tree record, as now; closure from `i.<repo>.<n>` state, which the mirror keeps for closed issues too, so a young tree on another host whose issue closed with no pull request is listed. An item the mirror has not read is "not closed", as a failed call is today | 3 |
  | `gh train status` | controller | `GhCli` and a fetch: Ready candidates, `main`, the gate's evaluation and the landing plan (crates/gh/src/train.rs) | a read action of the train runner (ACCESS-20), which has the clone and the credential; the answer is its result | 8 |
  | `hgl-ai status post`, the escapes count each 25 landings (crates/gh/src/review_record/report.rs) | controller | `configured_gh`: items labelled `escaped` | `ix.` for the label, `i.` for the title and body that name the landed pull request; no call | 3 |
  | Live `gh bump` | the owner, with the owner's sign-in (`owner_client`) | owner and fleet credentials | unchanged: a person's command, outside the catalogue and never the runner's (ACCESS-20) | — |

  No group switches (step 10) while a row its seats or its bridge use is not live.

### 11.4 Write operations

- **ACCESS-10 — Three carriers** (*proposed*; the split is decision A).
  - *The bridge* does what needs the task's tree: commit, merge of the base, and the
    order of a Ready (#497, agreed, unchanged for the agent). It holds the task record,
    so it stamps and checks seat, task and head (#475).
  - *The gateway*, a new hub service (`hgl-ai gh gateway run`, role `gateway`, lease
    `gh.gateway`, server user, no sudo), makes every GitHub call of the catalogue. A
    bridge asks it for a task's operations; a taskless or interactive seat asks it
    through the same request. It is not the coordinator: a held or slow read round
    must not delay a Ready. It is not the train runner: it takes requests from every
    seat and must have no path to the lander.
  - *The train runner* (§10.6) runs the controller's operations that need a clone or
    the landing lock, asked for on its own channel (ACCESS-20).
- **ACCESS-11 — A request** (*proposed*). Signed by the asking hub user; published to
  `hgl.gh.req.<user>` on the file-backed work queue `HGL_GH_REQ`. It carries an
  invocation id: random, made once when the command starts, kept by the bridge's turn
  endpoint (or the interactive CLI) and sent again unchanged on every retry and
  redelivery of that one command. A second run of the same command is a new id and a
  new intent, whatever its fields. The gateway stores the digest of an id's content
  and refuses the id with other content. It checks the signer against the hub user
  registry, then that the signer is the right kind of user for the seat (ACCESS-20), the
  role from its own configuration (never from the request), the task record
  (ACCESS-19), then the operation's rule. The
  result is `op.<user>.<id>` in `HGL_GH_OPS`: operation, seat,
  target, head, `done`, `refused`, `failed` or (a re-run only, ACCESS-12) `indeterminate`, with one bounded line, and GitHub's ids.
  The CLI waits for it; a refusal is the command's error, in the turn.
- **ACCESS-26 — The note after a GitHub step** (*proposed*). Ready, Blocked, Done, a
  receipt, an approval and a sendback are a GitHub step and then a note. The gateway
  makes the GitHub step and publishes no note; it has no grant to (ACCESS-24). The
  asker's endpoint publishes it: the bridge's turn endpoint, or a session's keeper,
  with the asking seat's key (ACCESS-20), which is also what makes a controller's
  `sendback` count as a transfer (ACCESS-19).
  - **The gateway returns the whole note.** The result of such an operation carries
    what the gateway resolved: recipient seat, repository, the envelope's `issue`,
    head, branch, class, the id of the comment it made, the note's canonical id and,
    for a transfer, the generation (both below), and the note's body. The endpoint
    publishes exactly that, and nothing it worked out or was handed itself.
  - **The body is the first one.** The body of the note is the text the gateway
    used in the GitHub step, the Ready summary or the receipt, and it is stored
    with the result, bounded, with its SHA-256. Whoever publishes, the first asker
    or one that took over, publishes the stored body, so the receipt in the note is
    the review that was posted. A later command of the same identity that brings
    another body is answered with the first result and told its body was not
    used; nothing of it is posted or published.
  - **The envelope's `issue` depends on the kind**, as readers bind it today:

    | Kind | `issue` is | Why |
    | --- | --- | --- |
    | `ready`, `receipt` | the pull request's number | a receipt's JSON `pr` must equal it (`bind_receipt`, crates/gh/src/state.rs) |
    | `sendback`, transferring or not; `approved` | the task's number, from `tp.` | the recipient's bridge makes or finds its tree by it (ACCESS-19) |
    | `blocked`, `done` | the task's number | the task has no pull request, or the note is about the task |

    For this design's own task the two differ: a receipt for pull request 758
    carries 758, and a sendback moving task 755 carries 755.
  - **One canonical note per identity.** ACCESS-12's table is the one statement of
    each operation's identity, and the note follows it. Where the operation
    happens once per identity (a Ready, an approval, a transfer, a merge handoff,
    a review) the note belongs to that identity, not to the command that asked.
    Where each command is its own (a sendback that keeps the assignee, a
    `blocked`, a `done`) the identity is the invocation, and so is the note's:
    two such commands at one head are two notes. Either way, with the first
    GitHub result the gateway writes `nid.<identity>` in
    `HGL_GH_OPS`: the canonical note id, derived from the identity, the note's
    state (`owed`, `sent`) and the one invocation that holds the right to publish
    it. Every invocation of that identity is given the same id; it is the note's
    `Nats-Msg-Id` and travels in the note. A second Ready command at the same head
    is told the note is another's to publish and waits for `sent`. The right is
    one compare-and-set, so of two callers that both saw `owed` one holds it; it
    passes to the next asker when the holder has not published in 2 min.
  - **The endpoint finishes it.** The endpoint keeps the invocation durably through
    four marks: asked, GitHub step done (the result read), publishing (written
    before the publish), published. After a restart of the bridge or keeper, and
    after a turn that ended in between, it goes on from its mark with no agent; a
    keeper that is not running goes on when the session is next started.
  - **Publishing is reconciled, not repeated.** The stream's own deduplication
    lasts a day (PROTO-9) and a keeper may be away longer, so the message id
    alone does not make a second publish safe. An endpoint that finds the mark
    `publishing`, and any invocation that takes over the right, first asks the
    gateway whether the note is in the stream. The gateway answers one of three:
    - *seen*: the endpoint marks `published` and sends nothing;
    - *not seen*: given only when the gateway's notes consumer has read every
      sequence from the note's `nid.` record to the stream's last as it stood when
      asked, with none missing. A consumer that is behind delays the answer and
      never makes it wrong. The endpoint publishes;
    - *unknown*: the stream keeps 14 days (PROTO-2), and a gateway that was away
      longer finds the stream's first sequence above the one after its last read.
      It records that gap, and for a note whose `nid.` was written before the gap's
      end it cannot say the note was never there. The endpoint publishes again.

    A repeat is harmless because receivers act once per canonical id, and because
    a transfer's generation does not depend on which copy arrives. The gateway
    allots the generation when it writes the `nid.` of a transferring sendback: it
    takes the next number of the task's counter then, so nothing allotted later can
    have the same one. It is in the note and in the delegate's task record. On the
    first copy it sees, whichever that is, the gateway moves its record to that
    generation; a later copy changes nothing. The recipient's bridge keeps the
    ids it has delivered in the task record and drops a repeat. So where the
    bridge took the original handoff during a gap and the gateway only ever sees
    the repeat, both hold the one generation the gateway allotted, and the
    delegate's next request is admitted.
  - **A newer assignment wins.** A record moves only upward: a note is applied only
    when its generation is above the record's. An `assign` or another transfer
    that arrives while a handoff is still owed takes a later number, so when the
    owed handoff is published or replayed afterwards it is below the record and
    is not applied: its `nid.` is marked `superseded`, the controller is told, and
    the newer assignee keeps the task. The superseded delegate's bridge may have
    the note; its claim is refused as superseded, naming the newer generation.
  - **The train's merge handoff** is its own operation, not the controller's
    `sendback` (ACCESS-13 has both rows).

    | | `sendback` | `merge handoff` |
    | --- | --- | --- |
    | Asked by | the controller's own user | the acting train: the train runner's user, or the coordinator's where the repository has `coordinator_lands` |
    | GitHub effect | the comment, back to draft, the ready label off | one comment and nothing else: the pull request stays open and out of draft, which the train's next pass requires |
    | Refused unless | the head is the pull request's | the pull request is open, not a draft, not merged, on `main`, at the car's head, on a branch of the same repository, as the train checks today |
    | Identity | ACCESS-12's table: per command when it keeps the assignee; when it transfers, pull request, head, the task's generation when asked, recipient and class | ACCESS-12's table: pull request, head and merge target, the proposed `main` the car must merge, as the train's own id has it (`sendback_id`, crates/gh/src/train.rs) |
    | Note sender | the controller | the coordinator's seat name, signed by the acting train's key, which `[notes] keys` lists for it |

    Either asker is refused the other's operation. The train makes the handoff
    inside the pass that holds the landing lock:
    1. It writes its intent in the train's own record, as now (`pending`, with the
       pull request, head and target). The acting train writes that record: the
       runner, or the coordinator under `coordinator_lands`, and the narrowing of
       `train.>` (ACCESS-19) names exactly those users per repository. These are
       the marks; no other service writes them.
    2. It asks the gateway for `merge handoff` on its own request subject and
       reads its own `op.`: the comment made, the task's number from `tp.`, the
       canonical id, the allotted generation and the body.
    3. It checks the train's position again, as today, before the first
       delivery. The target still stands: it writes `publishing` in `pending`,
       publishes the note with the canonical id as its send id, and records the
       car as asked (`remember_sendback`), which is the `published` mark.
    4. The target moved, from M1 to M2 at the same head. The M1 note must not be
       delivered for the first time now, and a grant that may already be live
       must not be taken back. What the train knows is in `pending`: step 3 writes
       `publishing` there before it publishes and `published` after.

       | `pending` says | The gateway says (reconciliation above) | Then |
       | --- | --- | --- |
       | no `publishing` | not asked | not delivered, for certain |
       | `publishing` | not seen, with unbroken history | not delivered |
       | `publishing` or `published` | seen | delivered |
       | `publishing` | unknown: the history of that time is gone | unresolved |

       - *Not delivered.* The M1 note is never published. The train asks the
         gateway to withdraw it: its `nid.` is marked `withdrawn` and its
         generation is never applied. The train clears `pending`, as it does
         today, and the pass ends. Nothing is started for M2 here. The next pass
         takes the car as any car at M2: the gate, then the merge prediction. A
         clean M2 is merged with no comment and no note; a conflicting M2 whose
         gate allows it gets one handoff, with M2's identity.
       - *Delivered.* M1 is a live grant, as the train holds today: the car is
         recorded as asked for M1 (`remember_sendback`) and no second transfer is
         made.
       - *Unresolved.* The M1 note is not published, now or later, and nothing is
         withdrawn. The car is recorded as asked for M1 and marked unresolved, so
         the train waits as it does for a delegated merge and starts nothing at
         M2; the `nid.` is marked `unresolved` and the controller is alerted at
         once, naming the pull request and the delegate. It ends in one of two
         ways, and the gateway's `nid.` records which, so that whatever comes
         later has one answer.
         - *Proof of delivery.* The note's id is no proof: it is derived from the
           identity and anyone can compute it. The proof is the note itself. A
           bridge keeps, in its task record, the envelope of the note it was
           delivered: payload, message id, signing time, signature and signer
           (PROTO-1's `Hgl-Note-Signature`). The acting train signs that note only
           in step 3, at the publish, and keeps no signed copy, so a signed M1
           exists outside the train only if M1 was published. The delegate's
           claim on an unresolved `nid.` must carry the envelope; the gateway
           verifies the signature against the acting train's configured key and
           that payload and `nid.` agree on canonical id, recipient, branch and
           generation. Then it marks the `nid.` `delivered` and applies the
           allotted generation, if it is still above the record's. A claim with
           the id alone, or with an envelope that does not verify, is refused
           and changes nothing. In the crash before the publish no envelope
           exists, so none can be shown; in the crash after it the delegate has
           one.
         - *Disposition.* The controller ends it through its ordinary verbs, and
           each records its effect on the `nid.` in the same gateway write, as
           `disposed`, naming the verb:

           | The controller | Effect on the task | Effect on M1's `nid.` |
           | --- | --- | --- |
           | `gh train drop REPO PR` | none; the car leaves the train | `disposed` |
           | `gh sendback` to the current assignee | none; it keeps the task at its generation | `disposed` |
           | `gh sendback --to` another seat | a transfer of its own, with a later generation | `disposed` |

           `train drop` is the runner's action in every repository (ACCESS-20), so
           the entry is the same where the runner lands and where the coordinator
           does. The gateway's decision is stored before the car is touched, so
           that no claim can slip between the two:
           1. Under the landing lock the runner writes the id of the car's
              unresolved `nid.` in two places: its intent in the train's record
              (this car is being dropped), and its own request record,
              `op.<user>.<id>` in `HGL_TRAIN_OPS`, still `started`. The car stays.
           2. It asks the gateway to dispose that `nid.`. The gateway decides in
              one compare-and-set on the `nid.` and stores the outcome: `disposed`,
              or, where a claim with a genuine envelope was admitted first,
              `delivered` as it already stood, and the dispose is answered so,
              with the seat that holds the task and its generation.
           3. The runner writes that outcome, with holder and generation, into its
              request record, which stays `started`.
           4. Only then does it remove the car and clear the intent in the
              train's record.
           5. It writes `done` in the request record. The result the controller
              reads says M1 fenced and who keeps the task, or M1 delivered and
              the delegate holding it at the allotted generation, which the
              controller may then send back like any other.

           The request record is what survives every step, so a restart never
           loses the link. Stopped after step 1 or 2, the runner finds the id in
           its request record and in the intent, asks again and gets the stored
           outcome. Stopped after step 3, it has the outcome and removes the car.
           Stopped after step 4, with the car gone and the intent cleared, it
           finds its `started` request record holding the outcome and writes
           `done` from it; and had even that been lost, the id is still there and
           the gateway's answer for it is the same on every asking. The
           controller can always ask who holds a task: `gh task REPO PR`, a read
           the gateway answers for the controller alone, gives the seat, the
           generation and the state of each `nid.` of that pull request. A claim
           that arrives before step 2 wins and is `delivered`; one that arrives
           after is refused. A `disposed` `nid.` is never applied: a later claim for
           M1, with a genuine envelope or without, is refused as disposed, naming
           the verb, whichever assignee the controller chose. So keeping the
           current assignee fences M1 as surely as a transfer does.

       With the target unmoved, an unknown answer is ACCESS-26's ordinary case:
       the note is published again, and a repeat is harmless.

    A pass that stopped anywhere reads `pending` and goes on from the step it
    names; the gateway's result and the reconciliation make each step safe to
    repeat. The stand-down note to the former seat is not a transfer and is sent
    as today.
  - **An owed note is seen.** While `nid.` says `owed` the result says so. When the
    note arrives in the stream the gateway marks it `sent`, and for a transferring
    sendback moves the task record then. A note still owed after 5 min is an `al.`
    alert to the controller, naming the operation and the asker. Until the note
    arrives the delegate has no assignment and the former seat keeps the branch:
    the GitHub comment alone transfers nothing.
- **ACCESS-19 — Task authority is the gateway's record** (*proposed*). A seat's hub
  user may write all of `HGL_TREES` (crates/install/src/users/access_state.rs), so a
  tree record proves nothing, and neither does a lease. The gateway keeps its own:
  - `task.<repo>.<issue>` in `HGL_GH_OPS`, written by the gateway alone: seat, hub
    user, generation, branch, base, and the pull request once opened. It is made and
    replaced only from a note the gateway reads from the notes stream itself and whose
    signature verifies against the key configured for its sender (controller, triage
    or coordinator; hgl-ai#473): an `assign`, or a transferring `sendback`. The
    generation is the task's own counter, kept by the gateway and only ever
    raised. A number is taken when an `assign` arrives and, for a transfer, when
    its note is allotted, before it is published (ACCESS-26); the record holds the
    highest generation applied and the message id of the note that made it.
    `landed` and `closed` end it.
  - **A transferring sendback** is one whose recipient is not the record's seat. Two
    exist: the controller's `--to SEAT`, with a class (ROLE-15), and the coordinator's
    merge handoff, which has no class and carries the exact branch
    (crates/gh/src/train.rs: "<delegate> owns this merge"). Either replaces the record
    with the recipient, on the pull request's branch. The former seat's later requests
    are refused as superseded; the `note` it gets beside the handoff changes nothing.
    A sendback to the record's own seat changes nothing. Returning the branch is the
    same thing again: a `sendback` signed by the controller or the coordinator whose
    recipient is the former seat. No other kind and no other sender moves a record.
  - **Which record a sendback means** is found in the gateway's own records, never
    from the note's `issue`: senders fill that from `pr_task` over client-writable
    `HGL_TREES`, which falls back to the pull request's number when the author's tree
    is gone and can be led by a forged tree (crates/gh/src/state.rs). The gateway
    matches the note's repository and branch (a note carries no pull request
    field) against the one live `task.` record with that branch, found by
    `tb.<repo>.<branch>`, the task of a branch, which it writes with the record;
    `tp.<repo>.<pr>`, the task of a pull request, is written when it opens or
    adopts the pull request. No match makes no record and no duplicate: the note is
    reported to the controller as naming no known task.
  - **The number the recipient is told.** The recipient's bridge makes its tree from
    the note's `issue` and stamps its requests with it, so a note that carried the
    pull request's number would have every request of the new seat refused. Both
    senders therefore take `issue` from the gateway's result, which reads `tp.`:
    `gh sendback` and the train's `merge handoff` alike (ACCESS-26). Where the
    gateway has no record yet, the result says so and the sender falls back to
    today's `pr_task`. And a task request is admitted by seat, user, generation,
    repository and branch; the task number it carries is checked against the
    record only to report a mismatch, never to find the record.
  - The branch is fixed at the `claim`: the bridge proposes it; the gateway takes it
    when it has the configured form for that issue and no other live record holds it.
    After a transfer it is the branch the sendback carries, which must be the head
    branch of that pull request in the mirror. Later requests cannot change it.
  - **The first claim is bound to the note, not to a number.** A bridge making a
    tree has the assigning note and does not yet know the gateway's counter. Its
    `claim` names the note it acts on by the note's message id (an `assign`'s
    PROTO-9 id; a transfer's canonical id). The gateway answers only when its notes
    consumer has read the stream up to its last sequence as it stood when the
    claim came, so a cold claim, made before the gateway read the assignment,
    waits and is not refused. It then admits the claim only when the record's
    current generation was made by that very note and names that seat, and its
    result tells the bridge the generation it then stamps. A claim that cites an
    older note is refused as superseded, also when the task has since been
    assigned to the same seat again: the second assignment is another note with
    another id, and only a claim citing it is taken.
  - `rev.<repo>.<pr>.<seat>.<generation>`, the same for each `review` note: head, main,
    generation. Two reviewers of one head, and one reviewer assigned twice, have a
    record each. For a batch (PROTO-19) the note names the draft and its tip; the
    record also lists the members, each a pull request and its head. They come from
    the batch's state in `HGL_STATE`, which every seat's user may write today, and a
    merged pull request's head is an ancestor of any later tip, so neither the
    state nor ancestry alone proves membership. Three things together do: `batch.>`
    and `train.>` of `HGL_STATE` join the narrowed keys (`WRITE_NARROWED`,
    crates/install/src/users/accounts.rs), from step 8. `batch.>` is written by
    the lander's and the runner's users alone. `train.>` is written by the
    lander's user, by the runner's in every repository (it runs the controller's
    train edits everywhere, under the landing lock), and by the coordinator's in a
    repository it lands (`coordinator_lands`); `train.build.>` also by a builder,
    which clears the slots of ended pull requests
    (crates/build/src/store.rs). No seat user writes either. A
    member's head must be an ancestor of the
    signed tip; and it must not be an ancestor of the batch's `main`. Until the
    narrowing is live a batch record admits the draft alone. The review, its
    findings and thread replies are admitted on the draft and on those members at
    those heads, and nowhere else.
  - Which seats a hub user may ask for is the registry's `seats` for that user,
    written by the admin (`server user add --seats`); moving a seat to another host is
    a registry change.

  A task request names seat, generation, repository and branch, and is refused
  unless one record has that seat, that signer's user, that generation and that
  branch. A foreign or superseded assignment is refused
  whatever `HGL_TREES` says. Seats of one unconfined login share a user and are not
  told apart (ACCESS-5).
- **ACCESS-20 — The controller's channel to the train runner** (*proposed*).
  - **Request.** `hgl.train.req.<user>` on a file-backed work queue
    `HGL_TRAIN_REQ`; one provisioned consumer `train-requests`, pulled and
    acknowledged by the runner's user alone. The gateway has no grant on it.
  - **Who may publish.** The controller seat's own hub user and the console (the
    owner, signed in). No host's shared `seat` user. The runner checks the signer's
    registry entry again: a privileged-seat entry whose `seat` is the configured
    controller, or the console's.
  - **What.** Two lists, kept apart.
    - *Timer-callable actions* are what the runner publishes in
      `HGL_TIMERS/act.<user>` (TIMER-16) and nothing else: `step <repo>`, a train
      pass, bounded by the helper's 25 min. Only these may be the action of a timer's
      `call`; a request may ask for one too.
    - *Request-only actions* are never published in `act`, so the generator refuses
      a timer that names one: `land`, `merge-if-clean`, `batch open|drop`, `pins
      sync`, `release watch`, `bump --dry-run` and `tap release` with their existing
      arguments, and the train's two edits as typed values: `train drop`
      (repository, pull request) and `train order` (repository and one `OrderEdit`
      as the code has it: `Set` of a list of pull requests, `Move` of one pull
      request before another, or `Remove` of one; there is no add). A `release
      watch` asked for directly is taken; one scheduled by a timer is refused at
      registration.

    Each takes the locks it takes today: the train's edits, `land` and `release
    watch` the landing lock; `pins sync` and `tap release` hold no single
    repository's lock for their whole run, and that is not changed here. `train
    order` without an edit reads hub state and asks nothing. `train status` is not
    such a read: it evaluates the gate and the landing plan against GitHub, so it
    is a request-only action that changes nothing, takes no lock and no lane, and
    runs at once. A fire of `step` and a request for it reach the same code; a
    request-only action is reached by a request alone. Neither names a command.
  - **Live `gh bump` is not an action.** It needs the owner's sign-in
    (`owner_client`, crates/hgl-ai/src/cmd/gh/bump.rs), and the runner holds only the
    fleet credential and refuses an owner's. It stays the owner's own command, as
    today. The runner offers the dry run only.
  - **Concurrency.** `train-requests` is one consumer for every repository, and an
    action may run for hours (`release watch` 2 h, `land` 50 min, `pins sync` 25
    min). A request must not wait in the consumer, where one repository's backlog
    could fill the acknowledgement window and hide another's. So intake and work
    are apart:
    - *Intake.* The runner takes each request at once, checks it, writes
      `op.<user>.<id>` and only then acknowledges the message. A lane action is
      written as `queued` with its lane and its place. A read action (`train
      status`) has no lane and no place: it is written as `started`, acknowledged,
      and run at once beside whatever the lanes hold, four reads at a time at
      most and a fifth refused as busy. So a full lane, all 16 places, does not
      keep a status from being taken, recorded and answered. The record now
      carries the request; the consumer never holds more than the requests being
      written, whatever runs.
    - *Lanes.* One action at a time per lane: a lane per repository, and one more
      for the actions that span repositories (`pins sync`, `tap release`). A lane
      takes its `queued` records in order. A lane holds at most 16; a further
      request is refused, naming the lane. An idle repository's request starts at
      once, however many wait for another.
    - *Restart.* The runner reads the `queued` and `started` records and goes on
      from each action's own record; nothing is started twice, and no redelivery is
      needed.
    - *Timers.* A fire is not a request and is never queued behind one. A train
      step's fire for a lane that is busy is answered at once with a `done` result
      of status `busy`, naming the action that holds the lane; it is no `timeout`
      and no alert, and the `after` timer arms again. So TIMER-11's `max_run` for a
      train step stays the helper's 25 min and need not cover a 2 h watch, which is
      a request with its own deadline and no timer. This is today's behaviour by
      another road: a step cannot take the landing lock while a watch holds it.
  - **Result.** `op.<user>.<id>` in `HGL_TRAIN_OPS`, written by the runner alone, read
    by that requester and the console: `queued`, `started`, then `done`, `refused` or `failed`
    with the command's bounded summary and exit. The verb waits, or returns the id
    with `--detach` for `gh wait ID`, as a detached build does. Invocation ids as
    ACCESS-11; a step already done is not done again (the landing intent's own table).
  - **The privileged user.** #746 (read at 50b69acb) gives the controller and triage
    a hub user of their own, role `timer-seat` with its `seat` in the registry, and
    every `timer-seat` user may publish `hgl.timer.req.<user>`. The architect may
    request no timer (TIMER-16), so it cannot be a `timer-seat`. Two roles, then:

    | Role of the seat's own user | Seats | Timer request (#746) | Gateway request | Train request |
    | --- | --- | --- | --- | --- |
    | `timer-seat` | controller, triage | yes, unchanged | yes | only the entry whose `seat` is the configured controller |
    | `gh-seat` (new here) | architect | no subject at all | yes | no |

    #746's grants are not changed; this design adds its rows beside them. One key
    per such seat.
  - **Two connections, under decision C (a).** A `timer-seat` or `gh-seat` user may
    only ask; it has no heartbeat, lease, inbox or tree grant, so a bridge cannot
    run on it. The bridge that serves a privileged seat keeps its ordinary
    connection, a `seat` user whose registry `seats` are the seats it serves, for
    the heartbeat, the seat lease, the inbox, trees and notes. It opens a second
    connection with the privileged seat's own key, used by the turn endpoint
    alone, to sign and publish that seat's gateway, timer and train requests,
    read their results, and sign and publish the notes that seat sends. The last
    matters for ACCESS-19: an `assign`, a `sendback` and a `review` count only when
    signed by the key configured for their sender, and on a bridge that also serves
    workers the ordinary key is the workers' too. So `[notes] keys` lists, for the
    controller, triage and the architect, their own users' keys and no host key.
    The train's own notes then need a sender of their own: today `landed`, a
    batch drop's `sendback`, the train's `sendback`, merge `review` and departure
    notes are stamped with the controller's name and signed by whoever runs the
    pass (crates/gh/src/land.rs, batch.rs, train.rs), and with only the
    controller's own key listed every restricted intake would end them. From step
    8 they carry the coordinator's seat name as sender, in every repository, and
    `[notes] keys` lists for that name the keys of the lander's, the runner's and
    the coordinator's users. ACCESS-19 already takes that sender for a transfer, a
    `review` and a closing `landed`. And
    the two privileged roles may publish notes (ACCESS-24). Nothing is added to
    `AgentEnv::Seat`, which keeps refusing
    `HGL_AI_HUB_CREDENTIAL`.
    - *Linux, an account of its own.* The admin adds both users (`server user add
      <label> --role seat --seats controller` and `server user add controller-own
      --role timer-seat --seat controller --seat-role controller --host <label>`).
      `client install` in the
      new account places the two credentials as files of mode 0600 and names the
      second in the bridge's settings. It refuses when that login also runs an
      implementor or reviewer seat. This is the account's first install, so there
      is no earlier key to move.
    - *macOS, a Seatbelt profile.* One bridge, a login item outside Seatbelt,
      serves several seats on the ordinary credential. It holds each privileged
      seat's key in the single-user private directory (TIMER-17.2), placed by
      `client install` at the cut-over, and opens one second connection per such
      seat. No seat profile may read a privileged key; the profile check proves it
      before the first privileged turn starts. TIMER-17.4 has a `timer-seat` key
      readable by its own seat's profile for the timer commands; in a bridge turn
      those commands go through the endpoint too, so the profile needs no grant.
    - *An interactive session.* It has no bridge, and `note wait` holds the seat's
      lease only while it waits (crates/hgl-ai/src/cmd/note.rs), so between waits
      nothing would hold the lease TIMER-16 checks, and inside Seatbelt nothing may
      read the key. So `agent start` (crates/install/src/agent.rs) starts a
      *session keeper* beside the runtime, outside the seat's profile and as its
      parent. For the life of the session the keeper:
      - holds the seat's lease on the ordinary credential and refreshes it; `note
        wait` and `note peek` in the session find it held by their own session and
        use it, neither taking nor releasing one;
      - holds the seat's own key and the second connection, and gives the session
        the same private endpoint a bridge gives a turn (#475). Every asking verb
        in the session, a timer registration and a train request alike, goes to
        it; the keeper signs;
      - keeps the invocation ids;
      - writes nothing in `HGL_HOSTS`. A bridge advertises the seats it serves
        there (crates/bridge/src/service.rs), and `note wait` reads a listed seat
        as served by a bridge and refuses it (crates/bus/src/hosts.rs), so a
        session that advertised itself would shut itself out. Exclusive service
        stays what it is today: the seat's lease, and the lock file on the host.
        There is no session advertisement to expire.

      **How the generator learns the role of a seat no bridge serves.** TIMER-16 as
      #746 has it at 50b69acb takes a seat's request when the signer's host holds
      the seat's lease and `HGL_HOSTS` gives the seat a listed role. A cold
      interactive controller, with no bridge and no earlier heartbeat, has no
      such entry. So the role comes from the registry: a `timer-seat` or `gh-seat`
      entry gains `seat_role`, written by the admin with the entry (`server user
      add ... --seat controller --seat-role controller`), and the generator, the
      gateway and the runner take the role from there for such a signer. That is
      also the stronger source: a seat's user can write `HGL_HOSTS`. The lease
      check is unchanged and is what ties the request to a live session. This
      amends TIMER-16; #746's text needs the one sentence, and its bridge-served
      case is not changed by it.

      **What the keeper's key is kept from**, and what stopping it does:
      - *Other seats.* The key file is of the seat's own account, or in the Mac's
        private directory. `agent start` refuses a privileged seat where another
        seat could read it. This holds on Linux and macOS.
      - *The seat's own runtime.* On macOS the profile denies the file, so the
        runtime can ask only through the keeper. On Linux under C (a) the runtime
        runs in the keeper's account with no sandbox and can read the same file;
        nothing here claims otherwise. It gains nothing by it: the key asks only
        for that seat, which the runtime is.
      - *When the keeper stops.* The session loses its endpoint, so the CLI's
        asking verbs fail, and the lease is released (or runs out, if the keeper
        died), so the generator refuses the seat's timer requests whoever signs
        them: the lease is the enforced boundary there. Gateway and train
        requests are not tied to a lease (ACCESS-19), so stopping the keeper does
        not revoke them from a Linux runtime that reads the key itself; on macOS
        the profile does.
  - **The signer the gateway and the runner require.** A seat whose role is
    controller, triage or architect is asked for only by its own user: the signer's
    registry entry must be of role `timer-seat` or `gh-seat` and name that seat.
    This holds for every operation of such a seat, the any-seat ones included. The
    ordinary `seat` user of the same bridge, whose `seats` list that seat for the
    heartbeat and the inbox, is refused. The other way, a request for an
    implementor or reviewer seat is taken only from an ordinary `seat` user whose
    `seats` hold it, and a privileged user asking for any seat but its own is
    refused.
  - **Under decision C (b)** no privileged key exists, so the gateway and the runner
    cannot tell the controller, triage or the architect from a worker on their
    login, and their verbs keep calling GitHub with the credential they have. Their
    cut-over is deferred: step 8 does not switch them, and their login stays in
    `observe`, with every other seat on it, since a group switches whole. The
    console is not made a second door for seat work: an architect's sign-off
    records the architect's family (ROLE-11) and cannot be the owner's, and the
    rest is the roles' own judgement. The rule then holds on the worker logins
    and not on that one, until it has accounts.
  - **A single-user Mac** runs no train runner (TIMER-17.1). Its controller's
    requests reach the runner on the host that has one, through the hub.
- **ACCESS-24 — Transfer and grants** (*proposed*). Every path is the JetStream API
  through a service the `HUB` account exports (crates/install/src/users/accounts.rs);
  nothing here uses a stream export, an object store or a push consumer.
  - **Reading** a KV value is a direct get of one named key, as crates/bus/src/kv_read.rs
    does. A record that belongs to one user (`op.<user>.>`, `rr.<user>.>`) is exported
    only as the direct get of that concrete key prefix for that user. It is never
    reachable through `Target::Keys { keys: ">" }` or a get by stream sequence, which
    on 2.15.3 lets one seat user read another's records (r3's probe). The *public
    prefixes* of `HGL_GH` are every prefix of ACCESS-6's table but `rr.`; each is
    exported as its own direct get, to every reader alike. A grant is never the whole bucket with `rr.` denied: a deny overrides an allow and would close the user's own `rr.` too (r3's probe).
  - **A bundle** travels as KV values: the bridge writes `b.<user>.<id>.<k>` in a
    bucket `HGL_GH_BUNDLES` (file storage, values at most 256 KiB), then names id,
    chunk count, size and SHA-256 in its `push` request. The gateway reads the
    chunks by direct get and checks all three. A bundle is at most 64 MiB; a larger
    push is refused and says so. The chunks are kept until the push has a terminal
    result: the gateway deletes them when it stores `done` or `refused`, and the
    bucket's own removal, after 24 h, is only a backstop.

  | Hub user | May |
  | --- | --- |
  | A host's seat user `U` (bridge and turn) | publish `hgl.gh.req.U` and `hgl.gh.read.U`; write `b.U.>` in `HGL_GH_BUNDLES`; direct get of `op.U.>` in `HGL_GH_OPS`; in `HGL_GH`, direct get of the public prefixes and of `rr.U.>`. Nothing in `HGL_TRAIN_REQ` or `HGL_TRAIN_OPS` |
  | A `timer-seat` or `gh-seat` user | the same for its own name, and nothing a bridge needs (no heartbeat, lease or inbox); the controller's also publishes `hgl.train.req.<user>` and gets `op.<user>.>` in `HGL_TRAIN_OPS`. Each may also publish its own seat's notes on the note subjects an ordinary seat user may publish on, so that the seat's notes carry its own key (ACCESS-20); it pulls no inbox |
  | `gateway` | pull and acknowledge on the provisioned `gh-requests` of `HGL_GH_REQ`; read and write `HGL_GH_OPS` (`op.`, `task.`, `tb.`, `tp.`, `rev.`, `nid.`, `rerun.`, `al.`, `hb`, its own `n.`), with stream info of `KV_HGL_GH_OPS`, which the compare-and-set writes of the KV store need; it finds a record by a computed key; the one listing it makes is of `nid.>` at start, by that stream info, to take up the notes still owed and their 5 min alerts after a restart; read and delete in `HGL_GH_BUNDLES`; pull and acknowledge on a provisioned consumer of `HGL_NOTES` for ACCESS-19, with stream info of `HGL_NOTES` and information on that one consumer, to know when it has caught up (ACCESS-26); in `HGL_GH`, direct get of the public prefixes and of `rr.<gateway>.>`; publish `hgl.gh.read.<gateway>`. For its lease, what `lock_acquire` and the refresh use (crates/bus/src/leases.rs): stream info of `KV_HGL_LOCKS` (the stream's identity is read before and after the create), and read, create, update and delete of the one key `gh.gateway`. No other key of `HGL_LOCKS`, and no reservation: `check_reservation` (crates/bus/src/power.rs) reads the power records only for `seat.` and `builder.` names. Also: the account information request every `Bus::open` makes (crates/bus/src/lib.rs); direct get in `HGL_STATE` of `hold` and of `batch.>`. It publishes no note and no alert: its heartbeat is `hb` and its alerts are `al.<id>` records in `HGL_GH_OPS`, which the coordinator reads and sends through its own alert queue (`coord.alerts`), to the controller and the owner's feed |
  | `coord` | pull and acknowledge on the provisioned `gh-reads` of `HGL_GH_REQ`; read and write all of `HGL_GH`; write its own `n.` and, in `HGL_GH_OPS`, stream info of `KV_HGL_GH_OPS` to list `al.>` and `n.>` (a wildcard direct get returns only the newest of them, r3's probe) with direct get of those, of `tp.>` and of `hb`, and of no `op.`, `task.`, `rev.`, `nid.` or `rerun.` but its own `op.`; publish `hgl.gh.req.<coord>` for the tier label and, where it is the acting train (`coordinator_lands`), for `merge handoff`, with direct get of `op.<coord>.>` in `HGL_GH_OPS`; there it also writes that repository's `train.>` in `HGL_STATE`, as it does today, and publishes the train's notes under its own seat name |
  | The train runner's user | pull and acknowledge on the provisioned `train-requests` of `HGL_TRAIN_REQ`; read and write `HGL_TRAIN_OPS`, with stream info of `KV_HGL_TRAIN_OPS`; write its own `n.` in `HGL_GH_OPS`; in `HGL_GH`, direct get of the public prefixes; the account information request; from step 8, write of `batch.>` and of every repository's `train.>` in `HGL_STATE`, beside the lander's user (the coordinator's user has `train.>` of a `coordinator_lands` repository, a builder `train.build.>`); publish `hgl.gh.req.<runner>` for `merge handoff`, with direct get of its own `op.` in `HGL_GH_OPS`; publish every note the train and its landings send (`landed`, a batch drop's `sendback`, the handoff, the stand-down, the merge `review`, departure notes) under the coordinator's seat name, as the lander's user does for its own |
  | `console` | publish `hgl.train.req.<console>` for the owner's train actions; read every `op.` of both buckets through its own API (hgl-ai#148) |
  | `builder` | in `HGL_GH`, direct get of the public prefixes only; it asks nothing and has no `rr.`; write of `train.build.>` in `HGL_STATE`, as now |
  | `viewer`, `slack`, `screen`, `screen-rules`, `precheck`, `precheck-rules` | nothing here |

  No user but the admin creates, updates or deletes a consumer or a stream. The two
  work-queue streams have one filter per consumer (`hgl.gh.req.>`, `hgl.gh.read.>`,
  `hgl.train.req.>`), so each request reaches one service.
- **ACCESS-12 — Once** (*proposed*). Every comment, review and issue the gateway makes
  carries a hidden marker with the invocation id. Before it acts the gateway looks for the
  marker, so a crash between the GitHub call and the result finishes once (PC-10). What
  must happen once whoever asks is found by a second marker naming the operation's
  identity, so a second command is answered with the first one's result:

  | Operation | Identity |
  | --- | --- |
  | Ready, approval | pull request, head |
  | A sendback that transfers (`--to` a seat other than the assignee) | pull request, head, the task's generation when asked, recipient and class. `w1` to `w2` and back to `w1` at one head are two operations: the first is asked at `w1`'s generation, the second at `w2`'s, each with its own comment, note and allotted generation. A second command for the same transfer while the first is still owed has the same identity and is answered with the first's result |
  | A merge handoff | pull request, head and merge target; no generation, so a train pass that asks again after the handoff applied, at an unchanged head and target, meets the same identity and makes nothing new. A new target at the same head is a new identity (ACCESS-26) |
  | A sendback that keeps the assignee; Blocked; Done | the invocation (ACCESS-11): each command is its own, since each may rightly be sent again at one head, and its `nid.` is keyed by it |
  | Sign-off | pull request, head, seat |
  | Review with its receipt | pull request, head, reviewer seat, the review record's generation and reviewed main (ACCESS-19) |

  Two reviewers assigned one head each publish their own review and receipt; a replay
  of either finds its own marker.

  A re-run has no comment to mark, so the gateway's own record decides whether it may
  call, and what GitHub shows never does. Neither a run's attempt nor a job's id and
  attempt proves a job ran again: a re-run of another job raises the run's attempt,
  and the jobs it carries over get new ids and the new attempt though they finished
  before it began (r6, Actions run 46960835203). GitHub re-runs failed jobs per
  workflow run, not per head, and a head may have failed jobs in several runs. So
  the record is kept per invocation and call (the run, its attempt, the intended
  jobs' names, the time), and each call's record moves one
  way through three states, each written and confirmed before the next step. A call
  is one of two. Without a check it is one workflow run's failed jobs
  (`rerun-failed-jobs`), one call a run. With a named check it is that one job (the
  job's own re-run call), so the failed siblings of its run are not run again and
  no slot of theirs is spent. In what follows "run" reads "call":

  | Stored state | Written | On recovery | Outcome |
  | --- | --- | --- | --- |
  | `intended` | first, before anything is sent | known unsent: the gateway writes `sending` and makes the call. The only state from which a call is made | as the call ends |
  | `sending` | immediately before the call | the call may have reached GitHub and its answer is lost, or the stop came between the write and the call; the two cannot be told apart. No call is made | `indeterminate` |
  | `accepted` | when GitHub's acceptance of this call is stored | no call is made, whatever GitHub shows: the old attempt still the newest, only an unrelated carried job in a newer one, or the job running | `done` |

  A call GitHub refuses moves `sending` to `refused` with its reason; that is known
  not taken, and a new command may ask again. What GitHub shows only words the one
  line of an `indeterminate` result: "ran again; this request may not be the cause"
  when the intended job is queued, running, or started strictly after the start of
  an attempt above the stored one; otherwise "no new execution seen; the request may
  not have been taken". A start equal to the attempt's start, a missing time and an
  unreadable run are all the second wording. No reading of GitHub changes the
  outcome, so no case has two.

  `indeterminate` is a result of its own, with the run's link: nothing is sent again
  for that invocation and run, and the command says so. The agent reads the job's
  state from the mirror and may ask again with a new command while the limit allows.

  - **Several runs.** `work rerun` without a check stores one record per run that
    has a failed Actions job; with none at that head it is refused, having nothing
    to run again, and counts nothing. Recovery takes each run by its own state: a run still
    `intended` is called once, and a run already `sending` or `accepted` is not
    called again. The operation's result lists every run with its state and link,
    and its one state is `done` when every run is `accepted`, `indeterminate` when
    any run is, and otherwise `refused`, naming the runs that were accepted.
  - **The limit** is two slots per head and job. A slot is taken at admission and
    held through `intended` and `sending`; it is kept by `accepted` and by
    `indeterminate`, and given back only by `refused`, the one outcome known not
    to have run the job. A redelivery takes none. So the limit is never passed by
    a guess or by a command still in flight, and a third command for a job is
    refused.
  - **Admission is serialized** per repository, pull request and head: reading the
    slots and writing the new `intended` records, which take theirs, is one
    compare-and-set on `rerun.<repo>.<pr>.<head>`. Of two commands arriving with
    one slot used, one takes the second slot; the other reads both taken, though
    the first has not yet called GitHub, and is refused.
  - **Only Actions jobs.** A commit status or another application's check (a
    documentation host's, say) cannot be re-run here. Named, it is refused before
    any record is written and counts nothing; without a check, such failures are
    listed as skipped.

  An
  operation at a head is refused when the pull request's head differs (PC-1). The
  gateway writes the runtime tag and seat (WORK-4) itself. The first words `Claimed`,
  `Ready:`, `Blocked:`, `Sent back:`, `Approved:`, `Landed:`, `Done:` and the sign-off
  line are made only by their own operation, and a free comment starting with one is
  refused: the gate reads a line a program wrote.
- **ACCESS-13 — The catalogue** (*proposed*). In a task turn the target is the task's;
  the agent names none. A *work seat* is the seat a task record (ACCESS-19) names for a
  task with a tree and a branch, whatever its role: an implementor, or an architect
  assigned a design. The `work` verbs and `ready` are admitted by that record, not by
  the role. A seat may hold two trees, so every task operation passes the bridge:
  it knows which task the turn is for and stamps seat, task and generation, which
  the gateway requires (ACCESS-19). "bridge, gateway" in the last column means
  that; "gateway" alone is an operation without a task.

  | Operation | Asked with | Who | Done by |
  | --- | --- | --- | --- |
  | Claim: comment, label | (tree creation) | — | bridge, gateway |
  | Commit | `work checkpoint`, turn end | work seat | bridge |
  | Push the task branch, never forced | (after a commit) | — | bridge, gateway (ACCESS-14) |
  | Open the draft pull request; title, `Closes` | (first push) | — | bridge, gateway |
  | Description | `work describe` | work seat | bridge, gateway |
  | Ready: body, out of draft, comment, label, then the note | `note send --kind ready` | work seat | bridge, gateway |
  | Blocked: comment, label, then the note | `note send --kind blocked` | any task seat | bridge, gateway |
  | Done: comment, then the note | `note send --kind done` | any task seat | bridge, gateway |
  | Reply on a thread of the task's pull request, or for a batch review of a member's; resolve | `work reply THREAD --body-file F [--resolve]` | work seat, reviewer | bridge, gateway |
  | Re-run failed Actions jobs at the pushed head, twice a head and job at most (ACCESS-12) | `work rerun [CHECK]` | work seat | bridge, gateway |
  | Review at the assigned head (body, inline findings), then the receipt. For a batch: one receipt at the draft's tip, and its findings posted on each member named, at that member's head | `note send --kind receipt --body-file R [--findings-file F]`; each finding in `F` names its pull request, the draft's or a member's of the `rev.` record | reviewer | bridge, gateway |
  | Comment on an issue or pull request | `gh comment REPO N --body-file F` | any seat; 10 an hour per seat and item (decision B) | gateway |
  | An owner ruling, quoted from the thread record | `thread post ID REPO N` | any seat | gateway |
  | New issue, unlabelled (ROLE-13) | `gh issue new REPO --title T --body-file F` | any seat | gateway |
  | New issue with labels; edit title or body | `gh issue new ... --label L`, `gh issue edit REPO N` | triage, architect, controller | gateway |
  | Close as duplicate or done; reopen | `gh issue close\|reopen REPO N [--duplicate-of M]` | triage, controller | gateway |
  | Labels | `gh label REPO N --add L --remove L` | triage: work labels on issues; controller: any; any seat: add `risk-high` only | gateway |
  | Sign-off at a head | `gh signoff` (exists) | architect | gateway |
  | Approve, sendback (comment, draft, label; then the note, ACCESS-26) | `gh approve`, `gh sendback` (exist) | controller | gateway; the note by the controller's endpoint |
  | Merge handoff: one comment, the pull request left open and out of draft; then the note (ACCESS-26) | (a train pass) | — | gateway; the note by the acting train |
  | Bot request | `gh bot request` (exists) | controller | owner bot worker (unchanged) |
  | Re-run checks at a head; close a pull request | `gh rerun REPO PR HEAD [CHECK]`, `gh close REPO PR` | controller | gateway |
  | Who holds a task: seat, generation and the state of each handoff of a pull request (ACCESS-26) | `gh task REPO PR` | controller | gateway; a read of its own records, no GitHub call |
  | Tier label | (each Ready) | — | coordinator, through the gateway |
  | Land, merge-if-clean, train | `gh land`, `gh merge-if-clean`, `gh train` (exist) | controller | train runner, lander |
  | Batch open and drop, pins, release watch, tap, the dry run of a bump | `gh batch`, `gh pins`, `gh release`, `gh tap`, `gh bump --dry-run` (exist) | controller | train runner |
  | A live bump | `gh bump` (exists) | the owner, with the owner's sign-in | the owner's own command (ACCESS-25) |

  `thread post` builds the quote (handle, date, words, thread id) from the hub's thread
  record, so an agent cannot write owner words (PROTO-3). Nobody but the owner removes
  `risk-high`. An operation not in the table does not exist; a missing one is an issue,
  not a workaround.
- **ACCESS-14 — A push is a bundle** (*proposed*; part of decision A). The bridge makes
  a Git bundle from the branch's pushed head (for a new branch, from the task
  record's base commit, on `main` or on the parent task's branch) to the new commit,
  sends it as ACCESS-24 has it and asks for
  `push` with `old` (a commit, or `none` for a new branch), `base` and `new`.
  - **Making it.** `git bundle create F <from>..refs/heads/<branch>`, with `<from>`
    the pushed head or the base. The positive end must be a ref: Git refuses a range
    of two bare commits (r3, Git 2.53.0). The bundle then holds exactly one ref, the
    task's branch, and `new` is that ref's commit.
  - **Taking it.** In this order, the same on a replay after a restart:
    1. Read the remote branch. At `new`, the result is `done` and nothing more is
       needed, the chunks least of all.
    2. Otherwise use `refs/hgl/push/<id>` in the gateway's clone when an earlier
       attempt already imported the bundle there; the import is durable, and the
       record says `imported`.
    3. Otherwise read the chunks (ACCESS-24), which are kept until a terminal
       result. Fetch what the bundle rests on. With `old` a commit, that is the
       remote branch. With `old` `none` it is the task record's base source: the
       record holds the base as a ref and a commit, `main` or, for a stacked task,
       the parent task's branch, both fixed at the `claim`. The gateway fetches
       that ref from the repository, so an unmerged parent reaches even a fresh
       clone, and requires the base commit to be reachable from it; a parent that
       is not pushed yet is refused, naming it. Run `git bundle verify`, check
       that the bundle lists one head, that it is `refs/heads/<branch>` of the
       task record (ACCESS-19) and stands at `new`, and fetch it to
       `refs/hgl/push/<id>`. Chunks gone with no import and no pushed head is
       `failed`, and says to checkpoint again.
    4. Check ancestry. With `old` a commit, `old` is an ancestor of `new`. With
       `old` `none`, the recorded base commit is, and a `new` that does not descend
       from it is refused. Then the hygiene and size rules, and the push by the
       table:

  | Remote branch | Result |
  | --- | --- |
  | at `new` | `done`, nothing pushed: an earlier attempt's push succeeded before its result was stored |
  | at `old` | pushed as a compare-and-set: `--force-with-lease=<branch>:<old>`, which only moves the branch from `old`, and `new` descends from `old`, so nothing is rewritten |
  | absent, and `old` is `none` | created by the same form with an empty expected value, so only while it is still absent |
  | anything else, an existing branch for `none` included | refused, naming `old`, `new` and the remote commit |

  #498 lands with a direct push; the bundle replaces the transport behind the same
  step, and the same four states hold for either.
- **ACCESS-15 — Advice to #499 and #500** (*proposed*). Write their GitHub steps in
  `crates/gh` as functions over the `Gh` executor, called by the bridge. Moving them
  behind the gateway then changes the caller only.

### 11.5 Roles

| Role | Reads | Writes | Loses |
| --- | --- | --- | --- |
| Implementor | `work status`, `gh show` of its issue and pull request, `gh log` | `work checkpoint`, `describe`, `reply`, `rerun`; `ready`, `blocked` | `git push`, `gh pr`, the Ready comment and labels (#503 is replaced: no credential, not a narrower one) |
| Reviewer | `gh show --threads --checks` of the pull request; the diff from its tree | the receipt with its findings; `work reply` | `gh pr review`, thread calls |
| Triage | `state get backlog`, `gh list`, `gh show`, `gh pick-worker` (from the mirror, ACCESS-25) | `gh label`, `gh issue new\|edit\|close`; `assign` notes | `gh issue`, `gh label` |
| Architect | `gh show`, `gh list` | `gh issue new\|edit`, `gh comment`, `thread post`, `gh signoff`; on an assigned design it is the work seat: `work checkpoint`, `describe`, `reply`, `rerun`, `ready` | `gh issue`, `gh pr`, `git push` |
| Controller | `state get prs`, `gh show`, `gh pick-worker`, `gh tier`, `gh precheck` and `build gate` (all from the mirror, ACCESS-25) | the existing `gh` verbs, `gh label`, `gh rerun`, `gh close`; not a live `gh bump` | the token in its process; its verbs keep their names |
| Bridge | `HGL_GH` for the title, the task's pull request and heads, and `h.` and `hb.` for a merged tree (PROTO-25); `i.` state for `tree list --stale` | asks the gateway | its REST reads and `token_file` |
| Builder | `HGL_GH` for whether a pull request ended | — | `token_file` |

An interactive seat's verbs make the same requests under ACCESS-21; a controller's are
signed by its own hub user (ACCESS-20). Checks against GitHub that a controller verb
makes today (the head for `approve`) move with the verb into the gateway.

### 11.6 Cut-over

Each step keeps `main` working and can be turned back until step 11.

| Step | What lands | Depends on |
| --- | --- | --- |
| 1 | This rule in docs/roles.md (ROLE-21) and here | — |
| 2 | The canary in `observe` (ACCESS-17, ACCESS-18): the `gh` shim counts by seat and verb; services count their calls. It measures hgl-ai#753 and lists what the catalogue must cover | — |
| 3 | The mirror: `HGL_GH`, the 60 s pass, read requests (ACCESS-23), `gh show`, `list`, `log`; every row of ACCESS-25: `pick-worker`, `tier`, `precheck`, `build gate`, the builder's `pr_ended`, and the bridge's own reads with `h.` and `hb.` | hgl-ai#749 for provisioning |
| 4 | The gateway with `comment`, `issue new`, `label`, `thread post`; grants per user | hgl-ai#141 layout, as §10 |
| 5 | Reviewer: the review with the receipt, `work reply`. A batch's member findings wait for step 8's narrowing (ACCESS-19); until then a batch record admits the draft alone, and no reviewer group that takes batch reviews switches | 4, hgl-ai#475 |
| 6 | Triage and architect: `issue edit\|close`, `signoff` through the gateway | 4 |
| 7 | Implementor: #498–#502 as agreed, then their GitHub steps and the push behind the gateway, `work rerun`, #504 | 4, #497's slices |
| 8 | Controller: `approve`, `sendback`, `rerun`, `close` through the gateway; landing, batch, pins, release and `train status` through the train runner; `batch.>` and `train.>` of `HGL_STATE` narrowed as ACCESS-19 has it (no seat user; `batch.>` the lander's and the runner's; `train.>` also the coordinator's where it lands, `train.build.>` also a builder's); the train's and the lander's notes sent under the coordinator's seat name | 4, §10's train runner |
| 9 | Per role, as soon as its row is live on every host: the skill and prompt for that role stop naming `gh` and Git remotes and name the `hgl-ai` verbs. Order: reviewer, triage, implementor, architect, controller | 5–8 |
| 10 | Per credential group (ACCESS-16), when every role it holds has had step 9 and its two shim counts (ACCESS-17) have then been zero for 3 days: the group switches to `deny` in one step. Order: worker logins, then triage's and the architect's, the controller's last | 9 for each role in the group; ACCESS-20's layout for the controller's |
| 11 | `deny` is the default and `agent` is removed; `doctor` fails on any credential a turn or session can reach; doc sweep (docs/work.md §2, docs/protocol.md PROTO-1, docs/install.md) | 10 for every group |

The zero count in step 10 is measured after the instructions changed, so it shows the
new instructions suffice. ACCESS-22 says what it does not show.

- **ACCESS-16 — What `deny` does** (*proposed*). `[bridge.github] <role>` is `agent`
  (today), `observe` or `deny`.
  - **A credential group** is the set of seats that can read one another's files: every
    seat of one login without confinement; one seat alone where an account of its own
    or a Seatbelt profile isolates it. A group switches whole. On a shared Linux login
    a reviewer in `deny` beside an implementor in `agent` would start with the old
    sign-in still readable, so the bridge refuses a configuration where roles of one
    unconfined login differ, and names them.
  - **A credential's consumers** are every seat profile, session and bridge that may
    read one stored credential. On macOS several seats' profiles are granted the one
    login's `gh` directory and `token_file` (crates/bridge/src/seatbelt.rs), so
    isolation between seats does not make the credential private to one. There a
    seat may switch alone: its switch revokes that profile's grants, and the probe
    proves the seat can no longer read the files while they still exist for the
    others. The switch step keeps the list of consumers and removes the credential
    itself when the last one has switched, not before and not at the first.
  - **The switch** is one `client install` step per group, in this order: it checks
    that nothing of the group's bridge still needs a host credential (steps 3 and 7
    are live there); stops the group's interactive sessions (ACCESS-21); revokes the
    group's access to each credential it consumes; takes the group off that
    credential's list of consumers; removes a credential only when its list is then
    empty; sets `deny` for the group's roles; runs the probe (ACCESS-17) in a turn
    launch of each role. Revoking is dropping the profile's grants where a profile
    confines the group, and for an unconfined login removing what is the login's own
    (its `gh` sign-in, its Git credential helper entry for GitHub, the token
    variables of its bridge service) and its permission to read a `token_file`
    others still use. A credential another group still consumes stays in place and
    keeps working for that group. Permission can be taken only from a login that
    does not own the file: a shared `token_file` must belong to another account
    (root or the server user), readable through a group the switch removes the
    login from, with the login's processes restarted so none keeps the old group.
    When the switching login owns a file others consume, the switch refuses and
    says to move the file or to switch its consumers together. The probe asks one
    thing of a file, that this launch cannot read it; it never asks that the file
    be gone. A failed probe leaves the group in `observe`
    without its access, and says what was found. Turning back before step 11 is
    granting the access again, placing a removed credential again, and setting
    `observe`.
  - Under decision A (b) or (c) a token stays on the host for the bridge. An
    unconfined login then cannot pass the probe and stays in `observe` until
    hgl-ai#479 isolates it; only an isolated group reaches `deny`.

  In `deny`, for that role's turns:
  - The environment is an allowlist for every launch, on Linux too. Today
    `AgentEnv::Provider` on Linux is a denylist (crates/bridge/src/proc.rs) and a
    plain `Seat` turn there is not filtered at all, so removing named variables
    would still pass `SSH_AUTH_SOCK`, `GIT_ASKPASS`, `XDG_CONFIG_HOME`,
    `HGL_AI_HUB_CREDENTIAL` and whatever else the bridge holds. `Provider` becomes
    the base names, the provider's own entries and nothing more; no list allows
    `GH_TOKEN`, `GITHUB_TOKEN`, `GH_ENTERPRISE_TOKEN`, `GITHUB_ENTERPRISE_TOKEN`,
    `GH_HOST`, `GH_CONFIG_DIR`, `GIT_ASKPASS`, `SSH_ASKPASS` or `SSH_AUTH_SOCK`.
  - The launch sets: `GH_CONFIG_DIR` to an empty directory the bridge made;
    `GIT_CONFIG_GLOBAL` to a bridge-written file with the identity and no credential
    helper; `GIT_CONFIG_NOSYSTEM=1`, because a system Git configuration may name a
    helper (on macOS it sets `credential.helper = osxkeychain`);
    `GIT_SSH_COMMAND=/usr/bin/false`; `GIT_TERMINAL_PROMPT=0`; and `XDG_CONFIG_HOME`
    to a directory of the bridge's where a runtime needs one. The tree's push
    address is one that refuses.
  - The Seatbelt profile drops its grants of the `gh` directory and `token_file`.
  - The bridge runs the probe of ACCESS-17 in the turn's own launch and does not start
    the seat when it finds a credential.
- **ACCESS-21 — Interactive sessions** (*proposed*). `hgl-ai agent start`
  (crates/install/src/agent.rs) starts the runtime in tmux with a few variables added
  to whatever the tmux server holds; it never passes `AgentEnv`.
  - **One policy.** The environment policy, the probe and the shim move out of the
    bridge into a crate both launchers use. `agent start` runs the runtime under a
    cleared environment built from that policy (not `new-session -e` on top of the
    server's), with the shim first on `PATH`, the empty `GH_CONFIG_DIR` and the
    bridge-style Git configuration, and on macOS inside the seat's Seatbelt profile.
  - **Check at launch.** In `deny`, `agent start` runs the probe in that launch and
    refuses to start when it finds a credential, a synthetic inherited one included.
  - **Existing sessions.** A session records the policy it was started under in a
    tmux session option. `agent attach`, and `note wait`, `note peek` and every asking
    verb run inside a session, refuse one started under an older policy and say to
    stop and start it. The group's switch (ACCESS-16) stops its sessions, and is not
    done while one of an older policy lives; `doctor` fails on one.
  - **Asking.** An interactive seat's verbs make the same requests (ACCESS-11,
    ACCESS-20) through the session keeper, which signs them and keeps the
    invocation ids (ACCESS-20). A worker's interactive session has a keeper too,
    on the ordinary credential.
  - **Limit.** A model CLI a person starts by hand in their own shell, with their own
    sign-in, is outside the fleet: it has no seat, and the seat verbs refuse a process
    that carries `HGL_AI_SEAT` without the session's policy record.

### 11.7 Canary

- **ACCESS-17 — Three checks** (*proposed*).
  1. *Probe* (it cannot). Inside the same environment policy and profile as a turn:
     no token variable, `gh auth token` fails, `git credential fill` for `github.com`
     gives nothing, the known token files cannot be read. `gh` here is the real
     program, by the absolute path the launcher resolved with the shim's directory
     left out: through `PATH` the probe would meet the shim, which refuses in `deny`
     and would pass a host that still has a sign-in. Run by `doctor`, by the
     bridge at start, by `agent start` and by the group's switch. "Cannot be read"
     is tested by trying, as the launch's own user and inside its profile: a file
     that is gone, one a profile no longer grants and one the login has lost
     permission to all pass; a file that still exists for another group does not
     fail it. On an unconfined login every seat reads what one seat can, which is why
     such a group switches whole (ACCESS-16).
  2. *Shim* (it tried). `gh` first on a turn's `PATH` is an `hgl-ai` shim. In
     `observe` it records seat, role, task and the verb, and runs the real `gh`. In
     `deny` it refuses and names the `hgl-ai` verb to use. One alert a seat and turn
     to the controller: `agent called GitHub`.
     - *The verb* is taken after leading flags and their values are dropped (`gh -R
       owner/repo pr view` is `pr view`): the first two words that are `gh`
       commands, from a fixed list, else `other`. No flag, value, path or text is
       recorded (PC-4).
     - *Two counts.* `hgl-ai`'s own commands in a turn still call `gh` until step 3
       moves them (`GhCli`, `program: "gh"`, crates/gh/src/exec.rs). They call the
       real program by its absolute path and are counted by `hgl-ai` itself under
       `tool`, by command; the shim counts `agent`. Step 10 needs both at zero: the
       agent count shows the agents stopped, the tool count that no `hgl-ai` verb
       of the group still needs GitHub.
  3. *Ledger* (something did). ACCESS-18.
- **ACCESS-18 — The ledger** (*proposed*).
  - **Unit.** GitHub counts per rate-limit principal (a login, or an app
    installation), per resource (`core`, `graphql`, `search`) and per reset window.
    Two tokens of one login are one principal and share one `used`. REST charges one
    per counted response and nothing for a 304; GraphQL charges points. So the ledger
    is kept by principal, resource and window, in charged units, never by token or by
    call.
  - **Counters.** Each service adds what GitHub charged its own requests (one per
    counted REST response; a query's `rateLimit.cost`) to
    `n.<service user>.<principal>.<resource>.<reset>` in `HGL_GH_OPS`, a key only that
    service's user writes. The mirror stays the coordinator's alone (ACCESS-6). A
    service names its principal from the login its token reports at start.
  - **Compare.** Each round the coordinator reads GitHub's `used` for each principal
    and resource (`q.`), sums the counters of that window and takes the difference. A
    counter is written before the request's answer is used, and requests in flight
    are allowed for by a tolerance of 20 units. An excess above it in two rounds
    running, or at a window's close, is the alert `GitHub calls outside the
    services`, to the controller and the owner's feed, once per incident. A new reset
    time starts new keys; a window is judged against its own counters only.
  - **Baseline.** A principal is watched from the switch of the last group that
    consumed one of its credentials. That switch, after the group's sessions and
    turns have stopped, stores GitHub's `used` and the sum of the services' counters
    for each resource of the principal. In the window the switch falls in, the
    excess is what both grew by since the baseline; whatever agents used earlier in
    that window is not counted. Later windows start from zero. Before the baseline
    the ledger measures and raises no alert.
  - It needs no host privilege and catches any path that uses a fleet principal, a
    copied token included. It does not name the seat (the shim does), does not see Git
    transport, and does not cover the owner's own sign-in. While agents still share a
    principal with the services it measures and cannot alert. The console shows each
    principal's remaining allowance and alerts below 20% (hgl-ai#753, items 4 and 5).
- **ACCESS-22 — What the canary establishes** (*proposed*).

  | Signal | Shows | Does not show |
  | --- | --- | --- |
  | Probe passes | no GitHub credential is in the launch's environment or readable files | what the network allows |
  | Shim count zero | no `gh` was run by name in a turn or session | a `gh` run by full path, `curl`, a web fetch, Git over HTTPS |
  | Ledger quiet: no excess over the 20-unit tolerance in a window (ACCESS-18) | no fleet principal was used outside the services beyond 20 charged units a window | use within the tolerance; anything done without a credential; anything at all while a principal is still shared with agents, when it only measures |

  All mirrored repositories checked are public, so an agent can read an issue or pull
  request from GitHub without a credential, and all three stay quiet. What holds after
  cut-over, by platform:

  | | Writes, and reads of a private repository | Reads of a public repository |
  | --- | --- | --- |
  | Linux, shared login | prevented with decision A (a): no credential on the host. Detected only with (b) or (c) | not enforced; taught, and never needed |
  | Linux, an account per seat | prevented | not enforced |
  | macOS, Seatbelt | prevented: the profile grants no credential | not enforced: the seat profile allows any host on port 443 |

  So ACCESS-1's "holds no credential" and ACCESS-3 are enforced, and ACCESS-2 is
  enforced only where reading needs a credential. A direct anonymous read spends none
  of the fleet's allowance and can write nothing. Enforcing it means an egress proxy
  for turns, which is not chosen now: Linux has no per-turn network rule without
  root, and the macOS seat profile needs the proxy for it. Step 10's 3 days are judged
  by the two shim counts alone: during them the group's agents still share a principal
  with the services, so the ledger cannot speak. The ledger's alert begins for a
  principal at the baseline its last group's switch stores (ACCESS-18). The zero count is therefore evidence
  that agents follow the new instructions, not proof that none reads GitHub.

### 11.8 Shared with the timer service (§10)

| Part | Shared how |
| --- | --- |
| Grants per hub user (TIMER-19) | one change to the grant renderer serves both; this design's rows are ACCESS-24's table, written per user beside the timer rows, with the same rule that no client makes a consumer |
| Signed request, request id, durable result per requester (TIMER-4, TIMER-10) | one library in `crates/bus`; the streams and buckets stay separate |
| Signer to seat, from the hub user registry (TIMER-16) | the controller's and triage's own hub user (`timer-seat`, #746 at 50b69acb) also asks the gateway, and the controller's the runner; #746's rows for that role are not changed. The architect may request no timer, so its own user is of a second role, `gh-seat`, with no timer subject (ACCESS-20). One key per such seat, and none on an unconfined shared login. This design does not take a lease or `HGL_HOSTS` as authority, since a seat's user can write both: a user's seats are the registry's (ACCESS-19). §10's lease check stays an extra check for timers. One amendment to TIMER-16 is needed and is #746's to carry: for a `timer-seat` signer the seat's role is read from the registry entry's `seat_role`, not from `HGL_HOSTS`, so that an interactive seat no bridge serves can register a timer (ACCESS-20) |
| Provisioning at every hub start (TIMER-20, hgl-ai#749) | also makes `HGL_GH_REQ` with `gh-requests` and `gh-reads`, `HGL_TRAIN_REQ` with `train-requests`, and the gateway's consumer on `HGL_NOTES`; the gateway and the runner wait as the generator does. These are file streams and survive a hub restart; the step makes them where they are missing |
| Train runner under `hgl-train` (§10.6) | runs the controller's landing, batch, pins and release operations, asked for on `hgl.train.req.<user>` (ACCESS-20) with two lists kept apart: `step <repo>`, the only action in `act` and so the only one a timer may call, and the request-only actions, which no timer can name. A lane per repository, and each request acknowledged once it is stored as `queued`; the lander is unchanged. It holds the fleet credential only, so a live `gh bump` stays the owner's |
| Alerts (TIMER-14) | the same form and the owner's feed; the coordinator watches the gateway's heartbeat as it watches the generator's |
| Single-user Mac (TIMER-17) | holds no merge token and runs no train runner (TIMER-17.1). A Mac that is not the hub holds no GitHub token once its groups have switched. A Mac that is the hub runs the coordinator and the gateway as login items outside Seatbelt, and their tokens are private state exactly as TIMER-17.2 and 17.3 have the services' keys: mode 0600 in the single-user private directory, denied to every seat and builder-step profile, proven by the profile check. The seat profile loses its GitHub grants either way |
| Timers | the mirror's passes are service loops and stay internal (§10's migration); a controller's "look again later" is its own timer |

Neither service is built inside the other, and neither is sliced before hgl-ai#749.

### 11.9 Open decisions (owner)

- **A. Where the write credential lives.** (a) On the hub only: the gateway makes every
  call and pushes task branches from bundles; a worker host holds no GitHub credential
  (suggested: the rule then holds on Linux today). (b) API calls on the hub, and each
  bridge pushes with a push-only token: less to build, but on a shared-user Linux host
  the rule is detected, not prevented, until hgl-ai#479. (c) Bridges make every call
  with the bot token, as #497 has it, and the gateway serves only taskless seats.
- **B. Free comments.** (a) Any seat may comment on any mirrored issue or pull
  request, stamped and limited (suggested). (b) Only on its own task's items; others
  go through the controller.
- **C. Where the controller runs** (with #746's TIMER-16, which already withholds a
  privileged key from an unconfined shared login). (a) The controller, and triage and
  the architect, get an account of their own on the hub host, or a Seatbelt profile
  on a Mac, before step 8; they then ask for their operations themselves (suggested).
  (b) They stay on a shared login. Their cut-over is then deferred, with every other
  seat on that login: they keep the credential, and the rule holds on the worker
  logins only, until that login has accounts (ACCESS-20). The console does not take
  over their operations.

### 11.10 Tests

Unit tests use the scripted `Gh` executor and scripted time; grants and restart use
live NATS JetStream; real `gh` and Seatbelt runs sit in the path-gated integration tier
(hgl-ai#305).

| Rule | Test |
| --- | --- |
| ACCESS-6, 9 | comments, reviews and threads whose bodies are each within the bound and together pass several pages: every page is under 256 KiB encoded, `--page` reaches the last, and `--threads --open` lists every open thread id; a body over the bound is cut and marked; a reader between a page write and the item write finds no missing page; a refresh that repacks the pages between two page reads: the traversal still lists every thread open in its generation, and after the old pages are removed it reports the change and restarts, never mixing generations; a repository named with a dot keeps one subject token in every key and is read back by its plain name |
| ACCESS-7 | a changed comment, label, review and thread reach `HGL_GH` in one pass; a 304 makes no second call; a deleted comment goes at the full pass; an item over 15 min prints stale; with the head, the item's cursor and a pending rollup all unchanged, one check finishing as another starts, and a thread resolved, reach the mirror in the next round; a pull request with over 100 threads where only one on the second page is resolved: the mirror shows it within the round, and with the budget spent the kind is `incomplete`, printed as stale, and read first next round |
| ACCESS-8 | below the reserve the pass stretches, `--fresh` is refused, a Ready is still made and a comment is deferred; the throttle below the reserve does not write `HGL_STATE/hold`, and `gh land` still runs and spends from the reserve while the mirror is throttled; with `hold` set by its own writers the gateway defers the same operations |
| ACCESS-9 | author class for owner, fleet, bot and other logins; a secret in a mirrored body is masked in output (PC-4) |
| ACCESS-11 | of two users of one role neither reads or writes the other's request or result (live); a seat the registry does not give the signer is refused; a role claimed in the request is ignored (PC-12); one id with other content is refused; paired, live, with both credentials of one controller bridge: `approve`, a label and a comment asked for the controller are taken when signed by the controller's `timer-seat` user and refused when signed by the bridge's ordinary `seat` user, though its `seats` list the controller; a worker's Ready is taken from the ordinary user and refused from the privileged one; a `gh-seat` user asking for another seat is refused; an `assign` signed with the host's ordinary key, on a bridge that serves the controller and workers, makes no task record, and the same note signed by the controller's own user does; with only the controller's own key listed for `controller`, a restricted intake still takes a `landed`, a batch drop's `sendback`, a train `sendback`, a merge `review` and a departure note, each sent under the coordinator's seat name and signed by the runner's key, and the gateway makes the `rev.` record and closes the `task.` from them; the same notes stamped `controller` with the runner's key are ended |
| ACCESS-26 | `gh sendback --to` with the scripted executor: the result carries the delegate, the task's number from `tp.` (not the pull request's), the branch and the comment id, and the published note equals them; stopped after the comment and before the note, with the controller's turn ended, the endpoint publishes once on restart and a second restart publishes nothing new; the delegate's bridge makes its tree and its first push is admitted only after the note is in the stream, and the former seat's push is admitted until then; an owed note raises one alert after 5 min; the gateway's user cannot publish a note (live); with task 755 and pull request 758: a Ready and a receipt carry 758 and the receipt binds, a transferring sendback and an approval carry 755; the keeper publishes and stops before its mark, comes back after more than the day of PROTO-9 with the gateway's consumer behind: the answer waits for the consumer, says seen, and nothing is published; in the same case with a copy forced into the stream there is still one handoff and one generation, and the delegate's bridge delivers one note; two Ready commands at one head that both read `owed`: one holds the right and publishes, the other publishes nothing and ends on `sent`, and both were given the same note id with their first result; a holder that never publishes loses the right after 2 min; a retention gap: the gateway is away while the handoff is published, delivered and recorded by the delegate's bridge, and returns after the stream dropped it; it answers `unknown`, the endpoint publishes again, the bridge drops the repeat by its id, the gateway moves its record to the generation it allotted, which is the one the bridge holds, and the delegate's next push is admitted; with no gap and a consumer merely behind the answer is still `seen` or `not seen`. Takeover with another body: the first reviewer command posts the review and stops before publishing, a second command with a different receipt body takes over the right, and the published receipt is byte for byte the stored one and agrees with the posted review; the second body is neither posted nor published and the command is told so; a handoff allotted and still owed, then an `assign` of the same task to another seat, then the owed handoff published and replayed: the record stays with the newer assignee, the handoff's `nid.` is `superseded`, the delegate's claim is refused and the newer assignee's next request is admitted. The train's merge handoff with only the acting train's grants, once as the runner and once as the coordinator under `coordinator_lands`: it writes `pending`, asks, reads its own result, publishes the note with the allotted generation, the delegate's bridge claims citing the canonical id and its first push is admitted, and the former seat's is refused; the pull request is still open and not a draft afterwards. Both signers against both operations: the controller's user is refused `merge handoff` and taken for `sendback`, the train's user the reverse. A restart after each of the four steps, under those grants alone, goes on from `pending` and delivers once. The target moves from M1 to M2 at one head after M1's comment: with M1's note not in the stream it is never published, its `nid.` is `withdrawn`, and nothing is started for M2 in that pass; with M1's note already delivered it is recognized, the car is asked for M1 and no second transfer is made. A handoff on a draft or a closed pull request is refused before any comment. Under step 8's grants as rendered, for a runner's repository and for a `coordinator_lands` one: the acting train writes the first `pending`, is restarted, and completes the handoff and `remember_sendback`; the coordinator's user cannot write `train.>` of a repository the runner lands. Moved target at a fixed head with M1 undelivered: M1 is withdrawn, `pending` is cleared, and the next pass with a clean M2 merges with no comment and no note, and with a conflicting M2 whose gate allows it makes exactly one handoff. Unknown delivery: a crash just before the publish, and one after the publish and before the mark, each with the stream's history of that time expired and the target moved: in both M1 is not published afterwards, the car waits as asked and unresolved, and the controller is alerted; in the second the delegate's claim citing M1 resolves it to delivered and its next request is admitted; in the first no claim comes and the controller's `sendback` supersedes M1. Unresolved, proof: a claim citing M1's id with no envelope is refused; so is one with an envelope whose signature is not the acting train's; in the crash after the publish the delegate's claim with the kept envelope is admitted with history long expired, and in the crash before it no envelope exists and none is accepted. Unresolved, disposition, on a runner-lands and on a coordinator-lands repository: `gh train drop` through the controller's channel leaves the car out and the `nid.` `disposed`; `gh sendback` to the current assignee keeps its generation and disposes M1; `gh sendback --to` another seat disposes M1 and transfers; after each, a late claim for M1 with a genuine envelope is refused as disposed, with the same answer on a retry. Drop ordering, on a runner-lands and on a coordinator-lands repository: stopped after the intent and before the dispose, a genuine claim arrives: it is admitted as `delivered`, the restarted runner reads the intent, its dispose is answered `delivered`, the car is removed and the result says the delegate holds the task; stopped after the dispose and before the removal, a genuine claim is refused, and the restart removes the car once; in neither order does a claim advance the generation after `disposed` is stored. The drop's last boundary, on both landing paths and in both orders: the runner stops after the car is removed and the intent cleared and before `done`; restarted, it finds its `started` request record with the id and the stored outcome and writes `done` naming the holder, `disposed` with the current assignee in one order and `delivered` with the delegate in the other; `gh task REPO PR` gives the same holder and generation before and after the restart |
| ACCESS-12 | stop after each GitHub call and restart: one comment, one review, one issue (PC-10); two requests with one id race to one result (PC-11); a head that moved is refused (PC-1); a free comment starting `Ready:` is refused; two deliberate re-runs of one failed check at one head are two re-runs, each redelivered makes no third, and a third command is refused; Ready twice at one head by two commands is one comment and one note; two reviewers assigned one head, and one reviewer assigned twice at different mains: each publishes its own review and receipt, and a replay of either adds nothing; re-run recovery by stored state, with a counter on the scripted executor's calls: stopped in `intended`, one call is made; stopped in `sending` before the call and stopped after the call with its response lost both end `indeterminate` with no further call; stopped in `accepted`, no call is made and the result is `done` while the old attempt is still the newest, while a newer attempt shows only an unrelated carried job, and while the job runs; a refused call is `refused` and a new command may call; job B's re-run in between changes none of these; the intended job started exactly at its attempt's start, with `accepted` stored, is `done`, and in `sending` is `indeterminate` with the "no new execution seen" line; `indeterminate` counts one toward the limit; a head with failed Actions jobs in two workflow runs: stopped with the first run `accepted` or `sending` and the second `intended`, recovery calls the second once and the first never, and the result lists both and is `done`, `indeterminate` or `refused` by the rule; two commands arriving together at count 1 admit one; a named commit status and another application's check are refused before any record and count nothing; with one of a job's two slots used, two commands arriving together: one takes the second slot and the other is refused while the first is still `intended`, and again while it is `sending`; the slot is kept when the first ends `accepted` or `indeterminate` and given back when it ends `refused`, after which a new command is admitted; a named check re-runs that job alone, its failed siblings in the run are not run and keep their slots; `work rerun` at a head with no failed Actions job is refused and counts nothing; `w1` is sent back at a head and does not push; `gh sendback --to w2` at the same head posts its own comment, publishes its own note and moves the task, and a return to `w1` at that head does so again; two `blocked` commands at one head in one generation publish two notes; a train pass asking the same merge handoff again at an unchanged head and target, after the handoff applied and the task's generation rose, makes no second comment or note; two retaining sendbacks at one head are two comments and two notes with two note ids; a second `--to w2` command while the first is owed is answered with the first's result |
| ACCESS-13 | the table as data: every operation against every role, allowed and refused; `risk-high` added by a worker, removed by none; `thread post` text equals the thread record; an architect assigned a design, with `deny` on, goes from the bridge's checkout through `work checkpoint`, `describe` and `ready` to an open pull request, and an architect without the assignment is refused the same verbs; `work reply` and `work rerun` from a seat holding two trees act on the turn's task, stamped by the bridge, and a request for them that names no generation is refused; a batch receipt posts findings on two members at their own heads and replies on a member's thread, and a finding naming a pull request outside the `rev.` record, or a member whose head is not an ancestor of the signed tip, is refused |
| ACCESS-14 | each of the four states, by bundle and by direct push: a new branch created; a retry after the push succeeded and before the result was stored is `done` with nothing pushed; an existing branch at `old` advanced; an unrelated tip, and an existing branch for `none`, refused with the three commits. Also a foreign branch, a forced history and a hygiene hit refused; `git bundle create` with a ref as the positive end makes a bundle of one head, and the gateway refuses a bundle with another ref, two heads, or a head that is not `new`; for a new branch the gateway fetches the task record's base ref, `main` or the parent task's branch, before it unbundles; a chunk missing, a wrong size and a wrong SHA-256 are refused; a bundle over 64 MiB is refused (live for the transfer: the chunks written by a seat user arrive at the gateway through the role accounts); a restart after the chunks were read and before the push finds the imported ref and pushes once without reading the chunks again; a replay after the push succeeded is `done` though the chunks are gone; chunks are still there after a gateway restart and are deleted only at `done` or `refused`; a new branch whose `new` does not descend from the task record's base, and a base that is on neither `main` nor the stacked task's branch, are refused; a stacked task's first push imported into a fresh gateway clone, with the parent branch pushed and unmerged: the parent ref is fetched, the base is found on it and the push is made; with the parent not pushed it is refused, naming it; a base commit not reachable from its recorded ref is refused |
| ACCESS-19 | with a matching `HGL_TREES` record written by the requester: a request for a task assigned to another seat, for a superseded generation, and for another branch of its own task are each refused; an `assign` with a bad signature makes no record; a ROLE-15 move replaces the record and the old seat is refused (live for the grants: a seat user cannot write `task.` or `rev.`); the coordinator's signed merge handoff (a sendback with a branch and no class, to a delegate): the delegate can push that branch and the former seat cannot, though it still holds its tree and gets the handoff `note`; a sendback to the record's own seat changes nothing; a transferring sendback whose `issue` is the pull request's number (the author's tree gone) and one led by a forged tree both move the right `task.` record and create no `task.<repo>.<pr>`; one whose branch matches no live record moves nothing and is reported; a return to the former seat is taken only from the controller's or the coordinator's signed sendback; after a transfer whose note carried the pull request's number, the recipient's first request is admitted by its branch and generation, and after the senders read `tp.` the note carries the task's number; a seat user cannot write `batch.>` or `train.>` once narrowed (live), a forged batch state naming a merged pull request admits nothing because its head is on the batch's `main`, and before the narrowing a batch record admits the draft alone; a cold claim citing an `assign` the gateway has not read yet waits and is then admitted with generation 1; after the task is assigned to the same seat a second time, a delayed claim citing the first note is refused and one citing the second is admitted with the higher generation; a claim citing a note that never existed is refused once the consumer has caught up |
| ACCESS-20 | live: the controller's own user asks for `pins sync` and reads the runner's `started` and `done`; a host's shared seat user cannot publish the request, and a request it forges under another subject is refused by the signer check; the gateway's user cannot pull `train-requests`; a redelivered `land` after the merge finishes the remaining steps once; `train drop` and each `train order` edit (`Set`, `Move` before another, `Remove`) asked through the channel change `train.order.<repo>` and the cars as the direct commands do, under the landing lock, and a malformed edit is refused before the lock; a 2 h action in one repository's lane neither delays another repository's request or timer fire nor is redelivered, and a second request for the busy lane runs after it; a runner restart during an action resumes it from its record once; a live `bump` request is refused by the runner and `bump --dry-run` runs; an architect's `gh-seat` user cannot publish a timer request or a train request and can ask the gateway (live); a full lane of 16 requests for repository A behind a `release watch`, then one request for idle B: B's starts at once and the 17th for A is refused; a train step's fire for A during the watch is `done` with status `busy`, raises no `timeout` and arms again; after a runner restart every `queued` record runs once, in order. Under C (a), live: a controller's bridge heartbeats, holds its seat lease and reads its inbox on the ordinary connection, and registers a timer and makes a train request on the second; the privileged user cannot heartbeat or take a lease, the ordinary user cannot publish a timer or train request; and on macOS with the key denied to every seat profile; a timer registered with `release watch` as its action is refused at registration, since `act` lists only `step`, and a direct `release watch` request is taken; a request is acknowledged when its `queued` record is stored, before it runs. Interactive controller, on Linux and inside Seatbelt, in one session: `note wait` returns, then a timer registration and a train request both succeed, signed by the keeper, with the seat's lease held by the keeper throughout. The case starts cold: no bridge has served the seat, no `HGL_HOSTS` record lists it, and the generator takes the role from the registry's `seat_role`; the session writes no `HGL_HOSTS` record, so its own `note wait` is not refused as bridge-served, and a bridge that then tries to serve the seat fails on the lease. With the keeper stopped, or killed and its lease run out, the CLI's verbs fail and a timer request signed directly with the key is refused for want of the lease; inside Seatbelt the runtime cannot read the key; on Linux the test asserts only that another account cannot read it. An ordinary-signed copy of each request is refused; `train status` asked through the channel answers during a 2 h watch in the same repository's lane, with no lock taken; with all 16 places of repository A's lane taken behind a 2 h watch, a `train status` for A is recorded as `started`, acknowledged and answered, a fifth concurrent read is refused as busy, and a 17th lane action is still refused |
| ACCESS-16 | `AgentEnv::Seat(rt).allows("GH_TOKEN")` is false for every runtime in `deny` and the Linux filter runs (today's test asserts the opposite); the profile has no GitHub grant; `git push` in a tree fails without a prompt. A host with a reviewer and an implementor on one login: `deny` for the reviewer alone is refused by the configuration check; with the old sign-in still present the switch's probe fails and no seat starts in `deny`; after the switch step both roles' first launches pass the probe and run. macOS, three seats whose profiles share one sign-in: after the first switches, its probe cannot read the credential and the other two still work; the credential is removed only when the third has switched; two Linux logins reading one `token_file`: the first login's switch removes its permission and its own sign-in, its probe passes with the file still present, its turns start in `deny`, the second login's bridge and turns still work in `observe`, and the file goes at the second switch; a shared file the switching login owns makes the switch refuse. Linux provider launch: with `SSH_AUTH_SOCK`, `GIT_ASKPASS`, `XDG_CONFIG_HOME` and `HGL_AI_HUB_CREDENTIAL` in the bridge's environment the turn holds none of them; with a system Git configuration naming a credential helper, `git credential fill` in the launch still gives nothing |
| ACCESS-21 | an interactive controller started with a synthetic `GH_TOKEN` and a sign-in directory in the parent environment and in the tmux server's: in `deny` the launch holds neither, and with a readable token file `agent start` refuses; a session of an older policy is refused by `attach`, `note wait` and an asking verb, and fails `doctor`; a process with `HGL_AI_SEAT` and no policy record is refused |
| ACCESS-17 | the probe finds a planted variable, sign-in, credential helper and token file, and the bridge then refuses the seat; the shim records in `observe` and refuses in `deny`, with one alert; a token file present but unreadable by the launch passes, and the same file readable fails; with the refusing shim first on `PATH` and a real sign-in present, the probe still finds it; `gh -R owner/repo pr view 5 --json body` is recorded as `pr view` and nothing else; an `hgl-ai gh pick-worker` in an `observe` turn before step 3 adds to the `tool` count and not to the `agent` count |
| ACCESS-18 | scripted charges and reported use: two tokens of one login reconcile as one principal with no alert; a query charged several points counts its points; a reset starts new keys and the old window is judged alone; an excess in two rounds alerts once, in one round does not; a counter key is writable by its own service user only (live); an excess of exactly 20 units does not alert and 21 does; while a principal is shared with a group not yet switched no alert is raised, and it begins when the last group switches; a principal with 500 units of agent use earlier in the switch's window: no alert at the baseline, none for service use after it, and one for 21 unexplained units after it |
| ACCESS-22 | none: it states limits. Step 10's criterion is checked by the shim counts' test |
| ACCESS-23, 24 | live, on the role-account layout: a seat user reads a log's chunks and a page by direct get; of two seat users neither reads the other's `op.` or `rr.` by key or by stream sequence, nor writes the other's `b.`; the gateway cannot pull `train-requests` or `gh-reads`, the coordinator cannot pull `gh-requests`; no user but the admin can make a consumer; the gateway under its own user starts, takes `gh.gateway`, loses it to a second instance and takes it again when that one stops, with exactly stream info and its own key, no power record and no other key of `HGL_LOCKS` readable or writable; the gateway and a builder read each public prefix and cannot read another user's `rr.`, and a builder has none of its own; live, each under its own user and nothing else: the gateway opens its bus connection, writes a `rerun.` record by compare-and-set, reads `hold` and a `batch.` key, and writes `hb` and an `al.` record that the coordinator reads and delivers to the controller; the runner opens its connection and reads a public prefix of `HGL_GH`; a seat user reads its own `rr.` and every public prefix and not another's `rr.`; a privileged user publishes its seat's note and cannot pull an inbox; live: the coordinator lists three `al.` records written at once and every service's `n.` counters, and cannot read another user's `op.`, a `task.`, a `nid.` or a `rerun.`; a restarted gateway finds an owed `nid.` and raises its alert; under step 8's narrowing a seat user writes neither `batch.>` nor `train.>`, the coordinator writes `train.<repo>` of a repository it lands and not `batch.>`, a builder clears a `train.build.` slot, and the runner writes both |
| ACCESS-25 | each row against a scripted executor that fails any GitHub call: `pick-worker`, `tier` (a rename, line counts, a `risk-high` removed by the owner and by another), `precheck`, `build gate` and `pr_ended` give today's answers from the mirror; a merged tree whose `HEAD` is the pull request's head, and one whose `HEAD` is an earlier commit of its branch, are both removed (PROTO-25) and listed by `tree list --stale`; a commit on no pull request is not; `gh precheck` from a controller with no checkout: with `df.` complete at the reviewed `main` and head it judges as today; with a file's patch left out, with the record cut at its bound, and with a record for an older `main`, it reports an incomplete comparison and judges nothing; `tree list --stale` lists an old tree and a young tree on another host whose issue closed with no pull request, and not a young tree on an open issue; a branch `Feature/Fix.A` and a 300-character branch read back from their `hb.` keys exactly, with case; the escapes count of `status post` from `ix.` and `i.` equals today's for an `escaped` issue naming a landed pull request in its body; `gh train status` with no GitHub credential in the controller's process gives the runner's answer |
| Step 9 | a lint over `skill/SKILL.md` and the bridge prompt: no `gh api`, `gh pr`, `gh issue`, `git push` for a role once its step 9 has landed |

Not verified: how GitHub shows a carried-over job beyond the one run r6 read (it now
only words an `indeterminate` line, ACCESS-12); the object-store and direct-get
behaviour across role accounts and the Git bundle rules, which are r3's probes on
nats-server 2.15.3 and Git 2.53.0 and were not repeated; that `--force-with-lease`
with an empty expected value creates only an absent branch on GitHub as it does
locally; that every review-thread change moves an
item's `updated` time (the full pass covers a miss); whether GitHub's reported use counts a 304 (documented as not);
GitHub's limit on created content, taken from its documentation; bundle sizes in
practice; that the owner bot worker and the console need no change. Nothing was run:
this is a design, read against the code at 5abf5cae.
