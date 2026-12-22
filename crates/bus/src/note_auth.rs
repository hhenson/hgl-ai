//! Restricted clients authenticate the bytes JetStream stored. The hub ACL
//! authenticates the owner subject. Ordinary subjects identify recipients only.
use std::collections::BTreeMap;

use async_nats::HeaderMap;
use hgl_ai_config::Config;
use hgl_ai_proto::{Kind, Note, Seat};
use nkeys::KeyPair;

use super::{BusError, Result};

pub(super) const SIGNATURE: &str = "Hgl-Note-Signature";
pub(super) const SIGNER: &str = "Hgl-Note-Signer";
pub(super) const ORIGINAL_KEY: &str = "Hgl-Original-Key";
const FORWARD_DOMAIN: &[u8] = b"hgl-ai routed note v1\0";
const DOMAIN: &[u8] = b"hgl-ai note v1\0";

fn signed_bytes(id: &str, issued: i64, payload: &[u8], origin: Option<(&Seat, &str)>) -> Vec<u8> {
    let domain = origin.map(|(coord, key)| {
        [
            FORWARD_DOMAIN,
            coord.as_str().as_bytes(),
            b"\0",
            key.as_bytes(),
            b"\0",
        ]
        .concat()
    });
    [
        domain.as_deref().unwrap_or(DOMAIN),
        &issued.to_be_bytes(),
        &(id.len() as u64).to_be_bytes(),
        id.as_bytes(),
        payload,
    ]
    .concat()
}

pub(super) fn sign(
    key: &KeyPair,
    id: &str,
    issued: i64,
    payload: &[u8],
    origin: Option<(&Seat, &str)>,
) -> Result<String> {
    key.sign(&signed_bytes(id, issued, payload, origin))
        .map(|sig| format!("{issued}.{}", hex::encode(sig)))
        .map_err(|_| BusError::Nats("cannot sign the fleet note".into()))
}

/// Authenticate the stored bytes and deduplicated message ID at their hub timestamp.
fn verified(
    key: &KeyPair,
    headers: &HeaderMap,
    payload: &[u8],
    published: i64,
    origin: Option<(&Seat, &str)>,
) -> Option<()> {
    let id = headers.get(async_nats::header::NATS_MESSAGE_ID)?.as_str();
    let (stamp, hex) = headers.get(SIGNATURE)?.as_str().split_once('.')?;
    let issued = stamp.parse::<i64>().ok()?;
    if published.abs_diff(issued) >= super::NOTES_DUPLICATE_WINDOW.as_secs() / 2 || hex.len() != 128
    {
        return None;
    }
    key.verify(
        &signed_bytes(id, issued, payload, origin),
        &hex::decode(hex).ok()?,
    )
    .ok()
}

/// The coordinator can verify possession of this public key. The receiving
/// controller decides which key is authorized for the named sender.
pub(super) fn original_signer(
    headers: &HeaderMap,
    payload: &[u8],
    published: i64,
) -> Option<String> {
    let public = headers.get(SIGNER)?.as_str();
    if public.len() != 56 {
        return None;
    }
    let key = KeyPair::from_public_key(public).ok()?;
    if key.key_pair_type() != nkeys::KeyPairType::User {
        return None;
    }
    verified(&key, headers, payload, published, None)?;
    Some(key.public_key())
}

/// Assignments already carry a signature, but only Ready and Receipt notes carry a
/// signer hint. Verify a handoff against the configured keys without requiring a hint.
pub(super) fn signed_by(public: &str, headers: &HeaderMap, payload: &[u8], published: i64) -> bool {
    KeyPair::from_public_key(public).is_ok_and(|key| {
        key.key_pair_type() == nkeys::KeyPairType::User
            && verified(&key, headers, payload, published, None).is_some()
    })
}

#[derive(Clone)]
pub(super) struct Intake {
    coord: Option<Seat>,
    restricted: Option<std::sync::Arc<Restricted>>,
}

impl Default for Intake {
    fn default() -> Self {
        Self {
            coord: Some(
                Seat::new(&hgl_ai_config::Github::default().coord_seat)
                    .expect("default coordinator seat"),
            ),
            restricted: None,
        }
    }
}

