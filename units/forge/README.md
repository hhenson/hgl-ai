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
The scan uses numbered pages at the configured API base and restarts
from page one if the listing changes. Webhooks read current fields even
on closed items. Open and reopen deliveries include current labels in the
same batch when the corresponding label subscription is enabled.
Comment edits supersede creation and a delete receipt
prevents resurrection. A same-repository sync records proved pushes at
the signed revision followed by the current PR if it differs. If a close
or merge is already on the stream, a late push goes only in its durable
`doc.forge.seen.*` receipt, with the timeline ID and original head.
Publishing a v1 sync there would move the head after closure. For an
unmerged PR, the close timeline ID distinguishes closures that share a
`closed_at` timestamp. The adaptor reads `refs/pull/N/head` on first
observation of a closed PR and reuses the recorded head for that closure.
Missing or conflicting ref or timeline evidence fails the read for retry.
A fork sync uses only the base repository's current PR. A merge outside
`main_branch` records an ordinary closure.

Run one instance. It stages a batch in `doc.forge.part.*` and commits its
first record and revision links in `doc.forge.pending.*`. Each publication
advances that cursor after its receipt in `doc.forge.seen.*`. The latest
mutable field and event ID in `doc.forge.last.*` distinguish a replay
from a return to an earlier state. An explicit `read` finishes its saved
snapshot once per request ID and records completion in `doc.forge.read.*`
before answering the kit, including after a transient publish failure.

Truncated bodies keep the longest UTF-8 prefix within the decoded and
encoded limits and `cut` records the original byte length. For bodies of
262144 bytes or less that overflow only after escaping, v1 disallows
`cut`. The adaptor warns and omits that optional text. Oversized required
data gets HTTP 413.
Invalid old pending records are kept in `doc.forge.rejected.*` for inspection.

Thread counts remain unknown until the thread reader lands. No association
between a PR and an issue is inferred. Ready binding, outbound records and
writes remain on #2392.

`cargo test --locked` runs the unit and contract tests. With
`--features integration` the integration binary also tests the HTTP transport
on loopback and runs the program against JetStream and a loopback API
fixture, including restart and redelivery. The release test binaries embed
the contract fixtures and hub layout for use outside a checkout.
