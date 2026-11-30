//! Routing decision records on the hub.
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RoutingEvent {
    pub id: String,
    pub at: String,
    pub task: super::TaskKey,
    pub trigger: u64,
    pub rule: String,
    pub action: String,
    pub to: Option<String>,
    pub reason: String,
    pub candidates: Vec<String>,
    pub state: String,
    pub by: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supersedes: Option<String>,
}
