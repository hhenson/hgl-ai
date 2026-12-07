//! Intake event and item types returned by [`super::FleetReads::changed_since`]
//! (`docs/design.md` §13, hgl-ai#949). `crate::intake` re-exports these.

use chrono::{DateTime, Utc};

use super::RateLimit;

#[derive(Clone, Copy)]
pub enum ItemKind {
    Issue,
    Pr,
}

/// An opening of an item: its creation, or a reopening.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    /// The forge's stable id of the opening, unique across items.
    pub id: String,
    pub at: DateTime<Utc>,
}

/// An open issue or pull request as intake reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    pub created: Event,
    /// The latest reopening, if any.
    pub reopened: Option<Event>,
    pub number: u64,
    pub title: String,
    pub updated_at: DateTime<Utc>,
    pub labels: Vec<String>,
    pub assigned: bool,
    pub review_requested: bool,
    pub author: Option<String>,
    pub cross_repository: bool,
    pub head_branch: Option<String>,
}

pub struct Item {
    pub repo: String,
    pub kind: ItemKind,
    pub node: Node,
}

pub struct Reading {
    pub rate: RateLimit,
    /// No complete scan when the allowance ran low mid-pagination.
    pub items: Option<Vec<Item>>,
}
