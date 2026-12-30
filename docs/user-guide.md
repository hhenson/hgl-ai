# User guide

For the owner and operators. For the architecture, read [how it works](how-it-works.md).

## What hgl-ai is

`hgl-ai` runs a team of coding agents (Claude Code, Codex, Antigravity) on one or
more machines.

- You set priorities, answer questions and cut releases.
- Agents triage, implement, review and land changes.
- The forge, an internal Forgejo on the hub host, is the record: issues, pull requests,
  reviews and merges. GitHub is only the public mirror and the release target.
- A hub on one machine passes messages ("notes") between agents.
- One program, `hgl-ai`, does everything: install, run, report.

A **seat** is one agent position, such as `w1` or `r1`. It has a role and a model.

## Install

### What you need

| Need | Notes |
| --- | --- |
| A hub host | Always on and reachable. Linux is the simplest. |
| Client hosts | Where agents work and builds run. The hub host can be one. |
| A private network | A tailnet, WireGuard or an SSH forward between hosts. |
| The forge | Forgejo on the hub host ([setup](install-profiles.md#forge-hub-host)), with your account and the fleet's. |
| `git` 2.43 or newer | On every client. Seat users reach the forge with the token `hgl-ai forge credential` places. |
| Agent CLIs | `claude`, `codex` or `agy`, signed in by the user that runs the seats. |
| `tmux` | Only for an interactive seat. |

### Get the program

```sh
brew install hhenson/hgraph/hgl-ai
```

The package is for Apple Silicon Macs and Linux (x86_64, arm64). It needs the
formula to be merged in the tap. At the time of writing that pull request
(homebrew-hgraph#16) is still open. Until it merges, build from source with Rust
1.89 or newer, from the public mirror:

```sh
cargo install --locked --git https://github.com/hhenson/hgl-ai hgl-ai
```

On a Mac client, the program must also live where the service accounts can run
it, not under your home directory.

### Choose a shape

| Shape | Good for | Read |
| --- | --- | --- |
| Solo: one Linux machine, one user | Trying it out. Agents can read everything you can. | [install.md](install.md#solo) |
| Guarded server | Unattended agents; hub secrets kept from them. | [profiles](install-profiles.md#guarded-server-one-host) |
| Several hosts and builders | More capacity or more platforms. | [profiles](install-profiles.md#multi-host-and-builders-clients) |

The steps below are for the last two.

### 1. Server, on the hub host

```sh
hgl-ai server install --listen <tailnet-address>
```

- This installs the hub and the coordinator, and the console once it is
  [set up](#console).
- They run as their own [configured OS user](install-profiles.md#service-identities).
- Run it as yourself. It shows each root step and asks before running it.
  `--print-root-steps` prints them instead.
- For a Forgejo profile, pass `--keep-token` to skip the installer's legacy
  GitHub coordinator token prompt, and set `[github.profile_tokens].<profile>`
  to the path to the coordinator's mode-0600 token file (Forgejo ignores
  `[github] token_file`; see [Forge setup](install-profiles.md#forge-hub-host)
  and [credentials](install.md#credentials)). For a legacy GitHub profile, omit
  `--keep-token` and enter the token value when prompted (or press Enter to keep
  the current one); the installer writes it to `[github] token_file`.
- It prints the client command to use next.
- Preview with `--dry-run`.

A hub on a Mac works, but that machine must not sleep. Warnings and sleep handling
are planned (#413, #414).

### 2. One hub credential per client host

The hub host already has one. For each other host, on the hub:

```sh
sudo -u hgl-ai env HOME=/var/lib/hgl-ai hgl-ai server user add build-1 --role seat
```

Use the server account and home for the host OS. Copy the credential file it
names to that host by a secret manager or by hand. Keep it mode 0600.
A builder gets its own `--role builder` credential.

### 3. Client, on each host

Run this as yourself. `--host` is a short label, not a network name. On the hub
host the credential is already at `~/.config/hgl-ai/hub.token`.

**Linux**

```sh
hgl-ai client install --hub nats://<hub>:4222 --token-file <credential> --host build-1
```

This writes `config.toml`, installs the skill into each agent CLI, and starts the
bridge and builder services. Add `--no-builder` for no builder, and `--linger` so
services survive logout. A builder whose verdicts gate merges needs its own OS
user ([Linux setup](install-profiles.md#linux-seat-host-and-builder)).

**macOS**

```sh
hgl-ai client install --hub nats://<hub>:4222 --host mac-1 \
  --token-file <seat-credential> --builder-token-file <builder-credential> \
  --print-root-steps
```

Review the script, then run it, or repeat without `--print-root-steps` and
confirm. Add `--no-builder` (and drop the builder credential) for seats only.
Then, in the new seat account, sign in the agent CLIs and place its forge token
(`hgl-ai forge credential`):
[macOS setup](install-profiles.md#macos-seat-host-and-builder).

### Multi-user or single-user Mac

| | Multi-user (available) | Single-user (planned, #412) |
| --- | --- | --- |
| Who runs agents | Separate non-admin accounts: seats and builder | Your own login |
| Admin rights to install | Yes (`sudo`) | No |
| Agent sign-ins | Separate, made once in each account | Separate, kept apart from your own |
| Your keychain, SSH keys, forge token | Out of reach by account separation | To be held back by a sandbox |
| Runs without you logged in | Yes | No |

Both modes are meant to stay. Today `client install` on a Mac sets up
multi-user. Seatbelt sandboxing of Mac seats and builds is planned (#411).
Until then, account separation alone does not stop a process from opening things
on the logged-in user's screen (#404).

### 4. Seats

On a multi-user Mac, run `seat` and `agent` commands in the seat account's shell,
not your own ([how to open it](install-profiles.md#macos-seat-host-and-builder)).
Your own login has a different `config.toml`, or none.

```sh
hgl-ai seat add controller --role controller --runtime codex --tier frontier --effort high --headless
hgl-ai seat add w1 --role implementor --runtime codex --tier frontier --effort high
hgl-ai seat add r1 --role reviewer --runtime claude --tier frontier --effort xhigh
```

- Roles: `controller`, `triage`, `architect`, `implementor`, `reviewer`. A
  documentation role is planned (#420).
- Give reviewers a different model family from implementors. Review needs it.
- On a paired client, run `hgl-ai bridge handover` to apply seat changes while
  running turns finish.
  On a multi-user Mac, run it as the installing owner.
- Without `--headless` the controller is interactive:
  `hgl-ai agent start controller`, then `hgl-ai agent attach controller`.
  A headless controller wakes on notes, your answers and a timer.

### 5. Point it at your repositories

Set `[github] owner` and `repos`, and each repository's forge profile under `[forge]`
([forge](install-profiles.md#forge-hub-host)), in `config.toml` for the hub's server user and
for each client. On a multi-user Mac, each service account has its own file. The
defaults name this fleet. See [configuration](design.md#3-configuration).

Services read the file when they start, so restart them after editing it:

| Where | Restart |
| --- | --- |
| Hub, Linux | `sudo systemctl restart hgl-ai-coord.service`, and `hgl-ai-console` and `hgl-ai-slack` if installed |
| Hub, Mac | `sudo launchctl kickstart -k system/<namespace>.coord`, and `.console` and `.slack` if installed |
| Client, Linux | `hgl-ai bridge handover`, and `hgl-ai builder handover` if installed |
| Multi-user client, Mac | `hgl-ai bridge handover`, and `hgl-ai builder handover` if installed |

A `--same-user` hub uses user services instead
([solo](install.md#solo)).

Import each repository's build recipe on the hub. Only the hub's admin may do it:

```sh
hgl-ai build recipe import recipes/<repo>.toml
```

Run it as the server user with the admin hub credential
(`HGL_AI_HUB_CREDENTIAL`). See [recipes](build.md#1-recipes).

- When a pull request changes a recipe, the lander activates changed recipes from the
  merge commit (including configured and active repositories' `recipes/<repo>.toml`
  when `hgl-ai` lands). A forge landing script can run `hgl-ai build recipe activate
  <SOURCE_REPO> <MERGE_SHA>` with the lander/admin hub credential, and `hgl-ai build
  recipe check [REPO]` verifies active hub recipes against `main` (reporting the `main`
  commit SHA on drift).
- On an enabled macOS bridge, use `hgl-ai build recipe import --review recipes/<repo>.toml`
  in your task turn after pushing the recipe to your open Forge PR. Run the step with
  `hgl-ai build run REPO --recipe-rev REV --steps STEP`. The controller, lander and
  admin credentials also support direct review imports.
- Without a checkout, stage a pull request's recipe from the forge:
  `hgl-ai build recipe import --review --repo REPO --pr N --head SHA` (hgl-ai#1550).
  SHA must be the full head of open PR N or an earlier commit of its branch.
  A seat credential, such as the controller's tree-less turn, needs
  `[github] landing_via_sudo`; the lander helper stages it.

### 6. Check

```sh
hgl-ai doctor
```

Run it on every host. On a multi-user Mac, run it in the seat account's and the
builder account's shells. See [doctor](#doctor).

### Optional parts

#### Console

A private web page for status, questions, conversations and telemetry. It needs
a stable HTTPS name and at least one sign-in provider (GitHub, Apple or Google),
then passkeys. Follow [console setup](install-profiles.md#console-hub-host).

#### Slack

Private channels beside the console. Follow
[Slack setup](install-profiles.md#slack-qa-design-and-status).

#### Notifications

Phone push (ntfy), Slack webhook or email for urgent questions. See
[console setup](install-profiles.md#console-hub-host), step 6.

#### Auto-land

The controller sends a Land ask when the [gates](owner.md#landing-gates)
pass. On a [served repository](install-profiles.md#lander-service) the lander
service checks it again and lands it. A refusal note explains what to fix.
Use `hgl-ai land pending` to see open asks. The controller never waits for
the operator there. The operator handles the remaining manual repositories.

Choose one runner per repository. Keep the [restricted helper](install-profiles.md#auto-land-owner-setup)
for exceptions. A [train timer](install-profiles.md#landing-train-timer)
or `coordinator_lands` also needs exclusive control.

## Daily use

Run the commands below on a client host. On a multi-user Mac, run them in the seat
account's shell.

### Console

| Page | What you do there |
| --- | --- |
| Status | Read the latest reports. |
| Questions | Answer what agents ask. Open ones first, by priority. |
| Conversations | Start a topic or reply to one. |
| Telemetry | Watch hosts and seats, tasks, pull requests, queue, backlog, landings, builds, usage. |

Telemetry is read-only. Landings shows each train's real order: every car's
proposed main, step and estimated landing, and the cars building ahead. A
separate table lists waiting pull requests. Details:
[owner channel](owner.md#3-telemetry).

### Slack

| Channel | Use |
| --- | --- |
| `#hgl-qa` | One message per question. Answer with its buttons, or reply in the thread. Mention the app to start a conversation. |
| `#hgl-design` | Mention `@HGL AI` to start a design talk with the architect. Needs a seat named `architect`. Close it with the Close button. |
| `#hgl-status` | Hourly digest from the bot. Replies there do nothing. |
| `#hgl-alerts` | Console notifications, such as `p1` question alerts: text plus a link. Replies there do nothing. |

An answer or a close in Slack counts the same as one in the console. Formal
approvals stay in the console.

`#hgl-alerts` uses a Slack incoming webhook, set as a `[[console.notify]]` channel
([console setup](install-profiles.md#console-hub-host), step 6). The webhook URL is
a secret: keep it in `webhook_file`, mode 0600. Notification channels are tried in
order, so the alert reaches Slack only if no earlier channel accepts it.

### Questions and answers

1. An agent asks. A question has a priority, context, options and a suggestion.
2. `p1` blocks work now and notifies you at once. `p2` blocks soon and is batched
   hourly. `p3` can wait and sends no notification of its own.
3. You accept the suggestion, pick another option, reject, or write your own.
4. The answer goes back to the agent that asked.
5. If it decides something, the controller quotes your words on the forge issue,
   with your handle and the date. Until then it is not a rule.

You can also comment on the forge. A comment with no agent tag is yours, and it
decides.

```sh
hgl-ai thread list --open
hgl-ai thread show <id>
```

### Status reports

The controller posts a report every two hours and after notable events: what
landed, what is in flight, what is blocked, and backlog changes. If the
controller stops reading its inbox, the coordinator posts a warning report.

```sh
hgl-ai status list
hgl-ai decision tail     # the controller's recent judgements and your rulings
```

### Hosts and builders

```sh
hgl-ai hosts             # live bridges: seats, models, running turn, free disk
hgl-ai builder list      # builders: platform, state, busy slots, tool versions
hgl-ai usage show        # subscription limits and reset times
hgl-ai tree list --stale # old or closed task directories
hgl-ai build list --failed
```

A host missing from `hosts` has no running bridge, or cannot reach the hub.

Use `hgl-ai builder drain <label>` to finish running jobs and queue new ones.
Start queued work with `hgl-ai builder resume <label>`. Fleet-wide `drain` mode
pauses build starts on all builders. They still accept requests into their queues.

### Doctor

`hgl-ai doctor` checks configuration, hub, agent sign-ins, skills, services,
credentials and disk. Each line is `ok`, `warn` or `FAIL`, usually with a fix.
It exits non-zero when anything fails. A running bridge or builder whose soft
file-descriptor limit is below its hard one is a warning: its steps inherit the
soft limit, and parallel steps can exhaust it until the service restarts.

A configuration that predates a schema change keeps loading: schema fields are
additive with defaults, and a deployment value the checks need but the file
does not set (such as `[slack] api_base`, or `[usage.kimi]` for a host with a
Kimi seat) is a FAIL finding with the lines to add, not a parse failure.

Run it after an install, an upgrade, or any odd behaviour. On a system install,
also run it as the server user.

## The work cycle

```mermaid
flowchart LR
    I[Issue] --> T[Triage] --> A[Assign] --> W[Implement] --> R[Ready]
    R --> V[Review] --> L[Land] --> D[Deploy]
    V -- findings --> W
```

| Step | Who | What you see |
| --- | --- | --- |
| Issue | You or an agent | A forge issue. |
| Triage | Triage seat | Default labels (see `hgl-ai gh labels show REPO`). `ready`: ready to take. `needs-owner`: waiting for you. `blocked`: waiting for something else. `priority`: goes first. |
| Assignment | Triage or controller | A task class (simple, standard, complex) picks the seat. `claimed` on the issue. |
| Implementation | Implementor | A `codex/` branch and a pull request. |
| Ready | Implementor | A `Ready` comment with the exact commit, and `pr-ready`. |
| Review | A reviewer of another model family | A `tier-N` label and review comments. Findings come back as `Sent back`. |
| Landing | Controller and designated lander | The controller's Land ask, a service or operator merge on the forge, and a `Landed` comment. Configured submodule pins are updated where needed; `projects.toml` entries are not pin-bumped. The task's directory is removed. |
| Deploy | Controller | For `hgl-ai` itself only. See below. |

What you decide: priorities, `needs-owner` questions, and releases where your yes
is needed ([Release approval](#release-approval)). On
`hgl-ai`, the label `risk-high` on an issue or pull request demands the
strictest review. Anyone may add it; only your removal clears it.

If an agent cannot go on, you see a `Blocked` comment saying why. More:
[how a seat works an issue](work.md).

### How a change lands

Mechanics: [builders and the gate](how-it-works.md#builders-and-the-gate).
Rules: [landing gates](owner.md#landing-gates).

- **One train per repository**, no admin merges ([ROLE-2](roles.md#1-team)).
  Cars go in Ready order unless `gh train order` sets another; the console
  Landings tab shows each train's real order.
- **Our builders decide.** The forge runs no hosted checks: each repository's
  gate builds (`hgl-ai build gate REPO PR`, judged as in ROLE-20) are its checks,
  and a failure on `main` is fixed forward ([ROLE-20](roles.md#2-gates)).
  GitHub's hosted checks gate a release instead.
- **Specification owner bar** (`hgl_spec`, `hgl_core`): the architect's sign-off
  or your exact-head approval, an independent review (Astra high, else Carbon
  high), and no open owner question or owner-question label (such as
  `needs-owner`) on the pull request or its task issues. `hgl_std` needs only
  the independent review.
- **Not your own pull requests.** Have an agent open and push them; nothing
  bypasses the gate for one you authored or last pushed ([ROLE-2](roles.md#1-team)).
- **Your caps** (2026-12-02). Open pull requests: `hgl-ai` 6, drafts included,
  landing-machinery fixes exempt; `hgraph` 2 (3 during model trials);
  `hgl-compiler` 2 feature pull requests, gate-machinery fixes exempt. `hgraph`
  order: build effort, then changes that affect the compiler, then the rest.
  The controller keeps them; no code enforces them yet (#522, #660).

### Deploy

After [hub setup](install-profiles.md#hub-deployment), `hgl-ai host deploy`
checks Forge main every five minutes. The controller can request an immediate
look with `hgl-ai schedule trigger hub-deploy`. Only a descendant of the installed
commit can advance. A newer landing during the build invalidates the candidate.

The helper compares configuration and doctor results before installation.
After saving install intent, the deployer reads Forge main again and hands
the checked candidate to the helper only if it still matches. This last
read sets the cutoff. The deployer holds the stage lock and the helper
locks its journal, verifies the checked snapshot and switches the files.
Neither lock blocks Forge landings. A landing after the cutoff, including
during the switch, is eligible on the next tick after verification.

Before building and again before switching, the deployer checks the
installed builder and bridge against their pinned identities and waits
for both standby slots to be free. This includes outgoing work on every
lane signed by the builder unit. The bridge signs with an isolated service
key. The deployer reserves both pairs, saves install intent and checks
again before the final Forge read and switch. It checks both Linux unit
pairs directly using the signed process IDs, even before a handover
appears in the heartbeats. While holding the reservation it connects
to each signed process over a local socket and checks the peer PID.
Both must report a settled slot matching the running cgroup, an inactive
standby and no pending jobs in either slot. Missing evidence defers the
switch. The installer inherits the reservation, so
a caller timeout cannot release it during the switch. An occupied standby defers
the commit to a later tick without recording a failure.
After installation the daemons restart themselves. Outgoing
processes can finish their work while the deployer verifies the successors.
Their signed heartbeats must match the pinned keys, host and commit and
be fresh since the switch. When enabled, the lander must report the
expected commit and no errors. Its last round and heartbeat publication
must both be at or after the switch and at most 120 seconds old.
The same checks apply after rollback. The hub stays up.
If verification fails, the deployer
restores the previous set and verifies it. Check `HGL_MANAGEMENT/deploy` for
the installed commit, work in progress, stage seconds and failed commits.
After a restart, a pre-switch intent with the original installation still
intact requires a fresh build and check. The deployer retries unreadable
helper status for up to 150 seconds, including any check to clear an
outstanding verification and the final status read. Both journal stamps
must resolve uniquely before rollback. Alert attempts without delivery
proof remain in `unconfirmed` for operator reconciliation. A healthy
installation continues checking main.
Each failed commit is skipped on future ticks. A `broken` record stops
deployment until the operator verifies and repairs the installation. An
unresolved installed or interrupted commit stops deployment before rollback.
Repairing the baseline leaves an untried main eligible.

When the active configuration reaches the same hub and a fresh capacity
snapshot is available, `config check` warns if `[fleet.open_prs]` differs from
the coordinator's limits. To compare staged files offline, run
`hgl-ai config check FILE --coordinator COORDINATOR_FILE`. Cap warnings go to
standard error and do not stop deployment.

## Releases

Versions are `YEAR.MONTH.COUNT`, for example `2026.11.1`.

### Release approval

The policy of the v3 release service (owner, 2026-12-24, hgl-ai#4341;
[release card](../design/v3/3-contracts.md#release)). `approval.REPO` under
`[release.prepare]` sets it for each repository, and `hgl-ai release status` shows it:

A release is complete when its commit is on `main`, its version is the one to release,
every proof and the rehearsal passed, every landing since the last release is reviewed,
and the repository has no open P1 bug and no open issue labelled `release-blocker`.

| Case | What happens |
| --- | --- |
| It is complete, `approval` is `none` (the default) | The release goes out without a question. You are told once it is out. |
| It is complete, `approval` is `owner` | You are asked once. Your yes counts for that version and commit only. |
| A proof, a review or the rehearsal is missing or failed, whatever `approval` says | Nothing goes out and you are not asked. The cause becomes an issue, and the release goes on once it is mended. |
| A P1 bug or a `release-blocker` issue is open, whatever `approval` says | Nothing goes out and you are not asked. The release waits until that issue is resolved, then goes on. |
| You want it out before a hold of these two kinds ends | `hgl-ai release override publish REPO COMMIT --reason REASON` asks for your yes and names each thing that is missing, failed or still open. It gives no yes itself. |

The service does not tag or publish yet: a run stops before the tag, and
`override publish` comes with a later piece (hgl-ai#4357,
[release unit](../units/release/README.md)). Until then a release goes out by the
instructions below, and the owner pushes or authorises each tag.

### Release without the service

Follow the operator release procedure in [Cut a release](install.md#cut-a-release)
for automatic verification, release-back publication and optional tap landing.

- **Release-back repositories** (working origin on Forgejo, public release target
  on GitHub under `[release.repos.<repo>]`): run `hgl-ai gh bump REPO` for the
  start-to-finish release (it opens and lands the version-bump PR on the working
  forge, publishes release commit `R` to GitHub, and pushes the GitHub version tag
  at `R`). Use `hgl-ai gh release publish REPO` to publish or resume publication
  after the version-bump PR has already landed on the working forge
  ([Cut a release](install.md#cut-a-release) and
  [version publication](release-back-install.md#version-publication)). Do not tag
  and push working `origin/main` by hand: on a Forgejo origin that pushes the tag
  to Forgejo rather than GitHub and does not trigger GitHub Actions.
- **Direct-release repositories** (where `origin` is GitHub directly, not a
  Forgejo working fork): the manual tagging procedure has three steps:
  1. Open a pull request to set the [next version](design.md#8-release).
  2. After it lands on GitHub, tag the exact verified version-bump merge commit
     and push the tag directly to GitHub (never tag `origin/main` blindly, as
     another pull request may have landed after the bump):

     ```sh
     git fetch origin main
     git tag YEAR.MONTH.COUNT <version-bump-merge-sha> && git push origin YEAR.MONTH.COUNT
     ```

  3. GitHub, the release target, builds with GitHub Actions, publishes the
     release and opens the Homebrew formula pull request in the public tap.
     Review the formula and any bottle stanza against the release assets. Once
     checks pass, merge the PR on GitHub so `brew` sees the new version.

In both flows, never run `gh release create` by hand. If a run fails or a tag
points to the wrong commit, see [Cut a release](install.md#cut-a-release).

## Common problems

| Problem | Likely cause | Fix |
| --- | --- | --- |
| `brew install` finds no `hgl-ai` | Formula not merged in the tap | Use `cargo install` above. |
| Mac client install refuses the program's location | It is under your home directory | Install it in a shared directory, then rerun. |
| Mac client reinstall fails at `launchctl bootstrap` | Reported in #372 (open) | Preview with `--print-root-steps`; see the issue. |
| Command exits 10 | Hub unreachable | Check the network and hub service (`hgl-ai server status`). Retry. |
| New seat does nothing | Running bridge still uses the earlier configuration | Apply the seat change. See [Seats](#4-seats). |
| `FAIL cli ...` | CLI missing or not signed in | `claude auth login`, `codex login`, or run `agy` once (`AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1 agy` on macOS), as the seat user. |
| A Mac CLI shows "not signed in" but works for you | Sign-in is only in a keychain | Give that account a file or environment sign-in, or do not use that runtime there. |
| `warn skill ... outdated` | Program upgraded | Rerun `hgl-ai client install`. |
| `FAIL codex profile` or `codex config` | Codex CLI cannot apply the turn's permissions | Update the CLI or fix its `config.toml`. |
| Services stop at logout (Linux) | Lingering off | `loginctl enable-linger`. |
| Assigned work does not start | Low disk, `drain` mode, or no such seat live | Check `hgl-ai hosts` and `hgl-ai state get mode`. The bridge tells the controller about low disk and drain. |
| `blocked` note naming a task directory | Its branch diverged or has conflicting local changes | Sort out the named files; the notes are retried. |
| A `failed` event | A run crashed or hit its memory or time limit | Read its task, note, ending and progress in the controller's batch, then answer: run the task again, move it to another seat, or block it. Only a passing cause listed in `[[bridge.retry]]` is retried. |
| A note was dropped at once | The turn could never start (missing CLI, command line too long) | Fix the stated cause; the controller's notice names the notes. |
| Seat switched model | Quota used up; fallback binding | `hgl-ai usage show`. It returns after the cooldown (1 h by default). |
| Build reports `not-run` | Missing recipe, tool or SDK | Add the tool, set `[builder.sdk]`, or import the recipe. |
| A landed recipe change has no effect | The recipe is for another repository (#702) | An admin imports it. |
| A seat cannot import a review recipe | It needs the admin credential (#686) | Ask the controller. |
| Landing exits 3 | A gate is not met yet, or `PARTIAL` | Read the message. Retry; for `PARTIAL`, run the same command to finish. |
| Console refuses sign-in | You are not in `[console] users` | Add yourself, restart the console. |
| Slack silent | Scopes, tokens or channel | Run `doctor` as the server user; see [Slack setup](install-profiles.md#slack-qa-design-and-status). |

Known limits are open issues, for example local Linux builds failing on a
read-only Cargo cache (#405) and a landing refused because the branch is behind
(#324). The roadmap, hgl-ai#422, lists what is coming.
