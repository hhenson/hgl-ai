//! A hub identity's credential, an NKey seed file: hgl-ai#2384 fills this module.

use std::path::Path;

use crate::hub::{HubError, Result};

/// One identity and its seed.
#[derive(Debug)]
#[non_exhaustive]
pub struct Credential {
    pub identity: String,
}

impl Credential {
    /// Read the seed file of `identity`.
    pub fn load(identity: &str, seed_file: &Path) -> Result<Self> {
        let _ = (identity, seed_file);
        Err(HubError::Invalid("hub credentials are hgl-ai#2384".into()))
    }
}
