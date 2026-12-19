# bridge

Slice 1 of #2407. Source is v2 at `9176d7662c1a0b140d9fd489eb2748e4d367b543`, including #2376.

`Bridge::start` takes the kit hub as `bridge.<host>`, the host boot and
`Options`. The kit reads the `[bridge]` table with `Options::load`.
It names `host`, the `roles` program, `data_dir` for the local seat lock
and activity, and the `contracts` directory for schema checks.
Legacy tier rows use `models.<family>.<tier>` pins.

The host loop watches `doc.rules.rules` in order. A control seat consumes
its own inbox, keeping each delivery until the command ends and the
outcome is published and marked. The kit routes notes by bare name.
The bridge also accepts the parts subject `note.control.<name>`.
Only the envelope is inspected. The control seat has no topic here.

## Source and changes

- `crates/bridge/src/lib.rs`, `reload.rs`, `service.rs`, `dispatch_hold.rs`
  and `seat_lease.rs` supply the seat loop, refresh and hold checks.
  The kit hub replaces the traits of `bus.rs`. A revision of the seat
  document fences the holder. The local lock and activity come from
  `lock.rs` and `activity.rs`.
- `dispatch.rs`, `completion.rs`, `failure.rs` and `inbox_record.rs`
  supply delivery, settlement and failure handling. One guarded document
  per note replaces the release index. Write the running turn first and
  the note second. Recovery undoes a partial start or fails the admitted
  turn. The decided end keeps its publication id through recovery.
- `turn.rs`, `role_service.rs` and `note_send.rs` supply the job, outcome,
  per-turn listener and token. The roles command contract replaces the
  in-process call. Relay and result messages share a role check and the
  journal of asks. Legacy review commands and worker drafts have no
  authorized control sender.
- The restart rule and durable, boot-specific drain answer are new in v3.
  `doc.bridge.drains.<host>` keeps the decisions and publication marks.

The contract tests use the kit command player and memory hub. The
`integration` feature reserves the later real-program and live hub tier.
