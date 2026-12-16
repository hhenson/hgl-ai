# Landing

**Purpose.** Get approved changes onto `main` in order, each proven on the `main` it lands
on, with no model turn.

**Leans on.** The forge's own merge. Forgejo merges a pull request at a named head commit, and
only if its required checks have passed; it refuses a branch that is behind `main`, and
gives the right to merge to named identities. hgl-ai sets all of these from its configuration
(see [forge](forge.md)).

**Ours.** The lander: the train and the checks the forge cannot express. The pin updater
and the recipe refresher, which act after a merge. The forge does the merge.

## Land asks

`hgl-ai land serve` uses the landing helper's credentials. It serves entries
in `github.repos` with `github.gate.<repo>.lander_serves = true`. The switch
defaults off and excludes `train` and `coordinator_lands`.

The service checks open asks oldest first. Under the landing lease it requires
`land check` items 1–7 and 9, then runs the delegated gate at the same head
and main. On Forgejo the Git result for that pair settles mergeability. The
service defers if it cannot read a required tier for the target or a peer.
It confirms the ask is still retained across the scoped hold read before
dispatch and resumes the journal even after landed notes close the ask.

Only Forgejo supports the conditional push required here. Specification
repositories require `owner_bar`. The lander writes `heartbeat` and
`ask.<stream>.<seq>` under `controller.runbook.lander.`, protected by
the existing lander-only grant even before a reload.
Once the ask leaves Notes retention, the service keeps its record until
recovery and notice delivery finish. It then purges that revision with a
one-second marker TTL. Hub provisioning enables explicit TTLs on
`HGL_STATE` while leaving the bucket and other keys without an expiry.
Waiting is silent. The controller hears each refusal reason once per ask
and gets one alert ten minutes after the first partial result if it persists.
If both mains advance and the PR head changes before acknowledgement,
the service records `head_moved` and tells the controller once whether to
reopen the PR for review of the new head.

## The train

The lander works like a merge queue. Each approved change is built on `main` plus the
changes ahead of it, so by the time it reaches the front its build is already the build of
the `main` it lands on.

```text
train demo                                   main 9b1c2d0
1  #41  would merge       built on main               → forge merges #41
2  #42  building (macos)  built on main + #41         → up to date the moment #41 lands
3  #43  waiting           conflicts with #42, author asked to merge it
```

## What does what

```text
rule                                     done by
order, and building on those ahead       lander: the train
merge at exactly the reviewed commit     forge: merge only at a named head
builds pass on the current main          forge: required statuses
                                         lander: publishes them for the train's builds
the review the risk needs                forge: required approvals
                                         lander: which approval counts
a receipt carried over a clean merge     lander: the gate status
the owner's bar (no open question)       lander: the gate status
the merge itself                         forge
only the landing identity merges         forge: merge rights on the protected branch
after the merge: pins, recipes, seats    responders to `merged`
```

## Required features

1. **The forge merges.** The lander does not redo a merge the forge can do. It readies each
   change and keeps its statuses and approvals current. The lander asks when they are
   met; the forge checks them again and merges. (O1, O7, O8)
2. **A train, in Ready order.** Approved changes line up. Each is merged on top of those
   ahead of it and built there. So `main` only gains a change that was built with
   everything ahead of it. The owner can reorder the line. (O2, O3)
3. **Building ahead.** While the front change waits, those behind it are already being
   built on the `main` they will land on. When the change ahead lands, the next one is
   brought up to date to exactly the tree it was built as, and its statuses carry over.
   (O1, O2)
4. **One gate, one answer.** The lander works out the checks the forge cannot express: a
   receipt that carried over a clean merge, the review depth the risk needs, no open
   blocking thread, the owner's bar. It publishes them as one gate status, which the forge
   adaptor sets as a required status. The answer is "would merge", or one line saying
   why not. (O3, O5, O8)
5. **Authors do not chase `main`.** Bringing a change up to date is done by the lander. A
   change that merges cleanly keeps its receipt. Only a real conflict goes back to an
   author, and only for the next change in line. (O1)
6. **A failed change leaves, the rest carry on.** It goes back to its author with the
   reason. The changes behind it are rebuilt without it. (O2)
7. **The owner's bar.** The owner sets a bar for each repository, and where needed for one
   change, and changes it through the operator:
   - **architect:** the architect's sign-off and a clean review at the exact commit. For
     example, a specification change the architect writes at the owner's direction.
   - **owner:** the owner's own approval at the exact commit. For example, a design the
     owner is reviewing personally.

   Either way, no question to the owner about the change is open. (O3, O4)
8. **The right to merge is held apart.** No agent holds a credential that can move `main`.
   The owner can always merge by hand. (O3, O4)
9. **The lander's job ends at the merge.** The forge adaptor brings the `merged` event to
   the hub, and separate responders act on it: a pin updater updates the repositories that
   pin this one, a recipe refresher refreshes the recipe, and the coordinator closes the
   task and tells the seats. Each finishes its part even if it was interrupted. (O2, O8)
10. **A release is a landing.** The owner asks for a release. The version change goes
    through the same gate, with every integration step run, whatever paths it touches.
    The owner's tag marks the landed commit, and what was published is checked. (O2, O3,
    O4)

## Never

- A merge by an administrator's override in the normal flow.
- A merge done by the lander that the forge could have done.
- The lander doing what follows a merge.
- A change landed after it was checked only against an older `main`.
