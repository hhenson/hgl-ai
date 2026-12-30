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
| `cap` | Memory and time caps for a command tree (`systemd-run --user --scope` on Linux, `setrlimit` and a resident-memory watchdog elsewhere; macOS does not enforce `RLIMIT_AS`, so there the watchdog alone limits memory). Before a run the soft `RLIMIT_NOFILE` rises to the hard limit (clamped to `kern.maxfilesperproc` on macOS), so parallel steps inherit the host's allowance instead of a 1024 login or service default; the bridge, the builder and `hgl-ai build run` do the same at startup. A bridge turn gets a transient slice of its own, `app-hgl_ai_turn_<id>.slice` with the seat's `MemoryMax`, named in `HGL_AI_SLICE`; a cap inside the turn puts its scope there. The command leads a process group, which is signalled too. Tests that go over a cap on purpose run only with `HGL_AI_OOM_TESTS=1` (CI sets it). | — |
| `tree` | Worktree layout, create, register, salvage, remove, stale listing. | `proto`, `config`, `bus` |
| `seats` | Runtime adapters, sandbox profiles, process supervision and usage scheduling. | `proto`, `config`, `cap`, `seatbelt`, `usage` |
| `watchers` | Host disk alerts, journal and directory rankings. | `proto`, `tree` |
| `bridge` | Delivery scheduling, seat leases, heartbeats, handover, usage publishing, and the role service interfaces. | `proto`, `config`, `bus`, `cap`, `seats`, `usage` |
| `roles` | Task and prompt preparation, turn completion, worktree checks and cleanup, controller-inbox screen, and pre-check worker. | `bridge`, `tree`, `seats`, `watchers`, `proto`, `config`, `bus`, `seatbelt`, `usage` |
| `install` | Hub and client installers, user services, `nats-server` provisioning, skill installation, agent launch. | `config`, `bus`, `forge` |
| `forge` | Forge port (`Forge`, `ForgeWrite`, release-back ports), shared HTTP and paging layer (`http`), GitHub and Forgejo providers, `gh` runner (`exec`), request ledger (`meter`), landing guard (`guard`), shared `Settings` and `Error`. | `proto`, `config`, `bus`, `usage` |
| `release` | Release watch, release-back promotion and version publication, bump planning and execution, Homebrew formula rendering and verification. | `proto`, `config`, `bus`, `forge`, `build`, `owner` |
| `gh` | Coordinator service, merge gate, landing, pin sync; `backlog` and `HGL_METRICS`. Landing and release watch hold the hub lease `HGL_LOCKS/lock.land.<repo>`, so they exclude each other across hosts. | `proto`, `config`, `bus`, `forge`, `release`, `build`, `owner` |
| `owner` | Owner channel: thread records, events, the console's fold, status reports, `decisions.log`. | `proto`, `bus` |
| `notify` | Owner notifications: ntfy, Slack webhook, SMTP; first channel that accepts. | `config` |
| `usage` | Runtime usage sources, account fingerprints and the `usage show` table (PROTO-23). | `proto` |
| `console` | The owner's web console: pages, the telemetry page (`web/`), its API, passkey and OAuth sign-in, the fold, ticks. | `proto`, `config`, `bus`, `build-client`, `owner`, `notify` |
| `build` | Recipes, output parsers, bounded summaries, executors (this host under `cap`; a remote over one owned ssh connection, LAN first), the build driver, the builder service (`docs/build.md`). | `proto`, `config`, `bus`, `cap`, `tree`, `lan` |
| `lan` | Per-peer path resolver: a direct LAN endpoint that passes a probe and an identity check, else Tailscale; the ssh ProxyCommand (`docs/lan-paths.md`). | `config` |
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
hgl-ai note inbox-info [SEAT]              read durable filters, ack floor and shadow start; no state change
hgl-ai note resend (--seat SEAT --seq N ... | --since STAMP [--until STAMP] [--seat SEAT]) [--dry-run]
                                          send notes again, each once (--since reads pre-1023 notices)
hgl-ai state get|put|del KEY [VALUE|-] [--if-revision N]
hgl-ai state append KEY LINE|-
hgl-ai fleet capability set SEAT ROLE [--complexity C --risk R] [--family F] [--if-revision N] --reason TEXT
hgl-ai fleet capability unset SEAT ROLE [--if-revision N] --reason TEXT   capability rows on the hub (HGL_CAPS);
hgl-ai fleet capability list          only the controller's and the owner's hub credentials write
hgl-ai precheck rules get
hgl-ai precheck rules put FILE --if-revision N --reason TEXT
hgl-ai precheck judgement REPO PR HEAD [--dry-run]
hgl-ai precheck report [--since YYYY-MM-DD] [--json]
hgl-ai hosts
hgl-ai usage collect [--runtime R ...] [--dry-run]   one record per signed-in login (PROTO-23)
hgl-ai usage show [--all]                 every login's limits, with hours to reset; --all adds replaced and not-seen records
hgl-ai usage label ACCOUNT LABEL          an owner's label for a fingerprint; empty removes it
hgl-ai usage forget ACCOUNT               delete an account's records (not its label or history)

hgl-ai tree list [--stale] [--local] [--json]   HGL_TREES, or this host's work_root
hgl-ai tree remove SEAT REPO ISSUE [--review]  what the bridge does on `landed`, by hand; deregister if the directory is gone
hgl-ai tree forget --host H SEAT REPO ISSUE [--review]  admin: deregister an exact record on a retired host
hgl-ai tree set-branch TREE BRANCH            register the checked-out branch or restore the registered branch when detached

hgl-ai cap SIZE [--time DUR] [--no-address-limit] -- CMD ...   memory and time cap for a command tree

hgl-ai gh coord run [--once] [--dry-run]  coordinator service loop
hgl-ai gh tier REPO PR HEAD [--json]      minimum review tier and deciding paths
hgl-ai gh approve|sendback REPO PR HEAD (--body T | --body-file F)
hgl-ai gh merge-if-clean REPO PR HEAD     one gate attempt under the landing lock
hgl-ai gh land REPO PR HEAD               the gate until it decides, then the steps after the merge
hgl-ai gh pins sync
hgl-ai gh release watch SHA
hgl-ai gh tap formula --version V --checksums DIR
hgl-ai gh tap check --rendered FILE --found FILE [--bottle FILE]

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
hgl-ai lan resolve PEER [--tls] [--port N]  the path to a peer and each candidate (docs/lan-paths.md)
hgl-ai lan ssh-proxy HOST PORT            ssh ProxyCommand over the resolved path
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
# turn_soft_timeout = "90m"            # optional: a longer turn publishes `soft-limit` and runs on
failover_cooldown = "1h"               # back to the primary binding after a failover
disk_alert_every = "1h"                # a low or critical disk alert repeats this often (PROTO-26)
reclaim = "dry-run"                    # the daily reclaim pass of build output (PROTO-27): dry-run or off
target_budget_gb = 50                  # decimal GB before a task tree's build dir is named in disk alerts
# turn_cpus = 4                        # cores of one agent turn's tree on Linux (its slice); default no limit

# [cap]                                # when `hgl-ai cap` starts a command (Linux, ROLE-17); read live
# total_gib = 400                      # GiB all running caps may hold together,
# count_percent = 40                   # each counted at this part of its size
# reserve_gib = 20                     # GiB available when a cap starts, beside
# start_percent = 25                   # this part of its size
# block_for = "300s"                   # a waiting cap keeps later ones from starting this long; "0" is off
# recheck = "2s"                       # a waiting cap checks again this often
# report_every = "1m"                  # it says what it waits for this often
# slice_wait = "1s"                    # the last processes of an ended cap have this long before its slice is left to them

# [bridge]
# work = "agent"                       # who commits and pushes a task branch (PROTO-28): agent, assist, bridge
# max_file_bytes = 5000000             # a bridge commit refuses a bigger file
# [[bridge.retry]]                     # the only failed-run causes the bridge retries (PROTO-8)
# cause = "network"                    # network, rate-limit or spawn
# count = 2                            # 1 to 10 retries after the first attempt
# wait = "30s"                         # above zero, at most 1h

# Named destination plus the forge's declarative inventory. `repos` below is the runtime
# inventory; `repositories` here states what provisioning manages. Each repository sets
# exactly one of `make` (a fresh forge) or `adopt` (an existing repository).
[forge]
default_profile = "main"
statuses = ["build", "gate"]          # every status a protection may name

[forge.profiles.main]
provider = "forgejo"                   # or github
owner = "<owner>"
web_base = "https://forge.example.com"
api_base = "https://forge.example.com/api/v1"
clone_url = "https://forge.example.com/{owner}/{repo}.git"

[forge.teams.owners]
permission = "admin"                  # read, write or admin
members = ["<owner-login>"]

[forge.labels.ready]
color = "#0e8a16"
description = "Ready to take"

[forge.webhooks.adaptor]               # configuration only until hgl-ai#1010
url = "https://forge.example.com/events"
events = ["issues", "issue_comment", "pull_request", "pull_request_review", "push"]
secret_file = "<mode-0600-secret-file>" # the file holds the secret, not this table

[forge.repositories.demo]
adopt = true                           # make = true on a fresh loopback instead
teams = ["owners"]                    # named teams, labels and webhooks must exist
labels = ["ready"]
webhooks = ["adaptor"]
[forge.repositories.demo.protection]
push_users = ["<second-lander-login>"] # may push main beside the lander; default none
merge_users = ["<lander-login>"]      # merge_teams = [...] is also available
required_statuses = ["gate"]          # unknown names are refused with this field named
require_up_to_date = true              # refuse a branch behind main
required_approvals = 1                 # at least 1 when github.gate.<repo>.owner_bar = true

[github]
owner = "hhenson"
# token_file = "~/.config/hgl-ai/github.token"   # coordinator token, mode 0600
# A forge profile's own read token, mode 0600, goes in `[github.profile_tokens]`:
# `main = "<mode-0600-token-file>"`. A Forgejo profile serving a repository
# needs one; a GitHub profile without one uses token_file (hgl-ai#1220).
repos = ["hgl-compiler", "hgl_spec", "hgl_core", "hgl-project"]
branch_prefix = "codex/"
wrapper = "hgl-project"
# Submodule pin automation is empty by default. This wrapper tracks main in projects.toml,
# so it has no [[github.pins]] entries and gets no pin-bump pull requests.
clone_url = "https://github.com/{owner}/{repo}.git"   # default
web_url = "https://github.com"         # legacy forge web root: resolved into per-repo console links
controller = "controller"              # default; the seat that gets the bridge's and coordinator's notes
queue_priority = ["hgl-compiler"]      # optional: these repositories first in the backlog's queue
# note_authors = ["<fleet login>"]     # logins whose Ready/Approved/Sent back/Blocked/Landed comments
                                       # count; `owner` always does, nobody else (default: owner only)

# [github.implementor_pool] (place after the other github keys)
# seats = ["worker-a", "worker-b"]     # explicit allowlist, in fallback order
# exclude = ["worker-b"]               # optional; exclusions always win
# max_active = 1                       # free below this many active tasks; 0 disables picking
# free_when = "closed"                 # enforced default (ROLE-26, #2268). Legacy ready and clean retain the slot too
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
signoff_paths = ["spec/", "hgl/"]     # the sign-off only for a change to rule text (owner, 2026-12-11)
batch_landing = false                 # default, clean pull requests land singly (hgl-ai#1799)
review_receipt = true

[github.gate.hgl_std]
review_receipt = true

[github.gate.hgraph]
hosted = "required"                   # require hosted checks on the head while builders are unavailable

[github.gate.hgl-runtime]
review_receipt = true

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
role = "implementor"                   # deprecated (hgl-ai#1071): controller|architect|triage|implementor|reviewer
runtime = "codex"                      # claude|codex|agy|kimi
model = "<slug>"                       # the model this seat runs; changing it is one line
family = "gpt"                         # its family (default: the runtime's own)
effort = "high"                        # the thinking level: low|medium|high|xhigh|max
cost = "plentiful"                     # what it costs the fleet: scarce|plentiful
qualities = ["fast on small tasks"]    # what is known about the seat, one line each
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

