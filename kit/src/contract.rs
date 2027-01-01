//! Reads a record by its contract: the schema check, then the type. Each against the
//! contracts that this program was built with.
//!
//! The kit holds no type of a unit's contract. A unit has its own and states the contract
//! of each ([`Contract`]).

use std::sync::{LazyLock, Mutex, PoisonError};

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::hub::{Doc, Draft, Message};

pub(crate) mod built;
pub mod schema;

use schema::Schemas;

/// The type of one version of a contract.
pub trait Contract: Serialize + DeserializeOwned {
    /// The contract's id, which names its schema: `evt.tester.verdict.v2`.
    const ID: &'static str;
    /// The id without its version, a message's `env.kind`: `evt.tester.verdict`.
    const KIND: &'static str;
    /// The major version, a message's `env.v`.
    const V: u32;
}

/// A record that is not of the contract `id`. Each fault is a path and the rule broken
/// there. None has a value of the record, but a map's key is part of a path.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("not {id}: {}", .faults.join("; "))]
pub struct Refused {
    pub id: &'static str,
    pub faults: Vec<String>,
}

/// One for the process: it keeps each schema and pattern that it has read.
static SCHEMAS: LazyLock<Mutex<Schemas>> = LazyLock::new(|| Mutex::new(Schemas::built()));

/// Read a document's value or a message's body: the schema check first, then the type.
pub fn read<T: Contract>(value: &Value) -> Result<T, Refused> {
    let refused = |faults| Refused { id: T::ID, faults };
    let Some((_, file)) = built::schemas().find(|(id, _)| *id == T::ID) else {
        return Err(refused(vec!["no such contract in this program".into()]));
    };
    let faults = SCHEMAS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .validate(file.as_ref(), value);
    if !faults.is_empty() {
        return Err(refused(faults));
    }
    // Serde's own error can quote the value.
    T::deserialize(value)
        .map_err(|_| refused(vec!["/: passes the schema, but not its type".into()]))
}

impl Message {
    /// Read the body, where the envelope has the contract's kind and version. A contract
    /// of every unit, as `up.v1`, has no one kind: take [`read`] on the body.
    pub fn read<T: Contract>(&self) -> Result<T, Refused> {
        let mut faults = Vec::new();
        if self.env.kind != T::KIND {
            faults.push(format!("env.kind: not {}", T::KIND));
        }
        if self.env.v != T::V {
            faults.push(format!("env.v: not {}", T::V));
        }
        if !faults.is_empty() {
            return Err(Refused { id: T::ID, faults });
        }
        read(&self.body)
    }
}

impl Doc {
    /// Read the value.
    pub fn read<T: Contract>(&self) -> Result<T, Refused> {
        read(&self.value)
    }
}

impl Draft {
    /// A draft of `body`, with its contract's kind and version. The body is not checked
    /// against the schema.
    ///
    /// # Panics
    ///
    /// Where `T` does not serialize to JSON, as a map whose keys are no strings.
    pub fn of<T: Contract>(body: &T) -> Self {
        let body = serde_json::to_value(body)
            .unwrap_or_else(|e| panic!("{} does not serialize: {e}", T::ID));
        let mut draft = Self::new(T::KIND, body);
        draft.v = T::V;
        draft
    }
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;
    use serde_json::json;

    use super::*;
    use crate::hub::{EVENTS, Place, Revision};
    use crate::testing::data;
    use crate::testing::player::Contracts;

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Alive {
        unit: String,
        host: String,
        every_s: u64,
        silent_after: Option<u64>,
    }

    impl Contract for Alive {
        const ID: &'static str = "alive.v1";
        const KIND: &'static str = "alive";
        const V: u32 = 1;
    }

    /// `up.v1` as one unit's, and with a type that is narrower than the schema.
    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Up {
        running_version: String,
        boot: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pid: Option<u8>,
    }

    impl Contract for Up {
        const ID: &'static str = "up.v1";
        const KIND: &'static str = "evt.sample.up";
        const V: u32 = 1;
    }

    #[derive(Debug, Serialize, Deserialize)]
    struct Lost {}

