# Install

Status: proposed; implemented.

Start with one user and one machine, then add [profiles](install-profiles.md) as
needed. The commands use the existing installer; no profile changes its behavior.

## Solo

For a macOS client use the [macOS seat host and builder profile](install-profiles.md#macos-seat-host-and-builder).
The following solo client commands are for Linux.

Agents run as you and can read everything you can on this machine, including hub
and GitHub credentials. Do not use this setup when that access is unacceptable.
The installer describes `--same-user` as development and tests, and `doctor`
warns about shared console credentials when the console is configured. With
`--no-console`, that warning does not guard this setup. A separate server user is
needed to keep server-side credentials from agents.

1. Install `hgl-ai` and sign the GitHub CLI in as a separate machine identity.
   Sign each agent CLI in as your OS user. The owner keeps a separate GitHub
   account for reviews and merges. Configure the repository to require a PR and
   owner review, including code-owner review once `CODEOWNERS` and the ruleset
   are in place. Do not let the machine identity bypass that rule. GitHub's
   Contents write permission can both push and merge; token scope alone does not
   separate them.
2. Install the hub and coordinator as yourself, then use the printed client
   command with `--no-builder` for the bridge.
   The Homebrew package supports Apple Silicon Macs and Linux on x86_64 or
   arm64.

   ```sh
   brew install hhenson/hgraph/hgl-ai
   hgl-ai server install --same-user --no-console --listen 127.0.0.1
   hgl-ai client install --hub nats://127.0.0.1:4222 --token-file ~/.config/hgl-ai/hub.token --host hub --no-builder
   hgl-ai seat add controller --role controller --runtime codex --tier frontier --effort high
   hgl-ai seat add w1 --role implementor --runtime codex --tier frontier --effort high
   hgl-ai doctor
   ```

   Set `[github] owner` and `repos` in `~/.config/hgl-ai/config.toml` to your
   GitHub owner and repositories; the defaults name this fleet. Leave
   `[github] token_file` unset so the coordinator and seats use the same `gh`
   machine sign-in. Solo shares this configuration: setting `token_file` also
   changes every seat's `hgl-ai gh` calls and bridge lookups to use that token.
   See the credential table for permissions. Restart the
   coordinator with `hgl-ai server stop` then `hgl-ai server start`, and restart
   the bridge service so it serves the new seats. The installer generates hub
   credentials. On Linux, use `--linger` if user
   services must survive logout. The [agent instructions](install-profiles.md#agents)
   describe starting the interactive controller. You approve and merge in GitHub;
   solo does not set up the delegated lander.

   Compiled GitHub fleet defaults are being retired. Before upgrading, set the
   keys reported by `hgl-ai doctor` explicitly on every host, including service
   accounts. [The HGL example](../examples/hgl-github.toml) records the current
   fleet gates, pin mappings and tier-three paths; merge it with each host's
   existing settings, preserving intentional overrides. Set `spec_repos` before
   removing the built-in owner-merged repositories. Restart services after changes.

## Profiles and boundaries

- [Guarded server](install-profiles.md#guarded-server-one-host): run hub services
  as a separate OS user for unattended agents, keeping server credentials out of
  agent reach.
- [Builders and multi-host](install-profiles.md#multi-host-and-builders-clients):
  add hosts and per-host credentials. A builder whose verdict gates merges must
  use a separate OS user from seats because it runs PR code.
- [Auto-land](install-profiles.md#auto-land-owner-setup): delegate merge authority
  to the lander, separate from agents.
- [Console](install-profiles.md#console-hub-host), [Slack](install-profiles.md#slack-qa-design-and-status)
  and [notifications](install-profiles.md#console-hub-host): add owner access,
  Q&A, hourly Slack status digests and ntfy or other notifications.

Keep the owner's voice separate from agent traffic on both the hub and GitHub.
The hub's role boundaries have a current enforcement limit: users in one account
warn until the #147 cutover; see [hub users](install-profiles.md#hub-users).

## Credentials

Store secrets privately (mode 0600); transfer them through a secret manager or
by hand, never in tracked files. Hub credentials are NKeys unless stated otherwise.

| Credential | Holder | Scope and purpose |
| --- | --- | --- |
| Machine GitHub sign-in | Seat OS user (`gh`) | Bot identity for branch, PR and ordinary GitHub work; separate from the owner's identity. |
| Coordinator GitHub token | Server user (`[github] token_file`); in solo, the machine `gh` sign-in | Bot token for routed repositories. A classic PAT with `repo` scope works within the bot account's repository access. A fine-grained token for repositories owned by an organization where the bot is a member is another option (unverified here); grant Metadata, Contents, Issues, Pull requests, Checks, Actions and Commit statuses read; Issues write on `hgl-ai` for tier labels and routed repositories for sendback comments. Pull requests write is acceptable for the bot once code-owner review is enforced; keep non-bot tokens at Pull requests read. With Issues read only, findings go to the controller. |
| Lander bot token | Lander user (`[github] token_file`) | Ordinary GitHub calls during delegated landing, using the fleet bot identity. |
| Train bot token | Landing-delegating user (`[github] token_file`, else `train-gh.env`) | The [train timer's](install-profiles.md#landing-train-timer) merges, pushes and comments; the fleet bot, never the owner. |
| Owner merge token | Lander user (`[github] merge_token_file`) | Owner fine-grained PAT, selected repository, Contents and Pull requests read/write; approval and merge via the gated helper. Agents must not read it. |
| Hub admin | Server user | Provision streams, buckets and hub users; not a seat credential. |
| Hub seat and coordinator | Client user per host; server user for coordinator | Seat traffic and coordination respectively; generated by the installer. |
| Hub builder | Separate builder user where verdicts gate merges | Runs builds and writes local verdicts. |
| Hub console, viewer and Slack | Server user; viewer credential also supplied to the console page | Owner channel, read-only telemetry and Slack adapter respectively. |
| Hub screen | Client user running the screen bridge | Screen intake; agents under that user can read this credential. |
| Hub lander | Dedicated `lander` role | Seat permissions plus writes to active build recipes and release configuration. |
| Hub screen-rules and precheck-rules | Owner's OS account | Separate seeds to write screen and pre-check rules; register only public keys with the hub. |
| Hub precheck | Bridge user's OS account | Separate NKey for the judgement mailbox. The worker uses the bridge user's saved CLI logins. |
| Console sign-in secrets | Server user | Optional GitHub OAuth client secret, Apple signing key or Google OAuth secret; at least one provider for console sign-in, followed by passkeys. These are not repository tokens. |
| Console passkeys | Each owner's authenticator | Authenticate subsequent console sign-ins. |
| Slack app and bot tokens | Server user | Socket Mode connection and scoped Slack app access. |
| Notification secrets | Server user | Optional ntfy token, Slack webhook or SMTP credentials for notifications. |
| Proxy builder SSH key | Proxy builder user | Authenticate to the remote builder host. |
| Agent CLI sign-ins | Seat OS user | Authenticate each installed agent runtime. |

See [hub users](install-profiles.md#hub-users) for role grants and provisioning,
[console setup](install-profiles.md#console-hub-host) for sign-in and notification
secrets, and [auto-land setup](install-profiles.md#auto-land-owner-setup) for the
owner token. An older shared hub token grants clients the owner's hub voice; migrate
it as described in [From a single token](install-profiles.md#from-a-single-token).

## Cut a release

The lander imports changes to the repository's checked-in release.toml. An
admin can also import it explicitly. Preview from the checkout or pass `REPO[:NAME]`.

```sh
hgl-ai gh release import hgl-ai release.toml
hgl-ai gh bump hgl-ai --dry-run
```

The preview reports the imported configuration revision, the exact `main`
commit, the next version and tag, and the release steps in order. Use
`hgl-ai --json gh bump hgl-ai --dry-run` for machine output. Continue with
the release procedure below after the preview.

Set the `TAP_TOKEN` Actions secret on `hgl-ai` to a fine-grained personal access
token scoped to `hhenson/homebrew-hgraph` only, with **Contents** and
**Pull requests** read/write.

1. Fetch tags with `git fetch --tags origin` and run
   `python3 ci/next-release-version.py` for the next `YEAR.MONTH.COUNT`.
   Set that version in `Cargo.toml`, run `cargo update --workspace` to refresh
   `Cargo.lock`, and update `hgl_ai` in `containers/versions.toml`. Open a
   version bump PR with those changes.
2. After the PR merges, fetch `origin/main`. The owner tags the commit that
   merged the bump, using its exact workspace version. Replace `MERGED_COMMIT`
   and `YEAR.MONTH.COUNT` below. Never run `gh release create` by hand.

```sh
git fetch origin main
git tag YEAR.MONTH.COUNT MERGED_COMMIT && git push origin YEAR.MONTH.COUNT
```

The [Release workflow](../.github/workflows/release.yml) builds the Linux x86_64
and arm64 and macOS arm64 archives, verifies their SHA-256 sidecars, and checks
the Homebrew formula. On a tag push it uploads the verified files to a draft,
publishes the release, and opens the formula PR in the tap. A manual
`workflow_dispatch` builds and verifies without publishing.

If the tag points to the wrong commit, the owner recreates it at the commit
that merged the version bump.

After fixing a failure for a correctly tagged commit, use **Re-run failed jobs**
in the original tagged run, or run `gh run rerun RUN_ID --failed`. If someone
already published an empty release, delete the release with
`gh release delete TAG --yes` from this repository, keeping the tag. Then re-run
the failed jobs.
