# Forge

**Purpose.** Hold the record of the fleet's work (code, issues, pull requests, reviews,
merges) at any volume. It is part of hgl-ai, as the hub's NATS is: hgl-ai installs,
configures and runs it.

**Leans on.** Forgejo, self-hosted, for all of the above. GitHub for the public face,
outside contributions and publishing. git.

**Ours.** The forge's whole configuration and operation. One interface to "a forge". The
release back to GitHub.

## Required features

1. **The forge is the record.** Every issue, change, review and merge of fleet work is
   there. Whatever decides a matter is there. (O2, O4, O5)
2. **hgl-ai owns the forge.** It installs, configures, upgrades and backs it up. Its
   repositories, users, teams, labels, branch protection and webhooks are set from hgl-ai's
   configuration, not by hand. A setting that drifts is reported by `doctor` and put back.
   The owner sets rules in hgl-ai's configuration and never needs the forge's
   administration pages. (O2, O6, O8)
3. **Our rules, the forge's enforcement.** The rules for `main` are ours: who may merge,
   what a merge needs, in what order. Wherever the forge can enforce a rule (protected
   branches, required statuses and approvals, merge rights held by one identity), hgl-ai
   sets it to, so a rule holds even if hgl-ai has a bug. What the forge cannot enforce,
   the [landing](landing.md) gate does. (O3, O4, O7)
4. **On the owner's hardware, at the fleet's volume.** No outside service can throttle, hide
   or suspend the fleet's work. (O2, O4)
5. **One interface, any forge.** hgl-ai asks a forge for the result it needs: "the open pull
   request for this branch", "merge this at exactly this commit, or say why not". Each
   provider decides how. Forgejo and GitHub are both supported, and configuration chooses
   one for each fleet and each repository. (O6, O8)
6. **Release back.** The public repository on GitHub moves only by a release from the forge.
   The owner chooses each time: the full history, or one squashed commit. Packages and
   release pages are published from GitHub. (O4, O7)
7. **Outside contributions come in.** Issues and pull requests that the public opens on
   GitHub reach the fleet's triage. (O2)
8. **The owner reads the forge's own pages.** Issues, diffs and reviews are shown by the
   forge. The console links to them and does not rebuild them. (O5, O7)
9. **The record survives.** The forge is backed up off its host, and a restore is practised.
   (O2)

## Never

- Fleet work that depends on an outside service staying friendly.
- Forge settings made by hand that hgl-ai does not know about.
- A rule for `main` left to hgl-ai alone where the forge could enforce it.
- An interface that names a means (an API, a transport) instead of a result.

## Example

The owner sets, in hgl-ai's configuration, that `hgl_spec` needs the owner's approval to
land. hgl-ai turns that into the forge's branch protection for `hgl_spec`'s `main`:
required approval, required build status, merge only by the landing identity. Someone later
loosens the protection by hand. The next `doctor` reports it and puts it back.
