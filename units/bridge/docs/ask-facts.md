# One fact for each ask

A proposal (hgl-ai#8248). Slice 1, the reason of a refusal, is built; nothing else is yet.
What the bridge does today is in the README, "Replies to asks".

## What was found on `main` at c391934f1

- **Holds:** `worked` in `src/replies.rs` proves each reply again from `doc.builder.build.*` and `doc.tester.run.*`, with 29 exits that say only "not proven".
  It knows how the builder and the tester retry, reuse, move, fence and place work, and no contract says all of that.
- **Holds:** a worker's reply that is not proven stays queued, and its wait keeps the task's tree.
- **Holds in part:** roles checks again, but reads no record.
  It compares the note with the match that the bridge hands over, by a second copy of the scope rules.
- **More readers than named:** the coordinator and the forge's receiver read `replaced` too, beside the lander, deploy and the release unit.
- **Does not hold:** that the operator sees nothing.
  `bridge status` says that the records do not prove the reply, and names `bridge end wait`.
  It gives no reason, and the health check `notes` leaves the reply out. The log names only a record that could not be read.

## The reason, now

`prove` returns a fixed short reason with each refusal.
`bridge status` shows it at the wait, `notes` lists the kept reply with it, and the log has it once for each note and reason.
It changes only the bridge, no contract and no decision (hgl-ai#8253).

## The fact

Each unit writes a document of its own, so a fact keeps its one writer.
`<ask>` is the envelope id of the seat's request.

| Document | For |
| --- | --- |
| `doc.builder.ask.<ask>` | each `req.builder.run` of a seat |
| `doc.tester.ask.<ask>` | each `req.tester.run` of a seat, and the tests that follow a seat's build |

| Field | What it says |
| --- | --- |
| `seat`, `repo`, `issue` | who asked, and for which task |
| `build`; the tester's also `run` | the one attempt that has the ask |
| `state` | `open`; `answered`, by that attempt; `over`, with a `reason`: it ended without a result |
| `status` | `pass` or `fail`, once answered |
| `tests` | the builder's only: `release` or `custom` where the build passed and the tester answers |
| `rests_on` | the builds and runs whose work the answer states, that attempt included |

**The writer**
- It writes by revision, and at an end in this order: the record, the fact, the note. A start makes good what a stop left out.
- An attempt takes the ask, by a write of the fact, before its record is saved. It can do so only where the last one is `over`, or its work was replaced or fenced. Otherwise it is refused and never queued, as an `again` of a placed Ready is while a run of it is live (`doc.tester.ready.*`).
- So while an ask is `over`, no attempt at it is queued or runs, and an `assign` loses no result.
- A stop can leave an `open` fact whose attempt has no record. The same request, given again, saves it. Once that can no longer come, the unit sets the fact to `over`.
- A run that is fenced for a rebuild leaves the tester's fact `open`. The builder's fact then names the rebuild, which voids the tester's.
- The tester reuses the result of a placed Ready only where the fact of that run's own ask is `answered` by it. It keeps `doc.tester.ready.*`, by which no run of an ask and build is fenced while another has a result in force. So a fence never comes beside a result that was lent. A result from before the facts is not lent to an ask that has one: the tests run again.

**The reader**
- A `note.build` ends the wait if the builder's fact is `answered` by that build and has no `tests`.
- A `note.test` ends it if the tester's fact is `answered` by that run. For a build's ask the builder's fact must also be `answered`, with `tests` and the same `build`.
- No record in `rests_on` may have a `replaced` with an `override`. Otherwise the ask counts as open. A link with `ready_run` alone is of the ask that was fenced, and what another ask borrowed from that build stands, as today.
- An `assign` ends the wait if the builder's fact is `over`, or the tester's is, for the same `build`.
- The bridge still checks the sender, the address, the seat and the scope of its own row (`candidate`).

`rests_on` keeps the rule of `design/v3/3-contracts.md` that a replacement is read from the record.
One `fresh` can void the results of many asks, and the hub has no write across documents: if the facts alone said so, each would be wrong until its own write.

## What changes

- About 1,400 of the 2,266 lines before the tests of `src/replies.rs` go, with the index of all records. The cases move to the tests of the unit that makes them.
- A second retry beside a live one runs today. If both end with results of their own in force, neither answers and the wait stays; two that reuse one result do answer. Then the second is refused.
- After another asker's `fresh`, a build made again by hand ends no wait today. Then it takes the ask.
- The bridge no longer finds a note that differs from its own unit's record. It trusts the unit for that.
- The price is a few small writes for each ask, and one more test run for a placed Ready that could have reused a result from before the facts.

## Slices

1. hgl-ai#8253, bridge: the reason of a refusal. Built (`src/refusals.rs`).
2. hgl-ai#8255, contracts: the two documents.
3. hgl-ai#8259, builder, and hgl-ai#8260, tester: write them.
4. hgl-ai#8261, bridge: reads them. An ask without a fact is proven as today, and health counts those.
5. hgl-ai#8262, bridge: the old proof goes, once every host has run slice 4 and that count is zero.
6. hgl-ai#8263, roles: only what makes Ready is checked again. It needs slice 4.

The rules above replace two lines of the issues: in hgl-ai#8259 that a second attempt runs and answers nothing, and in hgl-ai#8260 that `doc.tester.ready.*` may go.
hgl-ai#8260 also tests that a lent result and a fence never stand together, with a result from before the facts too.
