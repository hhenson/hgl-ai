# 6. The implementation language: Rust, decided 2026-12-18

Status: agreed by the owner, 2026-12-18, with the architecture. The language itself is
the owner's decision of the same day, and the record is on hgl-ai#2362. The reasons, costs
and expectations on this page are expectations still, and none of them is proven.

> Stick with rust for now, hopefully the smaller surface makes the compiler cost less
> important.

Every unit of v3 and the kit are written in Rust. No unit is trialled in another language.
The console's web page stays TypeScript, as today. This agrees with the repository's
standing rule that farm code is Rust (hgl-ai#1444).

## What is expected of Rust

hgl-ai is glue. It passes messages over the hub, runs git, calls the forge and starts other
programs. It computes almost nothing: on the hub host its 25 processes use 647 MB of memory
in all. So speed at run time is not expected to decide the language. Three things bear on
it. Each is an expectation that is still to be measured.

1. **The compiler is expected to review first, within limits.** Agents write the code and
   no person reads most of it. Rust checks three things before the code runs: a `match` on
   a typed value covers every variant, an optional value is not used as if it were there,
   and safe code has no data race. It does not check that every message is handled, since
   a catch-all arm compiles. It does not check that a value is there where the code
   unwraps it, or that a lock is not held across a wait. How many defects the check stops
   is not measured: a fault that the compiler refuses never becomes an issue.
2. **The defect sample neither proves nor refutes that.** Of 153 sampled defects, one was
   a concurrency fault: a mutex held while the code waits for a file lock, which stalls a
   seat's loop (hgl-ai#1887). Rust compiled it, and review found it. Two came from the
   Rust toolchain. The largest classes are the logic of a workflow across processes
   (27.5%) and faults in tests only (24.8%). v3 expects its structure to reduce those: one
   writer for each fact, contracts with examples, tests in the right tier. That is to be
   measured too.
3. **The code and its tests are expected to stay Rust.** Today there are 291,000 lines of
   code and 339,000 lines of tests, with about 5,300 tests (a text count). v3 expects them
   to move into their units in the language they are in, so that the migration is one of
   structure and not also one of language. How much is written again at the boundaries
   between units is not measured.

The sample is every third of the 457 defect issues opened since 1 December, classed by root
cause from the title and the start of the body. Its limits: one classifier, one pass, no
check against the fixes. It cannot say what the language prevented.

## What Rust costs today

| Cost | Figure | Source |
| --- | --- | --- |
| Processor time of the workspace test step, cache partly warm | 49 minutes, median | Build records, 146 runs |
| Its peak memory | 19.1 GB median, 21.0 GB highest, under a 40 GB cap. It limits how many builds a host runs at once. | The same |
| Issues that name a memory cap or waiting for memory | 23 | Issue search, all 1,505 issues |
| Async stack overflows in debug test builds | Named in 24 comments on 14 pull requests. The fix is a lint (`large_futures`, 32 KB) and about 1,180 `Box::pin` calls. | hgl-ai#514, `Cargo.toml:13`, `clippy.toml:2` |
| Cargo build directories | One fault leaked 20 GB a run, about 1 TB on the hub. Two faults reused a stale cache. | hgl-ai#884, #570, #664 |
| Windows | The binary does not build there. | `recipes/hgl-ai.toml:2` |

## What the smaller units are expected to change

Today every change compiles and tests one workspace: 26 crates under one lock file of 452
packages. In v3 a unit's gate compiles that unit and the kit. Third-party packages are
compiled once for each builder and reused through the shared compile cache
([page 5](5-build-and-change.md#how-a-unit-builds-alone)).

- **Expected to fall:** the processor time and the peak memory of a gate, and with the
  memory the waits for it, since a host can run more builds at once.
- **Not expected to change:** a unit that is a service still uses the async and TLS stack,
  with its detail of future sizes and pinning. Windows still has to be made to build, one
  unit at a time.
- **Not measured:** how much of today's gate is compiling. Integration and fixture steps
  are 84% to 87% of a gate's step time ([page 1](1-baseline.md)), and they compile their
  own test binaries. So the relief is an expectation and has no figure yet.

## How it will be known

The first units cut out record the time, the processor time and the peak memory of their
gates, against the targets of [page 5](5-build-and-change.md#targets). A unit whose gate
is still slow because of compiling or memory is reported to the owner with its figures.

Units share no code, only contracts (V3). So the language of one unit can be looked at
again later without a change to any other unit.
