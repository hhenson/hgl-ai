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

   Set `[github] owner`, `repos` and `web_url` (the forge's web root for console
   links) in `~/.config/hgl-ai/config.toml`; the owner and repository defaults
   name this fleet, and no links are made until `web_url` is set. Leave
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
   accounts. The HGL example (`examples/hgl-github.toml`, gone with v2) records the current
   fleet gates, pin mappings and tier-three paths; merge it with each host's
   existing settings, preserving intentional overrides. Include `spec_repos = ["hgl_spec", "hgl_core"]`
   in `[github]` on every installation before upgrading past the built-in owner-merged list.
   Preserve any additional specification repositories already listed. Restart services after changes.

   Model tables, screen bindings, the Slack API base and permalink origins and
   Kimi usage origins have no compiled defaults either (hgl-ai#850); merge
   the host example (`examples/hgl-host.toml`, gone with v2) with each host's configuration
   the same way.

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
| Hub builder | Separate builder user where verdicts gate merges; else `[builder] credential` of the client user | Runs builds and writes local verdicts. A builder with a seat's credential does not start ([builder credential](install-profiles.md#builder-credential)). |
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

The coordinator's pre-check fetches with the repository's configured forge token;
it needs no git credential helper. `doctor` runs the same fetch for each repository
whose token file is present and reports one it cannot fetch.

See [hub users](install-profiles.md#hub-users) for role grants and provisioning,
[console setup](install-profiles.md#console-hub-host) for sign-in and notification
secrets, and [auto-land setup](install-profiles.md#auto-land-owner-setup) for the
owner token. An older shared hub token grants clients the owner's hub voice; migrate
it as described in [From a single token](install-profiles.md#from-a-single-token).

## Cut a release

Install the execution-capable CLI for the operator and delegated lander.
Run with the owner's GitHub login and the hub `admin` credential for
`HGL_BUILD/bump.<repo>` and, for direct releases, the status digest. Configure the working forge profile's fleet credential
with branch and pull request write access. List its
exact login in `github.note_authors` for the operator and lander. The fleet
account pushes the branch and opens the PR so the owner can approve the last
push. The lander imports the reviewed
`release.toml`. An admin can also run `hgl-ai gh release import REPO release.toml`.

```sh
hgl-ai gh bump hgl-ai --dry-run
hgl-ai gh bump hgl-ai
```

The second command authorises the release. The release service has
a policy of its own: [release approval](user-guide.md#release-approval). `gh bump` opens the version PR and waits
for the landing gate. Direct releases tag the verified merge commit. Releases
back from a fork follow the publication steps below. It waits for the tag workflows, checks each published archive's
SHA-256 against its sidecar, requires every configured companion to be uploaded
and nonempty, and verifies the tap PR against the formula
template from that commit. Direct releases report the commit, assets and tap PR
in the status digest. Fork publication prints the results and saves them in the journal. Use `--merge tap` on the initial invocation to merge that target
after its CI passes, or `--merge-tap` when there is one tap target. The tap job mints its
token from an App installed on the tap alone; follow the [tap App checklist](#tap-app-checklist)
first. `TAP_TOKEN` is not read. GitHub then names the
App's bot as the tap PR's author; set its login, for example `[github.tap] pr_author =
"<app-slug>[bot]"`, or verification refuses the PR (unset, the tap's owner is expected).
The release preflight in `hgl-ai gh bump`, and in `doctor` on the release host,
refuses to tag while a variable or secret the tag workflows read is missing,
naming each missing one and the owner step that provides it.

The tap is a publication target on the releasing repository's public profile.
Match the `homebrew-tap` target's `repo` in `release.toml` to `[github.tap] repo`.
A direct bump uses the source's GitHub owner and endpoints. Release-back uses
the resolved public destination. The workflow builds any bottle and adds its
stanza to the formula branch. The release command checks the rendered formula
and any stanza against the published digests.

**Before upgrading**, remove the tap from `github.repos`, `github.gate`,
`forge.repos`, `forge.repositories`, `forge_install.repos` and `release.repos`.
Remove tap references from `github.pins` and `release.repos.<source>.pins`.
Keep `source_repo` and `bottle_workflow` in any explicit `[github.tap]` table.
The old binary requires both keys.

**With the upgrade**, remove those two keys from the staged configuration.
Run `hgl-ai config check FILE` on it with the new binary, which rejects both
keys. Switch the binary and configuration together.

Keep the old `forge.profiles.<id>` definition until interrupted tap landings
finish. Older checkpoints include that profile name in their digest. If
already removed, restore the definition before resuming.

### Tap App checklist

Once, before the first release:

1. Create the tap GitHub App with repository permissions on the tap only:
   Contents write and Pull requests write.
2. Install the App on the tap repository.
3. On the released repository, under Settings > Secrets and variables >
   Actions, set the repository variable `TAP_APP_ID` to the App's numeric id.
4. Set the repository secret `TAP_APP_PRIVATE_KEY` to the App's private key.
5. Set `[github.tap] pr_author` to the App's bot login, for example
   `[github.tap] pr_author = "<app-slug>[bot]"`.
6. For tap verification set `[github.tap] api_token_file` to the fleet App's
   tap-only grant. For landing also set `push_token_file` to the release App's
   tap-only grant. Configure two distinct runtime files in the signer
   configuration for [manual refresh](release-back-install.md#manual-publication).
   Install both Apps on the tap. Give the fleet grant Contents and Pull requests
   write, Checks and Commit statuses read, and the release grant Contents write.

Before `gh bump` and `gh release publish`, [refresh and install the grants](release-back-install.md#manual-publication).
Both commands check each required installation grant against the configured tap
before source writes. Refresh again before retrying after expiry (one hour). Scheduled
release-back ticks refresh only source grants. The tap verifier rereads its
files after each wait.

A Homebrew target's `checks` lists required GitHub Actions check run names.
Same-named commit statuses and other Apps' checks cannot satisfy them.
With `merge = true` or the bump merge option the command verifies the formula
and checks, then advances tap `main` only from the verified base to that head.
If another change lands first, rerun the release. The command updates a stale
PR branch and verifies the new head before trying again. Publication at R
uses the named configuration revision and merge choice recorded by the bump.
If that revision has expired from hub history, publication reads `release.toml`
from the recorded base on the working fork.
If the command reports an incomplete tap landing, inspect the recorded base
and head against tap history. A retry can confirm an exact head still on
`main`. If it has moved on without a recorded readback, stop for owner review.

Re-run the same command after an interruption. If only status replay remains,
omit `--merge` and `--merge-tap`. The saved report fixes the tap results.
If main advances before the
bump lands, close the obsolete bump PR and rerun to plan from the new base.
An open `release-blocker` issue or PR, or an active release workflow, defers
a new release. Resolve the blocker or wait for the run to finish.

### Release recovery

The [Release workflow](../.github/workflows/release.yml) builds the Linux x86_64
and arm64 and macOS arm64 archives. Each build uploads its archive, SHA-256
sidecar and signed build provenance in `hgl-ai-VERSION-TARGET.tar.gz.sigstore.json`.
The [verification step](../ci/verify-release.sh) checks the checksum and the
Sigstore bundle before running the packaged binary to render the Homebrew formula.
The Mac helper needs the bundle from this repository's Release workflow at
`refs/tags/VERSION`, with that source ref and the GitHub Actions OIDC issuer.
Homebrew uses the archive checksum alone.

Runs of one tag never overlap. A published release with matching sidecars and
nonempty uploaded bundles skips building and publishing. Otherwise the plan
adopts an earlier successful build at the tag's commit with its original bundles.
If verification identifies a same-named branch build, delete the named run's build
artifacts and re-run all jobs. A new build requires an empty or absent draft and
no remaining eligible build. With a partial draft, preserve the original build
and refer conflicts to the owner. Publishing checks every asset already in the draft before
it changes any (`ci/publish-release.sh`). Every tag run ends with the tap step
(`ci/release-tap.sh`): it opens the formula PR when there is none and checks one found,
open or merged, for the rendered formula or that plus a verified bottle stanza. A manual
`workflow_dispatch` on a branch builds and verifies without publishing; on a release tag
it needs the inputs `intent` and `release_commit` and runs as a push does.

For a repository released back from the fork (`[release.repos.<repo>]`), `gh bump`
plans and opens the version PR on the working forge. It delegates to `gh land`,
records the verified merge M and its tree, then runs `gh release publish` with full
history. Only R, the release commit, gets the tag (FORGE-17). To resume publication
separately, the owner can run

```sh
hgl-ai gh release publish REPO [--history squash] [--once]
```

It releases the version commit back, records R, stores the publication intent, pushes
the tag at R with the owner's credential, adopts the tag's run or, with none after 10
minutes, starts the workflow on the tag, and verifies the assets and the tap PR at R.
The configured human owner authenticates and pushes the tag, including on an
organization-owned destination. Before preview or execution, provision the
[publication grant](release-back-install.md#version-publication) for public tag reads,
workflow checks, dispatch and asset verification. The tap uses the
separate grants in the [tap App checklist](#tap-app-checklist). The working profile
needs an HTTPS clone URL for the same repository served by its API.
Exit 3 means waiting; run it again. A version whose candidate cannot pass is superseded
by the owner alone, and is never tagged:

```sh
hgl-ai gh release supersede REPO VERSION
```

If the tag points to the wrong commit, the owner recreates it at the release
commit R on the public destination for a fork release-back (FORGE-17), or at
the commit that merged the version bump for a direct release.

After fixing a failure for a correctly tagged commit, use **Re-run failed jobs**
in the original tagged run, or run `gh run rerun RUN_ID --failed`. If someone
already published an empty release, delete the release with
`gh release delete TAG --yes` from this repository, keeping the tag. Then re-run
the failed jobs.
