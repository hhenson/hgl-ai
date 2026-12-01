//! The power state projected on bridge and builder advertisements.
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "kebab-case")]
pub enum Power {
    #[default]
    Awake,
    Sleeping {
        since: i64,
        grace_until: i64,
    },
    PresumedAsleep {
        since: i64,
        grace_until: i64,
    },
}

impl Power {
    pub fn awake(&self) -> bool {
        *self == Self::Awake
    }

    pub fn grace_until(self) -> Option<i64> {
        match self {
            Self::Awake => None,
            Self::Sleeping { grace_until, .. } | Self::PresumedAsleep { grace_until, .. } => {
                Some(grace_until)
            }
        }
    }

    /// Human-readable grace deadline for the status report and CLI.
    pub fn paused(self) -> Option<String> {
        let end = self.grace_until()?;
        let deadline = chrono::DateTime::from_timestamp(end, 0)
            .map(crate::utc_stamp)
            .unwrap_or_else(|| end.to_string());
        Some(format!("{} (paused, grace until {deadline})", self.label()))
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Awake => "awake",
            Self::Sleeping { .. } => "sleeping",
            Self::PresumedAsleep { .. } => "presumed-asleep",
        }
    }
}

/// Node policy is independent of whether a laptop is currently asleep.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodePolicy {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub main_node: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub can_sleep: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub portable: bool,
}
impl NodePolicy {
    pub fn label(self) -> &'static str {
        match (self.main_node, self.portable, self.can_sleep) {
            (true, _, true) => "invalid: main node claims sleep capability",
            (true, true, _) => "main node (laptop: must stay awake)",
            (true, false, _) => "main node",
            _ => "",
        }
    }
}
