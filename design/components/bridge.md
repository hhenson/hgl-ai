# Bridge

**Purpose.** On each host, turn a note into one agent turn, and do the agent's branch work
for it.

**Leans on.** git for worktrees and branches. The vendors' agent CLIs. systemd and launchd
for services and memory limits. The operating system's sandboxes.

**Ours.** When a turn starts and ends, what it is given, and what it may ask for.

## Required features

1. **An idle seat costs nothing.** No model runs until a note arrives. One batch of notes
   starts one turn. (O1)
2. **One worktree for each task.** The bridge makes it, on the right branch at the right
   commit, before the turn starts. It removes it when the task lands or closes. Work that
   was not pushed is saved first, never thrown away. (O1, O2)
3. **The bridge does the forge work.** Commit, push, open the pull request, say Ready: the
   agent asks for each by name and the bridge does it. What the agent needs to know about
   its issue and pull request comes with its notes. The agent holds no forge credential.
   So branch names, commits and Ready statements are always right, and no tokens go on
   forge chores. (O1, O2, O8)
4. **A turn stays inside its limits and its task.** Memory, time and disk are capped. A turn
   cannot read another task's work, or the credentials of the bridge, a builder or the
   owner. One that reaches a limit is stopped and reported, and the host and the other
   turns carry on. (O2, O3, O4)
5. **A failure is retried, then reported.** A turn that crashes is tried again. After a few
   failures the controller is told, with the note that failed. Nothing waits in silence.
   (O2)
6. **A spent allowance moves the seat.** When a model's allowance runs out, the seat moves to
   its configured fallback and comes back later. It never moves to a family that would
   break the independence of a review. With no fallback its notes wait, and the owner can
   see why. (O2, O3)
7. **Context is kept where it saves tokens.** Later notes on a task continue the same
   session. A review always starts fresh. (O1, O3)
8. **An upgrade kills no work.** A new bridge takes over as the running turns finish. (O2)
9. **Any agent CLI.** A new vendor's CLI is added by a small adapter and a line of
   configuration. (O6)

## Never

- An agent calling the forge itself.
- Two turns in one worktree.

## Example

A `review` note arrives for seat r3. The bridge makes a worktree at the named commit and
starts one turn, with the note and the build summary in its prompt. The turn ends by asking
for one thing: post this receipt. The bridge posts it and removes the worktree.
