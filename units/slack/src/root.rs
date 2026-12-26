//! The v3 Slack adapter (`design/v3/3-contracts.md`, "console and slack").
//! Moved from v2's `crates/slack/src/lib.rs` and put behind v3's contracts:
//! reads `doc.owner.thread.*`, `doc.notifier.report` and `doc.rules.rules`;
//! sends `req.owner.answer` (v2); keeps its own delivery receipts and thread
//! mappings under `doc.slack.`.

include!("lib.rs");
