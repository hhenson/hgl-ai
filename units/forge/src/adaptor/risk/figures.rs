//! `[forge.risk]` of the host file. Each refresh reads it again: a change
//! needs no restart, a value that is not valid leaves the last good ones in
//! force, and the health check `risk` shows those.
use super::{MAX_ASKS, memory::LIMIT};
use serde::Deserialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Figures {
    /// Most issues that a pull request may name before its closing set is
    /// unknown. Each costs a read of that issue's timeline.
    pub references: usize,
    /// A refresh that could not read the forge or the hub is made again after this.
    pub retry_s: u32,
    /// A call of the hub that failed within a refresh or an answer is made again after this.
    pub hub_retry_s: u32,
    /// A kept answer that could not be removed is tried again after this.
    pub kept_retry_s: u32,
    /// Most requests that one refresh answers. The contract allows 64.
    pub asks: usize,
    /// Most bytes of a document with a result. The default leaves just the room
    /// that the contract keeps for the next `refreshing`.
    pub result_bytes: usize,
}

impl Default for Figures {
    fn default() -> Self {
        Self {
            references: 64,
            retry_s: 30,
            hub_retry_s: 1,
            kept_retry_s: 30,
            asks: MAX_ASKS,
            result_bytes: LIMIT,
        }
    }
}

impl Figures {
    pub(in crate::adaptor) fn valid(self) -> crate::Result<Self> {
        let seconds = [self.retry_s, self.hub_retry_s, self.kept_retry_s];
        let counts = [self.references, self.asks, self.result_bytes];
        if seconds.contains(&0) || counts.contains(&0) {
            return Err(crate::invalid("a figure of [forge.risk] is 0"));
        }
        if self.asks > MAX_ASKS {
            return Err(crate::invalid("asks of [forge.risk] is more than 64"));
        }
        if self.result_bytes > LIMIT {
            return Err(crate::invalid(
                "result_bytes of [forge.risk] leaves less than 16 KiB of a document",
            ));
        }
        Ok(self)
    }
}

impl std::fmt::Display for Figures {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            references,
            retry_s,
            hub_retry_s,
            kept_retry_s,
            asks,
            result_bytes,
        } = self;
        write!(
            f,
            "references {references}, retry_s {retry_s}, hub_retry_s {hub_retry_s}, \
             kept_retry_s {kept_retry_s}, asks {asks}, result_bytes {result_bytes}"
        )
    }
}
