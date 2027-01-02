//! Reads a record by its contract: the schema check, then the type. Each against the
//! contracts that this program was built with.
//!
//! The kit holds no type of a unit's contract. A unit has its own and states the contract
//! of each ([`Contract`]).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex, PoisonError};

use serde::de::{DeserializeOwned, IntoDeserializer};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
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

/// A value from an open list (`contracts/README.md`, "Lists of values"): one of the values
/// known when this program was built, or any other string.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Open<E> {
    Known(E),
    Other(String),
}

impl<E> Open<E> {
    /// The known variant, if this value was known when this program was built.
    pub fn as_known(&self) -> Option<&E> {
        match self {
            Self::Known(v) => Some(v),
            Self::Other(_) => None,
        }
    }

    /// The unknown string, if this value was not among the known variants.
    pub fn as_other(&self) -> Option<&str> {
        match self {
            Self::Known(_) => None,
            Self::Other(s) => Some(s),
        }
    }
}

impl<E: Serialize> Serialize for Open<E> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Known(v) => v.serialize(serializer),
            Self::Other(s) => serializer.serialize_str(s),
        }
    }
}

impl<'de, E: DeserializeOwned> Deserialize<'de> for Open<E> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        let de: serde::de::value::StrDeserializer<'_, serde::de::value::Error> =
            s.as_str().into_deserializer();
        match E::deserialize(de) {
            Ok(v) => Ok(Self::Known(v)),
            Err(_) => Ok(Self::Other(s)),
        }
    }
}

/// Deserialize an optional nullable field, distinguishing an explicit `null` (`Some(None)`)
/// from an absent field (`None`, via `#[serde(default)]`).
pub fn some_option<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

/// Deserialize an optional `null`-typed field, distinguishing an explicit `null` (`Some(())`)
/// from an absent field (`None`, via `#[serde(default)]`).
pub fn some_unit<'de, D>(deserializer: D) -> Result<Option<()>, D::Error>
where
    D: Deserializer<'de>,
{
    <()>::deserialize(deserializer).map(Some)
}

/// Deserialize an optional untyped JSON field so that an explicit `null` becomes
/// `Some(Value::Null)` rather than `None`.
pub fn some_value<'de, D>(deserializer: D) -> Result<Option<Value>, D::Error>
where
    D: Deserializer<'de>,
{
    Value::deserialize(deserializer).map(Some)
}

/// A record that is not of the contract `id`. Each fault is a path and the rule broken
/// there, and holds nothing of the record: no value, and `*` for a map's key.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("not {id}: {}", .faults.join("; "))]
pub struct Refused {
    pub id: &'static str,
    pub faults: Vec<String>,
}

/// One for the process: it keeps each schema and pattern that it has read.
static SCHEMAS: LazyLock<Mutex<Schemas>> =
    LazyLock::new(|| Mutex::new(Schemas::built().hiding_keys()));

/// The path of each schema by its contract's id, or why there is no telling.
static IDS: LazyLock<Result<BTreeMap<String, PathBuf>, String>> =
    LazyLock::new(|| built::by_id(built::schemas()));

/// Read a document's value or a message's body: the schema check first, then the type.
pub fn read<T: Contract>(value: &Value) -> Result<T, Refused> {
    let refused = |faults| Refused { id: T::ID, faults };
    let file = match &*IDS {
        Ok(ids) => ids
            .get(T::ID)
            .ok_or_else(|| refused(vec!["no such contract in this program".into()]))?,
        Err(e) => return Err(refused(vec![e.clone()])),
    };
    let faults = SCHEMAS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .validate(file, value);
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
    use crate::testing::hub_process::OwnedDir;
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

    /// A map's key is of the record. The schema check by itself still tells it.
    #[test]
    fn a_refusal_hides_the_keys_of_a_map() {
        let root = OwnedDir::new("kit-contract").unwrap();
        let file = root.path().join("m.schema.json");
        let schema = json!({"properties": {"named": {"type": "object",
            "additionalProperties": {"properties": {"n": {"type": "integer"}}}}}});
        std::fs::write(&file, schema.to_string()).unwrap();
        let value = json!({"named": {"private\nkey": {"n": "x"}}});
        let schemas = || Schemas::new(&[root.path().to_owned()]);
        let hidden = schemas().hiding_keys().validate(&file, &value);
        assert_eq!(hidden, ["/named/*/n: not of type \"integer\""]);
        let told = schemas().validate(&file, &value);
        assert_eq!(told, ["/named/private\nkey/n: not of type \"integer\""]);
    }

    /// `read` itself, on a contract with a map.
    #[test]
    fn read_hides_the_keys_of_a_map() {
        #[derive(Debug, Serialize, Deserialize)]
        struct Any {}
        impl Contract for Any {
            const ID: &'static str = "doc.deploy.host.v1";
            const KIND: &'static str = "doc.deploy.host";
            const V: u32 = 1;
        }
        let refused = read::<Any>(&json!({"active": {"private\nkey": []}})).unwrap_err();
        let text = refused.to_string();
        assert!(text.contains("/active/*: "), "{text}");
        assert!(!text.contains("private"), "{text}");
    }

    #[test]
    fn an_id_in_two_places_is_refused() {
        let at = |dir: &str| ("x.v1".to_owned(), PathBuf::from(dir));
        let refused = built::by_id([at("a"), at("b")]).unwrap_err();
        assert_eq!(refused, "x.v1 is in a and b");
        assert!(IDS.is_ok());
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

    #[test]
    fn open_list_roundtrips_known_and_unknown_values() {
        #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
        enum Cause {
            #[serde(rename = "daily")]
            Daily,
            #[serde(rename = "new-issues")]
            NewIssues,
        }

        let known: Open<Cause> = serde_json::from_value(json!("new-issues")).unwrap();
        assert_eq!(known, Open::Known(Cause::NewIssues));
        assert_eq!(known.as_known(), Some(&Cause::NewIssues));
        assert_eq!(known.as_other(), None);
        assert_eq!(serde_json::to_value(&known).unwrap(), json!("new-issues"));

        let other: Open<Cause> = serde_json::from_value(json!("future-cause")).unwrap();
        assert_eq!(other, Open::Other("future-cause".into()));
        assert_eq!(other.as_known(), None);
        assert_eq!(other.as_other(), Some("future-cause"));
        assert_eq!(serde_json::to_value(&other).unwrap(), json!("future-cause"));

        assert!(serde_json::from_value::<Open<Cause>>(json!(123)).is_err());
    }

    #[test]
    fn optional_null_helpers_distinguish_absent_from_null() {
        #[derive(Debug, PartialEq, Serialize, Deserialize)]
        struct Record {
            #[serde(
                default,
                skip_serializing_if = "Option::is_none",
                deserialize_with = "some_option"
            )]
            text: Option<Option<String>>,
            #[serde(
                default,
                skip_serializing_if = "Option::is_none",
                deserialize_with = "some_unit"
            )]
            nil: Option<()>,
            #[serde(
                default,
                skip_serializing_if = "Option::is_none",
                deserialize_with = "some_value"
            )]
            any: Option<Value>,
        }

        for sample in [
            json!({}),
            json!({"text": null, "nil": null, "any": null}),
            json!({"text": "ok", "any": [1, 2]}),
        ] {
            let decoded: Record = serde_json::from_value(sample.clone()).unwrap();
            assert_eq!(serde_json::to_value(&decoded).unwrap(), sample);
        }
    }
}
