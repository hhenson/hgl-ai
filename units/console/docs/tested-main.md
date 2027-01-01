# Main tested in full

The page shows for each repository the latest commit of main that a full run passed, and how many landings came after it.
It stands on `#health`, and in a line under "Builds and tests" on the first screen.
`src/mains.rs` finds it (hgl-ai#7985).

- A full run is a batch: the `doc.builder.build.v5` records with one `batch`, each with the `doc.tester.run.v3` that it reserved.
- The `matrix` in the request of each build names every build that the batch should hold, by unit, platform and ID (hgl-ai#8012).
  A batch counts once each of these has its record and passed, and so did the test run of each.
  A platform without an applicable test (`skipped`) holds nothing up, but a batch of such alone proves nothing.
- A record that is not as its contract has it, a run that took another handoff than its build's, or a second commit in a batch keeps the batch from counting.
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
  A tested commit has no place by the landings once the events that name it are gone before the console read them (hgl-ai#8050).
- Landings are the `evt.lander.landed` events. At its start the console reads those that the hub still has, and then only the new ones, at each `hub_check_seconds`.
  It keeps what it read until it starts again or the stream is made again.
  One landing is a repository, a pull request and a merge: several can share a merge.
- The count is of those known to come after the commit. It is "at least" so many where another can have: one whose order is open, a later commit that no landing told of made, or an event that cannot be read.
  A push without a pull request, or a merge by hand without `previous_main`, leaves the order to older landings open.
  The hub drops an event after its `max_age`. A console that starts after that finds the gap, and its counts are all "at least": no record says that a missing landing was not a later one.
  One that read the event before it was dropped sees no gap and can still show an exact count. So two consoles can show the same commit differently (hgl-ai#8064).
  Where no landing has a known order to the commit, the number is "not known".
- A newest batch that did not pass is named beside it, with what failed and what is missing.
  The end of an ID is a hash, so of batches whose newest builds are of one second none is known to be the last. Where one of them did not pass, all are named.
