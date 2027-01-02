# checks

The repository's own rules, by tool (`design/v3/3-contracts.md`, **checks**). A command
on the kit's command part: `hgl-ai checks change|contracts|units|settings|literals|layers|skills|health`. It
builds no unit and runs in seconds. Its contracts are `contracts/checks/cmd.checks.*.v1`:
a run reads a checkout (`--root DIR`, `--base REV`) or the trees that a request gives,
and prints findings, each of which names the rule and the file; exit 0 passes, 3 is a
finding, 1 a run that could not judge. A finding may be advisory (`unprovided`,
`lock-lag`, `layer-near-cap`): it is reported and does not fail the run, since units land
one at a time and a layer near its cap only calls for a back-test.

`--rule RULE` reports only the findings of that rule, and only they count toward the exit.
Give it more than once for more rules: `hgl-ai checks units --rule recipe --rule tests`.
The inventory and health commands omit it. It is for work on one rule: the last line
names the rules (`units (only recipe): pass`), and the exit says nothing of the others, so
no gate and no caller that selects by the exit passes it. A name that the command does not
have is exit 2, with the list of its rules; an empty one is exit 2 too. With `--request` the
option is refused, as `--root` and `--base` are.

| Command | Rules |
| --- | --- |
| `change` | `one-area`, `unit-name`, `test-sleeps`, `test-time`, `new-copy`, `release-workflow` (removal from the base) |
| `contracts` | `not-json`, `no-example`, `field-removed`, `required-added`, `stricter`, `closed-list`, `open-list`, `level`, `example-changed`, `version-count`, `version-ref`, `version-in-use`, `own-version` |
| `units` | `unit-toml`, `lib-toml`, `library`, `unknown-contract`, `unprovided`, `recipe`, `tests`, `release-list`, `lock-source`, `lock-lag`, `unit-read`, `untyped-read`, `release-workflow`, `script`, `service-setting`, `version-limit`, `reader-behind` |
| `literals` | `deployment-literal`, with the protocol list in `protocol.tsv` and the repository's list in `ci/v3-literals.tsv` |
| `layers` | `layer-head`, `layer-form`, `layer-record`, `layer-line`, `layer-glossary`, `layer-cap`, `layer-near-cap` |
| `skills` | `skill-head`, `skill-size`, `skill-links`, `skill-commands`, `skill-plain`, `skill-keeper`, `skill-mirror` |
| `health` | `git`, `one-area`, `schemas` (`health.v1` diagnostics; `--json` or plain text) |

`hgl-ai checks health [--json]` (and `hgl-ai-checks health [--json]`) reports local unit
readiness without reading a checkout: `git` runs `git --version` for `change`/`contracts`
diffing, `one-area` validates the embedded `one-area.tsv` exception table, and `schemas`
verifies the built-in contract schemas, embedded `protocol.tsv`, and schema comparator
initialize cleanly. `version` is `0.1.0 (<12 digits of the commit>)` where the build was
stamped (`HGL_AI_BUILD_COMMIT`), else the package version alone. Exit 0 passes, 1 reports a
failing check (with its `fix`), and 2 (`Usage`) refuses extra arguments or `--request`.

