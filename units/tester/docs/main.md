# A fixed main

`contracts/README.md`, "Full runs of a fixed main", has the contract.

The builder ends a passing main build with `evt.builder.built.v5`.
Its `handoff` reserves the ID of one test run and has the whole test plan.
The tester takes the event only if its sender is the builder that it names and `doc.builder.build.v5` has the same scope, ask, tree and handoff.
Any other event is refused and starts no run.
A failed main build starts none either.

The create of `doc.tester.run.RUN` under the reserved ID is the claim.
An event that is published again, or read by another host, finds that run.
`test again`, `test override fresh`, a direct request and named programs are refused for a main build: another run needs a new main build.
`test override end RUN` works.

## Behind other work

A main run waits for a place behind every gate, Ready and other run of the host, also behind a Ready whose recipe is still read.
Its steps wait for memory behind those of all other runs, and hold none of them up.
What already runs is not stopped for them.

## The plan

The plan has a row for each step of the packed `tests.toml`, in order, also for a step of another platform or trigger.
The tester works out again which steps main selects on this platform.
A difference from the plan ends the run as not run.
Every planned step runs, also after another one failed, whatever `after_failure` says.
A step that needs one left out is not run, and then the run has no pass.
Nothing that another run left is reused ([Reusing test output](../README.md#reusing-test-output-on-one-host)).

## The result

| Result | Event |
| --- | --- |
| `pass`, `fail` | `evt.tester.verdict.v3`, then `ended` in `evt.tester.run.v2` |
| `skipped`: the plan runs no step | the same, with `passed` false |
| `not-run`, `stopped` | `evt.tester.not_run.v2` alone |

`tests` adds up the cases that the last attempt of each step counted.
`tests.unreported_steps` is the number of steps that ran and whose output gave no case.
A failed step that names no test is still in `tests.failures`, under its own name, and is not counted as a case.
A result that lacks a row of the plan is no verdict: the run ends as not run.