    impl Contract for Lost {
        const ID: &'static str = "evt.sample.lost.v1";
        const KIND: &'static str = "evt.sample.lost";
        const V: u32 = 1;
    }

    fn up() -> Value {
        json!({"running_version": "1.2.3", "boot": "20270101T000000Z"})
    }

    fn message(kind: &str, v: u32, body: Value) -> Message {
        let env = json!({"id": "a", "kind": kind, "v": v, "time": "20270101T000000Z",
            "sender": "sample"});
        Message {
            env: serde_json::from_value(env).unwrap(),
            body,
            place: Place::new(EVENTS, 1),
        }
    }

    /// The examples hold of `read` as of the schema check alone, also where the type itself
    /// would take a `bad` one.
    #[test]
    fn read_takes_each_ok_example_and_refuses_each_bad_one() {
        let contracts = Contracts::open(&[data::contracts()]).unwrap();
        let (ok, bad) = contracts.examples(Alive::ID).unwrap();
        assert!(!ok.is_empty() && !bad.is_empty());
        for e in ok {
            let alive: Alive = read(&e.value).unwrap();
            assert_eq!(json!(alive.every_s), e.value["every_s"]);
        }
        for e in &bad {
            let refused = read::<Alive>(&e.value).unwrap_err();
            assert_eq!(refused.id, Alive::ID);
            assert!(!refused.faults.is_empty(), "{}", e.file.display());
        }
        let taken = bad.iter().filter(|e| Alive::deserialize(&e.value).is_ok());
        assert!(taken.count() > 0, "the schema check comes first");
    }

    #[test]
    fn a_refusal_names_paths_and_rules_and_no_value() {
        let mut body = up();
        body["boot"] = json!("private");
        body["pid"] = json!("private");
        let refused = read::<Up>(&body).unwrap_err();
        assert_eq!(refused.faults.len(), 2, "{refused}");
        assert!(refused.faults[0].starts_with("/boot: does not match"));
        assert!(refused.faults[1].starts_with("/pid: not of type"));
        assert!(!refused.to_string().contains("private"), "{refused}");

        // The schema takes it and the type does not.
        let mut body = up();
        body["pid"] = json!(54321);
        let refused = read::<Up>(&body).unwrap_err();
        assert_eq!(refused.faults.len(), 1, "{refused}");
        assert!(!refused.to_string().contains("54321"), "{refused}");
    }

    #[test]
    fn a_contract_that_the_program_does_not_have_is_refused() {
        let refused = read::<Lost>(&json!({})).unwrap_err();
        assert_eq!(
            refused.to_string(),
            "not evt.sample.lost.v1: no such contract in this program"
        );
    }

    #[test]
    fn a_message_is_read_by_its_kind_and_version_too() {
        let read: Up = message(Up::KIND, 1, up()).read().unwrap();
        assert_eq!(read.running_version, "1.2.3");
        let refused = message("evt.other.up", 2, up()).read::<Up>().unwrap_err();
        assert_eq!(
            refused.faults,
            ["env.kind: not evt.sample.up", "env.v: not 1"]
        );
        let bad = message(Up::KIND, 1, json!({})).read::<Up>().unwrap_err();
        assert_eq!(bad.faults.len(), 2, "{bad}");
    }

    #[test]
    fn a_document_is_read_by_its_value() {
        let mut doc = Doc {
            name: "doc.sample.up".into(),
            value: up(),
            revision: Revision(1),
            created: crate::clock::parse_stamp("20270101T000000Z").unwrap(),
        };
        assert_eq!(doc.read::<Up>().unwrap().boot, "20270101T000000Z");
        doc.value = Value::Null;
        assert!(doc.read::<Up>().is_err());
    }

    #[test]
    fn a_draft_has_the_kind_and_version_of_its_contract() {
        #[derive(Serialize, Deserialize)]
        struct Second {
            n: u32,
        }
        impl Contract for Second {
            const ID: &'static str = "evt.sample.second.v2";
            const KIND: &'static str = "evt.sample.second";
            const V: u32 = 2;
        }
        let draft = Draft::of(&Second { n: 3 });
        assert_eq!((draft.kind.as_str(), draft.v), (Second::KIND, 2));
        assert_eq!(draft.body, json!({"n": 3}));
    }
}
