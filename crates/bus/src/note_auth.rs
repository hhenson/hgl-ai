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

#[derive(Default)]
pub(super) struct Intake(Option<Restricted>);

struct Restricted {
    repos: Vec<String>,
    coord: Seat,
    controller: Seat,
    seats: BTreeMap<Seat, KeyPair>,
}

impl Intake {
    pub(super) fn new(cfg: &Config) -> Result<Self> {
        let Some(policy) = &cfg.single_user else {
            return Ok(Self::default());
        };
        Ok(Self(Some(Restricted {
            repos: cfg.github.repos.clone(),
            coord: Seat::new(&cfg.github.coord_seat)?,
            controller: cfg.controller()?,
            seats: policy.signing_keys()?,
        })))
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
        let parsed = super::parse_delivery_note(subject, payload, allow_unknown);
        let Some(restricted) = &self.0 else {
            return parsed;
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
        if !note.sender.is_owner() {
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
                let coord = restricted.seats.get(&restricted.coord).ok_or(refused)?;
                verified(
                    coord,
                    headers,
                    payload,
                    published,
                    Some((&restricted.coord, origin.as_str())),
                )
                .ok_or(refused)?;
            } else {
                verified(key, headers, payload, published, None).ok_or(refused)?;
            }
        }
        Ok(note)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_config::SingleUser;
    use hgl_ai_proto::Kind;

    #[test]
    fn single_user_rejects_unsigned_changed_and_misattributed_payloads() {
        let key = KeyPair::new_user();
        let seat = Seat::new("controller").unwrap();
        let mut cfg = Config::new("client");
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
