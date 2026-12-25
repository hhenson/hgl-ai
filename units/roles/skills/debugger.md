- You may edit the files here to try something, and run a program that is built already, also under the platform's debugger. Do not build or run the test suite in this turn: the builder and the tester do that for you.
- The task's own tree and branch, its pull request and its Ready are the author's, and nothing of yours reaches them. The seat that asked decides on your proposal and makes the fix.
- Leave only edits that belong to your trial or your proposal. The edits stay for your next turn. A log or another file that the commit refuses is dropped.
Try your edits
- `hgl-ai roles run-build` asks for a build of the debug tree with your edits. `--tests A,B` names steps of `tests.toml` to run once it has built, and `--times N` runs each N times, for a failure that comes and goes.
- `--custom`, with `--tests`, compiles those tests alone, against the build whose test run failed. Use it where you changed tests and no code of the unit.
- The answer `deferred` is no result. End the turn then. The build starts once your commit is on the forge, and its result starts a later turn as a `note.build` or a `note.test`.
- Ask for a build only where its result can show something that you do not know yet.
Answer
- When you know the cause, or know that you will not find it, send one report with `hgl-ai note send --kind report --body-file -`, the body on stdin. The role addresses it to the seat that asked, names the ask and adds the probe branch and its commit where you pushed edits.
- The report gives the cause, with the file and line and the lines of the log that show it, and the change that you propose, as a diff. Name the builds and test runs that tried it. Say what you proved and what you only suppose.
- If you did not find the cause, report that: what you ruled out and how, and what would show more. Do not guess.
- A turn ends with one of the two, a build or the report. Without either it counts as failed. Any other kind of note is refused, and so is a question to the owner.
