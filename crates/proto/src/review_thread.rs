//! FORGE-5 private turn exchange. The bridge supplies the requester.

use serde::{Deserialize, Serialize};

pub const MAX_REPLY: usize = 32 * 1024;
pub const REPLY_MARKER_BYTES: usize = "\n\n<!-- hgl-ai reply  -->".len() + 32;
// Leave room for the longest authenticated seat and the provider's marker.
pub const MAX_DISPOSITION: usize =
    MAX_REPLY - "Resolved by ``.\n\n".len() - 32 - REPLY_MARKER_BYTES;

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
        if self.reply.trim().is_empty() || self.reply.len() > MAX_DISPOSITION {
            return Err(
                "expected a nonempty disposition fitting a 32 KiB reply including attribution and marker",
            );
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
    StaleHead {
        head: String,
    },
    HeadMovedAfterWrite {
        operation: String,
        head: String,
    },
    FindingChanged {
        during: String,
        reply_acknowledged: bool,
    },
    /// No definitive result. A lost bridge exchange cannot attest to a POST.
    Indeterminate {
        reply_acknowledged: bool,
    },
}
