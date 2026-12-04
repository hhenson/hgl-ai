# Forge

**Purpose.** Hold the record of the fleet's work (code, issues, pull requests, reviews,
merges) at any volume, under the owner's control.

**Leans on.** Forgejo, self-hosted, for all of the above. GitHub for the public face, outside
contributions and publishing. git.

**Ours.** One interface to "a forge", and the release back to GitHub.

## Required features

1. **The forge is the record.** Every issue, change, review and merge of fleet work is
   there. Whatever decides a matter is there. (O2, O4, O5)
2. **On the owner's hardware, at the fleet's volume.** No outside service can throttle, hide
   or suspend the fleet's work. (O2, O4)
3. **One interface, any forge.** hgl-ai asks a forge for the result it needs: "the open pull
   request for this branch", "merge this at exactly this commit, or say why not". Each
   provider decides how. Forgejo and GitHub are both supported, and configuration chooses
   one for each fleet and each repository. (O6, O8)
4. **The forge itself protects `main`.** Only the landing identity moves it. The owner can
   always override. (O3, O4)
5. **Release back.** The public repository on GitHub moves only by a release from the forge.
   The owner chooses each time: the full history, or one squashed commit. Packages and
   release pages are published from GitHub. (O4, O7)
6. **Outside contributions come in.** Issues and pull requests that the public opens on
   GitHub reach the fleet's triage. (O2)
7. **The owner reads the forge's own pages.** Issues, diffs and reviews are shown by the
   forge. The console links to them and does not rebuild them. (O5, O7)
8. **The record survives.** The forge is backed up off its host, and a restore is practised.
   (O2)

## Never

- Fleet work that depends on an outside service staying friendly.
- An interface that names a means (an API, a transport) instead of a result.
