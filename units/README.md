# v3 units

v3 is built whole, beside v2, in this repository (hgl-ai#2379). Its architecture is
`design/v3/`. "v3" is three directories: `contracts/`, `kit/` and `units/`. Nothing of
v3 replaces a part of v2 while it is built.

## The layout

```
contracts/common/       the envelope, a reply, the override shapes, health, up, unit.toml, hub.toml
contracts/<unit>/       <id>.schema.json, <id>.examples/ok and bad, hub.toml
kit/                    the kit: a package with its own lock file
units/<unit>/           a unit: unit.toml, recipe.toml, tests.toml, its own manifest and lock file
units/README.md         this file
recipe.toml, tests.toml the unit `repository`: see "The rest of the repository"
ci/v3-gate.sh           the gate of a v3 change, until v3's own builder and tester gate it
ci/v3-hub-units.txt     the units that are gated on Linux only
ci/v3-nightly.sh        the nightly run, with its systemd user service and timer beside it
```

The kit and each unit are packages with a `[workspace]` table of their own. The root
workspace is `crates/*` and does not see them: a change to v2 builds nothing of v3, and
a change to a unit builds one directory. `contracts/README.md` gives a contract's id
and files.

## The rules while v3 is built

1. **One change, one unit:** one directory under `units/`, or the kit, or the
   contracts, or the rest of the repository. `checks change` allows two exceptions.
   - A change to `kit/Cargo.toml` or `kit/Cargo.lock` may also refresh unit lock
     files and touch nothing else.
   - A change under `recipes/` may also update `crates/build/tests/recipes.rs` and
     examples under `contracts/builder/file.builder.recipe.v1.examples/`. Every
     changed path must match the recipe row in `units/checks/one-area.tsv`.
     Contract compatibility rules still apply.
2. **A unit builds against the kit and the contracts of its own tree,** by path. A
   change to the kit or contracts gates the kit and every unit: the kit's own tests
   read `contracts/` too, some of them in its integration tier. After its first task
   the kit's interface only grows, as a contract does.
3. **A lock file of the kit or of a unit takes its third-party packages only at the
   versions that the root `Cargo.lock` names,** from the same source. A package that v2
   does not have needs a change to v2 first.
4. **Contracts come before units and only grow.** One that proves wrong gets a new
   major version beside it; nothing is deployed, so that costs little.
5. **Code is moved, never linked, and not written again without a reason.** A unit
   copies v2's files with their tests, keeps the logic, and changes what its contract
   needs: what it called directly in another crate becomes a message or a command of
   that unit's contract. A rewrite is stated in the task with its reason. A unit's
   README names the v2 commit that it was copied from, so a later fix to v2 can be
   found and carried over.
6. **The gate of a v3 change is two steps of v2's recipe,** `v3` and `v3-hub`, which
   run `ci/v3-gate.sh`, for pull requests only. They run no integration test: the
   nightly and the release do. A unit that runs on the hub host only
   is listed in `ci/v3-hub-units.txt` and gated on Linux by `v3-hub`. Every other unit,
   the kit and the contracts are gated on Linux and macOS by `v3`. A unit's own change
   cannot edit the list: that change would touch two areas.
7. **Nothing of v3 runs in the fleet,** and v3 never uses v2's streams, buckets or
   identities.
8. **What v2 does and a card does not name moves with the code and stays.** v2's
   behaviour is dropped only where a card's "Never" forbids it or a task's "Not
   carried" list names it. A record that a unit keeps for itself is a document under
   its own name, `doc.<unit>.…`, and needs a contract only when another unit reads
   it. Where another unit must read or send something that no card names, the
   contract is added and the pull request lists it for the designer's read. A task's
   "Open" list holds what its reader could not settle from the card: the designer
   answers it on the issue before the unit starts.

`checks change` counts sleeps, polling loops and time-outs in the test code of the units
and the kit (`test-sleeps`, `units/checks/README.md`); the rules of `AGENTS.md` on real
time and real processes in tests hold for v3 by review. v2's counts read `crates/` only, and
`structure`'s count of `FakeGh` and `deployment-literals` leave the three v3
directories out: `checks` takes the second over (`literals`) and the first stays open.

## The rest of the repository

In v3 the unit `repository` (`contracts/README.md`) gates paths outside `units/`, `kit/`
and `contracts/`. The root `recipe.toml` checks test separation, the context layer
`AGENTS.md`, deployment literals and structure. The root `tests.toml` runs the regression
tests of the separation check. The landing rehearsal belongs to the root
`integration.toml`.
The owner's landing settings, `units.repository.paths`, list what it covers, and v3
refuses every other path (hgl-ai#3546, hgl-ai#3591):

| Path | Until v2 is retired | After |
| --- | --- | --- |
| `integration/`, `design/`, `docs/`, `units/README.md`, `README.md`, `AGENTS.md` | in the list | in the list |
| `recipe.toml`, `tests.toml`, `integration.toml` | v2 lands them | added to the list |
| `ci/v3-*` | v2 lands them | the nightly run keeps them (`ci/v3-nightly.sh`): added to the list |
| `.gitignore`, `.gitattributes`, `LICENSE` | v2 lands them | added to the list |
| `.cargo/`, `clippy.toml`, `rust-toolchain.toml` | v2 lands them | **never in the list** |
| the rest, such as `crates/`, `recipes/`, `packaging/`, the root `Cargo.toml` | v2 lands them | they go with v2, or the change that keeps one names its gate |

- **An entry is a prefix** (`file.lander.landing.v1`), also one that names a file:
  `README.md` covers `README.md.old` too. No build reads such a file.
- **The two recipe files.** v3 builds a change by the `recipe.toml` that is on `main`, and
  tests it by the change's own `tests.toml`. So a change repairs a broken `tests.toml` by its
  own gate, but no gate of v3 passes while the `recipe.toml` on `main` is broken. Until v2
  is retired v2 lands both files, and that is the repair. After it the repair is the
  operator's `override merge`, so v2 is not retired before the lander has it
  (hgl-ai#2962). A new `recipe.toml` first runs with the change after it.
- **`ci/v3-*`** stay when v2 goes: the nightly run uses the gate script and its helpers
  (hgl-ai#6719). Their proof, `ci/v3-gate-test.sh`, compiles its fixtures, which v3's tester
  never does. It is v2's nightly step `v3-gate-integration`, and is run by hand after that.
- **`literals`** needs v2's `ci/deployment-literals.tsv`: a change that must edit that list
  is v2's to land. The change that retires v2 first extends the rule of `units/checks` to
  the paths of this list.
- **`structure`** needs v2's `crates/ci` and `ci/structure-baseline.tsv` (hgl-ai#3653). Its
  counts are of `crates/` and go with v2. The change that retires v2 first moves its rule on
  Python, Ruby and Perl files and `scratch-prototypes/` to `units/checks`.

Cargo, Clippy and rustup search the parent directories, so `.cargo/`, `clippy.toml` and
`rust-toolchain.toml` reach the build of every unit, and the gate of `repository` builds no
unit's change. The change that retires v2 removes them, except the toolchain file, for
which it names its gate. What a unit still needs of the others moves into that unit or
`kit/` first.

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
- **Lock files:** rule 3, for each package that the run gates, by
  `hgl-ai-ci v3-locks`. A lock is read as v2's `cargo_gaps` reads one: each entry
  has a name and a version, and one with a `source` must be in the root lock with
  that name, version and source.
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
  in one Cargo target directory. `DIR/result` has the commit, each target with pass or FAIL,
  the failed tests and the minutes. It needs no build service and no hub of the fleet.
  `ci/v3-nightly.service` says how to install it. After a failed night
  `ci/v3-nightly-failed.service` gives the result to a command of the host's settings.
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
  home path or owner login in the three directories). Exit 0 passes; a finding names
  the rule and the file. A refused change runs no other command. hgl-ai#2389 moved the
  two file checks of `crates/ci/src/v3.rs` and v2's `deployment-literals` rule there,
  and hgl-ai#2438 proves from the gate, in fixtures, that each rule rejects its case.

A tool that the run needs and the builder lacks (`cargo`, `nats-server`; for `--hub`
also `forgejo`, `node`, `npm`) fails the run by name.
