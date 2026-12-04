//! The timer service's wire records, names, limits and signing domains
//! (docs/design.md §10.3, §10.6; TIMER-4, TIMER-7, TIMER-16). Pure: no I/O and no
//! clock; a time is passed in.
//!
//! The three signing domains each cover the fields the design lists:
//! - a **request** is the note header of docs/protocol.md §1 over the request: the
//!   domain, the signing time, the request id as the message id and the exact JSON
//!   payload (TIMER-4);
//! - a **fire** is the same encoding with TIMER-7's fire message id;
//! - a **timer note** signs the domain, the timer's id, `gen`, `seq`, the recipient
//!   and the registrant, each followed by NUL, then the time, message id and payload
//!   as in docs/protocol.md §1 (§10.6).

use std::fmt;
use std::str::FromStr;
use std::sync::LazyLock;

use nkeys::KeyPair;
use regex::Regex;
use serde::{Deserialize, Serialize};

use super::fire::{Created, Gen, REQUEST_VALID};
use super::schedule::Secs;
use crate::ProtoError;

// ---- Limits (TIMER-16) --------------------------------------------------------------

/// Live timers per seat (TIMER-16).
pub const SEAT_TIMER_LIMIT: usize = 16;
/// The shortest period a seat's timer may have: 5 min.
pub const MIN_SEAT_PERIOD: Secs = 300;
/// The shortest period a service's timer may have: 10 s.
pub const MIN_SERVICE_PERIOD: Secs = 10;
/// The most a note body may hold: 4 KiB.
pub const BODY_MAX: usize = 4096;
/// The most a `call`'s `data` may hold: 1 KiB.
pub const DATA_MAX: usize = 1024;
/// The generator's heartbeat period (§10.3).
pub const HB_EVERY: Secs = 30;

// ---- Names (§10.3) ------------------------------------------------------------------

static TIMER_NAME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9_=-]{0,63}$").unwrap());

/// A timer's name within its owner: one token, at most 64 characters (§10.3).
/// `train-<repo>` comes from [`super::train_timer_name`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct TimerName(String);

impl TimerName {
    pub fn new(s: impl Into<String>) -> Result<Self, ProtoError> {
        let s = s.into();
        if TIMER_NAME_RE.is_match(&s) {
            Ok(TimerName(s))
        } else {
            Err(ProtoError::TimerName(s))
        }
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for TimerName {
    type Error = ProtoError;
    fn try_from(s: String) -> Result<Self, ProtoError> {
        TimerName::new(s)
    }
}

impl From<TimerName> for String {
    fn from(n: TimerName) -> String {
        n.0
    }
}

impl FromStr for TimerName {
    type Err = ProtoError;
    fn from_str(s: &str) -> Result<Self, ProtoError> {
        TimerName::new(s)
    }
}

impl fmt::Display for TimerName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A timer's id in a note's record and signature: `timer.<owner>.<name>`.
pub fn timer_id(owner: &str, name: &str) -> String {
    format!("timer.{owner}.{name}")
}

// ---- Records the slice adds (§10.3) --------------------------------------------------

/// `HGL_TIMERS/act.<user>` (TIMER-16): the actions a service accepts in a `call`
/// registered for it, e.g. the train runner's `step <repo>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub struct Act {
    pub actions: Vec<String>,
}

/// `HGL_TIMERS/hb` (§10.3): the generator's heartbeat, every 30 s.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub struct Hb {
    /// The generator's instance: host and process id.
    pub instance: String,
    /// The token of `HGL_LOCKS/timer.generator` it holds.
    pub lease: u64,
    /// TIMER-20: the stream and its consumers are provisioned.
    pub ready: bool,
    /// The stream's creation time, the first half of every generation.
    pub created: Created,
    /// Counts of timers, armed and overdue (TIMER-14).
    pub timers: u64,
    pub armed: u64,
    pub overdue: u64,
}

// ---- Signing domains (§10.6, TIMER-4) -------------------------------------------------

/// The request domain: the signature of the note header (docs/protocol.md §1) over
/// the request, the request id as its message id.
pub const REQUEST_DOMAIN: &[u8] = b"hgl-ai timer request v1\0";
/// The fire domain: the same encoding with TIMER-7's fire message id.
pub const FIRE_DOMAIN: &[u8] = b"hgl-ai timer fire v1\0";
/// The timer note domain (§10.6).
pub const NOTE_DOMAIN: &[u8] = b"hgl-ai timer note v1\0";

