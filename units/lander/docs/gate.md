# Which gate, what is proved

### Which gate

`units` of the repository in the landing settings chooses the gate of each path. A
change cannot choose its own. The rows are read again at each check of an attempt.

| The rows | A path | Its gate |
| --- | --- | --- |
| only `repository` | any | `repository` |
| units, with or without `repository` | `units/<unit>/…` | that unit |
| the same | `libs/<name>/…` | that library |
| the same | a unit or library with `libs/<other>/lib.toml` (adding or removing its own name in `users` alone) | that unit or library |
| the same, with a row `kit` or `contracts` | `kit/…`, `contracts/…` | that target |
| the same, without it | `kit/…`, `contracts/…` | refused: `no gate yet for kit/` |
| a row `kit` | `kit/Cargo.toml` or `kit/Cargo.lock` with `units/*/Cargo.lock`, nothing else | `kit` |
| the same | any other that the row `repository` covers | `repository` |
| the same | any other | refused: `no gate covers PATH` |

- The row covers the prefixes in its `paths`, or every path if it has no `paths`. That
  also holds where it is the only row. An empty prefix makes the file invalid. An entry
  that names a file is a prefix too: `README.md` covers `README.md.old`.
- A path of `units/repository/`, `units/kit/` or `units/contracts/` is refused: the names
  are reserved (`contracts/README.md`). A change of two targets is refused.
- So is a change of `recipes/` with recipe examples under `contracts/`, which
  `units/checks/one-area.tsv` lets go together and the builder takes as `repository`. The
  coordinator asks for no landing of it either. v2 lands it until it is retired.
- **Settings that do not fit** end no ask. Line 1 `fails` and names the setting, and the
  ask goes on once the owner has set it. That is a repository with no row, and one with
  only `repository` whose `main` or merge has a `units/*/unit.toml`.
