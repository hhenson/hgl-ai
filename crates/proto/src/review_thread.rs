//! FORGE-5 private turn exchange. The bridge supplies the requester.

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Resolve {
    pub repo: String,
    pub pr: u64,
    pub thread: u64,
    pub head: String,
    pub reply: String,
}

impl Resolve {
    pub fn validate(&self) -> Result<(), &'static str> {
        crate::build::check_repo(&self.repo).map_err(|_| "invalid repository")?;
        crate::check_head(&self.head).map_err(|_| "HEAD must be a full 40-hex commit")?;
        if self.pr == 0 || self.thread == 0 {
            return Err("PR and THREAD must be positive numbers");
        }
        if self.reply.trim().is_empty() || self.reply.len() > 32 * 1024 {
            return Err("expected a nonempty disposition of at most 32 KiB");
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum Outcome {
    Resolved,
    AlreadyResolved,
    Forbidden,
    NotFound,
    StaleHead { head: String },
    HeadMovedAfterWrite { operation: String, head: String },
    FindingChanged { during: String },
}
