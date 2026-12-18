# 1. The current structure, measured

Status: agreed by the owner, 2026-12-18, with the architecture. Measured on 2026-12-18 at
`main` `5e11af68`. Methods are at the end.

## What there is

- One repository, one Cargo workspace, one version (`2026.12.10`), one lock file with 452
  packages.
- 26 crates, 629,504 lines of Rust and about 5,300 test functions (5,335 by a text count,
  which also matches a few attributes inside strings and comments).
- One 79 MB binary, `hgl-ai`, holds every service and every command. On the hub host it
  runs as the hub, the coordinator, the bridges, the builder, the console, the Slack
  gateway and the scheduler. A fix to one of them ships all of them.
- Four crates hold 62% of the code: `gh` 185,348 lines (29%), `install` 75,997, `build`
  68,887 and `hgl-ai` (the command line) 57,152.
- One recipe, `recipes/hgl-ai.toml`, with 74 steps. 56 of them are integration steps.

## The dependency graph

103 direct edges between crates, and 29 more for tests only. The longest chain has eight
crates: `output`, `proto`, `config`, `bus`, `forge`, `release`, `gh`, `hgl-ai`. The picture
shows the 43 edges left when every edge implied by another is removed.

```mermaid
flowchart BT
    proto --> output
    cap --> output
    config --> proto
    bus --> config
    lan --> config
    notify --> config
    seatbelt --> config
    usage --> config
    build_client[build-client] --> bus
    forge --> bus
    forge --> usage
    owner --> bus
    tree --> bus
    tree --> seatbelt
    seats --> cap
    seats --> seatbelt
    seats --> usage
    bridge --> bus
    bridge --> seats
    build --> build_client
    build --> cap
    build --> lan
    build --> tree
    console --> build_client
    console --> notify
    console --> owner
    install --> cap
    install --> forge
    install --> seatbelt
    release --> build_client
    release --> forge
    release --> owner
    slack --> owner
    watchers --> tree
    gh --> release
    roles --> bridge
    roles --> build
    roles --> watchers
    cli[hgl-ai] --> console
    cli --> gh
    cli --> install
    cli --> roles
    cli --> slack
```

Three things make it deep:

1. **Three crates sit under everything.** `proto` (message types), `config` (every
   service's settings) and `bus` (the hub client, with each service's subjects). A change
   to one of them rebuilds 22, 21 and 15 of the 26 crates.
2. **One crate sits over everything.** The command line links 23 crates, because every
   command lives in it.
3. **Test-only edges point upwards.** The tests of `bus`, `console`, `release` and `slack`
   link `install`. The tests of `gh` link `bridge`, `build`, `install` and `roles`. The
   test hub is linked by the tests of 10 other crates.

## How the parts meet today

The services talk over the hub, but they are joined in the source.

| Boundary | Today |
| --- | --- |
| Messages | JSON with `"v":1`. 16 kinds of note and 24 kinds of event, all defined in `proto`. No schema files: the Rust types are the contract. |
| Hub | 7 streams and 20 key-value buckets. The shared state bucket is written by three crates (`gh`, `install`, the command line), the notes stream by six. |
| Settings | One file with 31 top-level tables, parsed whole by `config` into one type that 14 crates import. Ten crates read the `github` table. |
| Commands | 43 groups and 195 commands, all in the command-line crate. |
| Forge | One interface of 61 read methods and 19 write methods. 158 uses of it as a type bound in `gh`. |
| Processes | At least 14 services and timers, all in the one binary. |

## What one change forces today

Rebuild and relink follow from the graph. The gate columns are a change to one source file
of that crate: the steps whose path filters match it, and the sum of their median times
in gate builds. Steps overlap on a builder, so the wall time is lower: see the next section.

