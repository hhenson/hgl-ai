/// Current note envelope version.
pub const NOTE_VERSION: u32 = 1;

pub const STREAM_NOTES: &str = "HGL_NOTES";

/// Coordinator routing decisions.
pub const STREAM_ROUTING: &str = "HGL_ROUTING";
pub const ROUTING_PREFIX: &str = "hgl.routing.event";

pub const SUBJECT_PREFIX: &str = "hgl.notes";

/// Keys in `KV_STATE` holding dynamic schedule definitions and manual trigger requests
/// (hgl-ai#1018): only the owner (console), controller and admin write them; the scheduler
/// reads them without writing `HGL_STATE`.
pub const SCHEDULE_STATE_KEYS: &str = "schedule.>";
pub const SCHEDULE_DEF_PREFIX: &str = "schedule.def.";
pub const SCHEDULE_TRIGGER_PREFIX: &str = "schedule.trigger.";

/// Ordered plans attached to parent tasks. The controller and owner write them.
pub const SEQUENCE_PREFIX: &str = "sequence.";
pub const SEQUENCE_STATE_KEYS: &str = "sequence.>";
/// A seat transfer takes the same per-task lease as the sequence responder.
pub const SEQUENCE_LEASE_KEYS: &str = "sequence-start.*";

pub const KV_STATE: &str = "HGL_STATE";

/// The controller's decision log in `HGL_STATE` (OWN-8).
pub const KEY_DECISIONS: &str = "decisions.log";

/// Under the existing lander-only grant even before a grants reload. Runbook
/// history is confined to the sibling r<N> keys.
pub const LANDER_KEYS: &str = "controller.runbook.lander.>";
pub const LANDER_HEARTBEAT: &str = "controller.runbook.lander.heartbeat";
pub const LANDER_ASK_PREFIX: &str = "controller.runbook.lander.ask.";
pub const LANDER_SUBMISSION_PREFIX: &str = "controller.runbook.lander.submission.";

/// The coordinator's operator inbox snapshot (hgl-ai#2110). It suppresses
/// owner pages, so only the coordinator writes it.
pub const KEY_COORD_OPERATOR: &str = "coord.operator";
/// The coordinator's hourly cursor, forge outbox, and freeze-lift ledger.
pub const GATE_SPEED_KEYS: &str = "coord.gate-speed.>";
/// Coordinator-authenticated page in the owner stream.
pub const GATE_SPEED_PAGE: &str = "hgl.gate-speed.page";
/// Dedicated owner stream consumer for freeze-lift notifications.
pub const GATE_SPEED_FEED: &str = "gate-speed-console";
/// Console-only heartbeat once the upgraded owner feed is open.
pub const GATE_SPEED_CONSOLE: &str = "console.gate-speed.v2";
/// Console-only generation for each owner landing, fenced with the author ledgers.
pub const OWNER_LAND_KEYS: &str = "ownland.>";
/// The protected feed is available and urgent delivery awaits a configured channel.
pub const GATE_SPEED_NO_CHANNEL: &str = "no-notification-channel";

/// A seat's request for a gate (hgl-ai#2471): `gate.ask.<seat>.<id>` in `HGL_STATE`. A
/// seat holds no forge credential, so the coordinator reads the forge for it. The shape
/// is v3's request: an id the asker picks, kept until answered (`req.coordinator.gate`).
pub const GATE_ASK_PREFIX: &str = "gate.ask.";
/// The coordinator's answer: `gate.ans.<seat>.<id>`, written once, read by that seat
/// (`reply.coordinator.gate`). Only the coordinator writes these keys.
pub const GATE_ANSWER_PREFIX: &str = "gate.ans.";
/// Every answer key, for the access table.
pub const GATE_ANSWER_KEYS: &str = "gate.ans.>";

/// Evidence for stopping task builds of replaced PR heads. Only the coordinator writes it.
pub const KEY_COORD_TASK_HEADS: &str = "coord.task-heads";

/// Keys in `KV_STATE` holding the forge providers' finding records (FORGE-5): one per review
/// thread, written by the bridges and the coordinator, read by no caller of the port.
pub const KEY_FORGE_FINDINGS: &str = "forge.findings";
/// Append-only records of forge differences restored by `doctor --fix` (FORGE-4).
pub const KEY_FORGE_FIXES: &str = "forge.fixes.log";
/// Durable release decisions and pending notices for headless controller seats (hgl-ai#764);
/// only the `controller-bridge` hub role writes them.
pub const INBOX_RELEASE_KEYS: &str = "inbox.release.>";

pub const KV_HOSTS: &str = "HGL_HOSTS";

pub const KV_TREES: &str = "HGL_TREES";

pub const KV_LOCKS: &str = "HGL_LOCKS";

pub const KV_ENDED: &str = "HGL_ENDED";

