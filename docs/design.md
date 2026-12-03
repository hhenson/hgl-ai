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

## 10. Hub timer service

Status: **proposed, not implemented** (hgl-ai#742). Each rule is marked *agreed* (the
owner's recorded words, or a rule already in docs/protocol.md), *proposed* (this
design) or *open* (an owner thread on hgl-ai#742; the three opened on 2026-12-02 are answered).

Owner, HPH 2026-12-02 (hgl-ai#742): "it feels like the hub would hold a timer generator
that managed timer requests by bridges / agents. This could use a timer queue on nats
(non-persisted) to send an event to notify on the schedule, this can include a message
to send on the channel, then the bridge delivers to the requesting agent / agents."

### 10.1 What exists (at dc7e51b5)

| Schedule | Runs in | Period | Seen from the hub |
| --- | --- | --- | --- |
| Train step, `hgl-ai-train@<repo>.timer` | systemd user timer, owner's login, Linux | 3 min after the last step (`OnUnitInactiveSec`), 25 min unit timeout | no |
| Controller tick | console (`tick_loop`) | `[console] status_every`, on epoch multiples | the note only |
| Pool switch at the DeepSeek peak boundaries | operator's user timer and script | calendar | no |
| Publisher of the train timers' state | operator's user timer | — | `train.timers` |
| Coordinator round, backlog, intake, harvest, watchdogs | coordinator | 5 min, 15 min, 1 d, 10–60 s | their state keys |
| Bridge heartbeat, leases, daily report, usage, held-note retries | bridge | 30 s to 1 d | `HGL_HOSTS`, notes |
| Builder heartbeat, probe, sweep | builder | 30 s to 1 h | `HGL_HOSTS` |
| `hgl-buildwatch`, `hgl-intakewatch`, `hgl-usage.timer` | legacy user timers | — | being retired already |

No workflow in this repository has a `schedule:` trigger.

The four failures of 2026-12-02 and what answers each:

| Failure | Cause | Answer |
| --- | --- | --- |
| A new or hand-run timer never fired | `OnUnitInactiveSec` has no reference before the unit's first run; nothing checks | TIMER-6: `next` is set at registration; unarmed and overdue are alerts (TIMER-14) |
| A step killed by its service timeout left the front car stalled | the unit's timeout kills mid-landing; the next run is a full period away | TIMER-11: no kill by the scheduler; a timed-out or failed step re-arms at once |
| The controller could not see or trigger trains | user units of another login | TIMER-13, TIMER-15: state in `HGL_TIMERS`, `hgl-ai timer fire` |
| Peak policy rewrites two configurations and restarts the coordinator | an edge-triggered script | TIMER-8: a window is a level the coordinator reads; nothing is rewritten |

### 10.2 Parts

- **TIMER-1 — One generator, on the hub** (*agreed* in outline; the service form is
  *proposed*). `hgl-ai timer run`, a fourth hub service (`hgl-ai-timer.service`, the
  server user), with its own hub user of a new role `timer`. It holds the lease
  `HGL_LOCKS/timer.generator`; a second instance waits. It owns the clock and nothing
  else: no GitHub token, no git, no command execution. New crate `timer` (`proto`,
  `config`, `bus`); schedule arithmetic is in `proto`, with no I/O. Not in the
  coordinator: its rounds stop under `hold`, restart with its configuration, and carry
  a wide role.
  - **The process is held to that authority.** The server user also owns the
    coordinator's GitHub token and an admin hub credential, so the role alone does not
    bound the process. The unit gets only its own credential (`LoadCredential`) and
    one directory bound read-only, holding the registry's public entries and its own
    settings file `timer.toml`. A directory, not the files: `server user add` and
    `--rotate` replace the registry by a rename, and a bind of the one file would
    keep showing the old one. `server user` writes the public copy there in the same
    step, and the generator reads it again on every change of the directory. The rest of the server user's configuration directory (the GitHub
    token, the hub user credentials, the console's secrets) is inaccessible
    (`InaccessiblePaths`), with `NoNewPrivileges` and a read-only system; on
    macOS a Seatbelt profile with the same denials. It keeps no local state. `doctor`
    checks the unit's restrictions.
  - **NATS message schedules are not the clock.** They work here: the reviewers'
    probes on 2.15.3 accepted `allow_msg_schedules` on memory and file streams, with
    `@at`, `@every` and `Nats-Schedule-TTL`; a five- or six-field cron was refused
    (10189); a file stream fired an overdue `@at` at once after a restart, and a
    memory stream was gone. They would replace only the wake-up. Still the generator's work with them:
    authority (TIMER-16), outcomes, the fixed-delay re-arm, the per-timer catch-up and
    overlap rules, the armed check and alerts, and seeding the schedules again after a
    hub restart, since a schedule is a message of the memory stream. A second clock in
    the broker also cannot run on scripted time in unit tests. So the generator keeps
    the one clock; this can be revisited without changing the records.
- **TIMER-2 — A timer is a callback to its registrant** (*proposed*). A registrant
  asks to be called later, or to have a note sent that it could send now. A timer
  never names a command and never grants an authority its registrant lacks.
  Privileged work (a train step) is code of the registrant service, started by a fire
  addressed to that service alone.
- **TIMER-3 — Two deliveries.**
  - `call` (*proposed*): a fire event on the non-persisted stream, to the registrant's
    own subject. For services: the train runner, the coordinator.
  - `note` (*agreed*, thread `q-c60e1e75`: "As an ordinary note with an expiry, through the seat's inbox; service fires stay non-persisted"): the generator publishes an ordinary note for the seat on
    `hgl.notes.timer.<seat>`; the seat's bridge delivers it (PROTO-5), with PROTO-8
    retries and the controller's deferral unchanged. The expiry, the newest-fire rule
    and the banner (TIMER-13) are in `bus`, shared by the bridge, `note wait` and
    `note peek`, since `note wait` does not pass through the bridge. Target: a seat,
    `all`, or `role:<role>`. A role's recipients are resolved from `HGL_HOSTS` once,
    in the write that precedes the publish (TIMER-10), so a retry sends to the same
    set; none live is outcome `no-target`.

### 10.3 Subjects and keys

| Primitive | Name | Settings |
| --- | --- | --- |
| Stream | `HGL_TIMER`, subjects `hgl.timer.>` | **memory** storage, `max_age` 1 h; no rollup headers and no purge (`deny_purge`), so no publisher can remove another's messages; a wake-up only, nothing decides by it (TIMER-10) |
| Consumer | `timer-<user>`, one per `call` registrant | durable, filter the one concrete subject `hgl.timer.fire.<user>`, explicit ack, `ack_wait` 60 s; provisioned by the admin (TIMER-20), never made by a client |
| Consumer | `req-intake`, the generator's intake (a name no `timer-<user>` can take) | durable, filter `hgl.timer.req.>`, explicit ack; provisioned by the admin; only `timer` pulls and acknowledges |
| KV | `HGL_TIMERS` | file storage, history 5, per-message TTL allowed (for purge markers); the generator is its only writer, and every write is fenced (TIMER-18). It is the only bucket of the timer service |

| Subject or key | Writer | Content |
| --- | --- | --- |
| `hgl.timer.req.<requester>` | that user, of a role TIMER-16 lists | a signed request with a request id and the owner it is for: `put`, `cancel`, `fire`, `pause`, `resume`, and a registrant's `claim` and `done` for a fire (TIMER-10) |
| `hgl.timer.fire.<user>` | `timer` only | a signed fire: `name`, `gen`, `seq`, `due`, `not_after`, the registrant's opaque `data` (at most 1 KiB) |
| `hgl.notes.timer.<seat>` (in `HGL_NOTES`) | `timer` only | sender `timer` (reserved, PROTO-7); kind `note` or `tick`; `timer: {id, gen, seq, owner}`; `not_after`. `all` and a role are one note per seat here; there is no broadcast subject |
| `HGL_TIMERS/def.<user>.<name>` | `timer` only | the accepted registration (with any note body or `data`), its `gen` and the request's signer |
| `HGL_TIMERS/st.<user>.<name>` | `timer` only | state (TIMER-9), with the owner, a one-line schedule and each result's bounded, redacted `detail` line; no body or `data` |
| `HGL_TIMERS/win.<user>.<name>` | `timer` only | a window's level (TIMER-8) |
| `HGL_TIMERS/req.<requester>.<request id>` | `timer` only | a request's result (accepted, the `seq` a `fire` got, a `claim`'s `admitted` or `refused`, or a refusal's reason); purged after 1 h |
| `HGL_TIMERS/act.<user>` | `timer` only, from the service's signed request | the actions a service accepts in a `call` registered for it (TIMER-16) |
| `HGL_TIMERS/hb` | `timer` only | the generator's heartbeat, every 30 s: instance, lease, `ready`, the stream's creation time, counts of timers, armed, overdue. Not in `HGL_HOSTS`: `Bus::hosts` and the console's Hosts table read every record there but `builder.*` as a bridge's |

Two users are kept apart. The **requester** signs and publishes a request and reads
its result. The **owner**, `<user>` in every other row, is whose timer it is: its
`def`, `st` and fire subject. They are the same unless the owner or the
controller asks `--for` a service (TIMER-16). `<name>` is one token matching
`^[a-z0-9][a-z0-9_=-]{0,63}$`. A train's is `train-<repo>`, the repository lowercased
with each dot as `=2e`, as routing events encode it (`train-hgl-ai`). A repository
name may be 100 characters and each dot costs three, so when that form is over 64
characters the name is `train-`, the first 44 characters of the encoded repository,
`=h` and 12 hex digits of the SHA-256 of the repository name: 64 characters, and no
encoded repository contains `=h`, so the two forms never meet. One function in
`proto` makes the name for registration, `doctor` and the cutover, with a test at
58, 59 and 100 characters and with dots; the full repository name travels in the
fire's `data`. The command line takes `<name>` alone when it is unique.

- **TIMER-19 — Grants are per user, not per role** (*proposed*). Every path is the
  JetStream API through a service import, as the role-account layout requires (no
  stream export). Both reviewers probed 2.15.3: a publish with its ack and a pull with
  its ack work across accounts; a role account cannot publish a consumer-create
  subject with a wildcard filter (`Invalid Publish Subject`) nor a `filter_subjects`
  list (10137). So a fire's subject is one concrete token per registrant, with the
  timer's name in the payload, and its consumer is a provisioned feed
  (`Target::ProvisionedFeed`), as the screen's inbox is. Today's renderer gives every
  user of a role one shared publish list (`accounts.rs`), and a client-chosen filter
  proves nothing. So the renderer writes these rows per user `U`:
  - publish `hgl.timer.req.U`, only for a user of a role in TIMER-16's table
    (`timer-seat`, `coord`, `builder`, `lander`, the train runner's, `console`). A
    host's shared `seat` user, `viewer`, `slack`,
    `screen`, `screen-rules`, `precheck` and `precheck-rules` get nothing here, so
    `precheck-rules` still holds no other write (docs/protocol.md §10);
  - pull and acknowledge on `timer-U` alone
    (`CONSUMER.MSG.NEXT.HGL_TIMER.timer-U`, `$JS.ACK.HGL_TIMER.timer-U.>`), only for a
    `call` registrant; no consumer create, update or delete on `HGL_TIMER` for anyone
    but the admin;
  - read `def.U.>` and `req.U.>`; read `st`, `win`, `act` and `hb`, and list the
    bucket's keys. Listing needs `Target::StreamInfo("KV_HGL_TIMERS")`, as the screen's
    grants have: `Target::Keys` gives only direct gets, and a direct get over a
    wildcard returns one message (r1's probe). `timer list`, the coordinator's check
    and the console read by a listing and then a get per key; nothing in this design
    needs a wildcard watch, which a role account cannot make. The console's user and
    the controller's own user (TIMER-16) also read every `def`; a shared
    host user never does;
  - `timer`:
    - publish `hgl.timer.fire.>` and `hgl.notes.timer.>`; pull and acknowledge on
      `req-intake`; `STREAM.INFO.HGL_TIMER` and `CONSUMER.INFO.HGL_TIMER.*` for
      TIMER-20's readiness;
    - read, list and write `HGL_TIMERS`, and make no consumer on it;
    - `HGL_LOCKS`: `STREAM.INFO.KV_HGL_LOCKS`, which `Bus::lock_acquire` reads to
      identify the bucket before its first write; read and write `timer.generator`
      (contention and a refresh's recovery read the key itself); read `seat.*` and
      `timer.reg.*` (TIMER-10). Read and list `HGL_HOSTS`;
    - it creates no stream and no consumer.
  - **No one but the generator writes a timer record.** A registrant has no write on
    any bucket of the timer service: it publishes requests and nothing else. So no
    purge or rollup of timer state is in its reach, on one subject or stream-wide
    (a KV stream must allow rollup headers; subject grants do not bound a
    stream-wide rollup by someone who may write there). `HGL_TIMER` allows neither
    rollup headers nor purge, so a request cannot remove another user's requests or
    fires.

  The generator checks again what the hub enforced: a request's signer is the
  requester `U` whose subject carried it, and a `claim` or `done` is taken only from the
  timer's owner. It reads the hub user registry again whenever
  its directory changes (TIMER-1), since `server user add` and `--rotate` reload the
  hub without restarting its services. Test: of two users of one role, neither can pull or
  acknowledge the other's consumer, publish its requests or read its `def`; one's
  `claim` or `done` for the other's fire is refused; and, with the services' own
  credentials, a registration runs through to its result key and a call through
  `claim` and `done` to `st`.
- **TIMER-20 — Provisioning after a hub restart is the admin's; the generator waits**
  (*proposed*; depends on hgl-ai#749). A standalone hub restart removes every
  memory stream with its consumers (both reviewers' probes: error 10059 for
  `HGL_TIMER` and for `KV_HGL_HOSTS`; the file streams stay). The hub service starts
  only `nats-server`, and stream creation is the admin's alone. hgl-ai#749 is that
  defect for `HGL_HOSTS` today. Its fix, a provisioning step on every hub start, must
  also make `HGL_TIMER`, `req-intake` and one `timer-<user>` per hub user of a
  `call` role; `hgl-ai
  init` and `server user add` make the same. The timer service is not sliced before
  that step exists.
  - **The generator** makes nothing. At start, every minute, and on a publish that
    finds no stream, it reads the stream's creation time and its consumers, its own
    intake among them. It takes no request and fires nothing until all are there
    (`ready` in `hb`; alert `generator down` after
    1 min without). A new creation time, with the generator alive or restarted,
    starts TIMER-10's recovery for every timer in flight.
  - **A registrant** that finds no stream or no consumer opens them again with a
    backoff, and never creates one.

### 10.4 Registration and schedules

- **TIMER-4 — Requests are signed and checked by the generator** (*proposed*). The NKey
  signature of the note header (docs/protocol.md §1), over the request. The generator
  verifies it against the hub user registry and applies TIMER-16. Services register
  from their own configuration at start and cancel what they no longer configure, so
  `status_every` stays in `[console]` and the train list stays `[github.gate.<repo>]
  train`.
  - **A registration is `def` at a generation.** A `put` that changes the schedule or
    delivery makes a new `gen`; `st` carries the `gen` it was made for. A `gen` is
    never used twice: it is the bucket's creation time and the revision of that `def`
    write, and a bucket's revisions only rise. So a name cancelled, or a one-shot
    expired, and registered again starts above every `gen` it had, and a `claim` or
    `done` left from before matches nothing: `gen` and `seq` are compared whole. The generator
    writes `def`, then `st`, then the request's result under the requester, `req.<requester>.<request id>`
    (for `--for` too: the retry looks there, never under the owner), and
    a requester is answered only by that result.
  - **Reconciled, never assumed.** At start, and before a `put` is answered or skipped
    as unchanged, any `def` whose `st` is absent or of an older `gen` gets its `st`
    (with `next`, TIMER-6). So a stop between the two writes is repaired by the next
    pass or by the retried request.
  - **A changed schedule with a fire in flight.** The new `gen` takes `next` at once;
    the running fire keeps its old `gen`, and its result goes to `recent` as
    `superseded` without touching the new state.
  - **Requests are idempotent by their id.** A retried request finds its result. A
    `fire` records its request id and the `seq` it was given in the `st` write that
    allocates it, so a lost reply never allocates a second manual fire.
  - **A command names the generation it is for, and expires.** A `cancel`, `pause`,
    `resume`, `fire`, and a `put` that changes a timer, carry the `gen` they target;
    a `put` that creates one says so. The generator refuses a command whose `gen` is
    not the timer's (`stale`), so an old `cancel` repeated after its result was
    purged does not cancel a later registration of the name. A signed request is
    also valid only for 30 min from its signing time, inside the hour a result is
    kept: a repeat after the purge is refused as expired, never decided afresh.
  - **A command's own answer survives the change it made.** The write that carries
    out a command records `{requester, request id, answer}` beside the change: in
    `def` for a `put` (`last_request`), in the `removing` `st` for a cancel. The
    requester is part of it: a result key is under the requester, who under `--for`
    is not the owner, and two requesters may use one id. A repeat of
    that request id is answered from there before any generation check, so the
    `put` that installed B is not told `stale` because the timer is now B. Another
    request id that targets A is `stale`. A marker is never replaced or deleted
    before its answer exists: at start, before it takes anything from `req-intake`,
    the generator writes the `req` result for every marker in a `def`, or in an `st`
    that is `cancelling` or `removing`, that has none; and every `put` or removal does the same for the
    marker it is about to replace. Only for a marker younger than the hour a result
    is kept (the marker carries the time of its change): an answer purged by
    TIMER-22 is not written again, at a restart or before a replacement.
  - **Removal is one recoverable sequence**, for a cancel and for a finished one-shot
    after its 24 h: (1) a fenced `st` write `removing` at that `gen`, with the
    cancel's request id; (2) for a window, `win` is rewritten at that `gen` with
    `until` now, so every reader takes it as `unknown` from that moment; (3) `def`
    is deleted, only at that `gen`; (4) the cancel's `req` result is written; (5)
    `win` and then `st` are deleted, only at that `gen` and while `removing`. `win`
    carries its `gen`, and a new registration of the name writes its own. A restart continues from whichever is left: a `def` whose `st` is
    `removing` is never armed again by the reconciliation above. A `removing` `st`
    without a `def` first gets its cancel's `req` result written (step 4) and only
    then is deleted with its `win`; so a stop between steps 3 and 4 loses no answer. A `put` for the same name during a removal is taken after the
    removal ends and gets a new `gen`. `timer list` does not show `removing`.
  - **A request can be lost; the client bounds its wait.** Requests are in the memory
    stream. A client waits 10 s for its result, sends the same request id again up to
    three times with a backoff, then fails with exit 10. A service keeps retrying its
    start-up registrations with a backoff and says so in its log and heartbeat.

- **TIMER-16 — Who may request a timer** (*agreed*, thread `q-15f82015`; the examples
  and limits are *proposed*). HPH, 2026-12-02: "workers, reviewers definitely don't get
  to request scheduled tasks ... The controller can request timers to be setup for any
  component it deems fit as can the owner." The list starts here and grows as a need is
  shown; a role not listed is refused.

  | Requester | May register | Examples expected |
  | --- | --- | --- |
  | Owner (the console, signed in) | any timer, for any component; `pause` without limit, `resume`, `cancel` | a note to the controller at a date ("revisit hgl-ai#545 on Monday 09:00"); a status schedule by time of day; pausing a train for a maintenance hour |
  | Controller seat | any timer, for any component; `fire` any; `pause` up to 24 h | a check on a blocked seat in 30 min; a follow-up on a release watch; a repository's train period; a train fired now; a note to triage each weekday morning |
  | Triage seat | `note` to itself | re-assess the ready queue every 4 h; look again at an issue awaiting its reporter in 2 d |
  | Builder service, and a build agent's seat when one exists | allowed by the owner's ruling; nothing is offered in this design. Neither a `call` nor a job delivery: both wait on hgl-ai#766 and a builder-side design | a nightly full build of `main` per repository; a cache prune each week; a toolchain probe each day |
  | Console service | `note` of kind `tick` or `note` to the controller | the status tick (`status_every`) |
  | Coordinator service | `call` to itself; windows | the provider peak window (hgl-ai#545); the pre-check harvest period |
  | Train runner, lander | `call` to itself | a train step per repository |
  | Implementor, reviewer, architect, screen | nothing | ask the controller, who may register one for them |

  Limits for a seat's timers: 16 live per seat, a period of at least 5 min, a body of at
  most 4 KiB; a service's period is at least 10 s. A note to `all` or to `role:<role>`
  is the owner's and the controller's alone; triage and a builder address only
  themselves.

  ```toml
  # timer.toml, beside config.toml on the hub host; all optional; read by `hgl-ai timer run`
  [timer]
  grace = "10m"                          # the most a missed fire may be late (TIMER-12)
  seat_limit = 16                        # live timers per seat
  ```
  - **For another component.** The owner and the controller name the timer's owner
    with `--for USER`; they stay the requester, publish on their own request subject
    and read their own result. Without `--for` the requester is the owner. A `note`
    goes to any seat or role and is owned by its requester. A `call` goes to a service only for an
    action that service lists in `HGL_TIMERS/act.<user>` (the train runner: `step
    <repo>`), so TIMER-2 holds: no command is named.
  - **Why builders wait.** A builder's own storage rejects nothing from a process
    that lost its lease (hgl-ai#766), so a `call` is out. Delivering a `build` job
    by timer instead was tried in an earlier revision and needs a builder-side
    design of its own, as review showed: a job needs a full commit id resolved and
    pinned per fire; a job id in the builder's format; fields a timer job may not
    set; proof that the inbox is the registering builder's, on local and proxy
    lanes; and the builder's inbox loop, which does not pass through the bridge,
    would have to verify the timer's signature, drop an expired job and take only
    the newest fire. None of that is a timer rule. It is recorded on hgl-ai#766 and
    comes back as its own change; the requester row stays, as the owner ruled.
  - **Telling seats apart.** A hub user is a host, not a seat. A seat's request names
    its seat; the generator takes it only when the signer's host holds that seat's
    lease (`HGL_LOCKS/seat.<seat>`) and `HGL_HOSTS` gives the seat a listed role. Seats
    of one host share its key, so this stops another host, not another seat of the
    controller's host; the same holds for notes today. So a seat that may request
    timers is a hub user of its own, as `screen-rules` is for the controller's rule
    writes: `hgl-ai server user add controller-timer --role timer-seat --seat
    controller --host <label>`, used through `HGL_AI_HUB_CREDENTIAL` by that seat's
    `hgl-ai timer` commands. The hub authenticates the connection as that user, the
    request is signed with the same key, and TIMER-19's grants and the signer check
    name one user: there is no second key in a configuration file. The role
    `timer-seat` may publish its own requests and read what TIMER-19 gives a
    requester, nothing else; the controller's also reads every `def`. The
    host's shared user gets none of this. A request from a `timer-seat` user is taken
    only when its registry entry's host holds that seat's lease; otherwise it is
    refused, with the reason.
  - **A seat no bridge serves** (*proposed*, with hgl-ai#755 and its open thread
    `q-28dea0f6`). An interactive seat is not served by a bridge, and its session
    holds no seat lease: `agent start` takes none, and `note wait` gives its lease
    up before it returns the note. So for a request signed by a `timer-seat` user
    whose registry entry has an admin-set `seat_role`, the generator takes the
    seat's role from that entry (the stronger source: a seat's user can write
    `HGL_HOSTS`) and does not ask for a held lease. It refuses only when another
    host holds `seat.<seat>` or advertises the seat in `HGL_HOSTS`; an unheld lease,
    or one held by the signer's own host, is accepted. The authority is then the
    `timer-seat` credential itself, which TIMER-16 already keeps to that seat, and
    the registry binding. A bridge-served seat keeps the lease rule above.
  - **Signer to host.** Neither a host record nor a lease records a key, so the
    registry does: an entry gains `host`, the label of the host that uses it (the
    user's name by default, as `server user add build-1` already has it), and a
    `timer-seat` entry its `seat`. The generator maps a signer to its registry entry,
    then to `HGL_HOSTS`' record and the lease holder of that label.
  - **A shared login gets no seat authority.** Processes of one login without a
    sandbox can read each other's files and memory, so no key and no local service can
    tell its seats apart there. Such a host gets no `timer-seat` credential: the
    credential belongs where the seat has an account of its own or a Seatbelt
    profile that alone may read it (TIMER-17). `client install` refuses to place one
    in a login that also runs an implementor or reviewer seat without that
    separation, and `doctor` there fails, not warns, on one another seat can read. The controller on such a host requests nothing itself; its timers are
    registered at the console, which signs the owner in. This keeps the owner's rule
    on every supported layout: a worker or reviewer cannot request a timer.

- **TIMER-5 — Schedule forms** (*proposed*).
  - `every DUR`: fixed rate on multiples since the epoch, with an optional offset
    (today's tick rule, OWN-7).
  - `after DUR`: fixed delay from the previous outcome (today's train rule).
  - `cron EXPR` with an IANA zone: five fields. A local time that a zone change skips
    does not fire; one that repeats fires once.
  - `at TIME` or `in DUR` (an `at` computed when accepted): once. Its `def` and `st`
    stay as `finished` for 24 h after any terminal outcome, `missed` and `timeout`
    included, for `timer list` and `show`, then are removed by TIMER-4's sequence.
  - `window`: spans by weekday and time in a zone, with excepted dates (TIMER-8).
- **TIMER-6 — Always armed** (*proposed*). Accepting a registration computes `next`:
  `after` first fires `first` (default 30 s) after acceptance, the others at their next
  slot. A timer that is enabled, not paused and without `next` cannot be written, unless
  it is a one-shot with its fire in flight or `finished`, or an `after` timer with
  its fire in flight; the
  loop checks the same every pass and alerts if it finds one.
- **TIMER-7 — A fire is `gen`, `seq` and `due`** (*proposed*). `seq` counts a timer's
  fires, scheduled and manual alike, and only rises; it is allocated in the write that
  precedes the publish. Order is by `gen` then `seq`, never by comparing a time with a
  counter. The schedule has its own cursor, `next`, which only a scheduled fire and a
  new `gen` move: a manual fire leaves it alone. `due` is the scheduled UTC instant (`every`, `cron`, `at`) or
  the instant of that write (`after`, a manual fire), kept in `st` so a retry repeats
  it. A fire's `Nats-Msg-Id` is `timer.<user>.<name>.g<gen>.<seq>`. A note's
  `created_at` is `due`, a valid compact UTC time in every form, and its
  `Nats-Msg-Id` is `timer.<user>.<name>.g<gen>.<seq>.<recipient>`, set outright, not
  PROTO-9's digest: two timers sending one seat the same text in the same second do
  not collide.
- **TIMER-8 — Windows are levels** (*proposed*). `win.<id>` holds `{active, since,
  until}`, rewritten at each boundary; `until` is the next boundary. A reader takes the
  level while `now < until` and otherwise `unknown`, for which each use names its
  default. A boundary also sends a `call` to the registrant. The arithmetic
  (`Window::active_at(t)`) is in `proto`, so a cost model (hgl-ai#545) prices a past
  turn by its own time, never by the level key.

### 10.5 State, restart and duplicates

- **TIMER-9 — What is kept** (*agreed*: the fire queue is not persisted; the rest
  *proposed*). On disk: registrations and state, each fire's admission and
  result in it (`HGL_TIMERS`). In memory (`HGL_TIMER`): fires and requests; a hub restart
  drops them, and nothing is decided by what the stream remembers. `st` holds `{gen,
  owner, schedule, armed, next, phase, seq, due, fired_at, deadline, report_by,
  claimed_at, admits, prev, to,
  request, queued, last: {seq, due, fired_at, done_at, status, exit, ms, detail, late}, fails, misses, paused_until, recent[16]}`;
  `schedule` is one line (`after 3m`).
  `status` is
  `ok`, `fail`, `deferred`, `timeout`, `expired`, `superseded`, `late`, `no-target`,
  `missed`, or for a note `published` or `unconfirmed` (TIMER-21).
- **TIMER-10 — One decision point for every fire** (*proposed*). The generator alone
  decides and records: whether a fire is current, whether an action may start, when
  it is settled. A registrant holds no timer record; it asks, and reports. Earlier
  revisions gave the registrant a durable result of its own beside the generator's
  state, and each review round found another ordering between the two writers
  (admission against cancellation, cleanup against redelivery, a retry after a
  closure). With one writer those orderings do not exist.
  - **What the timer guarantees**, and what stands behind each:

    | Guarantee | Authority | Record | Fence |
    | --- | --- | --- | --- |
    | A fire comes only from a registered timer at its current generation | the generator, on a request signed by a hub user that TIMER-16 allows | `def` and its `gen` | the lease `timer.generator` and the epoch over `HGL_TIMERS` (TIMER-18); per-user grants (TIMER-19) |
    | The decision to start an action is made only after that fire was admitted to its registrant, and inside `start_within` | the generator, on a `claim` signed by the owner under the lease `timer.reg.<user>` | `claimed_at` in `st` | the same epoch; `start_within` on the registrant |
    | Every fire ends in one recorded outcome, and only the generator moves the schedule | the generator | `st`: `last`, `recent`, `next` | the same epoch; one event handled at a time |
    | A repeated, overlapping or late action changes only what its own resource lets it | the action | the action's own | exactly what that resource enforces, listed per action below; nothing more is claimed |
  - **What it does not, and cannot.** At most once, one at a time, or an end by a
    time. An admitted action may run again (a cut-off run); may overlap an earlier
    run (a registrant handed over while its child still works: a supervisor paused
    with a live child cannot stop it, so a takeover never proves the earlier action
    ended); may be dispatched after its fire was settled (the registrant decided
    inside `start_within` and was suspended before it launched the child); and may
    still be running after `timeout`. The timer bounds the *decision* to start,
    never the action's effect. No clock or lease at the timer does more: only the
    resource the action changes can. So:
    - **Every action is listed with the fence its resource enforces**, in
      `act.<user>`, and a `call` for an action not listed is refused. The claim made
      for an action is that fence and no more:

      | Action | What its resource enforces | What it does not |
      | --- | --- | --- |
      | train step | every landing is one at a time under the landing lock and gated at the exact head, whoever starts it. The helper takes the lock itself, so a late or repeated helper run (a paused child of a superseded runner included) is an ordinary gated landing, as a `gh land` by hand is | no order between steps, and no rejection of a superseded one: the timer's token does not cross into the helper, which takes only repository, PR, head and main and stays unchanged (§10.6). `train.<repo>` is written by a per-key revision check after the lock is confirmed, so a former holder can commit one stale train-state update (both reviewers' fixtures; it exists with today's user timers; hgl-ai#765). The train cutover (§10.8 step 1) waits on that issue |
      | builder's work | nothing that rejects a superseded process: `builder.<label>` is a serving lease, run records are unconditional puts, and a supervisor that lost the lease cannot stop its child (hgl-ai#766) | so no builder timer is offered, as a `call` or as a delivered job, until hgl-ai#766 (TIMER-16) |
      | coordinator's window edge | none needed: the level is read again at each decision | — |
      | coordinator's harvest period | the cursor moves by compare-and-set under its lease | — |
    - **One timer per protected action.** Where an action's entry says `exclusive`
      (a train step for a repository), the generator refuses a second live timer of
      that owner for the same action and argument. So one timer's history orders
      every admission to that resource.
    - **A fencing token for a resource that can use one.** An admission returns
      `{gen, seq, n}`, `n` counting that fire's admissions; within one timer, and
      across its re-registration (a `gen` only rises), a later admission's token is
      greater. With one timer per protected action, tokens at a resource are
      comparable. An action whose resource stores the newest token and checks it in
      the same write as each change refuses a superseded run. No action does that
      today, and the token reaches neither the landing helper nor a builder's
      storage; hgl-ai#765 and hgl-ai#766 are where that would change. Until an action's entry says
      so, the token is carried and recorded, and promises nothing.
  - **Generator, a `call`.** (1) a fenced `st` write (TIMER-18): `phase: firing`, the
    new `seq`, `due`, `fired_at` (the instant of this write) and `deadline`
    (`fired_at` plus `max_run`); a republish changes neither. The same write moves the
    schedule on: `next` to the following slot for `every` and `cron`, and no `next`
    for an `at` (a one-shot in flight has none and ends `finished`) and for a
    scheduled `after` fire (its `next` comes with its outcome, below); a manual fire
    leaves `next` alone. So a stop after the publish cannot leave the slot to fire
    again; (2) publish; (3) `st`: `running`; (4) on the result, `st`: `idle` with
    `last`, and `next` for `after`.
  - **Generator, a `note`.** (1) the same write, with the recipients; (2) publish to
    each; (3) when the hub has acknowledged every publish, `st`: `idle`, `last` as
    `published`, and for `after` the `next` from that moment (the other forms moved
    it in step 1). A note is never
    `running` and has no `max_run`: the hub's acknowledgement releases the schedule,
    and what a seat does with the note is outside the timer (TIMER-21).
  - **Registrant.** One process per hub user serves that user's fires, holding the
    lease `HGL_LOCKS/timer.reg.<user>` as a builder holds `builder.<label>`. A second
    instance waits. A registrant that cannot confirm its lease for half its
    `max_age` decides no further start and stops its running action where it can.
    That limits overlap; it does not exclude it (a paused supervisor runs none of
    this), and what then holds is the action's own fence, above. It pulls a
    fire, verifies the generator's signature, and sends a `claim` for that `gen` and
    `seq`, naming its lease token. `admitted`: it may start (below), then sends `done`
    with the outcome and repeats it, at most 60 s apart, until the generator gives a
    terminal answer, then acknowledges the fire. `refused` for the fire (settled, or
    not the fire `st` holds): it acknowledges and does nothing. `refused` for the
    holder (its lease token is not the current one): it does not acknowledge; it
    hands the delivery back (nak) and pulls nothing until it holds the lease, so the
    fire stays for its successor. No answer: it keeps the fire in progress and claims again; it never
    acts without an answer. A fire for a `seq` it is running now is kept in progress
    until that run ends.
  - **Admission** is the generator's fenced `st` write of `claimed_at` and the count
    `admits` (the token's `n`), made before it answers, and nothing else. Both are
    in `st`, so a restart continues the count and never issues a token twice. It admits a `claim` only when all of these hold, by
    its own clock:
    - the request is signed by the timer's owner and names the token of the lease
      `timer.reg.<owner>` as it is now, and `gen` and `seq` are the fire `st` holds;
    - `st` is `firing` or `running`: not timed out, cancelled, expired or finished;
    - `now` is before the `deadline`; and, for a first claim, within `not_after`.
      Registration requires `not_after` to be no later than `max_run`, so an
      unclaimed fire's expiry never falls after its deadline.

    A second `claim` for a claimed fire, while these hold, is admitted again: it is
    taken as a run that was cut off (the same instance after a restart, or the next
    lease holder), and the action repeats; the earlier run may in fact still be
    working. So a `call` may be admitted, and its start decided, more than once before
    its `deadline`; and an admitted call may also make no dispatch at all before it
    (the registrant decided inside its window and was suspended). A
    registrant's action must be safe to repeat (a train pass is for its merges; see the
    table above).
  - **Permission to start is short and is measured by the registrant.** An
    `admitted` answer carries `start_within`: the lesser of 30 s and the time left
    to the `deadline` when the generator wrote the admission. The registrant may
    start only while less than that has passed since it first *sent* that request
    id, on a clock of its own that keeps counting while the host is suspended
    (`CLOCK_BOOTTIME`, `mach_continuous_time`; the ordinary monotonic clock stops in
    suspend). The first send's time is kept across retries of that id. The send is
    before the admission, so the start decision is before the `deadline` without
    any shared clock. An answer first read after that, a
    process that was paused, a new process handling a redelivery: none may start;
    each claims again with a new request id, and the generator decides again (a
    settled fire is refused). A claim's request id is never used by another process
    or after its `start_within`. This bounds when a start is *decided*. A registrant
    suspended between that decision and launching its child launches it on resume,
    whatever the time; and an action that has started runs to its own end. Neither
    is bounded by the timer.
  - **Settlement** is also one fenced `st` write, and it ends admission:
    - `done` from the owner for the claimed fire: the result is recorded, and for
      `after` the next fire is set from that moment;
    - the `deadline` passes: no `claim` is admitted from then on, so a cut-off run
      does not start again, also before the next fire is issued. The fire is
      settled `timeout` when the generator's loop handles that expiry, at
      `report_by`: the `deadline`, or later after an outage (recovery, below). For
      `after` the next fire is set then;
    - **one loop, one order.** The generator handles one event at a time. A `done`
      it handles while the fire is still `running` is `recorded` and sets the next
      fire, whatever the clock says; one it handles after the `timeout` write is
      `recorded-late`. Which came first is the order of those two fenced writes,
      and nothing else;
    - a cancel or a removal: at once for a fire not yet claimed, so a registrant
      that pulled it and was paused is refused when it asks; for a claimed fire, at
      its `done` or its `deadline`. The same for an outstanding `prev`: a cancel is
      accepted, `st` is marked `cancelling`, nothing further fires, and TIMER-4's
      removal starts only after the claimed fire and `prev` each have their entry
      (a result, or `timeout` at `report_by`). The `cancelling` write carries the
      cancel's marker, `{requester, request id, answer, time}`, as any change does
      (TIMER-4), and the `removing` write takes it over unchanged; so a restart
      between the two, with no retry from the client, still writes the result
      under the right requester. Removal never deletes an `st` that still owes an
      outcome;
    - an unclaimed fire past `not_after`: `expired` (`missed` for a one-shot);
    - **an `after` timer is armed again by every terminal outcome** of its scheduled
      fire, in the same write: `ok`, `fail`, `timeout`, `expired`, and for a note
      `published`, `no-target` and `unconfirmed`. None leaves it `idle` without a
      `next`.
  - **`done` is decided by the fire it names, not by the request.** Its answers are
    all terminal for the registrant, which then acknowledges the fire:
    - the fire is the claimed one in flight: recorded, as above: `recorded`;
    - `recent` holds an entry for that `gen` and `seq` that already has a reported
      result (its `done_at` is set: the generator stopped after the write and before
      its answer, or the request was repeated): the same answer again, rebuilt from the entry: `recorded`; `recorded-late` when its
      `late` flag is set; `recorded-superseded` when its status is `superseded`.
      Nothing is settled or re-armed twice. This lookup comes before any check of
      the current generation;
    - the fire was settled `timeout`, is still in `recent` and has no reported
      result yet (the first late `done`): that entry takes the result, `done_at` and
      the `late` flag: `recorded-late`. The schedule is not moved: a fire
      issued since stands;
    - the fire is `prev`: a schedule edit came while it was in flight. At the edit
      an unclaimed fire is settled at once, as a `superseded` entry; a claimed one
      is kept in `st` as `prev: {gen, seq, report_by}`. Its `done` writes a
      `superseded` entry with the result: `recorded-superseded`. Its `report_by`
      passing writes a `superseded` entry with `timeout`. Either way the fire has
      its one recorded outcome and `prev` is cleared. There is one `prev`: while it
      is outstanding, any `put` that would make a new `gen` (a schedule change or a
      delivery change alike) is refused as `busy`, to be sent again, so no edit
      displaces a fire whose result is still owed;
    - anything else: the fire left `recent`, the timer is `removing` or gone, or the
      name was removed and registered again (its `gen` is neither the current one
      nor `prev`): `stale`. Nothing is recorded but a count on the timer, if it
      exists.

    A result exists nowhere but in `st`, so there is nothing to clean up, to keep
    in step or to purge on behalf of another writer.
  - **Recovery** runs at a generator start, a new lease and a new stream creation
    time (TIMER-20), for each `call` timer in `firing` or `running`. The `deadline`
    is never moved: it stays the end of admission, so an outage cannot bring a fresh
    admission days after `max_run`. (An action already admitted may still be
    dispatched late; that is the registrant's window and the action's fence, above.) What an outage extends is only how long a
    result is awaited: `report_by` is the `deadline`, or 150 s after the generator
    became ready when the `deadline` fell while it was not, set once in the first
    fenced write and kept in `st`: a second restart inside that window finds it and
    does not extend it again. A live registrant repeats `done` at most 60 s apart, so one that
    is connected is heard at least twice before `report_by`. Then:
    1. claimed, before the `deadline`: it stays `running`, and the fire is published
       again whenever the stream has lost it, up to the `deadline`, not only within
       `not_after`: a cut-off run can claim again for as long as a claim is
       admissible. A live run ignores the copy. A slot due at 100 with `max_run` 300
       and issued late at 110 runs to 410, where one issued at 100 is timed out at
       400;
    2. past the `deadline`: no claim is admitted. A claimed fire stays `running` to
       `report_by` and is then `timeout`; an unclaimed one is `timeout` at once. A
       `done` is `recorded` or `recorded-late` by the order of the two writes
       (settlement, above);
    3. unclaimed, within `not_after`: the same fire is published again. A recreated
       stream has forgotten the id (the reviewer's probe: accepted again at once);
       the claim is what makes it one admission;
    4. unclaimed, past `not_after`: `expired`: a miss for a recurring timer, which
       goes on by TIMER-12; for a one-shot the terminal outcome `missed` and an
       alert, kept as `finished` for TIMER-5's 24 h.
  - **What this costs, and each stop point's result.**

    | Stop | Result |
    | --- | --- |
    | Generator stops after the admission write, before its answer | the registrant claims again and is admitted; one action |
    | Registrant stops after `admitted`, before or during the action | redelivered before the `deadline`: it claims again and the action repeats; after it: refused, `timeout` |
    | Action ends; no `done` reaches the generator before the registrant stops | before the `deadline` a redelivery claims again and the action repeats (at least once); otherwise `timeout`. The first result is not known to the timer |
    | Generator stops after recording `done`, before its answer | the repeated `done` is answered `recorded` from `st`; the result stands whether or not the registrant is still there |
    | Generator away while a registrant repeats `done` | handled before the `timeout` write: `recorded`; after it: `recorded-late`, and for `after` the next fire was set at the `timeout`. No claim is admitted past the original `deadline` |
    | Generator stops after a late `done` changed its entry, before its answer | the repeat is answered `recorded-late` from the entry's flag |

    No fresh admission is given while the generator cannot answer, and no fire was
    issued then either. An answer already delivered still permits a start decision
    inside its `start_within`, whether or not the generator has since stopped.
    A registrant may keep an unreported result in its own state to send after a
    restart; the design does not require it.
  - **Notes** are on disk in `HGL_NOTES`, whose dedup window is 24 h. The only
    evidence that may skip a publish is the hub's own: its acknowledgement of that
    message id. For a note timer found in `firing`, within `not_after` (at most 12 h,
    so always inside the dedup window) the generator publishes to every recorded
    recipient again with the original id. The hub stores the note, or answers that it
    is a duplicate; either way the recipient has it once, and the fire is
    `published`. Past `not_after` nothing is published and nothing proves the first
    attempt: the fire is `unconfirmed`, a status of its own, with an alert for a
    one-shot. No report from a seat or a bridge takes part in this.
- **TIMER-11 — Outcomes, long steps and overlap** (*proposed*).
  - **One fire in flight per timer.** While one runs, a slot that comes due is not
    fired. When the result or a `timeout` arrives and slots came due meanwhile:
    `misfire once` fires one now, for the newest, and adds the others to `misses`;
    `skip` fires none. A manual `fire` while one runs is queued, at most one, answered
    `queued`, and fired on completion in place of the catch-up.
  - **Long steps.** No `done` by `max_run` (default 5 min; a train: the helper's
    ceiling and its cleanup, 25 min) is `timeout`: an alert, and the timer is free
    again. The scheduler never signals a step; a step ends by its own deadline. A
    result that arrives after its `timeout` is `recorded-late` (TIMER-10). The
    registrant, one process by its lease, also runs one action per timer: a fire that arrives while the last still runs
    waits (`in_progress` every 20 s) and then runs, or is dropped past `not_after`. So
    within one registrant process a step that outlives `max_run` delays the next;
    across a handoff the action's own fence decides (TIMER-10).
  - **After a failure.** After `fail` or `timeout` an `after` timer fires again after
    `first`, doubling to its period.
- **TIMER-21 — A note's outcome is its publication** (*proposed*). The timer's
  contract for a note ends when the hub has acknowledged it: `published`, with the
  note's stream sequence per recipient in `st`, so the note can be looked up. What
  the seat then does is the notes' own business and is seen where notes are seen
  today: the tasks table, the controller's inbox watchdog, and the delivery evidence
  a headless controller's bridge already records. A bridge acknowledges a timer note
  past its `not_after` without a turn and delivers only the newest fire of a timer
  (TIMER-3); it reports nothing back to the timer service.
  - **Why no delivery feedback here.** Earlier revisions had the bridge report each
    fire's delivery into the timer's state. Three review rounds showed what that
    needs to be right: proof of who held the seat at the moment of delivery, which
    nothing durable records; per-fire records with their own retention, discovery
    and reclamation; and care that a report never decides a publish. None of it
    changes when a timer fires or what it sends. It is left out, and can be added
    later as its own design on top of a durable record of seat tenure.
- **TIMER-22 — Nothing is kept outside the generator's bucket** (*proposed*). There is
  no results bucket. A result is in `st`, bounded by `recent`. The only records that
  come and go are request results (`req`), which the generator, their one writer,
  purges after 1 h: a purge of that one subject through its fenced chain, with a
  marker TTL of 1 h, since a plain delete leaves the key's history and a marker in
  the stream for ever (the reviewer's fixture). A purge changes no outcome: a `claim` or `done` repeated after it is decided again
  by the fire it names (TIMER-10), and any other command repeated after it is past
  its validity and is refused (TIMER-4). The exact purge headers are fixed by the live test below;
  this design has not run them.
- **TIMER-12 — Missed fires** (*proposed*). Per timer, `misfire`: `once` (default: on
  return, one fire for the newest missed slot when it is within `grace`, at most
  10 min, else none) or `skip`. Never one per missed slot. A one-shot late beyond its
  `not_after` is `missed` and told to the controller. Windows recompute the level; one
  edge when it differs from the key.
- **TIMER-18 — The generator's writes are fenced** (*proposed*; the landing lock's
  scheme, docs/protocol.md §8 and `crates/bus/src/fence.rs`). A confirmed lease is not enough: a holder can confirm,
  stall, and resume after a successor took the lease and before the successor touched
  this timer, with the timer's revision unchanged. The same holds for `def`: a
  holder that stalls before writing one and resumes after the takeover would leave a
  definition the successor then arms by TIMER-4's reconciliation (the reviewer's
  fixture: the stale `def` was accepted while the stale `st` was refused). So the
  fence covers the whole bucket. The generator is the only writer of `HGL_TIMERS`
  (`def`, `st`, `win`, `act`, `req`, `hb`), and no other party writes any timer
  record (TIMER-10). Taking the lease writes an epoch key in `HGL_TIMERS`; that
  write's sequence is the holder's token. Every write and delete there carries
  the stream-level `Nats-Expected-Last-Sequence` for `KV_HGL_TIMERS`, and its
  sequence is the next token. Not the per-subject form over the whole bucket: when
  purge markers expire at the tip, the last message present under a subject filter
  goes back to an older one and the holder's own next write is refused (r1's
  fixture: 10071 after 32 markers expired), while the stream's last sequence never
  goes back. The generator is the bucket's only writer, so the stream's sequence
  is exactly its own chain, so a successor's epoch refuses every later write of the
  former holder, which then stops. The lease is bound to the bucket's identity as
  the landing lock's is. Step 1 of TIMER-10 is such a write, so a fenced-out holder
  starts no new fire. One it had already written ahead may still be published late:
  the generator in office refuses its `claim` (that fire is not the one `st` holds, or is settled), the notes
  stream by its id, and the bridge by `seq`.

  | Event | Result |
  | --- | --- |
  | Generator restart | reconciles `def` and `st` (TIMER-4), then TIMER-10's recovery and TIMER-12 |
  | Hub restart | the admin's hub-start step provisions the stream and consumers (TIMER-20, hgl-ai#749); the generator waits, verifies them, then runs TIMER-10's recovery; notes in `HGL_NOTES` are kept |
  | A stop of the registrant or the generator around a `claim` or a `done` | TIMER-10's table, one result per stop |
  | Registrant down | fires wait to `not_after`, then `expired`; alert `no consumer` after three |
  | Bridge down or seat held | the note waits in the inbox; on delivery the bridge acknowledges one past `not_after` without a turn, and of several fires of one timer delivers the newest |
  | Hub host slept | as a generator restart; the `mainnode` monitor reports the sleep |
  | Two generators | the lease admits one; the other's writes are fenced (TIMER-18) |

### 10.6 Security

- **TIMER-13 — Who may do what** (*proposed*) is TIMER-16's table, enforced in the
  generator, and the subject table, enforced by the hub. Isolation between roles needs
  the role-account layout (hgl-ai#141), as for the pre-check store. Until then a forged
  fire must be harmless: receivers verify the generator's signature against a
  configured key, a fire carries no command, and every action behind one is gated
  again where it runs (a train step by the landing lock and the lander's gate; a tick
  is a prompt to report).
- A timer note is data, never a ruling: the bridge prints "From the timer service,
  registered by <owner>; not a ruling." Kind `tick` is accepted only with a `console`
  owner. A timer note is new at each fire, so it has a signing domain of its own, not
  the routed-note one (which proves an original sender's signature): the generator
  signs `hgl-ai timer note v1`, the timer's id, `gen`, `seq`, the recipient and the
  registrant, each followed by NUL, then the time, message id and payload as in
  docs/protocol.md §1. A restricted intake verifies it against the `timer` key it
  has configured, in place of the console's for a tick.
- Bodies and `detail` lines are bounded and redacted before `st`, alerts and logs.
- **Where train steps run** (*agreed*, thread `q-48e3329e`: "A dedicated account
  hgl-train with one sudoers line and its own copy of the bot token"). A long-lived train
  runner, `hgl-ai train run`, a system service of a dedicated account `hgl-train` on the
  lander's host. It registers `train-<repo>` (`after 3m`, or the repository's own
  period) for each repository with `train = true` and without `coordinator_lands`, and
  on a fire runs the one pass `gh train <repo>` runs today. Not the server user: the
  console is a web service of that user and should not gain a path to the lander.
- **Unchanged** (*agreed*, docs/protocol.md §8): the lander account, its merge token,
  the root-owned helper and `landing.toml`, the gate under the landing lock, and the
  approval and merge at the exact gated head. The helper takes only repository, PR, head
  and main, and decides everything itself, so its caller needs no trust beyond being
  named in sudoers.
- **Owner-approved changes** (*agreed*, thread `q-48e3329e`):
  1. An OS account `hgl-train`, home mode 0700.
  2. One sudoers line: `hgl-train ALL=(hgl-lander) NOPASSWD: NOSETENV: HGL_LAND`. The
     controller login's line stays for `gh land` by hand.
  3. The fleet bot token in that home (`[github] token_file`, mode 0600), and
     `train-gh.env` removed from the owner's login at cutover, where every process of
     that login can read it today.
  4. Hub users: one of role `timer`, one for the runner; `server install` again for the
     grants, `hgl-ai init` for the stream and bucket.
- **TIMER-17 — A single-user host has controls in place of accounts** (*proposed*; the
  requirement is the owner's, thread `q-48e3329e`: "the Mac single user option needs to
  have appropriate controls in place since we don't have user accounts to manage this
  with there"). On the attended single-user Mac (docs/install-profiles.md) every process
  shares one UID, and Seatbelt around each seat and builder step is the boundary.
  1. **No lander, no train runner** (pending the owner's confirmation in `q-48e3329e`)**.** A merge token must not share a UID with a seat.
     `train run` refuses to start on a single-user install, and `doctor` fails a merge
     token or a landing sudoers rule there. Trains stay on a host with accounts.
  2. **Keys are private state.** The generator's signing key (when the hub is that Mac)
     and each service's hub credential are files of mode 0600 under the single-user
     private directory, one per service, run as login items outside Seatbelt.
  3. **The seat and builder-step profiles deny** reading that directory, writing the
     services' configuration and launch items, and starting, stopping or signalling
     the timer service (`launchctl`, `kill`). A profile check proves each denial; the
     launcher refuses to start a seat when the check fails, as for the existing
     single-user profile check.
  4. **A requesting seat has its own key.** The controller's and triage's timer requests
     use a `timer-seat` hub credential that only that seat's profile may read
     (TIMER-16); a worker or reviewer on the same Mac cannot sign
     as the controller. The hub runs role accounts, which single-user clients already
     require.
  5. **Fires stay harmless.** With no train runner there, a fire on this host starts
     only a tick, a note or a builder's own action inside its Seatbelt step.

### 10.7 Observability and alerts

- **TIMER-14 — Alerts** (*proposed*), each once per incident (the id names the timer,
  the cause and its start), again hourly while it holds, and once on clearing. To the
  controller as a `[timer] Alert:` note, which wakes a headless controller.

  | Alert | Condition | Raised by |
  | --- | --- | --- |
  | `unarmed` | enabled, not paused, no `next` | generator |
  | `overdue` | `now > next` by the larger of 1 min and a tenth of the period | generator; coordinator |
  | `no consumer` | three fires in a row not pulled | generator |
  | `failing` | three `fail` or `timeout` in a row | generator |
  | `missed` | a one-shot past `not_after` | generator |
  | `generator down` | `HGL_TIMERS/hb` older than 2 min or not `ready`, or `timer.generator` unheld | coordinator, also to the owner's status feed (as PROTO-26) |

  The coordinator's check is the independent one: it reads `st` beside the heartbeats
  it already reads every minute.
- **TIMER-15 — Reading and acting** (*proposed*).

  ```
  hgl-ai timer run                          the generator (its hub service runs this)
  hgl-ai timer add NAME (--every D | --after D | --cron E [--tz Z] | --at T | --in D)
                  [--for USER [--action A]] [--to SEAT|role:ROLE] [--body-file F] [--not-after D] [--misfire once|skip] [--expires D]
  hgl-ai timer list [--mine] | show ID | cancel ID | fire ID | pause ID --until T | resume ID
  hgl-ai timer window list | show ID
  hgl-ai train run                          the train runner (its service runs this)
  ```

  The console's telemetry page gains a Timers tab (id, owner, schedule, next, last,
  outcome, state; every field is in `st` or `win`), with fire, pause and resume for a
  signed-in owner. The page gets it from the console's own API, which reads `st.*` and
  `win.*` as the `console` user: the `viewer` has no role account yet (hgl-ai#148) and
  cannot make a wildcard watch from one, so it gets no grant on `HGL_TIMERS` here. A
  finished one-shot shows for 24 h (TIMER-5). Landings (hgl-ai#735) shows a train's next pass from `st`. `doctor`: the
  service and its lease (hub); no unarmed or overdue timer; a `hgl-ai-train@` user
  timer beside a registered `train-<repo>` fails.

### 10.8 Migration

*Proposed.* Each step keeps the old path until its cutover; the order keeps `main`
working.

1. **Trains.** After hgl-ai#765 (the train state under the landing fence). The runner
   registers; an old user timer beside it is safe (the landing
   lock refuses the overlap) and redundant. Cutover per repository: after the runner's
   first clean pass, `client train uninstall` on the owner's login. `client train
   install` then refuses a repository whose `train-<repo>` is registered, and is
   removed a release later. The publisher glue and `train.timers` go at the same time.
2. **Controller tick and status schedule.** The console registers `status` (`every
   status_every`, kind `tick`) in place of `tick_loop`. In this order: `hgl-ai init`
   adds `hgl.notes.timer.<seat>` to every durable inbox's filters (`configure_inbox`,
   and `Bus::peek`'s read), `timer` joins the reserved names (PROTO-7) and the
   controller's defer rules know a `tick` from it; the bridges are
   upgraded and advertise `timer_notes` in `HGL_HOSTS`; only when the controller's
   inbox has the filter and its bridge the capability does the console register and
   stop its own loop (`doctor` and the console check both, and the old loop stays
   until then). The bridge takes a `tick` from either sender for one release.
   hgl-ai#727's deferral is unchanged: deferred notes are acknowledged after a
   successful tick turn, whichever sender's.
3. **Peak and off-peak (with hgl-ai#545).** The coordinator registers the provider's
   peak window from the price table's schedule and holiday list. Pools take
   conditional entries (`when = { window = ID, unknown = "active" }` replacing `seats`
   and the tier lists, or adding `exclude` to the implementor pool); the coordinator
   and `pick-worker` read the level at each decision. Running turns finish. The script
   and its timer are removed.
4. **Stay internal:** a loop that is a service's own poll or liveness and that nobody
   else needs to see or start (the coordinator round and its sub-cadences, heartbeats,
   lease refreshes, held-note retries, usage, the daily report, the screen cadence).
   A later step may let a service report such a loop's last and next run to `st`
   without being fired by the hub.

Relations: train and landing events (hgl-ai#492) name the fire's `seq` as their
trigger; the screen does not take `hgl.notes.timer.>`; `hold` and `drain` are applied
by the receiver, as now (a train pass defers under `hold`), not by the generator.

### 10.9 Tests

*Proposed.* The PC rules cited are `trial` in `HGL_PRECHECK` today.

The order of events in TIMER-10 is not left to prose. Slice 1 of the implementation
is the fire's state machine as a pure function in `proto` (state and event in, state
and effects out; no I/O, scripted time), with a test that runs every order of its
events up to a bound: `claim`, `done`, the `deadline`, `report_by`, cancel, a schedule
edit, removal, a generator stop after each write, a lease takeover, a registrant
stop, a redelivery and a repeat of each request. It checks the guarantees above on
every path. The cases below, which came from review, are its seeds and must each
appear by name.

Unit, on scripted time:
- schedule arithmetic: epoch multiples, cron with zone changes, `after`, windows at
  UTC weekday, weekend and excepted-date boundaries (hgl-ai#545's cases);
- TIMER-6 as a property: every accepted registration has a `next`;
- a stop between each pair of TIMER-10's steps, on the generator and on the registrant,
  then a restart: one action per fire, or a repeat only where TIMER-10 says so; both
  crash orders around the publish, around the admission write and around the
  `done` record (PC-10);
- a stop between `def` and `st`, then a restart or the retried `put`: `st` exists with
  a `next`; a retried `fire` with one request id allocates one `seq`;
- a changed schedule while a fire runs: the old result is `superseded`;
- two generators on one timer: one fire. A holder that confirms its lease, stalls and
  resumes after a successor's epoch has its `st` write refused; its late publish is
  dropped by the registrant (PC-11);
- overlap: a slow call across two slots of an `every` timer gives one catch-up fire and
  one miss under `once`, none under `skip`; a manual fire meanwhile is queued once; a
  result after its `timeout` is `late`;
- a note's id and time: a manual and an `after` fire validate as notes; two timers
  with one text to one seat in one second are two notes; a role's recipients are the
  same on a retry after a partial fan-out;
- TIMER-21: a note timer is `idle` with `published` and the note's sequence once the
  hub acknowledged the publish, with no `timeout`; two ticks in a row are two fires;
- note recovery, checking the original message id each time: stopped in `firing`
  before any publish and restarted inside `not_after`, each recipient gets the note
  once; stopped after the publish, the republish is answered as a duplicate and the
  recipient still has one note; restarted past `not_after`, nothing is published and
  the fire is `unconfirmed`; a record written by a bridge or a seat changes none of
  these;
- TIMER-18: a holder that stalls before its first `def` write and resumes after a
  takeover has that write refused, and the successor arms nothing from it;
- recovery with the registrant kept alive across a generator restart: a claimed
  call past `not_after` and inside `max_run` stays `running` and its result is
  recorded; a one-shot that ends `missed` or `timeout` is listed for 24 h;
- a fire first delivered after its `not_after` starts no work;
- a name cancelled and registered again: a `claim` or `done` for its earlier `gen` is
  refused and the first call of the new one runs;
- the train name at 58, 59 and 100 characters and with dots: at most 64 characters,
  distinct, the same from registration, `doctor` and the cutover;
- a request for the controller's authority from a host's shared user is refused; one
  from a `timer-seat` user whose host does not hold the seat's lease is refused;
  `client install` refuses a `timer-seat` credential in a login shared with an
  implementor seat, and `doctor` fails there;
- `--for`: the requester reads its own result, the owner's `def` and fire subject
  carry the timer, and a requester other than the console or the controller is
  refused;
- listing: `timer list` from a role account returns every `st` key, with the
  `StreamInfo` grant and without a watch;
- admission and settlement (TIMER-10), on scripted time, counting actions:
  - the paused registrant: it pulls a fire and pauses; the fire is cancelled (and, in
    other cases, times out or expires) and the timer removed; it resumes and
    claims: refused, no action. The same when it asks again while a republished
    copy of the fire is still in the stream;
  - the other order: the claim is admitted first, the action runs once, and the
    cancel takes effect at its `done`;
  - `done` sent just before a cancel: recorded `ok`, not cancelled unstarted;
  - a started call that stops: redelivered before the `deadline`, it claims again
    and runs again; redelivered after the `timeout` and before the next fire, it is
    refused and does not run; an action still running reports late and its entry
    reads `ok`, `late`;
  - a late `done` of an older fire after the next fire was issued: filed in the older
    entry, and the next fire is claimed and run once;
  - a `claim` or `done` signed by another user, or for another `gen` or `seq`:
    refused; no answer to a `claim`: no action;
  - generator stops after the admission write and before its answer: the repeated
    claim is admitted once more and one action runs;
  - a former lease holder resumes after a takeover and receives a `claim`: its `st`
    write is refused and it sends no answer;
- permission to start: an `admitted` answer first read after `start_within`, and one
  read after the fire timed out, start nothing and lead to a new claim, which is
  refused once the fire is settled; the same with the registrant's host suspended
  for 30 s while the hub's clock runs (the suspend-counting clock sees it); the
  first send's time is kept across retries of one request id;
- fences: a `call` for an action not listed in `act` is refused; a second live timer
  for an `exclusive` action and argument is refused. With a supervisor paused and
  its child still working, the successor is admitted with a greater token; for a
  scripted action that checks the token in its write, the child's later write is
  refused; for the train step, a paused helper of the superseded runner resumes, takes
  the landing lock itself and lands only what the gate passes at the exact head,
  and a stale `train.<repo>` update is possible (the gap of hgl-ai#765, asserted
  as it is until that issue closes);
- the decision boundary: a registrant suspended after its start decision and before
  launching its child launches it on resume after the deadline; the fire reads
  `timeout`, and a late `done` is `recorded-late`;
- two edits while a call runs: the second schedule-changing `put` is `busy` until the
  first fire's result or its `report_by`, then accepted; a `prev` that reaches its
  `report_by` leaves a `superseded` `timeout` entry; an unclaimed fire at an edit
  is a `superseded` entry at once; a `done` repeated after the `superseded` write,
  with the generator stopped before its answer, is `recorded-superseded`;
- a `timer-seat` request with `seat_role` and no serving bridge: accepted with the
  lease unheld and with it held by the signer's host; refused when another host
  holds the lease or advertises the seat;
- a restart between two admissions of one fire: the second token's `n` is greater
  than the first; two restarts inside the reporting window leave `report_by` where
  the first put it;
- a cancel with `--for` stopped between steps 3 and 4: at restart the result is
  written under the requester before `st` goes, and the retry is answered; two
  requesters using one request id get their own answers;
- a builder's request, for a `call` or for a note of kind `build`, is refused with
  the reason (hgl-ai#766);
- an admitted call with no dispatch before its deadline (decide at 11, suspend,
  dispatch at 41, deadline 20): `timeout`, then `recorded-late`; an answer delivered
  before the generator stopped still permits a decision inside its window;
- `prev` and removal: claim A1, edit to B, cancel B before A1's `done`: `st` is
  `cancelling` and is removed only after A1 has its entry, by `done` in one order
  and by `report_by` in the other. With the cancel sent by R under `--for`, a
  restart after the `cancelling` write and before `removing`, with no client
  retry: the result is written at `req.R.<id>`; with a second requester S having
  used the same id for another command, each has its own result; a delivery-only `put` while `prev` is
  outstanding is `busy`;
- the first late `done` after a `timeout` write is `recorded-late` and stores the
  result; its repeat is `recorded-late` from the entry; neither is `recorded`;
- a `put` answered, its result purged after 1 h, then a restart, and then a
  replacing `put`: the purged answer is not written again either time;
- a `put` X installs B and the generator stops before X's answer; after restart a
  `put` Y edits B to C: X's result exists before Y's change, and X repeated is
  answered accepted;
- handoff of a pulled fire: A's claim arrives after B took the lease; A is refused
  for the holder, does not acknowledge, and B pulls and runs the fire once; a redelivery to a new process starts nothing on
  the old answer; a claim's request id reused by another process is refused;
- two registrant instances of one user: the second holds no lease and its claim is
  refused for the holder. Two orders after the first loses its lease: it stops its
  action and then the second is admitted; or it is paused with its child still
  working, and the second is admitted all the same: nothing waits for a stop that
  cannot be confirmed, and only what the action's resource enforces is asserted;
- recovery of a claimed fire: registrant stopped, hub restarted after `not_after` and
  before the `deadline` with the stream empty: the fire is published again and the
  cut-off run claims and repeats; registration refuses `not_after` later than
  `max_run`;
- `done` at each stop of TIMER-10's table, each with its stated result; a duplicate
  `done` after `recorded` answers `recorded` again and sets no second next fire;
- the generator's outage: a registrant repeats `done` through eight days; on return
  `report_by` is 150 s after readiness and the `deadline` is unchanged: a fresh
  claim at readiness plus 1 s is refused; a `done` handled before the `timeout`
  write is `recorded` and sets the next fire from then; with the two events ready
  together, each dispatch order is run: `done` first gives `recorded`, the timeout
  first gives `recorded-late` and a next fire set by the timeout, also when the
  timeout handler wakes late; a stop after the late entry is written and before
  its answer, with the next fire armed: the repeat is `recorded-late`; a
  registrant that never reports leaves `timeout`;
- a schedule edit while a call runs: its `done` is `recorded-superseded` in a
  `superseded` entry; the same `gen` and `seq` after the fire left `recent`, and
  after the name was removed and registered again, are `stale`;
- a late `done` after its fire left `recent`, after the timer was removed, and after
  the name was registered again: `stale` each time, the fire acknowledged, nothing
  recorded on the new registration;
- commands across name reuse: an owner cancels A and registers B under the name. A's
  `cancel` repeated with its request id while the result is kept gets that first
  answer again; a new request id targeting A gets `stale`; the original repeated
  after the purge is refused as expired. B is never cancelled. A `put` that
  installed B, stopped before its answer and repeated, is answered accepted;
- removal of an active window: after step 2 a reader takes the level as `unknown`;
  a stop after each step is continued; the name registered again writes its own
  level and a reader of the old one never sees it as current;
- removal: a stop after each of its steps, for a cancel and for a one-shot's
  24 h, is continued at restart; a surviving `def` is not armed again; the name
  registered again before the cleanup retries gets a new `gen` and keeps its
  records;
- TIMER-22: a request result is purged after 1 h; a repeated `claim` or `done` is then
  decided by its fire, and any other repeated command is refused as expired;
- a late scheduled fire through a generator restart: issued at 110 for a slot due at
  100, it is still `running` at 405 and `timeout` at 410;
- a `--for` registration: the result is under the requester and its retry finds it;
- `note wait` and `note peek` apply the same expiry, newest-fire rule and banner as the
  bridge; a timer note under the routed-note signing domain is refused;
- a note to `all` or a role from triage or a builder refused; the registry read again
  after a user is added or rotated; a finished one-shot listed for 24 h, then gone;
- a request with no result: the client retries one id three times, then exits 10;
- unsigned, wrongly signed and over-limit requests refused; each row of TIMER-16's
  table, with an implementor's and a reviewer's request refused, a seat named by a host
  that does not hold its lease refused, and a `--for` call outside the service's listed
  actions refused; a fire signed by another key ignored (PC-12);
- bodies and `detail` bounded and redacted (PC-4);
- misfire rules: `once`, `skip`, a late one-shot;
- TIMER-17: `train run` refuses a single-user install; the profile check
  lists each denial (the denials themselves run in the macOS integration tier);
- the bridge: an expired timer note takes no turn; several fires of one timer give one;
  a `tick` from `timer` releases the deferred batch;
- the runner with scripted GitHub: a fire gives one pass; a pass past `max_run` gives
  `timeout` and an early re-arm; a pass is never signalled.

Live NATS JetStream (the path-gated integration tier):
- the grants on role accounts: a seat cannot publish `hgl.timer.fire.>` or
  `hgl.notes.timer.>`, nor write `st`; `viewer`, `slack`, `screen`, `screen-rules`,
  `precheck` and `precheck-rules` cannot publish a request; the `viewer` reads nothing
  of `HGL_TIMERS`;
- TIMER-19: two users of one role, each refused the other's consumer (pull and
  acknowledge), requests and `def`; a client cannot create a consumer on
  `HGL_TIMER`; a call-capable user named `requests` has its own `timer-requests`
  beside `req-intake`, each with its own filter;
- no writer but the generator, with the real credentials on role accounts: a
  registrant's put, delete, subject purge and stream-wide rollup on `HGL_TIMERS` are
  each refused, and a rollup header or a purge on `HGL_TIMER` removes nothing;
  another owner's `def`, `st` and pending fire are still there after each attempt;
- storage, file-backed: after 32 request results are purged and their markers
  expire, the stream holds no subject or message of theirs; a purge at a stale
  sequence is refused;
- the fence after expiry: with those markers expired and nothing written since, the
  generator's next fenced write is accepted, and a former holder's is refused;
- an `after` timer has no `next` while its scheduled fire is in flight and no
  `overdue` alert for a long run; each terminal outcome arms it again: `expired`
  with the registrant down past `not_after`, a note's `unconfirmed` and
  `no-target`, `timeout`, `fail` and `ok`;
- a stop between the publish and the `running` write, for an `every` timer and for
  an `at`: after recovery and the result, the slot does not fire again and the
  one-shot is `finished`; a manual fire leaves `next` where it was;
- the lease with the timer credential on role accounts: acquired at start, contended
  by a second generator, and acquired again after it is lost;
- a user added and one rotated while the unit runs: both can register without a
  restart, and the unit still cannot read the secrets;
- TIMER-20, with the hub-start provisioning of hgl-ai#749: a hub restart with the
  generator kept alive, and one with it restarted:
  no fire before the stream and consumers are back; a fire in flight is published
  again and admitted once; one already recorded `done` is refused;
- on Linux, the generator's unit cannot read the coordinator's token or the admin
  credential;
- on Linux, the runner under the new sudoers line reaches the helper's
  `--check-train`.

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

## 12. Forge independence

Status: **proposed, not implemented** (hgl-ai#820). Each rule is marked *agreed* (the
owner's recorded words or decision, §12.10) or *proposed* (this design). It builds on
§11: no agent reaches the forge, reads are hub state, writes are named operations. What
runs today is in §12.12, apart from the design.

Owner, HPH 2026-12-03 (hgl-ai#820):

- "this is not sustainable. GitHub has annoyed me. Lets think out of the box."
- "I think the internal github for the "fork" with regular release back to the main
  project is probably best."
- "If we run this as a proper fork, when we remerge back to the main repo, it should take
  all the activity so we can keep the full log of what the fork contains, or we can choose
  to squash as we feel fit."
- "What exists out there we could just use vs what we would need to build?"
- "the design for forge must be pluggable, i.e. I want to support git-hub and forge on
  this going forward, but obviously the focus is to get forge running correctly first."
- "the interface should be functional, i.e. this is the requirement to satisfy not the
  means. So things like support graphql is way too low level. It should be I need the
  result of this query, etc. and the implementation figures out how to do it."

### 12.1 What happened

GitHub marked the fleet's bot account as spam. Its pull requests, issues and comments
became invisible to the owner and the lander, and approval failed on every landing. The
owner could not open a support case. Before that, one login's REST allowance ran out each
hour (hgl-ai#753).

The cause is not one account. Every record the fleet makes is held by an outside service,
under one identity, at a volume (tens of pull requests and hundreds of comments a day,
all automated) that an abuse filter reads as spam. Any vendor can repeat it.

### 12.2 The shape

- The fleet works in a **fork**: every fleet repository on an internal, GitHub-like forge
  on the owner's hardware. Issues, pull requests, reviews, checks and merges of fleet work
  happen there, at any volume, under identities the owner controls.
- The public GitHub repository is the **main project**. Its `main` moves only by a
  **release back** from the fork: all the fork's commits, or one squashed commit, chosen
  at each release.
- GitHub keeps what only it can do: the public face, outside issues and pull requests,
  hosted checks on a release, and publishing (GitHub Releases, PyPI, the tap).
- The forge is a **provider** behind one port (FORGE-2). Forgejo and GitHub are both
  supported providers; configuration names the one that serves a fleet and each
  repository. Forgejo comes first. The GitHub provider is kept and tested, not retired.

### 12.3 Options compared

Vendor facts were read from each vendor's published pages on 2026-12-03 and not tested.

| Option | Verdict |
| --- | --- |
| Internal forge as the working fork, release back to GitHub | *agreed* (the owner's direction). Which product: §12.4 |
| The hub as the forge: bare Git and the hub's own records, no forge product | This design's first suggestion, set aside by the direction. One record instead of two, but an issue store and a diff page to build and keep; a GitHub-like forge gives both today |
| GitLab.com | The same fault with another landlord. Free tier: 100 API calls a minute, 400 CI minutes a month; the volume needs a paid tier or a yearly open-source application; its abuse rules block "abusive API requests" at its own discretion |
| Codeberg | Excluded: its terms (2026-07) forbid projects "mostly" written by generative AI, and its CI rules forbid pipelines for LLM-driven workflows |
| Sourcehut, Radicle, Tangled | No public audience, another workflow, CI and publishing to rebuild; none removes the need for a GitHub face |
| Stay on GitHub as a GitHub App | 5,000 to 12,500 calls an hour, but content creation stays capped at 500 an hour for every identity and suspension stays GitHub's decision. Lowers the odds, keeps the dependence. Used here for the low-volume GitHub side: release pushes, reads and replies (FORGE-10). GitHub also stays a supported provider for a repository or fleet configured to use it (FORGE-2) |

### 12.4 Adopt or build

Size: S up to 3 pull requests, M up to 6, L more. Sizes are estimates from reading
`crates/gh` (about 43,000 lines), not from a spike.

| Piece | Adopt | Build | Size |
| --- | --- | --- | --- |
| Forge | **Forgejo**, the LTS line (15.0, supported to 2027-07): Git, issues, pull requests, reviews, branch protection, commit statuses, webhooks; one binary; GPLv3; community-governed | an install profile, a `doctor` check, the backup, reconcile pass and restore drill of FORGE-15, an upgrade step | M |
| Issue and pull-request migration | Forgejo's GitHub migration where every item is visible to the importer; it aborts on a hidden issue. Otherwise slice 0's archive, converted to Forgejo's dump format and loaded with GitHub unreachable (§12.12) | the converter and a count and number check against the archive; re-pointing task records and trees | M |
| Mirroring | plain `git push` by the release identity (FORGE-10). Forgejo's push mirror is **not** used: it copies every landing, which is a mirror and not a release | nothing beyond the release back | — |
| Release back | Git | the flow of §12.6: command, timer, both history modes, the attempt record and its recovery, the manifest, candidate checks, the pin check | M |
| CI for the fleet's gate | the fleet's builders, which exist (Linux, macOS, Windows by proxy) and already give the gate's verdicts | posting each verdict to the forge as a commit status | S |
| CI runner for workflows | not adopted. Forgejo's runner ships for Linux only and its workflow syntax is "familiar, not compatible"; hosted checks stay on GitHub Actions and run on a release candidate (FORGE-9) | workflows listen to the candidate branch | S |
| Publishing | GitHub Actions on a tag, PyPI trusted publishing, GitHub Releases, the tap workflow: all as they are. PyPI and crates.io do not trust a self-hosted forge | `bump` and the release monitor of §8 follow the release commit instead of the merge commit (FORGE-17): tag, confirmation, workflow watch, asset verification | M |
| hgl-ai forge providers | nothing: `crates/gh` speaks to GitHub through the `gh` program and GraphQL | the port of FORGE-2; today's code moved behind it as the GitHub provider, behaviour unchanged; a Forgejo provider; one conformance suite for both | L |
| Outside intake | nothing | a coordinator pass over public issues and pull requests, and three replies | M |
| Owner's view | Forgejo's pages; its OpenID sign-in | console links; the console as the OpenID provider | M |

Other products for the forge: Gitea (MIT, company-led, open core; the same API family, so
the provider would carry over) and GitLab self-managed (the fullest importer and CI, but a
far heavier service and another API). Forgejo is the owner's choice (§12.10 A).

### 12.5 Rules

- **FORGE-1 — The fleet works in a fork on an internal forge** (*agreed*). PROTO-1 then
  reads "the forge is the record". Notes, receipts, trains and gates are unchanged.
- **FORGE-2 — One port, two providers** (*agreed* in direction, the owner's two
  comments of 2026-12-03 on hgl-ai#820; the interface is *proposed*). The gate,
  landing, the coordinator, trains, notes, the console and `doctor` reach a forge only
  through one port in `crates/gh` (ACCESS-15 already asks for a library).
  - The port is functional. Each entry is a result the fleet needs, with its inputs
    and its answer, and says nothing of the means. The owner's examples: "the open PR
    for this branch, with its head and base"; "the unresolved review findings on this
    PR at this head"; "merge this PR at exactly this head, or say why not"; "the issues
    labelled ready, with their dependencies". The operations of ACCESS-13 and the reads
    of ACCESS-9 are restated in that form.
  - A provider answers each entry as it chooses: REST, GraphQL, Git, a cache or a
    record of its own. It owns its batching, paging, rate limits and retries. An
    answer is complete or it is an error; a provider never returns part of a list.
  - The port has no transport or capability flag, and no caller holds a fallback. A
    provider that cannot meet an entry returns one typed error, `cannot satisfy`, with
    the entry's name. The caller then fails closed: a gate is not met, a write is not
    made, one alert is raised.
  - A provider's own state (FORGE-5's finding records, the GitHub provider's budget
    and ledger of ACCESS-8 and 18) is read by no caller.
  - Providers: `forgejo` and `github`, both supported. The GitHub provider is today's
    code moved behind the port with its behaviour and tests unchanged.
  - Configuration chooses the provider for a fleet and may override it for a
    repository. It carries the web base, the API base, the clone URL template, the
    owner, the credential's reference and the sign-in provider. No code names a
    service, host or owner (hgl-ai#839, which fixes the key names).
  - One conformance suite states every entry's contract and runs against both
    providers (§12.9). A port entry lands with its conformance cases.
- **FORGE-3 — The forge service** (*agreed* product, §12.10 A; the rest *proposed*).
  Forgejo on the hub's hardware, with no public address. It stays on an LTS line; a
  security release is applied within a day and
  `doctor` fails on a version behind it. The database is chosen in slice 1 (SQLite is
  supported; the fleet's write rate decides).
- **FORGE-15 — Backup and restore** (*proposed*; the window is *agreed*, §12.10 G). A
  landing is recoverable off the host before it is acknowledged. The lander pushes the
  merge commit to a second host as `refs/landing/<change>`, then moves `main` on the
  forge, then `main` on the second host, and only then writes `landed.log` and sends
  `landed`. A host lost before the acknowledgement leaves an open pull request that
  lands again; one lost after it loses no commit. The forge's database is dumped
  hourly to that host: up to an hour of issues, comments and pull-request state can be
  lost. Where the hub's store is on the same host it is copied on the same hour, and
  a receipt newer than its copy is lost with it: a landed change stays landed, an open
  one is reviewed again. After a restore a reconcile pass runs before anything lands:
  `main` is set to the second host's; every `refs/landing/*` there that `main` lacks is
  taken up (below); every landing the hub recorded has its commit in Git; a pull request the database shows open whose head is in `main` is closed as
  landed; a pull request or issue the hub's records name and the database lacks is
  listed for the controller; `public` and the release record are set from GitHub's
  `main` when GitHub is ahead. A restore drill covering these states, with the hub's
  store lost as well, passes before a repository's first landing on the forge (§12.8).
  A staged merge that `main` lacks was never acknowledged. When the restored stores
  still name its pull request, that pull request is open and goes through the gate
  again. When neither names it (both were made after the last copies), the pass takes
  the merge's second parent, which is the change's head, pushes it to the forge as
  `recovered/<change>`, opens a pull request marked recovered and lists it for the
  controller; it is reviewed again. A staged ref is deleted only when its change has
  landed or closed.
  Numbers are not reused. Before the pass opens anything, the provider is asked that
  no issue or pull-request number be issued at or below the highest one named by the
  hub's records, the task trees or the staged refs. A provider that cannot ensure it
  returns `cannot satisfy` and the pass stops for the controller.
- **FORGE-4 — Identities and custody** (*proposed*). Forge users: one per bridge host,
  one each for the coordinator, the lander and the release service, and the owner as
  administrator; a seat is named in the text as now. API limits are off for them.
  Branch protection lets only the lander's user move `main`, so the owner's merge token
  and the code-owner approval leave the landing path.

  | Token | Held by | Can |
  | --- | --- | --- |
  | bridge host | that host's bridge, as §11 places the GitHub credential (hgl-ai#755, decisions A and C) | push task branches; open and comment on pull requests and issues. Never `main` |
  | coordinator | the coordinator's user on the hub | read; for intake (FORGE-11) create issues, push `intake/*` branches and open their pull requests |
  | §11's services that write for the controller, triage and the architect | each its own user on the hub | the catalogue's operations for those roles. Never `main` |
  | builder | each builder | read |
  | lander, release | their own users on the hub, as the lander's is today, with the gate's configuration owned by root as now | move `main`; write `public` and release refs |
  | release App's private key (FORGE-10) | the release service's user, alone | push a candidate and move GitHub's `main` on a repository released back |
  | fleet App's private key | a token service under its own user on the hub | mint installation tokens narrowed to one caller's repositories and permissions: the coordinator (read checks and outside items, reply, start a workflow), the train runner (batch and `pins sync` on a repository GitHub serves), a bridge host (a repository GitHub serves, as §11 places it). No ruleset admits this App |

  The coordinator, the train runner and the bridges never hold an App's key. A
  narrowed installation token is taken to keep its App's ruleset bypass (§12.11), so
  the App that may move a public `main` is a separate one and only the release
  service can mint for it.

  A repository is cut over only after §11's step in which the bridge carries every
  write for the seats that work on it (ACCESS-10); no turn is given a forge token. The
  bridge admits a write by the turn it started and the task record of ACCESS-19, so a
  seat whose task was reassigned loses the write at once; the forge sees only the host.
  Until turns are confined (hgl-ai#755, decision C, step 2) a turn on a shared
  unconfined login can read its bridge's token. That is detected by the canary, not
  prevented, exactly as §11 states for GitHub; such a token cannot land or release.
- **FORGE-5 — The gate on the forge** (*proposed*). The gate reads the same facts
  through the port whichever provider answers: the pull request and its head, the tier
  evidence, owner questions and unresolved findings. Builder verdicts are also posted
  as commit statuses.
  - Findings. The port's entry is the owner's: "the unresolved review findings on this
    PR at this head". A finding opened by the owner, a reviewer or the controller
    blocks a landing while it is unresolved, as now. A receipt closes nothing by
    itself. `thread resolve` is a port write, allowed above the port to the finding's
    opener, the owner or the controller, and it replies on the thread. At landing the
    answer is read from the forge at that moment, not from the mirror; an answer the
    provider cannot make complete is an error and refuses the landing. How resolution
    is stored is the provider's: GitHub's own flag, as today; for Forgejo, whose API
    for it is not verified (§12.11), a provider record keyed by the thread's first
    comment, opened when first seen and closed only by `thread resolve`.
  - Hosted checks. Under FORGE-9 they run on a release, not on a pull request. This
    changes ROLE-20 for a repository that requires them, so each repository's cut-over
    needs a coverage table: every check its gate requires today mapped to a builder
    verdict, or to a policy change the owner approved for it (*agreed*, §12.10 H). Paths
    that skip every local verdict today (BUILD-15, a docs-only change) get a local
    step. A repository without that table is not cut over (§12.8).
- **FORGE-6 — A release back** (*agreed* in what it carries; the construction is
  *proposed*). Each fleet repository has a branch `public` on the forge that equals the
  last release GitHub's `main` was confirmed to hold; it moves only after GitHub's has.
  A release back makes one commit on top of it whose tree is exactly the tree of the
  fork's `main` at the released commit:

  | History | Parents of the release commit | GitHub then shows |
  | --- | --- | --- |
  | full | the last release commit, and the fork's `main` | every fork commit, reachable through the second parent; one commit per release on the first-parent line |
  | squash | the last release commit | one commit |

  The commit is made directly from the tree, not by a merge, so it cannot conflict and
  the two modes can alternate. A full release after a squash also carries the commits
  the squash left out. `public` is written by nothing else.
- **FORGE-16 — The changelog** (*proposed*). Every release commit names the fork commit
  it released in a `Fork-Commit` trailer. M-prev, the fork commit of the last confirmed
  release, is read from the trailer of GitHub's `main`; the release record holds a copy
  that must agree. So a hub restored from an older copy still finds the predecessor of
  a squash made since. The first release after a cut-over finds no trailer: the tip
  of GitHub's `main` must then be the import commit that the cut-over recorded
  (§12.8, step 3), which the fork's `main` contains, and M-prev is that commit. Any
  other tip with no trailer, one the fork happens to contain included, is an alert
  and nothing is released. The release commit's message lists each change
  between M-prev and M: the first-parent merges of the fork's `main` in that range,
  after checking that M-prev is an ancestor of M. Walking from the last release commit
  instead would list a squashed release's changes twice. Each change is joined to its
  forge pull request for the title and author seats, and to the intake record
  (FORGE-11) for the public issue it closes, as a `Fixes` line with the public number.
  `landed.log` is not the source: it is bounded and holds no titles. The list is stored
  with the release record as its manifest. Text that would make GitHub skip a workflow
  (`[skip ci]` and its variants, a `skip-checks` trailer) is removed from titles.
- **FORGE-7 — When** (*agreed*, §12.10 B and C). A release back runs for every
  version tag (§8), daily by a hub timer (§10) when `main` has moved, and on the owner's
  command. The history is `full` unless the owner chooses `squash` for that release, by
  the command's option or in the console. The choice is recorded with the release.
  The daily run needs §10's timer service (hgl-ai#742, not implemented); until it
  exists a release back runs for a version tag and on command.
- **FORGE-17 — A version release is bound to its commit** (*proposed*). The request for
  a version release carries the version, the exact commit M the version change landed
  as (§8), and M's tree. It releases M, not the newest `main`, and no other release
  back passes an M that is landed and not yet released. The tag is made on the release
  commit R, whose tree is checked equal to M's. `HGL_BUILD/bump.<repo>` records M and R;
  tag creation, confirmation, the workflow watch and asset verification of §8 use R
  where they use the merge commit today. The tag push stays the owner's authorised
  step of §8; the release identity cannot create a tag (FORGE-10).
  A version whose candidate cannot pass is superseded, by the owner alone:
  `hgl-ai gh release supersede REPO VERSION` records it as never published and lifts
  the bar on M. Nothing is tagged for it. The fix and the next version land on the
  fork and release as usual; the superseded number is not used again.
- **FORGE-8 — Pins must resolve in public** (*proposed*). A release is refused when its
  tree pins a commit of another fleet repository that is not reachable from that
  repository's last confirmed release on GitHub. Releases therefore run in pin order, and a repository
  that another pins by commit (hgl_spec, hgl_core, hgl-compiler today) cannot be
  squashed while the pin names a fork commit. This is the cost of a squash.
  It is enforced on the pinned side too, since a repository with no pins of its own
  passes the first check. A squash of a repository is refused while the fork `main`
  of any fleet repository pins one of its commits that its confirmed release on
  GitHub does not reach. Every fleet repository's pins are read through the port; an
  incomplete read refuses. A pin made later to a commit that a squash left out is
  refused by the first check until the pinned repository releases with full history,
  which carries those commits (FORGE-6).
- **FORGE-9 — Checked before it is public** (*proposed*). Each attempt pushes its
  release commit R to GitHub as a new branch `release/candidate-<attempt>`, never a
  reused one. R's message carries the attempt's id as a trailer, so no two attempts
  share a commit. `[forge.release.<repo>] checks` names each required job by workflow
  file and job. A result counts only when it comes from that workflow, in a run
  started by the push to this attempt's branch, at R. The same commit on another ref,
  or a job of the same name in another workflow, is refused. A required job that has
  no such run 30 min after the push, was skipped or failed ends the attempt as failed:
  `main` is not moved, one alert is raised, and the fix lands on the fork. After 3
  failed attempts in a day the repository's releases hold for the controller.
  Publishing workflows listen to tags only, so a candidate publishes nothing. Hosted
  checks thus gate a release; builders gate each pull request (FORGE-5).
- **FORGE-10 — GitHub's refs are closed** (*proposed*; the identity is *agreed*,
  §12.10 E: a GitHub App). On a repository that is released back, nothing is merged on
  GitHub. A repository the GitHub provider serves (the tap, FORGE-12) lands on GitHub
  as today and has none of these rulesets. A GitHub ruleset has one target and one
  bypass list, so each released repository gets four:

  | Ruleset | Target | Refs | Rules | Bypass |
  | --- | --- | --- | --- | --- |
  | branch integrity | branch | `main`, release branches | deletion, non-fast-forward | none |
  | branch writer | branch | `main`, release branches, `release/candidate-*` | creation, update, deletion | the release identity (the release App) |
  | tag integrity | tag | all tags | update, deletion | none |
  | tag writer | tag | all tags | creation | the owner (the repository's admin role) |

  Only the release identity can create, move or delete a candidate branch, so §12.6's
  cleanup works and no other writer can remove one. Nobody can delete or force `main`,
  because the integrity ruleset has no bypass.

  The release identity therefore cannot force `main`, move a tag or make one.

  | App, each owned by the owner | Does | Key held by |
  | --- | --- | --- |
  | release App: contents write, the branch writer's only bypass | pushes candidates, moves `main` | the release service alone (FORGE-4) |
  | fleet App: in no bypass list | reads check runs and outside items, replies, starts a workflow, serves a repository the GitHub provider serves | the token service (FORGE-4) |

  Its pushes start workflows (documented for an App's token). GitHub can suspend an
  App; FORGE-13 says what that stops. A deploy key was the alternative and is not
  used: a ruleset admits deploy keys as a class, not one key, and that its pushes
  start workflows is not documented. `doctor` under the owner's sign-in fails unless
  the branch writer's bypass list is exactly the release App. Slice 4 tests the fleet
  App's token, and a second writer, being refused on each closed ref.
- **FORGE-11 — What stays live on GitHub** (*agreed*, §12.10 D, and the owner's
  approval per head, q-8b8ed2f8; the mechanics are *proposed*).

  | Item | State |
  | --- | --- |
  | Code, tags, GitHub Releases, links from PyPI and Homebrew | live; as fresh as the last release back, and the README says so |
  | Issues from outside | open. The coordinator takes each into the forge with its origin; the release that fixes it closes it |
  | Pull requests from outside | open. Once approved (below), its commits are replayed onto the fork's `main` as a forge pull request, with their authors, and go through the ordinary review and train. The public one is closed with a reply naming the release |
  | Actions | on `release/candidate-*`, `main` and tags |
  | The fleet's own issues and pull requests | on the forge only. Existing ones are migrated and then left read-only on GitHub |

  Intake is one write per outside item, made once. The coordinator stores an intake
  record keyed by the origin (`gh:<repo>#<n>`), then creates the forge issue, or the
  branch and pull request, with the origin as a marker in its body, reads it back,
  checks the marker, and stores the forge number in the record. A restart with the
  record unfinished looks the marker up on the forge before creating anything. The
  reply on GitHub is sent only after the number is stored. Its marker is the origin
  and the reply's kind (taken in, released, declined), not the forge number, so one
  logical reply has one key whatever it names. Before posting, and on any retry, the
  App's comments on the item are read for that marker, and one found is recorded
  instead of posted again.
  A request can still be in flight when a restart reads no marker, and then two
  arrive. A marked write is therefore reconciled, not assumed single.
  - The send is stored as unsettled, with the time of each request, before the
    request. A retry first waits out the request's time limit.
  - A send is settled only by a scan of its marker that is complete and that began
    later than the last request's time plus that limit. The scan keeps the oldest,
    removes the others and records the kept one. An incomplete scan settles nothing.
    Unsettled has no age limit: a coordinator down for two days still reconciles on
    its next pass.
  - Settling ends the retries, not the cleaning. GitHub promises no bound between a
    request and its write becoming visible, so the original can appear after a
    complete scan. While the item is open, every pass that reads it applies the same
    rule to its marker again: keep the oldest, remove the others, correct the record
    and the reply. When the item closes, the record stores one final scan as owed,
    due a day after the close. It stays owed, with no age limit, until a complete
    scan that began at or after that time has run; a coordinator down across the
    day runs it on its next pass. A twin that appears after the final scan is left;
    nothing here can promise more.
  - The forge issue or pull request made at intake is settled first, the same way: a
    later twin is closed naming the kept one, and the record takes the kept number.
    Then the reply: when the kept reply names another number than the record now
    holds, it is edited to name the record's. The contributor is never left with a
    reply that points at a closed twin.
  - The replies of §12.6 are settled the same way.
  The guarantee is one open item and one reply naming it after a complete scan of
  that item made once the last write is visible, the final scan at the latest. It
  is not one request.

  Outside code runs on no builder and becomes no forge branch until the owner
  approves it at an exact head. Builders are not sandboxed from the private network.
  Intake first makes a forge issue with the origin, the author, the head and the
  changed paths, and asks the owner once per head (`hgl-ai ask`). The approval is
  stored as the origin and that head. Only then are the commits from the merge base
  to that head replayed onto the fork's `main` as the branch `intake/gh/<repo>/<n>`.
  The record's key (`gh:<repo>#<n>`) is not a legal ref. The repository must be a
  configured one and the number decimal, and the name is checked as Git checks a ref
  before the branch is made.
  - A replay that conflicts makes no pull request. The intake issue is marked for
    assignment; a seat's resolution is fleet work on that branch, reviewed as any.
  - A new head on the public pull request is unapproved. Nothing of it is fetched
    into a tree or built. The forge pull request stays at the approved head and its
    issue shows the newer one. A fresh approval replays the new head onto the same
    branch, which voids every verdict as any new commit does.
  - A public pull request that is closed closes the intake issue; the controller
    decides the forge pull request.
  Outside text is untrusted (PC-4, PC-12) and is never read as a Ready or another
  decision. Replies (taken in, released, declined) come from the fleet App (FORGE-10),
  a few a day. Fork commit messages name a fork change in a form GitHub
  does not link (`<repo>!<n>`), since a bare `#<n>` would point at an unrelated public
  item once the two sequences part; only a release commit's `Fixes` lines use public
  numbers.
- **FORGE-12 — Publishing** (*proposed*). The version change lands on the fork as §8
  says and is released by FORGE-17. The tag-triggered workflows, PyPI trusted
  publishing and GitHub Releases run as they do now, on the release commit. One tag
  is pushed at a time and its run is confirmed before the release is recorded as
  published. Publication of a tag is made safe to repeat, not exactly once:
  - Before the tag is pushed, the release record stores a publication intent: the tag,
    R and an id.
  - The release workflow's concurrency group is the tag alone, without the event name
    and without cancelling, so a run started by the push and one started by hand for
    the same tag never overlap.
  - The archives are built once per tag, and a run decides that from GitHub alone,
    since it cannot read the hub. Every run, by push or by hand, first asks GitHub
    about its tag and R. When the release is published and its assets match their
    sidecars, building and publishing are skipped as done; the tap step below still
    runs. Otherwise it lists this
    workflow's earlier runs on the tag's ref at R; the earliest whose build job
    succeeded and whose artifacts remain is the build run. The run takes the
    archives, the sidecars and the formula from that run's artifacts and builds
    nothing: a second build of one tag can give another digest. It builds only when
    there is no build run and the draft holds no asset. With assets and no build run
    it fails, and the owner decides whether to discard the draft. The concurrency
    group makes every earlier run finished when this is asked, so two starts queued
    before either is visible, with no id recorded anywhere, still build once. The
    publication intent keeps the build run's id as a copy; no run depends on it.
  - Its publishing jobs keep what `ci/publish-release.sh` does today, in this order:
    first a preflight that changes nothing classes every asset already in the draft,
    archive or sidecar, as matching the originals, conflicting, or an empty starter
    left by a failed upload. One conflict fails the run with an alert, and the draft,
    starters included, is as it was. Only when every uploaded asset has passed are
    starters deleted and replaced and the missing ones added. A draft holding part of
    the assets is therefore finished by the next run or a re-run of the job.
  - A tag at R with no run cannot be pushed again. The workflow gains a manual start
    on the tag's ref, whose jobs run as for a push. It carries the intent's id and R
    and refuses a tag whose commit is not that R. Before a dispatch, and on every
    recovery, the runs of that workflow
    on the tag's ref at R are listed for 10 min; any found, by push or by hand, is
    adopted. A dispatch whose answer was lost may thus be sent twice or have started
    unseen; the second run adopts the first's build, or finds the release published
    and goes on to the tap step.
  - A run skips only work that is finished. The tap pull request is a separate job
    after publication, so a run can stop between the two. Every run therefore ends
    with the tap step: it renders the formula from the tagged template and the
    published assets' digests, looks for the tap pull request for this tag, open or
    merged, and opens it when there is none. One found is valid in either of the
    two states §8's flow gives it: its formula is exactly the rendered one; or it is
    the rendered one plus the bottle stanza that the bottle run added to the same
    pull request, where the formula commit is unchanged, removing the stanza gives
    the rendered formula exactly, and the stanza's digests verify as `tap release`
    verifies them. Any other content fails the run with an alert.
  - Proof of publication is a successful run at R on the tag's ref, the asset
    digests of §8 and, for a repository with a formula, that tap pull request.
  The tap is a repository the GitHub provider serves (FORGE-2). It is not released
  back and its flow in §8 is unchanged: the formula pull request, the bottle run at
  the tap's commit, the landing by the GitHub provider's merge. The GitHub provider
  therefore keeps its landing writer and its budget (ACCESS-8), for the tap and for
  any fleet configured to GitHub; slice 9 retires neither. Only the identity
  changes. The provider's calls use the fleet App's narrowed tokens in place of the
  bot's. A seat's change to the tap goes through its bridge with a token for the tap
  alone (FORGE-4). The release workflow's static `TAP_TOKEN` becomes a token minted
  in the workflow by an App installed on the tap alone, whose key is an Actions
  secret of the releasing repository.
- **FORGE-13 — No outside identity can stop the fleet** (*proposed*).

  | Lost | Stops | Keeps working |
  | --- | --- | --- |
  | The release App, or GitHub itself | releases back, hosted checks, publishing | assignment, review, builds, landing |
  | The owner's GitHub account | the same, and the public repositories | the same |
  | The fleet App | reading checks and outside items, so releases back and intake; replies; the tap | assignment, review, builds, landing on the forge |
  | The forge host | landing, until the restore and reconcile of FORGE-15 | the public repositories; receipts and verdicts on the hub |

- **FORGE-14 — The owner's view** (*proposed*). The console keeps its pages and links
  each change to its forge page. The forge signs people in through the console as its
  OpenID provider, so the owner signs in once. A trusted sign-in header from a proxy
  is not used: any local process that can reach the forge's port could forge it. Each
  console identity has a sign-in that is not GitHub's; `doctor` fails when one has none.
- **FORGE-18 — A fleet repository is fetched from its provider** (*proposed*). Tracked
  submodule and pin URLs stay the public GitHub ones. For each repository the forge
  serves, bridges and builders rewrite that repository's URL to the forge
  (`url.<forge repository>.insteadOf`), because a fork change may pin a fork commit
  that is not public yet, and so that a build does not need GitHub. The rules are
  generated from configuration, one per repository and none for the owner as a
  whole: a repository GitHub serves, the tap or one not yet cut over, keeps its URL.
  `insteadOf` matches by prefix and the longest match wins, so a repository GitHub
  serves gets a rule to itself, and `hgraph`'s rule cannot take `hgraph_spec`. The
  bridge fills a task tree's submodules when it makes the tree (`crates/tree`), with
  its host's credential; a turn under `deny` holds none and fetches nothing.
- **FORGE-19 — The provider owns its address and credential delivery on each host**
  (*proposed*; found on 2026-12-03, operator's note 17913). On macOS the seat sandbox
  could not read the token file or the Git include first provisioned, and could not
  reach the forge's first port. Nothing above the port knows where a credential
  lives or which address serves a host. A provider's install step sets, per host and
  platform, an address the sandbox policy admits and the delivery of the credential
  to the process that uses it: the bridge under ACCESS-10, never a turn. `doctor`
  runs the provider's probe, one fetch of a fleet repository and one port read, in
  each context that consumes the provider on that host, as its configuration says:
  - the bridge, always;
  - the seat sandbox, only while the host is in the interim mode in which a turn
    fetches (§12.12). There a failing fetch fails `doctor`.
  After cut-over a confined turn has no route to the forge and no credential
  (FORGE-18), and that is healthy: `doctor` passes when the bridge's probe passes,
  and fails when the turn can read the credential (FORGE-4). A skill or a prompt
  names no address and no credential path.

### 12.6 The release-back flow

The release record `HGL_BUILD/release-back.<repo>` has no age limit. P is the last
confirmed release, M the fork commit to release, R the release commit.

1. Take the per-repository release lease. Read P and M-prev from the record and check that
   GitHub's `main` is P. Choose M (FORGE-17 for a version; else the fork's `main`).
2. Check FORGE-8. Build the manifest (FORGE-16).
3. Store the attempt: its id, P, M, M's tree, the history, the tag if any.
4. Make R (tree of M; parents by the history; the attempt's id and M in its message) and
   store it in the attempt. Keep it on the forge under `refs/release/<attempt>`;
   `public` does not move.
5. Push R to GitHub as `release/candidate-<attempt>`; judge its checks (FORGE-9).
6. Store `promoting`, then update GitHub's `main` from P to R, refused unless it is P.
7. Read GitHub's `main`. When it is R, store `confirmed` with M as the new M-prev,
   then do each owed step and
   store it when done: move `public` to R; hand the tag to FORGE-12 and FORGE-17;
   delete the candidate branch; post each reply. A reply is looked up by its marker
   before it is posted, so one already there is recorded and not repeated; a twin
   from a request still in flight is removed by FORGE-11's reconciliation.

Recovery reads the stored attempt and GitHub's `main` (PC-10):

| GitHub's `main` | Attempt | Then |
| --- | --- | --- |
| P | before `promoting` | continue from the stored step; a failed attempt is closed, its candidate deleted, and the next attempt starts at step 1 with a new R on P |
| P | `promoting` | the update did not arrive: send the same conditional update again |
| R | `promoting` | it arrived: store `confirmed` and go on |
| R | `confirmed` | do the steps of 7 not yet stored, each once |
| anything else | any | alert; nothing is pushed or forced |

### 12.7 Effect on §11

| §11 | Under this section |
| --- | --- |
| The rule, the catalogue, task authority, `deny`, the canary, markers | unchanged; "GitHub" reads "the repository's provider" |
| ACCESS-10, the bridge carries every write | unchanged, and a condition of each cut-over; the bridge's credential is its host's for that provider (FORGE-4) |
| ACCESS-6 and 7, the mirror and its freshness | kept, and filled through the port; how a provider keeps it fresh (polling, webhooks) is its own |
| ACCESS-8, the budget; ACCESS-18, the call ledger | inside the GitHub provider and kept with it (FORGE-2, FORGE-12); the Forgejo provider has no allowance to protect |

Slices of hgl-ai#755 go ahead when written against FORGE-2's port. Slices that only
serve GitHub's limits (budget, stretched passes, the ledger) are the GitHub provider's
and come after the Forgejo work.

### 12.8 Migration

Each slice leaves `main` landing. Until slice 5 the interim wiring of §12.12 carries
the fleet's work. Issues are hgl-ai's.

| # | Slice | Issues | Result | Size |
| --- | --- | --- | --- | --- |
| 0 | Export: mirror clones, and every issue, pull request, comment and review of each repository, read with the bot's token | #824 | done; the archive is also the import source (§12.12) | S |
| 1 | The forge (FORGE-3, 4, 15, 19): 1a install profile, users, protection, `doctor`; 1b backup, reconcile pass, restore drill; 1c the import check and the API points of §12.11; 1d live checks of the release App and the rulesets | #825 to #828 | a forge restored once from its backup; FORGE-10 proven on a scratch repository | M |
| 2 | The port (FORGE-2), each entry a result: 2a gate and landing; 2b coordinator, train and batch reads; 2c writes. Today's code becomes the GitHub provider, behaviour unchanged; the conformance suite starts here | #829 to #831 | providers can differ per repository | M |
| 3 | The Forgejo provider, passing the same suite: 3a reads; 3b writes and finding records (FORGE-5); 3c landing, verdicts as statuses | #832 to #834 | hgl-ai can run on the forge in a test fleet | L |
| 4 | The release back (FORGE-6 to 10, 16, 17, §12.6): 4a the release commit and record; 4b candidate checks, promotion, recovery; 4c the owner's choices, the timer, publishing on the release commit | #835 to #837 | a release reaches a test repository on GitHub | M |
| 5 | Cut hgl-ai over by the steps below and retire the interim wiring of §12.12. GitHub is not retired: it stays a provider. Needs slices 1 to 4, hgl-ai's coverage table (FORGE-5), §11's ACCESS-10 for its seats and hgl-ai#839's keys | #838 | hgl-ai lands through its configured provider with no GitHub call | M |
| 6 | Publishing on the release commit (FORGE-12, 17); the owner's view (FORGE-14) | | a version of hgl-ai released from the fork | M |
| 7 | Outside intake, approval and replies (FORGE-11) | | public issues and pull requests flow | M |
| 8 | The other repositories in pin order, hgraph last. The tap stays served by GitHub (FORGE-12) | | every other repository on the forge | M |
| 9 | Retire the bot account's credential: the GitHub provider's identity is the fleet App, and the workflow's `TAP_TOKEN` is replaced (FORGE-12). Sweep PROTO-1, the install documents and the controller runbook's `GitHub access:` block. The GitHub provider, its merge helper, its budget and its tests stay | | | S |

Slices 2 and 4 do not depend on slice 1 and can start at once. In slice 4 only the
daily timer needs §10's service (hgl-ai#742, not implemented). Slice 7 must land before
hgraph is cut over, since hgraph has outside contributors.

The records of every repository moved to the forge on 2026-12-03, ahead of this order
(§12.12), and the interim lander has landed there since (hgl-ai#811 first). So the
forge's `main` is already ahead of GitHub's and the forge's writer is the active one.
For these repositories step 3 below is done from slice 0's archive, and steps 1, 2
and 4 remain. Step 2 fences both writers: GitHub's `main` is closed, and the
operator's merges stop before the provider's lander is admitted, so two landers never
hold the forge's `main` together.

Those repositories skipped step 3, so nothing stored their import commit. A release
back and a going back each begin, under the release lease, by making sure of it:

- The source is `refs/heads/main` of the repository's mirror in slice 0's archive
  (hgl-ai#824), which was verified against GitHub at the import. Never GitHub's
  `main` of today, and never the fork's.
- Record empty: the fork's `main` must contain that commit, however far the fork has
  advanced. It is then stored with a create-only write, so a restart or a second
  process stores it once and reads the same value.
- Record already holding one: it must equal the archive's. A difference stops the
  operation with an alert; nothing is overwritten.
- No archived ref, or one the fork does not contain: stop with an alert.

Only then is a trailerless GitHub `main` judged (FORGE-16, and step 3 of going back).

A repository's cut-over, in order:

1. Its coverage table is agreed and the restore drill has passed. With GitHub
   unreachable, a passing change lands on the rehearsal copy and a failing one does not.
2. Fence the old writer: its train is stopped, the owner's interim script is retired
   for it, and FORGE-10's ruleset closes GitHub's `main`. Nothing can land on GitHub
   from here.
3. Final import, by Forgejo's importer where it can read every item, else from an
   archive taken as slice 0's was and loaded with GitHub unreachable, so a throttled
   or revoked token does not stop it. Reconcile: the forge's `main` is GitHub's commit,
   which is stored in the release record as the import commit;
   every open pull
   request has GitHub's head; task records and trees point at the forge. Receipts and
   verdicts are keyed by commit and stay valid.
4. Switch the repository's provider in configuration. The first landing on the forge
   follows.

Going back to GitHub as the landing provider is decided by what GitHub's `main` has
released, never by the step reached. A release commit is not an ancestor of the
fork's `main` (FORGE-6), so the two tips are not compared as commits.

1. Fence the active writer on the forge: protection admits nobody, interim lander
   included.
2. Take the repository's release lease and finish any attempt the record holds open,
   by §12.6's recovery table: a `promoting` attempt is sent again or confirmed, and a
   `confirmed` one has its owed steps done, `public` included. An attempt that
   cannot be finished stops here. Then, still under the lease, read F, the forge's
   `main`; G, GitHub's `main`; and the release record.
3. Find M-G, the fork commit that G released, as FORGE-16 does:
   - G has no `Fork-Commit` trailer: G must be the import commit stored in the
     release record, with no confirmed release recorded and `public` at it. M-G is
     G. Containment in F is not enough: a later fork commit copied to GitHub would
     pass it.
   - G has the trailer: G must be the record's confirmed R and equal `public`; M-G
     is its trailer, must be the record's M and must be F or an ancestor of F; G's
     tree must equal M-G's.
   - Anything else is an alert, and nothing is reopened.
4. GitHub is complete when M-G is F and F is reachable from G: G is F itself, or G
   is a full-history release of F. Then reopen GitHub's `main` and switch the
   provider. Landings on GitHub continue from G.
5. Otherwise something is outstanding: the changes between M-G and F, or the
   commits a squash left out. A release back at F with full history is confirmed
   first (§12.6), and step 2 is read again. For going back a squash is refused,
   since GitHub then becomes the only line; a full release at an F already released
   by a squash is allowed and has the same tree. Until it is confirmed GitHub's
   `main` stays closed. Before slice 4 exists there is no going back for a
   repository with anything outstanding.

No state has both a GitHub writer and a forge writer admitted.

### 12.9 Tests

Unit tests use a scripted provider and scripted time; Git cases run against local
bare repositories; a real Forgejo and a real GitHub push sit in the path-gated
integration tier (hgl-ai#305).

| Rule | Test |
| --- | --- |
| FORGE-2 | the conformance suite: every port entry's contract, run against both providers over scripted transports, and in the integration tier against a real Forgejo and a GitHub scratch repository; a list cut short mid-page is an error from each provider, never part of an answer; an entry a provider cannot meet returns `cannot satisfy`, and the caller refuses and alerts once; a test asserts that no caller outside a provider builds a request, names a transport or branches on the provider's kind; in one fleet, a repository configured to each provider is served by its own; the GitHub provider's existing tests pass unchanged in meaning; no literal service, host or owner outside configuration and fixtures (hgl-ai#839's guard) |
| FORGE-5 | a landing at a head that moved is refused (PC-1); a user other than the lander's cannot move `main` (integration); a thread the owner opens after a clean receipt at the same head blocks the landing, also with the mirror held behind so that no record of it exists yet, and a thread list cut short refuses it; a second reviewer's clean receipt does not close it, and `thread resolve` by another seat is refused; an open owner question blocks as now; a docs-only change is judged by its local step |
| FORGE-4 | two seats on one bridge: each writes only its own task's branch; a reassigned seat's next push is refused by the bridge; a bridge host's token cannot move `main` or a release ref (integration); on a confined host the turn cannot read the token; a token minted for the coordinator or for a bridge cannot update `main` or a candidate branch of a released repository (integration); the coordinator's user cannot read either App's key |
| FORGE-15 | the drill, with the hub's store lost as well: a host lost after the second host has the merge and before the forge's `main` moved, and one lost after `main` moved and before the acknowledgement, each end with the change landed once; a pull request and receipt made after both copies, its merge staged, then the host lost: the pass finds the staged ref, opens a recovered pull request at the change's head and lands nothing unreviewed; a landing after the dump, a pull request merged after the dump, an issue made after the dump, and a GitHub release newer than the dump are each reconciled as the rule says; nothing lands before the pass ends; after a restore that lost the newest issue, the next number issued is above every number the hub's records, trees and staged refs name, and a provider that cannot ensure it stops the pass |
| FORGE-6 | full, squash, full again: each release commit's tree equals the fork's; after the third every fork commit is reachable from `public`; a fork change that would conflict in a merge still releases |
| FORGE-8 | a pin to a commit that is not public refuses the release; releasing in pin order, a squash of hgl_spec, whose tree has no pins, is refused while hgl-compiler's fork `main` pins an hgl_spec commit that is not public, and allowed once every pin is public; an incomplete read of the pins refuses; a pin to a commit an earlier squash left out refuses the pinning repository's release until a full release of the pinned one |
| FORGE-9 | a failed, a skipped and an absent required job each leave GitHub's `main` unmoved and alert once; two attempts with the same parents, tree and manifest have different commits; a green run at R from another ref, and a same-named job of another workflow, do not release; a title containing `[skip ci]` still gets its run; the fourth attempt in a day waits |
| FORGE-16 | a squash release after `landed.log` has rolled over lists every change with its title and the right public issue numbers; squash, then another release: no change, `Fixes` line or reply of the first is repeated; a squash released after the hub's last copy, then the hub restored: M-prev comes from the trailer on GitHub's `main` and the next release lists nothing twice; a record that disagrees with the trailer alerts; the first release after a cut-over, from the recorded import commit with no trailer, lists exactly the changes landed on the forge; a trailerless tip that is a later fork commit, not the recorded import commit, alerts and releases nothing; a repository imported before the cut-over order, its record empty and its fork advanced: the first release stores the archived `refs/heads/main` as the import commit and accepts a GitHub `main` at that commit, and alerts on any other trailerless tip; stopped between reading the archive and the write, and two processes at once, the value is stored once; a stored value that differs from the archive's stops the release and overwrites nothing; an archive without the ref stops it; a later tip with no trailer that the fork does not contain alerts and releases nothing |
| FORGE-17 | a change lands after the version change and before its release, in both histories: the tag's tree is the version commit's, and the runs and assets are verified at the release commit; a daily release does not pass the unreleased version commit; a version whose check fails every time is superseded by the owner, a seat's request to supersede is refused, the next version releases and the first is never tagged |
| FORGE-12 | a tag at R with no run: the dispatch publishes; a dispatch whose request was lost and one whose answer was lost, each with the run invisible at first, end with one set of assets and no failed release; a run by push and one by hand for one tag do not overlap; a draft holding only the first archive is finished by the next run and by a re-run of the failed job; a draft with a conflicting digest fails, alerts and is unchanged; a dispatch for a tag whose commit is not R publishes nothing; a draft holding only the first archive, resumed by a manual start: the originals of the recorded build run are used and the digests match; with that run's artifacts gone and the draft not empty, the run fails and builds nothing; a draft with a conflicting sidecar and a missing archive fails before the archive is uploaded; a draft with a starter and a conflicting sidecar: the preflight fails and both assets are untouched; two manual starts queued before either run is visible, with no build run recorded: the second adopts the first's build and the release has one set of assets with matching digests; a run on a published release ends green and changes nothing in the release; the tap's formula pull request, bottle run and landing pass on the GitHub provider with the bot's token absent, and `TAP_TOKEN` is not read; a run stopped after publication and before the tap job, then started by hand: the release is untouched and the tap pull request is opened once with the verified formula; with that pull request present, open or merged, a further run opens none; a run after the bottle run pushed its verified stanza to the open pull request, and again after that pull request merged, ends green, opens none and alerts nothing; a stanza whose digests do not verify, a changed formula commit, and any other difference each fail and alert |
| FORGE-10 | the four rulesets as installed (integration): a second writer and the fleet App's token cannot create, update or delete `main`, a tag or `release/candidate-*`; the release App deletes its candidate and cannot force or delete `main`, or move or create a tag; a bypass list that is not exactly the release App fails `doctor` |
| FORGE-18 | a build of a change that pins a fork commit absent from GitHub passes, and passes with GitHub unreachable; with hgraph served by the forge and hgraph_spec and the tap by GitHub, each is fetched from its own provider; a tree made for a `deny` turn has its submodules filled and the turn holds no credential |
| FORGE-19 | in the interim mode, `doctor` fails on a host whose seat sandbox cannot fetch; after cut-over, a host whose turn has no route and no credential and whose bridge's probe passes is healthy, and one whose turn can read the credential fails; in both modes a bridge that cannot read the credential fails (integration, per platform); a test asserts that no skill or prompt names a forge address or a credential path |
| FORGE-14 | a request to the forge with a forged sign-in header from a local process is not signed in |
| §12.6 | stopped after each step, a restart finishes once (PC-10); two releases race for one lease (PC-11); a failed candidate, then a corrected one on the same P, releases; stopped in `promoting` with the update lost, the restart sends it again and it lands; stopped in `promoting` with the update arrived, the restart sends nothing; stopped after `confirmed` and after each owed step, the rest are done once and a reply already posted is not repeated; a GitHub `main` that is neither P nor R is not forced; `public` never names a commit GitHub's `main` lacks |
| FORGE-11 | an outside comment starting `Ready:` decides nothing; a secret in outside text is masked (PC-4); a standalone outside issue is taken in as one forge issue whose marker and stored number agree; stopped after the forge issue was made and before its number was stored, the restart makes no second issue and sends one reply; two rounds race one outside issue (PC-11); the taken-in reply (PC-10): stopped before the request reached GitHub, and stopped after it was posted with the answer lost, each end with one reply naming the stored forge number; the first request held until after the recovery read: both replies arrive, the next pass deletes the newer and the record names the older; the same with the coordinator down from just after the retry for two days of scripted time, and with the first scan cut short: the send stays unsettled and the next complete pass leaves one reply, for the taken-in reply and for a release reply of §12.6; the first create of the forge issue held until after the recovery read, so the retry's issue is acknowledged and named in the reply while the older one commits: the pass ends with one open issue and one public reply naming that issue; a late original: request at 0 with a limit of 10, retry at 11 visible at 12, a complete scan at 22 that settles, the original visible at 30: the next pass that reads the item leaves one reply, for both reply kinds and for the forge issue, and no further request is sent after settling; the post-close boundary: settled at 22, the item closed at 25, the original visible at 30, the coordinator down from 26 for two days: the owed final scan runs on the first pass back and leaves one, for the forge issue, the taken-in reply and a release reply; a final scan cut short stays owed; an original that appears after the final scan is left and nothing claims otherwise; an approved outside pull request `gh:<repo>#17` gets the branch `intake/gh/<repo>/17`, which Git accepts as a ref, and an origin outside the configured repositories makes none; an outside pull request that is not approved makes no branch and starts no build; approved at one head and then pushed, nothing of the new head is built until it is approved, and its approval voids the verdicts; a replay that conflicts makes no pull request and marks the issue |
| FORGE-13 | with every GitHub call failing, a change goes from assign to landed |
| §12.8 | a merge by the interim lander after the import and before the provider's first landing: going back is refused until a full-history release back is confirmed at the forge's tip, and GitHub's `main` then contains that merge; stopped after that confirmation and restarted: the recorded pair is recognised, nothing alerts and GitHub reopens; the same after a squash release: nothing alerts, going back still waits, a squash for it is refused, and a full release at the same fork commit completes it; an earlier release back and then a further fork landing: the outstanding changes are released in full first; with the import commit on both sides going back reopens and switches; a GitHub `main` that is neither the import commit in the fork nor the recorded release, a trailer that disagrees with the record, and a tree that differs from its fork commit's each alert and reopen nothing; a post-import fork commit copied to GitHub's `main` with no trailer, `public` still at the import commit, alerts although the fork contains it; going back on a repository whose record is empty and whose fork advanced: the import commit is taken from the archive first, the genuine archived tip is accepted and a different trailerless tip alerts; a release stopped after the promotion reached GitHub with the record still `promoting`, and one stopped after `confirmed` was stored with `public` still at P: going back first finishes the attempt under the release lease, then classifies, and neither alerts; a release and a going back race for the lease and one waits; at no step can both a GitHub writer and a forge writer land; the operator's merge after the provider's lander is admitted is refused |

### 12.10 Decisions (owner)

Recorded on hgl-ai#820, 2026-12-03, as "Owner decisions on §12.10 (HPH, 2026-12-03,
relayed by the operator)". None is open.

| | Question | Decision as recorded |
| --- | --- | --- |
| A | The forge product | "Forgejo LTS. Already installed and in use (Forgejo 15)." |
| B | How often a release back runs | "as suggested: every version tag, daily when main moved, and on command." |
| C | The default history | "full history by default; squash per release at the owner's choice." Within FORGE-8 |
| D | What stays live on GitHub | "as suggested: outside issues and pull requests stay open on GitHub and are taken into the forge." |
| E | The GitHub identity that pushes releases | "as suggested: a GitHub App pushes the releases." |
| F | The GitHub-side review bot | "none, and no replacement. Owner: "we had already made our own review process the only one that mattered so bot is not required or necessary." The fleet's reviewer seats are the only review." No advisory turn replaces it |
| G | How much a host loss may cost (FORGE-15) | "as suggested: no acknowledged landing is lost; up to an hour of issue, comment and PR state may be." |
| H | Hosted checks gate a release instead of each pull request (FORGE-5, 9) | "as suggested: they gate a release, not each pull request, per repository, once its coverage table maps every required check to a builder verdict." |

The provider direction (pluggable, both supported, a functional port) is quoted at the
head of this section and is FORGE-2.

Inside these decisions, q-8b8ed2f8 (ruling posted on hgl-ai#820):

- Under D, who approves an outside pull request at its exact head before the fleet's
  builders run its code. HPH, 2026-12-03: "accept a: The owner, once per head".
- Under E, the three-App split (FORGE-4, 10, 12): a release App, a fleet App and one
  on the tap alone. The question said it stands unless the owner said otherwise, and
  the answer did not. Whether it can be built as written is hgl-ai#828's live test.

### 12.11 Not verified

- That a ruleset on a personal repository can name one App as its only bypass, and the
  owner's admin role as a tag bypass; that a token narrowed from an App keeps that
  App's bypass (assumed; FORGE-10 separates the Apps either way). Slice 1d's live test.
- Forgejo: that a review comment's resolved state can be read or set by its API
  (FORGE-5); that its issue counter can be raised by a supported means (FORGE-15);
  that it can use the console as its OpenID provider (FORGE-14); its behaviour at the
  fleet's write rate on SQLite. Slice 1c.
- Whether GitHub's `main` of each repository is closed to other writers today; no
  record says (§12.12).
- That GitHub closes an issue from a `Fixes` line in a commit pushed by the release
  App.
- Whether an App's content can be hidden as a user's was.
- The vendor facts of §12.3 and §12.4: read on 2026-12-03 from the vendors' pages, not
  tested.

Verified by the operator's load on 2026-12-03 (hgl-ai#820), not by this design: Forgejo
keeps issue and pull-request numbers and brings reviews and inline review comments,
from the archive; the bot's hidden items were readable with the bot's token.

### 12.12 Operation today (2026-12-03)

This is what runs, as recorded on hgl-ai#820 and in the fleet's forge skill. It is not
this design's rules; slice 5 replaces it.

| Part | Today | Against the design |
| --- | --- | --- |
| Forge | Forgejo 15 LTS on the hub, tailnet only, one HTTPS address under a path | FORGE-3, without the install profile and `doctor` (#825) |
| Records | all 11 repositories with their issues, pull requests, comments and reviews under their GitHub numbers. Two came by the importer, nine from slice 0's archive, since the importer aborts on a hidden issue. Counts and `main` matched the archive. Not carried: GitHub release pages and assets, hgraph's two discussions, one orphan comment, 70 numbers that resolve for nobody | cut-over step 3, done ahead of steps 1 and 2 |
| Fleet work | issues, pull requests and reviews are made on the forge with a `forge` command and plain Git; no seat calls GitHub | no port and no provider yet: hgl-ai itself still speaks only to GitHub |
| Notes | Ready, receipts and the other kinds hgl-ai checks against GitHub are sent as kind `note` with the kind on the first line; the controller routes them by hand | PROTO-1's checks are off until slice 3 |
| Landing | `main` is protected; the operator merges a clean pull request as the lander when the controller asks | no gate command, no staging order, no reconcile pass, no off-host backup yet (FORGE-5, FORGE-15, #826) |
| Checks | no hosted checks on the forge; each seat runs the repository's tests and states their scope | no coverage table (FORGE-5) |
| Release back | none; GitHub's `main` stays where the import left it | slice 4 |
| Fetches | Git rewrites the owner's whole GitHub prefix to the forge | wider than FORGE-18: the tap is rewritten too |
| Credentials | a host's forge address and token sit in its user's Git configuration, which a turn can read | FORGE-4's stated limit, without ACCESS-10; FORGE-19 came from making this work in the macOS sandbox |

Nothing was run: this is a design, read against the code at 22085dbe.
