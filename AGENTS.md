<!-- hgl-ai:layer project hgl-ai; cap 8000; keeper architect -->
# hgl-ai

## Writing

- Keep documents, issues and reviews terse. [FND-8]
- Open decisions go into this repository's issues. [FND-10]
- No host details, credentials or local paths in a tracked file. [design/v3/2-architecture.md, units/README.md]
- Report a validation with its scope: unit tests, or live NATS JetStream. [WRK-38, skill/SKILL.md]

## Code

- A primitive of the coordination does not depend on the file system paths of one host. [docs/design.md, design/v3/README.md]
- The tooling stays generic. Repositories, hosts, forges, publish targets and labels come from configuration, never from code. [WRK-30, docs/design.md]
- Code that runs on the farm is Rust, unless there is a good reason. [WRK-42, hgl-ai#1444]
- A prototype in Python, Ruby or Perl goes into `scratch-prototypes/`, and nothing of the farm uses that directory. [hgl-ai#1444]
- Outside `scratch-prototypes/`, `structure` rejects new Python, Ruby and Perl files and symlinks to that directory throughout the repository. On farm input paths it also rejects directory symlinks and searches file contents for references to `scratch-prototypes/`. [units/README.md, crates/ci/src/scripts.rs]
- Farm inputs include `crates/` except `tests`, `fixtures`, `examples`, `tests.rs` and the scanner, plus `recipes/`, `.github/`, `.forgejo/`, `.cargo/`, `ci/`, `containers/`, `packaging/`, `skill/`, root `Cargo.toml` and `build.rs`. Elsewhere only paths ending in `.sh` qualify. Review covers root `recipe.toml` and extensionless helpers. [units/README.md, crates/ci/src/scripts.rs]
- A Python script that needs tests before it can be trusted is a code smell. If it cannot be validated at once, it is probably too large. [WRK-42]
- An example of a published contract is never changed. A version that proves wrong gets the next number. [contracts/README.md, design/v3/3-contracts.md]

## Tests

- A unit test asserts nothing on the wall clock. A deadline of the application, such as a retry interval, an ack wait, a barrier's expiry, a lease's refresh or a grace period, runs on paused Tokio time (`start_paused`, `advance`) or on an injected clock. [hgl-ai#305]
- The unit tier gains no sleep, wall-clock read or process start. In v2 the step `test-time` holds the count: a new one needs an entry in the baseline, and a count never rises. In v3 `test-time` and `test-sleeps` compare with the base of the change, and an approved `test-time` exception is marked `// test-time: exception: <why>`. [hgl-ai#1072, hgl-ai#5409, units/checks/README.md]
- A test waits for an event. No tier gains a sleep or a polling loop, and no time-out is the tested condition. A fixed time-out only guards a hang around the wait for an event, and it is generous, never tight. [hgl-ai#1941, docs/roles.md]
- `test-sleeps` counts sleeps, polling loops and time-outs, including hang guards. The v2 recipe allows a baseline increase only with a new `exception: <why>` reason on the row. For the v3 rule in `units/checks`, mark an approved exception with `// test-sleeps: exception: <why>`. [hgl-ai#3250, crates/ci/src/test_sleeps.rs, units/checks/README.md]
- A test that needs real time or a real process goes into the periodic integration tier, outside the merge gate. It runs nightly, for a release and when somebody asks for it. Here this replaces the path-gated tier of the core layer. [docs/testing-plan.md, hgl-ai#1942, hgl-ai#5807]
- In v3 that tier is a unit's `integration/` with its `integration.toml`. The kit has no such recipe: its tests are behind its `integration` feature. In v2 the tier is the `integration-tests` feature. [units/README.md, hgl-ai#6372]
- In v3 `checks units` refuses a process, a server or a connection in a unit's unit tests. An exception is a row in `ci/v3-tier-exceptions.tsv`, added before the unit changes. [units/README.md]

## Slots and the stack

- A task holds its work slot until it has landed, also with a clean review and while it waits for the gate or the landing. [ROLE-26, hgl-ai#2268]
- Only a fix for what blocks landings now, all of them or one, may exceed a cap. Its concrete reason is recorded. [ROLE-26, hgl-ai#2268]
- On Ready a pull request joins the stack in the order of delivery, and its conflicts are resolved early. [WRK-8, hgl-ai#2268]
- Where the merge shows that a change needs rework at its root, it leaves the stack until it is corrected and Ready again, and keeps its slot. Its successors are stacked again, and what depends on it is blocked. [WRK-9, hgl-ai#2268]
- A change in the stack keeps a review of its exact head and a gate of its exact tree. When the stack changes, those that this affects are renewed. A review may carry instead, where ROLE-11 allows it; a gate never does. [WRK-8, WRK-9, ROLE-11, docs/roles.md]
