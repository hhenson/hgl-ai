# Main tested in full

The page shows for each repository the latest commit of main that a full run passed, and how many landings came after it.
It stands on `#health`, and in a line under "Builds and tests" on the first screen.
`src/mains.rs` finds it (hgl-ai#7985).

- A full run is a batch: the `doc.builder.build.v5` records with one `batch`, each with the `doc.tester.run.v3` that it reserved.
- A batch counts once each of its builds passed and so did the test run of each.
  A platform without an applicable test (`skipped`) holds nothing up, but a batch of such alone proves nothing.
- A record that is not as its contract has it, a run that took another handoff than its build's, or a second commit in a batch keeps the batch from counting.
- No record lists the platforms that a batch should have, and a refused request leaves none.
  So the page names the units and platforms that the batch did hold.
- Each unit has its own latest commit, and only a test of that unit that passed moves it.
  So a later batch of one unit does not speak for the others. The first screen names every such commit with its units.
- Which commit is newer is taken from what the records say, never from the order of the events: the lander can tell late of an older merge.
  A landing follows its `previous_main` and its `resulting_main` is no older than it (`src/landings.rs`).
  The `main_head` of a build is no older than its `head`, nor than one that was seen for a request that had ended before this one was sent.
- Where that does not settle which of two commits is newer, both are shown and the page says so.
- Landings are the `evt.lander.landed` events that the hub still has, read by place, and the new ones at each `hub_check_seconds`.
  One landing is a repository, a pull request and a merge: several can share a merge.
- The count is of those known to come after the commit. It is "at least" so many where another can have: one whose order is open, a later commit that no landing told of made, or an event that cannot be read.
  A push without a pull request, or a merge by hand without `previous_main`, leaves the order to older landings open.
  Where none is known to come after it and one can have, or no landing has a known order to it, the number is "not known".
- A newest batch that did not pass is named beside it, with what failed.
