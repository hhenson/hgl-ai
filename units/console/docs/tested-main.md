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
- The latest is by the place on main. Each unit has its own, so a later batch of one unit does not speak for the others.
- Landings are the `evt.lander.landed` events that the hub still has, read by place, and the new ones at each `hub_check_seconds`.
  Where the events do not name the commit the page says that the number is not known, and "at least" where an event after it cannot be read.
- A newest batch that did not pass is named beside it, with what failed.
