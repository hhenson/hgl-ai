use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

use super::{Debtor, Item};
use crate::Seat;
use crate::hub::some;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum ItemWire {
    Task { repo: String, issue: u64 },
    Pull { repo: String, pr: u64 },
    Message { id: String },
    Pass { repo: String },
}

impl From<Item> for ItemWire {
    fn from(item: Item) -> Self {
        match item {
            Item::Task { repo, issue } => Self::Task { repo, issue },
            Item::Pull { repo, pr } => Self::Pull { repo, pr },
            Item::Message { id } => Self::Message { id },
            Item::Pass { repo } => Self::Pass { repo },
            Item::Other(_) => unreachable!("unknown items serialize themselves"),
        }
    }
}

impl From<ItemWire> for Item {
    fn from(wire: ItemWire) -> Self {
        match wire {
            ItemWire::Task { repo, issue } => Self::Task { repo, issue },
            ItemWire::Pull { repo, pr } => Self::Pull { repo, pr },
            ItemWire::Message { id } => Self::Message { id },
            ItemWire::Pass { repo } => Self::Pass { repo },
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum DebtorWire {
    Unit {
        name: String,
        #[serde(
            default,
            deserialize_with = "some",
            skip_serializing_if = "Option::is_none"
        )]
        host: Option<String>,
    },
    Seat(Seat),
    Owner {},
    Operator {},
}

impl From<Debtor> for DebtorWire {
    fn from(debtor: Debtor) -> Self {
        match debtor {
            Debtor::Unit { name, host } => Self::Unit { name, host },
            Debtor::Seat(seat) => Self::Seat(seat),
            Debtor::Owner => Self::Owner {},
            Debtor::Operator => Self::Operator {},
            Debtor::Other(_) => unreachable!("unknown debtors serialize themselves"),
        }
    }
}

impl From<DebtorWire> for Debtor {
    fn from(wire: DebtorWire) -> Self {
        match wire {
            DebtorWire::Unit { name, host } => Self::Unit { name, host },
            DebtorWire::Seat(seat) => Self::Seat(seat),
            DebtorWire::Owner {} => Self::Owner,
            DebtorWire::Operator {} => Self::Operator,
        }
    }
}

fn kind(value: &Value) -> Result<&str, String> {
    let object = value.as_object().ok_or("item or debtor is not an object")?;
    if object.len() != 1 {
        return Err("item or debtor has not exactly one kind".into());
    }
    Ok(object.keys().next().expect("one kind").as_str())
}

macro_rules! open_list {
    ($type:ident, $wire:ident, [$($kind:literal),+]) => {
        impl Serialize for $type {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                match self {
                    Self::Other(value) => value.serialize(s),
                    _ => $wire::from(self.clone()).serialize(s),
                }
            }
        }

        impl<'de> Deserialize<'de> for $type {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                let value = Value::deserialize(d)?;
                match kind(&value).map_err(serde::de::Error::custom)? {
                    $($kind)|+ => $wire::deserialize(value)
                        .map(Self::from)
                        .map_err(serde::de::Error::custom),
                    _ => Ok(Self::Other(value)),
                }
            }
        }
    };
}

open_list!(Item, ItemWire, ["task", "pull", "message", "pass"]);
open_list!(Debtor, DebtorWire, ["unit", "seat", "owner", "operator"]);