/// The broadcast seat (PROTO-7).
pub const BROADCAST: &str = "all";

/// The owner channel (docs/owner.md §4): status reports, thread events, no age limit.
pub const STREAM_OWNER: &str = "HGL_OWNER";

/// One immutable record per completed turn (hgl-ai#728), read by the console.
pub const STREAM_TURNS: &str = "HGL_TURNS";

/// One record per owner thread; only the console writes it.
pub const KV_THREADS: &str = "HGL_THREADS";

/// Daily samples per repository; the coordinator writes them.
pub const KV_METRICS: &str = "HGL_METRICS";

/// The console's own state (sign-in sessions, the pending `p2` batch); only the console
/// reads or writes it.
pub const KV_CONSOLE: &str = "HGL_CONSOLE";

/// A hub user's inbox prefix (hgl-ai#111): `_INBOX.<nkey>`, its public NKey. Its JetStream
/// and KV replies and deliveries go there, and `nats.conf` lets each user subscribe to its
/// own prefix only, so no client sees another's. It stays under `_INBOX.`, which a hub
/// whose `nats.conf` predates it allows every client: upgrade clients first, then the hub.
pub fn user_inbox(nkey: &str) -> String {
    format!("_INBOX.{nkey}")
}

/// Where a role's account finds the hub's JetStream API on a hub with an account per role
/// (hgl-ai#141): `$JS.API.<x>` is `JS.HUB.API.<x>`, a bucket's `$KV.<b>.<k>` is
/// `JS.HUB.API.$KV.<b>.<k>` (a JetStream context with this API prefix writes there), and
/// note, owner and usage subjects and acknowledgements keep their names.
pub const HUB_API_PREFIX: &str = "JS.HUB.API";

/// The inbox prefix of the `viewer` hub user (the console's page, docs/owner.md §3): its
/// replies and deliveries come here, the only subjects it may subscribe to, so it never
/// sees another client's replies on `_INBOX.>`. The page uses the same (`web/src/hub.ts`).
pub const VIEWER_INBOX: &str = "_INBOX_VIEWER";

pub const DISPATCH_IDLE_STATE_KEY: &str = "dispatch.idle";

/// The `HGL_STATE` keys the console's page reads (`web/src/tables.ts`, `STATE_KEYS`);
/// the `viewer` user may read no other. `train.*` is one token: each repository's train
/// state (`train.<repo>`), never the `train.order.<repo>` preference beside it.
pub const VIEWER_STATE_KEYS: [&str; 9] = [
    "prs",
    "backlog",
    "landed.log",
    "tasks",
    "mode",
    "hold",
    "power",
    DISPATCH_IDLE_STATE_KEY,
    "train.*",
];

/// The Slack adapter's delivery state and thread mappings.
pub const KV_SLACK: &str = "HGL_SLACK";

/// Pre-check rules and counters.
pub const KV_PRECHECK: &str = "HGL_PRECHECK";
/// Expiring, immutable judgement requests.
pub const KV_PRECHECK_REQUESTS: &str = "HGL_PRECHECK_REQUESTS";
/// Immutable judgement claims and replies.
pub const KV_PRECHECK_RUNS: &str = "HGL_PRECHECK_RUNS";

/// A bucket no hub role may write and every role reads: `doctor` (`hub boundary`) tries a
/// write there that its role must not have, to detect one that arrives (hgl-ai#146).
pub const KV_CANARY: &str = "HGL_CANARY";

/// Last Slack adapter startup result, readable by doctor.
pub const SLACK_STARTUP_KEY: &str = "slack.startup";

/// Rules and decision records for the screen.
pub const KV_SCREEN: &str = "HGL_SCREEN";

pub const SCREEN_RULE_KEYS: &str = "rule.>";

pub const SCREEN_LOG_KEYS: &str = "log.>";

/// Owner words (OWN-5).
pub const OWNER_PREFIX: &str = "hgl.owner";

/// One owner event per Slack workspace, channel and reply or action timestamp in a thread.
pub const SLACK_OWNER_FILTER: &str = "hgl.owner.thread.*.slack.*.*.*";

/// The Slack adapter's durable owner feed.
pub const SLACK_FEED: &str = "slack";

/// Console-generated Slack batches, scoped to a workspace and private channel.
pub const SLACK_DIGEST_PREFIX: &str = "hgl.owner.digest";

/// Independent Slack delivery for status digests.
pub const SLACK_STATUS_FEED: &str = "slack-status";

/// Agent traffic for the owner: `hgl.console.status`, `hgl.console.thread.<id>`.
pub const CONSOLE_PREFIX: &str = "hgl.console";

/// Owner notes to a seat travel on `hgl.notes.owner.<seat>`, which only the console's hub
/// user may publish; a note with sender `owner` is valid only there (OWN-5).
pub const OWNER_NOTES_PREFIX: &str = "hgl.notes.owner";

