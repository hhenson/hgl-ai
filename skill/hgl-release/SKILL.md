---
name: hgl-release
description: Cut and verify HGL fleet releases from landed forge main through the full-tree GitHub sync, hosted checks, tags, publication, and downstream SDK handoff.
---

# HGL release

Forge main is the working source. GitHub is the public sync and release
target. Use the repository's release contract and the current owner
decision on validation scope. For configured release-back destinations,
read hgl-ai's `docs/install.md` and `docs/release-back-install.md`.

## Identify the cut

1. Check that the intended PRs are merged. Record landed Forge main, its
   tree, pinned shared sources, and the candidate version. Read both the
   actual public tags and the published package versions before settling
   the version. The C++ runtime uses the bare version tag. Repositories
   that take their version from a landed manifest need that version
   change landed first.
2. Reuse matching checks and record what each one covered. For the C++
   runtime's 0.9.36 cut (issue #2185 in that repository), Windows CPython
   3.12 covered exact-tree local smoke.
   Keep native, applicable sanitizer, audit, packaging, install and consumer,
   docs and performance evidence under the release contract. Check hosted
   CPython 3.12, 3.13 and 3.14 on supported wheel platforms.
3. For downstream work, identify the dependency release and its SDK or
   source provenance. Publication of the C++ runtime comes before
   incorporating its release in the compiler repository. Verify the
   installed SDK/source identity before using it in compiler builds,
   examples, and the release README.

## Approval

The v3 release service has its own policy (owner, 2026-12-24, hgl-ai#4341;
`docs/user-guide.md`, Release approval). With every proof there, a repository with
`approval` `none` (the default) needs no yes, and one with `owner` needs one yes for
that version and commit. With a proof missing the release waits for the repair. Only
`hgl-ai release override publish REPO COMMIT` asks the owner to let it out before that.
The service does not tag or publish yet, and that command is still to come
(hgl-ai#4357). Until then use the flows below, where the owner tags.

## Sync, tag, and publish

The owner runs the direct flow as one command: `tooling/release-run.sh REPO=VERSION@SHA ...`
says what it would do and `--go` does it. Settings and steps are in `tooling/release-run.conf`.
It writes one line for each finished step to its log. Choosing the version and cut stays manual.

The command is the owner's yes to that version at that cut, and it asks nothing more (owner,
2026-12-24, hgl-ai#4341). It tags the cut itself right after the sync and waits for no hosted
result of a sync commit. So have the evidence of "Identify the cut" for that commit before you
hand the owner the command. After the tag, the release workflow of that tag builds and tests the
cut and publishes only what passed. Native and docs runs of the C++ runtime do not run on a tag.
The bullets on syncing and tagging below are for a release by hand.

- Determine the destination before any sync or tag. Check public main
  and tags at entry and after interruption. Verify the full tree including
  gitlinks and record the Forge and public commit IDs.
- For every managed cut follow design §12.6 from the start. Record the
  baseline and attempt, apply the configured history policy (including
  squash), verify the candidate and promote conditionally. Reconcile any
  existing public commit through managed recovery, including the attempt
  and Forge public refs, before tagging. Never use direct sync here.
- For direct sync use the owner-authorized full-history helper. Include
  required shared repositories before a wrapper that pins them. Inspect
  the helper and dry run. For the direct C++ runtime cut use sync-only
  `github-sync.sh` and separate owner tagging.
- By hand only: before the owner tags the C++ runtime, verify applicable native,
  distribution and docs results at the exact public SHA (d920dd2b for
  0.9.36). Tag only that verified commit. Reuse artifacts only from a
  successful exact-SHA push run with the required unexpired artifacts.
  Confirm the shared version, wheels and source distributions for core,
  Kafka, analytics, persistence and web.
- If a tag or run already exists, reconcile the exact SHA, artifacts, and
  publication state before resuming. A mismatched tag, divergent public
  tree, or uncertain partial publication requires the repository's
  recovery procedure. Preserve correct existing tags and artifacts.
- Confirm publication by reading the public version and artifacts,
  checking digests and source identity, and verifying the package or SDK
  the downstream workflow installs. Complete tap or other distribution
  follow-up when applicable. Record the actual published result.

## Preserve quality in automation

Exercise the manual workflow's checks on a fresh cut, an already-synced
cut, a moved main, a tag with the wrong SHA, a failed hosted job, and a
partial publication. Capture source commit, tree, public commit, tag,
workflow run IDs, artifact digests, and downstream verification. Require
observable agreement with the manual path before handing publication
steps over to automation.