[lan]                                  # direct LAN paths (docs/lan-paths.md); all optional
probe_ms = 800
[[lan.peer]]
name = "<tailscale-name>"
endpoints = ["<wired-address>"]        # preferred first
via = false                            # skip Tailscale's endpoint for this peer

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
`agy` seat with a Claude slug is family `claude`. There is no compiled default:
a `tier` binding needs its family's table, and the fleet's current values live
in `examples/hgl-host.toml` (hgl-ai#850). The screen's bindings are the `[screen]`
`bindings` list, likewise set per fleet.

## 4. Runtime adapters

| Runtime | Turn | Resume | Model and effort |
| --- | --- | --- | --- |
| `claude` | `claude -p --output-format stream-json --verbose --strict-mcp-config --disallowedTools RemoteTrigger,ListAgents --settings JSON` | `--resume ID` from the last turn's `session_id` | `--model`, `--effort` |
| `codex` | `codex exec --json --strict-config --disable apps -` | `codex exec resume --json --strict-config --disable apps ID -` | `-m`, `-c model_reasoning_effort=E`, `-c model_reasoning_summary=concise` |
| `agy` | `agy --input-format stream-json --output-format stream-json` | `--conversation ID` | `--model SLUG-EFFORT`, `--effort` |
| `kimi` | `kimi --output-format stream-json --prompt=PROMPT` | `--session=ID` from `session.resume_hint` | `-m`, `KIMI_MODEL_THINKING_EFFORT` |

- The bridge delivers prompts on stdin. `claude -p` and `codex exec -` read text. `agy`
  reads one line `{"event":"user","message":{"role":"user","content":PROMPT}}`
  in stream mode. Kimi print mode requires a command-line argument. The launcher
  passes it at exec and rejects prompts over 100 KiB or containing NUL. Each turn's
  prompt is kept in the task directory's `prompts/`.
- A turn gets none of its account's apps or connectors, mail among them (hgl-ai#3661).
  `claude` has `ENABLE_CLAUDEAI_MCP_SERVERS=false` and `--strict-mcp-config`, which
  also keeps out the MCP servers of the user, the project and plugins. `codex` has
  `--disable apps`; the servers of its `config.toml` stay.
- A `claude` turn cannot start, list or message other sessions (hgl-ai#3684).
  `RemoteTrigger` and `ListAgents` are denied: a cloud task that the first creates can
  get the account's connectors. `SendMessage` stays for the turn's own subagents. The
  CLI has no rule for that part, so a hook in `--settings` refuses every address but
  `main` (the turn itself) and an agentId.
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
  that exceeds `turn_timeout` is stopped, published as a `failed` event and settled
  (PROTO-8). The optional `turn_soft_timeout`, longer than zero and shorter than
  `turn_timeout`, publishes a `soft-limit` event while the turn runs on. The controller's
  authenticated, exact-turn answer can move the next soft deadline or end the run through
  its normal cleanup with a controller-ended outcome; the original hard limit never moves.
- The adapter recognises quota from the runtime's error protocol. Kimi 2.8.1
  uses a terminal `provider.rate_limit` diagnostic on stderr. A retry event
  alone does not trigger fallback. `agy` refuses with a failed result ("Third-party
  quota reached", exit 3) and a typed `AGY_ERROR:` line on stderr; status
  `RESOURCE_EXHAUSTED` or HTTP 429 there is a refusal (hgl-ai#1084).

## 5. Worktree layout

```
<work_root>/
  <seat>/<repo>-<issue>/
    src/        git worktree of the seat's clone, branch <branch_prefix>q<issue>-<slug>
    build/      CARGO_TARGET_DIR, CMake build trees
    tmp/        TMPDIR
    task.json   seat, repo, issue, head, branch, created, session ids, seq of the note that made it,
                families of the turns that ran (implementor trees)
    turn.lock   optional leftover from a bridge before the lock move
    log/        the last turns' stdout and stderr
    prompts/    the last turns' prompts, <UTC>-<runtime>.md beside their logs
  clones/<repo>/  one bare-ish clone per repository and host, shared by seats
  clones/.locks/turn-<sha256>.lock  stable flock for a seat and task directory
  clones/.locks/turn-<sha256>.owner  exact spelling of the last turn's seat and task directory
  salvage/<seat>-<repo>-<issue>-<UTC>.patch
```

A cleanup reaps strays by the open lock's device and inode. On Linux the
descriptor's `fdinfo` must show an exclusive flock on that file. OverlayFS
and unknown filesystems require a duplicate of the same open file description.
An unverified flock cannot authorize a signal and blocks the turn-end commit
and push. On macOS the path must match before and after the holder listing.
Cleanup proceeds only once it has acquired the lock, even when no holders are visible.

The digest covers `<seat>/<task directory name>`, including review trees and `_inbox`.
The bridge and installer resolve the configured work root. Below it the bridge
rejects linked seats and task directories, and the installer skips them.
All hosts fold the task name to ASCII lowercase before hashing, so repository
case variants share a lock even before the checkout exists. The bridge holds
an exclusive lock on the owner file through each operation. Only the prompt
lock goes to the agent. A reap of an inherited lock requires the exact spelling
recorded at turn start, so cleanup for one spelling leaves another alone.
Relabel takes each shared guard once and checks every legacy path.
A waiting inspection closes failed opens between attempts so the reaper
cannot mistake it for a holder.
The first clone, registry or turn lock user removes group and other write access
from `clones` and sets `clones/.locks` to mode 0700 in place. The bridge checks
both at startup. A link, another owner or a macOS extended ACL on either
directory is an error. Seatbelt denies the lock directory even under a broader grant.
The agent inherits the lock while it reads its prompt from a pipe.
Removal clears the prompt under the lock before deleting the tree, so a failed
clear leaves a retryable record. The next tree at that name uses the same lock.

During the transition a held regular `turn.lock` in the tree also blocks work.
The bridge checks it read-only after taking the new lock. It never follows links
or looks up processes by the old file. The installer counts open turns at both
locations during handover. Drain turns before rolling back.

A pushed or local `<branch_prefix>q<issue>-*` branch is resumed whatever its slug. Only a
new branch asks GitHub for the issue's title, every word kept in `<slug>`; when `gh` fails
or times out, or during a hold, the note's first line names it, less its `[runtime] Head:`.

Reviewer tasks use `<seat>/<repo>-<pr>-review/` with a detached checkout of
`head` merged onto `main`.

## 6. Services

`hgl-ai server install` writes system services run as the configured
[server user](install-profiles.md#service-identities). `client install`
writes the owner's user service. `server install --same-user` writes user services
for all four.

| Service | Runs as | Linux | macOS |
| --- | --- | --- | --- |
| Hub | server user | `/etc/systemd/system/hgl-ai-hub.service`: `hgl-ai server run`, supervising `nats-server -c <data_dir>/nats.conf` and provisioning on every start | `<namespace>.hub.plist` |
| Coordinator | server user | `hgl-ai-coord.service`: `hgl-ai gh coord run` | `<namespace>.coord` |
| Console | server user | `hgl-ai-console.service`: `hgl-ai console run` | `<namespace>.console` |
| Bridge | owner | `systemd --user` `hgl-ai-bridge.service`: `hgl-ai bridge run` | LaunchAgent `<namespace>.bridge` |
| Builder | owner | `systemd --user` `hgl-ai-builder.service`: `hgl-ai builder run` | LaunchAgent `<namespace>.builder` |

Linux services enable lingering (`loginctl enable-linger`) when the user
allows it, so they survive logout.

## 7. Skill

`skill/SKILL.md` teaches an agent its role and the `hgl-ai` commands it may
use. `client install` copies it to each installed CLI. Run
`hgl-ai client skill-path <runtime>` as the target account to see the file
that installation and doctor use.

## 8. Release

The lander imports a changed `release.toml` from the merge commit to
`HGL_BUILD/release.<repo>`. An admin can also run
`hgl-ai gh release import REPO FILE`. Run `hgl-ai gh bump REPO[:NAME] --dry-run`
to inspect the selected release and active revision. With explicit version
sources, the preview reads every file at the same main commit, checks the
versions agree, and calculates a candidate from the current version and
remote tags. Semver supports `--part major|minor|patch` (default `patch`).
See the workspace, lockfile and TOML key configuration (`release.toml`, gone with v2).

Execution takes a per-repository hub lease and records the version, base,
configuration revision, PR head and publication progress under
`HGL_BUILD/bump.<repo>`. The authenticated fleet account pushes the branch and opens
the version PR. The owner requests bot review and the lander supplies the
code-owner approval. The ordinary landing gate checks the exact version edits
and file modes against main before granting tier 1. A direct bump also requires
full Linux and macOS builds of the landed version commit before the owner's
create-only tag push. Rerun `gh bump` to resume pending builds. Each push
attempt checks both protected receipts against the active recipe revision
and its complete platform step lists.

For tag-triggered releases, the monitor checks each named workflow on the tag
and merge SHA. The GitHub release target verifies uploaded asset and sidecar
digests. Each optional `companions` extension in a GitHub release target
requires a nonempty uploaded file named `ARCHIVE.EXTENSION` for every archive.
Companions have no checksum sidecars and do not enter the tap formula.
A workflow-created tap PR must contain the exact rendered formula
from the tagged repository's `packaging/<formula>.rb.tmpl`, optionally with
a verified bottle stanza from the release workflow. A target declaring a
bottle requires that stanza. The default tap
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

A profile may set `rotation_limit` (weekly all-models percent, 1–100), e.g.
`rotation_limit = 85`, on a `config_dir` login profile (the only profiles
collected for usage). Implementor pool picks and hand `assign` refuse a seat
whose live profile is at or over its limit, measured from the latest collected
`all`/`week` bucket for that profile; other roles are not gated. A missing or
stale reading (older than two 15-minute collection intervals) counts as over the
limit, and a fresh collected value below the limit returns the seat to rotation.

Create the directory with mode `0700` and sign in once as the bridge user with
`CLAUDE_CONFIG_DIR` set to that directory and native credential environment
variables unset. `hgl-ai doctor` prints the sign-in commands when needed. Login
profiles currently run on Linux only. Usage and quota refusals use the login's
account fingerprint; a fallback to the same account is skipped.

A separate Codex account is a login profile of runtime `codex` (hgl-ai#2453). The
bridge runs the seat's codex with `CODEX_HOME` set to the directory and drops any
inherited `CODEX_HOME` and `OPENAI_API_KEY`; sessions use `codex@<profile>`:

```toml
[profile.codex-b]
runtime = "codex"
config_dir = "<bridge-config-dir>/logins/codex-b"
```

The bridge and `usage collect` publish one usage row per login profile a seat
names. `config check` and `seat add` refuse a seat bound to a login profile whose
directory is missing or holds no saved login (hgl-ai#2433). agy has no login
profile: its CLI reads its login under `HOME` only, whatever
`ANTIGRAVITY_CONFIG_REL_DIR` or `ANTIGRAVITY_EXECUTABLE_DATA_DIR` say (hgl-ai#2453).

A native Claude seat whose daemon cannot use the login keychain uses
`oauth_token_file` instead:

```toml
[profile.claude-daemon]
runtime = "claude"
oauth_token_file = "<bridge-config-dir>/logins/claude-daemon.token"
```

Replace `<bridge-config-dir>` with the absolute path of the directory containing
the bridge user's `config.toml`. Run `claude setup-token` as the bridge user and
write only the resulting token to that file, with an optional trailing newline. The file must be a regular
file owned by the bridge user, mode `0600`, outside the writable task and clone
grants. The bridge reads it per turn, removes inherited Claude credentials, and
passes `CLAUDE_CODE_OAUTH_TOKEN` only to that seat. Output masking covers the
token, and macOS Seatbelt denies the turn access to the file. `hgl-ai doctor`
checks the file without printing its value. Client installation neither copies
the file nor writes the token into a launchd plist or systemd unit.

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
    `hgl.notes.timer.<seat>`; the seat's bridge delivers it (PROTO-5), with PROTO-8's
    held notes and written retries, and the controller's deferral unchanged. The expiry, the newest-fire rule
    and the banner (TIMER-13) are in `bus`, shared by the bridge, `note wait` and
    `note peek`, since `note wait` does not pass through the bridge. Target: a seat,
    `all`, or `role:<role>`. A role's recipients are resolved from `HGL_HOSTS` once,
    in the write that precedes the publish (TIMER-10), so a retry sends to the same
    set; none live is outcome `no-target`.

### 10.3 Subjects and keys

Migration S1 (hgl-ai#1018, `design/components/scheduler.md`) replaced the former
`HGL_TIMER` memory stream, per-registrant `timer-<user>` consumers, `req-intake`
consumer, and signed fire/claim/settlement/timer-note records (`hgl.timer.*`,
`hgl.notes.timer.*`, `def.*`, `req.*`, `act.*`, `win.*`) with a ticks-only scheduler that
publishes `tick` events on `HGL_EVENTS`.

| Primitive | Name | Settings |
| --- | --- | --- |
| Stream | `HGL_EVENTS`, subject `hgl.events.tick` | file storage, 24 h duplicate window (`Nats-Msg-Id`); `scheduler` is the sole publisher of `tick` events |
| KV | `HGL_TIMERS` | file storage, history 5, per-message TTL allowed; `scheduler` is its sole writer under the fenced `HGL_LOCKS/timer.generator` lease (TIMER-18), with no consumers |
| KV | `HGL_STATE`, keys `schedule.>` | dynamic schedule definitions (`schedule.def.<name>`) and manual trigger requests (`schedule.trigger.<name>`); writable only by the controller, console or admin; read by `scheduler` via `STREAM.INFO` + `DIRECT.GET` without consumers |

| Subject or key | Writer | Content |
| --- | --- | --- |
| `hgl.events.tick` (in `HGL_EVENTS`) | `scheduler` only | `Event` of kind `tick` carrying `{schedule, seq, due, not_after, manual}` with deterministic `id` (`tick-<escaped-name>-<created>-g<gen>-<seq>`) for JetStream deduplication |
| `HGL_STATE/schedule.def.<name>` | controller, console, admin | dynamic `ScheduleDef` (`name`, `spec`, `by`, `at`); cannot shadow configured `[[scheduler.schedules]]` |
| `HGL_STATE/schedule.trigger.<name>` | controller, console, admin | single-slot coalescing `TriggerRequest` (`id`, `by`, `at`; last-writer-wins: concurrent triggers overwrite each other; stale past 5 min or before `st.created_at`) |
| `HGL_TIMERS/st.<name>` | `scheduler` only | `ScheduleState`: `name`, `source`, `spec`, `schedule_text`, `generation`, `created_at`, `last_ran`, `last_due`, `last_manual`, `next`, `seq`, `misses`, `last_trigger_id`, `pending_tick` |
| `HGL_TIMERS/hb` | `scheduler` only | the scheduler's heartbeat, every 30 s: `instance`, `lease`, `at`, `created` (bucket creation nanos), `schedules`, `armed`, `overdue`. Not in `HGL_HOSTS`: `Bus::hosts` and the console's Hosts table read every record there but `builder.*` as a bridge's |

`<name>` is one token matching `^[a-z0-9][a-z0-9_=-]{0,63}$`. A train's name helper
(`train-<repo>`, dots encoded as `=2e`, hashed with `=h` + 12 hex digits of SHA-256 past
64 characters) stays in `proto`.

- **TIMER-19 — Role grants for the ticks-only scheduler** (*implemented*, hgl-ai#1018).
  Every path is the JetStream API through a service import, with no client-created
  streams or consumers:
  - `scheduler` (account `SCHEDULER`):
    - publishes `hgl.events.tick` on `HGL_EVENTS` (sole publisher of `tick`);
    - reads, lists and writes `HGL_TIMERS` (`STREAM.INFO.KV_HGL_TIMERS`,
      `DIRECT.GET.KV_HGL_TIMERS.>`, `$KV.HGL_TIMERS.>`), with no consumers;
    - reads and lists `HGL_STATE/schedule.>` (`STREAM.INFO.KV_HGL_STATE`,
      `DIRECT.GET.KV_HGL_STATE.$KV.HGL_STATE.schedule.>`) without consumers and with no
      write grant on `HGL_STATE`;
    - holds `HGL_LOCKS/timer.generator` (`STREAM.INFO.KV_HGL_LOCKS`, direct get and
      write on `timer.generator` only);
    - creates no stream and no consumer.
  - controller and `console` (plus `admin`):
    - write `HGL_STATE/schedule.>` (`schedule.def.<name>` and `schedule.trigger.<name>`);
      seats, reviewers, builders, the coordinator, and other narrow roles are denied
      writes on `HGL_STATE/schedule.>`.
  - readers (`console`, controller, `coord`, seats):
    - read `HGL_TIMERS/st.*` and `HGL_TIMERS/hb` via `STREAM.INFO.KV_HGL_TIMERS` and
      `DIRECT.GET.KV_HGL_TIMERS.>` without consumers; no role other than `scheduler`
      (and `admin`) writes `HGL_TIMERS`.
- **TIMER-20 — Provisioning** (*implemented*, hgl-ai#1018). `KV_HGL_TIMERS` is
  file-backed (survives hub restarts) and provisioned idempotently by `Bus::provision` /
  `hgl-ai init` / `hgl-ai server run`. The retired memory stream `HGL_TIMER` and its
  consumers (`req-intake`, `timer-<user>`) are no longer provisioned, and `scheduler`
  creates no streams or consumers.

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

- **TIMER-13 — Who may do what** (*implemented*, hgl-ai#1018) is enforced by the hub's
  role-account access table (§10.3, TIMER-19):
  - `scheduler` (account `SCHEDULER`) is the sole publisher of `hgl.events.tick` and the
    sole writer of `HGL_TIMERS` (fenced by `HGL_LOCKS/timer.generator`); it reads
    `HGL_STATE/schedule.>` without consumers and holds no write grant on `HGL_STATE`.
  - Only the controller, `console` (signed-in owner) and `admin` may write
    `HGL_STATE/schedule.>` (`schedule.def.<name>` and `schedule.trigger.<name>`); workers,
    reviewers, builders and other roles are refused.
  - The former request/fire/claim/timer-note signing domains (`hgl-ai timer note v1`,
    per-registrant `call` signatures) were deleted with the fire/claim path in Migration S1.
    A `tick` carries only `{schedule, seq, due, not_after, manual}` — no command and no
    authority — and every subscriber enforces its own gates and fences.
- **Where train steps run** (*agreed*, thread `q-48e3329e`: "A dedicated account
  hgl-train with one sudoers line and its own copy of the bot token"). A long-lived train
  runner, `hgl-ai train run`, a system service of a dedicated account `hgl-train` on the
  lander's host. It registers `train-<repo>` (`after 3m`, or the repository's own
  period) for each repository with `train = true` and without `coordinator_lands`, and
  on a fire runs the one pass `gh train <repo>` runs today. Not the server user: the
  console is a web service of that user and should not gain a path to the lander.
  A single-user install has no account to give it (*proposed*, TIMER-17.5): there the
  runner is a login item of the owner's login, outside Seatbelt. It calls the helper
  directly (a new `landing_via`, accepted only on a single-user install; sudo stays the
  rule elsewhere) and refuses a pass while the profile check has not passed.
- **Unchanged** (*agreed*, docs/protocol.md §8): the lander account, its merge token,
  the root-owned helper and `landing.toml`, the gate under the landing lock, and the
  approval and merge at the exact gated head. The helper takes only repository, PR, head
  and main, and decides everything itself, so its caller needs no trust beyond being
  named in sudoers. A single-user install has no lander account, no root-owned file and
  no sudoers line; TIMER-17.5 has what stands in their place. The helper's interface and
  the gate are the same there.
- **Owner-approved changes** (*agreed*, thread `q-48e3329e`):
  1. An OS account `hgl-train`, home mode 0700.
  2. One sudoers line: `hgl-train ALL=(LANDER_USER) NOPASSWD: NOSETENV: HGL_LAND`. The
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
  shares one UID, and Seatbelt around each seat and builder step is the boundary. The
  dedicated-account decision of `q-48e3329e` is unchanged on every host that has
  accounts.
  1. *Withdrawn.* It read "no lander, no train runner". Thread `q-d14383b0`, HPH,
     2026-12-03: "A Mac-only fleet needs automatic trains. Have the architect propose
     controls for that setup.", with the note "When run in single user Mac will accept
     some level of compromise, but it needs to be fully functional." Item 5 has the
     controls. The number stays so that 17.2 to 17.4 read as cited.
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
  5. **Trains run there under seven controls** (thread `q-2a8bbe4a`, HPH, 2026-12-03:
     "accept a: Seatbelt only: lander and runner as login items, token as private state
     denied to every profile, a Mac-only token with an expiry, an alert on any
     unrecorded merge. No sudo, no account."). The merge token approves as the owner,
     and on this Mac only the Seatbelt profile stands between a seat and it; §11.8 has
     the compromises accepted with that.
     1. **Lander and runner are login items outside Seatbelt**, each its own process
        with its own hub user, as the other services are (17.2). No sudo, no account
        and no listening socket: they are reached only through the hub.
     2. **Lander state is private state.** The merge token, the lander's hub
        credential, `landing.toml` and the runner's copy of the bot token are files of
        mode 0600 in a lander directory, mode 0700, under the single-user private
        directory. The helper alone reads the token, and it is never in an argument
        list.
     3. **The profiles deny it, and the check proves it.** Seat and builder-step
        profiles deny reading that directory, writing `landing.toml`, the installed
        binary, the helper and the launch items, and signalling or inspecting the
        helper and the runner. The profile check has a probe line for each, also
        through `asuser`. A failed check stops the launcher and stops the runner: no
        pass runs on an unproven profile.
     4. **The hub's store and signing seeds are private state too** when the hub is
        this Mac, since the gate reads its receipts and verdicts from them.
     5. **The runner calls the helper directly** (§10.6, "Where train steps run"). The
        helper is unchanged: it takes repository, PR, head and main and applies the
        gate under the landing lock itself. A controller seat's `gh land` goes to the
        runner as a request through the hub; a worker's is refused (ACCESS-20).
     6. **A token for this Mac only**: a fine-grained PAT of its own, for the fleet's
        repositories only, with an expiry. `doctor` fails on a token with no expiry,
        one a profile can read, or one outside the lander directory.
     7. **Detection.** The coordinator matches every merge on `main` and every owner
        approval to a landing record and alerts the owner's feed on one without. This
        is the check on a token used outside the helper.

     A fire on this host starts a tick, a note, a builder's own action inside its
     Seatbelt step, or a train pass under these controls.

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
  | `generator down` | `HGL_TIMERS/hb` missing or older than 2 min (`HB_STALE`), or `timer.generator` unheld | coordinator, also to the owner's status feed (as PROTO-26) |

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
- TIMER-17: the profile check lists each denial of 17.3 and of 17.5 control 3 (the
  denials themselves run in the macOS integration tier); the runner refuses a pass
  while the check has not passed; the direct call is refused on an install that is not
  single-user; `doctor` fails a token with no expiry, one a profile can read and one
  outside the lander directory; a worker seat's `gh land` request is refused and a
  controller seat's reaches the runner; a merge on `main` with no landing record
  raises the alert of control 7;
- TIMER-17, the native Mac check, live in the owner's login (the service user cannot
  test the launchd lines):
  1. `hgl-ai doctor` passes with the new probe lines, none SKIP, in the seat and the
     builder-step profile and through `asuser`.
  2. From inside a seat profile: reading the token fails, running the helper fails
     closed and prints no secret (PC-4), and writing `landing.toml`, the binary or a
     launch item fails.
  3. A train end to end on a test repository: an agent's PR with a clean receipt from
     another family and a macOS verdict. `timer list` shows `train-<repo>` armed;
     within one period the PR is merged, the approval's `commit_id` is the head,
     `landed.log` has the line and the landing names the fire's `seq`.
  4. Refusals: a PR with no receipt does not land; a push after the gate is refused
     (PC-1); `hold` defers; a receipt sent from a worker's profile in a reviewer's
     name does not count (PC-12), or is recorded as the hgl-ai#141 limit.
  5. Restart: log out and in; the items return, the timer is armed, at most one
     catch-up fire. Kill the runner in a pass: one merge, the lease recovers (PC-10).
  6. The controller seat's `gh land` lands through the runner; a worker seat's request
     is refused.
  7. `timer fire`, `pause` and `resume` on `train-<repo>`; a merge made by hand with
     the token raises the alert of control 7;
- the bridge: an expired timer note takes no turn; several fires of one timer give one;
  a `tick` from `timer` releases the deferred batch;
- the runner with scripted GitHub: a fire gives one pass; a pass past `max_run` gives
  `timeout` and an early re-arm; a pass is never signalled.

Live NATS JetStream (the periodic integration tier):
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

Status: **proposed, not implemented** (hgl-ai#755). Revised after the owner's three
rulings of 2026-12-03 (§11.9). Each rule is marked *agreed* (the owner's recorded
words, or a design already agreed) or *proposed* (this design). §10 is the hub timer
service (hgl-ai#742); §11.8 says what the two share.

Owner, HPH 2026-12-02 (hgl-ai#755): "Github access is not meant to be available directly
to agents. The bridge is meant to handle checkout and check-in of branches. Status checks
etc. should be going through the bridge / hub." It extends HPH 2026-11-30 (hgl-ai#497):
"managing the branch is a hub responsibility".

The shape, in the order it is built:

1. **Bridge operations.** Each machine's bridge holds that machine's GitHub
   credential and performs every write for its seats (#497, extended to every role).
   Reads come from a mirror in hub state.
2. **Isolation.** Once the bridge is seen working, a turn is confined so that it
   cannot reach what the bridge holds: a Podman container on Linux whose file system
   the bridge supplies, the Seatbelt profile on macOS.

Custody on the hub alone, with pushes sent as Git bundles, is a possible later
experiment (ACCESS-28), not part of either phase.

### 11.1 What exists (read at 5abf5cae)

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

- `AgentEnv::Seat` and `AgentEnv::Provider` (crates/seats/src/proc.rs) allow `GH_TOKEN`
  and `GITHUB_TOKEN`. On Linux a turn that is neither Kimi nor a provider profile is not
  filtered at all and inherits the bridge's whole environment.
- Only macOS confines a turn (Seatbelt), and that profile grants the `gh` configuration
  directory and `token_file`. On Linux a turn runs as the bridge's user with no sandbox.
- There is one bridge process per machine, connected to the hub (two while an upgrade
  drains). Every bridge already holds `token_file`.
- Hub state holds derived facts only: `prs` has head, draft, bot state, the count of
  unresolved threads and the check rollup; `backlog` has issues by label. No body, comment,
  thread text or check name is published, so every agent reads those from GitHub itself.
- `doctor` has no check of what a turn can read.
- The five repositories checked (hgl-ai, hgl-compiler, hgl_core, hgl_spec, hgraph) are
  public; a fetch of them needs no credential.
- #497's slices #498 to #502 (the bridge commits, pushes, opens the pull request and
  makes the Ready) are agreed and being implemented.

What this costs today: the shared REST allowance runs out inside each hour (hgl-ai#753);
hand-written Ready and sign-off comments the gate cannot read; wrong or short heads;
duplicate pushes.

### 11.2 The rule

- **ACCESS-1 — No agent reaches GitHub** (*agreed*, the owner's words above). GitHub is
  reached by the bridge, the hub services (coordinator, train runner, lander, owner bot
  worker, console) and the builders. An agent holds no GitHub credential: not in a
  bridge turn, not in an interactive session (PROTO-6). A person using their own
  sign-in is not an agent.
- **ACCESS-2 — Reads are hub state** (*agreed* in the rule; the model is *proposed*,
  §11.3). An agent reads issues, pull requests, heads, checks, threads, comments and
  labels with `hgl-ai`, from what the hub mirrored. Diffs and history come from Git in
  the tree the bridge made.
- **ACCESS-3 — Writes are named operations** (*agreed* in the rule; the catalogue is
  *proposed*, §11.4). An agent asks for an operation; it never sends a GitHub request.
  Each operation has a fixed target and shape, is checked against the asking seat's
  role and task, stamped with seat, family and model, done once, and recorded.
- **ACCESS-29 — What the mechanism must do** (*agreed*, ruling A, §11.9). It works
  across several machines. Its purpose is first to take repeated, error-prone work
  from agents and do it one consistent way; security is good practice, not the
  driver. The mechanism itself may change by experiment.
- **ACCESS-4 — Where each credential lives** (*proposed* as the first implementation;
  ruling A leaves it to experiment).

  | Credential | Holder | Set up |
  | --- | --- | --- |
  | Read, for the mirror | coordinator, hub | once |
  | Write: every catalogue operation and the task branch pushes | each machine's bridge: its `[github] token_file`, the fleet bot's | once per machine, by `client install` when the machine is onboarded |
  | Merge | lander (unchanged) | once |
  | Train steps | train runner (§10.6, unchanged) | once |

  This is #497's shape, carried to every role: the bridge of the machine that has
  the tree commits, pushes and calls GitHub. No credential travels at run time and
  nothing is built on the hub for writes. The costs are the setup per machine and a
  token on each worker host; ACCESS-5 says what that token is exposed to until
  phase 2. Every bridge holds `token_file` today, so the first step adds no setup.
- **ACCESS-5 — What holds before a turn is confined** (*proposed*). On an unconfined
  login (every Linux host today) a turn runs as the bridge's user. It can read the
  bridge's `token_file` and hub key and another turn's endpoint token, and read and
  write the bridge's task records. There:
  - the launch policy (ACCESS-16) removes every credential a turn is *given*, and
    the shim refuses `gh`, so an agent following its instructions cannot call
    GitHub and one that tries by name is refused and reported;
  - a turn that goes and reads the token is not prevented, and the read itself is
    not seen. What is seen is narrower: API use of a fleet principal that no
    service or bridge counted, above 20 charged units a window, and only once that
    principal's alerts have started (ACCESS-18). A push over Git with the token is
    not seen by the ledger, and the seat is never named;
  - nothing tells a privileged seat (controller, triage, architect) from a worker
    of the same login. The bridge takes the role of the turn that asks from its own
    configuration, and that holds by convention only.

  Phase 2 closes all three (ACCESS-27). Until then the rule is taught, made the
  default and watched on such a login, and enforced on a Mac whose profile has
  dropped its GitHub grants.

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
  | The item an operation wrote | the bridge that wrote it asks for it (ACCESS-23); the operation's result already carries what was written | 10 s |
  | The task's issue and pull request at turn start | the bridge asks before it writes the prompt, waits 10 s at most, and otherwise names the stored age | 10 s |
  | Any item, on request | `--fresh`: once per item per 30 s, 30 an hour per seat | 10 s |
  | A closed item | its record at closing; comments on first request | on request |
  | Everything open | a full pass a day, which also finds deletions | 1 day |

  Every read prints the item's age; one older than 15 min is marked stale, as `prs` is.
  Webhooks are not used: the hub has no public endpoint.
- **ACCESS-8 — Budget** (*proposed*; the first numbers, to be replaced by hgl-ai#753's
  measurements). Per hour and rate-limit principal (ACCESS-18), in charged units: the
  mirror 1,500 GraphQL points and 500 counted REST calls;
  the bridges together 1,000 REST calls and GitHub's own limit on created content;
  turns none. 20% of each allowance stays reserved for landing (hgl-ai#698). Below the
  reserve the mirror stretches its 60 s pass to 5 min and refuses `--fresh`, and each
  bridge, reading `q.`, keeps Ready, receipt, approve, sendback and blocked and defers the rest.
  That throttle is the mirror's and the bridges' own level, shown in `q.`
  (ACCESS-18); it is not `HGL_STATE/hold` and never writes it. `gh land`, `gh merge-if-clean` and `gh train`
  refuse while `hold` is set (crates/hgl-ai/src/cmd/gh/crossing.rs), so a throttle
  that set `hold` would stop the landings the reserve is kept for. `hold` keeps its
  writers and meaning (ROLE-19); while it is set a bridge defers what the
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
  keys now written or the refusal. Limits are ACCESS-7's. A bridge asks the same
  way for the item it just wrote.
- **ACCESS-25 — Every other caller** (*proposed*). Commands and services that call
  GitHub today and are neither a catalogue operation nor the mirror:

  | Caller | Run by | Today | Becomes | Step |
  | --- | --- | --- | --- | --- |
  | `gh pick-worker` | triage, controller | REST: the issue, open pull requests, comments | `ix.`, `i.` and `c.` from `HGL_GH`; no call | 8, before triage's switch |
  | `gh tier REPO PR HEAD`; the coordinator at each Ready | controller; coordinator | REST: compare (files, renames, line counts), the label events for `risk-high` removals | the coordinator computes `df.` and `tier.` at that exact head, at each Ready and on a read request; the controller's verb reads them. The label write stays the coordinator's. `gh land` computes again where it runs | 8 |
  | `gh precheck`, the judgement run (crates/hgl-ai/src/cmd/precheck/judgement/evaluate.rs) | controller, with no checkout; the bridge's pre-check at Ready | `GhCli`: the pull request, then the compare of the reviewed `main` with the head, files and patches | `i.` for the head and base, and `df.` at exactly that `main` and head, asked for by a read request when absent. An incomplete record, or one for another `main` or head, is "incomplete comparison" and the run is unusable, as an incomplete compare is today; nothing is judged on part of a diff | 8 |
  | `build gate REPO PR` | controller | `GhCli`: the pull request's head | `i.` and `state get main`; the lander still checks the head at GitHub when it lands | 8 |
  | Builder `pr_ended` | builder service | REST: is the pull request merged or closed | `i.<repo>.<n>` state; the builder then holds no GitHub credential | 8 |
  | Bridge: removing a merged, clean tree (PROTO-25) | bridge | REST: the pull requests of a commit | `h.<repo>.<sha>` for the tree's `HEAD`; when that is not a pull request's head, `hb.` for the tree's branch and a local check that `HEAD` is an ancestor of that pull request's last head, fetched without a credential. A commit on no mirrored pull request is "none", as now | 8 |
  | `tree list --stale` (crates/tree/src/stale.rs) | any seat | every tree of `HGL_TREES`, fleet-wide, is stale when old or when its issue, or for a review tree its pull request, is closed; closure is asked of GitHub once per item | the age from the tree record, as now; closure from `i.<repo>.<n>` state, which the mirror keeps for closed issues too, so a young tree on another host whose issue closed with no pull request is listed. An item the mirror has not read is "not closed", as a failed call is today | 8 |
  | `gh train status` | controller | `GhCli` and a fetch: Ready candidates, `main`, the gate's evaluation and the landing plan (crates/gh/src/train.rs) | run by the controller's bridge, which has the clone and the credential (ACCESS-20); the answer is its result | 7 |
  | `hgl-ai status post`, the escapes count each 25 landings (crates/gh/src/review_record/report.rs) | controller | `configured_gh`: items labelled `escaped` | `ix.` for the label, `i.` for the title and body that name the landed pull request; no call | 8 |
  | Live `gh bump` | the owner, with the owner's sign-in (`owner_client`) | owner and fleet credentials | unchanged: a person's command, outside the catalogue (ACCESS-20) | — |

  No role switches (step 10) while a row its seats or its bridge use is not live.

### 11.4 Write operations

- **ACCESS-10 — The bridge carries every write** (*proposed*; ACCESS-4).
  - *The bridge* of the machine where the seat runs makes every GitHub call of the
    catalogue for that seat, with its `token_file`: what needs the task's tree
    (commit, merge of the base, push, pull request, Ready: #497, agreed) and what
    needs none (a comment, a label, a review, a sign-off, the controller's verbs).
    The calls are functions of `crates/gh` over the `Gh` executor (ACCESS-15); the
    bridge is their one caller.
  - *The coordinator* keeps the writes it makes today (the tier label, intake).
  - *The lander and the train runner* are unchanged (docs/protocol.md §8, §10.6).

  No hub service is added for writes.
- **ACCESS-11 — Asking** (*proposed*). A turn asks its own bridge on the private
  endpoint #475 gives each turn, with that turn's token. An `hgl-ai` verb in a turn
  sends the operation and the text the agent supplies, and nothing that names the
  seat, role or task.
  - The bridge takes the seat from the turn, the role from its own configuration,
    and the task, branch and head from its task record (ACCESS-19). It checks the
    operation's rule (ACCESS-13), then makes the calls.
  - A request carries an invocation id: random, made once when the command starts
    and sent again unchanged on every retry of that one command. The endpoint
    keeps it durably. A second run of the same command is a new id and a new
    intent. One id with other content is refused.
  - The result is returned to the command and written as `op.<user>.<id>` in a
    file-backed bucket `HGL_GH_OPS`: operation, seat, family, model, target, head,
    `done`, `refused`, `failed` or (a re-run, or an operation with a claimed
    identity, ACCESS-12) `indeterminate`, one
    bounded line, and GitHub's ids. `<user>` is the bridge's hub user. A refusal is
    the command's error, in the turn.
- **ACCESS-26 — The note after a GitHub step** (*proposed*; #500's order, for every
  such operation). Ready, Blocked, Done, a receipt, an approval and a sendback are a
  GitHub step and then a note. The bridge that made the step publishes the note.
  - It keeps the invocation through four marks in its task record: asked, GitHub
    step done, publishing, published. After a restart, and after a turn that ended
    in between, it goes on from its mark with no agent.
  - The note's body is the text used in the GitHub step, so the receipt in the
    note is the review that was posted.
  - The note's send id is derived from the operation's identity (ACCESS-12), so a
    repeat within PROTO-9's day is dropped by the stream. A receiving bridge also
    keeps the ids it has delivered in the task record and drops a later repeat.
  - The envelope's `issue` is bound as readers bind it today:

    | Kind | `issue` is | Why |
    | --- | --- | --- |
    | `ready`, `receipt` | the pull request's number | a receipt's JSON `pr` must equal it (`bind_receipt`, crates/gh/src/state.rs) |
    | `sendback`, `approved` | the task's number | the recipient's bridge makes or finds its tree by it |
    | `blocked`, `done` | the task's number | the task has no pull request, or the note is about the task |

  - The train's notes (`landed`, the merge handoff, a batch drop's `sendback`) are
    made where they are made today (crates/gh/src/train.rs, land.rs, batch.rs).
- **ACCESS-19 — Task authority is the bridge's task record** (*proposed*).
  - A task turn's target is its task's. The record is made from the assigning note
    the bridge took from the seat's inbox, whose sender and signature it checked
    (hgl-ai#473), and holds repository, issue, branch, base and, once opened, the
    pull request (#475). `HGL_TREES` is advertisement, not authority.
  - A review turn's target is the pull request, head and `main` of its `review`
    note. For a batch (PROTO-19) the note names the draft and its tip. The
    batch's state in `HGL_STATE` is writable by every seat's user, and ancestry
    cannot tell two pull requests at one commit apart, so neither admits a
    member. Members come from the signed assignment alone: a batch's `review`
    note lists each member, pull request number and head, inside its signed
    payload. A finding is admitted on a member only at a listed number and its
    listed head, which must also be an ancestor of the tip and not of the
    batch's `main`. Until the note carries that list, findings are admitted on
    the draft alone.
  - A task moves by a note, as today: an `assign`, a `sendback` to another seat
    (ROLE-15), the train's merge handoff. The recipient's bridge makes or finds
    its tree from the note. Nothing central refuses a late push from the former
    seat's bridge. The push rule bounds it (ACCESS-14): never forced, and only
    from the head that bridge last pushed, so once the new seat has pushed the
    late push is refused and reported to the controller, and nothing is rewritten.
  - A seat may hold two trees. Every task operation is for the turn's task; the
    agent cannot name another.
- **ACCESS-20 — The controller's operations** (*proposed*). The verbs keep their
  names. In a turn they go to the endpoint, and the controller's bridge runs them
  in its own process, with its credential, its clone and the locks each takes
  today: `approve`, `sendback`, `rerun`, `close`, `label`, `batch`, `pins`, `release
  watch`, `bump --dry-run`, the train's edits and `train status`,
  and `land` and `merge-if-clean` through the lander's helper.
  - The controller's process then holds no token. The bridge refuses these verbs
    to a turn whose seat it has not configured as controller (ACCESS-5 says what
    that is worth before phase 2).
  - A long action (`land` 50 min, `release watch` 2 h) runs while its verb waits,
    inside the turn, and a draining bridge waits for the turn. The landing intent
    and the train's `pending` make a restarted bridge finish it once, as today.
  - `release watch` may be detached (`--detach`, then `gh wait ID`) and then
    outlives its turn. Today its deadline is in memory and its result goes to its
    caller (crates/release/src/release.rs), so it gets a record. Before the command is
    answered the bridge writes `op.<user>.<id>` as `started`, with the repository,
    the commit, the deadline as an absolute time and its own instance as runner,
    and adds the id to `run.<user>`, the list of that user's running actions.
    - *The index.* Every change to `run.<user>` is a read of the list and its
      revision, the one id added or taken off, and a write that succeeds only at
      that revision; a loser reads again. So a start and a completion at once
      keep every other id. The bridge's user reads and writes its own `run.`
      key (ACCESS-24).
    - *Drain.* A draining bridge keeps a detached watch as it keeps a turn, and
      exits after it.
    - *Successor.* A bridge that serves the seat reads `run.<user>` (a computed
      key, no listing) when it starts and again every minute, not at start
      alone: a predecessor alive at the first look may die later. `gh wait ID`
      makes the same look for its id. For each id whose runner is no longer in
      `HGL_HOSTS` the bridge takes the runner field by compare-and-set, takes
      the lock the watch takes today, and watches until the original deadline,
      never a new 2 h. A watch keeps nothing between polls, so it resumes from
      what GitHub shows. A deadline that passed with no runner is `failed`,
      "deadline passed unwatched", with an alert to the controller.
    - *Result.* The runner writes the watch's summary and exit to the record and
      takes the id off `run.<user>`. `gh wait ID` reads the record, through
      whichever bridge serves the seat then.
  - A live `gh bump` needs the owner's sign-in (`owner_client`,
    crates/hgl-ai/src/cmd/gh/bump.rs) and stays the owner's own command.
  - Train steps on a timer stay the train runner's (§10.6).
  - On a single-user Mac the train runner alone calls the lander's helper
    (TIMER-17.5, control 5). A controller seat's `gh land` there goes to the runner
    as a request through the hub, and a worker's is refused. `merge-if-clean` and
    the train's edits reach the same helper and take the same route; the ruling
    names `land` alone, so that sentence is this section's proposal.
- **ACCESS-24 — Grants** (*proposed*). Every path is the JetStream API through a
  service the `HUB` account exports (crates/install/src/users/accounts.rs); no
  stream export, object store or push consumer is used. A KV read is a direct get
  of one named key (crates/bus/src/kv_read.rs). A record that belongs to one user
  (`rr.<user>.>`) is exported only as the direct get of that concrete prefix for
  that user, never through `Target::Keys { keys: ">" }` or a get by stream
  sequence, which on 2.15.3 lets one seat user read another's (r3's probe). The
  *public prefixes* of `HGL_GH` are every prefix of ACCESS-6's table but `rr.`,
  each exported as its own direct get. A grant is never the whole bucket with `rr.`
  denied: a deny overrides an allow and would close the user's own `rr.` too.

  | Hub user | May |
  | --- | --- |
  | A host's seat user `U` (bridge and turn) | publish `hgl.gh.read.U`; in `HGL_GH`, direct get of the public prefixes and of `rr.U.>`; in `HGL_GH_OPS`, write `op.U.>` and `sh.U.>`; read and write its own `run.U`, and `rerun.>`, `id.>`, `it.>`, `pend.>` and `cm.>`, with the stream info their compare-and-set needs; direct get of every `op.` and of `q.>`; publish `hgl.gh.led.U.>` on `HGL_GH_LEDGER`, and nothing else there: no holder reads the log |
  | `coord` | pull and acknowledge on the provisioned `gh-reads` of `HGL_GH_REQ`; read and write all of `HGL_GH`; in `HGL_GH_OPS`, write `q.>` and list and read `sh.>`; publish its own `hgl.gh.led.<coord>.>`; read `HGL_GH_LEDGER` by direct get of a sequence, alone; read and write its own checkpoints `lc.>`, by direct get of the named key; direct get of `it.>`, from step 4 to admit a decision note and from step 8 for the look at wanted state (ACCESS-12). No grant on `id.` or `pend.`, and no write of `it.` |
  | The train runner's user, the lander's | publish their own `hgl.gh.led.<user>.>`; in `HGL_GH`, direct get of the public prefixes |
  | `console` | read `HGL_GH_OPS` and the public prefixes through its own API (hgl-ai#148) |
  | `builder` | in `HGL_GH`, direct get of the public prefixes only. From step 2 until step 8 takes its token away it still calls GitHub (`pr_ended`), so for that interval it publishes its own `hgl.gh.led.<user>.>`, and reads nothing of the log: its restart needs only `start` (ACCESS-18) |
  | `viewer`, `slack`, `screen`, `screen-rules`, `precheck`, `precheck-rules` | nothing here |

  No user but the admin creates, updates or deletes a consumer or a stream. Under
  #479 a turn's own hub credential gets the reads of this table and none of its
  writes; until a host's turns hold it, they share the bridge's user and its
  writes here (ACCESS-27).
- **ACCESS-12 — Once** (*proposed*). Every comment, review and issue a bridge makes
  carries a hidden marker with the invocation id. Before it acts the bridge looks for
  the marker, so a crash between the GitHub call and the result finishes once
  (PC-10). What must happen once whoever asks is found by a second marker naming
  the operation's identity, so a second command is answered with the first one's
  result:

  | Operation | Identity |
  | --- | --- |
  | Ready, approval | pull request, head |
  | Sign-off | pull request, head, seat |
  | Review with its receipt | pull request, head, reviewer seat and reviewed main |
  | A sendback; Blocked; Done; a comment | the invocation (ACCESS-11): each command is its own, since each may rightly be sent again at one head |
  | The train's merge handoff | as the train's own id has it today (`sendback_id`, crates/gh/src/train.rs) |

  Two reviewers assigned one head each publish their own review and receipt; a replay
  of either finds its own marker. The markers are on GitHub, so they hold across
  machines and across a bridge's upgrade.

  **A claim before the call.** The marker alone does not serialize two bridges:
  during a transfer both can look before either has posted. So for an operation
  whose identity is shared (the first three rows) a bridge first creates
  `id.<identity>` in `HGL_GH_OPS`, a create that succeeds only while the key is
  absent, holding its invocation, its bridge instance and `claimed`. The claim
  moves one way, each state written and confirmed before the next step, as a
  re-run's record does below:

  | Stored state | Written | A successor, or a second asker |
  | --- | --- | --- |
  | `claimed` | at the create | known unsent. It waits; after 2 min, or when the holder's bridge instance is no longer in `HGL_HOSTS`, it may take the claim by one compare-and-set |
  | `sending` | by the holder, by compare-and-set on its own claim, immediately before the GitHub call. The only state from which a call is made | the call may be in flight at GitHub, or its holder paused and may yet send, whatever a timeout did. Nobody else ever sends for this identity. It looks for the marker |
  | `done` | with GitHub's ids and the result | is answered with that result |

  - A holder whose claim was taken fails its write of `sending` and makes no
    call. So a claim taken in `claimed` is posted by its new holder alone.
  - **`sending` closes the identity.** A claim that reached `sending` is never
    sent a second time, by a successor, a later command or the same seat: a
    holder that paused after the write may resume and publish at any time, and
    removing a second post would not undo its delivery. Only the marker shows
    it was posted, and nothing is posted then.
  - **`done` is the whole operation.** The marker proves the comment or review
    alone. The catalogue's other steps of that operation (ACCESS-13: a Ready's
    body, draft state and label; an approval's label and draft state) each set
    one *field* of the item. Before `sending` the holder's `op.` record holds
    the request with its text, which every bridge can read, and the claim
    records each step as it is applied.
  - **A later decision stands.** A field may be set again before an old claim
    is recovered: `work describe` rewrites the body; a `sendback`, which is
    allowed while a claim is pending, sets draft and takes the label off. So
    `it.<repo>.<n>` holds the item's *wanted state*: for the body, the draft
    state and each label, the value wanted, the operation that wants it and a
    sequence. Every operation that sets a field first writes itself there by
    compare-and-set. Whoever completes a claim, holder or reconciler, takes
    each step the claim has not recorded:
    - the claim's operation is still the field's last writer: the step is
      read back and applied where missing;
    - a later operation is: the step is recorded `superseded` and not applied.
  - **A look after every write.** GitHub has no conditional write, so that check
    cannot fence the call: an older writer may pass it, pause, and write after
    a newer decision has completed. So every write of a field is followed by a
    look. The writer reads `it.` again after GitHub's answer and, where the
    field's wanted value is no longer its own, applies the wanted value over
    what it just wrote. An obsolete write is so undone by the writer that made
    it. For a writer that stops between its write and its look:
    - the second look is owed durably, and its 2 min run from the write GitHub
      confirmed, not from the registration: a write sent at 0 may land at
      +110 s. With its registration in `it.`, and before its GitHub write, an
      operation adds a *check* to `pend.<seat>`: the item, the field and its
      sequence, *unarmed*. When GitHub's answer confirms the write the bridge
      arms it: due 2 min after that answer. An unarmed check is never made and
      never cleared;
    - a writer that stops before arming leaves the check unarmed. Its
      successor cannot know whether or when that write landed, so it arms only
      from a write of its own: it applies the field's wanted value again,
      which is safe to repeat, and arms the check from that answer;
    - the entry stays when the operation completes and leaves only when the
      look has been made at or after the time due. The bridge serving the seat
      reads `pend.` at start and every minute (below), so a successor finds a
      check its predecessor owed, armed or not, overdue or not, and makes it:
      it applies the wanted value where GitHub differs;
    - from step 8 the coordinator sets each `it.` record against the mirror
      every round and alerts on a field that differs in two rounds running,
      `GitHub differs from the recorded decision`.

    Before step 8 one case is left open and is stated as a limit: an obsolete
    write that lands after the check was made, from a writer that then stops,
    stands until the next operation on the item.
  - **Completion checks again.** A claim with every step recorded can still be
    overtaken. So `done`, and then the note, are each preceded by a read of
    `it.`: where a later operation holds the draft state or the label, the
    claim ends `superseded` and its note is not published, however many steps
    were recorded, and the controller is told. A superseded body alone leaves
    the Ready whole. Otherwise `done` is written when the marker and every
    step are confirmed; the claim carries the note as `owed`, the note is
    published with the posted text (ACCESS-26), and the claim is marked `sent`.
  - **A decision's note is admitted against the record.** That read cannot
    fence the publish either. So a `ready`, `sendback` or `approved` note
    carries the sequence its operation took on the draft state in `it.`, and
    the authority is that record, never what one inbox happens to have seen:
    inboxes are separate consumers, and a later decision may reach the worker
    before an earlier one reaches the controller. Whoever is about to act on a
    decision note (the controller's bridge, the coordinator's gate, the work
    seat's bridge) first reads the pull request's draft-state sequence in `it.`
    and drops a note below it, recorded as stale. An operation writes `it.`
    before its GitHub steps and its note, so the record is ahead of every
    note of a later decision, delivered or not. A Ready note that arrives
    after a same-head sendback registered, in any order of delivery, is not
    acted on.
  - **The train's and the batch's sendbacks have their own authority.** The
    train's merge handoff and a batch drop are `sendback` notes too, made
    where they are made today (ACCESS-26). They set no draft state, their
    senders have no write of `it.`, and they carry no sequence. Each carries
    the id its maker gives it today (`sendback_id`: pull request, head and
    merge target; the batch's drop of a member at its head). The receiving
    bridge admits one only when all three hold:
    - it is signed by the key of the component that publishes it. A merge
      handoff is the acting train's: the runner's or the lander's key, or the
      coordinator's where the repository has `coordinator_lands`. A batch drop
      is the controller's: `gh batch` runs in the controller's bridge
      (ACCESS-20), which builds the sendback and publishes it on the
      controller's connection (crates/gh/src/batch.rs), so it carries the key
      `[notes] keys` lists for the controller, and a runner's or lander's key
      on a batch drop is refused;
    - its maker's own record still names it. For a batch drop, the batch's
      state for that drop. For a merge handoff, the train's record in
      `HGL_STATE`, in any of three places:
      - the train's pending operation, written before the note is published,
        with that pull request, the two commits and the recipient. The train
        publishes first and marks the car as asked after (`remember_sendback`,
        crates/gh/src/train.rs), so for a note that arrives in between, and
        across a train restart there, `pending` is the only record that names
        it, and it is enough;
      - the car, marked as asked, with that pull request, head and target;
      - when the front car timed out and yielded while the recipient's bridge
        was away, the yielded entry (`left.yielded`), which keeps the
        requested head and base so that a merge-only Ready can restore its
        place.

      A handoff matching any of the three is owed and is admitted, once. One
      that none of them names, or whose head or target no longer match, is
      stale;
    - its id is not among those the task record has delivered: a replay is
      dropped.

    A `sendback` with neither a sequence nor such an id and signer is refused.
    A later decision by the controller is not blocked by a handoff, nor a
    handoff by it: they are judged by different records.
  - **The pending list comes first.** `pend.<seat>` lists a seat's identities
    not yet `sent` or `superseded`, and the field checks it owes (above),
    changed only by revision-checked writes, as
    `run.<user>` is (ACCESS-20). The order is fixed:
    1. the bridge adds the identity to the `pend.` list of the seat it asks for;
    2. it creates the claim, or takes one over. A takeover writes the new
       holder's seat into the claim as the responsible seat, in the same
       compare-and-set;
    3. immediately before `sending` it writes `pend.` of that seat again,
       stamping the entry with the claim's revision. It writes even when the
       entry is there, so that the list's revision moves after every
       acquisition.

    So no claim reaches `sending` unlisted, on a first claim or a takeover. An
    entry is taken off only when its claim is `sent` or `superseded`, when the
    claim names another responsible seat, or when no claim exists 2 min after
    the entry. A removal is fenced: the bridge reads the list and its revision
    first, the claim second, and removes by a write that succeeds only at that
    revision. A removal decided on a claim read before a takeover therefore
    fails on step 3's write; one that lands between steps 2 and 3 is undone by
    step 3, which adds the entry again before anything is sent.
  - **Who reconciles, with no new command.** The bridge that serves the
    responsible seat reads `pend.<seat>` at start and every minute. For each
    claim in `sending` it reads the item's comments or reviews with its own
    token, counted in the ledger (from step 8, the mirror's pages), and on the
    marker completes the operation as above. For a claim `done` with its note
    still `owed` after 2 min it publishes the note, whose id comes from the
    identity, and marks it `sent`. Every asker makes the same look. The
    coordinator has no part and no grant in this.
  - **The timeout only alerts.** With no marker 10 min after `sending`, the
    reconciling bridge sends the controller one alert naming the identity, and
    the command's result is `indeterminate` (ACCESS-11). The claim stays
    `sending` and on the list, looked at every 10 min, so a completion however
    late is still recognized.
  - **Going on without it.** Work continues only under another identity: a new
    head for a Ready or an approval (the controller's `sendback` is its own
    invocation and is not blocked), another reviewer or `main` for a review.

  This is how a successor finishes a predecessor's Ready after a handover.

  A re-run has no comment to mark, so the bridge's record decides whether it may
  call, and what GitHub shows never does. The records are in `HGL_GH_OPS`, so two
  bridges asked for one head (the work seat's and the controller's) share them. Neither a run's attempt nor a job's id and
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
  | `intended` | first, before anything is sent | known unsent: the bridge writes `sending` and makes the call. The only state from which a call is made | as the call ends |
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

  An operation at a head is refused when the pull request's head differs (PC-1). The
  bridge writes the runtime tag and seat (WORK-4) itself. The first words `Claimed`,
  `Ready:`, `Blocked:`, `Sent back:`, `Approved:`, `Landed:`, `Done:` and the sign-off
  line are made only by their own operation, and a free comment starting with one is
  refused: the gate reads a line a program wrote.
- **ACCESS-13 — The catalogue** (*proposed*; the free comment is *agreed*, ruling B).
  In a task turn the target is the task's; the agent names none. A *work seat* is the
  seat a task record (ACCESS-19) names for a task with a tree and a branch, whatever
  its role: an implementor, or an architect assigned a design. The `work` verbs and
  `ready` are admitted by that record, not by the role. Each operation is done by the
  asking seat's bridge unless the last column names another.

  | Operation | Asked with | Who | Done by |
  | --- | --- | --- | --- |
  | Claim: comment, label | (tree creation) | — | |
  | Commit | `work checkpoint`, turn end | work seat | |
  | Push the task branch, never forced (ACCESS-14) | (after a commit) | — | |
  | Open the draft pull request; title, `Closes` | (first push) | — | |
  | Description | `work describe` | work seat | |
  | Ready: body, out of draft, comment, label, then the note | `note send --kind ready` | work seat | |
  | Blocked: comment, label, then the note | `note send --kind blocked` | any task seat | |
  | Done: comment, then the note | `note send --kind done` | any task seat | |
  | Reply on a thread of the task's pull request, or for a batch review of a member's; resolve | `work reply THREAD --body-file F [--resolve]` | work seat, reviewer | |
  | Re-run failed Actions jobs at the pushed head, twice a head and job at most (ACCESS-12) | `work rerun [CHECK]` | work seat | |
  | Review at the assigned head (body, inline findings), then the receipt. For a batch: one receipt at the draft's tip, and its findings posted on each member named, at that member's head | `note send --kind receipt --body-file R [--findings-file F]`; each finding in `F` names its pull request, the draft's or a member's | reviewer | |
  | Comment on any mirrored issue or pull request, stamped with the seat | `gh comment REPO N --body-file F` | any seat; 10 an hour per seat and item | |
  | An owner ruling, quoted from the thread record | `thread post ID REPO N` | any seat | |
  | New issue, unlabelled (ROLE-13) | `gh issue new REPO --title T --body-file F` | any seat | |
  | New issue with labels; edit title or body | `gh issue new ... --label L`, `gh issue edit REPO N` | triage, architect, controller | |
  | Close as duplicate or done; reopen | `gh issue close\|reopen REPO N [--duplicate-of M]` | triage, controller | |
  | Labels | `gh label REPO N --add L --remove L` | triage: work labels on issues; controller: any; any seat: add `risk-high` only | |
  | Sign-off at a head | `gh signoff` (exists) | architect | |
  | Approve, sendback: comment, draft, label, then the note | `gh approve`, `gh sendback` (exist) | controller | |
  | Re-run checks at a head; close a pull request | `gh rerun REPO PR HEAD [CHECK]`, `gh close REPO PR` | controller | |
  | Batch open and drop, pins, release watch, the dry run of a bump | `gh batch`, `gh pins`, `gh release`, `gh bump --dry-run` (exist) | controller | |
  | Land, merge-if-clean, the train's edits | `gh land`, `gh merge-if-clean`, `gh train` (exist) | controller | its bridge, through the lander's helper |
  | A train step on a timer; the merge handoff | (a train pass) | — | train runner (§10.6); the coordinator where the repository has `coordinator_lands` |
  | Bot request | `gh bot request` (exists) | controller | owner bot worker (unchanged) |
  | Tier label | (each Ready) | — | coordinator |
  | A live bump | `gh bump` (exists) | the owner, with the owner's sign-in | the owner's own command |

  Ruling B (HPH, 2026-12-03, thread `q-4ecaeb8c`): "accept a: Any seat on any
  mirrored issue or pull request, stamped and limited". A comment never carries a
  reserved first line (ACCESS-12). The limit is a reservation made before the
  post, not a count of results:
  - `cm.<repo>.<n>.<seat>` in `HGL_GH_OPS` holds that seat's slots on that item:
    for each, the invocation id, its state and that state's time.
  - What counts toward ten:

    | Slot | Counts |
    | --- | --- |
    | `reserved`: taken, nothing sent | for 10 min from the reservation, then it is gone |
    | `sending`: written by compare-and-set on a live `reserved` slot immediately before the call | until it is resolved, however long: by GitHub's refusal, or as `posted`. No timeout frees it, since the call may still publish |
    | `posted`, with the comment's creation time from GitHub | for one hour from that publication, never from the reservation |
    | `released`: GitHub answered the call with a refusal | not at all |

  - Before posting, the bridge drops what no longer counts, refuses when ten
    remain, and otherwise adds its own `reserved` slot, all in one
    compare-and-set; a loser reads again. With nine counting and two commands at
    once, one takes the tenth and the other is refused.
  - A call is made only from `sending`. A command whose `reserved` slot has gone
    reserves again, under the limit.
  - A `sending` slot with no answer is resolved by the invocation's marker
    alone: found, it is `posted` at the comment's creation time and nothing is
    posted again. Until then it stays charged, so a late original can never be
    the eleventh. The serving bridge looks every minute, through `pend.<seat>`
    as for a claim (ACCESS-12), and alerts the controller once at 10 min.
    Capacity returns only on a definitive refusal or one hour after a confirmed
    publication.
  - The key is computed from seat and item, so a bridge that replaces another
    needs no listing.

  `thread post` builds the quote (handle, date, words, thread id) from the hub's thread
  record, so an agent cannot write owner words (PROTO-3). Nobody but the owner removes
  `risk-high`. An operation not in the table does not exist; a missing one is an issue,
  not a workaround.
- **ACCESS-14 — A push** (the bridge's direct push is *agreed*, #498; the four
  states are *proposed*). The bridge pushes the task branch from its
  tree, never forced, as a compare-and-set from the head it last pushed (`old`, or
  `none` for a new branch) to the new commit:

  | Remote branch | Result |
  | --- | --- |
  | at `new` | `done`, nothing pushed: an earlier attempt's push succeeded before its result was stored |
  | at `old` | pushed with `--force-with-lease=<branch>:<old>`, which only moves the branch from `old`; `new` descends from `old`, so nothing is rewritten |
  | absent, and `old` is `none` | created by the same form with an empty expected value, so only while it is still absent |
  | anything else, an existing branch for `none` included | refused, naming `old`, `new` and the remote commit |

  **No forced push, and so no rewind.** After three failed resets the train
  asks the author's seat to move the branch from the train-built head back
  to the car's own head with an exact lease (`ask_author_for_reset`,
  crates/gh/src/train.rs, #782). An author in `deny` cannot push, and the
  table above refuses a rewind, so that request has no one to carry it out.
  This design does not answer it. The protocol is its own design, hgl-ai#860
  with docs/design-train-reset.md, agreed (HPH, 2026-12-04, thread
  `q-a27f9b7a`) and not live. It needs the decision records of step 4
  (ACCESS-11's result record, ACCESS-12's claims and `it.`) and adds the
  controller's own decision record to them, as the authenticated history of
  what the controller approved. Until #860 is live:
  - no implementor role of a repository with a train switches to `deny`
    (step 10). `doctor` reports such a role in `deny` as an error and its
    bridge does not start turns for it;
  - those roles stay in `observe`, where the agent still makes the train's
    reset as today;
  - nothing in this design makes a forced push, reads a reset's result or
    adds a grant for one.
- **ACCESS-15 — GitHub steps are a library** (*proposed*). Every GitHub step of
  #498 to #502 and of this catalogue is a function in `crates/gh` over the `Gh`
  executor, called by the bridge. A later change of carrier (ACCESS-28) then
  changes the caller only.

### 11.5 Roles

| Role | Reads | Writes | Loses |
| --- | --- | --- | --- |
| Implementor | `work status`, `gh show` of its issue and pull request, `gh log` | `work checkpoint`, `describe`, `reply`, `rerun`; `ready`, `blocked` | `git push`, `gh pr`, the Ready comment and labels (#503 is replaced: no credential, not a narrower one) |
| Reviewer | `gh show --threads --checks` of the pull request; the diff from its tree | the receipt with its findings; `work reply` | `gh pr review`, thread calls |
| Triage | `state get backlog`, `gh list`, `gh show`, `gh pick-worker` (from the mirror, ACCESS-25) | `gh label`, `gh issue new\|edit\|close`; `assign` notes | `gh issue`, `gh label` |
| Architect | `gh show`, `gh list` | `gh issue new\|edit`, `gh comment`, `thread post`, `gh signoff`; on an assigned design it is the work seat: `work checkpoint`, `describe`, `reply`, `rerun`, `ready` | `gh issue`, `gh pr`, `git push` |
| Controller | `state get prs`, `gh show`, `gh pick-worker`, `gh tier`, `gh precheck` and `build gate` (all from the mirror, ACCESS-25) | the existing `gh` verbs, `gh label`, `gh rerun`, `gh close`; not a live `gh bump` | the token in its process; its verbs keep their names |
| Bridge | `HGL_GH` for the title, the task's pull request and heads, and `h.` and `hb.` for a merged tree (PROTO-25); `i.` state for `tree list --stale` | every catalogue operation of its seats | its REST reads; it keeps `token_file` |
| Builder | `HGL_GH` for whether a pull request ended | — | `token_file` |

An interactive seat's verbs make the same requests under ACCESS-21. Checks against
GitHub that a controller verb makes today (the head for `approve`) move with the verb
into the bridge.

### 11.6 Rollout

Two phases, in the order of ruling C (§11.9): the bridge performs the operations;
then turns are confined. Each step keeps `main` working and can be turned back until
step 14. The design of step 12 may start at once; only its rollout waits.

| Step | What lands | Depends on |
| --- | --- | --- |
| | **Phase 1: bridge operations** | |
| 1 | The rule in docs/roles.md (ROLE-21) and here (landed, PR #758) | — |
| 2 | The canary in `observe` (ACCESS-17, ACCESS-18). `HGL_GH_OPS` and `HGL_GH_LEDGER` are provisioned with it: the `gh` shim counts by seat and verb (`sh.`); services, bridges and, until step 8, builders publish their requests and samples to the log; the coordinator writes the selected sample (`q.`) and compares, measuring only. It needs no mirror. It measures hgl-ai#753 and lists what the catalogue must cover | hgl-ai#749 for provisioning |
| 3 | Implementor: #475, then #498 to #502 as agreed; `work rerun`; #504 | #497's slices |
| 4 | The catalogue for every seat, through the endpoint: `comment`, `issue new`, `label`, `thread post`; the markers, the claims, the comment slots and the result record (ACCESS-11 to ACCESS-13); the turn audit sent to the endpoint (ACCESS-27) | #475; 2 |
| 5 | Reviewer: the review with the receipt, `work reply`. A batch's findings on its members wait for the member list in the signed `review` note (ACCESS-19); until then they are admitted on the draft alone | 4 |
| 6 | Triage and architect: `issue edit\|close`, `signoff` | 4 |
| 7 | Controller: its verbs run in its bridge (ACCESS-20); the token leaves its process | 4 |
| 8 | The mirror: `HGL_GH`, the 60 s pass, read requests (ACCESS-23), `gh show`, `list`, `log`; every row of ACCESS-25. Beside steps 3 to 7, not after them | hgl-ai#749; hgl-ai#141 for `rr.` |
| 9 | Per role, as soon as its row of 3 to 7 and step 8 are live on every host: the skill and prompt for that role stop naming `gh` and Git remotes and name the `hgl-ai` verbs. Order: reviewer, triage, implementor, architect, controller | 3–8 |
| 10 | Per role and host, when the role has had step 9 and its two shim counts (ACCESS-17) have then been zero for 3 days: `deny` (ACCESS-16). An implementor role of a repository with a train also waits for hgl-ai#860 to be live, which itself needs step 4's decision records (ACCESS-14), and for every car of that train to have its approval's evidence at its own head (docs/design-train-reset.md, decision 2); until then it stays in `observe` and `doctor` refuses it `deny`. When every role of a login is in `deny`, the login's own `gh` sign-in and Git credential entry are removed and the token is in the bridge's `token_file` alone. #503 is replaced by this step | 9 for the role |
| | **Phase 2: isolation**, per host once every role there is in `deny` | |
| 11 | macOS: the seat profile drops its grants of the `gh` directory and `token_file` and denies the bridge's private state (ACCESS-27) | 10 on that Mac; hgl-ai#404; hgl-ai#479 or an equal turn credential |
| 12 | Design: Linux seat containers under rootless Podman with a file system the bridge supplies; revises hgl-ai#384 and hgl-ai#390 (ACCESS-27) | — |
| 13 | Linux: seats run in those containers, per host, by step 12's slices | 10 on that host; 12; hgl-ai#479 or an equal turn credential |
| 14 | `deny` is the default and `agent` is removed; `doctor` fails on any credential a turn or session can reach on a platform whose confinement has landed; doc sweep (docs/work.md §2, docs/protocol.md PROTO-1, docs/install.md) | 10 everywhere; 11, 13 |

The zero count in step 10 is measured after the instructions changed, so it shows the
new instructions suffice. ACCESS-22 says what it does not show. "Seen working" for
phase 2 on a host is: every role there in `deny` for 3 days with both shim counts
still zero. The ledger adds to that only where it speaks. Its state for a principal
is `unmeasured`, `measuring` (no baseline yet, so no alert can come), `active,
quiet` or `active, alert` (ACCESS-18), or `incomplete`. `unmeasured`, `measuring`
and `incomplete` are not quiet: they neither advance a host nor hold it back. `quiet` before a host is isolated
is `unattributed`: agreement of totals, not proof of who called. `active, alert` holds back every host of that principal until explained.

- **ACCESS-16 — What `deny` does** (*proposed*). `[bridge.github] <role>` is `agent`
  (today), `observe` or `deny`, per host. It is the launch policy: what a turn is
  given. What a turn can reach besides is confinement (ACCESS-27), and until that
  lands on a host `doctor` reports its `deny` roles as "unconfined" (ACCESS-5), as a
  warning.

  In `deny`, for that role's turns:
  - The environment is an allowlist for every launch, on Linux too. Today
    `AgentEnv::Provider` on Linux is a denylist (crates/seats/src/proc.rs) and a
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
  - The shim refuses `gh` (ACCESS-17).
  - The bridge runs the probe's first part (ACCESS-17) in the turn's own launch and
    does not start the seat when it finds a credential the launch was given.

  Roles of one login may differ: each launch has its own empty `GH_CONFIG_DIR`, so
  the login's sign-in can stay for a role still in `observe`. Turning back before
  step 14 is setting `observe` and, where it was removed, signing the login in again.
- **ACCESS-21 — Interactive sessions** (*proposed*). `hgl-ai agent start`
  (crates/install/src/agent.rs) starts the runtime in tmux with a few variables added
  to whatever the tmux server holds; it never passes `AgentEnv`.
  - **One policy.** The environment policy, the probe and the shim move out of the
    bridge into a crate both launchers use. `agent start` runs the runtime under a
    cleared environment built from that policy (not `new-session -e` on top of the
    server's), with the shim first on `PATH`, the empty `GH_CONFIG_DIR` and the
    bridge-style Git configuration, and inside the seat's confinement where the
    host has one.
  - **A session keeper.** An interactive seat has no bridge. `agent start` starts a
    keeper beside the runtime, outside the seat's confinement. It gives the session
    the endpoint a bridge gives a turn (ACCESS-11), with the same library, the
    machine's `token_file`, the invocation ids and the marks of ACCESS-26. It
    writes nothing in `HGL_HOSTS`: a seat listed there reads as served by a bridge,
    and `note wait` would refuse it (crates/bus/src/hosts.rs).
  - **Check at launch.** In `deny`, `agent start` runs the probe in that launch and
    refuses to start when it finds a credential the launch was given, a synthetic
    inherited one included.
  - **Existing sessions.** A session records the policy it was started under in a
    tmux session option. `agent attach`, and `note wait`, `note peek` and every asking
    verb run inside a session, refuse one started under an older policy and say to
    stop and start it; `doctor` fails on one.
  - **Limit.** A model CLI a person starts by hand in their own shell, with their own
    sign-in, is outside the fleet: it has no seat, and the seat verbs refuse a process
    that carries `HGL_AI_SEAT` without the session's policy record.
- **ACCESS-27 — Confinement** (the direction is *agreed*, ruling C; what follows is
  *proposed*, and on Linux its detail is step 12's design). HPH, 2026-12-03 (thread
  `q-28dea0f6`): "use pods to create the secure environments and have the bridge
  supply / populate the file-system they see. On Mac the equivalent is the
  appropriate seatbelt profile." No role gets an OS account of its own: "I am not a
  fan of the multiple user-account approach".
  - **Linux.** A seat's turn runs in a rootless Podman container the bridge starts.
    The bridge runs outside it and supplies what the turn sees:

    | The turn sees | Supplied as |
    | --- | --- |
    | The task's checkout (`$HGL_AI_TASK_DIR/src`) and its scratch subdirectories (temporary files, build directory, build logs) | read-write mounts, each its own; nothing else is writable |
    | The runtime's own state and model sign-in, of that seat alone | a mount |
    | Toolchains, `hgl-ai`, the model CLIs | the pinned image (hgl-ai#384) |
    | Git for reading | a Git view of its own task, made by the bridge, read-only. The checkout is a linked worktree of the one clone a host keeps per repository (§5), and that clone's common directory holds every sibling worktree's index, `HEAD`, refs and unpushed objects, so the clone is never shown. The view is a separate Git directory holding the turn's own `HEAD` and only the revisions its assignment needs: the task branch, its base and, for a review, the assigned head and `main`, fetched into it by the bridge. After each commit the bridge makes, and before `work checkpoint` returns, it refreshes the view's ref and the turn's scratch index together: with the ref alone, `git status` would show the committed edit as changed. The launch sets `GIT_DIR` to the view, `GIT_WORK_TREE` to the checkout and `GIT_INDEX_FILE` to a copy in scratch, so `git status`, `log` and `diff` work and write nothing the bridge uses. The turn cannot write objects, refs, configuration or hooks |
    | Its endpoint and that turn's token | placed by the bridge for that turn |
    | Hub reads, `ask`, `thread`, `build` | the turn credential of hgl-ai#479, which publishes no note |
    | Git identity with no helper; a push address that refuses | bridge-written (ACCESS-16) |

    It never sees `token_file`, the bridge's hub key or configuration, the login's
    home, another seat's tree, state or endpoint, or the engine's socket. Nor
    the rest of its own task directory: the task record (ACCESS-19), the
    recovery marks (ACCESS-26) and the turn's lock stay the bridge's, neither
    readable nor writable from the turn.
  - **The turn audit.** An `hgl-ai` command in a turn appends its typed action
    (a decision, a status, a note, a GitHub write) to `turn-audit.jsonl` at the
    task's root, and the bridge merges the file into the turn record at the
    turn's end (hgl-ai#728, crates/hgl-ai/src/cmd/audit.rs). A confined turn
    cannot write there. So from step 4 an action is sent to the turn's endpoint
    and the bridge appends it to the turn record itself; the catalogue's
    operations it records as it performs them. The file, its reader and its
    reset go with the last command moved, before step 11 or 13 on any host. A
    send that fails still never fails the command; the bridge counts it.
    hgl-ai#390 as written puts the bridge and its token volume inside the seats'
    container; step 12 revises it. Container lifetime (per turn or per seat),
    upgrades, images, `cap` inside and the network are that design's.
  - **macOS.** The seat's Seatbelt profile, as today, without its grants of the
    `gh` directory and `token_file`, and denying the bridge's private state as
    TIMER-17.2 and 17.3 have the services' keys. As on Linux, it allows writing
    to the checkout and the scratch subdirectories only, allows reading the
    task's Git view without writing it, and denies the clone, with every
    sibling worktree's state, the task record, the marks and the lock. The bridge stays a login item outside
    Seatbelt. The profile check proves each denial before a seat starts.
  - **What it closes.** The three limits of ACCESS-5. A confined turn can reach
    only its own endpoint, so the role the bridge has configured for that turn's
    seat is the role that asks: a privileged seat is told from a worker with no
    account and no key of its own.
  - **The hub credential too.** Confining files does not narrow hub grants:
    ACCESS-24 gives the user a bridge shares with its turns the writes to
    results, ledger entries, claims, slots and re-run state. A host is isolated only
    when its turns also hold the turn credential of hgl-ai#479, or an equal one
    with ACCESS-24's reads and none of its writes, and cannot read the bridge's.
    Steps 11 and 13 require it.
  - **Proof.** The probe's second part (ACCESS-17) passes; a write to `op.`,
    `id.`, `it.`, `pend.`, `cm.`, `run.` or `rerun.`, and a publish on `hgl.gh.led.>`, with
    the turn's credential are refused; and from
    step 14 `doctor` fails where either does not hold.
- **ACCESS-28 — A later experiment: custody on the hub alone** (*proposed* as an
  experiment; not scheduled). One hub service, a gateway, would make every GitHub
  call; a task branch push would travel to it as a Git bundle; it would keep task
  records with generations, and the controller would ask the train runner on a
  channel of its own. Then one credential sits in one place, no machine needs a
  GitHub setup, and authority is checked centrally. It costs a service, the bundle
  transport and those records. Its design is §11 as PR #758 merged it
  (docs/design.md at aaec99e9: ACCESS-10, 11, 14, 19, 20, 24 and 26 there). Phase 1
  decides whether it is worth trying: the setup cost per machine, late pushes
  refused under ACCESS-19, and ledger alerts. ACCESS-15 keeps the change to the
  caller.

### 11.7 Canary

- **ACCESS-17 — Three checks** (*proposed*).
  1. *Probe* (it cannot), in two parts, inside the same launch as a turn.
     - *Given:* no token variable, `gh auth token` fails, `git credential fill` for
       `github.com` gives nothing. `gh` here is the real program, by the absolute
       path the launcher resolved with the shim's directory left out: through
       `PATH` the probe would meet the shim, which refuses in `deny` and would pass
       a host that still has a sign-in. It must pass for a role in `deny`.
     - *Reachable:* the bridge's `token_file`, the login's `gh` directory, the
       bridge's hub key and another turn's endpoint token cannot be read. It is
       tested by trying, as the launch's own user inside its confinement. It passes
       only where a turn is confined (ACCESS-27).

     Run by `doctor`, by the bridge at start and by `agent start`.
  2. *Shim* (it tried). `gh` first on a turn's `PATH` is an `hgl-ai` shim. In
     `observe` it records seat, role, task and the verb, counted in
     `sh.<user>.<role>.<day>` in `HGL_GH_OPS`, and runs the real `gh`. In
     `deny` it refuses and names the `hgl-ai` verb to use. One alert a seat and turn
     to the controller: `agent called GitHub`.
     - *The verb* is taken after leading flags and their values are dropped (`gh -R
       owner/repo pr view` is `pr view`): the first two words that are `gh`
       commands, from a fixed list, else `other`. No flag, value, path or text is
       recorded (PC-4).
     - *Two counts.* `hgl-ai`'s own commands in a turn still call `gh` until step 8
       moves them (`GhCli`, `program: "gh"`, crates/gh/src/exec.rs). They call the
       real program by its absolute path and are counted by `hgl-ai` itself under
       `tool`, by command; the shim counts `agent`. Step 10 needs both at zero: the
       agent count shows the agents stopped, the tool count that no `hgl-ai` verb
       of the role still needs GitHub from inside a turn.
  3. *Ledger* (something did). ACCESS-18.
- **ACCESS-18 — The ledger** (*proposed*).
  - **Unit.** GitHub counts per rate-limit principal (a login, or an app
    installation), per resource (`core`, `graphql`, `search`) and per reset window.
    Two tokens of one login are one principal and share one `used`. REST charges one
    per counted response and nothing for a 304; GraphQL charges points. So the ledger
    is kept by principal, resource and window, in charged units, never by token or by
    call.
  - **One ordered log, no clocks.** Counters on several hosts cannot be paired
    with a sample by time: two clocks each within tolerance of the hub can
    still put a later charge before an earlier sample. So every entry goes into
    one file-backed hub stream, `HGL_GH_LEDGER`, on the subject
    `hgl.gh.led.<user>.<principal>.<resource>`, which that user alone may
    publish. The stream's sequence is the one order used. Entries are kept 2 h.
  - **Holders.** The registry lists, per principal, the hub users that hold a
    token of it, written by the admin when a machine or service is set up
    (ACCESS-4). An entry for a principal from a user not listed is ignored and
    reported. A holder names its principal from the login its token reports at
    start. A builder is a holder while it still calls GitHub, from step 2 to
    step 8 (ACCESS-24).
  - **A request is two entries.**
    - `out`, with an id and the request's *bound*, published and confirmed
      before the request is sent. The bound is a proven most, never an
      estimate: 1 for a REST request; for a GraphQL query none is known, and the
      entry says `unbounded`.
    - `conf`, with the id, what GitHub's answer charged (0 for a 304 or an
      uncharged answer), the reset the answer names, and what that answer's
      headers report for the principal: limit, used, remaining. Or `unsent`,
      when the holder knows the request never left.

    GitHub charged the request somewhere between its two entries.
  - **A holder that starts** publishes `start`. Every `out` of that user before
    it with no second entry is *unsettled* from then on: sent or not, charged
    or not, in this window or the next. Recovery so needs no read of the log,
    and no holder has one.
  - **Samples.** GitHub reports use only to the credential that asks: the
    coordinator cannot read a second login's or an installation's by naming it.
    So each holder samples its own principal, every 60 s at least. A sample is
    the `conf` of one request, and its lower bracket is that same request's
    `out`, which the hub acknowledged before the request left: the observation
    lies between that request's two entries. A `conf` is built only from the
    answer to the request its id names; nothing kept from an earlier answer is
    ever published as a sample. An answer's headers speak for one resource
    only, the request's own. So every holder also asks the rate-limit endpoint
    (documented as uncharged) every 60 s, busy or idle: its answer's body
    reports every resource apart (`core`, `graphql`, `search`), each with
    limit, used, remaining and reset. That request is one `out` of bound 0 and
    one `conf`, on the resource token `rate`; the `conf` carries one
    observation per resource, all bound to that one request and its bracket,
    and the coordinator folds each into its own resource. Its charge is zero
    and is counted once, in no resource. A sampled request's own charge is in
    the `used` it reports, so it counts as before. Freshness is kept per
    principal and resource, never per principal: a resource with no
    observation of its own younger than two rounds is `unmeasured`, whatever
    other resources of that principal report.
  - **Compare.** The coordinator, alone, reads the log, by direct get of a
    sequence, and judges each sample one round after it, when most requests
    near it have their second entry. It takes a trusted sample where there is
    one and writes it as `q.<principal>.<resource>` in `HGL_GH_OPS` with its
    publisher. For that sample, each request of the principal's holders is one
    of three, by sequence alone:

    | The request | Is |
    | --- | --- |
    | `conf` before the sample's `out`, naming the sample's reset; and the sampled request itself | *before*: charged when GitHub was read. It counts in `lo` and `hi` at its charge |
    | `out` after the sample's `conf`; or `unsent`; or `conf` naming another reset | *outside*: in neither |
    | anything else: the two overlap the sample, or it is unsettled | *open*: it counts in `hi` only, at its charge if it has a `conf` by now, else at its bound |

    The use nobody published lies between `used` less `hi` (its least) and
    `used` less `lo` (its most).

    | The round | When |
    | --- | --- |
    | *excess* | the least is above 20 units: no order of events explains it |
    | *quiet* | the most is at or below 20 units |
    | `incomplete` | between; or an open request is `unbounded`, so that `hi` has no value and no excess can be claimed |

    An excess in two rounds running, or at a window's close, is the alert
    `GitHub calls outside the services`, to the controller and the owner's
    feed, once per incident. Requests published after the sample's `conf` are
    outside, so later traffic is never set against an earlier sample.
  - **Verdict and coverage are two things.**
    - A sample's verdict comes from its bounds. It is `incomplete` for three
      reasons only: the bounds straddle 20 units; an open request is
      `unbounded`; or the log has a gap in the sample's window (*Restart*).
      Lateness is not one: a late `conf` only makes a request open.
    - Coverage is what no sample speaks for. The stretch from a window's last
      sample to its reset is the *uncovered tail*, reported with its length
      beside the window's verdicts and changing none of them.
  - **Restart.** The coordinator keeps no ledger state in an acknowledgement; it
    has no consumer on the log. Its state for a principal and resource is the
    log folded up to one sequence, and it stores exactly that as
    `lc.<principal>.<resource>` in `HGL_GH_OPS`: the sequence, the window's
    confirmed charges, the open and unsettled ids, the baseline sample, and the
    verdicts so far with the count of excesses running. It reads on from the
    stored sequence, so an entry is folded once whichever side of the write
    the coordinator stopped. With no checkpoint it replays from the first
    entry kept. What is older than the 2 h kept and in no checkpoint is a gap:
    the window it touches is `incomplete`, and a baseline lost with it is
    taken anew.
  - **Across a reset.** A `conf` belongs to the window its answer names. An
    unsettled request whose `out` precedes a reset may have been charged in
    either window: it is open in both, at its bound, and an `unbounded` one
    leaves both `incomplete` from its `out` on.
  - **Baseline.** A principal is watched from the time the last role that used one
    of its credentials in a turn is in `deny` on every host. The baseline is
    kept per resource: the first observation of that resource after the
    switch. In the window it falls in, a later sample
    whose `out` follows the baseline's `conf` is judged as a difference of the
    two: `used` now less `used` then, against what was charged between them.

    | The request | Is |
    | --- | --- |
    | the baseline's own | *outside*: its charge is already in the baseline's `used` |
    | the later sample's own | *between*, at its charge: it is in the later `used` and not in the baseline's |
    | any other with `out` after the baseline's `conf` and `conf` before the later sample's `out` | *between*, at its charge |
    | any other that overlaps either sample's bracket, or is unsettled | *open*: in `hi` only |

    The same least, most and three verdicts follow. So a request outstanding
    at the switch is open, not assumed charged on either side, and neither
    sample's own charge is counted twice or left out. A later sample whose
    bracket overlaps the baseline's is not judged against it. Later windows
    start from zero. Before the baseline the ledger measures and raises no
    alert.
  - **State.** Per principal and resource, shown by the console and `doctor`:
    `unmeasured` with no fresh observation of that resource; `measuring` before
    the baseline; then `active, quiet` or `active, alert`, and `incomplete` for
    a round or window with no verdict. A principal the fleet shares is
    `measuring` until its last role on its last host is in `deny`.
  - **The principal's summary** is its resources' states, each named. It is
    `quiet` only when every resource is; with any resource `unmeasured` or
    `incomplete` it is `partial`, naming them, and never plain `quiet`. So
    rate-limit polls that fail while core answers keep arriving show as `core:
    active, quiet; graphql, search: unmeasured`. A resource `unmeasured` for
    five rounds while its holder is live is one alert to the controller,
    `GitHub use not sampled`. When polling resumes, the first observation is
    judged as any sample of that resource is: in the baseline's own window as
    a difference from the baseline, open requests included, and from zero
    only in a later window. A stall does not lose the baseline, which is kept
    per principal and resource. Where a reset fell in the gap, the old
    window's tail is uncovered.
  - **What quiet proves.** `quiet` says the published and the reported totals
    agree. Who published is a further question. A publisher is *trusted* when
    it is a service's own user, or a bridge's on an isolated host, where turns
    hold the turn credential (ACCESS-27). Until then a turn shares its bridge's
    user and could publish what it spent itself, or a sample that hides it. So
    the state carries `attributed` only when the selected sample is trusted
    and every entry of that principal in the window is; a window with no
    request at all still needs the trusted sample. Otherwise it is `active,
    quiet, unattributed`, naming the sample's publisher: the totals agree, and
    nothing is claimed about who made the calls.
  - It needs no host privilege. Once active it sees API use of a fleet principal
    by any path, a token read from an unconfined bridge included, when that use
    passes the tolerance. It does not see the token being read, Git transport
    (a push with that token) or use within the tolerance; it does not name the
    seat (the shim does) and does not cover the owner's own sign-in. The console
    shows each principal's remaining allowance and alerts below 20% (hgl-ai#753,
    items 4 and 5).
- **ACCESS-22 — What the canary establishes** (*proposed*).

  | Signal | Shows | Does not show |
  | --- | --- | --- |
  | Probe, given, passes | the launch was handed no GitHub credential | what the turn can read or the network allows |
  | Probe, reachable, passes | no GitHub credential is in files the turn can read | what the network allows |
  | Shim count zero | no `gh` was run by name in a turn or session | a `gh` run by full path, `curl`, a web fetch, Git over HTTPS |
  | Ledger `active, quiet`, `unattributed` (ACCESS-18) | the published and the reported totals of a principal agree within 20 charged units a window | who made the published calls: a turn that shares its bridge's hub user can publish an entry. Also all of the next row |
  | Ledger `active, quiet`, `attributed`: the selected sample's publisher and every entry's are trusted | no fleet principal was used through the API outside the services and bridges beyond 20 charged units a window | a token read and not used; Git transport; use within the tolerance; anything done without a credential |
  | Ledger `measuring` | what the services, bridges and builders spend (hgl-ai#753) | anything about agents: no alert can come yet |
  | Ledger `unmeasured`, or `incomplete`, for a resource; `partial` for the principal | nothing for that resource: no holder of that principal has published a fresh observation of it, or the open requests leave the sample no verdict | everything, for that interval |

  All mirrored repositories checked are public, so an agent can read an issue or pull
  request from GitHub without a credential, and every signal stays quiet. What
  holds, by platform:

  | | Writes, and reads of a private repository | Reads of a public repository |
  | --- | --- | --- |
  | Linux, unconfined login (phase 1) | not given, and refused by name. Not prevented: a turn can read the bridge's token. API use of it beyond the tolerance is seen once the ledger is active; the read itself and a push with it are not | not enforced; taught, and never needed |
  | Linux, a Podman container (step 13) | prevented | not enforced |
  | macOS, Seatbelt without the grants (step 11) | prevented | not enforced: the seat profile allows any host on port 443 |

  So ACCESS-1's "holds no credential" and ACCESS-3 are enforced from phase 2, and
  ACCESS-2 is enforced only where reading needs a credential. A direct anonymous
  read spends none of the fleet's allowance and can write nothing. Enforcing it
  means limiting a turn's egress, which a container's own network makes possible
  (hgl-ai#384) and which is not chosen now. Step 10's 3 days are judged by the two
  shim counts alone; the zero count is evidence that agents follow the new
  instructions, not proof that none reads GitHub.

### 11.8 Shared with the timer service (§10)

| Part | Shared how |
| --- | --- |
| Grants per hub user (TIMER-19) | one change to the grant renderer serves both; this design's rows are ACCESS-24's table, with the same rule that no client makes a consumer |
| Signed request and durable result per requester (TIMER-4, TIMER-10) | one library in `crates/bus`, used here by read requests (ACCESS-23) |
| A privileged seat's key (TIMER-16, TIMER-17.4) | this design needs none: a seat asks its own bridge. TIMER-16 keeps a `timer-seat` key to a seat with "an account of its own or a Seatbelt profile"; under ruling C the Linux case is the seat's container (ACCESS-27), not an account. That sentence, and TIMER-16's mention of thread `q-28dea0f6` as open, are §10's to amend in a change of its own |
| Provisioning at every hub start (TIMER-20, hgl-ai#749) | also makes `HGL_GH_OPS` and `HGL_GH_LEDGER` (step 2), and `HGL_GH` and `HGL_GH_REQ` with `gh-reads` (step 8) |
| Train runner under `hgl-train` (§10.6) | unchanged by this design; it adds its calls to the ledger |
| Alerts (TIMER-14) | the same form and the owner's feed |
| Single-user Mac (TIMER-17) | holds a merge token of its own and runs the train runner under the seven controls of TIMER-17.5 (17.1 is withdrawn). The lander, the runner, its bridge, and the coordinator where that Mac is the hub, are login items outside Seatbelt; their tokens are private state as TIMER-17.2, 17.3 and 17.5 have it, denied to every seat and builder-step profile from step 11. The compromises accepted with it are below |
| Timers | the mirror's passes are service loops and stay internal (§10's migration); a controller's "look again later" is its own timer |

Neither service is built inside the other, and the mirror is not sliced before
hgl-ai#749.

**Compromises on a single-user Mac** (*agreed* as part of option a, thread
`q-2a8bbe4a`; the requirement's note, thread `q-d14383b0`: "will accept some level of
compromise, but it needs to be fully functional").

- One layer. The hgl-ai#404 verdict stands as written: "none found", not "none
  exists". A Seatbelt escape, or any other program run in the owner's login, can read
  the merge token and then approve and merge in the listed repositories, from any
  machine, until the token is revoked.
- The helper, its configuration and the hub's store are writable by the owner's UID.
  Their integrity rests on the same layer.
- Detection (TIMER-17.5, control 7) is after the fact, and a process that has escaped
  could stop the coordinator.
- Seats on one Mac share a bridge and a hub credential. Whether a worker profile can
  publish another seat's receipt there is the existing limit of hgl-ai#141 and §11; a
  train on this Mac makes it reachable to a merge. Line 4 of the native Mac check
  (§10.9) measures it.
- Attended only: trains run while the owner is logged in and the Mac is awake (the
  main-node rule of hgl-ai#412).
- The profile probe is rerun in the owner's login after every macOS update (the
  hgl-ai#412 rule). Until it passes, no seat and no train pass starts.

Not taken: the lander alone in a hidden role account (option b of hgl-ai#799). The
helper's interface is the same in both, so it can follow without a redesign.

### 11.9 Decisions (owner)

All three are answered; the records are comments on hgl-ai#755. None is open.

- **A. Where the write credential lives** (thread `q-52b57de2`,
  [record](https://github.com/hhenson/hgl-ai/issues/755#issuecomment-7366340078)).
  HPH, 2026-12-03:
  "The exact control mechanism can be experimented with, but it needs to support
  operations over multiple distributed computers" and "Ultimately the objective is
  mostly to reduce the amount of work and time spent on tasks that can be automated
  and performed consistently. The security is important but not the thing that
  drives the need for the solution, but rather a good practice to ensure." No
  option is fixed. The architect's proposal under it: custody in each machine's
  bridge first (ACCESS-4), custody on the hub alone as a possible later experiment
  (ACCESS-28).
- **B. Free comments** (thread `q-4ecaeb8c`,
  [record](https://github.com/hhenson/hgl-ai/issues/755#issuecomment-7366199680)).
  HPH, 2026-12-03: "accept a: Any seat on
  any mirrored issue or pull request, stamped and limited". Agreed (ACCESS-13).
- **C. Where the controller, triage and the architect run** (thread `q-28dea0f6`,
  [record](https://github.com/hhenson/hgl-ai/issues/755#issuecomment-7366176531)).
  HPH, 2026-12-03: "first get the bridge to start performing the operations as we
  want. Then once we can see the bridge is working correctly we can introduce the
  pod man controlled images where we can more finely control what each worker
  sees. I am not a fan of the multiple user-account approach". Seats stay on the
  login they have; the order is §11.6's two phases; confinement is ACCESS-27.

### 11.10 Tests

Unit tests use the scripted `Gh` executor and scripted time; grants and restart use
live NATS JetStream; real `gh`, Podman and Seatbelt runs sit in the periodic
integration tier (hgl-ai#1942).

| Rule | Test |
| --- | --- |
| ACCESS-6, 9 | comments, reviews and threads whose bodies are each within the bound and together pass several pages: every page is under 256 KiB encoded, `--page` reaches the last, and `--threads --open` lists every open thread id; a body over the bound is cut and marked; a reader between a page write and the item write finds no missing page; a refresh that repacks the pages between two page reads: the traversal still lists every thread open in its generation, and after the old pages are removed it reports the change and restarts, never mixing generations; a repository named with a dot keeps one subject token in every key and is read back by its plain name; author class for owner, fleet, bot and other logins; a secret in a mirrored body is masked in output (PC-4) |
| ACCESS-7 | a changed comment, label, review and thread reach `HGL_GH` in one pass; a 304 makes no second call; a deleted comment goes at the full pass; an item over 15 min prints stale; with the head, the item's cursor and a pending rollup all unchanged, one check finishing as another starts, and a thread resolved, reach the mirror in the next round; a pull request with over 100 threads where only one on the second page is resolved: the mirror shows it within the round, and with the budget spent the kind is `incomplete`, printed as stale, and read first next round |
| ACCESS-8 | below the reserve the pass stretches, `--fresh` is refused, a Ready is still made and a comment is deferred; the throttle does not write `HGL_STATE/hold`, and `gh land` still runs and spends from the reserve while the mirror is throttled; with `hold` set by its own writers a bridge defers the same operations |
| ACCESS-11 | a request names no seat, role or task and gets the turn's; a role or task put in the request is ignored (PC-12); one id with other content is refused; two requests with one id race to one result (PC-11); a controller verb asked from a worker's turn is refused; the result record equals what the command printed |
| ACCESS-26 | stopped after each of the four marks, with the turn ended: the restarted bridge finishes with one GitHub step and one note; the note's body is byte for byte the posted text; with task 755 and pull request 758, a Ready and a receipt carry 758 and the receipt binds, a sendback and an approval carry 755; a repeat of a delivered note, after PROTO-9's day, is dropped by the receiving bridge |
| ACCESS-12 | stop after each GitHub call and restart: one comment, one review, one issue (PC-10); a head that moved is refused (PC-1); a free comment starting `Ready:` is refused; Ready twice at one head by two commands is one comment and one note; two reviewers assigned one head, and one reviewer assigned twice at different mains: each publishes its own review and receipt, and a replay of either adds nothing; two sendbacks at one head are two comments and two notes; re-run recovery by stored state, with a counter on the scripted executor's calls: stopped in `intended`, one call is made; stopped in `sending` before the call and stopped after the call with its response lost both end `indeterminate` with no further call; stopped in `accepted`, no call is made and the result is `done`; a refused call is `refused` and a new command may call; `indeterminate` counts one toward the limit; a head with failed Actions jobs in two workflow runs: recovery calls the run still `intended` once and the other never; two commands from two bridges (the work seat's and the controller's) arriving together with one slot used admit one (live for the compare-and-set); a named commit status and another application's check are refused before any record; a named check re-runs that job alone; `work rerun` at a head with no failed Actions job is refused and counts nothing. The claim, live for the create: two bridges asked for one Ready at one head during a transfer, neither marker yet posted: one creates `id.`, posts once and writes `done`, the other posts nothing and is answered with that result; the holder stopped in `claimed`: the successor takes the claim and posts once, and the old holder, resumed, fails its write of `sending` and makes no call; a Ready that set its body and posted its comment, stopped before its label, then a `work describe` with another body: recovery applies the label, leaves the later body, writes `done` and publishes one note; the same stop, then the controller's `sendback` at that head: recovery applies no label, leaves the draft state, ends the claim `superseded` and publishes no Ready note; a removal of a `pend.` entry decided before a takeover and delayed: landing before the new holder's write it is undone by that write, landing after it fails on the revision, before `sending` and after it, and with the new holder then stopped the owed note is still found and published; the six interleavings of a reconciler's check and label write with a sendback's registration and label removal: in each the final state is the sendback's, draft and no label; in the one where the sendback completes between the reconciler's last check and its write, the obsolete label lands and the reconciler's look removes it; with the reconciler stopped after that write, the sendback's bridge removes it at its 2 min look; under scripted time, before step 8: the sendback removes the label at 0 and completes, the Ready's delayed write restores it at +60 s and its writer stops, the sendback's bridge is restarted at +90 s: the successor finds the check in `pend.`, makes it at +120 s and removes the label; restarted at +150 s instead, it makes the overdue check at once; a delayed answer: the sendback's write is sent at 0 and confirmed at +110 s, so its check is armed for +230 s, an older Ready's write restores the label at +130 s and stops, and the look at +230 s removes it; a check is never made or cleared while unarmed; the writer stopped after its write was sent and before arming: the successor applies the wanted value again and arms from its own answer, and the same later restore is removed; a Ready stopped after its last field step was recorded and before `done`, then a same-head sendback: the restart ends the claim `superseded` and publishes no Ready note; stopped after `done` with the note `owed`, then the sendback, then the Ready note published late: it carries the lower sequence and the controller's bridge drops it as stale; with two filtered consumers, sendback 2 delivered to the worker before Ready 1 reaches the controller, whose inbox has seen no decision for that pull request: the controller's bridge reads sequence 2 in `it.` and drops Ready 1; the same with sendback 2 registered and its own note not yet delivered to anyone; by producer, each input with one result. The train's merge handoff, with no sequence, by producer and with distinct runner, lander, coordinator and controller keys: signed by the runner where the runner is the acting train, by the lander where the lander is, and by the coordinator on a coordinator-run train, each is admitted, and a receiver that refuses the lander's fails; signed by the controller's key it is refused; delivered with the car marked as asked it is admitted and acted on once; read by the receiver after the note is published and before `remember_sendback`, when only `pending` names it, it is admitted once, also with the train restarted in that interval, and the train then finds its car asked and waits for the merge-only Ready; delivered after the train's record moved to another target, or after the car left with no matching yielded entry and no matching `pending`, it is stale; replayed, it is dropped by its id; signed by a seat's key, or carrying neither sequence nor train id, it is refused. A batch drop, signed by the controller: with distinct controller, runner and lander keys it is admitted at first delivery while the batch's state names the drop and dropped at replay; signed by the runner's or the lander's key it is refused. A yielded handoff: a front car that timed out and yielded while the recipient's bridge was away: the handoff's first delivery after the yield matches the yielded entry and is admitted once, its replay is dropped, and with the yield cancelled or its head or target changed it is stale; a controller's sendback and a handoff at one head are each admitted by their own record; a Ready stopped after its comment and before its label, and an approval likewise: the serving bridge finds the marker, applies the missing label, and only then writes `done` and publishes, leaving one comment, the required label and one note; stops between the durable writes, each recovered with no third command: after the `pend.` entry and before the claim, the entry is dropped after 2 min; the creator dead after the claim, a second bridge takes it over, confirms its own seat's `pend.` entry before `sending`, posts and dies: its seat's serving bridge finds the entry and completes; stopped after `done` with the note `owed`: the entry is still listed and the note is published once; the holder stopped in `sending` after its post: the successor finds the marker, writes `done` and posts nothing; the holder's call still in flight at takeover, held by the scripted executor: the successor finds `sending` and no marker and posts nothing, the delayed call then completes, the serving bridge's next minute's look finds its marker, writes `done`, clears `pend.` and publishes the note, with no new command and under the bridge's own grants alone (live), and there is one comment and one note; the holder paused after writing `sending`, 10 min of scripted time pass, one alert is raised and the result is `indeterminate`, a second command at that identity is refused a dispatch, and the holder then resumes and posts: one Ready, recognized as `done`; with the call never completing the identity stays closed, and a Ready at a new head is made; the coordinator's user can neither read nor write `id.` or `pend.`, nor write `it.` (live) |
| ACCESS-13 | the table as data: every operation against every role, allowed and refused; `risk-high` added by a worker, removed by none; `thread post` text equals the thread record; a worker's comment on another task's issue is posted, stamped with its seat, and the eleventh in an hour on one item is refused; with nine slots taken, two commands at once (live for the compare-and-set): one posts the tenth and the other is refused with nothing posted; a bridge stopped after reserving and before posting, replaced by another: the command asked again posts once on the reserved slot, and stopped after posting it finds the marker and posts nothing; under scripted time: a slot reserved at minute 0 and posted at minute 9 counts until minute 69, so with ten such an eleventh command at minute 61 is refused and one at minute 70 is admitted; a `reserved` slot never sent is gone after 10 min and its command reserves again; a `sending` slot counts while unresolved, with one alert at 10 min, and becomes `posted` at the comment's creation time when the marker is found; with nine posted and the tenth `sending` from minute 0, a command at minute 11 is refused, the original is published at minute 12, and the seat has ten comments in the hour, not eleven; that slot frees at minute 72; one `released` by a refused call does not count; an architect assigned a design, with `deny` on, goes from the bridge's checkout through `work checkpoint`, `describe` and `ready` to an open pull request, and an architect without the assignment is refused the same verbs; `work reply` and `work rerun` from a seat holding two trees act on the turn's task; a batch receipt whose signed `review` note lists two members posts findings on both at their listed heads; a finding naming a pull request the note does not list, a listed member at another head, a second pull request at a listed member's commit, and a member written into the batch's state by a seat user and absent from the note are each refused; with a note that lists no members, findings are admitted on the draft alone |
| ACCESS-14 | each of the four states: a new branch created; a retry after the push succeeded and before the result was stored is `done` with nothing pushed; an existing branch at `old` advanced; an unrelated tip, and an existing branch for `none`, refused with the three commits; a push whose new commit does not descend from `old` is refused in every state, and no command of the catalogue rewinds a branch; an implementor role of a repository with a train set to `deny`: `doctor` reports an error naming hgl-ai#860 and the bridge starts no turn for it, while the same role in `observe` and a reviewer in `deny` on that host start; the same role of a repository with no train starts in `deny`; the reset's own cases are hgl-ai#860's (docs/design-train-reset.md) |
| ACCESS-19 | an `assign` with a bad signature makes no task record; a turn cannot name another task's pull request in a task operation; after a sendback to another seat and that seat's first push, the former seat's bridge's push is refused, reported to the controller, and the branch is not rewritten |
| ACCESS-20 | with no GitHub credential in the controller's process: `approve`, `sendback`, `pins sync` and `train status` give today's results through the endpoint; a bridge restart during `land` after the merge finishes the remaining steps once; `--detach` and `gh wait ID` return a `release watch`'s result; a detached watch with its turn ended: a draining bridge exits only after it; a killed bridge's successor finds it in `run.`, takes the runner field once (two successors: one), watches to the original deadline under scripted time and writes the result `gh wait ID` then returns; the old bridge alive at its successor's first look and killed after it: the successor's next minute's look takes the watch, with no third bridge started, and `gh wait ID` does not stay `started` past the deadline; live, under the bridge's own grant: it reads its `run.` key, and a watch starting while another completes leaves exactly the running ids in the list; a deadline that passed with no runner is `failed` with one alert; a live `bump` is refused by the bridge and `bump --dry-run` runs; on a single-user install a worker seat's `land` is refused, naming the reason, and a controller seat's reaches the train runner as a request through the hub (TIMER-17.5, control 5) |
| ACCESS-16 | `AgentEnv::Seat(rt).allows("GH_TOKEN")` is false for every runtime in `deny` and the Linux filter runs (today's test asserts the opposite); `git push` in a tree fails without a prompt. A login with a reviewer in `deny` and an implementor in `observe`: the reviewer's launch has an empty `GH_CONFIG_DIR` and fails `gh auth token`, the implementor's still works. Linux provider launch: with `SSH_AUTH_SOCK`, `GIT_ASKPASS`, `XDG_CONFIG_HOME` and `HGL_AI_HUB_CREDENTIAL` in the bridge's environment the turn holds none of them; with a system Git configuration naming a credential helper, `git credential fill` in the launch still gives nothing |
| ACCESS-21 | an interactive controller started with a synthetic `GH_TOKEN` and a sign-in directory in the parent environment and in the tmux server's: in `deny` the launch holds neither; its `gh approve` is made by the keeper; a session of an older policy is refused by `attach`, `note wait` and an asking verb, and fails `doctor`; a process with `HGL_AI_SEAT` and no policy record is refused; the session writes no `HGL_HOSTS` record |
| ACCESS-27 | integration tier. In a seat's container and in a seat's Seatbelt profile: canaries standing for `token_file`, the bridge's hub key, the login's home and another seat's tree and endpoint token cannot be read, and the probe's second part passes; the same canaries made readable fail it and the seat does not start; the turn's own checkout, scratch and endpoint work, and `work checkpoint` through `ready` succeeds from inside; the task record, the marks and the turn's lock can be neither read nor written from the turn, on both platforms; a reviewer's turn runs `git status`, `git log` and `git diff` of the reviewed `main` against the assigned head from its Git view; an implementor's turn edits one file and runs `work checkpoint`, after which `git status` is clean and `git diff` empty in that turn; a turn cannot write an object, a ref, the configuration or a hook; two seats whose trees are worktrees of one clone, in Podman and in Seatbelt: neither can read the other's index, `HEAD`, branch ref or an unpushed commit's object, nor the clone's own directory; a `decision add` and a `status post` made in a confined turn appear as typed actions in the completed turn record, and no `turn-audit.jsonl` is needed; a worker's turn cannot reach the controller's endpoint; live: the turn's credential reads the public prefixes and is refused a write to `op.`, `id.`, `it.`, `pend.`, `cm.`, `run.` and `rerun.` and a publish on `hgl.gh.led.>`; a host whose turns still use the bridge's hub user is not reported isolated |
| ACCESS-17 | the probe's first part finds a planted variable, sign-in and credential helper, and the bridge then refuses the seat; its second part finds a readable token file, is a warning on an unconfined host before step 14 and a failure after; the shim records in `observe` and refuses in `deny`, with one alert; with the refusing shim first on `PATH` and a real sign-in present, the probe still finds it; `gh -R owner/repo pr view 5 --json body` is recorded as `pr view` and nothing else; an `hgl-ai gh pick-worker` in an `observe` turn before step 8 adds to the `tool` count and not to the `agent` count |
| ACCESS-18 | scripted charges and reported use: two tokens of one login reconcile as one principal with no alert; a query charged several points counts its points; a reset starts a new window and the old one is judged alone; an excess in two rounds alerts once, in one round does not; an excess of exactly 20 units does not alert and 21 does; before the baseline no alert is raised and the state is `measuring`, never `quiet`; a host is not held back or advanced by `measuring`, and is held back by `active, alert`; on a fresh hub with no mirror bucket, step 2's log, samples, `q.` and the comparison run, and a builder's `pr_ended` sweep is published by the builder and leaves no excess; live, under a builder's actual grants: it publishes `out`, is killed, restarts, publishes `start`, and cannot read the log; two distinct principals: each is sampled by a holder of its own token and compared with its own holders' entries, and one whose holder stops sampling is `unmeasured`, never `quiet`; three rate-limit polls in a row give no usable answer while core requests keep returning quiet headers: `core` stays `active, quiet`, `graphql` and `search` become `unmeasured` after two rounds, the principal reads `partial` and not `quiet`, one alert is raised at five rounds, and the first poll that answers restores both resources; inside the baseline's window: the baseline reported 500, polling stalls, two published units are charged and the resumed observation reports 502: the difference from the baseline is 2 with 2 between, quiet, not 500 unexplained; the same with one request open across the resumed observation is judged with it open; resumed after a reset it is judged from zero and the old window's tail is uncovered; an entry published with a bridge's user on a host not yet isolated makes the principal `unattributed`, and with only trusted writers `attributed`; trusted entries with the selected sample from a shared bridge user, and a window with no request and such a sample, are `unattributed`; an entry from a user the registry does not list for the principal is ignored and reported; worked by sequence, with trusted publishers. A sample is a request's `out` and `conf`. (a) A sample reporting 21, then a holder's `out` and `conf` of 21: the request is outside, least 21, excess; the next sample reports 42 with that request before it, least 21, excess again, and the alert is raised; 21 more published after that sample's `conf` change neither round. (b) Two hosts' clocks 4 s apart, the sampler reading 21 unexplained units and a holder charged 21 a second later: its `out` is after the sample's `conf` (excess) or before it (open: least 0, most 21, `incomplete`), and in no order quiet. (c) One query charged 42, its answer lost, the holder restarted: the request is unsettled and `unbounded`, the rounds are `incomplete` and no alert is raised, though `used` is 42; a lost REST answer is open at its bound of 1. (d) An unsettled request whose `out` precedes a reset is open in both windows; unbounded, both are `incomplete`. (e) The baseline: `used` 21 at the switch with one request outstanding, `used` 42 and that request confirmed at 21 at the next sample, in both histories (charged before the switch, charged after it): the request is open, least 0, most 21, `incomplete` in both, and never a quiet or an excess the other history contradicts. (f) A holder stopped after `out` and before sending, restarted: `start` makes the entry unsettled with no read of the log. (g) A holder holds an answer that reported 21 unexplained units; a legitimate 21-unit request is then confirmed; the holder samples: the sample is the `conf` of a fresh request under its own `out`, reports 42 with those 21 before it, least 21, excess; the publishing library has no path that puts an earlier answer's headers in a `conf`. (h) The coordinator folds a legitimate 42-unit `out` and `conf` and stops, once before and once after writing `lc.`: restarted, it folds them once in both, two samples reporting 42 are quiet and no alert is raised; with `lc.` deleted it replays from the first entry kept to the same verdicts; with entries of the window older than what is kept and no checkpoint, the window is `incomplete`; live, with the coordinator's own role and nothing else, after the log's prefix has expired: it reads `lc.` by direct get, resumes from the stored sequence and charges, and both later samples are quiet. (i) A baseline request that costs 21 and reports 21, then a zero-cost sample reporting 42 with no holder request between: the baseline's own charge is outside, least 21, most 21, excess; a zero-cost baseline reporting 21, then a sample that itself costs 21 and reports 42: its own charge is between, quiet; a later sample whose bracket overlaps the baseline's is not judged against it. (j) A holder with core traffic and no GraphQL request: its rate-limit `conf` reports `graphql` used 21 with no `graphql` entry published, an excess on `graphql`, while `core` stays quiet; that request's zero charge appears once, in no resource. Requests open at a sample within the tolerance are quiet: a one-unit request published and confirmed inside a sample's bracket with `used` 1 has least 0, most 1, quiet; a reset between the last sample and the comparison: that sample keeps its own verdict (quiet, with `used` 0 and nothing open) and the window reports an uncovered tail beside it; a sample is `incomplete` only where its bounds straddle 20 units, an open request is `unbounded`, or the log has a gap in its window; a principal with 500 units of agent use earlier in the baseline's window: no alert at the baseline, none for counted use after it, and one for 21 unexplained units after it |
| ACCESS-22 | none: it states limits. Step 10's criterion is checked by the shim counts' test |
| ACCESS-23, 24 | live, on the role-account layout: a seat user reads a log's chunks and a page by direct get; of two seat users neither reads the other's `rr.` by key or by stream sequence; a seat user writes its own `op.` and publishes its own ledger subject and not another's, and cannot read the log; the coordinator alone pulls `gh-reads` and reads the ledger by sequence, writes `lc.`, and can neither read nor write `id.` or `pend.`, nor write `it.`; the runner's and the lander's users can neither read, write nor list any key of `HGL_GH_OPS`; no user but the admin can make a consumer; a builder reads each public prefix and has no `rr.` |
| ACCESS-25 | each row against a scripted executor that fails any GitHub call: `pick-worker`, `tier` (a rename, line counts, a `risk-high` removed by the owner and by another), `precheck`, `build gate` and `pr_ended` give today's answers from the mirror; a merged tree whose `HEAD` is the pull request's head, and one whose `HEAD` is an earlier commit of its branch, are both removed (PROTO-25) and listed by `tree list --stale`; a commit on no pull request is not; `gh precheck` from a controller with no checkout: with `df.` complete at the reviewed `main` and head it judges as today; with a file's patch left out, with the record cut at its bound, and with a record for an older `main`, it reports an incomplete comparison and judges nothing; `tree list --stale` lists an old tree and a young tree on another host whose issue closed with no pull request, and not a young tree on an open issue; a branch `Feature/Fix.A` and a 300-character branch read back from their `hb.` keys exactly, with case; the escapes count of `status post` from `ix.` and `i.` equals today's for an `escaped` issue naming a landed pull request in its body |
| Step 9 | a lint over `skill/SKILL.md` and the bridge prompt: no `gh api`, `gh pr`, `gh issue`, `git push` for a role once its step 9 has landed |

Not verified: how GitHub shows a carried-over job beyond the one run r6 read (it now
only words an `indeterminate` line, ACCESS-12); the direct-get behaviour across role
accounts, which is r3's probe on nats-server 2.15.3 and was not repeated; that
`--force-with-lease` with an empty expected value creates only an absent branch on
GitHub as it does locally; that every review-thread change moves an item's `updated`
time (the full pass covers a miss); whether GitHub's reported use counts a 304
(documented as not), and that its rate-limit endpoint is uncharged (documented);
live JetStream delivery order and restart for the ledger, the claims and the pending
list, which r6 checked in deterministic models only; that Git reads work from a
separate per-task Git directory through `GIT_DIR` with
each runtime (r6 ran status, log and diff locally with read-only modes and a scratch
index; step 12 settles the rest);
GitHub's limit on created content, taken from its
documentation; that a rootless Podman container can be given exactly the mounts of
ACCESS-27 with each runtime still working (step 12 settles it); that the owner bot
worker and the console need no change. Nothing was run: this is a design, read
against the code at 5abf5cae, and the code was not read again for this revision.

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
| Hosted GitLab | The same fault with another landlord. Free tier: 100 API calls a minute, 400 CI minutes a month; the volume needs a paid tier or a yearly open-source application; its abuse rules block "abusive API requests" at its own discretion |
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
| Publishing | GitHub Actions on a tag, PyPI trusted publishing, GitHub Releases, the tap workflow: all as they are. PyPI and Rust's crate registry do not trust a self-hosted forge | `bump` and the release monitor of §8 follow the release commit instead of the merge commit (FORGE-17): tag, confirmation, workflow watch, asset verification | M |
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
  `landed`. Every write of `public` (§12.6 step 7 and §12.8's baseline writes) pushes
  `public` to the second host before the step is marked done. Three recovery markers
  under `refs/release/` (disjoint from the retained `refs/release/<attempt>` archive
  refs of §12.6, which recovery ignores) make cut-over and going-back transitions
  recoverable off-host: a repeat cut-over (§12.8) pushes `refs/release/cutover/<G>` at B
  (with `main` at B) to the second host before deleting `refs/release/closed` or moving
  `public` on either host, deleting `refs/release/cutover/<G>` once both `public` refs
  hold B; and going-back step 4 (§12.8) pushes `refs/release/closing` at G to both hosts
  before reopening GitHub's `main`, then once the provider is switched pushes
  `refs/release/closed` at G to both hosts before deleting `refs/release/closing` and
  closing the record (`refs/release/closed` stays at G while the repository is closed on
  GitHub). A host lost before the
  acknowledgement leaves an open pull request that
  lands again; one lost after it loses no commit. The forge's database is dumped
  hourly to that host: up to an hour of issues, comments and pull-request state can be
  lost. Where the hub's store is on the same host it is copied on the same hour, and
  a receipt newer than its copy is lost with it: a landed change stays landed, an open
  one is reviewed again. After a loss a reconcile pass runs before anything lands,
  naming which host survived (`S` = the second host under `primary-lost`, rebuilding the
  forge `T`; or `S` = the forge under `second-host-lost`, reseeding a replacement second
  host `T`). Before changing any ref on either host, it reads `main`, `public`,
  `refs/release/cutover/*`, `refs/release/closing` and `refs/release/closed` on both
  hosts and validates both sides so a conflicting ref on either host is never
  overwritten (at most one `cutover/*` ref may exist, markers of the same kind on both
  hosts must agree, `closing` and `cutover` never coexist, and `closed` may coexist only
  with `closing` at the same G or with `cutover/<G>` at the same G; any other combination
  alerts and stops with nothing written; `F` is `S`'s `main`):
  - Cut-over in progress (either host holds `refs/release/cutover/<G>` at B, or under
    `second-host-lost` the release record holds `(B, pending from G)`): `S`'s `public`
    must be in `{G, B}`, `T`'s `public` must be `absent` or in `{G, B}` (any third commit
    `X` on either host, or an absent `public` on `S`, alerts and stops with nothing
    overwritten), any `refs/release/closed` must be G, under `second-host-lost` any
    `pending` record must match `(G, B)` (or if already open with no `pending`, match B
    with no confirmed release), GitHub's `main` must be B, and B must be `F` or an
    ancestor of `F`. Then `T`'s `main` is set to `F` (taking up `refs/landing/*` under
    `primary-lost`), `(B, P = B, pending from G, no confirmed release)` is stored in the
    release record (kept `pending` until the marker is removed),
    `refs/release/cutover/<G>` at B is ensured on the second host, `refs/release/closed`
    is deleted on both hosts (when present), `public` is set to B on both hosts
    (create-only when `absent`, conditional `G -> B` when at G),
    `refs/release/cutover/<G>` is deleted on the second host (and on the forge if
    present), and only then is `pending` cleared to `(B, P = B, no pending, no confirmed
    release)`.
  - Closed on GitHub (either host holds `refs/release/closed` at G with no `cutover`
    marker, or under `second-host-lost` the release record holds `closed` at G with no
    `cutover` marker): `S`'s `public` must be G, `T`'s `public` must be `absent` or G,
    and any leftover `refs/release/closing` must be G (else alert and stop with nothing
    overwritten). GitHub's `main` is not compared to `public`. Then `T`'s `main` is set
    to `F`, `T`'s `public` is set to G (create-only when `absent`),
    `refs/release/closed` at G is ensured on both hosts, any `refs/release/closing` is
    deleted on both hosts, and the release record is set to `closed` at G — recovering
    `closed` at G even when GitHub's `main` is still G and an hourly hub copy holds the
    pre-handoff baseline `(B = P = G, no confirmed release)`.
  - Going-back handoff in progress (either host holds `refs/release/closing` at G with no
    `closed` or `cutover` marker, or under `second-host-lost` the release record holds
    `closing` at G): consulted before classifying any tip by provider. `S`'s `public` must
    be G, `T`'s `public` must be `absent` or G (any `X != G` on either host alerts and
    stops with nothing overwritten), `F` must be reachable from G (`G == F`, or G carries
    `Fork-Commit: F` with matching tree), and G must be GitHub's `main` or an ancestor of
    GitHub's `main` (admitting both unchanged G and ordinary commits landed on GitHub
    after step 4 reopened it). Then `T`'s `main` is set to `F`, `T`'s `public` is set to
    G (create-only when `absent`), `refs/release/closing` at G is ensured on both hosts,
    and the release record is set to `closing` at G (clearing unverified step marks under
    `primary-lost` so step 4's retry idempotently re-applies `reopen` and `switch`,
    pushes `refs/release/closed` at G, deletes `refs/release/closing`, and writes
    `closed` at G).
  - Otherwise (no `cutover`, `closing`, or `closed` marker — active on `forgejo`, or a
    completed cut-over step 3 awaiting step 4's provider switch): when `S`'s `public` is
    `absent`, `T`'s `public` must be `absent` (any `X` on `T` alerts and stops) and `T`'s
    `main` is set to `F`. When `S`'s `public` is `P_S`, both hosts' `public` refs are
    validated before any mutation: either `T`'s `public` is `absent` or `P_S` (with
    GitHub's `main` equal to `P_S`, or — when configured to `forgejo` — equal to one
    release R promoted just before the loss with `P_S` its first parent, not an ancestor
    of `F`, and carrying `Fork-Commit: M` in `F` with matching tree), or (configured to
    `forgejo`) §12.6 step 7 stopped after moving the forge's `public` to R and before
    moving the second host's `public` from P (`R != P`, GitHub's `main` is R, R's first
    parent is P, R is not an ancestor of `F`, and R carries `Fork-Commit: M` in `F` with
    matching tree); any other unequal pair or third value `X` on either host, or any
    other difference with GitHub's `main`, alerts and stops with nothing overwritten.
    Then `T`'s `main` is set to `F` (taking up `refs/landing/*` under `primary-lost`),
    `public` is set to the validated tip (`P_S` or R: create-only when `absent`,
    conditional `P -> R` when advancing from P), and (under `primary-lost`, or when
    advancing `P -> R`) a release record that is `empty` or from an older hourly copy
    disagreeing with `(public, F)` is reconciled by §12.8's restore rule with no archive
    (`is_ancestor(public, F)` stores `(B = public, P = public, no confirmed release)` —
    preserving a genuinely in-progress cut-over between step 3 and step 4 — and
    otherwise stores the confirmed release `public` and its `Fork-Commit`).
  Under `primary-lost`, every landing the hub recorded has its commit in Git, a pull
  request the database shows open whose head is in `main` is closed as landed, and a pull
  request or issue the hub's records name and the database lacks is listed for the
  controller. A restore drill covering these states, with the hub's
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
- **FORGE-4 — Identities and custody** (*proposed*). Custody follows ACCESS-4 as
  landed: each machine's bridge holds the write credential and nothing is built on
  the hub for writes. Forge users: one per bridge host, one each for the coordinator,
  the lander, the train runner and the release service, and the owner as
  administrator; a seat is named in the text as now. API limits are off for them.
  Branch protection lets only the lander's user move `main`, so the owner's merge token
  and the code-owner approval leave the landing path.

  | Token | Held by | Can |
  | --- | --- | --- |
  | bridge host | that machine's bridge, where ACCESS-4 places the write credential | every catalogue operation and task-branch push for the seats on that machine, the controller's verbs included (ACCESS-20), and triage's and the architect's. Never `main` |
  | coordinator | the coordinator's user on the hub | read; for intake (FORGE-11) create issues, push `intake/*` branches and open their pull requests |
  | train runner | the train runner (§10.6), as ACCESS-4 | the train's steps. Never `main` |
  | builder | each builder | read |
  | lander, release | their own users on the hub, as the lander's is today, with the gate's configuration owned by root as now | move `main`; write `public` and release refs |
  | release App's private key (FORGE-10) | the release service's user, alone | push a candidate and move GitHub's `main` on a repository released back |
  | fleet App's private key | a token service under its own user on the hub | mint installation tokens narrowed to one caller's repositories and permissions: the coordinator (read checks and outside items, reply, start a workflow), the release service (read checks and released items, reply, close a released item: FORGE-11), the train runner (batch and `pins sync` on a repository GitHub serves), a bridge host, whose `token_file` for a repository GitHub serves is refreshed from it. No ruleset admits this App |

  The coordinator, the train runner and the bridges never hold an App's key. A
  narrowed installation token keeps its App's ruleset bypass (tested, §12.11), so
  the App that may move a public `main` is a separate one and only the release
  service can mint for it. An installation token expires within the hour, so the
  token service is the one place a credential is issued at run time, which ACCESS-4
  otherwise avoids. It touches only the GitHub provider once the bot's token is
  retired (slice 9); the forge's tokens are set up once per machine.

  A repository is cut over only after §11.6's phase 1 has the bridge carrying every
  write for the seats that work on it (ACCESS-10); no turn is given a forge token. The
  bridge admits a write by the turn it started and the task record of ACCESS-19, so a
  seat whose task was reassigned loses the write at once; the forge sees only the host.
  Until turns are confined (§11.6's phase 2, ACCESS-27) a turn on an unconfined
  login can read its bridge's token. That is not prevented, and is seen only as far
  as ACCESS-5 states for GitHub; such a token cannot land or release.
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
  the squash left out. `public` is written by nothing else, but for the baseline of
  §12.8. A release commit is never merged into the fork's `main` (the gate refuses a
  head that reaches `public` while a release is confirmed), so within a cut-over
  `public` is an ancestor of the fork's `main` at the baseline B and never after the
  first release.
- **FORGE-16 — The changelog** (*proposed*). Every release commit names the fork commit
  it released in a `Fork-Commit` trailer. After §12.8 makes sure of the baseline, M-prev
  is decided by whether a release is confirmed in the current cut-over's record:
  - When no release is confirmed: GitHub's `main` must be the record's baseline B
    (with `public` at B), even when B is an earlier cut-over's release commit that
    carries an old `Fork-Commit` trailer; M-prev is B.
  - When a release is confirmed: GitHub's `main` must be the record's confirmed R
    (with `public` at R); M-prev is read from R's `Fork-Commit` trailer, and the
    release record's copy must agree, so a hub restored from an older copy still finds
    the predecessor of a squash made since.
  Any other tip, one the fork happens to contain included, is an alert and nothing is
  released. The release commit's message lists each change
  between M-prev and M: the first-parent merges of the fork's `main` in that range,
  after checking that M-prev is an ancestor of M. Walking from the last release commit
  instead would list a squashed release's changes twice. Each change is joined to its
  forge pull request for the title and author seats, and to the intake record
  (FORGE-11) for the public item it closes, an issue or an outside pull request. The
  manifest names each such item. An issue also gets a `Fixes` line with the public
  number; an outside pull request gets none.
  The `Fixes` lines are the release's public record. Nothing depends on GitHub acting
  on one: the release closes each item its manifest names (FORGE-11).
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
  that another pins by commit (the specification, core library and compiler repositories today) cannot be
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
  Publishing workflows listen to tags only, so a candidate publishes nothing.
  Once the fork holds R, request full Linux and macOS builds of R alongside
  hosted checks. Both must pass the same receipt checks as a direct bump (§8)
  before each attempt to update public `main`, including after a restart.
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
  | fleet App: in no bypass list | reads check runs and outside items, replies, closes a released item (FORGE-11), starts a workflow, serves a repository the GitHub provider serves | the token service (FORGE-4) |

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
  | Issues from outside | open. The coordinator takes each into the forge with its origin; the release that fixes it closes it, by an explicit close (below) |
  | Pull requests from outside | open. Once approved (below), its commits are replayed onto the fork's `main` as a forge pull request, with their authors, and go through the ordinary review and train. The public one is closed, the same way, with a reply naming the release |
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

  Closing (*proposed*: the architect's disposition on hgl-ai#828, 2026-12-04, and
  hgl-ai#921). A release closes each public item its manifest names (FORGE-16), an
  issue or an outside pull request, by an explicit close: one port entry, a result on
  both dialects (FORGE-2), sent with the fleet App's token (FORGE-10) and never the
  release credential. GitHub's closing keywords are not relied on. A keyword's effect
  is no stored step, so it can be neither retried nor confirmed (PC-10), and the one
  tested did not close its issue (§12.11).
  - Once an item's released reply is settled, its close is an owed step on that
    reply's record. The request is stored, then sent, then stored done once it is
    acknowledged or a read shows the item closed.
  - An item found closed, by its reporter or by GitHub, is stored done with no
    request.
  - Done is final. An item reopened later is not closed again by that release, and
    the open-item scans of its reply go on.
  - The close gates nothing (§12.6). A refused close alerts once and stays owed, with
    no age limit. An item that no longer exists is stored as such and dropped.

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
    about its tag and R. A published hgl-ai release with matching sidecars and
    all three nonempty uploaded provenance bundles skips building and publishing.
    The tap step below still runs. Otherwise it lists this
    workflow's earlier runs on the tag's ref at R; the earliest whose build job
    succeeded and whose artifacts remain is the build run. The run takes the
    archives, sidecars and bundles from that run's artifacts and builds
    nothing: a second build of one tag can give another digest. It builds only when
    there is no build run and the draft holds no asset. With assets and no build run
    it fails, and the owner decides whether to discard the draft. The concurrency
    group makes every earlier run finished when this is asked, so two starts queued
    before either is visible, with no id recorded anywhere, still build once. The
    publication intent keeps the build run's id as a copy; no run depends on it.
  - Only the hgl-ai build job attests an archive. Its Sigstore bundle
    `hgl-ai-VERSION-TARGET.tar.gz.sigstore.json` travels with it across retries.
    Before executing an archive or publishing, `verify` checks the digest, repository,
    Release workflow identity at the full ref, source ref and GitHub Actions issuer.
    The Mac helper requires the version tag, so a same-named branch cannot supply
    the tag's artifacts. Publication checks its download against the verified manifest.
  - Its publishing jobs keep what `ci/publish-release.sh` does today, in this order:
    first a preflight that changes nothing classes every asset already in the draft,
    archive, sidecar or bundle, as matching the originals, conflicting, or an empty starter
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
  serves gets a rule to itself, and `alpha`'s rule cannot take `alpha_spec`. The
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

1. Take the per-repository release lease. Make sure of the baseline (§12.8). Read P
   and M-prev from the record and check that
   GitHub's `main` is P. Choose M (FORGE-17 for a version; else the fork's `main`).
2. Check FORGE-8. Build the manifest (FORGE-16).
3. Store the attempt: its id, P, M, M's tree, the history, the tag if any.
4. Make R (tree of M; parents by the history; the attempt's id and M in its message) and
   store it in the attempt. Keep it on the forge under `refs/release/<attempt>`
   (`<attempt>` is disjoint from the recovery markers `cutover/*`, `closing`, and
   `closed`); `public` does not move.
5. Push R to GitHub as `release/candidate-<attempt>`; judge its checks (FORGE-9).
6. Store `promoting`, then update GitHub's `main` from P to R, refused unless it is P.
7. Read GitHub's `main`. When it is R, first validate `public` on both hosts (`{P, R}`
   on the forge, `absent` or `{P, R}` on the second host; any third value alerts and
   stops before writing `confirmed` or advancing M-prev, leaving both refs, the
   `promoting` attempt state and M-prev unchanged), then store `confirmed` with M as the
   new M-prev, and do each owed step and store it when done: re-validate `public` on both
   hosts as above and conditionally update `public` from P to R when at P on the forge
   and create (when `absent`) or conditionally update (from P) `public` to R on the
   second host (FORGE-15); hand the tag to FORGE-12 and FORGE-17;
   delete the candidate branch; post each reply. A reply is looked up by its marker
   before it is posted, so one already there is recorded and not repeated; a twin
   from a request still in flight is removed by FORGE-11's reconciliation. Once an
   item's reply is settled, close the item (FORGE-11): store the request, send it,
   and store it done once it is acknowledged or a read shows the item closed. An item
   read as closed before the request is stored done with none. The close is the last
   owed step and no other waits for it: `main`, `public`, the tag handoff, the
   candidate's deletion and the next release go on while a close is owed.

Recovery reads the stored attempt and GitHub's `main` (PC-10):

| GitHub's `main` | Attempt | Then |
| --- | --- | --- |
| P | before `promoting` | continue from the stored step; a failed attempt is closed, its candidate deleted, and the next attempt starts at step 1 with a new R on P |
| P | `promoting` | the update did not arrive: send the same conditional update again |
| R | `promoting` | it arrived: validate `public` on both hosts as step 7 does before writing anything (on a third value, alert and stop with both refs, the `promoting` attempt state and M-prev unchanged), then store `confirmed` with M as the new M-prev and go on |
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
| 8 | The other repositories in pin order, the public library repository with outside contributors last. The tap stays served by GitHub (FORGE-12) | | every other repository on the forge | M |
| 9 | Retire the bot account's credential: the GitHub provider's identity is the fleet App, and the workflow's `TAP_TOKEN` is replaced (FORGE-12). Sweep PROTO-1, the install documents and the controller runbook's `GitHub access:` block. The GitHub provider, its merge helper, its budget and its tests stay | | | S |

Slices 2 and 4 do not depend on slice 1 and can start at once. In slice 4 only the
daily timer needs §10's service (hgl-ai#742, not implemented). Slice 7 must land before
a repository with outside contributors is cut over.

The records of every repository moved to the forge on 2026-12-03, ahead of this order
(§12.12), and the interim lander has landed there since (hgl-ai#811 first). So the
forge's `main` is already ahead of GitHub's and the forge's writer is the active one.
For these repositories step 3 below is done from slice 0's archive, and steps 1, 2
and 4 remain. Step 2 fences both writers: GitHub's `main` is closed, and the
operator's merges stop before the provider's lander is admitted, so two landers never
hold the forge's `main` together.

Those repositories skipped step 3, so nothing wrote their baseline.

**The baseline.** A release record begins with a baseline: the import commit B, the
first P equal to B, and `public` at B on the forge and on the second host (FORGE-15).
Step 3 writes it. A release back and a going back each begin, under the release lease,
by making sure of it (F is the forge's `main`), by the first row that applies:

| Record | `public` | Then |
| --- | --- | --- |
| `closed` (at G) | any | stop: the repository went back to GitHub; only cut-over step 3 starts a new baseline |
| `closing` (at G) | any | going back is in progress: `release back` stops; `going back` resumes step 4's unfinished handoff from its stored step (below) |
| a confirmed release | any | nothing here; §12.6 and FORGE-15 govern. No archive is read |
| B, `pending` from G, no confirmed release | at G or at B | repeat step 3 in progress: with the second host's `public` `absent` or in `{G, B}`, no `refs/release/closing`, any `refs/release/closed` at G, and no conflicting `refs/release/cutover/*` (retained `refs/release/<attempt>` refs are ignored; any mismatch alerts and stops, preserving all refs and the record), push `main` and `refs/release/cutover/<G>` at B to the second host (reseeding an absent replacement backup first), delete `refs/release/closed` on both hosts (when present), conditionally update `public` from G to B when at G on the forge, create (when `absent`) or conditionally update (from G) `public` to B on the second host (FORGE-15), delete `refs/release/cutover/<G>` on the second host, set P to B and clear `pending` |
| B, `pending` from G, no confirmed release | absent or elsewhere | alert and stop; `public`, `refs/release/cutover/<G>` and the record are preserved |
| B, no `pending`, no confirmed release | absent | create `public` at B, create-only, and push `public` to the second host (FORGE-15); set P to B if unset |
| B, no `pending`, no confirmed release | at B | push `public` to the second host (FORGE-15); set P to B if unset |
| B, no `pending`, no confirmed release | elsewhere | alert and stop; nothing is overwritten |
| empty | present | a restore lost the record (FORGE-15). GitHub's `main` must equal `public`. When `public` is F or an ancestor of F, `public` is this cut-over's baseline (even if it carries an earlier cut-over's `Fork-Commit` trailer), and `(B = public, P = public, no confirmed release)` is stored. When `public` is not an ancestor of F, it must carry a `Fork-Commit` trailer M with M equal to or an ancestor of F and `public`'s tree equal to M's, and `(P = public, confirmed release public of M)` is stored. Anything else alerts and stops. No archive is read |
| empty | absent, and configuration names a legacy archive for the repository | the legacy bootstrap below |
| empty | absent, no legacy archive | stop: the repository has not been through step 3. A scratch or future repository gets its baseline from step 3's write, which is a command of its own |

Legacy bootstrap. It serves only the repositories imported on 2026-12-03 ahead of
step 3; configuration names the archive per repository and nothing else reads it. A
is `refs/heads/main` of the repository's mirror in slice 0's archive (hgl-ai#824),
verified against GitHub at the import. All of these must hold, or it alerts and
stops with nothing written:

- the archive has that ref, and the fork's `main` contains A, however far the fork
  has advanced;
- GitHub's `main` is exactly A, which carries no trailer;
- no release is confirmed.

Then B and P are stored as A in one create-only write, `public` is created at A
(create-only), and `public` is pushed to the second host (FORGE-15). Stopped between
the writes, the `B, no pending` rows finish it. Two processes store each once.

A repository that went back and is cut over again starts a new baseline. Going back
leaves `refs/release/closed` at G on both hosts and marks the release record `closed` at
G once its handoff completes. Under the release lease, repeat step 3 accepts `closed` at
G, its own unfinished `(B, pending from G)` on restart, or (when F and GitHub's `main`
are B with none of `refs/release/cutover/*`, `refs/release/closing`, or
`refs/release/closed` present — retained `refs/release/<attempt>` refs from earlier
releases are permitted) an already-completed `(B, P = B, no pending, no confirmed
release)` with `public` at B on both hosts, refusing any other state (`closing`
included): before writing anything it checks that the forge's `public` is in `{G, B}`,
the second host's `public` is in `{G, B}` when starting from `closed` or `absent` / in
`{G, B}` when resuming `pending` (after a second-host loss while `closed`, FORGE-15
under `second-host-lost` reseeds G first), no `refs/release/closing` exists, any
`refs/release/closed` is G, and no conflicting `refs/release/cutover/*` exists, alerting
and preserving all refs and the record otherwise; then it sets `main` to B on both
hosts, pushes `refs/release/cutover/<G>` at B to the second host before deleting
`refs/release/closed` or moving `public` on either host, deletes `refs/release/closed`
on both hosts (when present), stores `(B, P = B, pending from G, no confirmed release)`,
conditionally updates `public` from G to B when at G on the forge, creates (when
`absent`) or conditionally updates (from G) `public` to B on the second host (FORGE-15),
deletes `refs/release/cutover/<G>` on the second host, and clears `pending`: the one
time `public` moves other than by a release, and only from a closed record. Interrupted
before or after either ref write — or across loss of either host — a restart, restore,
or contending operation under the lease finishes the move once from G, reseeds an absent
backup from the surviving primary and `pending` record, accepts B as done (with retained
`refs/release/<attempt>` refs present), and alerts on a third ref on either side without
overwriting it. No archive is read.

A repository's cut-over, in order:

1. Its coverage table is agreed and the restore drill has passed. With GitHub
   unreachable, a passing change lands on the rehearsal copy and a failing one does not.
2. Fence the old writer: its train is stopped, the owner's interim script is retired
   for it, and FORGE-10's ruleset closes GitHub's `main`. Nothing can land on GitHub
   from here.
3. Final import, by Forgejo's importer where it can read every item, else from an
   archive taken as slice 0's was and loaded with GitHub unreachable, so a throttled
   or revoked token does not stop it. Reconcile: `main` on the forge and on the second
   host is set to GitHub's commit, and the baseline is written from it (above);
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
2. Take the repository's release lease. When the record is `closing` at G, resume step
   4's owed steps directly from the stored step and return. Otherwise finish any
   attempt the record holds open, by §12.6's recovery table: a `promoting` attempt is
   sent again or confirmed, and a `confirmed` one has its owed steps done, `public`
   included; an attempt that cannot be finished stops here. Make sure of the baseline
   (above), which stops when the record is already `closed`. Then, still under the
   lease, read F, the forge's `main`; G, GitHub's `main`; and the release record.
3. Find M-G, the fork commit that G released, as FORGE-16 does:
   - No release is confirmed: G must be the record's baseline B, with `public` at
     it. M-G is G. Containment in F is not enough: a later fork commit copied to
     GitHub would pass it.
   - A release is confirmed: G must be the record's confirmed R and equal `public`;
     M-G is its `Fork-Commit` trailer, must be the record's M and must be F or an
     ancestor of F; G's tree must equal M-G's.
   - Anything else is an alert, and nothing is reopened.
4. GitHub is complete when M-G is F and F is reachable from G: G is F itself, or G
   is a full-history release of F. Store `closing` at G in the release record, then do
   each owed step not yet stored and store it when done: push `refs/release/closing` at
   G to the forge and to the second host before reopening (requiring primary `public` =
   G, second-host `public` `absent` or G — reseeding `main` and `public` = G when
   `absent` — no `refs/release/cutover/*`, and any `refs/release/closing` or
   `refs/release/closed` equal to G, ignoring retained `refs/release/<attempt>` refs,
   else alert and stop preserving all refs); reopen GitHub's `main` (idempotent); switch
   the repository's provider in configuration to `github` (idempotent); and push
   `refs/release/closed` at G to both hosts, delete `refs/release/closing` on both hosts
   (when present), and close the release record (`closed` at G). Landings on GitHub
   continue from G.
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
bare repositories; a real Forgejo and a real GitHub push sit in the periodic
integration tier (hgl-ai#1942).

| Rule | Test |
| --- | --- |
| FORGE-2 | the conformance suite: every port entry's contract, run against both providers over scripted transports, and in the integration tier against a real Forgejo and a GitHub scratch repository; a list cut short mid-page is an error from each provider, never part of an answer; an entry a provider cannot meet returns `cannot satisfy`, and the caller refuses and alerts once; a test asserts that no caller outside a provider builds a request, names a transport or branches on the provider's kind; in one fleet, a repository configured to each provider is served by its own; the GitHub provider's existing tests pass unchanged in meaning; no literal service, host or owner outside configuration and fixtures (hgl-ai#839's guard) |
| FORGE-5 | a landing at a head that moved is refused (PC-1); a user other than the lander's cannot move `main` (integration); a thread the owner opens after a clean receipt at the same head blocks the landing, also with the mirror held behind so that no record of it exists yet, and a thread list cut short refuses it; a second reviewer's clean receipt does not close it, and `thread resolve` by another seat is refused; an open owner question blocks as now; a docs-only change is judged by its local step |
| FORGE-4 | two seats on one bridge: each writes only its own task's branch; a reassigned seat's next push is refused by the bridge; a bridge host's token cannot move `main` or a release ref (integration); on a confined host the turn cannot read the token; a token minted for the coordinator or for a bridge cannot update `main` or a candidate branch of a released repository (integration); the coordinator's user cannot read either App's key |
| FORGE-15 | the drill, with the hub's store lost as well: a host lost after the second host has the merge and before the forge's `main` moved, and one lost after `main` moved and before the acknowledgement, each end with the change landed once; `public` is backed up to the second host on every baseline and release write, so a primary and hub store lost before the first release restores `public` and rebuilds B = P = `public` without the archive, including on a second cut-over at an earlier full release R carrying an old trailer; an older hourly hub-store copy from an earlier cut-over is reconciled to the restored `public`; reconcile names the surviving host (`primary-lost` vs `second-host-lost`) and validates both hosts' existing refs before changing either: during repeat cut-over step 3 from `closed` at G to a trailerless B, exercise loss of the primary (before and after primary `public` moves, with an `empty` or older hourly hub copy) and loss of the second host (reseeding an absent replacement backup from the surviving primary and `pending` record, including stopping after both `public` refs reach B and before `refs/release/cutover/<G>` is deleted on the backup and restarting under `second-host-lost`), and place a conflicting third `public` ref X on the primary and on the second host separately — each X alerts and is preserved with nothing overwritten; during going-back step 4, `refs/release/closing` at G precedes reopening and `refs/release/closed` at G precedes deleting `closing`, exercised across loss of either host and hourly hub copies on both sides of `reopen`, `switch`, and `closing` removal — including after going back at equal tips with no confirmed release, deleting both `closing` markers before any post-reopen GitHub commit, and restoring a pre-handoff baseline snapshot `(B = P = G, no confirmed release)` to `closed` at G while preserving a genuinely completed cut-over step 3 awaiting step 4 as `(B, P = B, no confirmed release)`; a repository closed on `github` that advanced on GitHub does not alert on restore; a release promoted to GitHub just before primary loss — and §12.6 step 7 stopped after moving primary `public` to R and before moving second-host `public` from P, under both `primary-lost` (retaining primary R) and `second-host-lost` — validates `(R, P)` against GitHub's R (`R^1 = P`, trailer, tree) before any mutation, finishes `P -> R` conditionally, and refuses third values on either host; a pull request and receipt made after both copies, its merge staged, then the host lost: the pass finds the staged ref, opens a recovered pull request at the change's head and lands nothing unreviewed; a landing after the dump, a pull request merged after the dump, an issue made after the dump, and a GitHub release newer than the dump are each reconciled as the rule says; nothing lands before the pass ends; after a restore that lost the newest issue, the next number issued is above every number the hub's records, trees and staged refs name, and a provider that cannot ensure it stops the pass |
| FORGE-6 | full, squash, full again: each release commit's tree equals the fork's; after the third every fork commit is reachable from `public`; a fork change that would conflict in a merge still releases |
| FORGE-8 | a pin to a commit that is not public refuses the release; releasing in pin order, a squash of an upstream repository whose tree has no pins is refused while a downstream repository's fork `main` pins one of its commits that is not public, and allowed once every pin is public; an incomplete read of the pins refuses; a pin to a commit an earlier squash left out refuses the pinning repository's release until a full release of the pinned one |
| FORGE-9 | a failed, a skipped and an absent required job each leave GitHub's `main` unmoved and alert once; two attempts with the same parents, tree and manifest have different commits; a green run at R from another ref, and a same-named job of another workflow, do not release; a title containing `[skip ci]` still gets its run; the fourth attempt in a day waits |
| FORGE-16 | a squash release after `landed.log` has rolled over lists every change with its title and the right public issue numbers; squash, then another release: no change, `Fixes` line or reply of the first is repeated; a squash released after the hub's last copy, then the hub restored: M-prev comes from the trailer on GitHub's `main` and the next release lists nothing twice; a record that disagrees with the trailer alerts; the first release after a cut-over, from the recorded import commit with no trailer, lists exactly the changes landed on the forge; a trailerless tip that is a later fork commit, not the recorded import commit, alerts and releases nothing; the baseline, for a release back: a repository imported before the cut-over order, with an empty record, no `public` and an advanced fork, takes the archived `refs/heads/main`, stores B and P, creates `public` there and releases; a GitHub `main` that is not the archived commit, an archive the fork does not contain, and an archive without the ref each stop with nothing written; stopped after the record's write and before `public`, the restart creates `public` and writes the record no second time; two processes store each once; a stored B that `public` disagrees with alerts and overwrites neither; a scratch repository with no legacy archive and no baseline stops, and after step 3's write releases without any archive; a repository cut over again at an earlier full release R after going back sets M-prev = B = R, ignores R's old `Fork-Commit` trailer, and starts the manifest at R (excluding R), both with the record intact and after record loss with `public` restored at R; a record lost in a restore, with `public` present: when `public` is an ancestor of the fork's `main`, B = P = `public` is stored even when `public` carries an old trailer, and when `public` is not an ancestor of the fork's `main`, the confirmed release of the current cut-over is rebuilt from its trailer, each without the archive; a repository with a confirmed release never reads the archive, also when the archive is gone; a later tip with no trailer that the fork does not contain alerts and releases nothing |
| FORGE-17 | a change lands after the version change and before its release, in both histories: the tag's tree is the version commit's, and the runs and assets are verified at the release commit; a daily release does not pass the unreleased version commit; a version whose check fails every time is superseded by the owner, a seat's request to supersede is refused, the next version releases and the first is never tagged |
| FORGE-12 | a tag at R with no run: the dispatch publishes; a dispatch whose request was lost and one whose answer was lost, each with the run invisible at first, end with one set of assets and no failed release; a run by push and one by hand for one tag do not overlap; a draft holding only the first archive is finished by the next run and by a re-run of the failed job; a draft with a conflicting digest fails, alerts and is unchanged; a dispatch for a tag whose commit is not R publishes nothing; a draft holding only the first archive, resumed by a manual start: the originals of the recorded build run are used and the digests match; with that run's artifacts gone and the draft not empty, the run fails and builds nothing; a draft with a conflicting sidecar and a missing archive fails before the archive is uploaded; a draft with a starter and a conflicting sidecar: the preflight fails and both assets are untouched; two manual starts queued before either run is visible, with no build run recorded: the second adopts the first's build and the release has one set of assets with matching digests; a run on a published release ends green and changes nothing in the release; the tap's formula pull request, bottle run and landing pass on the GitHub provider with the bot's token absent, and `TAP_TOKEN` is not read; a run stopped after publication and before the tap job, then started by hand: the release is untouched and the tap pull request is opened once with the verified formula; with that pull request present, open or merged, a further run opens none; a run after the bottle run pushed its verified stanza to the open pull request, and again after that pull request merged, ends green, opens none and alerts nothing; a stanza whose digests do not verify, a changed formula commit, and any other difference each fail and alert |
| FORGE-10 | the four rulesets as installed (integration): a second writer and the fleet App's token cannot create, update or delete `main`, a tag or `release/candidate-*`; the release App deletes its candidate and cannot force or delete `main`, or move or create a tag; a bypass list that is not exactly the release App fails `doctor` |
| FORGE-18 | a build of a change that pins a fork commit absent from GitHub passes, and passes with GitHub unreachable; with `alpha` served by the forge and `alpha_spec` and the tap by GitHub, each is fetched from its own provider; a tree made for a `deny` turn has its submodules filled and the turn holds no credential |
| FORGE-19 | in the interim mode, `doctor` fails on a host whose seat sandbox cannot fetch; after cut-over, a host whose turn has no route and no credential and whose bridge's probe passes is healthy, and one whose turn can read the credential fails; in both modes a bridge that cannot read the credential fails (integration, per platform); a test asserts that no skill or prompt names a forge address or a credential path |
| FORGE-14 | a request to the forge with a forged sign-in header from a local process is not signed in |
| §12.6 | stopped after each step, a restart finishes once (PC-10), including step 7 stopped after moving primary `public` to R and before moving second-host `public` from P (finishing `P -> R` conditionally while refusing third values on either host); both step 7 and `R \| promoting` recovery pre-validate both `public` refs before the first `confirmed` write, so a third value X on either host refuses and leaves both refs, the `promoting` attempt state and M-prev unchanged; two releases race for one lease (PC-11); a failed candidate, then a corrected one on the same P, releases; stopped in `promoting` with the update lost, the restart sends it again and it lands; stopped in `promoting` with the update arrived, the restart sends nothing; stopped after `confirmed` and after each owed step, the rest are done once and a reply already posted is not repeated; the close of step 7: a release naming issue n ends with one reply and n closed by one request; stopped before the request, after it with the answer lost, and after done was stored, a restart ends with n closed and sends no request after done; a refused close alerts once, the release is confirmed and the next release is not held; a GitHub `main` that is neither P nor R is not forced; `public` never names a commit GitHub's `main` lacks |
| FORGE-11 | an outside comment starting `Ready:` decides nothing; a secret in outside text is masked (PC-4); a standalone outside issue is taken in as one forge issue whose marker and stored number agree; stopped after the forge issue was made and before its number was stored, the restart makes no second issue and sends one reply; two rounds race one outside issue (PC-11); the taken-in reply (PC-10): stopped before the request reached GitHub, and stopped after it was posted with the answer lost, each end with one reply naming the stored forge number; the first request held until after the recovery read: both replies arrive, the next pass deletes the newer and the record names the older; the same with the coordinator down from just after the retry for two days of scripted time, and with the first scan cut short: the send stays unsettled and the next complete pass leaves one reply, for the taken-in reply and for a release reply of §12.6; the first create of the forge issue held until after the recovery read, so the retry's issue is acknowledged and named in the reply while the older one commits: the pass ends with one open issue and one public reply naming that issue; a late original: request at 0 with a limit of 10, retry at 11 visible at 12, a complete scan at 22 that settles, the original visible at 30: the next pass that reads the item leaves one reply, for both reply kinds and for the forge issue, and no further request is sent after settling; the post-close boundary: settled at 22, the item closed at 25, the original visible at 30, the coordinator down from 26 for two days: the owed final scan runs on the first pass back and leaves one, for the forge issue, the taken-in reply and a release reply; a final scan cut short stays owed; an original that appears after the final scan is left and nothing claims otherwise; an approved outside pull request `gh:<repo>#17` gets the branch `intake/gh/<repo>/17`, which Git accepts as a ref, and an origin outside the configured repositories makes none; an outside pull request that is not approved makes no branch and starts no build; approved at one head and then pushed, nothing of the new head is built until it is approved, and its approval voids the verdicts; a replay that conflicts makes no pull request and marks the issue; the close: an issue already closed gets no request; an issue reopened after done stays open, and its reply's open-item scans go on; an item that no longer exists is stored as such and dropped; with the release credential on the API port the close fails closed; on the scratch repository of hgl-ai#828 (integration), a release pass whose manifest names an open issue ends with it closed by the fleet App |
| FORGE-13 | with every GitHub call failing, a change goes from assign to landed |
| §12.8 | a merge by the interim lander after the import and before the provider's first landing: going back is refused until a full-history release back is confirmed at the forge's tip, and GitHub's `main` then contains that merge; stopped after that confirmation and restarted: the recorded pair is recognised, nothing alerts and GitHub reopens; the same after a squash release: nothing alerts, going back still waits, a squash for it is refused, and a full release at the same fork commit completes it; an earlier release back and then a further fork landing: the outstanding changes are released in full first; with the import commit on both sides going back reopens and switches; a GitHub `main` that is neither the import commit in the fork nor the recorded release, a trailer that disagrees with the record, and a tree that differs from its fork commit's each alert and reopen nothing; a post-import fork commit copied to GitHub's `main` with no trailer, `public` still at the import commit, alerts although the fork contains it; going back on a legacy repository with an empty record, no `public` and an advanced fork: the baseline is written first, the genuine archived tip is accepted, step 5 then asks for the full release, and a different public tip alerts; the same stopped between the baseline's two writes and restarted, and with a release back contending for the lease: the baseline is written once and one waits; going back on a scratch repository and on one cut over a second time reads no archive; going-back step 4 stopped after `closing` is stored, after `refs/release/closing` is pushed, after GitHub's `main` is reopened, after the provider is switched (including after an ordinary commit lands on GitHub), after `refs/release/closed` is pushed and `refs/release/closing` deleted (including equal-tip going back with no confirmed release, before any post-reopen commit, restored against a pre-handoff `(B = P = G)` hourly snapshot and then cut over again after GitHub advances), and after `closed` is stored, plus primary-lost and second-host-lost restore with hourly hub copies on both sides of `reopen` and `switch`: while `closing`, `release back` and repeat step 3 stop and `going back` finishes the remaining handoff steps once without being blocked by `closed` or a post-reopen GitHub commit, and once `closed`, both `release back` and `going back` stop; repeat step 3 from `closed` at G to B, stopped after `refs/release/cutover/<G>` is pushed and before or after `refs/release/closed` deletion or either `public` move (and with an absent replacement second host reseeded from the surviving primary and `pending` record), with `release back` or `going back` contending for the lease: finishes the move once at G, accepts B as done on an idempotent retry even when retained `refs/release/<attempt>` refs from prior releases exist on the forge (while preserving an in-progress cut-over between step 3 and step 4 across restore), and alerts on a third ref X placed on either host separately while preserving X; repeat cut-over at an earlier full release R after record loss and `public` restore: recovers B = P = R and reopens at equal tips F = R without another release; a release stopped after the promotion reached GitHub with the record still `promoting`, and one stopped after `confirmed` was stored with `public` still at P: going back first finishes the attempt under the release lease, then classifies, and neither alerts; a release and a going back race for the lease and one waits; at no step can both a GitHub writer and a forge writer land; the operator's merge after the provider's lander is admitted is refused |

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
  the answer did not. The release App and the fleet App can be built as written:
  hgl-ai#828's live checks 1 to 4 passed (§12.11); the tap's App was not in them.
  Check 3 showed that a narrowed token keeps its App's bypass, so only the release
  service holds the release App's key (FORGE-4).

### 12.11 Not verified

- That the fleet App's narrowed token can start the release workflow by hand on a tag's
  ref (FORGE-12's dispatch, `gh release publish`). #828's live checks do not cover it, and
  #837's unit tier scripts it.
- Forgejo: that a review comment's resolved state can be read or set by its API
  (FORGE-5); that its issue counter can be raised by a supported means (FORGE-15);
  that it can use the console as its OpenID provider (FORGE-14); its behaviour at the
  fleet's write rate on SQLite. Slice 1c.
- Whether GitHub's `main` of each repository is closed to other writers today; no
  record says (§12.12).
- Whether an App's content can be hidden as a user's was.
- The vendor facts of §12.3 and §12.4: read on 2026-12-03 from the vendors' pages, not
  tested.

Verified by the operator's load on 2026-12-03 (hgl-ai#820), not by this design: Forgejo
keeps issue and pull-request numbers and brings reviews and inline review comments,
from the archive; the bot's hidden items were readable with the bot's token.

Verified by slice 1d's live checks on 2026-12-04 (hgl-ai#828), on one scratch
personal repository on GitHub with FORGE-10's four rulesets installed:

- Checks 1, 2 and 4. A ruleset names the release App as the branch writer's only
  bypass, and the repository's admin role as the tag writer's. The release App
  creates a candidate branch and fast-forwards `main`, and both pushes start
  workflows. It cannot force or delete `main`, or create or move a tag. The owner and
  the fleet App are refused on `main` and on a candidate branch. The fleet App cannot
  create a tag. The owner creates a tag and cannot move one.
- Check 3. An installation token narrowed to one repository and contents write keeps
  its App's bypass (FORGE-4).
- Not in those checks: deleting a tag, a second writer deleting `main` or a candidate,
  and the release App deleting its candidate. FORGE-10's integration row in §12.9
  asks for them.

Tested in the same run (check 5a): a `Fixes` line in a commit the release App pushed
to `main` referenced its issue and left it open. The cause is not known: the App's
push, or the commit's author, a no-reply address that is no GitHub user. No rule
depends on it (FORGE-11). The explicit close by the fleet App is not yet run live;
hgl-ai#921's integration run is that check.

### 12.12 Operation today (2026-12-03)

This is what runs, as recorded on hgl-ai#820 and in the fleet's forge skill. It is not
this design's rules; slice 5 replaces it.

| Part | Today | Against the design |
| --- | --- | --- |
| Forge | Forgejo 15 LTS on the hub, tailnet only, one HTTPS address under a path | FORGE-3, without the install profile and `doctor` (#825) |
| Records | all 11 repositories with their issues, pull requests, comments and reviews under their GitHub numbers. Two came by the importer, nine from slice 0's archive, since the importer aborts on a hidden issue. Counts and `main` matched the archive. Not carried: GitHub release pages and assets, two GitHub Discussions on the public library repository, one orphan comment, 70 numbers that resolve for nobody | cut-over step 3, done ahead of steps 1 and 2 |
| Fleet work | issues, pull requests and reviews are made on the forge with a `forge` command and plain Git; no seat calls GitHub | no port and no provider yet: hgl-ai itself still speaks only to GitHub |
| Notes | Ready, receipts and the other kinds hgl-ai checks against GitHub are sent as kind `note` with the kind on the first line; the controller routes them by hand | PROTO-1's checks are off until slice 3 |
| Landing | `main` is protected; the operator merges a clean pull request as the lander when the controller asks | no gate command, no staging order, no reconcile pass, no off-host backup yet (FORGE-5, FORGE-15, #826) |
| Checks | no hosted checks on the forge; each seat runs the repository's tests and states their scope | no coverage table (FORGE-5) |
| Release back | none; GitHub's `main` stays where the import left it | slice 4 |
| Fetches | Git rewrites the owner's whole GitHub prefix to the forge | wider than FORGE-18: the tap is rewritten too |
| Credentials | a host's forge address and token sit in its user's Git configuration, which a turn can read | FORGE-4's stated limit, without ACCESS-10; FORGE-19 came from making this work in the macOS sandbox |

Nothing was run: this is a design, read against the code at 22085dbe.

## 13. Code structure: one forge crate

Status: **agreed in shape, not implemented** (hgl-ai#936). The crate map, the one HTTP
and paging layer, the ratchet and the order of the steps are the owner's decision
(§13.8). The wording of each rule, what the ratchet counts, how its baseline is updated
and the conditions on a move are this design's. It changes where code lives and nothing
a fleet can observe: no port entry, command, key or record changes, and no path's review
tier falls. It adds no rule to §12 and takes none away.

### 13.1 What is there

Measured at dde40a2a and on the open slice branches. Edge and branch counts are a text
scan of non-test code, so approximate; step 0's check gives the exact lists.

| | Finding |
| --- | --- |
| Transports | four once slice 3 lands: `gh::exec` (the `gh` runner, its own `Link` reader), `gh::release_back::port` and `public` (reqwest, a second `Link` parser), `gh::forge::forgejo::transport` (reqwest, a `Transport` trait), `install::forge::api` (reqwest, an `Http` trait) |
| Provider branches outside the providers and `config` | 24: `release_back/public.rs` 9, `release_back/port.rs` 3, `bump` and its command 8, `cmd/forge.rs` 2, `bot_request.rs` 1, `install/doctor.rs` 1. FORGE-2 allows none |
| The runner outside the forge code | 30 files of `crates/gh` hold a `G: Gh` bound; slice 2b moves the coordinator, train, routing and batch reads |
| `crates/gh` | 119k lines, 38% of the workspace. Non-test lines by group: forge 10.9k, gate 17.2k, coord 17.3k, train 12.6k, release 12.8k |
| The forge group's edges into the rest | 10 module edges (`forge` to `gate`, `merge`, `tier`, `review_record`, `table`, `bump`; `exec` to `table`, `bump`; `guard` to `intent`, `lock`), and `forge.rs` sends a bus alert |
| coord, gate, train | cyclic in every pair: coord and gate 17 and 13 edges, train and gate 13 and 3, train and coord 11 and 3 |
| The release group's edges into the rest | 5: 3 into the gate, 2 into the coordinator |
| Hot files | `train.rs` 7,035 lines, `gate.rs` 5,016, `routing.rs` 3,911 |
| Unused | `console` declares `hgl-ai-gh` and does not use it. `slack` on `console`, `install` on `build`, `gh` on `install` and `bus` on `install` are test-only |

### 13.2 Rules

- **CRATE-1 — One forge crate** (*agreed*). `hgl-ai-forge` holds FORGE-2's port (`Forge`,
  `ForgeWrite`, the release-back ports) with its types and typed errors, the HTTP layer
  of CRATE-2, the `github` provider with the `gh` runner, its budget and its ledger, the
  `forgejo` provider, and the conformance suite. It depends on `proto`, `config`, `bus`
  and `usage`, and never on `build`, `owner`, `tree` or a crate that holds a flow. No
  other crate builds a forge HTTP client, parses a `Link` header or branches on the
  provider. `config` names the provider; only a provider acts on it.
- **CRATE-2 — One HTTP and paging layer** (*agreed*; `install` uses it too).
  `hgl-ai-forge::http`:
  - One `Transport` trait: a request in; status, headers and a bounded body out. Two
    implementations: reqwest, and the `gh` runner. GraphQL stays inside the GitHub
    provider, above the trait.
  - Above the trait, once: the `Link` parser (RFC 8288, quoted and unquoted `rel`), the
    same-origin check on a next link, the page loop with a page cap, body bounds, the
    timeout, no redirects, the token and the body kept out of `Debug` and errors, and
    one scripted fake for tests.
  - A paged read returns the whole list or an error, as FORGE-2 says. No caller sees a
    page.
  - The auth header and the media type are the provider's.
  - `install` keeps Forgejo's admin calls (users, tokens, branch protection). They are
    not port entries; they go through this layer.
- **CRATE-3 — The release crate** (*agreed*). `hgl-ai-release` holds `release`,
  `release_back` without its transports, `bump` and `tap`. It depends on `hgl-ai-forge`
  and not on `hgl-ai-gh`.
- **CRATE-4 — Coordination, gate and train stay one crate** (*agreed*). `hgl-ai-gh`
  keeps the coordinator, routing, the gate, trains and landing, on `hgl-ai-forge`,
  `hgl-ai-release`, `build` and `owner`. `gate.rs`, `train.rs` and `routing.rs` are
  split into modules in place, by moves only. A crate split of the three is asked again
  when CRATE-5's counts show their edges running one way; it is not planned here.
- **CRATE-5 — The ratchet** (*agreed*; the counts and the baseline's update are
  *proposed*). A check in the recipe and in CI, with a reviewed baseline, on the pattern
  of the deployment-literal guard (hgl-ai#839). It counts, in non-test code: files that
  build an HTTP client; files that parse a `Link` header; uses of the provider's name
  outside `config` and the providers; `G: Gh` bounds outside the forge code; module
  edges between the groups forge, gate, coord, train and release. A count may fall and
  never rise. A fall lowers the baseline in the same pull request. A baseline entry
  carries its reason.
  - The tree matches the baseline entry for entry: a counted file with no entry fails,
    and so does an entry whose file is gone or no longer counts.
  - A relocation or a consolidation updates the baseline in its own pull request. The
    entry at the new path replaces the entries it stands for and names them in its
    reason. Two `Link` parsers becoming one at a new path pass; so does a move under
    CRATE-6.
  - A rise is judged on each count's total against the baseline at the merge base with
    `main`, not against the baseline the pull request carries. A total above the
    base's fails whatever the edited baseline says: a parser added beside the ones
    already there fails. With no merge base to read, the check fails. The pull
    request that adds the check finds no baseline at its merge base and is judged
    against the one it carries.
  - Each directed group pair also has its own limit. Removing an edge in one
    direction cannot fund an edge in another. An absent pair has limit zero.
  - The check prints each entry added, removed or moved to another path, for the review.
- **CRATE-6 — A move is only a move** (*agreed* as the migration; the conditions are
  *proposed*). A pull request that moves files between crates or splits a file changes
  paths, `mod` and `use` lines, manifests and forced visibility, and nothing else.
  - The old path re-exports what moved, so no caller changes in it.
  - It lands when no open pull request touches a moved path. One that is still open
    rebases across a pure rename.
  - What is keyed by path changes in the same pull request: the recipe's path gates,
    the tier-3 list, the baselines of hgl-ai#839 and CRATE-5, and §1's table.
  - A moved file keeps its review tier, read at the destination alone. The move's own
    diff proves nothing: `gh tier` matches both sides of a rename (§3), so the old
    paths give it its tier whatever the destination's rules say. Each of the three
    things that give a path its tier is carried:
    - *The sensitive-crate fallback.* A crate that takes files from a sensitive crate
      is a sensitive prefix. A path in it with no entry in the tier-3 baseline is then
      tier 3: a file that was tier 3 only by the fallback, and every file added later.
      The prefix lands before the move (step 0): the tier rules are compiled into the
      build that classifies, and a gate still on a build from before the move then
      reads every destination path as tier 3, not as unprotected.
    - *The tier-3 baseline.* A moved path's entry is rewritten to its destination. A
      file a split makes has an entry if the file it came from had one. A path whose
      origin had no entry gets none.
    - *`tier3_paths`.* A built-in entry, and an example configuration's, is rewritten
      to the destination. A fleet's configured list replaces the built-in one, is not
      in the repository and still names the old path. So the move records, beside the
      baseline, the path each new path came from, and the classifier matches
      `tier3_paths` against that recorded path too, as it does for the old side of a
      rename. The record is kept: the repository cannot tell when a fleet's list
      names the new path. `tier3_new_exceptions` is not carried: an exception clears
      an exact path, and the destination is tier 3 until the fleet clears it again.

    The structure check of CRATE-5 holds the tier-3 baseline to this against the merge
    base: a new path with an entry its origin lacked fails, and so does an entry left
    for a path the move removed.

### 13.3 The crates after it

| Crate | Holds | Depends on |
| --- | --- | --- |
| `hgl-ai-forge` (new) | CRATE-1 | `proto`, `config`, `bus`, `usage` |
| `hgl-ai-release` (new) | CRATE-3 | `hgl-ai-forge`, and what `release` needs today |
| `hgl-ai-gh` | CRATE-4 | `hgl-ai-forge`, `hgl-ai-release`, `build`, `owner` |
| `install` | as §1, with its forge calls on CRATE-2 | + `hgl-ai-forge` |
| `console` | as §1 | no `hgl-ai-gh` |

§1's table changes with the step that makes each crate.

### 13.4 Migration

The open forge slices land first and none is rewritten. Each step leaves `main` landing.
Slice 5's cut-over (#838) waits for none of these steps, and none waits for it. Issues
are hgl-ai's.

| # | Step | Issue | Needs |
| --- | --- | --- | --- |
| 0 | Remove `console`'s `hgl-ai-gh`. The ratchet of CRATE-5, its baseline taken then. `crates/forge/` and `crates/release/` join the sensitive prefixes (CRATE-6) | #946 | slices 3a to 3c and 4c landed (#832, #833, #834, #837) |
| 1 | `forge::http` inside `crates/gh` (CRATE-2): slice 3's `Transport` promoted, one `Link` parser, one page loop; the Forgejo provider, `release_back` and `exec` use it. Behaviour unchanged | #947 | step 0; #276 |
| 2 | Release-back's GitHub and Forgejo answers, with the release-back port, move under the forge code; `release_back` names no provider | #948 | step 1; #921 |
| 3 | Cut the forge group's edges into the rest: a type the port names moves down, the alert moves to the caller | #949 | step 2; #920 |
| 4 | `git mv` to `crates/forge`, alone, its tiers carried (CRATE-6) | #950 | steps 1 to 3; #919, #918 |
| 5 | `install::forge::api` on `hgl-ai-forge::http` | #951 | step 4 |
| 6 | `crates/release`: cut the release group's 5 edges, then the move, alone, its tiers carried (CRATE-6) | #952 | steps 2 and 4; #923, #924, #925 |
| 7 | `gate.rs`, `train.rs` and `routing.rs` split in place, one task each, each when no open pull request touches the file | #953, #954, #955 | step 0 |

Beside the steps:

- hgl-ai#276 goes ahead now. It leaves one `Link` parser, with the unquoted `rel=next`
  case, in `crates/gh/src/forge/http.rs`, used by `exec` and `release_back`. No open
  slice edits either parser. Step 1 builds the layer around it and brings slice 3's
  transport onto it. It needs no step, and lands before step 0 or after it: after it,
  #276 replaces the two parsers' baseline entries with one for the new file, which
  CRATE-5 passes.
- `bot_request.rs` asks the port instead of testing the provider: #956.
- `bump`'s provider branches belong to #925, or to one task after it.
- Slices #830, #832, #833, #834, #837, #921 and #934 land as written. #918, #919, #920,
  #926 and #927 do not change in scope.

### 13.5 Tests

| Rule | Test |
| --- | --- |
| CRATE-2 | a next link to another origin is refused; the page cap is an error, not a short list; an oversized body is an error; a redirect is not followed; a token in a URL, a header or a body reaches neither `Debug` nor an error (PC-4); quoted and unquoted `rel=next` each fetch page two once, and paging stops when there is no next relation |
| CRATE-2 | each provider's conformance suite (FORGE-2) passes over the layer's scripted fake with no assertion changed |
| CRATE-5 | a count that rises fails; a counted file with no entry fails; an entry whose file is gone fails; a fall with the old baseline fails and names the entry; test code is not counted |
| CRATE-5 | two `Link` parsers replaced by one at a new path, the baseline's two entries replaced by one, passes; a parser added at a new path with the old ones kept fails, with the baseline unedited and with it edited to list all three; a file moved with its entry rewritten passes; no merge base fails; the pull request that adds the check, with no baseline at its merge base, passes on its own |
| CRATE-1, CRATE-3 | `cargo tree`: `hgl-ai-forge` has no flow crate under it, `hgl-ai-release` has no `hgl-ai-gh` |
| CRATE-6 | after a move the workspace's test list is the one before it |
| CRATE-6 | tiers, each path classified as one modified file with no previous path: a file that was tier 3 only by the fallback (`forge/github.rs`) is tier 3 at its destination; a file with a baseline entry and no `tier3_paths` match has there the tier it had; a file `tier3_paths` names is tier 3 there under the built-in list and under a configured list that still names the old path; a new file in each extracted crate is tier 3; a file split from one `tier3_paths` names is tier 3 under both lists, and one split from a file with an entry and no match has the tier that file had |
| CRATE-6 | a new path with a baseline entry its origin lacked fails; an entry left for a path the move removed fails; a build with the prefix and without the move's baseline reads every destination path as tier 3 |

### 13.6 Not verified

- Sizes of the steps are not estimated.
- The edge scan reads `crate::<module>` paths and misses a path through a re-export.
- That the GitHub provider's budget and ledger need no crate beyond CRATE-1's four.
  `exec.rs` names no other workspace crate, by the same scan. If they do, step 3 grows.
- That the `gh` runner fits the `Transport` trait for every call it makes today.
  `--include` gives the status and headers of a REST call; step 1 finds out for the
  rest.
- The tier rules were read (`config::github`, `gh::tier`), not run: no destination path
  was classified. No fleet's configured `tier3_paths` was read; the example
  configuration's names the paths as they are today.
- Which build a fleet's gate runs when a move lands. CRATE-6 relies only on it being
  step 0's or later.
- That the recipe's and CI's checkouts hold the merge base with `main`. CRATE-5 fails
  without it.

### 13.7 Options not taken

| Option | Why not |
| --- | --- |
| Steps 0 to 5 only, no release crate | leaves release, release-back, bump and tap in the flow crate, a third of what should leave it |
| Five crates now (forge, gate, train, coord, release) | about 60 module edges to cut in the hottest files while the slices are open: a rewrite, not a move |
| Steps 0 to 2 only, one layer and no new crate | `install` keeps its own transport, and nothing stops the forge code depending on flows again |

### 13.8 Decision (owner)

Recorded on hgl-ai#936, 2026-12-04, as "Owner decision (HPH, 2026-12-04, relayed by the
operator) on q-156e6864: **a**. One `hgl-ai-forge` crate with one HTTP and paging layer
(install uses it too); a release crate (release, release_back, bump, tap);
coord/gate/train stay in one crate under the CI ratchet, with gate.rs, train.rs and
routing.rs split into modules in place. Migration as proposed (steps 0-7), all after the
open forge slices land; none is rewritten and #838 waits for none of it."

Nothing was built or run: this is a design, read against the code at dde40a2a.
