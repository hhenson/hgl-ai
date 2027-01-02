# Main tested in full

The page shows for each repository the latest commit of main that a full run passed, and how many landings came after it.
It stands on `#health`, and in a line under "Builds and tests" on the first screen.
`src/mains.rs` finds it (hgl-ai#7985).

- A full run is a batch: the `doc.builder.build.v5` records with one `batch`, each with the `doc.tester.run.v3` that it reserved.
- The `matrix` in the request of each build names every build that the batch should hold, by unit, platform and ID (hgl-ai#8012).
  A batch counts once each of these has its record and passed, and so did the test run of each.
  A platform without an applicable test (`skipped`) holds nothing up, but a batch of such alone proves nothing.
  The page names only the platforms on which a test of the unit passed.
- A record that is not as its contract has it, a build whose request is not the one that it answers, a run whose event is not from the builder that it names or that took another handoff than its build's, or a second commit in a batch keeps the batch from counting.
- A build of the `matrix` without a record, as after a refused request, is named as missing, and the batch is not complete.
  A build that the `matrix` does not name stands in for none.
  Where a record has no `matrix`, or two differ, nobody knows what the batch should hold, and it never counts.
- A run that passed counts only with the steps of the plan that its build handed over: the same names in the same order, each planned one passed and each other one skipped for the plan's reason.
- A failure counts at once, also in a batch that is not complete.
- Each unit has its own latest commit, and only a test of that unit that passed moves it.
  So a later batch of one unit does not speak for the others. The first screen names every such commit with its units.
- Which commit is newer is taken from what the records say, never from the order of the events: the lander can tell late of an older merge.
  A landing follows its `previous_main` and its `resulting_main` is no older than it (`src/landings.rs`).
  The `main_head` of a build is no older than its `head`.
  Two tips that builders saw have no order by that, since the times in a request are by the sender's clock.
- Where that does not settle which of two commits is newer, both are shown and the page says so.
  Of each unit that is at most three, first those with a known place and then the last tested. The others are named in a fold on `#health`, each with the units that it was left out for, also where it has a row for another unit. The first screen has their number for each unit.
  A tested commit has no place by the landings once the events that name it are gone (hgl-ai#8050).
- Landings are the `evt.lander.landed` events. At its start the console reads those that the hub still has, and then only the new ones, at each `hub_check_seconds`.
  At each check it also lets go of those whose events the hub has dropped from the start of the stream (hgl-ai#8064).
  So events that expire change the counts of a running console as those of a new one, and what it keeps is bounded by the hub's `max_age`.
  One landing is a repository, a pull request and a merge: several can share a merge.
- The count is of those known to come after the commit. It is "at least" so many where another can have: one whose order is open, a later commit that no landing told of made, or an event that cannot be read.
  A push without a pull request, or a merge by hand without `previous_main`, leaves the order to older landings open.
  The hub drops an event after its `max_age`. From then on the counts are all "at least": no record says that a missing landing was not a later one.
  An event that somebody deletes from the middle of the stream is found missing by each console that has not yet read past its place. One that has keeps what it read, so the two can count differently until the start of the stream has passed that place.
  Where no landing has a known order to the commit, the number is "not known".
- A newest batch that did not pass is named beside it, with what failed and what is missing.
  The end of an ID is a hash, so of batches whose newest builds are of one second none is known to be the last. Where one of them did not pass, all are named.
