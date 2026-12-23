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
   bindings included. The one exception is in 7. (O2, O3)
6. **A change lands on a pass from every platform.** The gate asks for a pass on each
   platform the repository's release publishes for. A platform with no builder holds the
   landing: not run is not a pass. GitHub's CI is a last check when a release is cut, not
   the first place a platform is built. The exceptions are in 7 and below. (O3, O4)

   **A platform built after the landing** (owner, 23 December 2026). By the owner's
   decision a repository on v3 can name a platform that is built straight after the
   landing. A change then lands once every other platform passes. A release never goes out
   before that platform has passed on its exact commit. A failure after a landing is fixed
   forward at once, ahead of other work in that repository. The decision names the
   repository and the platform. A repository on v2 asks every platform before landing.
7. **Leaving a platform out is the owner's choice, and it is written down.** The owner can
   decide that the forge does not build an artifact or a platform a release publishes, or
   does not run a test the release runs. The choice is recorded in the repository, with the
   recipe: what is left out, who decided, when and why. The recipe then does not build or
   run it and the gate does not ask for it; it is first run on GitHub, when a release is
   cut. Nothing is left out by omission: an artifact the release publishes that is neither
   built nor recorded fails a check before the change lands. (O3, O4, O5)

## Never

- A unit test that sleeps or reads the wall clock.
- An integration test run for a change that does not touch its code, except for a release.
- A release to GitHub whose integration steps did not all pass.
- A timeout widened to make a test pass.
- A change landed without a pass from a platform its release publishes for, unless the
  owner chose to leave that platform out, or it is one that is built after the landing (6).
- A release before a platform that is built after the landing has passed on its exact commit.
- A build that does less than the release does: an option turned off, a target left out
  with no recorded choice of the owner's.

## Example

A change to the hub's reconnect logic needs a test that a client reconnects after the hub
restarts. The behaviour (back off, then resubscribe) is a unit test on virtual time, which
runs in milliseconds. The real restart of a real hub is an integration step,
`hub-integration`, that names the hub's reconnect code. It runs for this change, and not for
a change to the console.

A change to a C++ library has its Python module call functions that the core library does
not export. Linux and macOS export every symbol, so their builds pass; on Windows the module
fails to link. The library's release publishes a Windows wheel, so its recipe builds that
wheel on a Windows builder, and the gate waits for its pass. The change goes back to its
implementor before it lands, not after a release fails on GitHub. Where
that platform is built after the landing, the failure is fixed forward at once, and no
release goes out until it has passed (6).

hgl-ai's release publishes a package for arm64 Linux, and no builder is arm64 Linux. The
owner chose not to build it on the forge for now. hgl-ai's recipe records that choice,
with the date and the reason, and the gate asks for passes on x86_64 Linux and macOS only.
The release still builds the package on GitHub. The choice holds until the owner changes
it: with the record removed, the package is under 5 and 6 again.

That library's release tests its wheels on three Python versions and runs its plain C++
tests. The owner chose that the forge runs the tests on one Python version and the
AddressSanitizer build only. The recipe records that choice, and GitHub still runs the rest
when a release is cut.