/// The §1 tail of a domain: the signing time (i64 big-endian), the message id's byte
/// length (u64 big-endian) and that id, then the exact JSON payload.
fn signed_tail(issued: Secs, id: &str, payload: &[u8]) -> Vec<u8> {
    [
        &issued.to_be_bytes(),
        &(id.len() as u64).to_be_bytes(),
        id.as_bytes(),
        payload,
    ]
    .concat()
}

/// The bytes a request signature covers (TIMER-4).
pub fn request_signed_bytes(id: &str, issued: Secs, payload: &[u8]) -> Vec<u8> {
    [REQUEST_DOMAIN, &signed_tail(issued, id, payload)].concat()
}

/// The bytes a fire signature covers.
pub fn fire_signed_bytes(id: &str, issued: Secs, payload: &[u8]) -> Vec<u8> {
    [FIRE_DOMAIN, &signed_tail(issued, id, payload)].concat()
}

/// The fields a timer note signature covers besides the §1 tail (§10.6): the timer's
/// id, `gen`, `seq`, the recipient and the registrant, each followed by NUL.
#[derive(Debug, Clone, Copy)]
pub struct NoteDomain<'a> {
    pub id: &'a str,
    pub r#gen: &'a Gen,
    pub seq: u64,
    pub recipient: &'a str,
    pub registrant: &'a str,
}

/// The bytes a timer note signature covers (§10.6): the domain and [`NoteDomain`]'s
/// fields, then the time, the note's message id and the payload.
pub fn note_signed_bytes(
    f: &NoteDomain<'_>,
    issued: Secs,
    msg_id: &str,
    payload: &[u8],
) -> Vec<u8> {
    let g = f.r#gen.to_string();
    let seq = f.seq.to_string();
    let fields = [
        NOTE_DOMAIN,
        f.id.as_bytes(),
        b"\0",
        g.as_bytes(),
        b"\0",
        seq.as_bytes(),
        b"\0",
        f.recipient.as_bytes(),
        b"\0",
        f.registrant.as_bytes(),
        b"\0",
    ]
    .concat();
    [fields.as_slice(), &signed_tail(issued, msg_id, payload)].concat()
}

/// Signs the bytes a domain covers, as the §1 header: the signing time, a dot, the hex
/// Ed25519 signature.
fn sign(key: &KeyPair, bytes: &[u8], issued: Secs) -> Result<String, String> {
    key.sign(bytes)
        .map(|sig| format!("{issued}.{}", hex::encode(sig)))
        .map_err(|e| format!("cannot sign: {e}"))
}

/// Verifies a §1 header over the bytes the closure rebuilds from its issued time.
fn verify(key: &KeyPair, header: &str, bytes: impl FnOnce(Secs) -> Vec<u8>) -> bool {
    let Some((stamp, sig)) = header.split_once('.') else {
        return false;
    };
    let Ok(issued) = stamp.parse::<Secs>() else {
        return false;
    };
    if sig.len() != 128 {
        return false;
    }
    let Ok(sig) = hex::decode(sig) else {
        return false;
    };
    key.verify(&bytes(issued), &sig).is_ok()
}

/// Signs a request: `id` is the request id, the payload the exact request JSON.
pub fn request_sign(
    key: &KeyPair,
    id: &str,
    issued: Secs,
    payload: &[u8],
) -> Result<String, String> {
    sign(key, &request_signed_bytes(id, issued, payload), issued)
}

/// Verifies a request signature; the header carries the issued time.
pub fn request_verify(key: &KeyPair, id: &str, payload: &[u8], header: &str) -> bool {
    verify(key, header, |issued| {
        request_signed_bytes(id, issued, payload)
    })
}

/// Signs a fire: `id` is TIMER-7's fire message id, the payload the fire JSON.
pub fn fire_sign(key: &KeyPair, id: &str, issued: Secs, payload: &[u8]) -> Result<String, String> {
    sign(key, &fire_signed_bytes(id, issued, payload), issued)
}

/// Verifies a fire signature; the header carries the issued time.
pub fn fire_verify(key: &KeyPair, id: &str, payload: &[u8], header: &str) -> bool {
    verify(key, header, |issued| fire_signed_bytes(id, issued, payload))
}

/// Signs a timer note for one recipient (§10.6). `f.registrant` is the timer's owner,
/// `msg_id` the note's per-recipient message id (TIMER-7).
pub fn note_sign(
    key: &KeyPair,
    f: &NoteDomain<'_>,
    issued: Secs,
    msg_id: &str,
    payload: &[u8],
) -> Result<String, String> {
    sign(key, &note_signed_bytes(f, issued, msg_id, payload), issued)
}

