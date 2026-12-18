//! The hub on NATS JetStream: hgl-ai#2384 fills this module.

use std::path::Path;
use std::sync::Arc;

use crate::clock::Clock;
use crate::hub::{HubError, Result};

/// A connection to the hub on NATS, as one identity.
#[derive(Debug)]
pub struct NatsHub {
    _private: (),
}

impl NatsHub {
    /// Connect to `url` as the identity whose NKey seed is in `seed_file`.
    pub async fn connect(url: &str, seed_file: &Path, clock: Arc<dyn Clock>) -> Result<Self> {
        let _ = (seed_file, clock);
        Err(HubError::Unreachable {
            url: url.to_owned(),
            reason: "the hub on NATS is hgl-ai#2384".into(),
        })
    }
}
