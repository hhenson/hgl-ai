//! A seat by its parts (bridge/seat-parts.v1) and the reversible form of any
//! part in a subject or document key (common/key-token.v1).

use std::fmt::Write;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::{is_repo, is_seat, some, token};

/// Write one nonempty UTF-8 part as one key token. Only ASCII letters, digits
/// and hyphens stand for themselves. Adapted from the coordinator's Task::key.
pub fn key_token(part: &str) -> Result<String, String> {
    let mut key = String::new();
    for byte in part.bytes() {
        if byte.is_ascii_alphanumeric() || byte == b'-' {
            key.push(char::from(byte));
        } else {
            write!(key, "_{byte:02x}").unwrap();
        }
        if key.len() > 300 {
            return Err("key token exceeds 300 bytes".into());
        }
    }
    if key.is_empty() {
        return Err("empty key token".into());
    }
    Ok(key)
}

/// Read only the one spelling the writer gives a part, including lowercase hex.
pub fn read_key_token(key: &str) -> Result<String, String> {
    let bad = "invalid key token";
    if key.len() > 300 || !key.is_ascii() {
        return Err(bad.into());
    }
    let mut bytes = Vec::new();
    let mut rest = key;
    while let Some(&byte) = rest.as_bytes().first() {
        if byte == b'_' {
            let hex = rest.get(1..3).ok_or(bad)?;
            bytes.push(u8::from_str_radix(hex, 16).map_err(|_| bad)?);
            rest = &rest[3..];
        } else {
            bytes.push(byte);
            rest = &rest[1..];
        }
    }
    let part = String::from_utf8(bytes).map_err(|_| bad)?;
    if key_token(&part)? != key {
        return Err(bad.into());
    }
    Ok(part)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeatKind {
    Worker,
    Control,
    Topic,
}

impl SeatKind {
    /// For Hub::consume. A control seat may still get a note on its old subject.
    pub fn note_filters(self) -> Vec<String> {
        match self {
            Self::Worker => vec!["note.worker.*.*.*".into()],
            Self::Control => vec!["note.*".into(), "note.control.*".into()],
            Self::Topic => vec!["note.topic.*.*.*".into()],
        }
    }
}

/// A seat's identity. Its written name is for people and can name two seats.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", from = "EnvelopeSeat")]
pub enum Seat {
    Worker {
        role: String,
        repo: String,
        issue: u64,
    },
    Control {
        name: String,
    },
    Topic {
        name: String,
        repo: String,
        issue: u64,
    },
}

/// The envelope keeps future fields when a message is set aside. Only the
/// defined parts identify the seat, including for equality and key generation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "Parts")]
pub struct EnvelopeSeat {
    #[serde(flatten)]
    pub seat: Seat,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

impl From<Seat> for EnvelopeSeat {
    fn from(seat: Seat) -> Self {
        Self {
            seat,
            extra: Map::new(),
        }
    }
}

impl From<EnvelopeSeat> for Seat {
    fn from(parts: EnvelopeSeat) -> Self {
        parts.seat
    }
}

// Check all known fields even when forbidden on the given kind. Flatten also
// requires an object, so a positional array cannot stand for the parts.
#[derive(Deserialize)]
struct Parts {
    kind: String,
    #[serde(default, deserialize_with = "some")]
    name: Option<String>,
    #[serde(default, deserialize_with = "some")]
    role: Option<String>,
    #[serde(default, deserialize_with = "some")]
    repo: Option<String>,
    #[serde(default, deserialize_with = "some")]
    issue: Option<u64>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

impl TryFrom<Parts> for EnvelopeSeat {
    type Error = String;

    fn try_from(parts: Parts) -> Result<Self, String> {
        let seat = match (
            parts.kind.as_str(),
            parts.name,
            parts.role,
            parts.repo,
            parts.issue,
        ) {
            ("control", Some(name), None, None, None) => Seat::Control { name },
            ("worker", None, Some(role), Some(repo), Some(issue)) => {
                Seat::Worker { role, repo, issue }
            }
            ("topic", Some(name), None, Some(repo), Some(issue)) => {
                Seat::Topic { name, repo, issue }
            }
            _ => return Err("wrong fields for seat kind".into()),
        };
        seat.check()?;
        Ok(Self {
            seat,
            extra: parts.extra,
        })
    }
}

// From the seat adaptor's binding check. A review stage has up to 31 bytes.
fn worker_role(role: &str) -> bool {
    matches!(role, "impl" | "review" | "debug" | "test" | "pin")
        || role.strip_prefix("review-").is_some_and(|stage| {
            token(stage, 31, |c, first| {
                c.is_ascii_lowercase() || (!first && (c.is_ascii_digit() || c == '-'))
            })
        })
}

impl Seat {
    pub fn check(&self) -> Result<(), String> {
        match self {
            Self::Worker { role, .. } if !worker_role(role) => {
                return Err("invalid worker role".into());
            }
            Self::Control { name } | Self::Topic { name, .. } if !is_seat(name) => {
                return Err("invalid control seat name".into());
            }
            _ => {}
        }
        if let Self::Worker { repo, issue, .. } | Self::Topic { repo, issue, .. } = self
            && (!is_repo(repo) || *issue == 0)
        {
            return Err("invalid seat task".into());
        }
        Ok(())
    }

    /// The key after e.g. `doc.bridge.seat.`.
    pub fn key(&self) -> Result<String, String> {
        self.check()?;
        Ok(match self {
            Self::Control { name } => format!("control.{}", key_token(name)?),
            Self::Worker { role, repo, issue } => {
                format!("worker.{role}.{}.{issue}", key_token(repo)?)
            }
            Self::Topic { name, repo, issue } => {
                format!("topic.{}.{}.{issue}", key_token(name)?, key_token(repo)?)
            }
        })
    }

    pub fn from_key(key: &str) -> Result<Self, String> {
        let number = |s: &str| {
            if s.starts_with(['0', '+']) {
                return Err("invalid issue number");
            }
            s.parse::<u64>().map_err(|_| "invalid issue number")
        };
        let seat = match key.splitn(5, '.').collect::<Vec<_>>().as_slice() {
            ["control", name] => Self::Control {
                name: read_key_token(name)?,
            },
            ["worker", role, repo, issue] if worker_role(role) => Self::Worker {
                role: role.to_string(),
                repo: read_key_token(repo)?,
                issue: number(issue)?,
            },
            ["topic", name, repo, issue] => Self::Topic {
                name: read_key_token(name)?,
                repo: read_key_token(repo)?,
                issue: number(issue)?,
            },
            _ => return Err("invalid seat key".into()),
        };
        seat.check()?;
        Ok(seat)
    }

    pub fn written(&self) -> String {
        match self {
            Self::Control { name } => name.clone(),
            Self::Worker { role, repo, issue } => format!("{role}-{repo}#{issue}"),
            Self::Topic { name, repo, issue } => format!("{name}-{repo}#{issue}"),
        }
    }

    pub(super) fn note_subject(&self) -> Result<String, String> {
        Ok(format!("note.{}", self.key()?))
    }

    /// The exact subjects for this seat, for Hub::consume.
    pub fn note_filters(&self) -> Result<Vec<String>, String> {
        let mut filters = vec![self.note_subject()?];
        if let Self::Control { name } = self {
            filters.push(format!("note.{name}"));
        }
        Ok(filters)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn examples(contract: &str, check: impl Fn(Value, bool)) {
        for (dir, good) in [("ok", true), ("bad", false)] {
            let path = format!(
                "{}/../contracts/{contract}.examples/{dir}",
                env!("CARGO_MANIFEST_DIR")
            );
            let mut count = 0;
            for entry in std::fs::read_dir(path).unwrap() {
                let bytes = std::fs::read(entry.unwrap().path()).unwrap();
                check(serde_json::from_slice(&bytes).unwrap(), good);
                count += 1;
            }
            assert!(count > 0);
        }
    }

    #[test]
    fn key_token_examples() {
        examples("common/key-token.v1", |value, good| {
            let key = value.as_str().unwrap();
            let part = read_key_token(key);
            assert_eq!(part.is_ok(), good, "{key:?}");
            if let Ok(part) = part {
                assert_eq!(key_token(&part).unwrap(), key);
            }
        });
        for (part, key) in [
            ("x.y_2e", "x_2ey_5f2e"),
            ("é*>#", "_c3_a9_2a_3e_23"),
            ("A-z90", "A-z90"),
        ] {
            assert_eq!(key_token(part).unwrap(), key);
            assert_eq!(read_key_token(key).unwrap(), part);
        }
        assert_eq!(key_token(&"_".repeat(100)).unwrap(), "_5f".repeat(100));
        assert!(key_token(&"_".repeat(101)).is_err());
        assert!(key_token("").is_err());
        for bad in [
            "_ff",
            "_c3",
            "_",
            "_2",
            "_2d",
            "_39",
            "_+a",
            "é",
            &"a".repeat(301),
        ] {
            assert!(read_key_token(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn seat_parts_examples() {
        examples("bridge/seat-parts.v1", |value, good| {
            let seat = serde_json::from_value::<Seat>(value.clone());
            assert_eq!(seat.is_ok(), good, "{value}: {seat:?}");
            if let Ok(seat) = seat {
                assert_eq!(serde_json::to_value(&seat).unwrap(), value);
                assert_eq!(Seat::from_key(&seat.key().unwrap()).unwrap(), seat);
            }
        });
        for bad in [
            json!(["control", "a"]),
            json!({"kind":{"control":null},"name":"a"}),
            json!({"kind":"control","name":"a","issue":null}),
            json!({"kind":"worker","role":"impl","repo":"d","issue":1,"name":""}),
            json!({"kind":"topic","name":"a","repo":"d","issue":1,"role":"impl"}),
            json!({"kind":"topic","name":"a","repo":"d","issue":0}),
        ] {
            assert!(
                serde_json::from_value::<Seat>(bad.clone()).is_err(),
                "{bad}"
            );
        }
        let future = json!({"kind":"control","name":"a","later":true});
        assert!(serde_json::from_value::<Seat>(future).is_ok());
    }

    #[test]
    fn only_canonical_keys_with_valid_parts() {
        for bad in [
            "worker.impl.x.01",
            "worker.impl.x.+1",
            "worker.impl.x.0",
            "worker.impl.x.y.1",
            "worker.impl._2ex.1",
            "worker.review-1.x.1",
            "worker.review-.x.1",
            "control.seat_a",
            "control.a.1",
            "topic._5fa.x.1",
            "topic.a.x_2Ey.1",
            "impl-hgl-ai#2734",
            &format!("worker.review-{}.x.1", "a".repeat(32)),
            &format!("worker.{}.x.1", "a".repeat(100_000)),
        ] {
            assert!(Seat::from_key(bad).is_err(), "{bad}");
        }
        let key = format!(
            "worker.review-a{}.{}.{}",
            "1".repeat(30),
            "_5f".repeat(100),
            u64::MAX
        );
        assert_eq!(Seat::from_key(&key).unwrap().key().unwrap(), key);
    }
}
