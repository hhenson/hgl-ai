# Non-functional requirements

These hold for every part of hgl-ai and for the code the fleet writes for it. Like a
feature, each one ends with the objectives it serves.

## Tests

1. **No real-time unit tests.** A unit test never sleeps, waits on the wall clock or
   depends on how fast something runs. Time in a unit test is scripted or virtual, and a
   process, a hub or a network is a fake. So the unit tests are fast and give the same
   answer on every run, on every host. (O2, O3)
2. **Real-time tests are integration tests.** A test that needs real time, a real
   process, a real hub or a real network goes in the integration tier. Each integration
   step covers one area and names the paths of the code it tests. (O3, O8)
3. **An integration test runs when its code is touched.** The
   [builder](components/builder.md) runs an integration step only when a change touches the
   paths that step names. A change elsewhere does not run it. A release is the exception:
   before the forge releases to GitHub, every integration step runs on the commit being
   released. (O1, O2, O3)
4. **A flaky test is fixed, not waited out.** A test that passes and fails on the same code
   has its race fixed, or moves to the integration tier. It is not given a longer timeout
   or a retry. (O2, O3)

## Never

- A unit test that sleeps or reads the wall clock.
- An integration test run for a change that does not touch its code, except for a release.
- A release to GitHub whose integration steps did not all pass.
- A timeout widened to make a test pass.

## Example

A change to the hub's reconnect logic needs a test that a client reconnects after the hub
restarts. The behaviour (back off, then resubscribe) is a unit test on virtual time, which
runs in milliseconds. The real restart of a real hub is an integration step,
`hub-integration`, that names the hub's reconnect code. It runs for this change, and not for
a change to the console.
