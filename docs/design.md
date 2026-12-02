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

# [bridge]
# work = "agent"                       # who commits and pushes a task branch (PROTO-28): agent, assist, bridge
# max_file_bytes = 5000000             # a bridge commit refuses a bigger file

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
