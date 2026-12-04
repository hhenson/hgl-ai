# Seat model

**Purpose.** Hold each role's logic for a turn. Get the task ready before the model runs, and
check and file what it produced afterwards. The model only does the thinking.

**Leans on.** git for worktrees and branches. The forge's API.

**Ours.** The shared steps every role is built from, and one seat model for each role
(implementor, reviewer, triage, architect, controller).

## A turn

```mermaid
flowchart LR
    Note([Note from the bridge]) --> Prepare[Prepare<br/>task, branch, context]
    Prepare --> Run[Run<br/>model wrapper, one iteration]
    Run --> Finish[Finish<br/>extract, check, commit, clean up]
    Finish --> Out([Checked message to the bridge])
```

## Required features

1. **Built from shared steps.** Getting a worktree, updating a branch, gathering an issue's
   context, committing and pushing, opening a pull request and checking output are shared
   steps. A role's seat model is those steps in its own order, plus what only that role
   needs. A new role adds a seat model, not a new bridge. (O6, O8)
2. **Prepared before the model runs.** The seat model gets everything ready first, and the
   model spends no tokens on it. For an implementor: read the issue, check out its branch
   in the task's own worktree and bring it up to date. Then add the issue, the notes and the
   last build summary to the prompt. A reviewer gets a fresh worktree at the exact commit
   to review. (O1, O2)
3. **One worktree for each task.** It is made before the first turn and kept between turns.
   It is removed when the task lands or closes. Work that was not pushed is saved first,
   never thrown away. (O1, O2)
4. **The seat model does the forge work.** Commit, push, open the pull request and say Ready
   are done by the seat model, not by the agent. The agent holds no forge credential. So
   branch names, commits and Ready statements are always right, and no tokens go on forge
   chores. (O1, O2, O8)
5. **A turn sees only its task.** The model is given its own worktree and nothing else: no
   other task's work, and no credential of the bridge, a builder or the owner. (O3, O4)
6. **Results are checked before they leave.** At the end of the turn the seat model takes
   out what the role must produce and checks it against the role's form. For an
   implementor that is a commit and a Ready; for a reviewer, a receipt for the exact
   commit. Only a checked message goes to the bridge. Output that fails the check goes
   back to the same session once, then to the controller as a failure. (O3, O8)
7. **Context is kept where it saves tokens.** Later notes on a task continue the same model
   session. A review always starts fresh. (O1, O3)
8. **Failures carry their task.** When the model wrapper reports a crash, a limit or a spent
   allowance, the seat model adds the task, the note and what was done so far, and sends
   it to the controller at once. (O2, O5)

## Never

- An agent calling the forge itself.
- Two turns in one worktree.
- A message to the bridge that was not checked.

## Example

An `assign` note for issue `demo #42` reaches implementor w5. The seat model makes the
worktree and checks out branch `demo-42`. It writes a prompt with the issue text and asks
the model wrapper to run. The model edits code and ends. The seat model commits, pushes and
opens the pull request. It checks the result has the role's form: one commit on `demo-42`
and a Ready for it. Then it hands the bridge one message: `Ready: demo#57 at 4f2a9c1`.
