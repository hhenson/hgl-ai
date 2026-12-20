//! Wire types of the hgl-ai protocol. See `docs/protocol.md`; rule ids are cited inline.
//! No I/O lives here.

use std::fmt;
use std::str::FromStr;
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub mod dispatch_hold;
pub mod host;
pub mod precheck;
pub mod redact;
pub mod render;
pub mod review_facts;
pub mod review_judge;
pub mod review_policy;
pub mod review_stamp;
pub mod review_thread;
pub mod routing;
pub mod runbook;
pub mod screen;
pub mod soft_limit;
pub mod task_tree;
pub mod timer;
pub mod usage;
pub mod usage_dispatch;
pub use events::{
    EVENT_ID_MAX, EVENT_PROGRESS_MAX, EVENT_RESPONDERS, EVENT_VERSION, EVENT_WHY_MAX,
    EVENTS_DUPLICATE_WINDOW, EVENTS_MAX_AGE, EVENTS_PREFIX, Event, EventEnding, EventKind,
    EventLimit, EventMerge, EventNoteRef, EventRetry, EventTask, FORGE_BACKUP_SCHEDULE, MergeFact,
    STREAM_EVENTS, TickEvent, check_publisher, responder_consumer,
};
pub use review_stamp::{ReviewSet, ReviewStamp, SetMember, StampedFinding};
pub use soft_limit::{
    SOFT_LIMIT_ANSWER_MARKER, SOFT_LIMIT_ANSWER_VERSION, SOFT_LIMIT_REASON_MAX, SoftLimitAnswer,
    SoftLimitDecision,
};
pub use usage::{
    KV_USAGE, ProviderTurnUsage, QuotaRefusal, STREAM_USAGE, USAGE_PREFIX, UsageBucket, UsageLabel,
    UsageRecord, account_fingerprint, check_account, check_label, usage_key, usage_label_key,
};

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ProtoError {
    #[error("invalid seat name {0:?}: expected ^[a-z0-9][a-z0-9_-]{{0,31}}$")]
    Seat(String),
    #[error("invalid timer name {0:?}: expected ^[a-z0-9][a-z0-9_=-]{{0,63}}$")]
    TimerName(String),
    #[error("invalid state key {0:?}: expected ^[a-zA-Z0-9_./=-]{{1,64}}$")]
    StateKey(String),
    #[error("invalid head {0:?}: expected a full 40-character hexadecimal commit")]
    Head(String),
    #[error("unknown {what} {value:?}")]
    Unknown { what: &'static str, value: String },
    #[error("note: {0}")]
    Note(String),
    #[error("screen: {0}")]
    Screen(String),
}

macro_rules! string_enum {
    ($(#[$m:meta])* $name:ident, $what:literal, { $($(#[$vm:meta])* $var:ident => $s:literal),+ $(,)? }) => {
        $(#[$m])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(rename_all = "lowercase")]
        pub enum $name { $($(#[$vm])* $var),+ }
        impl $name {
            pub const ALL: &'static [$name] = &[$($name::$var),+];
            pub fn as_str(self) -> &'static str { match self { $($name::$var => $s),+ } }
        }
        impl FromStr for $name {
            type Err = ProtoError;
            fn from_str(s: &str) -> Result<Self, ProtoError> {
                match s { $($s => Ok($name::$var),)+ _ => Err(ProtoError::Unknown { what: $what, value: s.to_string() }) }
            }
        }
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str(self.as_str()) }
        }
    };
}

mod kinds;
mod names;
mod note;
mod power;
mod records;
pub use power::{NodePolicy, Power};
pub mod events;
mod seat;
pub mod turns;

pub use kinds::*;
pub use names::*;
pub use note::*;
pub use records::*;
pub use seat::*;

impl NotePriority {
    fn is_normal(&self) -> bool {
        *self == Self::Normal
    }
}

/// Build recipes, jobs, summaries and builder records (docs/build.md).
pub mod build;

#[cfg(test)]
extern crate self as hgl_ai_proto;
#[cfg(test)]
#[path = "../tests/support/build.rs"]
mod build_fixture;

/// Capability rows on the hub (hgl-ai#1069).
pub mod capacity;
pub mod caps;
pub use caps::*;

#[cfg(test)]
mod tests {
    use super::*;

    fn seat(s: &str) -> Seat {
        Seat::new(s).unwrap()
    }

    fn host_json(host: &str, at: &str, seats: bool, builds: Option<&str>) -> HostRecord {
        let seats = if seats {
            r#"[{"seat":"w1","role":"implementor","runtime":"claude","family":"claude","model":"m"}]"#
        } else {
            "[]"
        };
        let builds = builds.map_or(String::new(), |b| format!(r#","seat_builds":"{b}""#));
        serde_json::from_str(&format!(
            r#"{{"host":"{host}","seats":{seats},"memcap_gb":1,"work_root_free_gb":1,"updated_at":"{at}"{builds}}}"#
        ))
        .unwrap()
    }

    #[test]
    fn heartbeats_round_trip_with_and_without_running_commit() {
        let sha = "0123456789abcdef0123456789abcdef01234567";
        for commit in [None, Some(sha)] {
            let mut bridge = serde_json::json!({"id":"a", "pid":1, "upgrading":false});
            let mut builder = serde_json::json!({
                "label":"alpha", "inbox":"builder-alpha", "platform":"macos", "executor":"local",
                "reachable":true, "state":"active", "slots":1, "busy":0, "updated_at":"now"
            });
            if let Some(sha) = commit {
                bridge["running_commit"] = sha.into();
                builder["running_commit"] = sha.into();
            }
            let instance: BridgeInstance = serde_json::from_value(bridge).unwrap();
            let lane: build::BuilderRecord = serde_json::from_value(builder).unwrap();
            assert_eq!(instance.running_commit.as_deref(), commit);
            assert_eq!(lane.running_commit.as_deref(), commit);
            for wire in [serde_json::json!(instance), serde_json::json!(lane)] {
                assert_eq!(
                    wire.get("running_commit"),
                    commit.map(serde_json::Value::from).as_ref()
                );
            }
        }
    }

    /// hgl-ai#1797: the controller's policy line from scripted host records.
    #[test]
    fn seat_builds_line_names_each_host_with_seats_by_its_newest_record() {
        let old = host_json("host-c", "20261211T100000Z", true, None);
        assert_eq!(
            old.seat_builds, None,
            "an older bridge's record reads as unreported"
        );
        assert!(!serde_json::to_string(&old).unwrap().contains("seat_builds"));
        let hosts = [
            host_json("host-b", "20261211T100000Z", true, Some("foreground")),
            host_json("host-a", "20261211T100000Z", true, Some("foreground")),
            // A newer record of the same host (a restarted bridge) names its mode.
            host_json("host-a", "20261211T110000Z", true, Some("builder")),
            old,
            // A host without seats (a monitor record) is not named.
            host_json("host-d", "20261211T100000Z", false, Some("foreground")),
        ];
        assert_eq!(
            seat_builds_line(&hosts).as_deref(),
            Some("Seat builds: host-a builder, host-b foreground, host-c unreported")
        );
        assert_eq!(seat_builds_line(&hosts[4..]), None);
        assert_eq!(seat_builds_line(&[]), None);
        assert_eq!(SeatBuilds::from_worktree(true), SeatBuilds::Builder);
        assert_eq!(SeatBuilds::from_worktree(false), SeatBuilds::Foreground);
    }

    #[test]
    fn lock_records_without_a_token_still_parse() {
        let old: LockRecord =
            serde_json::from_str(r#"{"holder":"h","acquired_at":"20261128T000000Z"}"#).unwrap();
        assert_eq!(old.token, "");
        assert_eq!(
            serde_json::to_string(&old).unwrap(),
            r#"{"holder":"h","acquired_at":"20261128T000000Z"}"#
        );
        let new = LockRecord {
            token: "ab".into(),
            ..old
        };
        let wire = serde_json::to_string(&new).unwrap();
        assert!(wire.contains(r#""token":"ab""#));
        assert_eq!(serde_json::from_str::<LockRecord>(&wire).unwrap(), new);
    }

    #[test]
    fn open_families_validate_and_round_trip() {
        for name in [
            "claude",
            "gpt",
            "gemini",
            "kimi",
            "deepseek",
            "a123-xyz",
            "abcdefghijklmnopqrstuvw",
        ] {
            let family: Family = name.parse().unwrap();
            assert_eq!(family.as_str(), name);
            let json = format!("\"{name}\"");
            assert_eq!(serde_json::to_string(&family).unwrap(), json);
            assert_eq!(serde_json::from_str::<Family>(&json).unwrap(), family);
        }
        for name in [
            "",
            "A",
            "1abc",
            "a_b",
            "a.b",
            "é",
            "abcdefghijklmnopqrstuvwx",
        ] {
            assert!(name.parse::<Family>().is_err(), "{name:?}");
        }
        assert!("aa".parse::<Family>().unwrap() < "b".parse().unwrap());
        assert_eq!("claude".parse::<Family>().unwrap(), Family::Claude);
    }

    #[test]
    fn seat_names() {
        assert!(Seat::new("w1").is_ok());
        assert!(Seat::new("reviewer_types").is_ok());
        for bad in ["", "W1", "a.b", "a*", ">", "-x", &"x".repeat(33)] {
            assert!(Seat::new(bad).is_err(), "{bad:?}");
        }
        assert_eq!(seat("w1").subject(), "hgl.notes.w1");
        assert_eq!(seat("w1").builder_subject(), "hgl.notes.builder.w1");
        assert_eq!(
            seat("w1").build_recovery_subject(),
            "hgl.notes.build-recovery.w1"
        );
        assert_eq!(seat("w1").consumer(), "inbox-w1");
    }

    #[test]
    fn state_keys() {
        assert!(check_state_key("landed.log").is_ok());
        assert!(check_state_key("a/b=c").is_ok());
        assert!(check_state_key("").is_err());
        assert!(check_state_key("a b").is_err());
    }

    #[test]
    fn kinds_round_trip() {
        for k in Kind::ALL {
            assert_eq!(k.as_str().parse::<Kind>().unwrap(), *k);
            let j = serde_json::to_string(k).unwrap();
            assert_eq!(j, format!("\"{}\"", k.as_str()));
        }
        assert!("merge".parse::<Kind>().is_err());
    }

    #[test]
    fn note_validation() {
        let head = "8a5c3d264c2edbbdaa61530d810bff276c3eebba";
        let mut n = Note::new(seat("w4"), seat("claude"), Kind::Ready, "[codex] Ready");
        assert!(n.validate().is_err(), "ready without head");
        n.head = Some(head[..8].into());
        assert!(n.validate().is_err(), "short head");
        n.head = Some(head.into());
        assert!(n.validate().is_ok());
        assert!(n.body.ends_with('\n'));

        let mut a = Note::new(seat("claude"), seat("w1"), Kind::Assign, "take it");
        assert!(a.validate().is_err(), "assign without task");
        a.repo = Some("hgl-compiler".into());
        a.issue = 992;
        assert!(a.validate().is_ok());
        assert_eq!(a.task().unwrap().to_string(), "hgl-compiler-992");

        let b = Note::new(Seat::broadcast(), seat("w1"), Kind::Note, "x");
        assert!(b.validate().is_err());
    }

    #[test]
    fn priority_changes_message_id_and_authorization() {
        let mut n = Note::new(seat("boss"), seat("w1"), Kind::Assign, "work");
        let normal = n.msg_id();
        n.priority = NotePriority::High;
        assert_ne!(n.msg_id(), normal);
        assert_eq!(n.msg_id(), n.clone().msg_id());
        assert!(n.may_prioritize(&seat("boss"), false, &seat("w1")));
        assert!(!n.may_prioritize(&seat("boss"), false, &seat("boss")));
        n.sender = seat("triage");
        assert!(n.may_prioritize(&seat("boss"), true, &seat("w1")));
        n.kind = Kind::Review;
        assert!(!n.may_prioritize(&seat("boss"), true, &seat("w1")));
        assert!(!n.may_prioritize(&seat("boss"), false, &seat("w1")));
    }

    #[test]
    fn task_classes() {
        let mut a = Note::new(seat("triage"), seat("w1"), Kind::Assign, "take it");
        a.repo = Some("hgl-ai".into());
        a.issue = 17;
        let plain = a.msg_id();
        a.class = Some(TaskClass::Simple);
        assert!(a.validate().is_ok());
        assert_ne!(a.msg_id(), plain, "the class is part of the envelope");
        let j = serde_json::to_string(&a).unwrap();
        assert!(j.contains(r#""class":"simple""#), "{j}");
        assert_eq!(serde_json::from_str::<Note>(&j).unwrap(), a);
        a.class = None;
        let old = serde_json::to_string(&a).unwrap();
        assert!(
            !old.contains("class"),
            "no class, no field: older bridges read it"
        );
        assert_eq!(a.msg_id(), plain, "notes without a class keep their ids");
        let mut r = Note::new(seat("w1"), seat("claude"), Kind::Ready, "[claude] Ready");
        r.head = Some("8a5c3d264c2edbbdaa61530d810bff276c3eebba".into());
        r.class = Some(TaskClass::Complex);
        assert!(
            r.validate().is_err(),
            "only assign and sendback carry a class"
        );
        r.kind = Kind::Sendback;
        assert!(r.validate().is_ok());
        assert!("huge".parse::<TaskClass>().is_err());
        assert!(
            TaskClass::Simple < TaskClass::Standard && TaskClass::Standard < TaskClass::Complex
        );
    }

    #[test]
    fn stamps_are_strict() {
        assert!(parse_stamp("20261127T041100Z").is_some());
        for bad in [
            "aaa\u{e9}105T090000Z",
            "20261327T041100Z",
            "2026112T7041100Z",
            "x",
            "",
        ] {
            assert!(parse_stamp(bad).is_none(), "{bad:?}");
        }
        let mut n = Note::new(seat("w1"), seat("claude"), Kind::Note, "x");
        n.created_at = "aaa\u{e9}105T090000Z".into();
        assert!(
            n.validate().is_err(),
            "a note with a malformed time is refused"
        );
    }

    #[test]
    fn owner_notes() {
        let mut a = Note::new(Seat::owner(), seat("claude"), Kind::Answer, "accept");
        assert!(a.validate().is_ok());
        assert_eq!(a.subject(), "hgl.notes.owner.claude");
        a.recipient = Seat::broadcast();
        assert!(a.validate().is_err(), "owner notes go to one seat");
        let n = Note::new(seat("w1"), seat("claude"), Kind::Note, "x");
        assert_eq!(n.subject(), "hgl.notes.claude");
        for to in [OWNER, CONSOLE] {
            let n = Note::new(seat("w1"), seat(to), Kind::Question, "x");
            assert!(n.validate().is_err(), "{to} has no inbox");
        }
        let t = Note::new(
            Seat::console(),
            seat("claude"),
            Kind::Tick,
            "[console] Tick",
        );
        assert!(t.validate().is_ok());
        let mut a = Note::new(Seat::owner(), seat("claude"), Kind::Answer, "accept");
        let plain = a.msg_id();
        a.by = Some("HPH".into());
        assert!(a.validate().is_ok());
        assert_ne!(a.msg_id(), plain, "the writer is part of the envelope");
        for ok in ["This Dude", "H", "O'Neil-Smith Jr.", "x_y", "Zoë"] {
            a.by = Some(ok.into());
            assert!(a.validate().is_ok(), "{ok}");
        }
        for bad in ["", " Lead", "Trail ", "a\tb", "a@b", &"x".repeat(32)] {
            a.by = Some(bad.into());
            assert!(a.validate().is_err(), "{bad:?}");
        }
        assert_eq!(handle_key("This  Dude"), handle_key("this dude"));
        let mut n = Note::new(seat("w1"), seat("claude"), Kind::Note, "x");
        n.by = Some("HPH".into());
        assert!(n.validate().is_err(), "only owner notes carry `by`");
        assert!(Seat::owner().is_reserved() && Seat::broadcast().is_reserved());
        assert!(!seat("w1").is_reserved());
        assert_eq!(metrics_key("hgl_spec", "20261127"), "hgl_spec.20261127");
    }

    #[test]
    fn note_json_shape() {
        let mut n = Note::new(seat("w4"), seat("claude"), Kind::Note, "hello");
        n.created_at = "20261127T041100Z".into();
        let j: serde_json::Value = serde_json::to_value(&n).unwrap();
        assert_eq!(j["kind"], "note");
        assert_eq!(j["issue"], 0);
        assert!(j.get("head").is_none());
        let back: Note = serde_json::from_value(j).unwrap();
        assert_eq!(back, n);
        assert!(serde_json::from_str::<Note>(r#"{"v":1,"created_at":"x","sender":"BAD","recipient":"a","kind":"note","body":"b"}"#).is_err());
    }

    #[test]
    fn msg_id_is_stable() {
        let mut n = Note::new(seat("w4"), seat("claude"), Kind::Note, "hello");
        n.created_at = "20261127T041100Z".into();
        let id = n.msg_id();
        assert!(id.starts_with("w4-20261127T041100Z-"));
        assert_eq!(id.len(), "w4-20261127T041100Z-".len() + 12);
        assert_eq!(id, n.clone().msg_id());
    }

    #[test]
    fn msg_id_names_the_envelope() {
        let mut n = Note::new(seat("claude"), seat("w1"), Kind::Landed, "[claude] Landed");
        n.created_at = "20261127T041100Z".into();
        n.repo = Some("hgl-compiler".into());
        n.issue = 980;
        let id = n.msg_id();
        let mut ids = vec![id.clone()];
        let variants: [&dyn Fn(&mut Note); 7] = [
            &|n| n.recipient = Seat::broadcast(),
            &|n| n.kind = Kind::Closed,
            &|n| n.repo = Some("hgl_spec".into()),
            &|n| n.issue = 981,
            &|n| n.head = Some("8a5c3d264c2edbbdaa61530d810bff276c3eebba".into()),
            &|n| n.base = Some("01e99ea5e46457bac035ca8a2699b6b6575b32ed".into()),
            &|n| n.body = "[claude] Landed again\n".into(),
        ];
        for change in variants {
            let mut m = n.clone();
            change(&mut m);
            assert!(m.msg_id().starts_with("claude-20261127T041100Z-"));
            ids.push(m.msg_id());
        }
        let mut unique = ids.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), ids.len(), "{ids:?}");
        // No field runs into the next: a repo of "" differs from no repo.
        let mut a = n.clone();
        a.repo = Some(String::new());
        let mut b = n.clone();
        b.repo = None;
        assert_ne!(a.msg_id(), b.msg_id());
        assert_eq!(n.clone().msg_id(), id, "a retry keeps its id");
    }

    #[test]
    fn tree_keys() {
        let t = TaskKey {
            repo: "hgl-compiler".into(),
            issue: 992,
        };
        assert_eq!(
            tree_key("build-1", &seat("w1"), &t, false),
            "build-1.w1.hgl-compiler-992"
        );
        assert_eq!(
            tree_key("build-1", &seat("r1"), &t, true),
            "build-1.r1.hgl-compiler-992-review"
        );
        assert_eq!(land_lock_key("hgl-compiler"), "lock.land.hgl-compiler");
        assert_eq!(seat_lock_key(&seat("w1")), "seat.w1");
        assert_eq!(ended_key(&seat("w1"), &t), "w1.hgl-compiler-992");
    }

    /// hgl-ai#51: a stale listing merged with the fresher registered record loses nothing.
    #[test]
    fn a_stale_tree_record_keeps_the_held_records_fresher_fields() {
        let listed = TreeRecord {
            host: "build-1".into(),
            seat: seat("w1"),
            task: TaskKey {
                repo: "demo".into(),
                issue: 41,
            },
            review: false,
            path: "work/w1/demo-41".into(),
            branch: Some("codex/q41-x".into()),
            created_at: "20261127T083000Z".into(),
            size_bytes: 7,
            families: vec![Family::Gpt],
            class: Some(TaskClass::Simple),
            class_seq: Some(3),
            class_stream: None,
            created_stream: None,
            seq: Some(3),
            notes_stream: None,
            handoff_seq: Some(3),
            assign_seq: Some(3),
            assign_done_stream: None,
            assign_done_seq: None,
            sequence_start: None,
        };
        let mut held = listed.clone();
        let reused = TreeRecord {
            seq: Some(40),
            created_stream: Some(10),
            notes_stream: Some(20),
            handoff_seq: Some(1),
            class_stream: Some(10),
            class_seq: Some(40),
            ..listed.clone()
        };
        let fresh = TreeRecord {
            created_stream: Some(20),
            notes_stream: Some(20),
            ..listed.clone()
        };
        let escalated = TreeRecord {
            handoff_seq: Some(2),
            class: Some(TaskClass::Complex),
            class_stream: Some(20),
            class_seq: Some(2),
            ..reused.clone()
        };
        let legacy = TreeRecord {
            notes_stream: Some(10),
            handoff_seq: Some(40),
            class_stream: None,
            ..reused.clone()
        };
        let delayed = TreeRecord {
            class_stream: Some(10),
            class_seq: Some(39),
            class: Some(TaskClass::Complex),
            ..legacy.clone()
        };
        for (mut a, b) in [(legacy.clone(), &delayed), (delayed.clone(), &legacy)] {
            a.merge_held(b);
            assert_eq!(
                (a.class, a.class_stream, a.class_seq),
                (Some(TaskClass::Simple), Some(10), Some(40))
            );
        }
        for (earlier, later) in [
            (&reused, &fresh),
            (&reused, &escalated),
            (&legacy, &escalated),
        ] {
            for (mut a, b) in [(earlier.clone(), later), (later.clone(), earlier)] {
                a.merge_held(b);
                assert_eq!(&a, later);
            }
        }
        held.families = vec![Family::Claude, Family::Gpt];
        held.class = Some(TaskClass::Standard);
        held.class_seq = Some(9);
        held.handoff_seq = Some(9);
        held.assign_done_seq = Some(3);
        held.sequence_start = Some(Box::new(SequenceAdmission {
            seq: 9,
            message_id: "sequence-start/fixture/g1/B/w1".into(),
            ordinal: 1,
        }));
        held.size_bytes = 1;

        let mut m = listed.clone();
        m.merge_held(&held);
        assert_eq!(m.families, [Family::Gpt, Family::Claude]);
        assert_eq!((m.class, m.class_seq), (Some(TaskClass::Standard), Some(9)));
        assert_eq!(m.handoff_seq, Some(9));
        assert_eq!(m.assign_done_seq, Some(3));
        assert_eq!(m.sequence_start, held.sequence_start);
        assert_eq!(m.size_bytes, 7, "the listing measures the size");

        // A higher sequence on a retired stream never inherits the new
        // Sendback's origin, in either merge direction.
        let mut prior = held.clone();
        prior.notes_stream = Some(10);
        prior.assign_done_stream = Some(10);
        let mut next = held.clone();
        next.notes_stream = Some(20);
        next.handoff_seq = Some(1);
        next.assign_seq = None;
        next.assign_done_seq = None;
        for (mut a, b) in [(prior.clone(), &next), (next.clone(), &prior)] {
            a.merge_held(b);
            assert_eq!(
                (a.notes_stream, a.handoff_seq, a.assign_seq),
                (Some(20), Some(1), None)
            );
            assert_eq!(
                (a.assign_done_stream, a.assign_done_seq),
                (Some(10), Some(3))
            );
        }
        next.assign_done_stream = Some(20);
        next.assign_done_seq = Some(2);
        for (mut a, b) in [(prior.clone(), &next), (next.clone(), &prior)] {
            a.merge_held(b);
            assert_eq!(
                (a.assign_done_stream, a.assign_done_seq),
                (Some(20), Some(2))
            );
        }

        // A reused tree admits C on a replacement stream. B's delayed
        // report and a subsequent refresh must both preserve C.
        for seq in [2, 9] {
            let mut current = held.clone();
            current.sequence_start = Some(Box::new(SequenceAdmission {
                seq,
                message_id: "sequence-start/fixture/g1/C/w1".into(),
                ordinal: 2,
            }));
            let mut delayed = held.clone();
            delayed.merge_held(&current);
            assert_eq!(delayed.sequence_start, current.sequence_start);
            let mut refresh = current.clone();
            refresh.merge_held(&delayed);
            assert_eq!(refresh.sequence_start, current.sequence_start);
        }

        // A fresher listing is kept whole.
        let mut m = held.clone();
        m.merge_held(&listed);
        assert_eq!(m, held);

        // Of two trees made at this path, the later made is kept whole, either way.
        let mut older = held.clone();
        older.seq = Some(1);
        older.handoff_seq = Some(20);
        let mut m = listed.clone();
        m.merge_held(&older);
        assert_eq!(m, listed, "a newer listing replaces an older tree's record");
        let mut newer = held.clone();
        newer.seq = Some(20);
        newer.created_at = "20261127T090000Z".into();
        let mut m = listed.clone();
        m.merge_held(&newer);
        assert_eq!(m, newer, "a stale listing keeps the newer tree's record");
        // Same seq, later made.
        let mut later = listed.clone();
        later.created_at = "20261127T090000Z".into();
        let mut m = listed.clone();
        m.merge_held(&later);
        assert_eq!(m, later);

        // A record of another key changes nothing.
        for other in [
            TreeRecord {
                review: true,
                ..newer.clone()
            },
            TreeRecord {
                seat: seat("w2"),
                ..newer.clone()
            },
            TreeRecord {
                host: "build-2".into(),
                ..held.clone()
            },
        ] {
            let mut m = listed.clone();
            m.merge_held(&other);
            assert_eq!(m, listed, "{}", other.key());
        }

        // With no class sequence on either side, the held class stays.
        let (mut a, mut b) = (listed.clone(), listed.clone());
        a.class_seq = None;
        b.class_seq = None;
        a.class = None;
        b.class = Some(TaskClass::Complex);
        let mut m = a.clone();
        m.merge_held(&b);
        assert_eq!((m.class, m.class_seq), (Some(TaskClass::Complex), None));
        a.class = Some(TaskClass::Simple);
        let mut m = a.clone();
        m.merge_held(&b);
        assert_eq!(m.class, Some(TaskClass::Complex));
        let mut m = b.clone();
        m.merge_held(&TreeRecord {
            class: None,
            ..b.clone()
        });
        assert_eq!(m.class, Some(TaskClass::Complex), "not erased");
        // A set sequence outranks none, either way.
        let mut m = a.clone();
        m.merge_held(&TreeRecord {
            class_seq: Some(2),
            class: Some(TaskClass::Standard),
            ..b.clone()
        });
        assert_eq!((m.class, m.class_seq), (Some(TaskClass::Standard), Some(2)));
        let mut m = TreeRecord {
            class_seq: Some(2),
            class: Some(TaskClass::Standard),
            ..a.clone()
        };
        m.merge_held(&b);
        assert_eq!((m.class, m.class_seq), (Some(TaskClass::Standard), Some(2)));
    }
}