struct Restricted {
    repos: Vec<String>,
    controller: Seat,
    seats: BTreeMap<Seat, KeyPair>,
}

impl Intake {
    pub(super) fn new(cfg: &Config) -> Result<Self> {
        let coord = Seat::new(&cfg.github.coord_seat).ok();
        if coord.is_none() {
            tracing::warn!(
                "invalid github.coord_seat; coordinator-authenticated intake is disabled"
            );
        }
        let Some(policy) = &cfg.single_user else {
            return Ok(Self {
                coord,
                restricted: None,
            });
        };
        Ok(Self {
            coord,
            restricted: Some(std::sync::Arc::new(Restricted {
                repos: cfg.github.repos.clone(),
                controller: cfg.controller()?,
                seats: policy.signing_keys()?,
            })),
        })
    }

    pub(super) fn coord(&self) -> Option<&Seat> {
        self.coord.as_ref()
    }

    /// A digest of every setting that decides whether a note is accepted.
    pub(super) fn id(&self) -> String {
        use sha2::{Digest, Sha256};
        let restricted = self.restricted.as_ref().map(|r| {
            let mut repos: Vec<_> = r.repos.iter().map(|r| r.to_ascii_lowercase()).collect();
            repos.sort_unstable();
            let seats: Vec<_> = r
                .seats
                .iter()
                .map(|(seat, key)| (seat, key.public_key()))
                .collect();
            (repos, &r.controller, seats)
        });
        let rules = serde_json::to_vec(&(&self.coord, restricted)).expect("intake encodes");
        hex::encode(Sha256::digest(rules))
    }

    pub(super) fn permits_sender(&self, repo: &str, sender: &Seat) -> Option<bool> {
        self.restricted.as_ref().map(|policy| {
            policy.seats.contains_key(sender)
                && policy.repos.iter().any(|r| r.eq_ignore_ascii_case(repo))
        })
    }

    pub(super) fn permits_signer(&self, repo: &str, sender: &Seat, public: &str) -> Option<bool> {
        self.restricted.as_ref().map(|policy| {
            policy
                .seats
                .get(sender)
                .is_some_and(|key| key.public_key() == public)
                && policy.repos.iter().any(|r| r.eq_ignore_ascii_case(repo))
        })
    }

    pub(super) fn set_coord(&mut self, coord: Seat) {
        if self.restricted.is_none() {
            self.coord = Some(coord);
        }
    }

    pub(super) fn parse(
        &self,
        subject: &str,
        payload: &[u8],
        headers: Option<&HeaderMap>,
        published: i64,
    ) -> std::result::Result<Note, String> {
        self.parse_delivery(false, subject, payload, headers, published)
    }

    pub(super) fn parse_delivery(
        &self,
        allow_unknown: bool,
        subject: &str,
        payload: &[u8],
        headers: Option<&HeaderMap>,
        published: i64,
    ) -> std::result::Result<Note, String> {
        self.parse_with_provenance(allow_unknown, subject, payload, headers, published)
            .map(|(note, _)| note)
    }

