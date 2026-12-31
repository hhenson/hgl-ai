# A followed repository

### A followed repository

`followed = true` of a repository in the landing settings (#3109, #3111) says that another
lander lands there. This one has no right on its `main`. The line is read at each look, at
each ask and override, and at both checks of an attempt.

- It only fetches from the forge. It sends no push: no mark, no question to the receiver and
  no staged merge. A land ask and an override (`merge`, `drop`, `set-aside`) are refused.
  [`skip-merge`](ways-out.md#a-merge-event-that-holds-up-the-others) is not.
- Each merge into `main` that `evt.forge.pr` tells of is recorded once as
  `evt.lander.landed` with the mark `followed`. `doc.lander.follow.<repo>` has the place up
  to which that is done. It is saved after the event, whose ID is of the merge.
- `resulting_main` is `main` as it is when the merge is recorded, as Forge can tell of a
  later merge first.
- `units` has each `units/<unit>/` that a step of the merge on `main` touched and that has a
  `unit.toml` at that `main`. The steps are read one by one along the first parents, as the
  builder does for a unit's version: a fast-forward that changes a unit and puts it back
  names it (#4683). A unit that a later step of `main` changed is left out, as the landing of
  that step names it. So is one whose last step an earlier record named, as when Forge told
  first of a later merge: the place has the last version named of each unit. The lock of a
  unit does not count in a step that touches `kit/`, whatever else is in it. If the later step
  was a push without a pull request, no landing names the unit until it changes again. Its
  platforms are the `verdicts` of its row. Without a row they are those of its `unit.toml`,
  and where the repository has `verdicts`, only the ones named there. Set
  one of the two if a `unit.toml` names a platform that has no builder. Of several pull
  requests that came with one merge, the first one recorded names the units, and the others
  have empty `units`.
- `previous_main` is there for a merge commit of the head. After a squash, a rebase or a
  fast-forward it is not known. The units are then those of all that came since the
  newest recorded `main` below the merge, of the last 32, so also where Forge told of a
  later merge first. If there is none, the last commit alone counts, which can name too few
  units: the log says so. That is the first merge recorded, one told of after it that is
  older, and a `main` that was rewritten.
- What another lander let in holds up nothing. A path that is not UTF-8 still shows its
  unit. A unit whose `unit.toml` is a directory, not UTF-8 or invalid is left out, and
  the log names an unreadable or invalid one.
- A merge that git does not show on `main` waits, with those after it, and the health check
  `landing` names it, with the [way past it](ways-out.md#a-merge-event-that-holds-up-the-others).
- **The line is set on a served repository.** Merges count from the first look that finds
  it. Open asks stay, and nothing judges them until the line is out again. A push of this
  lander that is not settled then has to be settled first: take the line out until it is.
- **The line is taken out.** The place is deleted, and the repository is served from the next
  look.
- Settings that cannot be read leave a served repository served, where nothing can land
  without them. Else nothing is done until they can be read.
