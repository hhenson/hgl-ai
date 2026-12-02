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
| Stream | `HGL_TIMER`, subjects `hgl.timer.>` | **memory** storage, `max_age` 1 h; a wake-up only, nothing decides by it (TIMER-10) |
| Consumer | `timer-<user>`, one per `call` registrant | durable, filter the one concrete subject `hgl.timer.fire.<user>`, explicit ack, `ack_wait` 60 s; provisioned by the admin (TIMER-20), never made by a client |
| Consumer | `req-intake`, the generator's intake (a name no `timer-<user>` can take) | durable, filter `hgl.timer.req.>`, explicit ack; provisioned by the admin; only `timer` pulls and acknowledges |
| KV | `HGL_TIMERS` | file storage, history 5; the generator is its only writer, and every write is fenced (TIMER-18) |
| KV | `HGL_TIMER_RESULTS` | file storage, history 5, no age limit on records, per-message TTL allowed for purge markers; registrants' results and bridges' deliveries, removed only by TIMER-22 |

| Subject or key | Writer | Content |
| --- | --- | --- |
| `hgl.timer.req.<requester>` | that user, of a role TIMER-16 lists | a signed request with a request id and the owner it is for: `put`, `cancel`, `fire`, `pause`, `resume` |
| `hgl.timer.fire.<user>` | `timer` only | a signed fire: `name`, `gen`, `seq`, `due`, `not_after`, the registrant's opaque `data` (at most 1 KiB) |
| `hgl.notes.timer.<seat>` (in `HGL_NOTES`) | `timer` only | sender `timer` (reserved, PROTO-7); kind `note` or `tick`; `timer: {id, gen, seq, owner}`; `not_after`. `all` and a role are one note per seat here; there is no broadcast subject |
| `HGL_TIMERS/def.<user>.<name>` | `timer` only | the accepted registration (with any note body or `data`), its `gen` and the request's signer |
| `HGL_TIMERS/st.<user>.<name>` | `timer` only | state (TIMER-9), with the owner and a one-line schedule; no body, `data` or `detail` |
| `HGL_TIMER_RESULTS/res.<user>.<name>` | that user | the registrant's durable result of a `call`: `{gen, seq, state: started\|done, status, exit, ms, detail}`; `detail` is one bounded, redacted line |
| `HGL_TIMER_RESULTS/dlv.<bridge user>.<seat>.<user>.<name>.<gen>.<seq>` | that bridge's user, serving `<seat>` | one fire's delivery to one seat, signed: `{status, at}` (TIMER-21) |
| `HGL_TIMER_RESULTS/idx.<user>` | that user | the `res` and `dlv` keys that user still has in the bucket (TIMER-22) |
| `HGL_TIMERS/win.<user>.<name>` | `timer` only | a window's level (TIMER-8) |
| `HGL_TIMERS/req.<requester>.<request id>` | `timer` only | a request's result (accepted, the `seq` a `fire` got, or refused with its reason); removed after 1 h |
| `HGL_TIMERS/act.<user>` | `timer` only, from the service's signed request | the actions a service accepts in a `call` registered for it (TIMER-16) |
| `HGL_TIMERS/hb` | `timer` only | the generator's heartbeat, every 30 s: instance, lease, `ready`, the stream's creation time, counts of timers, armed, overdue. Not in `HGL_HOSTS`: `Bus::hosts` and the console's Hosts table read every record there but `builder.*` as a bridge's |