| Crate | Lines | Crates under it | A change rebuilds | A change relinks the tests of | Gate steps selected, Linux | macOS |
| --- | ---: | ---: | --- | --- | --- | --- |
| `output` | 98 | 0 | 24 crates, 98% of lines | 24 crates, 98% | 14 steps, 15 min | 13 steps, 18 min |
| `proto` | 15,419 | 1 | 22 crates, 97% | 22 crates, 97% | 47 steps, 32 min | 43 steps, 44 min |
| `config` | 13,216 | 2 | 21 crates, 95% | 21 crates, 95% | 52 steps, 34 min | 46 steps, 45 min |
| `bus` | 31,248 | 3 | 15 crates, 90% | 15 crates, 90% | 45 steps, 32 min | 41 steps, 44 min |
| `seatbelt` | 5,220 | 3 | 9 crates, 43% | 14 crates, 84% | 26 steps, 22 min | 24 steps, 33 min |
| `usage` | 2,465 | 3 | 9 crates, 69% | 12 crates, 76% | 22 steps, 18 min | 21 steps, 26 min |
| `build-client` | 8,469 | 4 | 7 crates, 62% | 9 crates, 75% | 24 steps, 24 min | 22 steps, 33 min |
| `cap` | 5,100 | 1 | 7 crates, 41% | 12 crates, 82% | 25 steps, 22 min | 23 steps, 33 min |
| `owner` | 2,395 | 4 | 6 crates, 46% | 7 crates, 58% | 19 steps, 19 min | 18 steps, 25 min |
| `forge` | 37,379 | 5 | 5 crates, 61% | 8 crates, 68% | 25 steps, 21 min | 23 steps, 27 min |
| `tree` | 13,600 | 5 | 5 crates, 27% | 7 crates, 69% | 24 steps, 22 min | 22 steps, 33 min |
| `seats` | 5,520 | 6 | 4 crates, 17% | 5 crates, 46% | 31 steps, 24 min | 30 steps, 36 min |
| `lan` | 974 | 3 | 4 crates, 25% | 6 crates, 67% | 13 steps, 15 min | 12 steps, 18 min |
| `build` | 68,887 | 9 | 3 crates, 25% | 5 crates, 67% | 23 steps, 23 min | 21 steps, 33 min |
| `release` | 25,633 | 8 | 3 crates, 43% | 3 crates, 43% | 27 steps, 21 min | 25 steps, 28 min |
| `bridge` | 11,693 | 8 | 3 crates, 16% | 4 crates, 45% | 30 steps, 24 min | 29 steps, 36 min |
| `notify` | 1,253 | 3 | 3 crates, 11% | 4 crates, 12% | 14 steps, 16 min | 13 steps, 19 min |
| `watchers` | 469 | 6 | 3 crates, 14% | 4 crates, 44% | 30 steps, 24 min | 29 steps, 36 min |
| `gh` | 185,348 | 9 | 2 crates, 39% | 2 crates, 39% | 25 steps, 21 min | 23 steps, 27 min |
| `install` | 75,997 | 8 | 2 crates, 21% | 7 crates, 62% | 33 steps, 26 min | 27 steps, 31 min |
| `roles` | 31,645 | 14 | 2 crates, 14% | 3 crates, 44% | 30 steps, 24 min | 29 steps, 36 min |
| `console` | 11,889 | 7 | 2 crates, 11% | 3 crates, 12% | 15 steps, 16 min | 14 steps, 19 min |
| `slack` | 4,713 | 5 | 2 crates, 10% | 2 crates, 10% | 14 steps, 16 min | 13 steps, 19 min |
| `hgl-ai` | 57,152 | 23 | 1 crate, 9% | 1 crate, 9% | 28 steps, 22 min | 26 steps, 26 min |
| `ci` | 12,855 | 0 | 1 crate, 2% | 1 crate, 2% | 22 steps, 23 min | 21 steps, 29 min |
| `test-hub` | 867 | 0 | 1 crate, 0% | 11 crates, 80% | 44 steps, 31 min | 40 steps, 42 min |

