##### A red train

One search for a repository with units (#6557) and one without (#6624), which is one unit that
each member touches. Which unit, step or file failed names nobody. The builder adds checks of
the whole checkout to each unit's gate, and a unit such as `checks` reads all others. So a
member goes back only when the stack that ends with it failed and the one right below it, on
the same `main`, passed. For the first member that is its own build.

- **The search** halves what is left. A probe builds the failed unit on the failed platform
  alone, and first at the tips of members that have it as a target. The builder refuses a
  unit that no change at the tip touches. At such a tip the probe is the whole gate of that
  stack.
- **One member goes back for each search**, with `build_failed`: the failed step, what the
  record of the build or test says of it, and the earlier changes, with which alone the same
  passes. If the fault takes two changes together, it is the later one.
- **A member that leaves ends the search** (#7313), by a drop, a new head, a hold or another
  line that fails. The probe is stopped, and neither its end nor the builder's reply is
  waited for: the rest gets its gate in the same round. Where nobody is left the search ends
  too. A line that is only missing can be back at the next look, so that waits for the
  probe. The probe is kept where it is also the next step of the rest: all members up to the
  red tip are still there and the search goes on, or the probe's own stack is all that is
  left and its build counts for the whole gate. A member that joins changes no search, and a
  gate that is no search is still waited for.
- **Nothing lands from a probe alone.** What is left needs the proof of each unit and platform
  of its whole gate, at its own tip. A kept probe of that same tip is the proof for the unit
  and platform that it built, and the others are asked for. The same tree at another commit
  is none, as Forge takes only a gate of the exact tip.
- **Once for each Ready.** `doc.lander.aside.<repo>.<pr>.<visit digest>` follows from the
  decision in the dispatch document, which the lease fences. It is written before the refusal
  is stated, with the place in EVT, also where that ask is dropped before. A later one is
  never replaced by an earlier one. A new ask at that head is refused again with the same
  words, on any `main`, without a build. A Ready at that head after that place, of the author
  or of a topic of the same task, allows one more try. So does the operator's
  `hgl-ai coordinator override step REPO#N land`, but the coordinator still refuses that
  after a failed gate (#6651). The same event once more in EVT is no new one. A new push
  needs neither. `override merge` lands it past the gate.
- **Not run is no failure.** That pair alone is asked for again after
  `figures.retry_seconds`, at the same tip, and nobody goes back. Tests that a role asked for
  itself on the same build do not count. If the builder's record names a build as the gate's
  own, that counts, whatever the reply said.
- **In doubt the train stops.** A request that is itself at fault (`invalid-request`, or
  refused twice by the builder) is not repeated, and evidence that disagrees sends nobody
  back, also where another pair failed. Line 5 and the health check `landing` name it until a
  member is dropped.
- **`figures.red_builds`** bounds the extra builds on one `main`: probes, and repeats from the
  first on.
  The first gate of what is left after a refusal or a drop is not extra, whatever its size: none of its builds has passed for that tip (#7960).
  The same members once more are a repeat, also where one only waits, as it conflicts with what was left.
  A member that goes back without a probe counts as one: a gate of one member, or a [compile ahead](trains-compile.md#compiling-ahead) that failed.
  So a red `main` ends at the figure in each case.
  `train_red` in the dispatch document has the count, over restarts.
  What does not fit is not sent, not even in part.
  A request that was saved is counted, and is sent, also beside others that do not fit.
  While work is under way nobody is called.
  A drop, a higher figure or a move of `main` goes on.
  With 0 no member goes back, also not from a search under way: a person drops the one at fault.
  The figure is read again right before a refusal and a send.
  A count that an earlier lander saved stays.
  Its mark on the gate of now stays only if requests of that gate were sent: a rest that it held back for its size goes on.
- **A train that the figure holds back says so at once**: a warning in the log, line 5 of each member, the health check `landing` and `hgl-ai land status`.
  Each has what was spent, what the next step takes and the command that raises the figure far enough for that step.
  The log has it once for each change of these, and `train_held` in the dispatch document keeps it.

The lander cannot ask whether `main` alone is red. If it is, the first member that touches
the red unit looks at fault, then the next. The figure ends that, and the health check says
to look at `main` and the builder first.

`preview_unit_plan` and `preview_unit_proof` show the plan and the event
places. They send no gate request and land no train. As whole looks they
can move the mark and the ahead fence, save the journal and publish
statuses, so run them against isolated peers only.

Recovery also reads accepted v4 rules trains, including a train of one
(#6506). Check the gate pairs and event places against the mark's bounds.
When renewing from Git, use each merge's own first-parent changes and
the platforms in the accepted gate. A wide proof alone announces no
change to a unit. A v4 member always carries the remaining suffix when
there are later members.

The v4 dispatch journal pins each member's targets, starting with the
changed unit. Keep the first occurrence of each unit and require identical
platforms on its later occurrences. Each job names its unit and platform.
On recovery compare the ordered proof rows and work revisions with the
mark, then check each deployment against the verified merge. Older trains
keep their original request IDs and repository-only job records.

A saved train uses the final PR as its active queue entry and pins the
earlier asks with their reviews.
Until publication finishes, the dispatch must match the pinned gate.
If either half is lost, queue renewal checks the whole mark in Git.
After a lost reply the lander checks the primary, fences late pushes and
compares the accepted mark and the entire merge chain with the decision.
An incomplete chain stays pending. Publication resumes in member order
with each merge's original event ID and the common tip as `resulting_main`.
For `set-aside` the outcome covers the push. After a miss only the named
entry leaves the queue. Before moving the fence, check any inherited
acceptance or prior confirmation. A landed drop keeps a private copy of
the decision beside its digest. Renewal checks it against the fence,
gate, merge chain and published events if the active record is lost.
Repeated confirmations must agree apart from receiver, fence and
override ID. Renewal uses the newest fence on the current receiver.
After another failover it can retain the previous confirmation with
all its asks, pending a new operator decision before publication.
If a member was published or the active train tip reached main without
a recorded miss, renewal waits for proof of the landing. The gate stays
pinned and `skip-merge` cannot publish a second landing.

Each nonfinal rules event carries `train_remaining` (#6065). It lists the
later members in order with the saved Forge PR event bound. Renewal uses
the original decision or a published suffix when available. From Git
alone the entry IDs are unknown. Omit them and verify tasks against Forge
history through that bound. Older decisions finish in their original
shape. Roll out Coordinator before enabling emission.

Before retiring a landed train, save the overlapping PR pairs and each
member's head, visit and merge in `doc.lander.overlaps.<repo>.<tip>` for
later review (#6020). Even with no shared paths, this immutable record
lets a replacement primary match a late Forge report at the common tip
to the member's own landing event.

After the last event, `doc.lander.published.<repo>.<tip>` states that every
member was published. It answers such a report once the event has expired.
If the lander stopped before that write, `queue-renew` repairs it from the
mark, the merge chain and all the members' events (#6540), also where the
lost attempt no longer shows whose ask was under way. That ask is not
taken as landed by this. A receipt that differs stops the renewal.