Two users are kept apart. The **requester** signs and publishes a request and reads
its result. The **owner**, `<user>` in every other row, is whose timer it is: its
`def`, `st`, `res` and fire subject. They are the same unless the owner or the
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
  - read and write `res.U.>` and `idx.U` in `HGL_TIMER_RESULTS`, pull and acknowledge on `timer-U` alone
    (`CONSUMER.MSG.NEXT.HGL_TIMER.timer-U`, `$JS.ACK.HGL_TIMER.timer-U.>`), only for a
    `call` registrant; no consumer create, update or delete on `HGL_TIMER` for anyone
    but the admin;
  - read `def.U.>` and `req.U.>`; read `st`, `win`, `act` and `hb`, and list the
    bucket's keys. Listing needs `Target::StreamInfo("KV_HGL_TIMERS")`, as the screen's
    grants have: `Target::Keys` gives only direct gets, and a direct get over a
    wildcard returns one message (r1's probe). `timer list`, the coordinator's check
    and the console read by a listing and then a get per key; nothing in this design
    needs a wildcard watch, which a role account cannot make. The console's user and
    the controller's own user (TIMER-16) also read every `def` and `res`; a shared
    host user never does;
  - a bridge's user reads and writes `dlv.U.>` and `idx.U` in `HGL_TIMER_RESULTS`
    (TIMER-21, TIMER-22): it reads its own record back after a restart to move it on
    by compare-and-set. No writer lists that bucket;
  - `timer`:
    - publish `hgl.timer.fire.>` and `hgl.notes.timer.>`; pull and acknowledge on
      `req-intake`; `STREAM.INFO.HGL_TIMER` and `CONSUMER.INFO.HGL_TIMER.*` for
      TIMER-20's readiness;
    - read, list and write `HGL_TIMERS`; read and list `HGL_TIMER_RESULTS`. While a
      call runs it reads that one `res` key every 2 s, and a note's `dlv` keys by
      name; it makes no consumer on either bucket;
    - `HGL_LOCKS`: `STREAM.INFO.KV_HGL_LOCKS`, which `Bus::lock_acquire` reads to
      identify the bucket before its first write; read and write `timer.generator`
      (contention and a refresh's recovery read the key itself); read `seat.*`. Read
      and list `HGL_HOSTS`;
    - it writes no result and creates no stream and no consumer.

  The generator checks again what the hub enforced: a request's signer is the
  requester `U` whose subject carried it, and a `res` is read only at its owner's key. It reads the hub user registry again whenever
  its directory changes (TIMER-1), since `server user add` and `--rotate` reload the
  hub without restarting its services. Test: of two users of one role, neither can pull or
  acknowledge the other's consumer, publish its requests, write its `res` or read its
  `def`; and, with the services' own credentials, a registration runs through to its
  result key and a call through to its `res`.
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
    expired, and registered again starts above every `gen` it had, and a `res` left
    from before matches nothing: recovery and the registrant compare `gen` and `seq`
    whole. The generator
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
  | Builder service, and a build agent's seat when one exists | `call` or `note` to itself | a nightly full build of `main` per repository; a cache prune each week; a toolchain probe each day |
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
    <repo>`; a builder: `build-main <repo>`), so TIMER-2 holds: no command is named.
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
    requester, nothing else; the controller's also reads every `def` and `res`. The
    host's shared user gets none of this. A request from a `timer-seat` user is taken
    only when its registry entry's host holds that seat's lease; otherwise it is
    refused, with the reason.
  - **Signer to host.** Neither a host record nor a lease records a key, so the
    registry does: an entry gains `host`, the label of the host that uses it (the
    user's name by default, as `server user add build-1` already has it), and a
    `timer-seat` entry its `seat`. The generator maps a signer to its registry entry,
    then to `HGL_HOSTS`' record and the lease holder of that label. The same mapping
    places a bridge's `dlv`: written under the bridge's own user, and confirmed by
    the holder recorded at the fire or the lease at the read (TIMER-21).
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
    included, for `timer list` and `show`, then go.
  - `window`: spans by weekday and time in a zone, with excepted dates (TIMER-8).
- **TIMER-6 — Always armed** (*proposed*). Accepting a registration computes `next`:
  `after` first fires `first` (default 30 s) after acceptance, the others at their next
  slot. A timer that is enabled, not paused and without `next` cannot be written; the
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
  *proposed*). On disk: registrations and state (`HGL_TIMERS`), each `call`'s result and
  each note's delivery (`HGL_TIMER_RESULTS`). In memory (`HGL_TIMER`): fires and requests; a hub restart
  drops them, and nothing is decided by what the stream remembers. `st` holds `{gen,
  owner, schedule, armed, next, phase, seq, due, fired_at, deadline, to, request,
  queued, last: {seq, due, fired_at, done_at, status, exit, ms}, fails, misses, paused_until, recent[16]}`;
  `schedule` is one line (`after 3m`), and a result's `detail` stays in `res`.
  `status` is
  `ok`, `fail`, `deferred`, `timeout`, `expired`, `superseded`, `late`, `no-target`,
  `missed`, or for a note `published` and then the bridge's word (TIMER-21).
- **TIMER-10 — One action per fire, decided on disk** (*proposed*).
  - **Generator, a `call`.** (1) a fenced `st` write (TIMER-18): `phase: firing`, the
    new `seq`, `due`, `fired_at` (the instant of this write) and `deadline`
    (`fired_at` plus `max_run`); a republish changes neither; (2) publish; (3) `st`: `running`, and `next` for `every`, `cron`
    and `at`; (4) on the result, `st`: `idle` with `last`, and `next` for `after`.
  - **Generator, a `note`.** (1) the same write, with the recipients and the host holding each seat's lease (TIMER-21); (2) publish to
    each; (3) when the hub has acknowledged every publish, `st`: `idle`, `last` as
    `published`, and `next` (for `after`, from that moment). A note is never
    `running` and has no `max_run`: the hub's acknowledgement releases the schedule,
    and what a seat does with the note is TIMER-21's, apart from the schedule.
  - **Registrant.** It pulls a fire, verifies the generator's signature, and reads its
    own `res` and the timer's `st`. A `res` at this `gen` and `seq` that is `done`, or
    at a higher one: acknowledge, do nothing. The same when `st` does not hold this
    fire as the one in flight: its `gen` and `seq` are not `st`'s, or `st` is not
    `firing` or `running`, or the timer is gone. So a completed fire is refused by
    `res` while `res` is there, and by `st` once the generator has recorded it, which
    is the only time `res` may go (TIMER-22): a fire redelivered because its
    acknowledgement was lost repeats nothing in either order of cleanup. A fire past its `not_after` that it has not started,
    a late first delivery included: acknowledge, do nothing; it starts no new work
    past the expiry. Otherwise it writes `res` `started` by compare-and-set,
    acts, writes `res` `done` with the outcome, then acknowledges. A fire for a `seq` it is
    running now is not started again: it is kept in progress until that run ends. A
    `started` it finds at this `seq` with no run of its own alive is a cut-off run,
    and it acts again: a `call` is at least once,
    so a registrant's action must be safe to repeat (a train pass is, under the landing
    lock).
  - **Recovery** runs at a generator start, a new lease and a new stream creation
    time (TIMER-20), for each timer in `firing` or `running`:
    1. `res` is `done` at this `gen` and `seq`: record it; `idle`. A result is on disk
       before the acknowledgement, so a restart after it loses nothing.
    2. `res` is `started` at this `gen` and `seq`: the action began, and may be running
       still. The timer stays `running` to the `deadline` its `firing` write recorded,
       whatever `not_after` says: a slot due at 100 with `max_run` 300 and issued late
       at 110 runs to 410, where one issued at 100 is timed out at 400; then it is `timeout` by TIMER-11. Within
       `not_after` the fire is also published again, which restarts a cut-off run and
       which a live run ignores.
    3. No `res` at this `gen` and `seq`, and `now` within `not_after`: publish the same
       fire again. A recreated stream has forgotten the id (the reviewer's probe:
       accepted again at once), and the registrant's `res` check is what makes it one
       action.
    4. No such `res`, and past `not_after`: the fire was never started and is
       `expired`: a miss for a recurring timer, which goes on by TIMER-12; for a
       one-shot the terminal outcome `missed` and an alert, kept as `finished` for
       TIMER-5's 24 h.
  - **Notes** are on disk in `HGL_NOTES`, whose dedup window is 24 h. For a note timer
    found in `firing`, the generator first reads the `dlv` record of each recorded
    recipient for that `gen` and `seq`. A record there proves the note was published
    to that seat before the stop: the fire is `published`, and that recipient takes
    the record's status (a `turn-ok` written during a nine-day outage is filed). A
    recipient without a record gets the note published again, but only within
    `not_after`, which is at most 12 h, so the same id is always inside the dedup
    window; past it that recipient is `expired`. The fire is `expired` only when no
    recipient has a record.
- **TIMER-11 — Outcomes, long steps and overlap** (*proposed*).
  - **One fire in flight per timer.** While one runs, a slot that comes due is not
    fired. When the result or a `timeout` arrives and slots came due meanwhile:
    `misfire once` fires one now, for the newest, and adds the others to `misses`;
    `skip` fires none. A manual `fire` while one runs is queued, at most one, answered
    `queued`, and fired on completion in place of the catch-up.
  - **Long steps.** No `res` `done` by `max_run` (default 5 min; a train: the helper's
    ceiling and its cleanup, 25 min) is `timeout`: an alert, and the timer is free
    again. The scheduler never signals a step; a step ends by its own deadline. A
    result that arrives after its `timeout` goes to `recent` as `late`. The registrant
    also runs one action per timer: a fire that arrives while the last still runs
    waits (`in_progress` every 20 s) and then runs, or is dropped past `not_after`. So
    a step that outlives `max_run` delays the next and never overlaps it.
  - **After a failure.** After `fail` or `timeout` an `after` timer fires again after
    `first`, doubling to its period.
- **TIMER-21 — A note's outcome is its delivery** (*proposed*). `published` says only
  that the hub took the note. The bridge serving the recipient then writes
  `dlv.<bridge user>.<seat>.<user>.<name>`, under that fire's `gen` and `seq`: `delivered` (a turn, or `note wait`, took
  it), `turn-ok` or `turn-failed`, `expired` (past `not_after`, no turn), `coalesced`
  (a newer fire of the timer was delivered in its place) or `deferred` (held for the
  tick, hgl-ai#727). Whose word a `dlv` is, is settled without
  needing the lease to be the same later, since a bridge may release or hand over
  the seat before the generator reads the record (a `turn-ok` written during an
  outage, the seat moved since):
  - the fenced `firing` write records, for each recipient, the host holding the
    seat's lease at that moment (`to: [{seat, host}]`), read from `HGL_LOCKS`;
  - a `dlv` is **confirmed** when its writer's host (TIMER-16) is that recorded
    holder, or holds the seat's lease when the generator reads the record;
  - a `dlv` from any other bridge (the seat moved after the publish and again before
    the read; or no host held it at the publish) is filed as **reported**: its
    status is shown, marked as not confirmed, and a confirmed record for the same
    fire and seat replaces it. It is never dropped as `expired`;
  - nothing but the display depends on a `dlv`: the schedule was released by the
    hub's acknowledgement (TIMER-10).

  The generator files each status under the fire it names: the entry of `recent`
  (and `last`, when it is the same fire) with that `gen` and `seq`, per recipient for
  `all` and a role. Feedback for fire N that arrives after N+1 has fired updates N's
  entry and leaves `last` alone; feedback for a fire older than `recent` holds is
  counted and dropped. There is one record per fire and recipient, so a report on
  fire 4 after fires 5 to 8 were reported erases nothing; the generator reads by
  name the records of the fires still in `recent` that have no final status. A
  restarted bridge reads its own record and moves it on by compare-and-set. A record
  stays until TIMER-22 lets its writer remove it.
  Delivery is read from disk, so a generator
  restart loses none: a fire with no `dlv` stays `published`, which the console
  shows as unconfirmed, as it does for a bridge without this.
- **TIMER-22 — Results are kept until the generator has recorded them** (*proposed*).
  Nothing in `HGL_TIMER_RESULTS` expires by age: a one-shot that succeeded while the
  generator was down for longer than any age limit would be read as `missed`, and a
  weekly note would lose its delivery. A record goes only by reconciliation, and only
  its writer removes it.
  - **`res`** is one key per timer, replaced by the next fire, so it does not grow. Its
    registrant removes it when the timer is gone (no `def`), or when `st` shows that
    `gen` and `seq` recorded with a terminal status in `last` or `recent` and the
    timer is `finished`. By then `st` refuses that fire (TIMER-10), so removing `res`
    before or after a redelivery makes no second action.
  - **`dlv`** is one key per fire and recipient. Its bridge removes it when `st` shows
    that fire's entry carrying the same final status, when the fire has left
    `recent` (it is no longer shown), or when the timer is gone.
  - **A writer finds its records by its own index, not by listing.** `idx.<user>` in
    the same bucket names every `res` and `dlv` key that user still has there. The
    writer adds an entry (the key and a nonce) to its index before it creates the
    record and takes it out after the removal below, each by compare-and-set. A
    restarted or replaced writer reads the one index key it is granted and checks
    each entry against `st`, so a record whose fire left `recent`, or whose timer
    went, while the writer was down is still found and removed. The index holds only
    what is outstanding; the bridge works through it on each write and in its daily
    report.
  - **An entry without a record is settled on the record's key.** A creator may be
    between its two writes, in this process or another of the same user, so a sweep
    must not just drop the entry (the reviewer's interleaving: the entry removed,
    then the record created, then a restart, and nothing names the record). Both
    sides write the record's key conditional on the revision at which they read it
    absent, so exactly one wins:
    - the creator creates the record at that revision; refused, it starts again from
      the index entry;
    - the sweep writes a `void` record at that revision; refused, a record exists and
      the entry stays. Having won, it purges the `void` and then removes the entry
      with that nonce.
    - A creator that loses to a `void` adds a fresh entry with a new nonce before it
      tries again, so the sweep's removal of the old nonce cannot take the new one.
      After its create the creator reads the index and adds its entry again if it
      is not there.
    - A stop at any point leaves an entry with a record, an entry with a `void`, or
      an entry with nothing: each is handled by the next pass, and no record exists
      without an entry. `doctor` on the hub, which can list, still counts any.
  - **Removal frees the storage.** A compare-and-delete leaves a marker and the
    key's history in the stream for ever (the reviewer's fixture: 32 keys deleted,
    32 subjects and 96 messages left). So removal is a purge of that one subject,
    conditional on the revision the writer read, whose marker carries a TTL of 1 h:
    the history goes at once and the marker after the hour. A key that `st` does not
    yet show as recorded is never purged. The exact headers are fixed by the live
    test below; this design has not run them.
  - A generator down for any length finds every unrecorded result still there, and a
    writer down for any length leaves only records its index names. `doctor` on the
    hub, which can list the bucket, counts records no index names and records whose
    timer is gone.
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
  (`def`, `st`, `win`, `act`, `req`, `hb`); results and deliveries are in another
  bucket for this reason. Taking the lease writes an epoch key in `HGL_TIMERS`; that
  write's sequence is the holder's token. Every write and delete there carries
  `Nats-Expected-Last-Subject-Sequence` over all of the bucket's subjects and its
  sequence is the next token, so a successor's epoch refuses every later write of the
  former holder, which then stops. The lease is bound to the bucket's identity as
  the landing lock's is. Step 1 of TIMER-10 is such a write, so a fenced-out holder
  starts no new fire. One it had already written ahead may still be published late:
  the registrant drops it by `res` (that `seq` done, or a higher one), the notes
  stream by its id, and the bridge by `seq`.

  | Event | Result |
  | --- | --- |
  | Generator restart | reconciles `def` and `st` (TIMER-4), then TIMER-10's recovery and TIMER-12 |
  | Hub restart | the admin's hub-start step provisions the stream and consumers (TIMER-20, hgl-ai#749); the generator waits, verifies them, then runs TIMER-10's recovery; notes in `HGL_NOTES` are kept |
  | Stop after the action, before `res` `done` | the fire is published again and the action repeats |
  | Stop after `res` `done`, before the generator reads it | the result is read from disk; nothing repeats |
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
- Bodies and `detail` lines are bounded and redacted before `res`, alerts and logs.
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

1. **Trains.** The runner registers; an old user timer beside it is safe (the landing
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

*Proposed.* The PC rules cited are `trial` in `HGL_PRECHECK` today. Unit, on scripted
time:
- schedule arithmetic: epoch multiples, cron with zone changes, `after`, windows at
  UTC weekday, weekend and excepted-date boundaries (hgl-ai#545's cases);
- TIMER-6 as a property: every accepted registration has a `next`;
- a stop between each pair of TIMER-10's steps, on the generator and on the registrant,
  then a restart: one action per fire, or a repeat only where TIMER-10 says so; both
  crash orders around the publish and around `res` `done` (PC-10);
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
- TIMER-21: each `dlv` status, and one from a host without the seat's lease ignored;
  two ticks in a row with the first's feedback arriving after the second fired: each
  entry has its own status and `last` is the second's; a note timer is `idle` once
  the hub acknowledged the publish, with no `timeout`;
- TIMER-18: a holder that stalls before its first `def` write and resumes after a
  takeover has that write refused, and the successor arms nothing from it;
- recovery with the registrant kept alive across a generator restart: a `started`
  call past `not_after` and inside `max_run` stays `running` and its result is
  recorded; a one-shot that ends `missed` or `timeout` is listed for 24 h;
- a fire first delivered after its `not_after` starts no work;
- a name cancelled and registered again while its old `res` is still there: the first
  call runs;
- the train name at 58, 59 and 100 characters and with dots: at most 64 characters,
  distinct, the same from registration, `doctor` and the cutover;
- a request for the controller's authority from a host's shared user is refused; one
  from a `timer-seat` user whose host does not hold the seat's lease is refused;
  `client install` refuses a `timer-seat` credential in a login shared with an
  implementor seat, and `doctor` fails there; a `dlv` under another bridge's user, or
  from a host without the seat's lease, is ignored;
- `--for`: the requester reads its own result, the owner's `def` and fire subject
  carry the timer, and a requester other than the console or the controller is
  refused;
- listing: `timer list` from a role account returns every `st` key, with the
  `StreamInfo` grant and without a watch;
- TIMER-22, on scripted time: a one-shot that succeeds while the generator is down
  for eight days is recorded `ok`, not `missed`; a weekly note's delivery reported
  during a nine-day outage is filed, also when the generator stopped after the
  publish and before its `published` write: the recipient's final status is
  `turn-ok`, not `expired`; a `dlv` is removed only after `st` carries its status or
  the fire left `recent`; a stop between the generator's record and the writer's
  removal leaves a record that the next pass removes (PC-10);
- a registrant writes `done`, stops before its acknowledgement, the generator records
  it and the fire is redelivered: one action, with `res` removed before the
  redelivery and with it removed after;
- a bridge stops after `st` records `turn-ok` and before removing its `dlv`; the fire
  leaves `recent` and, in a second case, the timer goes; a fresh bridge process
  finds the record through `idx` and removes it;
- the index interleaving, on file-backed JetStream in the live tier too: a sweep runs
  between a creator's index write and its record create, with a stop and a fresh
  process after each step of both sides; in every order the record is named by an
  entry or does not exist, and a `void` is never read as a result;
- delivery authority: a bridge writes `turn-ok` during a generator outage, then
  releases the seat, and in a second case hands it to another host, before recovery:
  the status is filed as confirmed from the holder recorded at the fire, not
  `expired`; a record from a bridge that was neither that holder nor the holder at
  the read is shown as reported, and a confirmed one replaces it;
- a late scheduled fire through a generator restart: issued at 110 for a slot due at
  100, it is still `running` at 405 and `timeout` at 410;
- delivery feedback for fire 4 after fires 5 to 8 reported, and after a bridge
  restart: fire 4's entry in `recent` takes it;
- a `--for` registration: the result is under the requester and its retry finds it;
- `note wait` and `note peek` apply the same expiry, newest-fire rule and banner as the
  bridge; a timer note under the routed-note signing domain is refused;
- a note to `all` or a role from triage or a builder refused; the registry read again
  after a user is added or rotated; a finished one-shot listed for 24 h, then gone;
- a request with no result: the client retries one id three times, then exits 10;
- unsigned, wrongly signed and over-limit requests refused; each row of TIMER-16's
  table, with an implementor's and a reviewer's request refused, a seat named by a host
  that does not hold its lease refused, and a `--for` call outside the service's listed
  actions refused; a fire signed by another key, and a `res` under another user's key,
  ignored (PC-12);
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
  acknowledge), requests, `res` and `def`; a client cannot create a consumer on
  `HGL_TIMER`; a call-capable user named `requests` has its own `timer-requests`
  beside `req-intake`, each with its own filter;
- TIMER-22 on role accounts: a bridge and a registrant reach their own `idx`, `res`
  and `dlv` keys and cannot list the bucket or read another user's index; after 32
  delivery keys are reconciled and purged and their markers expire, the stream
  holds no subject or message of theirs, while one unreconciled key and its value
  survive; a purge at a stale revision is refused;
- the lease with the timer credential on role accounts: acquired at start, contended
  by a second generator, and acquired again after it is lost;
- a user added and one rotated while the unit runs: both can register without a
  restart, and the unit still cannot read the secrets;
- TIMER-20, with the hub-start provisioning of hgl-ai#749: a hub restart with the
  generator kept alive, and one with it restarted:
  no fire before the stream and consumers are back; a fire in flight is published
  again and acted on once; one whose `res` was `done` is not repeated;
- on Linux, the generator's unit cannot read the coordinator's token or the admin
  credential;
- on Linux, the runner under the new sudoers line reaches the helper's
  `--check-train`.