No change is small. 13 of the 74 steps run for a change to any crate: 11 match every crate
by path and two have no path filter. They include the workspace build and test, the lint,
and two fixture steps of 4.6 and 4.0 minutes. A gate build always runs the unit tests of
the whole workspace (`recipes/hgl-ai.toml`, the `test` step, hgl-ai#1698).

## What a change touches today

427 changes that touch a crate landed between 4 December (12:00, +04:00) and `main`
`5e11af68` on 18 December.

| Crates touched by one change | Changes | Share |
| --- | ---: | ---: |
| 1 | 160 | 37% |
| 2 | 82 | 19% |
| 3 or more | 185 | 43% |

The mean is 3.1 crates, and the most is 14. The command-line crate is in 50% of the
changes, `gh` in 40%, `proto` in 22%, `bus` in 20% and `config` in 16%. The commonest pair
is `gh` with the command line: 112 changes. So today a feature is a change across the stack,
and half of all changes pass through one crate.

## Gate times

From the hub's build records for hgl-ai.

| Measure | Linux | macOS |
| --- | ---: | ---: |
| Gate wall time, last 24 hours (`hgl-ai build speed`): median | 21.3 min | 48.6 min |
| The same: 90th percentile | 24.4 min | 53.8 min |
| Runs in that window | 25 | 23 |
| Target | under 15 min | under 15 min |
| Gate builds, 15 to 18 December (an estimate: see the methods) | 102 | 103 |
| Their wall time: median, 90th percentile | 21.3, 38.9 min | 44.1, 51.2 min |
| Of them, finished in under 15 minutes | 19 | 9 |
| Steps run by a gate build: median | 57.5 of 73 | 52 of 64 |
| Sum of the step times of a gate build: median | 34.6 min | 43.8 min |
| Share of all step time in integration and fixture steps | 84% | 87% |
| Share in the workspace test, lint and format steps | 13% | 11% |
| Processor time of a gate build: median | 7.6 hours | 2.1 hours |
| Peak memory of the workspace test step: median | 19.0 GB | 8.6 GB |

- The two shares are of step time, summed over all those builds. They are not shares of
  wall time. The integration and fixture steps are the 56 steps named `-integration` and
  five more that start real processes or build fixtures: `role-image-context`,
  `build_cli`, `macos-client-handover-fixture`, `seatbelt-launch` and
  `release-back-credentials`. The workspace steps are `test`, `clippy` and `fmt`.
- The integration and fixture steps compile their own test binaries. So these shares do
  not separate compiling from running, and no figure here is the compiler's share.
- On Linux the steps overlap: 34.6 minutes of steps in 21.3 minutes of wall time. On macOS
  they do not: the wall time equals the sum of the steps. The Mac builders run a gate's
  steps one after another (hgl-ai#2364, filed on 2026-12-18 and being fixed apart from this
  proposal).
- The 205 gate builds of those three days used 1,060 processor hours.
- A seat's own build, between gates, has a median of 4.4 minutes on Linux, and its 90th
  percentile is 24.2 minutes.
- Across all repositories on 17 December, the time from the gate's start to its end, summed
  over a pull request's rounds, had a median of 40 minutes and a 90th percentile of 2.3
  hours (`hgl-ai gh pr timeline --day 2026-12-17`, 28 merged pull requests).

## Stalls and their ways out today

The owner asked on 2026-12-18 for a way out of what stalls the work (page 3). These are
stalls of that day, read against the code at this branch's base.

| Stall | Why it stays | Way out today |
| --- | --- | --- |
| Six trees of closed issues stayed on a macOS host (hgl-ai#2372). | The bridge removes a tree itself when it handles the task's `landed` or `closed` note, with no agent turn. A dispatch hold is looked at before a note is handled (`crates/bridge/src/dispatch.rs`), so the note waits. `hgl-ai tree remove` acts on the host it is run on, and `tree forget` refuses a host with a live bridge (`crates/hgl-ai/src/cmd/tree.rs`). | None from another host. |
| A hold keeps back clean-up notes. | `hgl-ai hold clear` delivers all that the hold kept. | None for one note. |
| The cap counted those trees: 10 of 8 for hgl-ai with 4 tasks live (hgl-ai#2372). | The cap counts registered implementor trees that have no end recorded (`crates/gh/src/routing/cap.rs`). | A workaround: the controller assigns with `--over-cap` and a reason, each time. Nothing corrects the count. |
| A gate's stored fail. | "`pass` and `fail` are final" for a key (`docs/build.md`). | A rerun that passes supersedes it, and the fail stays in its key. Nothing sets a fail aside for one pull request. |

Not read: every other stall. The table is the three examples of that day and one more.

## What the baseline says

1. **Most of a gate is integration and fixture steps.** They are 84% to 87% of the step
   time, against 11% to 13% for the workspace's own test, lint and format steps. They
   start real processes, real hubs and real git, and nearly every change selects most of
   them. How much of a gate is the compiler is not measured.
2. **The path filters are already fine-grained, and they do not help,** because the code
   under them is not. A change to `config` or `proto` is a change to everything, and 43% of
   the changes that touch a crate touch three or more.
3. **macOS is the long pole**: 44 to 49 minutes at the median, also for changes to
   services that run only on the Linux hub host. Running its steps side by side
   (hgl-ai#2364) will shorten it. It will not change which steps a change selects.
4. **One binary means one unit of build, test and deploy.** Nothing can be built, proven or
   shipped alone.

## Methods and limits

- Graph: `cargo metadata --no-deps`. Rebuild sets are the crates that reach the changed
  crate through normal dependencies. Relink sets add the test-only dependencies.
- Lines are all `.rs` files under each crate, tests included. Test functions are counted by
  a text search for their `#[test]` and `#[tokio::test]` attributes, so the count includes
  a few matches inside strings and comments.
- Gate steps selected: the recipe's `paths` globs matched against `crates/<name>/src/lib.rs`
  (or `main.rs`). Step times are medians over the gate builds of 15 to 18 December.
- Changes: `git log --first-parent --since='2026-12-04 12:00 +0400' 5e11af68`, by the crate
  directories each commit touches.
- Build records: `hgl-ai build list --repo hgl-ai --limit 600` (13 to 18 December). A gate
  build is one asked for by the hub or the controller and not limited to named steps: four
  such builds of one or two steps are left out. This filters on the requester. It is not
  the join of gate requests that `hgl-ai build speed` makes, so the three-day figures are
  estimates. Running, stopped and not-run builds are left out.
- Boundaries: counted from the source by a reader under my direction; I recounted the
  streams and buckets, the settings tables, the forge methods, the commands and the schema
  files.
- Not measured: a cold build from nothing. Every run of the workspace test step in the
  records had a partly warm cache.
- Not checked: the Macs themselves; the Windows builder.
