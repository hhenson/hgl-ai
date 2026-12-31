//! The name of a build of a unit, which each platform's part uses.
use anyhow::{Context as _, Result, ensure};

pub(crate) fn build_id(id: &str) -> bool {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"^[0-9]{8}-[0-9]{6}-[0-9a-f]{6}$").unwrap())
        .is_match(id)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Image {
    pub version: String,
    pub build: String,
}
impl Image {
    pub fn stamp(&self) -> String {
        format!("{}.{}", self.version, self.build)
    }
    pub fn parse(s: &str) -> Result<Self> {
        let (version, build) = s.split_once('.').context("missing build")?;
        ensure!(
            hgl_ai_kit::hub::is_head(version) && build_id(build),
            "invalid helper commit"
        );
        Ok(Self {
            version: version.into(),
            build: build.into(),
        })
    }
}
