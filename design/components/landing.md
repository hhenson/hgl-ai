# Landing

**Purpose.** Get approved changes onto `main` in order, each proven on the `main` it lands
on, with no model turn.

**Leans on.** The forge's own merge, first. Forgejo merges a pull request at an exact head
commit, merges it by itself once its required checks pass, refuses a branch that is behind
`main`, and holds the right to merge to named identities. hgl-ai sets all of these from its
configuration (see [forge](forge.md)).

**Ours.** Only what the forge cannot do: the checks it cannot express, and what follows a
merge.

## What does what

```text
rule                                        done by
merge at exactly the reviewed commit        forge: merge only at a named head
builds pass on the current main             forge: required statuses, and a branch behind main is refused
the review the risk needs                   forge: required approvals; ours: which approval counts
merge when everything is green              forge: merge when checks succeed
only the landing identity merges            forge: merge rights on the protected branch
a receipt that carries over a clean merge   ours
the owner's bar (no open question)          ours, posted as a required status
after the merge: pins, recipes, seats       ours
```

## Required features

1. **The forge merges.** A change that meets every required check is merged by the forge
   itself. hgl-ai does not reimplement a merge the forge already does. (O1, O7, O8)
2. **One gate, one answer.** The checks the forge cannot express (a receipt that carried
   over a clean merge of `main`, the review depth its risk needs, no open blocking thread,
   the owner's bar) are worked out by hgl-ai and posted to the forge as one required
   status. The answer is "would merge", or one line saying why not. (O3, O5, O8)
3. **Built on the `main` it lands on.** The forge refuses a change that is behind `main`. A
   change that falls behind is brought up to date and built again. (O2, O3)
4. **Authors do not chase `main`.** Bringing a change up to date is done by tool. A change
   that merges cleanly keeps its receipt. Only a real conflict goes back to an author.
   (O1)
5. **The owner's bar.** In repositories the owner marks, such as the specification, a change
   also needs the architect's sign-off or the owner's approval at the exact commit, and no
   open question to the owner about it. (O3, O4)
6. **The right to merge is held apart.** No agent holds a credential that can move `main`.
   The owner can always merge by hand. (O3, O4)
7. **A landing finishes.** What follows a merge (repositories that pin this one are
   updated, the recipe is refreshed, the seats are told) is done even if it was
   interrupted. (O2)
8. **A release is a landing.** The owner asks for a release. The version change goes through
   the same gate, the owner's tag marks the landed commit, and what was published is
   checked. (O4, O2)

## Never

- A merge by an administrator's override in the normal flow.
- A merge done by hgl-ai that the forge could have done.
- A change landed after it was checked only against an older `main`.

## Example

`demo #42` has a clean receipt and passing builds on `main` 9b1c2d0. hgl-ai posts its gate
status: would merge. The forge merges it. `#43` is now behind `main`; it is brought up to
date by tool, the builder runs again on the new `main`, and the forge merges it when the
builds pass.
