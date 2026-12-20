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

Startup finishes pending publications and reads open issues and PRs with
their labels. Signed deliveries and the operator's `read` override share
the same ordered publisher. One instance serves the configured repositories.
`doc.forge.pending.*` holds the current publication and `doc.forge.seen.*`
its receipt. Replaying the same delivery reuses its fact ID. An explicit
read has its own request ID. Only PR synchronization represents a push.

Thread counts remain unknown until the thread reader lands. No association
between a PR and an issue is inferred. Ready binding, outbound records and
writes remain on #2392.

`cargo test --locked` runs the unit and contract tests. With
`--features integration` the program runs against JetStream and a loopback
API fixture, including restart and redelivery.
