# Failures of a fixed main

A full run tests one commit of `main` (`contracts/README.md`, "Full runs of a fixed main").
The coordinator keeps what fails there and tells it once (#7984, `src/dispatch/main_results.rs`).

It reads `evt.builder.built.v5` and `evt.tester.verdict.v3`.
Each platform of a unit has a record, `doc.coordinator.main-results.<repo>.<unit>.<platform>-<arch>`, each part as a key token.
It has the last main on which each step passed, and the tests that fail now.

## What is told

- A step that begins to fail is told, and so is a test that begins to fail in a step that failed already.
- A failure that goes on for later mains is not told again. Once it has passed, the next failure is a new one.
- The words name the commit, the unit, the platform, the failed steps and tests, and the last main before each.
- A build or a test run that failed with no failed step is told as a whole.
- Each platform of a unit is told by itself, so one broken main can give several messages.

The message is an applied `escalate` of `evt.coordinator.decision` with the rule `main-failure`.
It names no seat and no task, as the notice of a seat that fails again and again ([expected work](expected.md)).
The default urgent rules forward it to the operator.
The controller gets no note of it yet: `note.escalate.v1` is of a task, and a main run has none (#8024).

## The last main of a test

A verdict names the tests that failed and not each one that passed.
So the last main of a test is the last one on which its step ran and the test did not fail.
A test that is new on the failed main has such a main too.
Where a verdict counts more failed tests than it names, it proves nothing of the others:
their last main stays, and a name that comes next is not told as new.

## What changes nothing

- Work that did not run or was stopped is no result of the main. A step that was skipped is none either.
- A main that landed before the newest one judged, when it is tested later.
  The order is that of `evt.lander.landed`, in `doc.coordinator.main-order.<repo>` from the first main run on, for the last 1024 mains.
  A main that is not in it counts as older than each that is, and two such count in the order of their results.
