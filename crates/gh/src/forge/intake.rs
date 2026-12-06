//! Intake event and item types returned by [`super::FleetReads::changed_since`]
//! (`docs/design.md` §13, hgl-ai#949). `crate::intake` re-exports these.

use chrono::{DateTime, Utc};

use super::RateLimit;

#[derive(Clone, Copy)]
pub(crate) enum ItemKind {
    Issue,
    Pr,
}

/// An opening of an item: its creation, or a reopening.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Event {
    /// The forge's stable id of the opening, unique across items.
    pub(crate) id: String,
    pub(crate) at: DateTime<Utc>,
}

/// An open issue or pull request as intake reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Node {
    pub(crate) created: Event,
    /// The latest reopening, if any.
    pub(crate) reopened: Option<Event>,
    pub(crate) number: u64,
    pub(crate) title: String,
    pub(crate) updated_at: DateTime<Utc>,
    pub(crate) labels: Vec<String>,
    pub(crate) assigned: bool,
    pub(crate) review_requested: bool,
    pub(crate) author: Option<String>,
    pub(crate) cross_repository: bool,
    pub(crate) head_branch: Option<String>,
}

pub(crate) struct Item {
    pub(crate) repo: String,
    pub(crate) kind: ItemKind,
    pub(crate) node: Node,
}

pub(crate) struct Reading {
    pub(crate) rate: RateLimit,
    /// No complete scan when the allowance ran low mid-pagination.
    pub(crate) items: Option<Vec<Item>>,
}
