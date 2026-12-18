# 6. The implementation language, for debate

Status: proposed. This page argues both sides and ends with a recommendation. The decision
is the owner's.

## What kind of program this is

hgl-ai is glue. It passes messages over the hub, runs git, calls the forge and starts other
programs: vendor CLIs, compilers, tests. It computes almost nothing. On the hub host its 25
processes use 647 MB of memory in all. Speed at run time is not a constraint, and any
language below is fast enough.

So the question is not which language runs best. It is which language lets AI agents write,
prove and change this glue fastest, with the fewest faults reaching `main`.

## The evidence we have

| Evidence | Figure | Source |
| --- | --- | --- |
| Size | 629,504 lines of Rust. 54% is test code. | `main` `5e11af68`; the split is by a script, not the compiler |
| Growth | 12% in four days (14 to 18 December). | hgl-ai#2356 |
| Where a gate's step time goes | 13% (Linux) and 11% (macOS) in the workspace's test, lint and format steps. 84% and 87% in integration and fixture steps, which also compile their own test binaries. | [Baseline](1-baseline.md) |
| Processor time of the workspace test step, cache partly warm | 49 minutes, median | Build records, 146 runs |
| Its peak memory | 19.1 GB median, 21.0 GB highest, under a 40 GB cap | The same |
| Issues that name a memory cap or waiting for memory | 23 | Issue search, all 1,505 issues |
| Async stack overflows in debug test builds | Named in 24 comments on 14 pull requests. The fix is a lint (`large_futures`, 32 KB) and about 1,180 `Box::pin` calls. | hgl-ai#514, `Cargo.toml:13`, `clippy.toml:2` |
| Cargo build directories | One fault leaked 20 GB a run, about 1 TB on the hub. Two faults reused a stale cache. | hgl-ai#884, #570, #664 |
| Windows | The binary does not build there. | `recipes/hgl-ai.toml:2` |
| Faults in production code of the kind Rust exists to prevent | 1 of 153 sampled defects: a lock held across a wait, found in review. One issue reports a panic in production code. | hgl-ai#1887, #1318 |
| Faults from the Rust toolchain | 2 of 153, or 8 counting borderline cases. | The sample below |
| Rewrite at stake | 291,000 lines of code and 339,000 of tests, with about 5,300 tests (a text count). | The same script |

### The defects, sampled

153 of the 457 defect issues opened since 1 December, every third by number, classed by
root cause from the title and the start of the body.

| Root cause | Share |
| --- | ---: |
| The logic of a workflow across processes: order, races, restart, lost or repeated delivery, a stale head | 27.5% |
| Test only: flaky, real time, fixtures, a test not scheduled | 24.8% |
| A rule or logic gap inside one component, and other | 13.7% |
| Input and output: parsing, escaping, redaction | 10.5% |
| An external tool or platform | 8.5% |
| Two sources of truth disagree | 7.2% |
| Configuration, install, permissions | 5.9% |
| The Rust toolchain | 1.3% |
| A fault the language is meant to prevent | 0.7% |

Two readings, both fair:

- **For Rust:** almost nothing of the kind it prevents got through. In a language with
  null values and unchecked data races, some share of the 153 would be of that kind too.
  The sample cannot say how large.
- **Against:** 98% of the defects are of kinds the choice of language does not prevent.
  The cure for the top rows is structural: one writer for each fact, contracts with
  examples, handlers that are safe to repeat, tests in the right tier. That is
  [the architecture](2-architecture.md), in any language.

Limits: one classifier, one pass, no check against the fixes. Agent fluency by language is
not measured here at all: the fleet has no like-for-like work in two languages.

## The realistic alternatives

Four candidates. Others are left out for a reason: Java and Kotlin need a virtual machine on
every host; C++ gives up safety for nothing we need; newer languages have too little
training data for the agents.

