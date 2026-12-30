# Scheduled release back on a systemd hub

The operator installs this service after landing #1510. One fresh daily or manual
`release-back` tick runs a full-history pass for every `[release.repos]` entry.
The watcher mints both installation tokens again on redelivery. A failed mint
retries the tick before any repository pass. The scheduler runs under its existing identity.

## Stage the service

1. Install the reviewed binary at `/usr/local/bin/hgl-ai`. From the reviewed
   checkout run `sudo packaging/release-back/install.sh install`. This creates
   two locked service accounts and installs the watcher and socket units.
   Keep the binary, units and parent directories writable only by root.
2. Install both Apps on the public destinations. The release App needs
   **Contents write** and is the branch writer ruleset's only bypass. The fleet
   App needs **Actions read** for candidate runs/jobs and **Issues write** for
   released items and replies. Give it no ruleset bypass. Verify all four
   FORGE-10 rulesets with the owner login (#828). The owner retains the tag writer.
3. As the owner, move each PEM with the commands below. The source is removed
   only after the destination is installed. Each service group can read its own
   root-owned key. Keep any original App registration JSON containing secret
   material in the owner's secret store. Only App and installation IDs belong
   in the service TOML.

   ```sh
   sudo packaging/release-back/install.sh move-key release "$RELEASE_PEM"
   sudo packaging/release-back/install.sh move-key fleet "$FLEET_PEM"
   ```

4. On the hub, issue a dedicated credential with
   `hgl-ai server user add release-watch --role lander`. Refresh the existing hub
   configuration with `hgl-ai server install` preserving its install options.
   The admin provisioning step (`hgl-ai init`) creates the `ev-release-back`
   durable on `HGL_EVENTS`. Provide the working forge's **release** role
   credential for reading fork metadata and writing `public` and release refs.

## Version publication

For `gh bump` and `gh release publish`, grant the fleet App Actions write,
Contents read, Issues read, Variables read and Secrets read on the public
destination. The signer requests these permissions for one repository. The
watcher still receives Actions read and Issues write only.

For hgl-ai, the Release build writes a Sigstore provenance bundle named
`hgl-ai-VERSION-TARGET.tar.gz.sigstore.json` beside each archive. The workflow
verifies it before publication. The Mac helper uses the published bundle to
check the tagged build. See [release recovery](install.md#release-recovery)
for runs that adopt an earlier build.

Set `[release.repos.REPO] publication_token_file` to a separate absolute file
in a private directory. As the fleet signer, run

```sh
hgl-ai gh release-back-fleet-token --apps "$APPS" --publication REPO
```

Deliver the resulting private file to the operator's configured
`publication_token_file` through the existing credential channel. Refresh it
before expiry and resume publication if necessary. Keep the signing key on
the signer. The tap uses [separate grants](#manual-publication).

## Configure the destinations

Start from the watcher configuration (`examples/release-back.toml`, gone with v2) and
the App configuration (`examples/release-back-apps.toml`, gone with v2). Set the hub URL,
both forge origins and owners, the release commit identity, and `reply_author`
to the **fleet App's** actual bot login including `[bot]`. Enter each App's own
installation ID for the public owner. Keep credential values in the four private
files referenced by the units and configuration.

The owner selected all ten release-back destinations (#923, comment 47122).
The ten Forgejo entries in `github.repos` keep the same slug under the public
owner. The watcher example lists each destination and the two builder-only
imports. Keep the tap out of the working inventory and `release.repos`.
The `homebrew-tap` target uses the public `release.profile` and the separate
grants in `[github.tap]` (FORGE-12).

At rollout review, six of the ten fork main trees had relevant Actions workflows
restricted to main for branch pushes. The other four had no Actions workflow
directory. The owner supplies the candidate mappings after the public workflows
cover candidate pushes. For each destination:

- Enter its approved `checks = [{ workflow = "...", job = "..." }]`. Use the
  public workflow file and exact displayed job name, including matrix suffixes.
  Before activation, verify each workflow's push trigger covers
  `release/candidate-*`. During an attempt, only a successful matching job on
  that candidate branch at the release SHA counts. The example records
  workflows to inspect and leaves the production gate lists empty for staging.
- Verify the existing release record and `public` ref. For a legacy import
  needing its first baseline, point that repository's `legacy_archive` at a
  read-only copy of its original bare mirror accessible to the service outside
  the owner's home. Confirm the public tip against the archive. Use the
  cut-over step 3 procedure for a repository with no archive.
- Preserve fleet pin mappings. Use profile clone templates for authenticated
  Git. A repository URL override discards the profile's Git credential.

Install the reviewed configuration and staged credentials from owner-controlled
files. Start only the private signer socket for the grant check.

```sh
sudo packaging/release-back/install.sh configure "$WATCH_TOML" "$APPS_TOML" "$LANDER_CRED" "$FORGE_RELEASE_TOKEN"
sudo systemctl start hgl-fleet-mint.socket
sudo packaging/release-back/install.sh verify
```

Verification checks unit syntax and account separation. The watcher names each
missing release entry or incomplete workflow/job pair before requesting both App
grants. Each signer checks the granted repository names, owner, permissions and
expiry. Verification exits before subscribing, writing token files or pushing.
The fleet socket accepts only the release user. It issues one configured source
or tap grant per connection. Upgrade the watcher and socket service together.
Scheduled passes request only the source pair and write mode-0600 files under
the private runtime directory.

## Manual publication

Use the [tap App checklist](install.md#tap-app-checklist). Set both
`[github.tap]` token paths in the watcher configuration beside the source
files, with distinct names. With the private socket and runtime directory
available, run this before a manual bump or publication and again before
retrying after grant expiry (one hour).

```sh
sudo -u hgl-release /usr/local/bin/hgl-ai --config /etc/hgl-release/watch.toml \
  gh release-back-watch --apps /etc/hgl-release/apps.toml --refresh-tap
```

This refreshes source grants and the two single-repository tap grants, then
exits before subscribing. As administrator, install the fresh tap API file
and, for landing, the tap push file as mode 0600 under the publishing owner's
private runtime directory. Use the paths in the owner's `[github.tap]` settings.
For release-back publication also refresh the owner's corresponding
`[release]` source files. Keep the signing keys under their service accounts.
During a long wait replace the files atomically. If a grant has already
expired, repeat the refresh and installation, then rerun the same publishing
command.

## Activate and observe

After verifying all mappings and candidate gates, enable and start the watcher
with `sudo systemctl enable --now hgl-release.service`. Confirm it reports
`watching release-back ticks` in `journalctl -u hgl-release.service`. Add the
following entry to the **scheduler's** configuration and restart the scheduler
service. The 30-minute freshness window exceeds the five-minute release lease.

```toml
[[scheduler.schedules]]
name = "release-back"
every = "1d"
not_after = "30m"
```

With the controller or owner credential, run `hgl-ai schedule list` to check the
next due time. To request a real pass now, run `hgl-ai schedule trigger release-back`.
Check the per-repository outcomes in the watcher journal and the release records.
A tick's `last_ran` records scheduler delivery. Promotion is confirmed by the
repository's release record and public ref.

To pause, stop the watcher, remove the configured entry and restart the scheduler.
Stop the signer socket and disable the watcher for an extended suspension.
Restart the watcher after editing its configuration so both signers use the new mappings.
