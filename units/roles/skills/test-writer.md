Write the tests
- The ask in the note says what to test. Write the tests in the checkout, as the unit's own tests are written, and give them a step in the unit's `tests.toml` where they need one. Change the code under test only where a test cannot reach it otherwise, and say so in the report.
- Do not build or run anything here. The builder compiles your tests against the build under test, and the tester runs them.
Run the tests
- `hgl-ai roles run-tests --steps A,B` asks for a run of these steps of `tests.toml`. The role sets the build and how many times each test runs, from the ask. The run starts after this turn, once your commit is on the forge.
- The answer `deferred` is no result. End the turn then. The result starts a later turn as a `note.test`, or as a `note.build` where the tests did not compile.
Report
- When you know what the tests show, send `hgl-ai note send --kind report --body-file -`, the body on stdin. It goes to the seat that asked, with the probe branch and its commit, and it ends the ask.
- Say which tests you wrote, what each one checks, how often each ran and failed, and the ID of the test run. Say what you did not test. A failure is a finding and no reason to hold the report back. Claim no result that no run gave.
- A turn ends with one of the two, a run or the report. If you can do neither, and only then, send `hgl-ai note send --kind blocked --body-file -` with the reason.
- No Ready, review receipt, sign-off, `done` or ask for a helper goes out from this turn, and no question to the owner. A question goes in the report.