/// Verifies a timer note signature; the header carries the issued time.
pub fn note_verify(
    key: &KeyPair,
    f: &NoteDomain<'_>,
    msg_id: &str,
    payload: &[u8],
    header: &str,
) -> bool {
    verify(key, header, |issued| {
        note_signed_bytes(f, issued, msg_id, payload)
    })
}

/// TIMER-4: a signed request is valid 30 min from its signing time.
pub fn request_expired(issued: Secs, now: Secs) -> bool {
    now - issued > REQUEST_VALID
}

impl super::fire::FireMsg {
    /// The wire checks a receiver applies to a fire (§10.3): the name is a timer name
    /// and the data is at most 1 KiB.
    pub fn check(&self) -> Result<(), String> {
        TimerName::new(&self.name).map_err(|e| e.to_string())?;
        if self.data.len() > DATA_MAX {
            return Err(format!(
                "call data is {} bytes; at most {DATA_MAX}",
                self.data.len()
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::fire::*;
    use super::super::schedule::{Level, Schedule};
    use super::*;

    fn a_gen() -> Gen {
        Gen { created: 7, rev: 3 }
    }

    fn note<'a>(g: &'a Gen, id: &'a str, seq: u64, recipient: &'a str) -> NoteDomain<'a> {
        NoteDomain {
            id,
            r#gen: g,
            seq,
            recipient,
            registrant: "train",
        }
    }

    #[test]
    fn timer_names_validate() {
        for name in [
            "a".to_string(),
            "train-hgl-ai".to_string(),
            "train-hgl=2ecore".to_string(),
            "check_blocked_seat_=_or-".to_string(),
            "under_score".to_string(),
            "x".repeat(64),
        ] {
            let n = TimerName::new(name.clone()).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(n.as_str(), name.as_str());
            assert_eq!(n.to_string(), name);
        }
        for name in [
            String::new(),
            "A".to_string(),
            ".hidden".to_string(),
            "-lead".to_string(),
            "=lead".to_string(),
            "has space".to_string(),
            "x".repeat(65),
        ] {
            assert!(TimerName::new(&name).is_err(), "{name:?}");
        }
    }

    #[test]
    fn limits_hold() {
        assert_eq!(SEAT_TIMER_LIMIT, 16);
        assert_eq!(MIN_SEAT_PERIOD, 300);
        assert_eq!(MIN_SERVICE_PERIOD, 10);
        assert_eq!(BODY_MAX, 4096);
        assert_eq!(DATA_MAX, 1024);
        assert_eq!(HB_EVERY, 30);
        assert_eq!(REQUEST_VALID, 1800);
    }

    #[test]
    fn every_wire_record_round_trips_as_json() {
        let request = Request {
            key: ReqKey {
                requester: "controller-timer".into(),
                id: "r1".into(),
            },
            owner: "train".into(),
            signer: "controller-timer".into(),
            signed_at: 1_000_000,
            command: Command::Put {
                r#gen: Some(a_gen()),
                spec: Spec {
                    schedule: Schedule::After {
                        period: 180,
                        first: 30,
                    },
                    delivery: Delivery::Call {
                        data: "step hgl-ai".into(),
                    },
                    max_run: 100,
                    not_after: 40,
                    misfire: Misfire::Once,
                    grace: 600,
                },
            },
        };
        let json = serde_json::to_string(&request).unwrap();
        assert!(json.contains("\"owner\":\"train\""), "{json}");
        assert_eq!(serde_json::from_str::<Request>(&json).unwrap(), request);

        let fire = FireMsg {
            owner: "train".into(),
            name: "train-hgl-ai".into(),
            r#gen: a_gen(),
            seq: 1,
            due: 1_000_030,
            not_after: 1_000_070,
            data: "step hgl-ai".into(),
        };
        let json = serde_json::to_string(&fire).unwrap();
        assert_eq!(serde_json::from_str::<FireMsg>(&json).unwrap(), fire);

        let result = ReqResult {
            answer: Answer::Admitted {
                r#gen: a_gen(),
                seq: 1,
                n: 1,
                start_within: 30,
            },
            at: 1_000_031,
        };
        let json = serde_json::to_string(&result).unwrap();
        assert_eq!(serde_json::from_str::<ReqResult>(&json).unwrap(), result);

        let def = Def {
            r#gen: a_gen(),
            spec: Spec {
                schedule: Schedule::Every {
                    period: 300,
                    offset: 0,
                },
                delivery: Delivery::Note {
                    to: NoteTarget::Seat("w27".into()),
                    body: "check the blocked seat".into(),
                },
                max_run: 60,
                not_after: 30,
                misfire: Misfire::Skip,
                grace: 0,
            },
            at: 1_000_000,
            last_request: Some(Marker {
                key: ReqKey {
                    requester: "controller-timer".into(),
                    id: "r1".into(),
                },
                answer: Answer::Accepted { r#gen: a_gen() },
                at: 1_000_000,
            }),
            signer: "controller-timer".into(),
        };
        let json = serde_json::to_string(&def).unwrap();
        assert!(json.contains("\"signer\":\"controller-timer\""), "{json}");
        assert_eq!(serde_json::from_str::<Def>(&json).unwrap(), def);

        let win = Win {
            r#gen: a_gen(),
            level: Level {
                active: true,
                since: Some(0),
                until: Some(3600),
            },
        };
        let json = serde_json::to_string(&win).unwrap();
        assert_eq!(serde_json::from_str::<Win>(&json).unwrap(), win);

        let act = Act {
            actions: vec!["step <repo>".into(), "probe".into()],
        };
        let json = serde_json::to_string(&act).unwrap();
        assert_eq!(serde_json::from_str::<Act>(&json).unwrap(), act);

        let hb = Hb {
            instance: "linux192:42".into(),
            lease: 1,
            ready: true,
            created: 7,
            timers: 12,
            armed: 11,
            overdue: 1,
        };
        let json = serde_json::to_string(&hb).unwrap();
        assert_eq!(serde_json::from_str::<Hb>(&json).unwrap(), hb);

        // `st` is slice 1's; a full sample round trips too.
        let st = St {
            r#gen: a_gen(),
            owner: "train".into(),
            schedule: "after 3m".into(),
            life: Life::Live,
            phase: Phase::Running,
            next: Some(1_000_180),
            seq: 1,
            fire: Some(InFlight {
                seq: 1,
                due: 1_000_030,
                fired_at: 1_000_031,
                deadline: 1_000_131,
                not_after: 1_000_071,
                report_by: None,
                claimed_at: Some(1_000_032),
                admits: 1,
                scheduled: false,
                recipients: vec![],
            }),
            prev: None,
            queued: None,
            request: None,
            recent: vec![Entry {
                r#gen: a_gen(),
                seq: 1,
                due: 1_000_030,
                fired_at: 1_000_031,
                status: Status::Ok,
                timed_out: false,
                report: Some(Report {
                    outcome: Outcome::Ok,
                    exit: Some(0),
                    ms: 5,
                    detail: "landed".into(),
                }),
                done_at: Some(1_000_140),
                late: false,
                stream_seqs: vec![],
            }],
            fails: 0,
            fails_since: None,
            misses: 0,
            paused_until: None,
            stale_reports: 0,
        };
        let json = serde_json::to_string(&st).unwrap();
        assert!(json.contains("\"gen\":"), "{json}");
        assert_eq!(serde_json::from_str::<St>(&json).unwrap(), st);
    }

    #[test]
    fn fire_and_note_message_ids_name_the_timer_and_the_recipient() {
        let fire = FireMsg {
            owner: "train".into(),
            name: "train-hgl-ai".into(),
            r#gen: a_gen(),
            seq: 1,
            due: 1_000_030,
            not_after: 1_000_070,
            data: String::new(),
        };
        assert_eq!(fire.msg_id(), "timer.train.train-hgl-ai.g7-3.1");
        let note = Publish::Note {
            recipient: "w27".into(),
            fire: fire.clone(),
        };
        assert_eq!(note.msg_id(), "timer.train.train-hgl-ai.g7-3.1.w27");
        assert_eq!(
            Publish::Fire(fire).msg_id(),
            "timer.train.train-hgl-ai.g7-3.1"
        );
    }

    #[test]
    fn a_signature_of_one_domain_is_refused_in_another() {
        let key = KeyPair::new_user();
        let payload = br#"{"put":true}"#;
        let id = "timer.train.train-hgl-ai.g7-3.1";
        let req = request_sign(&key, "r1", 1_000_000, payload).unwrap();
        let fire = fire_sign(&key, id, 1_000_000, payload).unwrap();
        let g = a_gen();
        let tid = timer_id("train", "train-hgl-ai");
        let f = note(&g, &tid, 1, "w27");
        let msg = format!("{id}.w27");
        let note = note_sign(&key, &f, 1_000_000, &msg, payload).unwrap();
        // Each verifies in its own domain ...
        assert!(request_verify(&key, "r1", payload, &req));
        assert!(fire_verify(&key, id, payload, &fire));
        assert!(note_verify(&key, &f, &msg, payload, &note));
        // ... and is refused in the other two.
        assert!(!fire_verify(&key, "r1", payload, &req));
        assert!(!note_verify(&key, &f, "r1", payload, &req));
        assert!(!request_verify(&key, "r1", payload, &fire));
        assert!(!note_verify(&key, &f, id, payload, &fire));
        assert!(!request_verify(&key, "r1", payload, &note));
        assert!(!fire_verify(&key, id, payload, &note));
        // Another key and a changed payload are refused.
        let other = KeyPair::new_user();
        assert!(!request_verify(&other, "r1", payload, &req));
        assert!(!request_verify(&key, "r1", br#"{"put":false}"#, &req));
        // A signature without a time or a signature part is refused.
        assert!(!request_verify(&key, "r1", payload, "abc"));
        assert!(!request_verify(&key, "r1", payload, "abc.zz"));
    }

    #[test]
    fn a_note_signature_binds_recipient_registrant_gen_and_seq() {
        let key = KeyPair::new_user();
        let payload = br#"{"note":1}"#;
        let g = a_gen();
        let id = timer_id("train", "train-hgl-ai");
        let f = note(&g, &id, 1, "w27");
        let msg = "timer.train.train-hgl-ai.g7-3.1.w27";
        let header = note_sign(&key, &f, 1_000_000, msg, payload).unwrap();
        assert!(note_verify(&key, &f, msg, payload, &header));
        // Each field is covered: moving one refuses the signature.
        assert!(!note_verify(
            &key,
            &note(&g, &id, 1, "w28"),
            msg,
            payload,
            &header
        ));
        assert!(!note_verify(
            &key,
            &note(&g, &id, 2, "w27"),
            msg,
            payload,
            &header
        ));
        assert!(!note_verify(
            &key,
            &note(&g, &timer_id("train", "other"), 1, "w27"),
            msg,
            payload,
            &header
        ));
        let other_gen = Gen { created: 7, rev: 4 };
        assert!(!note_verify(
            &key,
            &note(&other_gen, &id, 1, "w27"),
            msg,
            payload,
            &header
        ));
        assert!(!note_verify(
            &key,
            &NoteDomain {
                registrant: "screen",
                ..f
            },
            msg,
            payload,
            &header
        ));
    }

    #[test]
    fn a_request_is_valid_for_30_minutes() {
        let key = KeyPair::new_user();
        let payload = br#"{"cmd":"pause"}"#;
        let header = request_sign(&key, "r1", 1_000_000, payload).unwrap();
        assert_eq!(header.split('.').next(), Some("1000000"));
        assert!(request_verify(&key, "r1", payload, &header));
        // The header's time is covered: changing it refuses the signature.
        let reissued = request_sign(&key, "r1", 1_000_001, payload).unwrap();
        assert!(request_verify(&key, "r1", payload, &reissued));
        assert!(!request_verify(
            &key,
            "r1",
            payload,
            &format!("1000002.{}", &header[8..])
        ));
        // Valid 30 min from its signing time, refused after (TIMER-4).
        assert!(!request_expired(1_000_000, 1_000_000 + REQUEST_VALID));
        assert!(request_expired(1_000_000, 1_000_000 + REQUEST_VALID + 1));
    }

    #[test]
    fn an_over_long_data_or_body_is_refused() {
        let base = Spec {
            schedule: Schedule::After {
                period: 180,
                first: 30,
            },
            delivery: Delivery::Call {
                data: "x".repeat(DATA_MAX),
            },
            max_run: 100,
            not_after: 40,
            misfire: Misfire::Once,
            grace: 600,
        };
        assert!(base.check().is_ok(), "1 KiB of data is the bound");
        let mut over = base.clone();
        over.delivery = Delivery::Call {
            data: "x".repeat(DATA_MAX + 1),
        };
        assert!(over.check().is_err(), "over-long data refused");
        let note = Spec {
            delivery: Delivery::Note {
                to: NoteTarget::Seat("w27".into()),
                body: "y".repeat(BODY_MAX),
            },
            ..base.clone()
        };
        assert!(note.check().is_ok(), "4 KiB of body is the bound");
        let mut over = note;
        over.delivery = Delivery::Note {
            to: NoteTarget::Seat("w27".into()),
            body: "y".repeat(BODY_MAX + 1),
        };
        assert!(over.check().is_err(), "over-long body refused");

        // The fire a receiver checks: the name and the data bound.
        let fire = FireMsg {
            owner: "train".into(),
            name: "train-hgl-ai".into(),
            r#gen: a_gen(),
            seq: 1,
            due: 1_000_030,
            not_after: 1_000_070,
            data: "x".repeat(DATA_MAX + 1),
        };
        assert!(fire.check().is_err());
        let bad_name = FireMsg {
            name: "Train-Hgl".into(),
            data: String::new(),
            ..fire
        };
        assert!(bad_name.check().is_err());
    }
}
