//! One run's usage, `evt.roles.run.v2`: v2's `ProviderTurnUsage`
//! (`crates/proto/src/usage.rs`) with the seat as its parts, the task and the binding.

use anyhow::{Result, bail};
use hgl_ai_kit::Seat;
use serde::{Deserialize, Serialize};

use crate::record::{Runtime, check_account, check_profile, check_stamp};
use crate::task::Task;

/// The seat that ran.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RunSeat {
    Parts(Seat),
    /// v2's written name. Nothing is read out of it.
    Legacy(String),
}

/// Token usage reported by one provider-backed turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename = "provider_turn")]
pub struct ProviderTurnUsage {
    pub runtime: Runtime,
    /// The vendor account's fingerprint: neither a login nor a key to join by
    /// (hgl-ai#2566).
    pub account: String,
    pub host: String,
    pub seat: RunSeat,
    pub provider: String,
    pub family: String,
    pub model: String,
    pub at: String,
    /// `None`: the provider gave no figure, which is not zero.
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<Task>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<u64>,
    /// The turn that the run was in, as its bridge stamped it. Absent on an older run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<String>,
}

impl ProviderTurnUsage {
    pub fn validate(&self) -> Result<()> {
        check_account(&self.account)?;
        // v2's `Family` has the form of a profile's name.
        for name in [&self.provider, &self.family] {
            if check_profile(name).is_err() {
                bail!("unknown family {name:?}");
            }
        }
        check_stamp(&self.at)
    }
}
