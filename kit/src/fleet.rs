//! Fleet offers and live host settings: what each host offers and what the owner sets
//! in `doc.rules` `hosts`.

use serde::{Deserialize, Serialize};

use crate::clock::{Time, compact};
use crate::contract::Open;
use crate::hub::some;

pub mod offer;
pub mod settings;

pub use offer::{Kind, Machine, Offer, Takes};
pub use settings::{Author, Hosts};

/// The class of a waiting ask (`offer.v1` and `doc.rules.v2` `hosts.order`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Class {
    Gate,
    Ready,
    Iterate,
    Artifact,
    Other,
}

/// One ask waiting on a host for a place (`offer.v1` `waiting[]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Asked {
    pub id: String,
    pub class: Open<Class>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub priority: bool,
    #[serde(
        default,
        deserialize_with = "some",
        skip_serializing_if = "Option::is_none"
    )]
    pub repo: Option<String>,
    #[serde(with = "compact")]
    pub asked_at: Time,
}

impl Asked {
    /// The known class of this ask; any unknown wire value counts as [`Class::Other`].
    pub fn class(&self) -> Class {
        self.class.as_known().copied().unwrap_or(Class::Other)
    }
}
