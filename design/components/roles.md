# Roles

**Purpose.** A role is what we want a worker to do. It holds that work's logic and is bound
to a [seat](seats.md) with the capability for it. The role prepares the task before the
model runs, then checks and files what the model produced. The seat only does the thinking.

**Leans on.** git for worktrees and branches. The vendors' skill files.

**Ours.** The roles: architect, triage, implementor, reviewer, debugger, controller. The
shared steps they are built from. Which seats have which capability. The one skill that
teaches agents the `hgl-ai` command, and the controller's runbook.

What each role does, and never does, is in the
[people and roles](../3-architecture.md#people-and-roles) table.

## Which seat

Triage first sets each task's complexity and risk. Those name the capability the task
needs. The coordinator, the controller or the operator can change them when needed: for
example, moving a task up when a lighter seat cannot handle it.
The controller decides which seats have each implementor and reviewer capability, and may
add model family as a further rule. The coordinator then binds the task's role to a free
seat with that capability.

A made-up grid, to show the shape only (seats shown by family):

```text
implementor      low risk        ordinary          sensitive
simple           gemini, kimi    kimi, deepseek    gpt
standard         kimi, gpt       gpt, claude       claude
complex          claude          claude            claude (opus)

reviewer: the same grid, plus the rule "never the family that wrote it"
```

A task sent back twice for the same finding moves up one complexity
([review rule 14](coordinator.md#review-rules)).

## A turn

```mermaid
flowchart LR
    Note([Note from the bridge]) --> Prepare(Prepare<br/>worktree, branch, context)
    Prepare --> Run[Run<br/>the bound seat, once]
    Run --> Finish(Finish<br/>extract, check, commit, clean up)
    Finish --> Out([Checked message to the bridge])
```

Only the square box spends model tokens.

## Required features

1. **A role is bound to a seat, not fixed in it.** Any seat with the capability can fill the
   role. The scarcest seats are kept for what only they can do. (O1, O6)
2. **Built from shared steps.** Getting a worktree, updating a branch, gathering an issue's
   context, committing and pushing, opening a pull request and checking output are shared
   steps. A role is those steps in its own order, plus what only it needs. A new role
   needs no new bridge. (O6, O8)
3. **Prepared before the model runs.** The role gets everything ready first, so the seat
   spends no tokens on it. For an implementor it reads the issue, checks out its branch in
   the task's own worktree and brings it up to date. Then it adds the issue, the notes and
   the last build summary to the prompt. A reviewer gets a fresh worktree at the exact
   commit to review, on a probe branch of its own for any challenge code. (O1, O2)
4. **One issue, one branch, one worktree.** Each issue has its own branch, named for the
   issue. Its worktree is made on that branch before the first turn and kept between
   turns. The role commits and pushes at the end of every turn, so the work is always on
   the issue's branch for anyone to find. When the issue lands or closes, the worktree and
   the branch are deleted: a closed issue's work helps no one. (O1, O2)
5. **The role does the branch work and publishes the result.** The role commits, pushes
   the branch and asks a builder for the build. It publishes Ready only when the builder's
   verdict for that commit passes, and the [forge adaptor](forge.md#the-forge-adaptor)
   opens or updates the pull request. The reviewer role publishes its receipt the same
   way. The model does none of this, and holds no forge credential. So branch names,
   commits and Ready statements are always right, and no tokens go on forge chores.
   (O1, O2, O8)
6. **Results are checked before they leave.** At the end of the turn the role takes out what
   it must produce and checks it against its form. For an implementor that is a pushed
   commit; for a reviewer, a receipt for the exact commit. A role sends only its own kinds
   of message: a reviewer never sends a build result, and no role sends the owner's words.
   Only a checked message goes to the bridge. Output that fails the check goes back to the
   same session once, and is then published as a `failed` event. (O3, O4, O8)
7. **Context is kept where it saves tokens.** Later notes on a task continue the same
   session. A review always starts fresh. (O1, O3)
8. **Failures carry their task.** When its seat's run publishes a `failed`, `soft-limit`
   or `allowance-spent` event, the role adds the task, the note and the progress so far,
   at once. The event names no receiver. The controller subscribes, and so do the usage
   service, the console and, where a record is needed, the forge adaptor. (O2, O5)
9. **One task and nothing else.** An implementor does what its issue lists. It never builds
   or tests the code itself: a [builder](builder.md) does. A failure its change causes is
   its own to fix: the builder's summary comes straight back to it. A defect its change
   did not cause, found on the way, is filed as a new issue and not fixed here. (O1, O8)
10. **Stop, do not guess.** A role that meets a question its issue or the specification does
    not settle, or a refusal from a tool, says Blocked and takes its next task. It never
    works around a refusal. It never settles a question that is the owner's. (O3, O4)
11. **The controller handles exceptions only.** It decides which seats have which
    capability. Beyond that, routine routing, sendbacks and landings do not pass through
    it. It wakes for what the rules could not handle and takes those in batches: the
    coordinator's exceptions, and the `failed`, `soft-limit`, `allowance-spent` and `stall`
    events it subscribes to. It follows a written runbook that the owner can read, and
    publishes each decision with its reason, for the forge adaptor to record. (O1, O5)
12. **Who did what is always known.** Every change, comment and receipt names the role and
    the seat that made it. So independence can be checked and cost counted. (O1, O3)

## Never

- A model calling the forge itself, merging, or approving its own work.
- A model speaking for the owner.
- Two turns in one worktree.
- A message to the bridge that was not checked.

## Example

Triage marks issue `demo #40` [standard; ordinary], so it needs the capability implementor
[standard; ordinary]. The coordinator finds GPT seat w9 free with that capability and binds
the implementor role to it. The role makes the worktree, checks out branch `demo-40`, writes
a prompt with the issue text and runs w9. The model edits code and ends. The role commits,
pushes and opens pull request `demo #42`, checks it has one commit on `demo-40`, and hands
the bridge one message: `Ready: demo #42 at 4f2a9c1`.
