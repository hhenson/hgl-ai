# Project rules

- Keep documents, issues, and reviews terse. Put open decisions in this
  repository's issues.
- Keep coordination primitives independent of single-host filesystem paths.
- Report validation with its scope (unit tests vs live NATS JetStream).
- Keep host details, credentials, and local paths out of tracked files.
- Unit tests make no wall-clock assertions (hgl-ai#305): application-owned
  deadlines (retry intervals, ack waits, barrier expiry, lease refresh, grace
  periods) run on paused Tokio time (`start_paused`/`advance`) or an injected
  clock; condition waits use generous watchdogs, never tight deadlines.
  The recipe's `test-time` step holds the ratchet on real time and real processes
  in the unit tier (hgl-ai#1072): a new sleep, wall-clock read or process
  start in unit-tier tests needs a baseline entry, and a count never rises.
- A test that needs real time or a real process goes into the periodic
  integration tier, outside the merge gate: it runs nightly, for a release and
  when somebody asks for it. Here this replaces the path-gated tier of the core
  layer. In v3 the tier is a unit's `integration/` with its `integration.toml`,
  in v2 the `integration-tests` feature. [docs/testing-plan.md, hgl-ai#1942,
  hgl-ai#5807]
- Tests wait on events: no new sleep or polling loop in any tier, and no
  time-out as the tested condition; a fixed time-out may only guard a hang
  around an event wait (hgl-ai#1941, `docs/roles.md`). The `test-sleeps` step
  (v3: the `test-sleeps` rule of `units/checks`) counts all three, hang guards
  included; a count rises only by an `exception:` with its reason.
- Farm code is Rust (hgl-ai#1444). Python, Ruby and Perl prototypes go in
  `scratch-prototypes/`; the `structure` recipe step refuses those files
  anywhere else, and any farm reference to that directory.

- Work slots remain occupied until landing, including review-clean and gate or
  landing waits. Only fixes for a current general or specific landing blocker may
  exceed caps, with the concrete reason recorded (owner 2026-12-15; issue #2268).
- Stack PRs on Ready in delivery order and resolve conflicts early. Keep exact-head
  reviews and exact-tree gates valid; do not treat a clean review as a free slot.
- If integration requires fundamental rework, remove the item from the landing
  stack until corrected and Ready again. Retain its work slot; restack successors,
  block dependent items and refresh affected review/gate evidence (issue #2268).
