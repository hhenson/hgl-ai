# Forge adaptor

First part of #2392. Copied from v2 at
`96f595fd1f04a002f9e6fa3b825232375ef8ba10`:

- `crates/forge/src/forge/forgejo/adaptor`, `merge_event`, their tests
  and the repository reads in `forgejo.rs`
- `crates/forge/src/forge/http`, its tests, `private_text.rs` and
  `origin_of` from `crates/forge/src/exec.rs`
- `crates/proto/src/events/forge.rs` and the merge fields in `events.rs`

Run `hgl-ai-forge` with the kit's host file. Set `[forge.hub]` to the
v3 URL and credential for identity `forge`. In `[forge]` set the webhook
`url` (HTTP loopback), `events` (subscriptions), `secret_file`, `api_base`,
`token_file`, `owner`, `repositories` (bare names), `main_branch` and
`review_bot`. Use a separate v3 hook, private signing key and private API
token. This slice only reads the forge.

The listener serves during recovery and the open issue and PR scan.
The scan uses numbered pages at the configured API base. Webhooks for
mutable fields read current state, so delayed deliveries cannot restore
old labels. Only same-repository PR pushes use the activity proof. A fork
sync reads the current PR on the base repository. A merge outside
`main_branch` records an ordinary closure.

Run one instance. It stages a batch in `doc.forge.part.*` and commits its
first record and revision links in `doc.forge.pending.*`. Each publication
advances that cursor after its receipt in `doc.forge.seen.*`. The latest
mutable field and event ID in `doc.forge.last.*` distinguish a replay
from a return to an earlier state. An explicit `read` finishes its saved
snapshot once per request ID and records completion in `doc.forge.read.*`.

If JSON escaping exceeds the hub message limit, the adaptor logs a warning
and omits optional body text. Oversized required data gets HTTP 413.
Invalid old pending records are kept in `doc.forge.rejected.*` for inspection.

Thread counts remain unknown until the thread reader lands. No association
between a PR and an issue is inferred. Ready binding, outbound records and
writes remain on #2392.

`cargo test --locked` runs the unit and contract tests. With
`--features integration` the program runs against JetStream and a loopback
API fixture, including restart and redelivery.
