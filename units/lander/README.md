# Lander

Port in progress for #2410. No runnable service until the contract and lease changes land.

Source at `d58c72843033e429dcbab7c916090f981c475408` includes #2592 and #2630.

- `crates/gh/src/land/queue.rs` supplies the fold, order and age of pending asks.
  Private dispatch state keeps REQ order and an exact active drop until reconciliation.
  The queue document and pending display sort by intake time and PR.
- `crates/proto/src/review_{facts,policy,judge}.rs` supply the judgement and dated
  fixtures. Check the rules document against its retained hub revision.
  The TOML policy reader runs in tests only.
- `build.rs` and `schema.rs` copy the rules unit's contract reader. The binary
  includes schemas from this tree and resolves their references without a checkout.
- `redact.rs` uses the subset of the proto diagnostics already copied by the rules unit.
- `crates/forge/src/forge/{git,forgejo/land}.rs` supply the isolated Git workspace,
  merge and mirror staging. The atomic push takes the epoch pattern from
  `crates/release/src/release_back/git.rs`. Recovery fences before reading primary.
- `crates/gh/src/gate/policy/neon.rs` supplies per-original receipt facts.
  The hub authenticates the bridge. Match the envelope role and seat parts,
  never an inferred worker name or a key from a message. No v2 key can
  establish `Proof::Key`. The bridge owns the checkout stamp.
- `crates/gh/src/tier.rs` supplies landing tier and label precedence. Pair the
  complete, task-bound comparison with a current non-draft read. Recompute both
  names of a rename from Git. Reopen the landing file on every check. The owner
  supplies `tier3_paths` explicitly, including an empty list. Ordinary paths
  stay at tier 2 pending shared settings (#2924). No small-fix discount.
  Replay the complete EVT prefix to retain `risk-high` separately on task and
  PR. A v1 snapshot cannot prove owner removal. A gap blocks the decision.
  The Git mark guards against takeover. The service must hold the repository
  lease (#2480) through the final check and dispatch.
- `crates/gh/src/land/service/record.rs` and `crates/gh/src/landing.rs` supply
  record validation, revision checks and the outstanding push obligation.
  The stored attempt includes the success under the rules that allowed it.
- `crates/gh/src/builds.rs` supplies the gate target and dispatch pass.
  Pair each statement with its original using the work and artifact checks
  from `units/deploy/src/proof.rs`. Read both build event versions.
