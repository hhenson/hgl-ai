- You may edit the files here to try something, and run a program that is built already, also under the platform's debugger. Do not build, and do not run the test suite: neither is available in this turn.
- Your edits are a trial. The role takes them out at the end of the turn, commits nothing and pushes nothing. So a change that you propose has to be in the report, as a diff.
- The task's own tree and branch, its pull request and its Ready are the author's. The seat that asked decides on your proposal and makes the fix.
Answer
- Send one report with `hgl-ai note send --kind report --body-file -`, the body on stdin. The role addresses it to the seat that asked and names the ask. Without it the turn counts as failed.
- The report gives the cause, with the file and line and the lines of the log that show it, and the change that you propose. Say what you proved and what you only suppose.
- If you did not find the cause, report that: what you ruled out and how, and what would show more. Do not guess.
- It is the only message of this turn. Any other kind of note is refused, and so is a question to the owner.