    /// The second result requires a verified sender signature or a verified
    /// coordinator attestation for that sender. It never comes from the wire.
    pub(super) fn parse_with_provenance(
        &self,
        allow_unknown: bool,
        subject: &str,
        payload: &[u8],
        headers: Option<&HeaderMap>,
        published: i64,
    ) -> std::result::Result<(Note, bool), String> {
        let parsed = super::parse_delivery_note(subject, payload, allow_unknown, self.coord());
        let Some(restricted) = &self.restricted else {
            return parsed.map(|note| (note, false));
        };
        let refused = "note refused by single-user intake";
        let note = parsed.map_err(|_| refused)?;
        if note.repo.as_ref().is_some_and(|repo| {
            !restricted
                .repos
                .iter()
                .any(|r| r.eq_ignore_ascii_case(repo))
        }) {
            return Err(refused.into());
        }
        // Hub role-account ACLs authenticate owner notes and the two protected build
        // service subjects ONLY after `parse_delivery_note` validated the actual broker
        // subject, role-specific sender/kind/envelope, and `restricted.repos` above.
        // Ordinary `hgl.notes.<recipient>` notes never inherit this exemption by sender.
        let acl_authenticated = (note.sender.is_owner()
            && subject == note.recipient.owner_subject())
            || subject == note.recipient.builder_subject()
            || subject == note.recipient.build_recovery_subject();
        if !acl_authenticated {
            let key = restricted.seats.get(&note.sender).ok_or(refused)?;
            let headers = headers.ok_or(refused)?;
            if note.sender == Seat::console()
                && (note.kind != Kind::Tick || note.recipient != restricted.controller)
            {
                return Err(refused.into());
            }
            if let Some(origin) = headers.get(ORIGINAL_KEY) {
                if !matches!(note.kind, Kind::Ready | Kind::Receipt)
                    || note.recipient != restricted.controller
                    || note.sender.is_reserved()
                    || origin.as_str() != key.public_key()
                {
                    return Err(refused.into());
                }
                let coord = self.coord().ok_or(refused)?;
                let coord_key = restricted.seats.get(coord).ok_or(refused)?;
                verified(
                    coord_key,
                    headers,
                    payload,
                    published,
                    Some((coord, origin.as_str())),
                )
                .ok_or(refused)?;
            } else {
                verified(key, headers, payload, published, None).ok_or(refused)?;
            }
        }
        Ok((note, !acl_authenticated))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_config::SingleUser;
    use hgl_ai_proto::Kind;

    #[test]
    fn reviewer_provenance_requires_a_configured_signer_even_on_forwarding() {
        let mut cfg = Config::new("test");
        cfg.github.repos = vec!["alpha".into()];
        let reviewer = Seat::new("r1").unwrap();
        let coord = Seat::new(&cfg.github.coord_seat).unwrap();
        let key = KeyPair::new_user();
        let router = KeyPair::new_user();
        cfg.single_user = Some(SingleUser {
            seat_keys: [
                (reviewer.clone(), key.public_key()),
                (coord.clone(), router.public_key()),
            ]
            .into(),
            ..Default::default()
        });
        let intake = Intake::new(&cfg).unwrap();
        assert_eq!(Intake::default().permits_sender("alpha", &reviewer), None);
        assert_eq!(intake.permits_sender("alpha", &reviewer), Some(true));
        assert_eq!(intake.permits_sender("other", &reviewer), Some(false));
        assert_eq!(
            intake.permits_sender("alpha", &Seat::new("r2").unwrap()),
            Some(false)
        );
        assert_eq!(
            intake.permits_signer("alpha", &coord, &router.public_key()),
            Some(true)
        );
        assert_eq!(
            intake.permits_signer("alpha", &coord, &key.public_key()),
            Some(false)
        );
        assert_eq!(
            intake.permits_signer("other", &coord, &router.public_key()),
            Some(false)
        );
        let mut note = Note::new(reviewer, cfg.controller().unwrap(), Kind::Receipt, "review");
        note.head = Some("a".repeat(40));
        note.receipt_identity = Some((
            hgl_ai_proto::Role::Reviewer,
            "gpt".into(),
            "gpt-6.2-sol".into(),
        ));
        let payload = serde_json::to_vec(&note).unwrap();
        let id = note.msg_id();
        let mut headers = HeaderMap::new();
        let at = 120_000;
        headers.insert(async_nats::header::NATS_MESSAGE_ID, id.as_str());
        headers.insert(SIGNATURE, sign(&key, &id, at, &payload, None).unwrap());
        let parse = |i: &Intake, h: &HeaderMap| {
            i.parse_with_provenance(false, &note.subject(), &payload, Some(h), at)
                .map(|(_, verified)| verified)
        };
        assert_eq!(parse(&Intake::default(), &headers), Ok(false));
        assert_eq!(parse(&intake, &headers), Ok(true));
        headers.insert(SIGNATURE, sign(&router, &id, at, &payload, None).unwrap());
        assert!(parse(&intake, &headers).is_err());
        let public = key.public_key();
        headers.insert(ORIGINAL_KEY, public.as_str());
        headers.insert(
            SIGNATURE,
            sign(&router, &id, at, &payload, Some((&coord, &public))).unwrap(),
        );
        assert_eq!(parse(&intake, &headers), Ok(true));
        headers.insert(ORIGINAL_KEY, "unverified");
        assert!(parse(&intake, &headers).is_err());
    }

    #[test]
    fn the_intake_id_changes_with_each_rule_and_not_with_their_order() {
        let key = |n: u8| {
            KeyPair::new_from_raw(nkeys::KeyPairType::User, [n; 32])
                .unwrap()
                .public_key()
        };
        let mut cfg = Config::new("client");
        cfg.github.repos = vec!["alpha".into(), "beta".into()];
        let id = |cfg: &Config| Intake::new(cfg).unwrap().id();
        let shared = id(&cfg);
        // Shared intake accepts every repository.
        cfg.github.repos.push("gamma".into());
        assert_eq!(id(&cfg), shared);
        cfg.single_user = Some(SingleUser {
            seat_keys: [(Seat::new("w1").unwrap(), key(1))].into(),
            ..Default::default()
        });
        let mut seen = vec![shared, id(&cfg)];
        cfg.github.repos.reverse();
        cfg.github.repos[0].make_ascii_uppercase();
        assert_eq!(id(&cfg), seen[1]);
        cfg.github.repos.pop();
        seen.push(id(&cfg));
        let keys = &mut cfg.single_user.as_mut().unwrap().seat_keys;
        keys.insert(Seat::new("w2").unwrap(), key(2));
        seen.push(id(&cfg));
        let keys = &mut cfg.single_user.as_mut().unwrap().seat_keys;
        keys.insert(Seat::new("w2").unwrap(), key(3));
        seen.push(id(&cfg));
        cfg.github.controller = "lead".into();
        seen.push(id(&cfg));
        cfg.github.coord_seat = "router".into();
        seen.push(id(&cfg));
        let distinct: std::collections::BTreeSet<_> = seen.iter().collect();
        assert_eq!(distinct.len(), seen.len());
    }

    #[test]
    fn single_user_rejects_unsigned_changed_and_misattributed_payloads() {
        let key = KeyPair::new_user();
        let seat = Seat::new("controller").unwrap();
        let mut cfg = Config::new("client");
        cfg.github.coord_seat = "bad seat".into();
        cfg.github.repos = vec!["sample".into()];
        cfg.single_user = Some(SingleUser {
            seat_keys: [(seat.clone(), key.public_key())].into(),
            ..Default::default()
        });
        let intake = Intake::new(&cfg).unwrap();
        let mut note = Note::new(
            seat,
            Seat::new("worker").unwrap(),
            Kind::Assign,
            "private fixture",
        );
        note.issue = 2;
        note.repo = Some("sample".into());
        let original = serde_json::to_vec(&note).unwrap();
        let mut headers = HeaderMap::new();
        let id = note.msg_id();
        let issued = 120_000;
        headers.insert(async_nats::header::NATS_MESSAGE_ID, id.as_str());
        headers.insert(SIGNATURE, sign(&key, &id, issued, &original, None).unwrap());
        let parse = |n: &Note, h: Option<&HeaderMap>| {
            intake.parse(&n.subject(), &serde_json::to_vec(n).unwrap(), h, issued)
        };
        assert_eq!(parse(&note, Some(&headers)).unwrap(), note);
        assert!(parse(&note, None).is_err());
        assert!(
            intake
                .parse(&note.subject(), &original, Some(&headers), issued + 86_400)
                .is_err()
        );
        let mut replay = headers.clone();
        replay.insert(async_nats::header::NATS_MESSAGE_ID, "another-id");
        assert!(parse(&note, Some(&replay)).is_err());
        note.body.push_str("changed");
        assert_eq!(
            parse(&note, Some(&headers)).unwrap_err(),
            "note refused by single-user intake"
        );
        note.sender = Seat::new("foreign").unwrap();
        headers.insert(
            SIGNATURE,
            sign(&key, &id, issued, &serde_json::to_vec(&note).unwrap(), None).unwrap(),
        );
        assert!(parse(&note, Some(&headers)).is_err());
        note.sender = Seat::owner();
        assert!(
            intake
                .parse(
                    &note.recipient.subject(),
                    &serde_json::to_vec(&note).unwrap(),
                    None,
                    issued
                )
                .is_err()
        );
        assert!(parse(&note, None).is_ok());
        note.repo = Some("foreign/sample".into());
        assert!(parse(&note, None).is_err());
    }

    #[test]
    fn invalid_coordinator_disables_authenticated_forwarding_without_a_default() {
        let sender = Seat::new("worker").unwrap();
        let sender_key = KeyPair::new_user();
        let coord_key = KeyPair::new_user();
        let mut cfg = Config::new("client");
        let coord = Seat::new(&cfg.github.coord_seat).unwrap();
        cfg.single_user = Some(SingleUser {
            seat_keys: [
                (sender.clone(), sender_key.public_key()),
                (coord.clone(), coord_key.public_key()),
            ]
            .into(),
            ..Default::default()
        });
        let configured = Intake::new(&cfg).unwrap();
        cfg.github.coord_seat = "bad seat".into();
        let invalid = Intake::new(&cfg).unwrap();

        let mut note = Note::new(sender, cfg.controller().unwrap(), Kind::Ready, "ready");
        note.head = Some("a".repeat(40));
        let bytes = serde_json::to_vec(&note).unwrap();
        let id = note.msg_id();
        let stamp = 101;
        let origin = sender_key.public_key();
        let mut headers = HeaderMap::new();
        headers.insert(async_nats::header::NATS_MESSAGE_ID, id.as_str());
        headers.insert(ORIGINAL_KEY, origin.as_str());
        headers.insert(
            SIGNATURE,
            sign(&coord_key, &id, stamp, &bytes, Some((&coord, &origin))).unwrap(),
        );
        let subject = note.subject();
        let parse = |intake: &Intake| {
            intake.parse_with_provenance(false, &subject, &bytes, Some(&headers), stamp)
        };
        assert_eq!(parse(&configured).unwrap(), (note, true));
        assert!(parse(&invalid).is_err());
    }
}

#[cfg(test)]
mod future_kinds {
    use super::*;
    #[test]
    fn headless_intake_preserves_unknown_kind_and_checks_the_signed_envelope() {
        let key = KeyPair::new_user();
        let sender = Seat::new("worker").unwrap();
        let mut cfg = Config::new("test");
        cfg.single_user = Some(hgl_ai_config::SingleUser {
            seat_keys: [(sender.clone(), key.public_key())].into(),
            ..Default::default()
        });
        let intake = Intake::new(&cfg).unwrap();
        let note = Note::new(
            sender,
            cfg.controller().unwrap(),
            Kind::Note,
            "action required",
        );
        let mut value = serde_json::to_value(&note).unwrap();
        value["kind"] = "future-kind".into();
        let payload = serde_json::to_vec(&value).unwrap();
        let mut headers = HeaderMap::new();
        let id = "future-event";
        headers.insert(async_nats::header::NATS_MESSAGE_ID, id);
        headers.insert(SIGNATURE, sign(&key, id, 123, &payload, None).unwrap());
        let parse = |allow, subject: &str, headers| {
            intake.parse_delivery(allow, subject, &payload, headers, 123)
        };
        let parsed = parse(true, &note.subject(), Some(&headers)).unwrap();
        assert_eq!(parsed.kind, Kind::Unknown);
        assert!(parsed.body.contains("future-kind"));
        assert!(parsed.body.contains("action required"));
        assert!(parse(false, &note.subject(), Some(&headers)).is_err());
        assert!(parse(true, &note.subject(), None).is_err());
        assert!(parse(true, &note.recipient.owner_subject(), Some(&headers)).is_err());
    }
}

#[cfg(test)]
mod build_protected {
    use super::*;
    use hgl_ai_proto::build::{
        BUILD_RECOVERY_VERSION, BuildJob, BuildRecovery, BuildStatus, Summary, builder_inbox,
    };

