# v3 units

v3's architecture is `design/v3/`. "v3" is three directories: `contracts/`, `kit/` and
`units/`. v2, which it replaced, is gone from the tree. A path of `crates/` or `recipes/`
in a README or a comment names v2's code in the history, at the commit that the README gives.

## The layout

```
contracts/common/       the envelope, a reply, the override shapes, health, up, unit.toml, hub.toml
contracts/<unit>/       <id>.schema.json, <id>.examples/ok and bad, hub.toml
kit/                    the kit: a package with its own lock file, the library of every unit
libs/<name>/            a library: lib.toml with its users, recipe.toml, tests.toml, its own manifest and lock file
units/<unit>/           a unit: unit.toml, recipe.toml, tests.toml, its own manifest and lock file
units/README.md         this file
recipe.toml, tests.toml the unit `repository`: see "The rest of the repository"
ci/v3-gate.sh           the gate of a v3 change, until v3's own builder and tester gate it
ci/v3-hub-units.txt     the units that are gated on Linux only
ci/v3-nightly.sh        the nightly run, with its systemd user service and timer beside it
```

No library is there yet: see "A new library".

The kit, each library and each unit are packages with a `[workspace]` table of their own, and the root
has no manifest: a change to a unit builds one directory. `contracts/README.md` gives a contract's id
and files.

## The rules

1. **One change, one unit:** one directory under `units/` or `libs/`, or the kit, or the
   contracts, or the rest of the repository. There are three exceptions.
   `checks change` allows the first two, and the third once hgl-ai#8458 has landed.
   - A change to `kit/Cargo.toml` or `kit/Cargo.lock` may also refresh unit lock
     files and touch nothing else.
   - A row of `units/checks/one-area.tsv` names paths that may change together. Its one
     row, of `recipes/`, is v2's and has nothing left to match.
   - A change of a unit or a library may also add or remove its own name in the list of
     users of `libs/<name>/lib.toml`, for a library that it starts or stops using, and nothing else there.
     It gates both, and follows the users of each library to the end (rule 2).
     Example: the library `engine` starts to use the library `recipe`, and adds `engine` to that list in the same change.
2. **A unit or a library builds against the contracts and the libraries that list it,**
   by path in its own tree, and against nothing else of ours (V4, `design/v3/2-architecture.md`).
   The kit is the library whose list is every unit.
   The gate of a library follows its users to the end: the library, each user that it lists, and for a listed library its users too.
   So it reaches a unit that uses the library only through another one.
   A change to the kit or contracts gates the kit and every unit: the kit's own tests
   read `contracts/` too, some of them in its integration tier. After its first task
   the kit's interface only grows, as a contract does.
3. **A lock file of the kit, of a library or of a unit takes its third-party packages from a
   registry,** never from Git. `lock-lag` reports a version that is behind the others'.
4. **Contracts come before units and only grow.** One that proves wrong gets a new
   major version beside it; nothing is deployed, so that costs little.
5. **Code has one home.** What one unit needs lives in that unit.
   What two or more need lives once, in a library that lists its users.
   A library owns no fact: no contract, no hub identity, no process, no settings file.
   `checks` holds this with two rules, both to come with hgl-ai#8458: `new-copy` fails every new
   copy of 10 lines or more, wherever the two places are, and `library` holds the list of
   users in `lib.toml` and the manifests equal.
   Code is moved with its tests, and not written again without a reason.
   A unit takes from v2 only what rule 8 asks for, as files with their tests.
   It keeps the logic of that part and changes what its contract needs: what it called directly in another crate becomes a message or a command of that unit's contract.
   The rest of a file, and the tests of that rest, stay behind.
   A rewrite is stated in the task with its reason.
   A unit's README or a page of it names the v2 commit that it was copied from, so a later fix to v2 can be found and carried over.
6. **The gate of a change is v3's own builder and tester,** by the `recipe.toml` and the
   `tests.toml` of its area. They run no integration test: the nightly and the release do.
   `ci/v3-hub-units.txt` lists the units that run on the hub host only.
7. **v3 never uses v2's streams, buckets or identities.**
8. **A unit holds what its card, a contract or a rule asks for.**
   Nothing stays because it was so before.
   A record that a unit keeps for itself is a document under
   its own name, `doc.<unit>.…`, and needs a contract only when another unit reads
   it. Where another unit must read or send something that no card names, the
   contract is added and the pull request lists it for the designer's read. A task's
   "Open" list holds what its reader could not settle from the card: the designer
   answers it on the issue before the unit starts.
9. **A unit's text has a page for each subject:** `units/<unit>/docs/<subject>.md`.
   The `README.md` says what the unit is, how it runs, its commands and its ways past a stall, and lists the pages.
   A change edits the page of its subject and touches the README only for these.
   In new and changed text each sentence stands on a line of its own; the rest of the paragraph is not filled again.

