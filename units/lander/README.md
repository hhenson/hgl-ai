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
- `crates/gh/src/tier.rs` supplies label precedence and prefix matching. Pair
  the task-bound comparison with a non-draft read for the same visit to the
  head. A return requires a newer push (#2791). Check the union of paths
  from merge base to head and from current main to the verified staged tree.
  Both names of a rename count for scope, tier and signoff. Scope matching
  follows `units/forge/src/adaptor/ready.rs`. Reopen the landing file on every
  check. The owner supplies
  `tier3_paths` explicitly, including an empty list. No small-fix discount.
  The Git mark guards against takeover. The service must hold the repository
  lease (#2480) through the final check and dispatch.
- `crates/gh/src/land/service/record.rs` and `crates/gh/src/landing.rs` supply
  record validation, revision checks and the outstanding push obligation.
  The stored attempt includes the success under the rules that allowed it.
- `crates/gh/src/builds.rs` supplies the gate target and dispatch pass.
  Pair each statement with its original using the work and artifact checks
  from `units/deploy/src/proof.rs`. Read both build event versions.

## Tier limits before live use

- Paths outside configured prefixes currently contribute tier 2 (#2924).
  Recorded origins, new sensitive files and `tier3_new_exceptions` still need
  the rest of v2's path checks (#2929). A tier 2 waiver can be wrong for those files.
- The reader retains `risk-high` independently on the bound task and PR.
  Other closing issues and owner removal need forge evidence (#2392, #2930).
- Simulated peers supply the task scope and an independent current EVT
  position. The check requires every place from 1 through that position
  after the Git recheck. The hub retains events for 14 days, so the first
  expired place blocks this replay. Live use needs authoritative scope,
  retained evidence and proof of catch-up under the lease (#2930).
