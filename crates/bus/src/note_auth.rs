//! Restricted clients authenticate the bytes JetStream stored. The hub ACL
//! authenticates the owner subject. Ordinary subjects identify recipients only.
use std::collections::BTreeMap;

use async_nats::HeaderMap;
use hgl_ai_config::Config;
use hgl_ai_proto::{Note, Seat};
use nkeys::KeyPair;

use super::{BusError, Result, parse_note};

pub(super) const SIGNATURE: &str = "Hgl-Note-Signature";
const DOMAIN: &[u8] = b"hgl-ai note v1\0";

fn signed_bytes(id: &str, issued: i64, payload: &[u8]) -> Vec<u8> {
    [
        DOMAIN,
        &issued.to_be_bytes(),
        &(id.len() as u64).to_be_bytes(),
        id.as_bytes(),
        payload,
    ]
    .concat()
}

pub(super) fn sign(key: &KeyPair, id: &str, issued: i64, payload: &[u8]) -> Result<String> {
    key.sign(&signed_bytes(id, issued, payload))
        .map(|sig| format!("{issued}.{}", hex::encode(sig)))
        .map_err(|_| BusError::Nats("cannot sign the fleet note".into()))
}

#[derive(Default)]
pub(super) struct Intake(Option<Restricted>);

struct Restricted {
    repos: Vec<String>,
    seats: BTreeMap<Seat, KeyPair>,
}

impl Intake {
    pub(super) fn new(cfg: &Config) -> Result<Self> {
        let Some(policy) = &cfg.single_user else {
            return Ok(Self::default());
        };
        let mut seats = BTreeMap::new();
        for (seat, public) in &policy.seat_keys {
            let key = KeyPair::from_public_key(public)
                .ok()
                .filter(|key| {
                    key.key_pair_type() == nkeys::KeyPairType::User && !seat.is_reserved()
                })
                .ok_or_else(|| {
                    BusError::Nats("expected a fleet seat and its public user NKey".into())
                })?;
            seats.insert(seat.clone(), key);
        }
        Ok(Self(Some(Restricted {
            repos: cfg.github.repos.clone(),
            seats,
        })))
    }

    pub(super) fn parse(
        &self,
        subject: &str,
        payload: &[u8],
        headers: Option<&HeaderMap>,
        published: i64,
    ) -> std::result::Result<Note, String> {
        let Some(restricted) = &self.0 else {
            return parse_note(subject, payload);
        };
        let refused = "note refused by single-user intake";
        let note = parse_note(subject, payload).map_err(|_| refused)?;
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
            let id = headers
                .get(async_nats::header::NATS_MESSAGE_ID)
                .ok_or(refused)?
                .as_str();
            let (stamp, hex) = headers
                .get(SIGNATURE)
                .and_then(|s| s.as_str().split_once('.'))
                .ok_or(refused)?;
            let issued = stamp.parse::<i64>().map_err(|_| refused)?;
            // Compare to the stored hub time, so an offline seat can still
            // process old mail. Within this interval JetStream deduplicates
            // the signed message ID. Outside it a republished copy is stale.
            if published.abs_diff(issued) >= super::NOTES_DUPLICATE_WINDOW.as_secs() / 2
                || hex.len() != 128
            {
                return Err(refused.into());
            }
            let signature = hex::decode(hex).map_err(|_| refused)?;
            key.verify(&signed_bytes(id, issued, payload), &signature)
                .map_err(|_| refused)?;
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
        headers.insert(SIGNATURE, sign(&key, &id, issued, &original).unwrap());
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
            sign(&key, &id, issued, &serde_json::to_vec(&note).unwrap()).unwrap(),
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
