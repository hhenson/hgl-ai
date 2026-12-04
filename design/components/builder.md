# Builder

**Purpose.** Build and test by tool, the same way on every platform, and tell agents the
result in a few lines. Run the code a role writes to test a change. When a failure needs
more than a summary, debug it on request.

**Leans on.** Each repository's own build tools (cargo, cmake, ctest and the like), and its
debuggers. ssh, to drive a host that cannot run hgl-ai. The forge's commit statuses, to
show results.

**Ours.** Recipes, summaries, verdicts, and the debugger role's request and report.

## Flow

```mermaid
flowchart LR
    Impl[Implementor]
    Rev[Reviewer]
    Build(Builder<br/>builds and tests)
    Debug[Debugger<br/>a model beside the builder]
    Impl -- "a pushed commit,<br/>or its worktree" --> Build
    Build -- "summary" --> Impl
    Rev -- "a probe on top<br/>of the change" --> Build
    Build -- "probe summary" --> Rev
    Impl -- "debug this failure" --> Debug
    Debug -- "cause and proposed fix" --> Impl
```

Square boxes spend model tokens. A build spends none. A debug runs only when the
implementor asks for one.

## Required features

1. **All building goes through a builder.** No role builds or tests code itself, an
   implementor's or a reviewer's. It asks a builder. A pushed commit is checked out from
   the forge and built on any host. On the role's own host, the builder can also build its
   worktree as it stands. Every build is bounded, summarised and recorded the same way.
   (O1, O2, O3)
2. **A recipe for each repository.** The steps that build and test it on each platform. The
   recipe lives in the repository and changes by pull request. Every host runs the same
   one. (O2, O6, O8)
3. **A summary, not a log.** A build returns a short, bounded summary: pass or fail for each
   step, the first errors with file and line, the failing tests. Agents read the summary.
   The log is kept for the rare case that needs it. (O1)
4. **A build costs no tokens while it runs.** A build sent to a builder brings its result
   back as a note. No agent waits on it. (O1)
5. **Any platform, from any host.** An agent on Linux asks for a macOS or a Windows build
   and gets the same kind of summary. (O3, O6)
6. **A verdict is about an exact trio.** Pass or fail for one commit, merged onto one
   `main`, under one recipe. A change to any of the three needs a new verdict. The same
   trio is never built twice. A build of an uncommitted worktree helps the implementor but
   gives no verdict. (O1, O3)
7. **Only a builder states a build result.** No agent can write a verdict. The builder
   publishes each verdict, and the forge adaptor records it as a commit status. (O3, O5)
8. **Not run is not a failure.** A missing tool, a full disk or a host that is away gives
   "not run" with its reason, published as an event. The controller and the watcher pick
   it up; it is not sent to the author. (O1, O2)
9. **The changed paths choose the steps.** A change to documents does not run the test
   suite. An integration step runs only for a change to the paths it names (see the
   [non-functional requirements](../4-non-functional.md)). (O1)
10. **A build stays inside limits and cleans up.** Memory and time are capped. Build output
    is removed when the job is done, so disks do not fill. (O2)
11. **Debugging on request.** When a summary is not enough, the implementor asks for a debug
    of that failure. The debugger is a role run beside the builder, with the build tree,
    the full log and the platform's debugger at hand. It reproduces the failure, finds the
    cause and reports it with a proposed fix. It commits nothing to the branch: the
    implementor decides and makes the fix. So a platform the implementor cannot reach
    (macOS, Windows) can still be debugged, and the long log is read once, by the role
    that needs it. (O1, O3, O6)
12. **Probes.** A role can test a change with code of its own: a reviewer's challenge
    tests, or a program that the change should accept or reject. It commits that code on
    top of the exact commit under review and pushes it to a probe branch of its own (for
    example `probe/42/r13`). The forge lets it push there and nowhere else. It asks for a
    probe: the recipe's probe step, told which tests or which program to run. The summary
    comes back to that role only, with the probe's own failures in it. A probe never gives
    a verdict and never counts for the change. Its branch is deleted when the review ends.
    (O1, O3)
13. **A probe starts warm.** A probe goes to the builder that built the change under it,
    and starts from a copy of that build's cache, so only what the probe adds is rebuilt.
    The change's own cache stays untouched: probes on one change never see each other's
    output, and the change's next build is not affected by them. Successive probes from
    one review start from the last probe's copy. A role's worktree build on the builder's
    host starts from the same cache. When no warm cache is at hand, the probe builds cold
    and its summary says so. (O1, O2)

## Never

- A role building or testing code itself.
- A model judging whether a build passed.
- A pass for one commit counted for another.
- A probe counted as a verdict.
- A debugger committing to the branch it debugs.

## Example

```text
demo #42, commit 4f2a9c1 on main 9b1c2d0, macOS: FAIL in 6m12s
  build  pass  2m01s
  test   FAIL  4m11s  412 passed, 2 failed
    parser::numbers::hex_literal   expected Err, got Ok
    emit::tuples::move_out         assertion failed at src/emit.rs:310
```

The implementor cannot see why `move_out` fails on macOS only, and asks for a debug. The
debugger reruns the test under lldb on the macOS builder and reports:

```text
cause     src/emit.rs:310 reads the moved tuple after the move; Linux's allocator hides it
proposed  emit the read before the move (a two-line change at src/emit.rs:305-310)
```

A reviewer of `#42` suspects hex literals overflow. It commits one test on top of `4f2a9c1`,
pushes it to `probe/42/r13` and asks for a probe of `parser::numbers` on macOS:

```text
probe demo #42 + probe/42/r13, macOS: FAIL in 48s (warm from 4f2a9c1)
  parser::numbers::hex_overflow   expected Err(Overflow), got Ok(0)
```

The reviewer reports the failing test as a finding, with the probe commit to reproduce it.
