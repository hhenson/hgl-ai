//! Resolve a platform asset from the selected lock and its source profile.

use std::path::Path;

use hgl_ai_config::artifact::{ArtifactLock, BUNDLED_LOCK, BUNDLED_SOURCES};
use serde::Deserialize;

use crate::env::Os;
use crate::sys::System;
use crate::{Result, io_at, other};

#[derive(Deserialize)]
struct Sources {
    nats_url: String,
}

pub struct Artifacts {
    lock: ArtifactLock,
    sources: Sources,
}

pub(super) struct Release {
    pub name: String,
    pub url: String,
    pub sha256: String,
}

impl Artifacts {
    /// Relative source profile paths are resolved beside the operator's lock.
    pub fn load(sys: &dyn System, path: Option<&Path>) -> Result<Self> {
        let (lock, sources) = if let Some(path) = path {
            let text = sys.read_to_string(path).map_err(io_at(path))?;
            let lock: ArtifactLock = toml::from_str(&text)
                .map_err(|e| other(format!("invalid artifact lock {}: {e}", path.display())))?;
            let sources = path.with_file_name(&lock.artifact_sources);
            let text = sys.read_to_string(&sources).map_err(io_at(&sources))?;
            (lock, text)
        } else {
            (BUNDLED_LOCK.clone(), BUNDLED_SOURCES.to_owned())
        };
        let sources = toml::from_str(&sources)
            .map_err(|e| other(format!("invalid artifact sources: {e}")))?;
        Ok(Self { lock, sources })
    }

    pub fn version(&self) -> &str {
        &self.lock.nats
    }

    pub(super) fn release(&self, version: &str, os: Os, arch: &str) -> Result<Release> {
        if version != self.version() {
            return Err(other(format!(
                "artifact lock pins NATS {}, server requests {version}",
                self.version()
            )));
        }
        if version.is_empty()
            || !version
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-+".contains(&b))
        {
            return Err(other("invalid NATS version in artifact lock"));
        }
        let platform = super::release_platform(os, arch)?;
        let name = format!("nats-server-v{version}-{platform}");
        let sha256 = self
            .lock
            .nats_sha256
            .get(&platform)
            .filter(|sum| sum.len() == 64 && sum.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or_else(|| other(format!("missing or invalid NATS SHA-256 for {platform}")))?;
        let url = self
            .sources
            .nats_url
            .replace("{version}", version)
            .replace("{asset}", &format!("{name}.tar.gz"));
        let parsed = reqwest::Url::parse(&url).map_err(|_| other("invalid NATS artifact URL"))?;
        if parsed.scheme() != "https"
            || parsed.host().is_none()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || !url
                .bytes()
                .all(|b| b.is_ascii_graphic() && !b"{}".contains(&b))
        {
            return Err(other("nats_url must resolve to an HTTPS URL"));
        }
        Ok(Release {
            name,
            url,
            sha256: sha256.to_ascii_lowercase(),
        })
    }
}