| | Rust (today) | Go | Python, typed | TypeScript |
| --- | --- | --- | --- | --- |
| **Compile and test loop** | Slowest. A unit of v3 builds far less than the workspace, but still compiles the async and TLS stack. | Fast. A unit builds in seconds. The toolchain caches test results for each package. | No compile. Type check and tests in seconds. | Type check and tests in seconds. |
| **Build memory** | High: 19 GB for the workspace test step. It limits how many builds a host runs at once. | Low. | Negligible. | Low. |
| **Reliability unattended** | Strongest checks before the code runs: no null, exhaustive matches on message kinds, no data races. | Middle. Static types, but nil, errors that can be ignored, no exhaustive match. A race detector at test time. | Weakest by default. Types are checked by a separate tool and not at run time. Rests on tests. | Middle. Types vanish at run time and `any` leaks. |
| **Long-running services** | Good, at the cost of async detail: future sizes, pinning, cancellation. | What the language was built for. | Workable. Async needs care. | Workable. |
| **Agent fluency** (belief, not measured here) | Good, with more rounds against the compiler and more lines for the same job. | Very good. Small language, one way to do a thing. | Best. | Very good. |
| **Deployment** | One static binary for each unit. No runtime. | The same, and it cross-compiles to Windows with no extra work. | An interpreter and an environment on every host. | A runtime and packages on every host. |
| **Hub client** | Official. | Official, and the reference: NATS is written in Go. | Official. | Official. |
| **Natural fit in v3** | Every unit. | Services, adaptors, the command line. | checks, scripts, small adaptors. | The console's web page, as today. |

## The cost of mixing

v3 removes the usual cost of mixing languages: units share no code, only contracts (V3).
What is left:

1. **One kit for each language.** Hub connection, settings, health, the test player. Small,
   since every candidate has an official NATS client, but each kit is a unit to keep equal.
2. **One toolchain for each language on every builder and platform:** installs, caches,
   lints, caps.
3. **One set of author and review rules for each language,** for the agents.
4. **Two ways to deploy,** if one language needs a runtime and the other does not.

These grow with each language added. Two languages for units is the most that is worth
it. The console's web page is already TypeScript and stays outside that count.

## The debate

**The case for moving, to Go as the strongest candidate.**

- The tooling is services and adaptors over a message bus, which is Go's home ground, and
  the hub itself is a Go program.
- Builds take seconds and little memory, so builders run more at once. The 19 GB step and
  the memory waits go away.
- The async costs go away: no future sizes, no pinning, no stack overflows in test builds.
- It builds for Windows, which today's binary does not.
- The agents write less text for the same job, and the owner reads a simpler language.
- The defect record gives Rust's strictness little to show: three of 153.
- v3 re-cuts most of the code anyway. A unit rewritten behind a contract is proven by the
  contract's examples. There will not be a cheaper moment.

**The case for staying with Rust.**

- The loop is slow because every change selects most of the integration steps: they are
  84% to 87% of a gate's step time. How much of that is compiling is not measured. v3
  shortens the loop in any language.
- When agents write the code and no person reads most of it, the compiler is the first
  reviewer, and it costs no tokens. A weaker one moves that work to tests and model review.
- The record may be clean because of the language. Go would add nil faults, ignored errors
  and data races to a fleet that runs unattended.
- 339,000 lines of tests hold a month of learned behaviour. A contract's examples cover the
  boundary, not the inside. A rewrite must prove the inside again.
- Changing structure and language together is two migrations at once. If something breaks,
  nobody can say which caused it.
- A second language costs a kit, a toolchain and a rule set for good.

## Recommendation

1. **Do not change language to fix the loop.** The structure is the cause and the cure.
   Migrate to v3 in Rust.
2. **Make language a property of a unit, not of the system.** `unit.toml` names it. The
   limit is two languages for units.
3. **Rewrite nothing for the language alone.** Working, tested code moves into its unit as
   it is.
4. **Run one trial, and decide from measurements.** When the first small unit is cut out
   (the scheduler is about 3,000 lines of `bus` today), build it twice from the same
   contract and examples: once in Rust, once in Go, by seats of the same class.
   Compare lines, agent turns and review rounds to a clean receipt, gate time and memory,
   and defects over its first two weeks. It costs one small task.
5. **Then choose the language of new units from the result.** Existing units follow only
   where a unit is being rewritten for its own reasons.

My own view, as a judgement and not a finding: started today, this tooling would be better
written in Go, for the reasons in the first case above. From where it stands, the evidence
does not justify a rewrite, and the trial is the cheap way to find out whether new units
should differ.

**What would change the recommendation:**

- A Rust unit in v3 whose gate is still slow because of compile time or memory: move new
  units sooner.
- The trial shows fewer rounds in Go with no more escaped defects: Go for new units.
- The trial shows more escaped defects in Go: stay with Rust everywhere, and the question is
  closed with evidence.
