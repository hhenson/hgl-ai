# Builder

**Purpose.** Build and test by tool, the same way on every platform, and tell agents the
result in a few lines.

**Leans on.** Each repository's own build tools (cargo, cmake, ctest and the like). ssh, to
drive a host that cannot run hgl-ai. The forge's commit statuses, to show results.

**Ours.** Recipes, summaries and verdicts.

## Required features

1. **A recipe for each repository.** The steps that build and test it on each platform. The
   recipe lives in the repository and changes by pull request. Every host runs the same
   one. (O2, O6, O8)
2. **A summary, not a log.** A build returns a short, bounded summary: pass or fail for each
   step, the first errors with file and line, the failing tests. Agents read the summary.
   The log is kept for the rare case that needs it. (O1)
3. **A build costs no tokens while it runs.** A build sent to a builder brings its result
   back as a note. No agent waits on it. (O1)
4. **Any platform, from any host.** An agent on Linux asks for a macOS or a Windows build
   and gets the same kind of summary. (O3, O6)
5. **A verdict is about an exact trio.** Pass or fail for one commit, merged onto one `main`,
   under one recipe. If any of the three changes, the verdict no longer counts. The same
   trio is never built twice. (O1, O3)
6. **Only a builder states a build result.** No agent can write a verdict. (O3)
7. **Not run is not a failure.** A missing tool, a full disk or a host that is away gives
   "not run" with its reason. That goes to whoever keeps the builders, not to the author.
   (O1, O2)
8. **The changed paths choose the steps.** A change to documents does not run the test
   suite. (O1)
9. **A build stays inside limits and cleans up.** Memory and time are capped. Build output
   is removed when the job is done, so disks do not fill. (O2)

## Never

- A model judging whether a build passed.
- A pass for one commit counted for another.

## Example

```text
demo #42, commit 4f2a9c1 on main 9b1c2d0, macOS: FAIL in 6m12s
  build  pass  2m01s
  test   FAIL  4m11s  412 passed, 2 failed
    parser::numbers::hex_literal   expected Err, got Ok
    emit::tuples::move_out         assertion failed at src/emit.rs:310
```