`closed-list` refuses, inside a major version, a new value in an `enum`, a new branch in a
`oneOf`, and an `enum` or a `const` that goes: a reader with the old schema refuses the new
value. A branch beside one that matches everything only rules out, so it may come. An open
list is a string with a `pattern` whose `description` holds ``Open list: `a`, `b`; a reader
takes any other as "other".`` `open-list` refuses one that is not written so, or that has no
`ok` example with an unknown value (hgl-ai#4095; `contracts/README.md`, "Lists of values").

Such a branch must ask for a property that is new. In a schema that others refer to, one is
new where the schema did not name it before the change, and no caller names it before or
after: beside the reference, or in a choice or reference around it (`src/callers.rs`,
hgl-ai#3095). A caller that has `additionalProperties` there, or that cannot be read, names
every property.

`level` holds the state-level rule (hgl-ai#2445; `design/v3/3-contracts.md`, point 6;
`contracts/README.md`): any top-level `description` containing `Level:` must declare
`Level: the task's.` or `Level: the model's.` (explanatory text after it is allowed).
Against `--base`, dropping an existing `Level:` declaration is refused, and every newly
added task- or worker-state contract (across contract kinds, including schemas that carry
task/worker state fields or `$ref` state targets, or a new major version of a contract that
declared `Level:`) must carry a valid one.

Three rules hold "When a version goes" (`contracts/README.md`) against the base, so what the
base already has passes:
- `own-version` (`contracts`): a new schema has no `$ref` to another version of its own id,
  and an old one gains none. A reference through a third file is not followed.

Two advisory inventories report the debt that those change rules leave in place, with or
without a base: `version-count` names each id with more than one published schema version,
and `version-ref` names every schema that refers to another version of its own id.
- `version-limit` (`units`): a change adds no version of an id while all `unit.toml`
  together name more than two. `version-exceptions.tsv` has the exceptions: an id and
  every version it may stand in, and no other.
- `reader-behind` (`units`): a unit that adds a newer version of an id (whether or not it
  keeps older versions in `provides`) waits until each unit that consumes an older version
  also consumes the new version; dropping a version in favor of a newer one also waits until
  each consumer takes a remaining version. For a request, command or override, which the
  provider accepts, adding a newer version alongside an old one passes until the old version
  is dropped. Whether those readers are installed is Deploy's to ask.

`units` takes its base from `--base REV`, else from the merge base with `origin/main` or
`main`. Where git finds none, as in a shallow clone, it says that it compared no versions and
judges the rest. A base that is named and not found is exit 1.

`unit-toml` holds each `unit.toml` to the schema of `file.unit.v1` that the program was built
with, and its `name` to its directory. A new field of the schema needs no code here.

`lib-toml` holds each `libs/<name>/lib.toml` to the schema of `file.lib.v1` that the program was built with, and checks its reader rules (`name` equals the directory, is no reserved target name and collides with no unit, and `users` lists neither the library itself nor any name twice).
Each library also keeps a `Cargo.toml`, a `Cargo.lock`, a `recipe.toml` and a `tests.toml`, judged by the same `recipe`, `tests`, `lock-source` and `lock-lag` rules as a unit.

`library` holds each `libs/<name>/lib.toml`'s `users` list and the manifests equal (V4, hgl-ai#8458): every listed user exists under `units/` or `libs/` and depends on `libs/<name>` by path in its `Cargo.toml`, every path dependency on a library is listed in that library's `lib.toml`, library `users` form no cycle, `kit` depends on no library, and a library depends by path only on libraries that list it.

`recipe` also enforces the page 5 platform and release-list rules when `recipe.toml` is
valid (`design/v3/5-build-and-change.md`):
- Each platform in a unit's `unit.toml` `platforms`, each platform on which
  `units/release/release.toml` carries that unit, and (for `release`) each package's
  `made_on` platform must have a non-omitted pull-request step in the unit's `recipe.toml`
  for that OS and architecture that reaches a non-no-op command (and, when `src/` or
  `pack.sh` is tracked in the unit, runs `cargo build`/`cargo rustc` without help/version
  flags, or a tracked `.sh`/`.ps1` script under the unit in `cwd = "."` via `sh`/`bash`/
  `pwsh` without shell flags such as `-n` or `-c`, including via terminal `exec`), or be
  recorded in `left_out` (`what = "platform"`).
- When `units/release/release.toml` has `[[release.platform]]` rows, each carried unit's
  `recipe.toml` must cover pull-request, main and release triggers (in one step or split
  across steps) in `cwd = "."` with `target` equal to the release target, not omitted by
  `left_out`, no build-altering `env`, and a `cargo build` (or `cargo rustc`) command
  (preceded only by plain `cargo` commands, with any leading `set` limited to `-e`/`-u`/`-x`
  and `-o errexit`/`nounset`/`pipefail`/`xtrace`) passing `--target` and the exact release
  `options` (allowing only output-formatting flags, preserving the order of repeated
  override flags such as `--config`), or record the target (`what = "target"`) or platform
  (`what = "platform"`) in `left_out`.
- When `units/release/release.toml` has `[[release.package]]` rows,
  `units/release/recipe.toml` must cover pull-request, main and release triggers on
  `made_on` in `cwd = "."` with `package` equal to the package name, not omitted by
  `left_out`, and a reachable `cargo build`/`cargo rustc` (without help/version flags)
  or tracked `.sh`/`.ps1` unit script command via `sh`/`bash`/`pwsh` (including via
  terminal `exec`), or record the package (`what = "package"`) or `made_on` platform
  (`what = "platform"`) in `left_out`.

`release-list` checks `units/release/release.toml` for TOML syntax, required `release`
entries (`version` with `scheme` and `tag`, `trigger` with `kind`), `sync` entries with
`repo`, valid `platform` and `package` rows, and that every unit carried in
`[[release.platform]]` exists under `units/`.

`unit-read` (hgl-ai#4751, hgl-ai#5470) scans each unit's `Cargo.toml`, `build.rs`,
`src/**/*.rs`, `tests/**/*.rs` and `integration/**/*.rs` for path references reaching into another unit's
directory (`include_str!`/`include_bytes!`/`include!`, `#[path = ...]`, Cargo path entries,
direct filesystem calls, anchored path chains, `OpenOptions::new()...open(...)`, and
`Command::new(...)...arg(...)`; ignoring `contracts/`, `kit/`, and comments),
and refuses any cross-unit read not declared in `units/checks/unit-reads.tsv`. It also
refuses rows in `unit-reads.tsv` that are malformed, duplicate, name a nonexistent unit, or
declare a self-read. Update `reads` in `units/lander/src/past.rs` only for a read by the
unit's own gate build or gate tests. A file embedded at compile time counts if the gate compiles
that target. A read that only an integration test does at run time needs no row there.

`untyped-read` is an advisory per-file count of direct production reads from a message
`body` or document `value` as JSON: indexing, JSON accessors and direct
`serde_json::from_value` calls. It ignores tests, comments and strings. It is a migration
inventory, not a judgement that a hand parser is wrong.

`Recipe::parse_integration` expands each unit's `[pack]` target list for both the judge
and the checkout runner. The pack and run steps inherit the gate runner and run in
the unit directory. Neither step may set `env`, `target` or `package`. The normal
plan and its pack must select features statically or through known recipe and step
variables. An unresolved feature selector fails the check.

`recipe` also refuses the recipe of a unit with the feature `integration` where, on a platform
of its `unit.toml` that has an applicable pull-request step, no step of `integration.toml` runs exactly
`cargo clippy --test 'integration*' --all-features --locked -- -D warnings` and fails with it: a lint
error in the integration tests would land (hgl-ai#4320, hgl-ai#4712). Such a step runs in the
unit's directory, has no `target` or `package`, and holds only plain `cargo` commands, joined
by `&&` or on lines of their own, with comment lines and a first line `set -e` allowed. The lint
is on the last line or, after `set -e`, alone on an earlier one. Neither the step nor the recipe
sets `env`, which can turn a lint off. Put anything else in a step of its own. `unit-toml`
refuses such a unit with no platform.

`lock-source` holds a lock file to the root `Cargo.lock` while git tracks one, which is
v2's. Without it a lock takes any registry's package, a Git source is a finding, and
`lock-lag` compares the locks of the kit, the libraries and the units with each other.

`script` refuses a Python, Ruby or Perl file outside `scratch-prototypes/`, a link to that
directory, and its name in what the farm runs: `.github/`, `.forgejo/`, `.cargo/`, `ci/`,
`golive/`, `packaging/`, `tooling/` and each `.sh`. There a link to a directory is refused too,
and a link to a file is judged by that file's text. Links are followed inside the tree alone.

`literals` reads the four v3 directories (`contracts/`, `kit/`, `libs/`, `units/`), where no literal is kept, and what v3 keeps beside
them: the root's files, `.github/`, `ci/`, `design/`, `docs/`, `golive/`,
`integration/`, `packaging/` and `tooling/`. What a file there keeps is a row of
`ci/v3-literals.tsv`: the path, the literal and the reason. A row that nothing needs is
advisory, one for a file that is not read is refused, and a list that git does not track
counts for nothing. Test and example files are not read, but a `test-*` or `test_*` file in
`ci/` is. In `.github/CODEOWNERS` each `@login` is an owner.

`literals` takes the names of repositories in `units/release/release.toml`, the release list,
and in no other file (hgl-ai#4348). Every other literal there is a finding.

A new `oneOf` that only rules out values with a new field passes, where no caller of the
schema can have known that field. That stays open, and the `oneOf` is `stricter`, where there
is a link under `contracts/`, or where a file without the schema suffix that a schema refers
to gains a reference that leads to the changed schema.
Below an existing `oneOf` it passes where nothing that applied to the same object could name
the field before the change.

`one-area.tsv` lists paths that may change together across areas. The table is empty.
Each tab-separated row requires a change to its first entry and permits only paths
in that row. A trailing slash names a directory and all its contents.
A change to `kit/Cargo.toml` or
`kit/Cargo.lock` may refresh the locks of the units and of the tests in `integration/`: each
is a regular file before and after, and
nothing else changes.
A change of a unit or a library may also add or remove its own name in `users` of one or more `libs/<name>/lib.toml` files (regular files before and after, keeping mode, comments and all other text unchanged), and touch nothing else in those libraries (hgl-ai#8559, hgl-ai#8564).
No other change crosses areas, also not one that adds this unit's
manifest.
The pin of a submodule is a path of its area, also where `.gitmodules` says to ignore it.
`unit-name` refuses the directories `kit`, `contracts` and
`repository` under `units/` or `libs/`: those names are targets that are no unit. A change may remove a
directory with a refused name whole.

## Service settings

Run `hgl-ai checks settings [--root DIR]` to print the sorted inventory
(#7598, #7700, #8862). Each tab-separated row gives the unit, name, default,
source, live status, reason and reader. The command also accepts a request
tree. JSON output has a `rows` array of tab-separated lines without the header.

Where `contracts/<unit>/settings.<unit>.v1.schema.json` exists, its declared
defaults produce the unit's `rules` rows, including nested properties and map
or list children as `*`; those rows replace legacy `rules` rows for that unit.
The reader is the settings contract id. Service, repository and constant rows
still come from the readers below. A schema default of null is `none`, an empty
list or map is `empty`, and defaults of several branches are `varies`.

* `yes` means a rules entry. `file` means the reader picks up a file edit on
  refresh or next invocation, but an administrator still controls the file.
  `no` means a startup, installation or build input, or a retired key.
* Service names are relative to the unit table unless the reader has its own
  file or table. `*` stands for a map key or list member. A shared hub table
  uses the kit's two fields. A reader such as `builder/waits:Waits` names
  `units/builder/src/waits.rs` and the type. `@` names a constant key.
  Flattened fields contribute their children directly. A suffix such as
  `[kind=email]` limits a reader's requirements to that tagged alternative.
  Installer `stage` names the staging input and `client` the saved settings.
* Rules paths start at the root of `doc.rules.v2`. Defaults come from
  `rules/src/defaults.json` under `units/` and service fallbacks. `absent` means
  the seed omits the key. `required` applies within the containing row.
  `type default` uses the member defaults. Constant expressions use Rust units.
* `move` names the unit issue for an outstanding policy. The shared contract
  is #7611. `rules` on a service row names its live override. For example,
  `tester.after_failure` overrides the file. Only the builder has a rule for
  `step_poll_ms`. Keep keys, hub bootstrap, receiver checks and grants of
  rights outside the rules writer's control.

`checks units --rule service-setting` uses the same reader walk and validation.
Give each new field or key a reason (`move`, `rights`, `keys`, `hub`, `receiver`,
`retired` or `rules` followed by a colon and an explanation). For example,

```rust
struct Settings {
    /// setting: rights: local filesystem access
    root: PathBuf,
    /// setting: 8 << 30 | no | move: retained source budget #7614
    source_cache_bytes: Option<u64>,
    /// setting: 1024 | no | move: cache seed lookup page #7614
    cxx_history_rows: Option<NonZeroU16>,
}
struct Figures {
    /// setting: 1 | file | move: consecutive event positions saved together #7621
    evidence_batch: usize,
}
```

Use the same doc line on a constant, enum for its tag, or variant for its
content key. A reason alone uses the inferred values. Serde fields start
as `required` or `none` for options. Serde defaults use the named function,
a known type default or `type default`. Field defaults take precedence over
the container's default function. Fields start with live status `no`.
Named descriptors and `Every` and `Count` constructors use `file` and their
default argument where available. Supply runtime fallbacks and refresh
behavior as `default | live | reason`. Use `-` to retain an inferred value.
For a shared kit reader, optionally prepend `unit |`. A reason can contain
pipes, as in `move: read | write mask`.

For calls or a specific use of a shared declaration, put the reader suffix
and full setting path in the module documentation. These take precedence
over declaration notes. For example,

```rust
//! setting Every beat: move: heartbeat interval
//! setting get host: required | no | rights: destination
//! setting Limits backup.max: 9 | file | move: backup limit
```

Each platform declaration needs a reason. If only the defaults differ for
one reader and path, the inventory shows `varies`. For different refresh
behavior, units or reasons, give a common module note covering all platforms.

The [shared file](settings.tsv), unit `settings.tsv` files and
`kit/settings.tsv` supply fallback service metadata during migration.
Each reader and name pair must be unique across files. A note supersedes
the fallback. Deleting a field drops its row and leaves any stale file
entry advisory. Rules, repository and constant rows pass through unchanged.

The check follows typed `settings::load_from` calls with a local record and
literal table, named wait, count and switch descriptors, and literal or constant keys in
`Every::new` and `Count::new`. [Service readers](service-readers.tsv) lists
entry points independently of the settings rows. Register indirect readers
and ambiguous imports there or in the unit's own `service-readers.tsv`.
Give the reader and its table prefix separated by a tab. Use `-` for the
root. Repeat a registration for each prefix. `module:@` covers constant
keys and `get` or `remove` on `table`. Name another variable explicitly,
as in `roles/limits:@tree`. An unresolved record, a manual registration
that matches no key in its module, or an `Every::new` or `Count::new` key that
is no literal and resolves to no constant outside a `module:@` module fails the gate.

Append inline modules with `/` and function scopes with `#`. For example,
`builder/waits#Live#reread:Table` names the local record in `Live::reread`.
Adjacent tags include the content key in the path. Children inherit the
variant suffix on the reader.

Each use of a record contributes its full paths, including nested records
in maps and lists. The check looks in each scope from the inside out.
Local declarations and explicit imports take precedence over glob imports
only on platforms where they apply. Each field or call needs reasons for
the bindings it can reach on its own platforms. A bare key uses lexical bindings.
`Self::KEY` looks up the associated constant.
Each platform's reader needs reasons, even when imports share a name.
The gate uses Cargo manifests to locate crate roots. Child files inherit
platform conditions from module declarations and literal `include!` calls.
If multiple parents include a file, their platforms are combined.
Test-only modules are excluded. Rename colliding function-local readers
if two blocks use the same name. Review type aliases, dynamic keys,
effective defaults, refresh behavior and reasons separately.

## Context layers

`hgl-ai checks layers [--root DIR] [--rule RULE]... FILE...` checks each named context layer file whole
(`design/v3/2-architecture.md`, "The file of a layer"), whether or not the change touches
it. It reads only the named files and never reads the hub; for a repository path named as
a record it checks only that the path exists. It prints each layer's token count and cap
on every run, including a passing one (1 token = 4 bytes of the whole file, rounded up).

- `layer-head`: line 1 must be `<!-- hgl-ai:layer LAYER; cap N; keeper ROLE -->` (`core`,
  `project REPO` or `role ROLE`; `N > 0`; a role name), no two files in a run may name the
  same layer, and every named file must exist.
- `layer-form`: after line 1, only headings, single-line `- ` list items and blank lines
  are allowed; paragraphs, tables, code blocks, continued or indented items and Windows
  line ends (`CRLF`) are refused.
- `layer-record`: every item outside `## Glossary` must end with one or more comma-divided
  records in brackets (`[WRK-12, hgl-ai#305, docs/roles.md]`): a rule id, an issue
  (`REPO#N`) or an existing repository path.
- `layer-line`: an item's text without its record must be at most 400 Unicode characters.
- `layer-glossary`: under `## Glossary`, each item is `Term: meaning` with no record in
  brackets, and no term may appear twice in any letter case.
- `layer-cap`: refuses a file whose token count exceeds its cap.
- `layer-near-cap` (advisory): reported without failing the run when a file is at or under
  its cap and over three quarters of it (where the back-test is due).

A repository that holds one or more context layers checks them in a step of its recipe
(do not name the step `checks-*`, which the builder reserves for its built-in steps on the
main repository, and leave `paths` unset so the files are checked on every change):

```toml
[[step]]
name = "layers"
run = "hgl-ai checks layers --root . context/core.md context/roles/reviewer.md"
needs = ["tool:hgl-ai"]
time = "2m"
```

The builder host needs `tool:hgl-ai` on its `PATH` (the installed `cli` front with the
`checks` unit beside it in the host's command tree; the builder's built-in `HGL_AI_CHECKS`
variable is set for its own built-in steps only, not for other repositories). Passing
`--root .` checks the checkout directly without needing `tool:git`; omit `--root` only
when `"tool:git"` is also listed in `needs`.

## Skills

Run `hgl-ai checks skills` to check each `.agents/skills/NAME/SKILL.md` and any
entries in `.claude/skills/`. It accepts `--root DIR`, repeatable `--rule RULE`,
and a JSON request with a `tree` of file texts. In a request, a mirror entry's
text is its symbolic link target.

| Rule | Requirement |
| --- | --- |
| `skill-head` | YAML front matter with the folder's name and a description of at most 1,024 characters |
| `skill-size` | At most 120 lines by default, including front matter |
| `skill-links` | Local Markdown destinations and named scripts resolve in the tree |
| `skill-commands` | Command groups come from the `commands` arrays of unit manifests |
| `skill-plain` | Deployment hosts, addresses, home paths and accounts use the deployment-literals scanner and its protocol list |
| `skill-keeper` | A Markdown heading named “Kept true by” |
| `skill-mirror` | Each Claude entry is a symbolic link to the corresponding agent skill directory |

Markdown destinations are relative to the skill unless they begin with `/`,
which means the repository root. Bare script names can also resolve from the
root. To change the line limit or provide command groups in a repository whose
commands are defined elsewhere, put either or both keys in its root
`skills.toml`.

```toml
max_lines = 120
commands = ["checks", "build"]
```

## Waits in tests

`test-sleeps` (hgl-ai#3250, hgl-ai#1941): the test code of a unit, of a library or of the kit, in every
tier, gains no sleep, polling loop, time-out or interval timer. v2 counts `crates/` and keeps a baseline
file; here the base of the change is the baseline, so there is no file to keep. The counts
are of one target, so a test may move between its files; a new file or unit starts at
none, also where its tests are copied from v2. A rise is a finding on each file that rose.

A time-out that only guards a hang around an event wait may stay (`docs/roles.md`). A new
one is marked for the reviewer, `// test-sleeps: exception: <why>` on its line or above
it, and is not counted. The same mark leaves out any other counted line.

A timer is a call of `interval` or `interval_at`, also by a renamed import; a method or a
type's own function of that name is not one. A loop that checks `SystemTime::now()` is a
polling loop, as with `Instant::now()` (hgl-ai#5350).

`test-time` (hgl-ai#5409, hgl-ai#2389, hgl-ai#1941): the unit-tier test code of a unit, of a library or
of the kit gains no wall-clock read (`std::time::Instant::now()`, `SystemTime::now()`),
child process spawn (`Command::new(`) or real hub start (`TestHub::start`/`try_start`,
`HubOptions` `.start`/`try_start`, `LaidOut::start`/`try_start`), also through grouped or
renamed imports. Like `test-sleeps`, counts are compared per target against `--base` with
no baseline file. Integration-tier test code — items or files gated by `#[cfg(...)]` or
`#![cfg(...)]` predicates (such as `feature = "integration"` or `"integration-tests"`) that
are not active under the package's default features in `Cargo.toml`, and `[[test]]` targets
whose `required-features` are not enabled by default — is excluded. Paused Tokio time
(`tokio::time::Instant::now()`) is allowed. An approved exception is marked
`// test-time: exception: <why>` on its line or above it, and is not counted.

Clippy's `disallowed_methods` does not replace these rules (hgl-ai#8284). It has no setting for
test code alone: in `fn run() { sleep(d) }` beside `#[test] fn t() { sleep(d) }` it reports both
or, with an `allow` on the crate, neither. With a level on each test module, a new module without
one passes unnamed, as does a test under an `allow`. Nor does it see code of another platform, a
`sleep` in a shell script, a loop that polls a path or a flag, or whether Tokio's time is paused.

## New copies

`new-copy` (hgl-ai#7238, hgl-ai#5724): a change adds no run of 10 lines or more that stands
elsewhere in the tree, or twice in the change. It reads Rust alone: a copy in a script or in
another language is not told (hgl-ai#7251). Each run says so, also one that passes: a line of
the text, and `"reads": {"new-copy": ["rust"]}` in the JSON. Blank lines, comments, `use`
lines, attributes, lone brackets and spacing outside a string literal do not count. The
finding names both places and the functions there. Not reported are

- old copies, also where a change edits two of them alike and gives them fewer than 10 lines
  more;
- moved code: all of the run comes from runs of 10 lines or more that the change takes away,
  each old line once.

Every new copy of 10 lines or more fails, wherever the two places are (hgl-ai#8458).

A copy that has to stay is marked `// new-copy: exception: <why>` on its first line or above
it, or above the function that it starts in. The mark holds for one source: a copy of another
one that starts further down has its own. Code that goes from a unit to the kit is such a copy
until the unit's own change removes it: name that issue as the reason.

## The native selection

The builder and the lander take what to run from `checks change --json --base REV`: the
exit and `areas`, a top-level field of the printed JSON, together (hgl-ai#2656). `areas`
holds every area of the diff, a rename by both its paths and a deletion by its old one.

| Exit | `areas` | Run |
| --- | --- | --- |
| 0 | one of `kit`, `contracts`, a served `units/<unit>` or a served `libs/<lib>` | that target; a library gates its users transitively once hgl-ai#8459 has landed |
| 0 | a served `units/<unit>` or `libs/<lib>` and one or more served `libs/<provider>` (own-name edit in `lib.toml`) | the user and each touched library, following each library's users transitively (hgl-ai#8559, hgl-ai#8564, hgl-ai#8459) |
| 0 | `kit` and one or more served `units/<unit>` | `kit`: its dependencies with those units' locks |
| 0 | none, any with `other`, or a unit or library that is not served | nothing |
| 1, 3 or another | whatever it holds | nothing |

- *Served* is the caller's own policy, read from trusted main. A unit that the change
  removes, or that has no plan there, is not served. A unit or platform that a request
  names must agree with the selection and never makes one.
- Judge a checkout whose `HEAD` is one commit that the caller made: the exact tree, on the
  exact base, with `--base` that base. For Ready it is the head's tree on its merge base
  with main, for the gate the merge tree on main. The head's own commits may claim a batch
  (below), which may also give `kit` with units. One commit of the caller's claims none.
- A base that git cannot resolve is exit 1. Only a run of `change` with no `--base` looks for
  `origin/main` and then `main`, so a native caller always gives one.

## Batches

A batch may cross areas where each member alone keeps `one-area` (`src/batch.rs`), and
each member must keep it and `unit-name` even where their sum does. Its commits prove
it: from the tip to the base each one is a merge whose subject is `Batch: merge #PR at
HEAD` or `Batch ID: merge #PR`, and holds what git's own merge of its parents holds. A
member that git does not merge cleanly is refused and must be rebased: no batch lands
with a resolved conflict. A change with one such merge that is not proved is refused,
whatever it touches. A member is judged by its pull request's own diff and by what it
changes once merged onto the base. What the base holds already is not the member's, also
where its branch has several merge bases, as one stacked on a pull request that has
landed since. An earlier member is its base only where its head holds that member's. The
check does not ask the forge whether a merged head is that pull request's: the batch
review does.

Each rule has an `ok` example in its contract that it passes or refuses, as a whole
fixture. `ci/v3-gate.sh` runs the four commands, and `integration/gate.rs` proves from the
gate (hgl-ai#2438) that each compatibility rule and the literals rule rejects its case
and that a clean control passes.

In gate and Ready builds, the checks unit's compile step runs those four commands
and `checks skills` with its freshly built binary over the checkout before packing it. A candidate
rule can therefore fail its own gate on a file already in another unit. The change
and contract comparisons use the prepared base the builder supplies for the proof.

Copied, not linked, from v2 at `96f595fd1f04a002f9e6fa3b825232375ef8ba10` (the same
files at `98ba2a9c4`, the newest commit that touches them), as the "Source in v2" table
of hgl-ai#2389 gives it; each module's doc names its source. Nothing here links a crate
of `crates/`.

Not carried: `crates/ci/src/workspace.rs` and its census, the role image tooling, and the
crate group counts and every baseline with its count check.

`cargo test` runs the unit tier and the contract examples. The normal
`tests.toml` runs `tests/hgl_ai_checks` and `tests/contracts` from the pack.
`sh ci/v3-gate.sh --integration checks` selects `integration.toml` for the five
Git fixtures and the gate script. `src/tiers.rs` checks the separation.

### Windows CLI

With Git for Windows and x64 MSVC Rust, run from `units/checks` on NTFS.
The Git fixtures use temporary repositories. The gate script fixture is Unix-only.

```powershell
cargo build --locked --release --bin hgl-ai-checks
cargo test --locked
cargo test --locked --no-fail-fast --features integration --test 'integration_git_*'
```

The program is `hgl-ai-checks.exe`. Give `--root` a native path and name files
within it with Git separators (`/`). This is a standalone build. The fleet
recipe and platform list still cover Linux and macOS.
