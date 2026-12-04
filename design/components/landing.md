# Landing

**Purpose.** Get approved changes onto `main` in order, each proven on the `main` it lands
on, with no model turn.

**Leans on.** git merges. The forge's branch protection and its merge, set by hgl-ai to
enforce the gate's rules wherever the forge can (see [forge](forge.md)).

**Ours.** The gate and the train.

## Required features

1. **One gate, one answer.** The same checks run before every merge, whoever asks: the exact
   commit that was reviewed, the review its risk needs, the builds the repository names
   against the current `main`, and no open blocking thread. The answer is "would merge",
   or one line saying why not. (O3, O5, O8)
2. **A train, in Ready order.** Approved changes line up. Each is merged on top of those
   ahead of it and built there. So `main` only gains a change that was built with
   everything ahead of it. The owner can reorder the line. (O2, O3)
3. **Authors do not chase `main`.** A change that merges cleanly keeps its receipt. Only a
   real conflict goes back to an author, and only for the next change in line. (O1)
4. **Building ahead.** While the front change waits, the ones behind it are already being
   built on the `main` they will land on. (O1, O2)
5. **A failed change leaves, the rest carry on.** It goes back to its author with the
   reason. The changes behind it are rebuilt without it. (O2)
6. **Clean review, then land.** Where the repository opts in, a change that passes the gate
   merges with no person and no model acting. (O1, O2)
7. **The owner's bar.** In repositories the owner marks, such as the specification, a change
   also needs the architect's sign-off or the owner's approval at the exact commit, and no
   open question to the owner about it. (O3, O4)
8. **The right to merge is held apart.** No agent holds a credential that can move `main`.
   The owner can always merge by hand. (O3, O4)
9. **A landing finishes.** A landing that is interrupted completes when run again, with the
   steps after the merge done: repositories that pin this one are updated, the recipe is
   refreshed, the seats are told. (O2)
10. **A release is a landing.** The owner asks for a release. The version change goes through
    the same gate, the owner's tag marks the landed commit, and what was published is
    checked. (O4, O2)

## Never

- A merge by an administrator's override in the normal flow.
- A batch landed after each change was checked only against the old `main`.

## Example

```text
train demo
1  #41  would merge       receipt r5 clean, linux pass, macos pass
2  #42  building (macos)  on main + #41
3  #43  waiting           conflicts with #42, author asked to merge it
```