`checks change` counts sleeps, polling loops and time-outs in the test code of the units
and the kit (`test-sleeps`, `units/checks/README.md`); the rules of `AGENTS.md` on real
time and real processes in tests hold for v3 by review. v2's counts read `crates/` only.

### A new library

Besides its files, a library needs three things that the operator and the owner set:

- a row in the owner's landing settings, which gives `libs/<name>/` its gate;
- a scope row, `[[forge.ready.scope]]` in the forge adaptor's settings (`units/forge/README.md`, "Ready"),
  which allows a task with the library's label to change `libs/<name>/`;
- that label on the forge.

The tools come first: the contract of `lib.toml` (hgl-ai#8457), `checks` (hgl-ai#8458) and the
lander's gate (hgl-ai#8459).
Until then `checks change` takes `libs/` for no area of its own, `new-copy` keeps its advisory tiers
(`units/checks/README.md`), and review holds the rest of rules 2 and 5.

## The rest of the repository

In v3 the unit `repository` (`contracts/README.md`) gates paths outside `units/`, `kit/`
and `contracts/`. The root `recipe.toml` checks test separation, scripts, the context layer
`AGENTS.md` and deployment literals. The root `tests.toml` runs the regression
tests of the separation check. The landing rehearsal belongs to the root
`integration.toml`.
The guards run the `checks` program that the builder holds, and `paths` leaves out the
compile and its tests where nothing changed that they are made from.
So a change of documents compiles nothing.
The owner's landing settings, `units.repository.paths`, list what it covers, and v3
refuses every other path (hgl-ai#3546, hgl-ai#3591). This tree needs this list, which the
owner sets:

| Path | In the list |
| --- | --- |
| `integration/`, `design/`, `docs/`, `units/README.md`, `README.md`, `AGENTS.md` | yes |
| `recipe.toml`, `tests.toml`, `integration.toml` | yes |
| `scratch-prototypes/` | yes. Nothing that the farm runs uses it |
| `ci/`, `golive/`, `tooling/`, `packaging/`, `examples/`, `skill/`, `.github/` | yes. No gate runs these scripts: their own tests (`*-test.sh`, `test-*.sh`) are run by hand |
| `.gitignore`, `LICENSE` | yes |
| `rust-toolchain.toml` | **never**: its gate is `sh ci/v3-gate.sh`, with and without `--hub`, run by hand, and it lands by the operator's `override merge` |

- **An entry is a prefix** (`file.lander.landing.v1`), also one that names a file:
  `README.md` covers `README.md.old` too. No build reads such a file.
- **The two recipe files.** v3 builds a change by the `recipe.toml` that is on `main`, and
  tests it by the change's own `tests.toml`. So a change repairs a broken `tests.toml` by its
  own gate, but no gate of v3 passes while the `recipe.toml` on `main` is broken. The repair is
  then the operator's `override merge` (hgl-ai#2962). A new `recipe.toml` first runs with the change after it.
- **`ci/v3-*`** serve the nightly run (hgl-ai#6719). Their proof, `ci/v3-gate-test.sh`,
  compiles its fixtures, which v3's tester never does, so it is run by hand.
- **`literals`** reads these paths too, and `ci/v3-literals.tsv` lists what a file here
  keeps, with the reason. The list lands with the file: it is in the same area.
- **`script`**, a rule of `checks units`, holds Python, Ruby and Perl files to
  `scratch-prototypes/`. It took over from v2's `structure`, whose counts were of `crates/`.

Cargo, Clippy and rustup search the parent directories, so a `.cargo/`, a `clippy.toml` or a
`Cargo.toml` in the root would reach the build of every unit, and the gate of `repository`
builds no unit. The root has none of them; the toolchain file is the one exception.

## What the gate runs

`sh ci/v3-gate.sh [--hub] [NAME]`. With no name it judges the change against its
merge base, with the `structure` step's lines. A name is `contracts`, `kit` or a
unit, and runs that one target. `--hub` keeps to the listed units; without it they
are left out. Each target that is left out is named, and so is the step that gates
it.

- **The change:** rule 1. The change that adds the script is exempt. A change to
  `ci/v3-*` or `rust-toolchain.toml` gates every target. A batch gates what each
  member touches, also where a later one restores it. With no commit since the
  merge base nothing is judged, whatever the working copy holds.
- **The compiler:** where the tree has `rust-toolchain.toml`, the run states the `rustc` in
  force and refuses one that is not of the series that the file names (hgl-ai#3907).
- **Lock files:** rule 3, for the kit and each unit, by `checks units` (`lock-source`,
  `lock-lag`). Each entry has a name and a version. One with a `source` must be in the
  root lock with that name, version and source while git tracks a root lock, and comes
  from a registry when it tracks none.
- **A unit:** in `units/<unit>/`, `cargo fmt --check`,
  `cargo clippy --all-targets --locked -- -D warnings` and `cargo test --locked`. The
  script also lints the integration tests, and runs none:
  `cargo clippy --bins --test 'integration*' --all-features --locked -- -D warnings`.
  The normal pack builds without the integration feature, including release programs.
- **The integration tier** runs only by explicit recipe selection (#5807).
  `sh ci/v3-gate.sh --integration [--hub] [NAME]` runs each selected unit's
  `integration.toml`. Its `[pack]` table lists the named Cargo test programs
  under `integration/` in `targets`. The checker and runner both expand that
  list into the lint, pack and run steps in `units/checks/src/recipe.rs`. The gate's
  runner leaves the lint out: it belongs to the change, and would keep the tests from
  running (hgl-ai#6719).
  Install sets `prepare = true` to stage the pack its tests use and names
  the extra tools in `needs`.
  Each requires the `integration` feature. A private harness includes the source
  of the unit and its shared tests. Only the separate program expands
  `integration_items!` to include the process, server and connection cases.
  Where the library and the harness both include `src/lib.rs`, the library
  keeps its crate docs in `src/root.rs`. The recipe formats the shared file
  explicitly because rustfmt does not follow `include!`.
  The kit keeps its own feature command. The nightly and release steps
  `v3-integration` and `v3-hub-integration` run both groups.
  `--integration --hub landing` runs the root integration recipe.
  `checks units` enforces the split in `units/checks/src/tiers.rs`. Record each exception
  by path, source line and reason in `ci/v3-tier-exceptions.tsv`. Add the row
  before changing the unit, then remove any obsolete row. An unused row is
  advisory. An unlisted use fails the check.
- **The release tests** (`sh ci/v3-gate.sh --pack [NAME]`, hgl-ai#3712) are not in the
  gate either: the step `v3-pack` runs them for the nightly and the release, on Linux.
  Each unit's `compile` step is packed as the builder packs it, the sources and the
  build directories are moved away, and every step of `tests.toml` runs from the pack.
  A test there embeds the contracts that it reads (`units/state/build.rs`) and starts
  the program in the pack's `bin/`. Run it before a change to a unit's `tests.toml`,
  or to what its tests read.
- **The nightly run** is `sh ci/v3-nightly.sh DIR` (hgl-ai#6719). In a clean copy of `main` it
  runs the integration tier of all units, the landing test and the release tests, each once,
  in one Cargo target directory. Before them it checks that each unit for x86_64 Linux compiles
  for musl, as the release builds it (hgl-ai#7125). `DIR/result` has the commit, each target
  with pass or FAIL, the failed tests and the minutes. It needs no build service and no hub of
  the fleet.
  `ci/v3-nightly.service` says how to install it. After a failed night
  `ci/v3-nightly-failed.service` gives the result to a command of the host's settings.
  On a Mac it runs the integration tier alone, of the kit and the units that list `macos-arm64`
  (hgl-ai#8238). `ci/v3-nightly.plist` says how to install it. `ci/v3-nightly-check.plist` tells
  of a failed night there, and of one without a result.
  `ci/v3-nightly-test.sh` is its proof.
- **A failed test's output** comes again at the end of the log, for each target
  (hgl-ai#3753): at most `HGL_AI_V3_FAILED_BYTES` bytes, by default 16384, 0 for none.
- **The kit:** the same in `kit/`, then each unit.
- **Side by side:** each target has its own `CARGO_TARGET_DIR`, so it never runs a
  program of the same name that another unit built (hgl-ai#3504). All share one
  `CARGO_BUILD_BUILD_DIR`, so nothing is compiled twice.
- **The contracts:** by `hgl-ai-ci v3-contracts`, each JSON file under `contracts/`
  parses, and each `<id>.schema.json` has `ok` and `bad` examples. Where the kit has
  its test target `contracts` (`kit/tests/contracts.rs`), that runs in place of this:
  alone for the named target `contracts`, and as part of the kit's gate for a change.
- **`units/checks`:** where it exists, the gate runs its four commands from the
  repository root, with `cargo run --locked --manifest-path units/checks/Cargo.toml --`,
  in place of the change and lock rules: `change --base BASE` (a run with no base
  judges no change), `contracts --base BASE` (without a base, the contracts' files
  alone), `units` (the units' files and the lock rule) and `literals` (no host name,
  home path or owner login in the three directories, nor elsewhere without a row of
  `ci/v3-literals.tsv`). Exit 0 passes; a finding names the rule and the file. A
  refused change runs no other command. hgl-ai#2389 moved the two file checks of `crates/ci/src/v3.rs` and v2's `deployment-literals` rule there,
  and hgl-ai#2438 proves from the gate, in fixtures, that each rule rejects its case.

A tool that the run needs and the builder lacks (`cargo`, `nats-server`; for `--hub`
also `forgejo`, `node`, `npm`) fails the run by name.