    fn sample_job(id: &str, repo: &str, notify: &str) -> BuildJob {
        crate::build_fixture::job(id, repo, notify, Some(notify))
    }

    fn sample_summary(job: &BuildJob, host: &str, status: BuildStatus) -> Summary {
        crate::build_fixture::summary(job, host, status, 100)
    }

    #[test]
    fn intake_matrix_for_protected_builder_and_build_recovery_subjects() {
        let coord = Seat::new("hub-coord").unwrap();
        let mut unrestricted_cfg = Config::new("test");
        unrestricted_cfg.github.coord_seat = coord.to_string();
        let unrestricted = Intake::new(&unrestricted_cfg).unwrap();

        let mut cfg = Config::new("test");
        cfg.github.coord_seat = coord.to_string();
        cfg.github.owner = "acme".into();
        cfg.github.repos = vec!["hgl-ai".into()];
        let worker_key = KeyPair::new_user();
        cfg.single_user = Some(hgl_ai_config::SingleUser {
            seat_keys: [(Seat::new("w18").unwrap(), worker_key.public_key())].into(),
            ..Default::default()
        });
        let restricted = Intake::new(&cfg).unwrap();
        cfg.github.coord_seat = "bad seat".into();
        let invalid_coord = Intake::new(&cfg).unwrap();

        let id = "20261207-120000-abcdef";
        let job = sample_job(id, "hgl-ai", "w18");
        let summary = sample_summary(&job, "lab1", BuildStatus::Pass);
        let mut receipt = Note::new(
            builder_inbox("lab1").unwrap(),
            Seat::new("w18").unwrap(),
            Kind::Receipt,
            serde_json::to_string(&summary).unwrap(),
        );
        receipt.repo = Some("hgl-ai".into());
        receipt.head = Some(job.head.clone());
        receipt.base = job.base.clone();

        let mut alert = Note::new(
            builder_inbox("lab1").unwrap(),
            Seat::new("controller").unwrap(),
            Kind::Note,
            "[builder] refused job",
        );
        alert.repo = Some("hgl-ai".into());

        let expired = BuildRecovery::Expired {
            v: BUILD_RECOVERY_VERSION,
            through: 10,
            from: "lab1".into(),
            job: job.clone(),
            summary: sample_summary(&job, "lab1", BuildStatus::NotRun),
        };
        let mut recovery_expired = Note::new(
            coord.clone(),
            Seat::new("w18").unwrap(),
            Kind::Receipt,
            serde_json::to_string(&expired).unwrap(),
        );
        recovery_expired.repo = Some("hgl-ai".into());
        recovery_expired.head = Some(job.head.clone());
        recovery_expired.base = job.base.clone();
        recovery_expired.issue = job.issue;

        let cref = BuildRecovery::CompletionRef {
            v: BUILD_RECOVERY_VERSION,
            delivery: 10,
            run_rev: 2,
            completion_rev: 3,
            digest: "b".repeat(64),
            host: "lab1".into(),
            job: job.clone(),
        };
        let mut recovery_ref = Note::new(
            coord.clone(),
            job.reply_to.clone(),
            Kind::Receipt,
            serde_json::to_string(&cref).unwrap(),
        );
        recovery_ref.repo = Some("hgl-ai".into());
        recovery_ref.head = Some(job.head.clone());
        recovery_ref.base = job.base.clone();
        recovery_ref.issue = job.issue;

        for mut recovery in [recovery_expired.clone(), recovery_ref.clone()] {
            recovery.sender = Seat::new(&hgl_ai_config::Github::default().coord_seat).unwrap();
            let bytes = serde_json::to_vec(&recovery).unwrap();
            assert!(
                invalid_coord
                    .parse(
                        &recovery.recipient.build_recovery_subject(),
                        &bytes,
                        None,
                        100
                    )
                    .is_err()
            );
        }

        // Valid protected notes accepted by both unrestricted and restricted intake without seat signatures
        for (subject, note) in [
            (receipt.recipient.builder_subject(), &receipt),
            (alert.recipient.builder_subject(), &alert),
            (
                recovery_expired.recipient.build_recovery_subject(),
                &recovery_expired,
            ),
            (
                recovery_ref.recipient.build_recovery_subject(),
                &recovery_ref,
            ),
        ] {
            let bytes = serde_json::to_vec(note).unwrap();
            assert_eq!(
                unrestricted
                    .parse_delivery(true, &subject, &bytes, None, 100)
                    .unwrap(),
                *note
            );
            assert_eq!(
                restricted
                    .parse_delivery(true, &subject, &bytes, None, 100)
                    .unwrap(),
                *note
            );
        }

        // Legacy ordinary notes from builder-* or coord_seat are NEVER exempted from signature checks in restricted mode
        for note in [&receipt, &alert, &recovery_expired] {
            let bytes = serde_json::to_vec(note).unwrap();
            assert!(
                unrestricted
                    .parse_delivery(false, &note.recipient.subject(), &bytes, None, 100)
                    .is_ok()
            );
            assert!(
                restricted
                    .parse_delivery(false, &note.recipient.subject(), &bytes, None, 100)
                    .is_err(),
                "ordinary subject must remain signature-checked for {}",
                note.sender
            );
        }

        // Foreign repo is rejected on protected builder and build-recovery subjects in restricted mode
        let foreign_job = sample_job(id, "foreign-repo", "w18");
        let foreign_summary = sample_summary(&foreign_job, "lab1", BuildStatus::Pass);
        let mut foreign_receipt = Note::new(
            builder_inbox("lab1").unwrap(),
            Seat::new("w18").unwrap(),
            Kind::Receipt,
            serde_json::to_string(&foreign_summary).unwrap(),
        );
        foreign_receipt.repo = Some("foreign-repo".into());
        foreign_receipt.head = Some(foreign_job.head.clone());
        foreign_receipt.base = foreign_job.base.clone();
        assert!(
            restricted
                .parse_delivery(
                    false,
                    &foreign_receipt.recipient.builder_subject(),
                    &serde_json::to_vec(&foreign_receipt).unwrap(),
                    None,
                    100
                )
                .is_err()
        );
        let foreign_expired = BuildRecovery::Expired {
            v: BUILD_RECOVERY_VERSION,
            through: 10,
            from: "lab1".into(),
            job: foreign_job.clone(),
            summary: sample_summary(&foreign_job, "lab1", BuildStatus::NotRun),
        };
        let mut foreign_rec = Note::new(
            coord.clone(),
            Seat::new("w18").unwrap(),
            Kind::Receipt,
            serde_json::to_string(&foreign_expired).unwrap(),
        );
        foreign_rec.repo = Some("foreign-repo".into());
        foreign_rec.head = Some(foreign_job.head.clone());
        foreign_rec.base = foreign_job.base.clone();
        foreign_rec.issue = foreign_job.issue;
        assert!(
            restricted
                .parse_delivery(
                    false,
                    &foreign_rec.recipient.build_recovery_subject(),
                    &serde_json::to_vec(&foreign_rec).unwrap(),
                    None,
                    100
                )
                .is_err()
        );

        // Matrix of invalid envelopes rejected on both unrestricted and restricted intake
        let mut bad_cases: Vec<(String, Vec<u8>)> = vec![
            // Wrong recipient on builder subject
            (
                Seat::new("w99").unwrap().builder_subject(),
                serde_json::to_vec(&receipt).unwrap(),
            ),
            // Broadcast on builder subject
            (
                Seat::broadcast().builder_subject(),
                serde_json::to_vec(&Note::new(
                    builder_inbox("lab1").unwrap(),
                    Seat::broadcast(),
                    Kind::Note,
                    "broadcast",
                ))
                .unwrap(),
            ),
            // Disallowed senders on builder subject (logs-*, r-*, owner, ordinary)
            (
                Seat::new("w18").unwrap().builder_subject(),
                serde_json::to_vec(&Note::new(
                    Seat::new("logs-lab1").unwrap(),
                    Seat::new("w18").unwrap(),
                    Kind::Note,
                    "log",
                ))
                .unwrap(),
            ),
            (
                Seat::new("w18").unwrap().builder_subject(),
                serde_json::to_vec(&Note::new(
                    job.reply_to.clone(),
                    Seat::new("w18").unwrap(),
                    Kind::Note,
                    "reply",
                ))
                .unwrap(),
            ),
            (
                Seat::new("w18").unwrap().builder_subject(),
                serde_json::to_vec(&Note::new(
                    Seat::owner(),
                    Seat::new("w18").unwrap(),
                    Kind::Note,
                    "owner",
                ))
                .unwrap(),
            ),
            (
                Seat::new("w18").unwrap().builder_subject(),
                serde_json::to_vec(&Note::new(
                    Seat::new("w18").unwrap(),
                    Seat::new("w18").unwrap(),
                    Kind::Note,
                    "seat",
                ))
                .unwrap(),
            ),
            // Disallowed kind on builder subject (Assign)
            (
                Seat::new("w18").unwrap().builder_subject(),
                serde_json::to_vec(&Note::new(
                    builder_inbox("lab1").unwrap(),
                    Seat::new("w18").unwrap(),
                    Kind::Assign,
                    "forged assign",
                ))
                .unwrap(),
            ),
            // Wrong sender on build-recovery subject (default "coord" when coord_seat is "hub-coord", builder-*, logs-*, owner)
            (
                Seat::new("w18").unwrap().build_recovery_subject(),
                serde_json::to_vec(&{
                    let mut n = recovery_expired.clone();
                    n.sender = Seat::new("coord").unwrap();
                    n
                })
                .unwrap(),
            ),
            (
                Seat::new("w18").unwrap().build_recovery_subject(),
                serde_json::to_vec(&{
                    let mut n = recovery_expired.clone();
                    n.sender = builder_inbox("lab1").unwrap();
                    n
                })
                .unwrap(),
            ),
            (
                Seat::new("w18").unwrap().build_recovery_subject(),
                serde_json::to_vec(&{
                    let mut n = recovery_expired.clone();
                    n.sender = Seat::owner();
                    n
                })
                .unwrap(),
            ),
            // Disallowed kind on build-recovery subject (Note)
            (
                Seat::new("w18").unwrap().build_recovery_subject(),
                serde_json::to_vec(&Note::new(
                    coord.clone(),
                    Seat::new("w18").unwrap(),
                    Kind::Note,
                    "not a receipt",
                ))
                .unwrap(),
            ),
            // Raw summary JSON on build-recovery subject (must be BuildRecovery, never raw Summary)
            (
                Seat::new("w18").unwrap().build_recovery_subject(),
                serde_json::to_vec(&{
                    let mut n = receipt.clone();
                    n.sender = coord.clone();
                    n
                })
                .unwrap(),
            ),
            // Pass status in BuildRecovery::Expired
            (
                Seat::new("w18").unwrap().build_recovery_subject(),
                serde_json::to_vec(&{
                    let mut n = recovery_expired.clone();
                    n.body = serde_json::to_string(&BuildRecovery::Expired {
                        v: BUILD_RECOVERY_VERSION,
                        through: 10,
                        from: "lab1".into(),
                        job: job.clone(),
                        summary: sample_summary(&job, "lab1", BuildStatus::Pass),
                    })
                    .unwrap();
                    n
                })
                .unwrap(),
            ),
        ];

        // Future unknown kind MUST be rejected on both protected subjects even with allow_unknown=true
        let mut unknown_builder = serde_json::to_value(&alert).unwrap();
        unknown_builder["kind"] = "future-kind".into();
        bad_cases.push((
            alert.recipient.builder_subject(),
            serde_json::to_vec(&unknown_builder).unwrap(),
        ));
        let mut unknown_recovery = serde_json::to_value(&recovery_expired).unwrap();
        unknown_recovery["kind"] = "future-kind".into();
        bad_cases.push((
            recovery_expired.recipient.build_recovery_subject(),
            serde_json::to_vec(&unknown_recovery).unwrap(),
        ));

        for (i, (subject, payload)) in bad_cases.iter().enumerate() {
            assert!(
                unrestricted
                    .parse_delivery(true, subject, payload, None, 100)
                    .is_err(),
                "unrestricted should reject case {i} on {subject}"
            );
            assert!(
                restricted
                    .parse_delivery(true, subject, payload, None, 100)
                    .is_err(),
                "restricted should reject case {i} on {subject}"
            );
        }
    }
}