- The gate of `repository` can leave out steps ([below](review.md#a-step-left-out)).
- The unit `repository` has its `tests.toml` at the root. The status names it.
- `evt.lander.landed` has empty `units` for `repository`, `kit`, `contracts` and shared libraries, also
  where the kit's change refreshed locks of units: nothing is deployed from them.

### What is proved

`src/required.rs` works the set out from the staged main and merge, the owner's rows and
the installed `checks`, at each look and at both checks of an attempt (#2656, #2695).
No ask, label or result adds to it or takes from it.

| The change | Its targets | Also needed |
| --- | --- | --- |
| a unit, or `repository` | that one | |
| a library (`libs/<name>/`) | that library and its users in `lib.toml`, following listed libraries to the end | |
| a unit or library updating its own name in `libs/<other>/lib.toml` | both and the users of each library to the end | |
| `kit`, also with locks of units | `kit` and every unit | `lander.checks` |
| `contracts` | `contracts` | `lander.checks`, and [the designer's read](review.md#the-designers-read) |
| any that touches `read_paths` | as above | the designer's read too |

- **Platforms** are the `verdicts` of each target's own row, and a row that is too short
  lets nothing land. `kit` and `contracts` need `linux-x86_64` and `macos-arm64`. A unit
  needs each platform that the repository's own `verdicts` name and its `unit.toml` too,
  on main or in the merge: a change drops none, and one that it adds counts at once. If
  one is lacking, line 1 `fails` with the row and the platform, and the ask waits. A row
  with `left_out` is refused, as before.
- **Inventory**, for `kit`: each unit has `unit.toml`, `recipe.toml` and `tests.toml`.
  Every unit in the tree needs a row.
  A row for an absent unit or library is allowed and adds no target.
  If a unit has no row or one of these files is missing, line 1 `fails` with the unit's name, no build is asked for and the ask waits.
  A change that adds or removes a unit or one of these files beside the kit ends the ask, with the unit's name.
- **The release unit**, changed itself or as a unit of the kit's gate, has an ordinary gate
  while no `[[release.platform]]` row of `units/release/release.toml` in the staged merge
  names units. With one, line 1 is `missing` with `no packed inputs for the release unit`
  (#4358). If the file is missing or unreadable, line 1 `fails` and says so. No build is
  asked for then, and the ask waits.
- **`checks change`** gets the changed paths of the merge, a rename by both names, as the
  builder sends them. Its areas have to be those that the lander sees. A refusal ends the
  ask. No answer, or another one, leaves line 1 `missing`. Where `lander.checks` is set it
  judges each change of a repository with units.
- **A file over 1 MiB** is not read: a `unit.toml`, `tests.toml` or `release.toml`. Line 1
  `fails` with its path and size, no build is asked for and the ask waits. In a merge by hand such
  a `unit.toml` leaves its unit unrecorded, with a warning in the log.
- **Git output that grows with a change** is bounded too: 4 MiB for the hygiene diff,
  1 MiB for commit messages, path lists and commit lists, 4 MiB for the `units/` tree
  inventory, and 8 MiB for a batch of files read together. Past any of these limits, line 1
  `fails` with the reason, no build is asked for and the ask waits. `override merge` gets
  past them, up to the 64 MiB safety cap on any single Git command's stdout (such as the
  path list read when recording touched units).
- **The tests** of `kit` and `contracts` are the reviewed plan on main,
  `units/builder/plans/<repo>/<target>/tests.toml`. A unit's are its own in the merge.
- **One request** goes out for each target on each platform, and each has its own build and
  verdict. Line 5 gives the count and the missing ones, as many as fit in 512 characters.
  A failed one ends the ask. If work was refused without being run,
  line 5 includes its build or test run ID when known.
- The attempt in `doc.lander.dispatch` keeps all `proofs`: target, platform, both EVT
  places and the revision of each work record. The landed event has none of them.
- **A passing stack** proves its final tree for every member whose entire gate it covers.
  Each member still needs its own head review, sign-off and other evidence. A hold or a
  set-aside on any member prevents the stack landing.

### A gate on top of those ahead

With `figures.stack_ahead` above 0, a change that depends on asks ahead of it is gated on the
`main` that it is to land on (#4864, `src/stack.rs`). With 0, the default, each gate is on `main`
alone, and of two asks for one unit the landing of the first asks for the gate of the second
again. **Raise it only once each builder host has a `tree` with #4867**: an older one refuses
such a base, and the gate is not run.

- **One change depends on another** if the landing of that would void its gate, by [the rule above](gates-ahead.md#gates-ahead)
  (`voided_by` in `src/past.rs`, the one test of it).
- **The base** is the `main` of now with those under the ask merged in the order of landing: the
  ones that it depends on, and the ones that these do. Only an ask that has its pass or lacks
  its gate alone counts, and none whose request the builder does not take. The build, the `tests.toml`
  and the platforms are those of the merge with the base. All else is judged on `main`.
- **A gate is kept** while its base differs from the one of now in no input. So a pass counts once
  those under it have landed, also as other merges or with other units in between. If one
  leaves, only the gates on top of it are asked for again. A pass that counts on `main`
  already lets the ask land. While an ask before it [holds it up](gates-ahead.md#gates-ahead) it is gated on
  top meanwhile.
- **A pass on top** can land the stack together when every platform passed on the exact
  staged base rebuilt from current main and the same ordered requests. The gate must cover
  every member's unit and platforms. A pass carried from another base cannot do this.
  The receiver checks all members in one v2 attempt. If the stack cannot land together,
  the ordinary queue and gate rules still apply.
- **A failure waits until its base counts on `main`.** A failure can be the fault of one
  below: the ask waits, line 5 says so, and no later ask is stacked on it. It ends the ask once
  those below have landed. The same goes for "not run". A failure on `main` alone ends no ask
  while one before it holds it up: it is gated on top then.
- **A late ask goes on top.** If one that depends on it has an older gate that still counts, it
  lands after that one, whatever its place in the queue. After a restart the lander reads from Git what each ask
  changes before it orders them.
- **A conflict with one below** ends nothing. Line 5 names that one, and the ask waits without a place.
- **Past the figure** an ask waits without a place too, and line 5 says so. If the figure falls,
  what is under way goes on, and nothing more is asked for past it.
- **Not stacked** are `repository`, `kit`, `contracts` and `release`, and any ask above a change
  of `units/checks`, as the builder judges by the landed one. They
  are gated on `main` alone. Another ask can stand on a change of `repository`.
- **The forge keeps the base** as `refs/landing/ahead/<commit>`, which is no branch and never moves.
  It is pushed first, then saved in `gates`, then the request leaves. It is deleted once no gate names
  it. A deletion that fails is tried again at the next look. No request leaves before the forge
  has its base: one that the forge lost is pushed again first.
- **A fence** keeps an earlier holder of the lease from deleting a base: `refs/landing/ahead-fence`
  on the forge moves under each new lease before a base is used, and with each deletion in one
  atomic push. A drop takes a new lease too: requests on a base then wait for the next look. The mark cannot do this, as the receiver takes no other ref with it.
- **A limit:** `from_build` cannot replay a gate on such a base before the base is on `main`.
