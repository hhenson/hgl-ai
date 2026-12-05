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

## Builds

5. **The forge builds what a release publishes.** For each repository, the recipe builds
   and tests every artifact its release publishes, on every platform it publishes for, the
   way the release builds it: the same targets, the same options, the same packaging. If
   the release ships a Python wheel for Windows, a Windows builder builds that wheel, Python
   bindings included. (O2, O3)
6. **A change lands on a pass from every platform.** The gate asks for a pass on each
   platform the repository's release publishes for. A platform with no builder holds the
   landing: not run is not a pass. GitHub's CI is a last check when a release is cut, not
   the first place a platform is built. (O3, O4)

## Never

- A unit test that sleeps or reads the wall clock.
- An integration test run for a change that does not touch its code, except for a release.
- A release to GitHub whose integration steps did not all pass.
- A timeout widened to make a test pass.
- A change landed without a pass from a platform its release publishes for.
- A build that does less than the release does: an option turned off, a target left out.

## Example

A change to the hub's reconnect logic needs a test that a client reconnects after the hub
restarts. The behaviour (back off, then resubscribe) is a unit test on virtual time, which
runs in milliseconds. The real restart of a real hub is an integration step,
`hub-integration`, that names the hub's reconnect code. It runs for this change, and not for
a change to the console.

A change to hgraph has its Python module call functions that the core library does not
export. Linux and macOS export every symbol, so their builds pass; on Windows the module
fails to link. hgraph's release publishes a Windows wheel, so its recipe builds that wheel
on a Windows builder, and the gate waits for its pass. The change goes back to its
implementor before it lands, not after a release fails on GitHub.
