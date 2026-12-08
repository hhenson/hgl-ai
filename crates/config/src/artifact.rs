//! The installer reads the NATS pins from the same artifact lock as CI and role images.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use serde::Deserialize;

/// The installer projection of the container version lock.
#[derive(Clone, Debug, Deserialize)]
pub struct ArtifactLock {
    pub artifact_sources: String,
    pub nats: String,
    pub nats_sha256: BTreeMap<String, String>,
}

pub static BUNDLED_LOCK: LazyLock<ArtifactLock> = LazyLock::new(|| {
    toml::from_str(include_str!("../../../containers/versions.toml"))
        .expect("bundled artifact lock")
});

pub const BUNDLED_SOURCES: &str = include_str!(concat!(env!("OUT_DIR"), "/artifact-sources.toml"));