/// Screen replies and digests (PROTO-20).
pub const SCREEN_NOTES_PREFIX: &str = "hgl.notes.screen";

/// Builder execution receipts and refusal alerts (`hgl.notes.builder.<seat>`, hgl-ai#1362).
pub const BUILDER_NOTES_PREFIX: &str = "hgl.notes.builder";

/// Coordinator build-recovery notices (`hgl.notes.build-recovery.<seat>`, hgl-ai#1362).
pub const BUILD_RECOVERY_NOTES_PREFIX: &str = "hgl.notes.build-recovery";

/// Whether `subject` is `hgl.notes.builder.<seat>` for a single valid seat token.
pub fn is_builder_note_subject(subject: &str) -> bool {
    subject
        .strip_prefix(BUILDER_NOTES_PREFIX)
        .and_then(|rest| rest.strip_prefix('.'))
        .is_some_and(|seat| !seat.contains('.') && crate::Seat::new(seat).is_ok())
}

/// Whether `subject` is `hgl.notes.build-recovery.<seat>` for a single valid seat token.
pub fn is_build_recovery_note_subject(subject: &str) -> bool {
    subject
        .strip_prefix(BUILD_RECOVERY_NOTES_PREFIX)
        .and_then(|rest| rest.strip_prefix('.'))
        .is_some_and(|seat| !seat.contains('.') && crate::Seat::new(seat).is_ok())
}

/// Whether `subject` is one of the two protected build service note subjects
/// (`hgl.notes.builder.<seat>` or `hgl.notes.build-recovery.<seat>`).
pub fn is_protected_build_subject(subject: &str) -> bool {
    is_builder_note_subject(subject) || is_build_recovery_note_subject(subject)
}

/// The screen's sender name and intake address.
pub const SCREEN: &str = "screen";
pub const PRECHECK: &str = "precheck";

/// The sender of the owner's words; never a seat.
pub const OWNER: &str = "owner";

/// The sender of the console's own notes (`tick`); never a seat.
pub const CONSOLE: &str = "console";

/// Names no configured seat may take.
pub const RESERVED_SEATS: [&str; 5] = [BROADCAST, OWNER, CONSOLE, SCREEN, PRECHECK];

/// A repository argument as the lower-case name used by configuration.
pub fn repo_key(repo: &str) -> String {
    repo.to_ascii_lowercase()
}

/// A bare repository name usable in a task directory and a dot-separated hub key.
pub fn check_task_repo(repo: &str) -> Result<(), crate::ProtoError> {
    if repo.is_empty()
        || repo.len() > 100
        || repo.starts_with('.')
        || repo.ends_with('.')
        || repo.contains("..")
        || !repo
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        return Err(crate::ProtoError::Note(
            "invalid repository name: use a bare repository name such as hgl-ai".into(),
        ));
    }
    Ok(())
}

/// Stable `Nats-Msg-Id` for a dead-letter notice about `seq` on `seat` (hgl-ai#764).
pub fn dead_letter_notice_id(seat: &crate::Seat, seq: u64) -> String {
    format!("dead-letter/{seat}/{seq}")
}

/// Stable `Nats-Msg-Id` of `hgl-ai note resend` sending note `seq` of `seat` again, so it
/// is sent again once (hgl-ai#1084).
pub fn resend_note_id(seat: &crate::Seat, seq: u64) -> String {
    format!("resend/{seat}/{seq}")
}

/// Stable `Nats-Msg-Id` for a cannot-start notice covering `seqs` on `seat` (hgl-ai#764).
pub fn cannot_start_notice_id(seat: &crate::Seat, seqs: &[u64]) -> String {
    let mut unique: Vec<u64> = seqs.to_vec();
    unique.sort_unstable();
    unique.dedup();
    let joined = unique
        .iter()
        .map(u64::to_string)
        .collect::<Vec<_>>()
        .join("-");
    if joined.len() <= 64 {
        format!("cannot-start/{seat}/{joined}")
    } else {
        use sha2::{Digest, Sha256};
        use std::fmt::Write as _;

        let mut h = Sha256::new();
        h.update(b"hgl-ai cannot-start notice v1\0");
        h.update(seat.as_str().as_bytes());
        h.update(b"\0");
        h.update(joined.as_bytes());
        let digest = h.finalize();
        let mut hex = String::with_capacity(32);
        for b in &digest[..16] {
            let _ = write!(hex, "{b:02x}");
        }
        format!("cannot-start/{seat}/h-{hex}")
    }
}

/// The `HGL_STATE` key storing one pending notice payload in reusable `slot` for `seat`
/// under `inbox.release.>` (hgl-ai#764).
pub fn inbox_release_notice_slot_key(seat: &crate::Seat, slot: u64) -> String {
    format!("inbox.release.{seat}.n.{slot}")
}
