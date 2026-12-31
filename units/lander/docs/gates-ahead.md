# Gates ahead and wide landings

### Gates ahead

Several asks have their gates at once (#4751, `src/past.rs`). A longer stack can land
before its shorter gates finish (#6734). The lander checks the members again and moves
main once to the proved tree, with a merge for each member in order. On confirmation it
stops the shorter gates and their automatic release tests.

- **The result of a gate on an earlier `main` counts** on the `main` of now if the earlier one
  is its ancestor, head, visit, unit and platform are the same, and each path that differs
  is known to be no input. The paths are those between the two `main`s, and those between
  the merges of the head with each. The merge with the earlier one is made again, and has to be the
  `tree` that the build states.
- **No input of a unit** are `design/`, `docs/` and `units/<other>/`, but not
  `units/checks/` and not a unit that `reads` in `src/past.rs` names for this one:
  `rules`, `release`, `deploy` and `seat-agy` for `install`, and `builder` for `tester`.
  `units/checks/unit-reads.tsv` has more rows, as it also counts the tests behind the feature
  `integration`, which no gate builds or runs (#5517). A new row there needs one in `reads` only
  if the gate's own build or tests read that unit. The rows of `install` and `tester` are kept to
  be on the safe side: only tests outside the gate read those units now.
  A gate of `units/checks` itself runs the changed checks over the whole tree, so each path is
  an input of it (#6035): it counts on a later `main` only if no path differs.
  Any other path, such as `kit/`, `contracts/`, the root's files, `.cargo/` or `ci/`,
  can be one, so the gate no longer counts.
  So can `units/builder/plans/<repo>/<unit>/`, the plan that the builder holds a first unit to.
- An earlier `main` that cannot be compared does not count either.
- `repository`, `kit`, `contracts` and `release` need a gate on the exact `main`.
- It is worked out at each look and at both checks of an attempt. Line 5 names the earlier
  `main`, and so do the `proofs` in `doc.lander.dispatch`.
- **One still under way** is waited for in the same way. `gates` in `doc.lander.dispatch` has
  the `main` of each (saved before its request leaves, or once a builder accepts a fresh
  wide gate), so a restart repeats none after `main` moved. Once that `main` no longer counts,
  the gate is asked for on the one of now, whatever the earlier one answers.
- **They land in queue order**, but for a [late one](gate.md#a-gate-on-top-of-those-ahead) and for an
  independent one (#4843). While an ask waits for its gate, a later one with every verdict lands
  if neither [depends on](gate.md#a-gate-on-top-of-those-ahead) the other. So `usage` passes
  `install`, and `rules` and `checks` do not. `repository`, `kit`, `contracts` and
  `release` pass nothing that waits, and nothing passes them.
- **That holds for each ask ahead that waits**: for its gate, for a place, for those that its
  gate is to stand on, or with its pass until it has landed, whatever stops its attempt. So a
  landing makes no gate ahead void, and nobody is passed over without end. One that may not pass
  waits, and line 1 names the first pull request that holds it up. A gate that is still to be asked for is asked for before
  anything lands past it.
- An ask that lacks other evidence, or whose gate cannot be planned or is not taken by the
  builder, holds up no other, wherever it is in the queue. One that is not taken has no place in
  `gates_ahead` and is asked for again after `retry_seconds` all the same. That holds too where
  one platform is not taken and no work runs on another. So more than the figure
  can be under way for a time once a builder is back. A gate runs once the builder has its
  record: a lost reply or a lower `gates_ahead` costs it no place.
  An ask that waits for one late platform keeps its order while work runs on another (#5795).
- **Which asks:** those that lack only their gate, in queue order. One with its pass takes no
  place.

### Wide landings

A landing whose gate is `kit` or `contracts` voids every other gate, and nothing passes one
whose gate is under way. Two live settings under `[lander.wide]` hold new wide gates to quiet
hours and bound how many run at once (#5659). They apply where `kit` or `contracts` is the
chosen gate (not in a `repository`-only repository, which has no separate units):

- `wide.at_once` (default `1`): how many wide asks may have a gate or land at once. With `0`,
  no new wide gate starts while any already begun may finish.
- `wide.hours` (default `"00:00-24:00"`): UTC hours `HH:MM-HH:MM` when new wide gates may
  begin. It may wrap midnight (for example `"21:00-03:00"`), and `end` may be `24:00`.
- An ask outside them waits without a gate and holds up nobody: it takes no place in
  `gates_ahead`, nothing is stacked on it, and later asks land past it. Line 5 is `missing`
  and says until when (the next opening time in UTC, the wide pull requests ahead of it, or
  that `wide.at_once` is `0`). Admission is rechecked against live settings and the clock right
  before saving and sending fresh wide gate requests.
- One whose gate has already begun on the current `main` (work running or a proof passed) may
  finish, retry untaken platforms, and land even after `wide.hours` ends or `wide.at_once`
  falls. `override merge` is unaffected.
