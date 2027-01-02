# Failures of a fixed main

A full run tests one commit of `main` (`contracts/README.md`, "Full runs of a fixed main").
The coordinator keeps what fails there and tells the controller once (#7984, `src/dispatch/main_results.rs`).
What counts as a failure, as a pass and as unknown is in `contracts/README.md`, "The controller's note of a failure".

It reads `evt.builder.built.v5` and `evt.tester.verdict.v3`.
Each platform of a unit has a record, `doc.coordinator.main-results.<repo>.<unit>.<platform>-<arch>`, each part as a key token.
It has the last known pass and the open failure of each step and test, and the decisions with what of them is out.
Its builds and its test runs are judged apart, each with the newest main that counted.

## What is told

- A step that begins to fail is told, and so is a test that begins to fail in a step that failed already.
- A failure that goes on for later mains is not told again.
  After a known pass, the next failure is a new one.
- The text names the commit, the unit, the platform, the run, the failed steps and tests, and the last known pass of each.
- Each platform of a unit is told by itself, and its build apart from its tests.
  So one broken main can give several notes.

The decision is an applied `alert` of `evt.coordinator.decision` with the rule `main-failure`.
Its note, `note.main-failure.v1`, follows it to the one seat with the role `controller`.
The default urgent rules also forward the decision to the operator.

While the rules name no single controller, nothing goes out.
The next `evt.rules.changed` with one tells what still fails.

## Once

The record is saved with the decision and the note as pending, and each is confirmed when it is out.
After a stop, the coordinator looks up what is pending by its id and sends only what is not there.
Outcomes and decisions stay on record for 28 days.
EVT keeps an event for 14.

## The last known pass of a test

A verdict names the tests that failed, and at most 8 of the others.
So a test is known to have passed where its step passed with nothing skipped, or where the verdict names it.
Otherwise it is unknown: its failure stays open and its last known pass stays.

## What changes nothing

- Work that did not run or was stopped is no result of the main.
  A step that was skipped is none either.
- A failed run with no failed step.
  It has nothing that the note can name.
- A main that is older than the newest one judged, when it is tested later.
  A new build can end before the tests of an older main do, so builds and test runs each have their own newest main.

## Which main is newer

The order is that of `main_place` (`contracts/README.md`, "The place of a tested commit on main").
A build's outcome has it.
For a test run it is read from `doc.builder.build.<build>`.
No landing and no order of arrival is used.

Where the order to the newest main judged is unknown, a pass changes nothing.
A failure is still told if none is open for that step or test, and the first line of the text says that the order is unknown.
It does not become the newest main judged.

After a forced push the places count on a new line.
The first outcome on the line that `doc.builder.main-line.<repo>` names is then the newest main judged, and the open failures go on.
