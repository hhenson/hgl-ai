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
4. **A turn stays inside its task.** A turn cannot read another task's work, or the
   credentials of the bridge, a builder or the owner. (O3, O4)
5. **Limits warn first; only the hard limit stops.** Each turn has two limits on time,
   memory and disk:
   - **Soft limit:** the bridge warns the controller and shows the turn's progress so far.
     The controller decides whether the turn goes on, with a new soft limit, or is ended.
   - **Hard limit:** the bridge stops the turn. This is the safety bound, so the host and the
     other turns carry on. It is reported with what the turn had done.

   So a turn that is making progress is not cut off by a fixed number, and a runaway turn
   still cannot harm the host. (O1, O2, O4)
6. **A failure goes to the controller at once.** When a turn crashes, the bridge tells the
   controller straight away, with the note that failed and what the turn printed. The
   controller decides what happens next: retry, fix the cause, move the task or ask the
   owner. A failure needs a cause found; a blind retry rarely helps. The bridge retries by
   itself only where a written rule says the cause is passing, such as a network error or
   a vendor's rate limit, and it reports those too. Nothing waits in silence. (O1, O2)
7. **A spent allowance is detected and reported.** The bridge recognises when a turn fails
   because its account's allowance is spent. It starts no more turns on that account and
   tells the controller which seat, which account, and when the allowance comes back.
   Choosing a fallback and moving the work is the controller's decision, not the
   bridge's. (O2, O5)
8. **Context is kept where it saves tokens.** Later notes on a task continue the same
   session. A review always starts fresh. (O1, O3)
9. **An upgrade kills no work.** A new bridge takes over as the running turns finish. (O2)
10. **Any agent CLI.** A new vendor's CLI is added by a small adapter and a line of
   configuration. (O6)

## Never

- An agent calling the forge itself.
- Two turns in one worktree.

## Example

A `review` note arrives for seat r3. The bridge makes a worktree at the named commit and
starts one turn, with the note and the build summary in its prompt. The turn ends by asking
for one thing: post this receipt. The bridge posts it and removes the worktree.
